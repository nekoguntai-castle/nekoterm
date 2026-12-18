//! The crash report: what a panic leaves behind, and the offer to send it on at the next start.
//!
//! Release builds are `panic = "abort"`: one panic on any thread ends the whole process at once.
//! Nothing can recover from it, so the only thing to do is to say what happened. [`install`]
//! (called first thing in `run`) sets a panic hook that writes one small text file into the data
//! folder before the process aborts. The next start finds it ([`pending`]) and offers it through
//! "Report a problem" (`report_ui`), where it is shown, redacted again, and copied only when the
//! person chooses. Nothing is sent anywhere.
//!
//! What the file holds: time, version, operating system, thread name, the panic message and
//! where it came from, and a backtrace when the build has one. Never command text, host names,
//! user names or paths: every line goes through the problem report's redactor before it is
//! written (the machine's own names), and again when the report dialog shows it (the saved
//! names too). The message is cut at [`MAX_MESSAGE_CHARS`].
//!
//! The Windows build has no console, so nothing here prints; the file is the only trace.
//! Everything except [`install`] is a pure function of its inputs or a plain file operation on a
//! folder it is given, and is unit tested.

use crate::report::redact::{Context, Redactor};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The file in the data folder. One report at most: a new crash replaces an unread one.
pub const FILE_NAME: &str = "crash-report.txt";

/// Longest panic message kept, in characters.
pub const MAX_MESSAGE_CHARS: usize = 300;
/// Most backtrace lines and characters kept.
pub const MAX_BACKTRACE_LINES: usize = 60;
pub const MAX_BACKTRACE_CHARS: usize = 6000;
/// Most bytes read back from the file (a file made by hand or by something else is cut).
pub const MAX_READ_BYTES: u64 = 16 * 1024;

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
    pub message: String,
    /// `file:line:column` of the panic, when known.
    pub location: Option<String>,
    pub backtrace: String,
}

/// The message cut to [`MAX_MESSAGE_CHARS`] with line breaks and other control characters turned
/// into spaces (one line, so it cannot fake a heading of the file).
pub fn clean_message(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .take(MAX_MESSAGE_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if raw.chars().count() > MAX_MESSAGE_CHARS {
        out.push('…');
    }
    out
}

/// The backtrace cut to [`MAX_BACKTRACE_LINES`] lines and [`MAX_BACKTRACE_CHARS`] characters.
pub fn clean_backtrace(raw: &str) -> String {
    let mut out = String::new();
    let mut lines = 0;
    for l in raw.lines() {
        if lines == MAX_BACKTRACE_LINES
            || out.chars().count() + l.chars().count() > MAX_BACKTRACE_CHARS
        {
            out.push_str("…\n");
            break;
        }
        out.push_str(l);
        out.push('\n');
        lines += 1;
    }
    out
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
/// through `red`.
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
        red.line(&clean_message(&info.message))
    ));
    if let Some(l) = &info.location {
        put(format!("Location: {}", red.line(l)));
    }
    if !info.backtrace.trim().is_empty() {
        put("Backtrace:".into());
        for l in clean_backtrace(&info.backtrace).lines() {
            put(format!("  {}", red.line(l)));
        }
    }
    o
}

