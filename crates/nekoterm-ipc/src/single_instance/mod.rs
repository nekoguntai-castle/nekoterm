//! One running NekoTerm per profile.
//!
//! A profile is a data folder (`NEKOTERM_DATA_DIR`, or the platform default). Two processes on
//! one profile would write the same database and the same vault, and the second one's idea of
//! "the vault is locked" would not be the first one's, which breaks the lock and binding
//! invariants (`nekoterm-store/src/lease.rs`, `binding.rs`). So:
//!
//! * the first launch takes an exclusive lock on `<data dir>/nekoterm.lock` (held for the life of
//!   the process, released by the OS when it dies, so a crash never leaves a stale lock) and
//!   listens for hand-over requests;
//! * a later launch for the same profile does not open the database: it connects to the running
//!   instance, hands over what it was asked to do (raise the window; open the `ssh` tab named on
//!   its command line) and exits with status 0;
//! * if the running instance cannot be reached (it is starting up for more than a few seconds,
//!   or it could not listen), the later launch refuses with a message and status 1. It never
//!   falls through to opening the database.
//!
//! A launch that cannot take the lock at all (the data folder cannot be created: the profile is
//! unusable anyway and the app shows its error screen) proceeds without the guard.
//!
//! The hand-over channel is one backend module per OS: `unix.rs` (a Unix domain socket, mode
//! 0600, in the data folder or, when the path would be too long for a socket, in the runtime
//! directory) and `windows.rs` (a loopback TCP port with a random token in a file only the user
//! can read; run on Windows: see `docs/windows-arm64.md`). The request is one JSON line, the
//! answer is `ok` or a sentence.

use crate::SshArgs;
use futures::channel::mpsc;
use nekoterm_store::model::SshTransport;
use serde::{Deserialize, Serialize};
use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as backend;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as backend;

/// What a later launch asks the running instance to do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// `nekoterm ssh ...` tabs to open.
    pub ssh: Vec<SshReq>,
    /// `nekoterm telnet ...` / `nekoterm serial ...` tabs, each as its quick-connect text
    /// (`telnet://host:port`, `serial:<port>?baud=...`). The running instance parses and validates
    /// them itself. Absent in requests from an older launch.
    #[serde(default)]
    pub stream: Vec<String>,
    /// Links, bookmarks and `--connect` targets (`deep_link::Open`), as text. External input: the
    /// running instance parses each one again with the strict parsers and confirms URL forms.
    /// Absent in requests from an older launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<crate::deep_link::Open>,
    /// Open a new OS window instead of reusing the active window (`nekoterm --new-window`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_window: bool,
    /// Toggle the top-anchored drop-down visor window (`nekoterm --toggle-visor`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub toggle_visor: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshReq {
    pub target: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity_files: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "SshTransport::is_ssh")]
    pub transport: SshTransport,
}

impl From<&SshArgs> for SshReq {
    fn from(a: &SshArgs) -> SshReq {
        SshReq {
            target: a.target.clone(),
            port: a.port,
            user: a.user.clone(),
            identity_files: a.identity_files.clone(),
            transport: a.transport.clone(),
        }
    }
}

impl From<SshReq> for SshArgs {
    fn from(a: SshReq) -> SshArgs {
        SshArgs {
            target: a.target,
            port: a.port,
            user: a.user,
            identity_files: a.identity_files,
            transport: a.transport,
        }
    }
}

/// The wire form: a version, the token the listener published, and the request.
#[derive(Serialize, Deserialize)]
struct Wire {
    v: u32,
    token: String,
    request: Request,
}

/// Version 2 added `Request::open`. A version 1 request (an older launch) is still read.
const WIRE_VERSION: u32 = 2;
const OLDEST_WIRE_VERSION: u32 = 1;

/// The version a launch sends: 1 (byte for byte what an older NekoTerm sent, `open` left out)
/// when it has nothing to open, so a plain start still reaches an older running instance after
/// an upgrade; 2 when it carries links, `--bookmark`, `--connect`, `--dir`, `--new-window`, or `--toggle-visor`.
fn wire_version_for(request: &Request) -> u32 {
    if request.open.is_empty() && !request.new_window && !request.toggle_visor {
        OLDEST_WIRE_VERSION
    } else {
        WIRE_VERSION
    }
}

