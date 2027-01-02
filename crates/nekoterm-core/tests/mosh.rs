//! The Mosh client against a real `mosh-server` (tests/fixture/resilient-fixture.sh), through a relay that does to the
//! datagrams what a bad network does. A missing fixture fails the test unless `NEKOTERM_RESILIENT_TESTS=skip`.
//!
//! The screen here is the latest-only one, which hands on the server's own screen changes: a test can search them for
//! text. What the server's program received is read from a file in the container.
#![cfg(all(feature = "resilient", unix))]

#[path = "resilient_common/relay.rs"]
mod relay;
mod stream_common;

use base64::Engine;
use bytes::Bytes;
use nekoterm_core::resilient::mosh::connect_latest_only;
use nekoterm_core::resilient::{LinkPhase, MoshOptions, SessionKey, link_phase};
use nekoterm_core::stream::{ByteSession, SessionEnd, SessionState};
use relay::{Faults, UdpRelay, Way};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use stream_common::{Collector, find};

const T: Duration = Duration::from_secs(20);

struct Fixture {
    runtime: String,
    container: String,
    ports: String,
}

fn fixture() -> Option<&'static Fixture> {
    static F: OnceLock<Option<Fixture>> = OnceLock::new();
    F.get_or_init(|| {
        if std::env::var("NEKOTERM_RESILIENT_TESTS").is_ok_and(|v| v.eq_ignore_ascii_case("skip")) {
            eprintln!("SKIP (NEKOTERM_RESILIENT_TESTS=skip)");
            return None;
        }
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/resilient-fixture.sh");
        let out = Command::new("bash").arg(&script).arg("start").output().ok();
        let vars: HashMap<String, String> = out
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let get = |k: &str| vars.get(k).cloned();
        let found = || {
            Some(Fixture {
                runtime: get("FIXTURE_RUNTIME")?,
                container: get("RESILIENT_CONTAINER")?,
                ports: format!("{}:{}", get("UDP_LOW")?, get("UDP_HIGH")?),
            })
        };
        Some(found().expect(
            "the resilient fixture is unavailable (needs docker, see tests/fixture/resilient-fixture.sh; \
             NEKOTERM_RESILIENT_TESTS=skip skips on purpose)",
        ))
    })
    .as_ref()
}

macro_rules! fixture {
    () => {
        match fixture() {
            Some(f) => f,
            None => return,
        }
    };
}

impl Fixture {
    /// Run a shell line in the container as the user who logs in.
    fn sh(&self, line: &str) -> std::process::Output {
        Command::new(&self.runtime)
            .args([
                "exec",
                "-u",
                "tester",
                "-e",
                "HOME=/home/tester",
                "-e",
                "LANG=C.UTF-8",
                "-e",
                "MOSH_SERVER_NETWORK_TMOUT=120",
                &self.container,
                "sh",
                "-c",
                line,
            ])
            .output()
            .expect("docker exec")
    }

    fn read(&self, line: &str) -> String {
        String::from_utf8_lossy(&self.sh(line).stdout).into_owned()
    }

    /// A `mosh-server` that runs `script`: its port and key.
    fn server(&self, script: &str) -> (u16, SessionKey) {
        let quoted = script.replace('\'', r"'\''");
        let out = self.read(&format!(
            "mosh-server new -i 0.0.0.0 -p {} -- sh -c '{quoted}'",
            self.ports
        ));
        let mut words = out
            .lines()
            .find_map(|l| l.strip_prefix("MOSH CONNECT "))
            .unwrap_or_else(|| panic!("no server: {out:?}"))
            .split_whitespace();
        let port = words.next().unwrap().parse().unwrap();
        let key = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(words.next().unwrap())
            .unwrap();
        (port, SessionKey::new(key.try_into().unwrap()))
    }
}

