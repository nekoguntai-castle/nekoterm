//! The crash report: what a panic leaves behind, and the offer to send it on at the next start.
//!
//! Release builds are `panic = "abort"`: one panic on any thread ends the whole process at once.
//! Nothing can recover from it, so the only thing to do is to say what happened. [`install`]
//! (called first thing in `run`, and only in a build that aborts on panic: a panic that is caught
//! is not a crash) sets a panic hook that writes one small text file into the data folder before
//! the process aborts. The next start finds it ([`pending`]) and offers it through "Report a
//! problem" (`report_ui`), where it is shown, redacted again, and copied only when the person
//! chooses. Nothing is sent anywhere.
//!
//! What the file holds, and nothing else: the time, the version, the operating system, the
//! thread's name, the place in the code (file and line) and a short message. This computer's
//! names (user name, home folder, host name) are removed from every line. The message is kept
//! whole only when it is a fixed text written in the code; when it was built from values (which
//! can include a host name or typed text) only the start of it, up to the first ": " (colon and space) and at
//! most [`MAX_OWNED_MESSAGE_CHARS`] characters, is kept, redacted before it is cut. Backtraces are
//! not kept (the release build has no symbols, so they say nothing).
//!
//! The file is written to a temporary name and renamed, so a report is whole or absent. The
//! Windows build has no console, so nothing here prints; the file is the only trace.
//! Everything except [`install`] is a pure function of its inputs or a plain file operation on a
//! folder it is given, and is unit tested.
//!
//! States of the report (two names in the data folder): [`FILE_NAME`] is new (the next start
//! offers it); once the problem report dialog has shown it, it is renamed to [`SEEN_NAME`] (not
//! offered again, but still shown in the dialog) until the person deletes it there.

use crate::report::redact::{Context, Redactor};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The new report in the data folder. One report at most: a new crash replaces an older one.
pub const FILE_NAME: &str = "crash-report.txt";
/// The report after the problem report dialog showed it.
pub const SEEN_NAME: &str = "crash-report.seen.txt";
const TEMP_NAME: &str = "crash-report.txt.tmp";

/// Longest fixed (literal) panic message kept, in characters.
pub const MAX_MESSAGE_CHARS: usize = 300;
/// Longest message kept when it was built from values, in characters.
pub const MAX_OWNED_MESSAGE_CHARS: usize = 80;
/// Most bytes read back from the file (a file made by hand or by something else is cut).
pub const MAX_READ_BYTES: u64 = 16 * 1024;
/// How long a second panicking thread waits for the first one's file before the process aborts.
pub const SECOND_PANIC_WAIT: Duration = Duration::from_secs(2);

/// What the start-up offer says (one brief line) and its button.
pub const OFFER_TEXT: &str = "NekoTerm closed unexpectedly last time.";
pub const ACTION: &str = "Report";

/// The facts of one panic, as plain text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashInfo {
    /// Seconds since 1970-01-01 UTC.
    pub unix_secs: u64,
    pub version: String,
    pub os: String,
    /// The thread's name, or "unnamed".
    pub thread: String,
    /// The message as it is kept (see [`kept_message`]).
    pub message: String,
    /// `file:line:column` of the panic, when known.
    pub location: Option<String>,
}

/// What a panic carried: a fixed text, a text built at run time, or something else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Payload<'a> {
    /// A `&'static str`: `panic!("literal")`.
    Literal(&'a str),
    /// A `String`: `panic!("{x}")`, `unwrap()` and `expect()` on a value.
    Owned(&'a str),
    Other,
}

/// Control characters turned into spaces, cut to `max` characters (marked with an ellipsis).
fn one_line(raw: &str, max: usize) -> String {
    let mut out: String = raw
        .chars()
        .take(max)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if raw.chars().count() > max {
        out.push('…');
    }
    out
}

/// The message to keep. A literal is kept (redacted, then cut to [`MAX_MESSAGE_CHARS`]). A text
/// built at run time can hold a host name or typed text: it is redacted first, and then only its
/// start up to the first ": " (colon and space), at most [`MAX_OWNED_MESSAGE_CHARS`] characters, is kept.
pub fn kept_message(p: Payload<'_>, red: &Redactor) -> String {
    match p {
        Payload::Literal(s) => one_line(&red.line(s), MAX_MESSAGE_CHARS),
        Payload::Owned(s) => {
            let whole = red.line(s);
            let head = whole.split(": ").next().unwrap_or("");
            one_line(head.trim_end(), MAX_OWNED_MESSAGE_CHARS)
        }
        Payload::Other => "(no message)".to_string(),
    }
}

/// A time as `YYYY-MM-DD HH:MM:SS UTC`.
pub fn utc_text(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    // Civil date from days since 1970-01-01 (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The text of the file. Every line that did not come from this code's own fixed words goes
/// through `red` (the message was already handled by [`kept_message`]).
pub fn render(info: &CrashInfo, red: &Redactor) -> String {
    let mut o = String::new();
    let mut put = |l: String| {
        o.push_str(&l);
        o.push('\n');
    };
    put("NekoTerm crash report".into());
    put(format!("Time: {}", utc_text(info.unix_secs)));
    put(format!("Version: {}", red.line(&info.version)));
    put(format!("OS: {}", red.line(&info.os)));
    put(format!("Thread: {}", red.line(&info.thread)));
    put(format!(
        "Message: {}",
        red.line(&one_line(&info.message, MAX_MESSAGE_CHARS))
    ));
    if let Some(l) = &info.location {
        put(format!("Location: {}", red.line(l)));
    }
    o
}

/// Whether the hook writes at all: only a build that aborts on panic. Where panics unwind (the
/// test and development profiles) a panic can be caught, and a report would offer a crash that
/// did not happen.
pub fn writes_reports(abort_on_panic: bool) -> bool {
    abort_on_panic
}

fn new_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

fn seen_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SEEN_NAME)
}