/// What a launch tells its user when the running instance refuses a request with something to
/// open: only an older version answers a plain "not accepted" to a well-formed version 2 request.
const OLDER_INSTANCE: &str = "The NekoTerm that is already running for this profile is an older version and cannot take links, --bookmark, --connect, --dir, --new-window or --toggle-visor requests. Close it and start NekoTerm again. Nothing was opened.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal<'a> {
    OlderInstance,
    Permanent(&'a str),
}

/// The answer to a request, as far as retrying is concerned: `Some(...)` when it will never
/// be accepted (so waiting longer is pointless).
fn final_refusal<'a>(answer: &'a str, request: &Request) -> Option<Refusal<'a>> {
    let trimmed = answer.trim();
    if trimmed == "not accepted"
        && (!request.open.is_empty() || request.new_window || request.toggle_visor)
    {
        Some(Refusal::OlderInstance)
    } else if trimmed.starts_with("not accepted:") || trimmed == "bad request" {
        Some(Refusal::Permanent(trimmed))
    } else {
        None
    }
}
/// At most this many links, bookmarks and `--connect` targets in one request; more is a dropped request.
pub const MAX_OPEN_PER_REQUEST: usize = 4;
const MAX_LINE: u64 = 64 * 1024;
/// How long a later launch keeps trying to reach a first instance that holds the lock but is not
/// listening yet (it is still starting).
const HANDOVER_WAIT: Duration = Duration::from_secs(4);
const HANDOVER_POLL: Duration = Duration::from_millis(30);
const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// At most this many targets (`ssh`, `telnet` and `serial` together) are opened for one hand-over request; the rest are refused
/// (and the later launch is told). A script or a bad command line cannot open hundreds of tabs.
pub const MAX_TARGETS_PER_REQUEST: usize = 8;

/// The listener thread of a running instance and what it needs to be stopped.
struct Server {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    data_dir: PathBuf,
}

/// Held by the running instance for its whole life. Dropping it stops the listener thread, removes
/// the socket (or the hand-over file) and then releases the profile lock.
pub struct Guard {
    /// Requests from later launches, for the UI to act on.
    pub requests: Option<mpsc::UnboundedReceiver<Request>>,
    server: Option<Server>,
    /// Declared last: released after the listener is gone.
    _lock: File,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(server) = self.server.take() else {
            return;
        };
        server.stop.store(true, Ordering::SeqCst);
        // `accept` blocks: a connection of our own wakes it, it sees the flag and returns. If the
        // wake-up cannot be made, the thread is left to end with the process rather than waited for.
        if backend::wake(&server.data_dir).is_ok() {
            let _ = server.thread.join();
        }
    }
}

pub enum Outcome {
    /// This process is the instance of the profile.
    Primary(Guard),
    /// Another instance has the profile and has taken the request (with a note when part of it
    /// was refused).
    HandedOver(Option<String>),
    /// Another instance has the profile and could not be reached.
    Refused(String),
    /// No lock could be taken (the folder is unusable); go on without the guard.
    Unguarded(String),
}

/// Open the lock file with close-on-exec set (the standard library does it: a program started by
/// this process never inherits the lock; see the note on `the_lock_is_released_when_the_instance_ends`
/// for the short window between a `fork` and its `exec`).
fn open_lock(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Take the profile or hand over to the instance that has it.
pub fn acquire(data_dir: &Path, request: &Request) -> Outcome {
    acquire_with_timing(data_dir, request, HANDOVER_WAIT, HANDOVER_POLL)
}

fn acquire_with_timing(
    data_dir: &Path,
    request: &Request,
    handover_wait: Duration,
    poll_interval: Duration,
) -> Outcome {
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        return Outcome::Unguarded(format!("cannot create {}: {e}", data_dir.display()));
    }
    let lock_path = data_dir.join("nekoterm.lock");
    let file = match open_lock(&lock_path) {
        Ok(f) => f,
        Err(e) => return Outcome::Unguarded(format!("cannot open {}: {e}", lock_path.display())),
    };
    match file.try_lock() {
        Ok(()) => take(data_dir, file),
        Err(TryLockError::WouldBlock) => {
            hand_over(data_dir, request, file, handover_wait, poll_interval)
        }
        Err(TryLockError::Error(e)) => {
            Outcome::Unguarded(format!("cannot lock {}: {e}", lock_path.display()))
        }
    }
}