/// A name no other test or run uses, for files and processes in the container.
fn unique(what: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "nk-{what}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

struct Session {
    s: Box<dyn ByteSession>,
    c: Collector,
    relay: UdpRelay,
}

impl Session {
    /// A server that runs `script`, reached through a relay with these faults.
    fn start(f: &Fixture, script: &str, faults: Faults) -> Session {
        let (port, key) = f.server(script);
        let relay = UdpRelay::start(([127, 0, 0, 1], port).into(), u64::from(port), faults).unwrap();
        let (s, rx) = connect_latest_only(MoshOptions {
            addr: relay.addr(),
            key,
            cols: 80,
            rows: 24,
        });
        Session {
            s,
            c: Collector::new(rx),
            relay,
        }
    }

    fn see(&mut self, needle: &str) {
        assert!(
            self.c.wait_contains(needle.as_bytes(), T),
            "no {needle:?} in {:?} (end {:?})",
            String::from_utf8_lossy(&self.c.data),
            self.c.end
        );
    }

    fn write(&self, data: impl Into<Vec<u8>>) {
        assert!(self.s.write_blocking(Bytes::from(data.into())));
    }

    fn phase(&self) -> LinkPhase {
        link_phase(&*self.s).unwrap()
    }

    fn wait(&mut self, what: &str, mut until: impl FnMut(&Session) -> bool) {
        let t = Instant::now();
        while !until(self) {
            assert!(t.elapsed() < T, "never {what}");
            std::thread::sleep(Duration::from_millis(20));
            self.c.pump();
        }
    }

    fn close(mut self) {
        self.s.close();
        assert_eq!(
            self.c.wait_end(T),
            Some(SessionEnd::ClosedLocally),
            "closing"
        );
        assert_eq!(self.c.after_end, 0);
    }
}

/// A program that echoes what is typed and keeps a copy of it.
fn recorder(file: &str) -> String {
    format!("stty raw; echo READY; exec tee /tmp/{file}")
}

#[test]
fn typing_is_echoed_and_arrives_as_typed() {
    let f = fixture!();
    let file = unique("typing");
    let mut s = Session::start(f, &recorder(&file), Faults::default());
    s.see("READY");
    assert_eq!(s.s.state(), SessionState::Running);
    assert_eq!(s.phase(), LinkPhase::Connected);
    s.write("typed-at-once");
    s.see("typed-at-once");
    for key in " one by one \u{e9}".chars() {
        s.write(key.to_string());
        std::thread::sleep(Duration::from_millis(15));
    }
    s.see("\u{e9}");
    let got = f.read(&format!("cat /tmp/{file}"));
    assert_eq!(got, "typed-at-once one by one \u{e9}");
    s.close();
}

#[test]
fn a_megabyte_paste_arrives_whole() {
    let f = fixture!();
    let file = unique("paste");
    let script =
        format!("stty raw -echo; echo READY; head -c 1048576 > /tmp/{file}; echo DONE; sleep 30");
    let mut s = Session::start(f, &script, Faults::default());
    s.see("READY");
    let text: String = (0..1_048_576 / 16)
        .map(|i| format!("{i:015}\n"))
        .collect();
    let t = Instant::now();
    s.write(text.clone());
    s.see("DONE");
    eprintln!("MEASURE 1 MB paste, loopback: {:?}", t.elapsed());
    let want = {
        use sha2::Digest;
        sha2::Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let got = f.read(&format!("sha256sum /tmp/{file}"));
    assert!(got.starts_with(&want), "{got}");
    s.close();
}

#[test]
fn a_new_size_reaches_the_program() {
    let f = fixture!();
    let mut s = Session::start(f, "stty size; read x; stty size; sleep 30", Faults::default());
    s.see("24 80");
    s.s.resize(111, 37).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    s.write("\r");
    s.see("37 111");
    s.close();
}

#[test]
fn with_thirty_percent_lost_everything_arrives_once() {
    let f = fixture!();
    let file = unique("loss");
    let faults = Faults {
        delay: Duration::from_millis(20),
        jitter: Duration::from_millis(10),
        duplicate: 0.05,
        reorder: 0.05,
        loss: 0.3,
    };
    let mut s = Session::start(f, &recorder(&file), faults);
    s.see("READY");
    let mut want = String::new();
    for i in 0..60 {
        let word = format!("{i};");
        s.write(word.clone());
        want += &word;
        std::thread::sleep(Duration::from_millis(25));
    }
    // And a paste that takes many datagrams.
    let big: String = (0..2000).map(|i| format!("{i:07},")).collect();
    s.write(big.clone());
    want += &big;
    s.write("\nLASTLINE\n");
    want += "\nLASTLINE\n";
    s.see("LASTLINE");
    let t = Instant::now();
    loop {
        let got = f.read(&format!("cat /tmp/{file}"));
        if got.len() >= want.len() {
            assert!(got == want, "changed on the way");
            break;
        }
        assert!(t.elapsed() < T, "{} of {}", got.len(), want.len());
        std::thread::sleep(Duration::from_millis(200));
    }
    s.close();
}

#[test]
fn thirty_seconds_of_silence_are_outlived() {
    let f = fixture!();
    let file = unique("silence");
    let mut s = Session::start(f, &recorder(&file), Faults::default());
    s.see("READY");
    s.relay.set_silent(true);
    let since = Instant::now();
    s.wait("no contact", |s| {
        matches!(s.phase(), LinkPhase::NoContact { .. })
    });
    let after = since.elapsed();
    assert!((3..8).contains(&after.as_secs()), "{after:?}");
    assert_eq!(s.s.state(), SessionState::Running);
    s.write("typed-in-the-dark");
    std::thread::sleep(Duration::from_secs(30).saturating_sub(since.elapsed()));
    s.c.pump();
    assert!(s.c.end.is_none());
    assert!(
        s.relay.client_addrs().len() >= 3,
        "new ports every 10 s: {:?}",
        s.relay.client_addrs()
    );
    s.relay.set_silent(false);
    s.see("typed-in-the-dark");
    s.wait("contact again", |s| s.phase() == LinkPhase::Connected);
    assert_eq!(f.read(&format!("cat /tmp/{file}")), "typed-in-the-dark");
    s.close();
}

#[test]
fn a_changed_source_port_is_followed() {
    let f = fixture!();
    let mut s = Session::start(f, &recorder(&unique("port")), Faults::default());
    s.see("READY");
    for round in ["before", "after-one", "after-two"] {
        s.write(round);
        s.see(round);
        let old = s.relay.source_port();
        s.relay.change_source_port().unwrap();
        assert_ne!(old, s.relay.source_port());
    }
    s.close();
}

#[test]
fn the_program_ending_ends_the_session_with_its_last_words() {
    let f = fixture!();
    let mut s = Session::start(f, "read x; echo FAREWELL; exit 3", Faults::default());
    s.wait("connected", |s| s.phase() == LinkPhase::Connected);
    s.write("\r");
    assert_eq!(s.c.wait_end(T), Some(SessionEnd::ClosedByRemote));
    assert!(find(&s.c.data, b"FAREWELL").is_some());
    assert_eq!(s.c.after_end, 0);
}

#[test]
fn closing_leaves_no_server_behind() {
    let f = fixture!();
    // A duration no other run asks for, to find the processes by.
    let mark = format!("7{}", std::process::id());
    let script = format!("echo READY; sleep {mark}");
    let mut s = Session::start(f, &script, Faults::default());
    s.see("READY");
    let running = || f.read(&format!("pgrep -f '[s]leep {mark}' | wc -l"));
    assert_ne!(running().trim(), "0");
    s.close();
    let t = Instant::now();
    while running().trim() != "0" {
        assert!(t.elapsed() < Duration::from_secs(5), "{}", running());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_wrong_key_gets_nowhere() {
    let f = fixture!();
    let (port, _right) = f.server("echo SECRET; sleep 20");
    let (s, rx) = connect_latest_only(MoshOptions {
        addr: ([127, 0, 0, 1], port).into(),
        key: SessionKey::new([7; 16]),
        cols: 80,
        rows: 24,
    });
    let mut c = Collector::new(rx);
    std::thread::sleep(Duration::from_secs(3));
    c.pump();
    assert_eq!(s.state(), SessionState::Connecting);
    assert!(matches!(
        link_phase(&*s),
        Some(LinkPhase::AwaitingFirstContact { .. })
    ));
    assert!(c.data.is_empty());
    assert!(!s.try_write("x".into()));
    s.close();
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
}

/// Numbers for the record, printed with `--nocapture`, with a bound on the idle traffic: two ends that answer each
/// other's answers would show here.
#[test]
fn echo_time_and_idle_traffic() {
    let f = fixture!();
    // Characters that no escape sequence holds.
    let keys = ["~", "@", "#", "%", "&", "+", "=", "^", "|", "{"];
    for (one_way, loss) in [(0, 0.0), (5, 0.0), (50, 0.0), (50, 0.05)] {
        let faults = Faults {
            delay: Duration::from_millis(one_way),
            loss,
            ..Faults::default()
        };
        let mut s = Session::start(f, &recorder(&unique("echo")), faults);
        s.see("READY");
        std::thread::sleep(Duration::from_millis(500));
        let mut times = Vec::new();
        for i in 0..40 {
            s.c.pump();
            let before = s.c.data.len();
            let key = keys[i % keys.len()];
            let t = Instant::now();
            s.write(key);
            assert!(
                s.c.wait_for(T, |d| find(&d[before..], key.as_bytes()).is_some()),
                "no echo of {key}"
            );
            times.push(t.elapsed());
            std::thread::sleep(Duration::from_millis(120));
        }
        times.sort();
        std::thread::sleep(Duration::from_secs(2));
        let (up, down) = (s.relay.seen(Way::ToServer), s.relay.seen(Way::ToClient));
        std::thread::sleep(Duration::from_secs(15));
        let idle = |way, then| (s.relay.seen(way) - then) as f64 / 15.0;
        let (up, down) = (idle(Way::ToServer, up), idle(Way::ToClient, down));
        eprintln!(
            "MEASURE round trip {} ms, loss {loss}: echo median {:?}, 90th percentile {:?}, worst {:?}; \
             idle packets/s: {up:.2} sent, {down:.2} received",
            2 * one_way,
            times[times.len() / 2],
            times[times.len() * 9 / 10],
            times[times.len() - 1],
        );
        assert!(up < 2.0 && down < 2.0, "{up} {down}");
        s.close();
    }
}