/// Is there a report worth offering? A file that exists and is not empty.
pub fn should_offer(is_file: bool, len: u64) -> bool {
    is_file && len > 0
}

/// Whether `data_dir` holds a new report: the start-up offer is for this one only.
pub fn pending(data_dir: &Path) -> bool {
    std::fs::metadata(new_path(data_dir)).is_ok_and(|m| should_offer(m.is_file(), m.len()))
}

/// The report's lines (the new one, else the one already shown), at most [`MAX_READ_BYTES`] of
/// them read. `None` when there is none.
pub fn read_lines(data_dir: &Path) -> Option<Vec<String>> {
    use std::io::Read;
    for p in [new_path(data_dir), seen_path(data_dir)] {
        let Ok(m) = std::fs::metadata(&p) else {
            continue;
        };
        if !should_offer(m.is_file(), m.len()) {
            continue;
        }
        let mut buf = Vec::new();
        let read = std::fs::File::open(&p)
            .and_then(|f| f.take(MAX_READ_BYTES).read_to_end(&mut buf))
            .is_ok();
        if read {
            return Some(
                String::from_utf8_lossy(&buf)
                    .lines()
                    .map(str::to_string)
                    .collect(),
            );
        }
    }
    None
}

/// The problem report dialog showed the new report: it is not offered at start-up again, and it
/// stays readable in the dialog until deleted. True when a new report was marked.
pub fn mark_seen(data_dir: &Path) -> bool {
    pending(data_dir) && std::fs::rename(new_path(data_dir), seen_path(data_dir)).is_ok()
}

/// The person deleted it: both names go. True when a file was removed.
pub fn delete(data_dir: &Path) -> bool {
    let a = std::fs::remove_file(new_path(data_dir)).is_ok();
    let b = std::fs::remove_file(seen_path(data_dir)).is_ok();
    a || b
}