/// The lock is ours: write the pid and start listening.
fn take(data_dir: &Path, file: File) -> Outcome {
    let _ = file.set_len(0);
    let mut f = &file;
    let _ = writeln!(f, "{}", std::process::id());
    Outcome::Primary(become_primary(data_dir, file))
}

fn become_primary(data_dir: &Path, lock: File) -> Guard {
    let (tx, rx) = mpsc::unbounded();
    match backend::listen(data_dir) {
        Ok((listener, token)) => {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            let spawned = std::thread::Builder::new()
                .name("handover".into())
                .spawn(move || serve(listener, token, tx, flag));
            match spawned {
                Ok(thread) => Guard {
                    _lock: lock,
                    requests: Some(rx),
                    server: Some(Server {
                        stop,
                        thread,
                        data_dir: data_dir.to_path_buf(),
                    }),
                },
                Err(e) => {
                    eprintln!("nekoterm: cannot start the hand-over thread: {e}");
                    Guard {
                        _lock: lock,
                        requests: None,
                        server: None,
                    }
                }
            }
        }
        Err(e) => {
            // The lock is held, so a later launch still refuses (and says why) instead of opening the database.
            eprintln!("nekoterm: cannot listen for later launches: {e}");
            Guard {
                _lock: lock,
                requests: None,
                server: None,
            }
        }
    }
}

/// How many connections are answered at once; more are dropped (the client retries).
const MAX_IN_FLIGHT: usize = 8;