/// Where the report is kept inside `data_dir`.
pub fn path_in(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

/// Is there a report worth offering? A file that exists and is not empty. (An empty file is
/// what a write cut short leaves; offering it would show nothing.)
pub fn should_offer(is_file: bool, len: u64) -> bool {
    is_file && len > 0
}

/// Whether `data_dir` holds a report to offer.
pub fn pending(data_dir: &Path) -> bool {
    std::fs::metadata(path_in(data_dir)).is_ok_and(|m| should_offer(m.is_file(), m.len()))
}

/// The report's lines, at most [`MAX_READ_BYTES`] of them read. `None` when there is none.
pub fn read_lines(data_dir: &Path) -> Option<Vec<String>> {
    use std::io::Read;
    if !pending(data_dir) {
        return None;
    }
    let mut buf = Vec::new();
    std::fs::File::open(path_in(data_dir))
        .ok()?
        .take(MAX_READ_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf);
    Some(text.lines().map(str::to_string).collect())
}

/// The person dismissed it or it was dealt with: remove the file. True when one was removed.
pub fn delete(data_dir: &Path) -> bool {
    std::fs::remove_file(path_in(data_dir)).is_ok()
}

/// Write the report text into `data_dir` (made when missing).
pub fn write(data_dir: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(path_in(data_dir), text)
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

/// [`delete`] in the data folder.
pub fn delete_in_data_dir() -> bool {
    nekoterm_store::default_data_dir().is_ok_and(|d| delete(&d))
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

fn payload_text(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "(no message)".to_string()
    }
}

/// The data folder the hook writes to, found once at install (the hook must not depend on
/// anything that can fail late).
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// Only the first panic of a process is written: it is the cause, later ones are what follows.
static WRITTEN: AtomicBool = AtomicBool::new(false);

/// Set the panic hook. Call once, first thing in `run`. The hook writes the report, then runs the
/// hook that was there before (the default one prints the message to the console, when there is one).
pub fn install() {
    let Ok(dir) = nekoterm_store::default_data_dir() else {
        return;
    };
    let _ = DIR.set(dir);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        if !WRITTEN.swap(true, Ordering::SeqCst) {
            if let Some(dir) = DIR.get() {
                let info = CrashInfo {
                    unix_secs: now_secs(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    os: nekoterm_core::platform::os_description(),
                    thread: std::thread::current()
                        .name()
                        .unwrap_or("unnamed")
                        .to_string(),
                    message: payload_text(p.payload()),
                    location: p
                        .location()
                        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())),
                    backtrace: std::backtrace::Backtrace::force_capture().to_string(),
                };
                // A failed write cannot be reported anywhere: the process ends next.
                let _ = write(dir, &render(&info, &machine_redactor()));
            }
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
            backtrace: "   0: main\n   1: start\n".into(),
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
    fn the_file_has_the_listed_fields_in_order() {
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
            at("Backtrace:"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{t}");
    }

    #[test]
    fn times_are_formatted_in_utc() {
        assert_eq!(utc_text(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_text(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_text(1_798_761_599), "2026-12-31 23:59:59 UTC");
    }

    #[test]
    fn a_long_message_is_cut_and_stays_one_line() {
        let m = clean_message(&format!("boom\n== Fake heading ==\r\n{}", "x".repeat(1000)));
        assert!(m.chars().count() <= MAX_MESSAGE_CHARS + 1);
        assert!(m.ends_with('…'));
        assert!(!m.contains('\n') && !m.contains('\r'));
        let mut i = info();
        i.message = "line one\nNekoTerm crash report".into();
        let t = render(&i, &red());
        assert_eq!(t.matches("NekoTerm crash report").count(), 2, "{t}");
        assert_eq!(
            t.lines().filter(|l| *l == "NekoTerm crash report").count(),
            1
        );
    }

    #[test]
    fn names_of_the_machine_never_reach_the_file() {
        let mut i = info();
        i.message = r"cannot open C:\Users\alice\secret.txt for alice on ALICE-PC".into();
        i.thread = "alice-worker".into();
        i.location = Some(r"C:\Users\alice\.cargo\registry\src\x\gpui\src\a.rs:1:2".into());
        i.backtrace = "   0: C:\\Users\\alice\\build\\main.rs".into();
        let t = render(&i, &red());
        for bad in ["alice", "ALICE", r"C:\Users"] {
            assert!(!t.contains(bad), "{bad} in\n{t}");
        }
        assert!(t.contains("secret.txt") || t.contains("<path>"), "{t}");
    }

    #[test]
    fn a_secret_in_the_message_is_removed() {
        let mut i = info();
        i.message = "login failed: password=hunter2hunter2 token: abcDEF123456".into();
        let t = render(&i, &red());
        assert!(!t.contains("hunter2") && !t.contains("abcDEF123456"), "{t}");
    }

    #[test]
    fn the_backtrace_is_cut() {
        let long: String = (0..500).map(|n| format!("  {n}: frame\n")).collect();
        let c = clean_backtrace(&long);
        assert!(c.lines().count() <= MAX_BACKTRACE_LINES + 1);
        assert!(c.ends_with("…\n"));
        assert_eq!(clean_backtrace("a\nb\n"), "a\nb\n");
        let mut i = info();
        i.backtrace = "   \n".into();
        assert!(!render(&i, &red()).contains("Backtrace:"));
    }

    #[test]
    fn a_report_is_offered_only_when_there_is_a_non_empty_file() {
        assert!(!should_offer(false, 100));
        assert!(!should_offer(true, 0));
        assert!(should_offer(true, 1));
    }

    #[test]
    fn write_then_find_read_and_delete() {
        let d = tempfile::tempdir().unwrap();
        // The data folder may not exist yet at the first crash.
        let dir = d.path().join("not-yet");
        assert!(!pending(&dir) && read_lines(&dir).is_none());
        write(&dir, &render(&info(), &red())).unwrap();
        assert!(pending(&dir));
        let lines = read_lines(&dir).unwrap();
        assert_eq!(lines[0], "NekoTerm crash report");
        assert!(delete(&dir));
        assert!(!pending(&dir) && !delete(&dir));
        // An empty file is not offered.
        std::fs::write(path_in(&dir), "").unwrap();
        assert!(!pending(&dir));
    }

    #[test]
    fn a_huge_file_is_read_only_up_to_the_limit() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(path_in(d.path()), "x".repeat(100_000)).unwrap();
        let lines = read_lines(d.path()).unwrap();
        assert_eq!(lines.concat().len() as u64, MAX_READ_BYTES);
    }

    #[test]
    fn the_hook_text_comes_from_str_and_string_payloads() {
        assert_eq!(payload_text(&"plain"), "plain");
        assert_eq!(payload_text(&String::from("owned")), "owned");
        assert_eq!(payload_text(&42u32), "(no message)");
    }
}