/// Write the report text into `data_dir` (made when missing) as a new report: to a temporary
/// name first and then renamed, so it is whole or absent. An older report of any state goes.
pub fn write(data_dir: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let tmp = data_dir.join(TEMP_NAME);
    std::fs::write(&tmp, text)?;
    let _ = std::fs::remove_file(seen_path(data_dir));
    std::fs::rename(&tmp, new_path(data_dir)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Wait until `done` is set, at most `limit`. True when it was set.
pub fn wait_for(done: &AtomicBool, limit: Duration) -> bool {
    let start = std::time::Instant::now();
    while !done.load(Ordering::SeqCst) {
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Only one window offers the report per start.
static OFFERED: AtomicBool = AtomicBool::new(false);

/// True for the first caller only.
pub fn claim_offer() -> bool {
    !OFFERED.swap(true, Ordering::SeqCst)
}

/// Give the claim back (the window that held it went away before it could show the offer).
pub fn release_offer() {
    OFFERED.store(false, Ordering::SeqCst);
}

/// [`pending`] in the data folder (a file check: call it off the UI thread).
pub fn pending_in_data_dir() -> bool {
    nekoterm_store::default_data_dir().is_ok_and(|d| pending(&d))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The redactor for this machine's own names (home folder, account, host).
fn machine_redactor() -> Redactor {
    let mut c = Context::default();
    c.home_dirs
        .extend(nekoterm_core::platform::home_dir().map(|h| h.display().to_string()));
    c.user_names.push(nekoterm_core::platform::user_name());
    c.hosts.push(nekoterm_core::platform::local_hostname());
    Redactor::new(c)
}

fn payload_of(p: &(dyn std::any::Any + Send)) -> Payload<'_> {
    if let Some(s) = p.downcast_ref::<&'static str>() {
        Payload::Literal(s)
    } else if let Some(s) = p.downcast_ref::<String>() {
        Payload::Owned(s)
    } else {
        Payload::Other
    }
}

/// The data folder the hook writes to, found once at install (the hook must not depend on
/// anything that can fail late).
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// Only the first panic of a process is written: it is the cause, later ones are what follows.
static CLAIMED: AtomicBool = AtomicBool::new(false);
/// The first panic's file is written (or could not be).
static DONE: AtomicBool = AtomicBool::new(false);

/// Set the panic hook. Call once, first thing in `run`. The hook writes the report, then runs the
/// hook that was there before (the default one prints the message to the console, when there is
/// one). A second panicking thread waits briefly for the first one's file, so the process does
/// not abort halfway through writing it.
pub fn install() {
    if !writes_reports(cfg!(panic = "abort")) {
        return;
    }
    let Ok(dir) = nekoterm_store::default_data_dir() else {
        return;
    };
    let _ = DIR.set(dir);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        if CLAIMED.swap(true, Ordering::SeqCst) {
            wait_for(&DONE, SECOND_PANIC_WAIT);
        } else {
            if let Some(dir) = DIR.get() {
                let red = machine_redactor();
                let info = CrashInfo {
                    unix_secs: now_secs(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    os: nekoterm_core::platform::os_description(),
                    thread: std::thread::current()
                        .name()
                        .unwrap_or("unnamed")
                        .to_string(),
                    message: kept_message(payload_of(p.payload()), &red),
                    location: p
                        .location()
                        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())),
                };
                // A failed write cannot be reported anywhere: the process ends next.
                let _ = write(dir, &render(&info, &red));
            }
            DONE.store(true, Ordering::SeqCst);
        }
        previous(p);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> CrashInfo {
        CrashInfo {
            unix_secs: 1_766_000_000,
            version: "0.2.1".into(),
            os: "Windows 11 (build 28000)".into(),
            thread: "pane-reader".into(),
            message: "index out of bounds".into(),
            location: Some("crates/nekoterm-core/src/pty/mod.rs:10:5".into()),
        }
    }

    fn red() -> Redactor {
        Redactor::new(Context {
            user_names: vec!["alice".into()],
            home_dirs: vec![r"C:\Users\alice".into()],
            hosts: vec!["ALICE-PC".into()],
            bookmark_titles: vec![],
        })
    }

    #[test]
    fn the_file_has_the_listed_fields_in_order_and_nothing_else() {
        let t = render(&info(), &red());
        let at = |needle: &str| t.find(needle).unwrap_or_else(|| panic!("{needle} in\n{t}"));
        let order = [
            at("NekoTerm crash report"),
            at("Time: 2025-12-17 19:33:20 UTC"),
            at("Version: 0.2.1"),
            at("OS: Windows 11 (build 28000)"),
            at("Thread: pane-reader"),
            at("Message: index out of bounds"),
            at("Location: crates/nekoterm-core/src/pty/mod.rs:10:5"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{t}");
        assert_eq!(t.lines().count(), 7, "{t}");
        assert!(!t.contains("Backtrace"));
    }

    #[test]
    fn times_are_formatted_in_utc() {
        assert_eq!(utc_text(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_text(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_text(1_798_761_599), "2026-12-31 23:59:59 UTC");
    }

    #[test]
    fn a_literal_message_is_kept_whole_but_redacted_and_cut() {
        let r = red();
        assert_eq!(
            kept_message(Payload::Literal("slot: index out of range"), &r),
            "slot: index out of range"
        );
        let m = kept_message(Payload::Literal(&"x".repeat(1000)), &r);
        assert!(m.chars().count() <= MAX_MESSAGE_CHARS + 1 && m.ends_with('…'));
        let m = kept_message(Payload::Literal("path C:\\Users\\alice\\f on ALICE-PC"), &r);
        assert!(!m.contains("alice") && !m.contains("ALICE"), "{m}");
    }

    #[test]
    fn a_built_message_keeps_only_its_start_up_to_the_first_colon() {
        let r = red();
        // `unwrap()` on an Err: everything from the first ": " on (the value: a host, typed text) is dropped.
        let m = kept_message(
            Payload::Owned(
                "called `Result::unwrap()` on an `Err` value: connect to db.corp.example failed",
            ),
            &r,
        );
        assert_eq!(m, "called `Result::unwrap()` on an `Err` value");
        // No colon: cut at 80 characters.
        let m = kept_message(Payload::Owned(&"word ".repeat(100)), &r);
        assert!(m.chars().count() <= MAX_OWNED_MESSAGE_CHARS + 1 && m.ends_with('…'));
        // Redacted before it is cut: a name that straddles the cut cannot survive half-removed.
        let long = format!(
            "{} ALICE-PC secret",
            "a".repeat(MAX_OWNED_MESSAGE_CHARS - 3)
        );
        let m = kept_message(Payload::Owned(&long), &r);
        assert!(!m.contains("ALICE") && !m.contains("PC"), "{m}");
        assert_eq!(kept_message(Payload::Other, &r), "(no message)");
    }

    #[test]
    fn a_message_stays_one_line() {
        let r = red();
        let m = kept_message(Payload::Literal("boom\n== Fake heading ==\r\nmore"), &r);
        assert!(!m.contains('\n') && !m.contains('\r'));
        let mut i = info();
        i.message = "line one\nNekoTerm crash report".into();
        let t = render(&i, &r);
        assert_eq!(
            t.lines().filter(|l| *l == "NekoTerm crash report").count(),
            1,
            "{t}"
        );
    }

    #[test]
    fn names_of_the_machine_never_reach_the_file() {
        let mut i = info();
        i.message = r"cannot open C:\Users\alice\secret.txt for alice on ALICE-PC".into();
        i.thread = "alice-worker".into();
        i.location = Some(r"C:\Users\alice\.cargo\registry\src\x\gpui\src\a.rs:1:2".into());
        let t = render(&i, &red());
        for bad in ["alice", "ALICE", r"C:\Users"] {
            assert!(!t.contains(bad), "{bad} in\n{t}");
        }
    }

    #[test]
    fn a_secret_in_a_literal_message_is_removed() {
        let m = kept_message(
            Payload::Literal("login failed password=hunter2hunter2 token abcDEF123456"),
            &red(),
        );
        assert!(!m.contains("hunter2"), "{m}");
    }

    #[test]
    fn only_a_build_that_aborts_writes_reports() {
        assert!(writes_reports(true));
        assert!(!writes_reports(false));
    }

    #[test]
    fn a_report_is_offered_only_when_there_is_a_non_empty_file() {
        assert!(!should_offer(false, 100));
        assert!(!should_offer(true, 0));
        assert!(should_offer(true, 1));
    }

    #[test]
    fn write_find_read_mark_seen_and_delete() {
        let d = tempfile::tempdir().unwrap();
        // The data folder may not exist yet at the first crash.
        let dir = d.path().join("not-yet");
        assert!(!pending(&dir) && read_lines(&dir).is_none() && !mark_seen(&dir));
        write(&dir, &render(&info(), &red())).unwrap();
        assert!(pending(&dir));
        assert!(!dir.join(TEMP_NAME).exists(), "the temporary file was left");
        assert_eq!(read_lines(&dir).unwrap()[0], "NekoTerm crash report");
        // Shown in the dialog: not offered again, still readable.
        assert!(mark_seen(&dir));
        assert!(!pending(&dir) && !mark_seen(&dir));
        assert_eq!(read_lines(&dir).unwrap()[0], "NekoTerm crash report");
        // A new crash replaces the seen one and is offered.
        write(&dir, "NekoTerm crash report\nnew\n").unwrap();
        assert!(pending(&dir) && !dir.join(SEEN_NAME).exists());
        assert_eq!(read_lines(&dir).unwrap()[1], "new");
        assert!(mark_seen(&dir));
        assert!(delete(&dir));
        assert!(read_lines(&dir).is_none() && !delete(&dir));
        // An empty file is not offered.
        std::fs::write(new_path(&dir), "").unwrap();
        assert!(!pending(&dir) && read_lines(&dir).is_none());
    }

    #[test]
    fn a_huge_file_is_read_only_up_to_the_limit() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(new_path(d.path()), "x".repeat(100_000)).unwrap();
        let lines = read_lines(d.path()).unwrap();
        assert_eq!(lines.concat().len() as u64, MAX_READ_BYTES);
    }

    #[test]
    fn a_second_panic_waits_for_the_first_files_flag_but_not_forever() {
        let done = AtomicBool::new(true);
        assert!(wait_for(&done, Duration::from_millis(50)));
        let never = AtomicBool::new(false);
        let t = std::time::Instant::now();
        assert!(!wait_for(&never, Duration::from_millis(60)));
        assert!(t.elapsed() >= Duration::from_millis(60));
        // Set from another thread while waiting.
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            f2.store(true, Ordering::SeqCst);
        });
        assert!(wait_for(&flag, Duration::from_secs(2)));
        h.join().unwrap();
    }

    #[test]
    fn the_payload_kinds_are_told_apart() {
        assert_eq!(payload_of(&"plain"), Payload::Literal("plain"));
        assert_eq!(payload_of(&String::from("owned")), Payload::Owned("owned"));
        assert_eq!(payload_of(&42u32), Payload::Other);
    }
}