fn serve(
    listener: backend::Listener,
    token: String,
    tx: mpsc::UnboundedSender<Request>,
    stop: Arc<AtomicBool>,
) {
    // Keep `listener` uniquely owned on this thread so its Drop (unlinking the socket / hand-over
    // file) always finishes before `Guard::drop` joins this thread and releases `_lock`.
    let greeter = listener.greeter();
    let in_flight = Arc::new(AtomicUsize::new(0));
    loop {
        let accepted = listener.accept();
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let conn = match accepted {
            Ok(c) => c,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        // Each connection is answered on its own short-lived thread: a client that connects and
        // says nothing holds only its own thread (until the timeouts), never the next launch.
        if in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_IN_FLIGHT {
            in_flight.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (greeter, token, tx, in_flight_t) = (
            greeter.clone(),
            token.clone(),
            tx.clone(),
            in_flight.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("handover-conn".into())
            .spawn(move || {
                answer(&greeter, conn, &token, &tx);
                in_flight_t.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            in_flight.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn answer(
    greeter: &backend::Greeter,
    conn: backend::Conn,
    token: &str,
    tx: &mpsc::UnboundedSender<Request>,
) {
    let Ok(mut conn) = greeter.greet(conn) else {
        return;
    };
    let _ = backend::set_timeouts(&conn, IO_TIMEOUT);
    let answer = match read_line(&mut conn) {
        Ok(line) => match serde_json::from_str::<Wire>(&line) {
            Ok(w)
                if (OLDEST_WIRE_VERSION..=WIRE_VERSION).contains(&w.v)
                    && token_ok(&w.token, token) =>
            {
                handle(w.request, tx)
            }
            Ok(_) => "not accepted".to_string(),
            Err(_) => {
                // One line, the size only: what arrived may be anything, and is not repeated.
                eprintln!(
                    "nekoterm: dropped a malformed hand-over request ({} bytes)",
                    line.len()
                );
                "bad request".to_string()
            }
        },
        Err(e) => {
            eprintln!("nekoterm: dropped an unreadable hand-over request ({e})");
            "bad request".to_string()
        }
    };
    let _ = writeln!(conn, "{answer}");
}
/// Pass a request on, within the cap. The answer starts with `ok` when it was taken (with a note
/// when part of it was refused).
fn handle(mut request: Request, tx: &mpsc::UnboundedSender<Request>) -> String {
    // Links and bookmarks are external input: a request with too many, or one over its length
    // bound, is dropped whole (and said so), never trimmed into something the sender did not ask.
    if request.open.len() > MAX_OPEN_PER_REQUEST || !request.open.iter().all(|o| o.within_bounds())
    {
        eprintln!(
            "nekoterm: dropped a hand-over request that is over its limits ({} items)",
            request.open.len()
        );
        return "not accepted: the request is over its limits".to_string();
    }
    let asked = request.ssh.len() + request.stream.len();
    request.ssh.truncate(MAX_TARGETS_PER_REQUEST);
    request
        .stream
        .truncate(MAX_TARGETS_PER_REQUEST - request.ssh.len());
    let note = (asked > MAX_TARGETS_PER_REQUEST).then(|| {
        format!("ok: only the first {MAX_TARGETS_PER_REQUEST} of {asked} targets were opened; the rest were refused (the limit for one request)")
    });
    match tx.unbounded_send(request) {
        Ok(()) => note.unwrap_or_else(|| "ok".to_string()),
        Err(_) => "the window is closing".to_string(),
    }
}

/// The proof that a listener knows the profile's token without sending the token: a keyed hash
/// of a nonce the client chose (used by the Windows backend, whose port any program may open).
#[cfg_attr(not(windows), allow(dead_code))]
fn challenge_response(token: &str, nonce: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    // HMAC accepts a key of any length; the empty answer (which never matches) is for form's sake.
    let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(token.as_bytes()) else {
        return String::new();
    };
    m.update(b"nekoterm-handoff-v1");
    m.update(nonce.as_bytes());
    m.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn token_ok(given: &str, want: &str) -> bool {
    given.len() == want.len()
        && given
            .bytes()
            .zip(want.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            == 0
}

fn read_line(r: &mut impl Read) -> Result<String, String> {
    let mut line = String::new();
    BufReader::new(r.take(MAX_LINE))
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.is_empty() {
        return Err("empty".into());
    }
    Ok(line)
}

/// A later launch: give the request to the running instance. While that fails the lock is tried
/// again, so a lock that was only held by a child process in the instant between `fork` and
/// `exec` (or by an instance that is just going away) is taken over instead of refused.
fn hand_over(
    data_dir: &Path,
    request: &Request,
    file: File,
    handover_wait: Duration,
    poll_interval: Duration,
) -> Outcome {
    let deadline = Instant::now() + handover_wait;
    let mut last: String;
    loop {
        match backend::connect(data_dir) {
            Ok((mut conn, token)) => {
                let _ = backend::set_timeouts(&conn, IO_TIMEOUT);
                let wire = Wire {
                    v: wire_version_for(request),
                    token,
                    request: request.clone(),
                };
                let sent = serde_json::to_string(&wire)
                    .map_err(|e| e.to_string())
                    .and_then(|j| writeln!(conn, "{j}").map_err(|e| e.to_string()));
                match sent.and_then(|()| read_line(&mut conn)) {
                    Ok(a) if a.trim() == "ok" => return Outcome::HandedOver(None),
                    Ok(a) if a.trim().starts_with("ok:") => {
                        return Outcome::HandedOver(
                            a.trim().strip_prefix("ok:").map(|n| n.trim().to_string()),
                        );
                    }
                    Ok(a) => {
                        let trimmed = a.trim();
                        match final_refusal(trimmed, request) {
                            Some(Refusal::OlderInstance) => {
                                return Outcome::Refused(OLDER_INSTANCE.to_string());
                            }
                            Some(Refusal::Permanent(why)) => {
                                last = why.to_string();
                                break;
                            }
                            None => last = trimmed.to_string(),
                        }
                    }
                    Err(e) => last = e,
                }
            }
            Err(e) => last = e.to_string(),
        }
        if file.try_lock().is_ok() {
            return take(data_dir, file);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(poll_interval);
    }
    Outcome::Refused(format!(
        "NekoTerm is already running for this profile (data folder {}), and that instance did not take the request ({last}). Switch to its window, or close it and start NekoTerm again. Nothing was opened.",
        data_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[test]
    fn a_second_launch_hands_over_and_a_third_after_exit_becomes_primary() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("the first launch is the instance")
        };
        let ask = Request {
            ssh: vec![SshReq {
                target: "alice@host.example:2222".into(),
                ..Default::default()
            }],
            stream: vec![
                "telnet://r1.example:2323".into(),
                "serial:/dev/ttyUSB0?baud=9600".into(),
            ],
            ..Default::default()
        };
        assert!(matches!(
            acquire(dir.path(), &ask),
            Outcome::HandedOver(None)
        ));
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next())
            .expect("a request");
        assert_eq!(got, ask);
        // A different profile is independent.
        let other = tempfile::tempdir().expect("dir");
        assert!(matches!(
            acquire(other.path(), &Request::default()),
            Outcome::Primary(_)
        ));
    }

    /// A client that connects and never speaks must not delay a real hand-over (the listener
    /// answers each connection on its own thread).
    #[test]
    fn a_silent_connection_does_not_delay_a_real_hand_over() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("the first launch is the instance")
        };
        let silent: Vec<_> = (0..3)
            .map(|_| backend::silent(dir.path()).expect("silent connection"))
            .collect();
        let started = Instant::now();
        assert!(matches!(
            acquire(dir.path(), &Request::default()),
            Outcome::HandedOver(None)
        ));
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "took {:?}",
            started.elapsed()
        );
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next());
        assert!(got.is_some());
        drop(silent);
    }
    /// Acquire as a launch would, retrying for up to 2 s while the lock is held. A forked child of a
    /// parallel test (a pty spawn) holds a duplicate of the flock descriptor from `fork` until it
    /// execs (close-on-exec only acts then), and the lock lives as long as any duplicate does.
    fn acquire_within_2s(dir: &Path) -> Outcome {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let o = acquire(dir, &Request::default());
            if matches!(o, Outcome::Primary(_)) || Instant::now() >= deadline {
                return o;
            }
            drop(o);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_lock_is_released_when_the_instance_ends() {
        let dir = tempfile::tempdir().expect("dir");
        {
            let Outcome::Primary(_g) = acquire(dir.path(), &Request::default()) else {
                panic!("primary")
            };
        }
        assert!(
            matches!(acquire_within_2s(dir.path()), Outcome::Primary(_)),
            "a finished instance leaves nothing behind"
        );
    }

    #[test]
    fn dropping_the_guard_ends_the_listener_and_removes_the_socket() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(g) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        assert!(
            backend::connect(dir.path()).is_ok(),
            "listening while the guard lives"
        );
        let started = Instant::now();
        drop(g);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the listener thread ended instead of being waited for"
        );
        assert!(
            backend::connect(dir.path()).is_err(),
            "nothing listens after the guard is gone"
        );
    }

    #[test]
    fn a_request_for_many_targets_opens_only_the_first_few_and_says_so() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        let many = Request {
            ssh: (0..12)
                .map(|i| SshReq {
                    target: format!("h{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let Outcome::HandedOver(note) = acquire(dir.path(), &many) else {
            panic!("handed over")
        };
        let note = note.expect("a note about the refused targets");
        assert!(note.contains("first 8 of 12"), "{note}");
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next())
            .expect("a request");
        assert_eq!(got.ssh.len(), MAX_TARGETS_PER_REQUEST);
        assert_eq!(got.ssh[7].target, "h7");
    }

    #[test]
    fn the_cap_counts_ssh_telnet_and_serial_targets_together() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        let many = Request {
            ssh: (0..5)
                .map(|i| SshReq {
                    target: format!("h{i}"),
                    ..Default::default()
                })
                .collect(),
            stream: (0..6).map(|i| format!("telnet://t{i}")).collect(),
            ..Default::default()
        };
        let Outcome::HandedOver(note) = acquire(dir.path(), &many) else {
            panic!("handed over")
        };
        assert!(note.expect("a note").contains("first 8 of 11"));
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next())
            .expect("a request");
        assert_eq!((got.ssh.len(), got.stream.len()), (5, 3));
    }

    #[test]
    fn a_request_from_an_older_launch_without_stream_tabs_still_reads() {
        let r: Request = serde_json::from_str(
            r#"{"ssh":[{"target":"h","port":null,"user":null,"identity_files":[]}]}"#,
        )
        .expect("old form");
        assert_eq!((r.ssh.len(), r.stream.len()), (1, 0));
    }

    #[test]
    fn a_lock_released_while_a_later_launch_waits_is_taken_over() {
        let dir = tempfile::tempdir().expect("dir");
        // A holder with no listener: what a child process holding a duplicate of the descriptor looks like.
        let holder = open_lock(&dir.path().join("nekoterm.lock")).expect("lock file");
        holder.try_lock().expect("lock");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(holder);
        });
        let started = Instant::now();
        assert!(
            matches!(
                acquire_with_timing(
                    dir.path(),
                    &Request::default(),
                    Duration::from_millis(1000),
                    Duration::from_millis(5),
                ),
                Outcome::Primary(_)
            ),
            "taken over once the lock is free"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = release.join();
    }

    #[test]
    fn the_challenge_proves_knowledge_of_the_token_without_revealing_it() {
        let a = challenge_response("token-one", "nonce");
        assert_eq!(a, challenge_response("token-one", "nonce"));
        assert_ne!(a, challenge_response("token-two", "nonce"));
        assert_ne!(a, challenge_response("token-one", "other nonce"));
        assert!(!a.contains("token-one") && a.len() == 64);
    }

    #[test]
    fn a_holder_that_cannot_be_reached_is_refused_not_overridden() {
        let dir = tempfile::tempdir().expect("dir");
        // Hold the lock the way a first instance does, but listen nowhere.
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dir.path().join("nekoterm.lock"))
            .expect("lock file");
        f.try_lock().expect("lock");
        let started = Instant::now();
        let Outcome::Refused(msg) = acquire_with_timing(
            dir.path(),
            &Request::default(),
            Duration::from_millis(120),
            Duration::from_millis(5),
        ) else {
            panic!("refused")
        };
        assert!(
            msg.contains("already running") && msg.contains("Nothing was opened"),
            "{msg}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(80),
            "it waited for a starting instance first"
        );
    }

    #[test]
    fn an_unusable_folder_goes_unguarded() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("afile");
        std::fs::write(&file, b"x").expect("file");
        assert!(matches!(
            acquire(&file.join("sub"), &Request::default()),
            Outcome::Unguarded(_)
        ));
    }

    #[test]
    fn requests_round_trip_through_ssh_args() {
        let a = SshArgs {
            transport: Default::default(),
            target: "h".into(),
            port: Some(2),
            user: Some("u".into()),
            identity_files: vec!["k".into()],
        };
        let back: SshArgs = SshReq::from(&a).into();
        assert_eq!(
            (
                back.target.as_str(),
                back.port,
                back.user.as_deref(),
                back.identity_files.len()
            ),
            ("h", Some(2), Some("u"), 1)
        );
    }

    /// What one raw line to a running instance is answered with.
    fn raw_answer(dir: &Path, line: &[u8]) -> String {
        let (mut conn, _token) = backend::connect(dir).expect("connect");
        let _ = backend::set_timeouts(&conn, IO_TIMEOUT);
        let _ = conn.write_all(line);
        let _ = conn.write_all(b"\n");
        read_line(&mut conn).unwrap_or_default().trim().to_string()
    }

    fn wire_json(v: u32, token: &str, open: &str) -> Vec<u8> {
        format!(r#"{{"v":{v},"token":"{token}","request":{{"ssh":[],"stream":[],"open":{open}}}}}"#)
            .into_bytes()
    }

    #[test]
    fn an_open_request_round_trips_and_is_typed_and_versioned() {
        use crate::deep_link::Open;
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        let ask = Request {
            open: vec![
                Open::Url("ssh://tester@127.0.0.1:2222".into()),
                Open::Bookmark("My server".into()),
                Open::Connect("u@h".into()),
                Open::Dir(r"C:\Users\demo".into()),
            ],
            ..Default::default()
        };
        assert!(matches!(
            acquire(dir.path(), &ask),
            Outcome::HandedOver(None)
        ));
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next())
            .expect("a request");
        assert_eq!(got, ask);
        let json = serde_json::to_string(&Wire {
            v: WIRE_VERSION,
            token: "t".into(),
            request: ask,
        })
        .expect("json");
        assert!(
            json.contains(r#""kind":"url""#) && json.contains(r#""v":2"#),
            "{json}"
        );
    }

    fn encoded(request: Request) -> String {
        serde_json::to_string(&Wire {
            v: wire_version_for(&request),
            token: "t".into(),
            request,
        })
        .expect("json")
    }

    #[test]
    fn a_request_with_nothing_to_open_is_encoded_exactly_as_the_older_version_did() {
        // The bytes an older NekoTerm sent, fixed: an older running instance accepts only v:1.
        assert_eq!(
            encoded(Request::default()),
            r#"{"v":1,"token":"t","request":{"ssh":[],"stream":[]}}"#
        );
        assert_eq!(
            encoded(Request {
                stream: vec!["telnet://h".into()],
                ..Default::default()
            }),
            r#"{"v":1,"token":"t","request":{"ssh":[],"stream":["telnet://h"]}}"#
        );
        // Something to open needs version 2.
        let with_open = encoded(Request {
            open: vec![crate::deep_link::Open::Bookmark("b".into())],
            ..Default::default()
        });
        assert!(with_open.starts_with(r#"{"v":2,"#) && with_open.contains(r#""open":["#));
        // Asking for a new window also uses version 2 and carries `new_window: true`.
        let with_new_win = encoded(Request {
            new_window: true,
            ..Default::default()
        });
        assert!(
            with_new_win.starts_with(r#"{"v":2,"#) && with_new_win.contains(r#""new_window":true"#)
        );
        // `--dir` uses version 2 too (with or without `--new-window`).
        let with_dir = encoded(Request {
            open: vec![crate::deep_link::Open::Dir("/tmp".into())],
            new_window: true,
            ..Default::default()
        });
        assert!(
            with_dir.starts_with(r#"{"v":2,"#)
                && with_dir.contains(r#""kind":"dir""#)
                && with_dir.contains(r#""new_window":true"#),
            "{with_dir}"
        );
    }

    #[test]
    fn an_older_instance_that_refuses_something_to_open_is_not_waited_for() {
        let plain = Request::default();
        let open = Request {
            open: vec![crate::deep_link::Open::Url("ssh://h".into())],
            ..Default::default()
        };
        let open_dir = Request {
            open: vec![crate::deep_link::Open::Dir("/tmp".into())],
            ..Default::default()
        };
        let new_win = Request {
            new_window: true,
            ..Default::default()
        };
        assert_eq!(
            final_refusal("not accepted\n", &open),
            Some(Refusal::OlderInstance)
        );
        assert_eq!(
            final_refusal("not accepted\n", &open_dir),
            Some(Refusal::OlderInstance)
        );
        assert_eq!(
            final_refusal("not accepted\n", &new_win),
            Some(Refusal::OlderInstance)
        );
        assert_eq!(final_refusal("not accepted", &plain), None);
        // Permanent rejections stop retries immediately while keeping their own reason text.
        assert_eq!(
            final_refusal("not accepted: the request is over its limits", &open),
            Some(Refusal::Permanent(
                "not accepted: the request is over its limits"
            ))
        );
        assert_eq!(
            final_refusal("bad request\n", &open),
            Some(Refusal::Permanent("bad request"))
        );
        assert_eq!(final_refusal("the window is closing", &open), None);
        assert!(
            OLDER_INSTANCE.contains("older version")
                && OLDER_INSTANCE.contains("Close it and start")
                && OLDER_INSTANCE.contains("--dir")
                && OLDER_INSTANCE.contains("--new-window")
        );
    }

    #[test]
    fn over_limit_hand_over_is_refused_immediately_without_spinning() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(_first) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        let over_limit = Request {
            open: (0..=MAX_OPEN_PER_REQUEST)
                .map(|i| crate::deep_link::Open::Url(format!("ssh://h{i}")))
                .collect(),
            ..Default::default()
        };
        let started = Instant::now();
        let Outcome::Refused(msg) = acquire(dir.path(), &over_limit) else {
            panic!("over-limit request must be refused")
        };
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "hand_over spun instead of stopping on permanent refusal: {:?}",
            started.elapsed()
        );
        assert!(
            msg.contains("not accepted: the request is over its limits"),
            "{msg}"
        );
    }

    #[test]
    fn a_version_1_request_without_open_still_reads() {
        let w: Wire = serde_json::from_str(
            r#"{"v":1,"token":"t","request":{"ssh":[],"stream":["telnet://h"]}}"#,
        )
        .expect("old wire");
        assert_eq!(
            (w.v, w.request.open.len(), w.request.stream.len()),
            (1, 0, 1)
        );
    }

    /// Hostile or broken hand-overs are answered with a fixed text, reach nobody, and leave the
    /// instance serving.
    #[test]
    fn malformed_oversized_and_over_limit_hand_overs_are_dropped() {
        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        let (_, real_token) = backend::connect(dir.path()).expect("connect");
        let many: String = format!(
            "[{}]",
            (0..MAX_OPEN_PER_REQUEST + 1)
                .map(|i| format!(r#"{{"kind":"url","text":"ssh://h{i}"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        let long = format!(r#"[{{"kind":"url","text":"ssh://{}"}}]"#, "a".repeat(600));
        let long_dir = format!(
            r#"[{{"kind":"dir","text":"{}"}}]"#,
            "a".repeat(crate::deep_link::MAX_DIR_LEN + 1)
        );
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("not json", b"hello there".to_vec()),
            ("empty object", b"{}".to_vec()),
            (
                "truncated",
                br#"{"v":2,"token":"x","request":{"op"#.to_vec(),
            ),
            ("binary", vec![0xff, 0xfe, 0x00, 0x01, 0x80]),
            (
                "wrong type",
                br#"{"v":"two","token":1,"request":[]}"#.to_vec(),
            ),
            ("future version", wire_json(99, &real_token, "[]")),
            ("version zero", wire_json(0, &real_token, "[]")),
            (
                "wrong token",
                wire_json(2, "not-the-token", r#"[{"kind":"url","text":"ssh://h"}]"#),
            ),
            (
                "unknown kind",
                wire_json(2, &real_token, r#"[{"kind":"run","text":"rm -rf /"}]"#),
            ),
            (
                "kind without text",
                wire_json(2, &real_token, r#"[{"kind":"url"}]"#),
            ),
            ("open not a list", wire_json(2, &real_token, r#""ssh://h""#)),
            ("too many items", wire_json(2, &real_token, &many)),
            ("over-long item", wire_json(2, &real_token, &long)),
            ("over-long dir", wire_json(2, &real_token, &long_dir)),
            ("oversized line", vec![b'a'; 200 * 1024]),
            (
                "deeply nested",
                format!("{}{}", "[".repeat(5000), "]".repeat(5000)).into_bytes(),
            ),
        ];
        for (name, line) in &cases {
            let a = raw_answer(dir.path(), line);
            assert!(
                a != "ok" && !a.starts_with("ok:"),
                "{name} must not be taken, answer {a:?}"
            );
            assert!(
                !a.contains("rm -rf") && !a.contains("not-the-token"),
                "{name}: {a}"
            );
        }
        // Nothing reached the UI side, and a valid request still goes through afterwards.
        assert!(matches!(
            acquire(dir.path(), &Request::default()),
            Outcome::HandedOver(None)
        ));
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next())
            .expect("the valid request");
        assert_eq!(got, Request::default(), "only the valid request arrived");
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(token_ok("abc", "abc") && !token_ok("abc", "abd") && !token_ok("ab", "abc"));
    }

    #[test]
    fn toggle_visor_uses_wire_version_2_and_round_trips() {
        let req = Request {
            toggle_visor: true,
            ..Default::default()
        };
        assert_eq!(wire_version_for(&req), WIRE_VERSION);
        assert_eq!(
            final_refusal("not accepted", &req),
            Some(Refusal::OlderInstance)
        );
        // Default request still stays v1 and omits toggle_visor in JSON.
        let plain = Request::default();
        assert_eq!(wire_version_for(&plain), OLDEST_WIRE_VERSION);
        let j = serde_json::to_string(&plain).expect("json");
        assert!(!j.contains("toggle_visor"), "{j}");

        let dir = tempfile::tempdir().expect("dir");
        let Outcome::Primary(mut first) = acquire(dir.path(), &Request::default()) else {
            panic!("primary")
        };
        assert!(matches!(
            acquire(dir.path(), &req),
            Outcome::HandedOver(None)
        ));
        let got = futures::executor::block_on(first.requests.as_mut().expect("listening").next())
            .expect("request");
        assert_eq!(got, req);
    }
}
