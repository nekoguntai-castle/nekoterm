//! Session logging for tabs: which settings apply, where the file goes and what it is called,
//! and starting and stopping the core's `SessionLog` on a tab's terminal.
//!
//! The log never blocks the UI or the parser: output is queued to a writer thread (the core drops and
//! counts when the queue is full, and the tab says so once). The writer thread also creates the folder
//! and opens the file, so a slow or hung path cannot freeze the window. Typed input is logged only when
//! the settings say so, and not while the terminal hides what is typed (`terminal::InputGate`). Files
//! are created with private permissions; a folder is restricted only when NekoTerm made it.
//!
//! Setting rule (one for every tab kind): the global logging settings apply to sessions that start
//! after the change. A running session keeps its log; a reconnect or a restarted shell uses the
//! settings as they are then. "Stop logging this tab" is remembered for the tab (`LogMeta::stopped`)
//! until "Start logging" is used.

use crate::terminal::Shared;
use nekoterm_core::log::{LogConfig, SessionLog};
use nekoterm_store::model::{LogKind, LogOverrides, LogSettings};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The settings that apply to one tab: the global ones, then the bookmark's overrides.
#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    pub kind: LogKind,
    pub timestamps: bool,
    pub log_input: bool,
    pub directory: String,
    pub pattern: String,
    pub rotate_mib: u32,
    pub keep: u32,
}

pub fn effective(global: &LogSettings, ov: Option<&LogOverrides>) -> Effective {
    let o = ov.cloned().unwrap_or_default();
    Effective {
        kind: o.mode.unwrap_or(global.mode),
        timestamps: o.timestamps.unwrap_or(global.timestamps),
        log_input: o.log_input.unwrap_or(global.log_input),
        directory: global.directory.clone(),
        pattern: global.pattern.clone(),
        rotate_mib: global.rotate_mib,
        keep: global.keep,
    }
}

/// The folder logs go to when the settings name none: `logs` in NekoTerm's data folder.
pub fn default_directory() -> PathBuf {
    nekoterm_store::default_data_dir()
        .map(|d| d.join("logs"))
        .unwrap_or_else(|_| PathBuf::from("nekoterm-logs"))
}

/// The folder for these settings (`~` is expanded).
pub fn directory(e: &Effective) -> PathBuf {
    let d = e.directory.trim();
    if d.is_empty() {
        default_directory()
    } else {
        nekoterm_core::platform::expand_tilde(d)
    }
}

/// `YYYY-MM-DD` and `HHMMSS` (UTC) of a time.
pub fn date_time(t: SystemTime) -> (String, String) {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (
        format!("{y:04}-{m:02}-{d:02}"),
        format!("{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60),
    )
}

/// The longest piece one `{token}` (host, title, kind) may add to a file name.
const PART_MAX: usize = 60;
/// The longest file name stem (without the unique part and extension); well inside the 255 bytes
/// file systems allow, and long enough that a `{time}` after two long tokens survives.
const STEM_MAX: usize = 150;

/// Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`), with or without an
/// extension, cannot be file names there.
fn is_reserved_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or("").to_ascii_uppercase();
    match base.as_bytes() {
        b"CON" | b"PRN" | b"AUX" | b"NUL" => true,
        [b'C', b'O', b'M', d] | [b'L', b'P', b'T', d] => (b'1'..=b'9').contains(d),
        _ => false,
    }
}

fn sanitize(s: &str, cap: usize) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Leading and trailing dots (and the underscores that stand for spaces) are not part of a name:
    // Windows drops a trailing dot or space, and a leading dot hides the file.
    let t = t.trim_matches(|c| c == '.' || c == '_').to_string();
    let t: String = t.chars().take(cap).collect();
    // The cut can end on a dot.
    let t = t.trim_end_matches(['.', '_']).to_string();
    if t.is_empty() { "session".into() } else { t }
}

/// Make text safe as a part of a file name: letters, digits, `.`, `_`, `-`; everything else becomes
/// `_`; at most [`PART_MAX`] characters.
pub fn clean_part(s: &str) -> String {
    sanitize(s, PART_MAX)
}

/// The whole name stem: cleaned, cut, and never a Windows device name (a `_` is put in front).
fn clean_stem(s: &str) -> String {
    let t = sanitize(s, STEM_MAX);
    if is_reserved_name(&t) {
        format!("_{t}")
    } else {
        t
    }
}

/// Expand a file name pattern. Tokens: `{date}` `{time}` `{host}` `{title}` `{kind}`. Everything the
/// user did not type literally is cleaned, so a host or title can never add a path separator, and
/// whatever the pattern holds is cleaned too. The result has no extension.
pub fn expand_pattern(
    pattern: &str,
    host: &str,
    title: &str,
    kind: &str,
    now: SystemTime,
) -> String {
    let (date, time) = date_time(now);
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(j) = tail.find('}') else {
            out.push_str(tail);
            rest = "";
            break;
        };
        match &tail[1..j] {
            "date" => out.push_str(&date),
            "time" => out.push_str(&time),
            "host" => out.push_str(&clean_part(host)),
            "title" => out.push_str(&clean_part(title)),
            "kind" => out.push_str(&clean_part(kind)),
            other => {
                out.push('{');
                out.push_str(other);
                out.push('}');
            }
        }
        rest = &tail[j + 1..];
    }
    out.push_str(rest);
    clean_stem(&out)
}

/// The log file for a tab.
pub fn file_path(e: &Effective, host: &str, title: &str, kind: &str, now: SystemTime) -> PathBuf {
    let ext = if e.kind == LogKind::Raw { "raw" } else { "log" };
    directory(e).join(format!(
        "{}.{ext}",
        expand_pattern(&e.pattern, host, title, kind, now)
    ))
}

/// The core configuration for these settings.
pub fn config(e: &Effective, path: &Path) -> LogConfig {
    let mut c = LogConfig::new(path);
    if e.kind == LogKind::Text {
        c = c.text();
        if e.timestamps {
            c = c.timestamps();
        }
    }
    if e.rotate_mib > 0 {
        // Keeping no rotated file would delete the log at each rotation: at least one is kept
        // (Settings refuses 0; this covers an older stored value).
        c = c.rotate(
            u64::from(e.rotate_mib) * 1024 * 1024,
            (e.keep as usize).max(1),
        );
    }
    if e.log_input {
        c = c.log_input();
    }
    // Every session writes a file of its own: a taken name gets a short unique part. The folder
    // is created (private) by the writer thread when it is missing; one that exists is not touched.
    c.unique().create_dir()
}

/// Start the log: returns at once, the writer thread creates the folder and opens the file.
pub fn open(e: &Effective, path: &Path) -> SessionLog {
    SessionLog::open_background(config(e, path))
}

/// What a tab needs to know about logging when it is created: the settings that apply to it
/// and the names its file is built from.
#[derive(Clone, Debug, PartialEq)]
pub struct LogSpec {
    pub eff: Effective,
    pub host: String,
    pub title: String,
    pub kind: &'static str,
}

impl LogSpec {
    pub fn path(&self) -> PathBuf {
        file_path(
            &self.eff,
            &self.host,
            &self.title,
            self.kind,
            SystemTime::now(),
        )
    }

    /// Start the log this spec describes. Never blocks (see [`open`]); the file name actually used
    /// is [`SessionLog::path`].
    pub fn open(&self) -> SessionLog {
        open(&self.eff, &self.path())
    }
}

/// Where a tab's logging settings come from, kept with the tab.
#[derive(Clone, Debug, Default)]
pub struct LogMeta {
    pub overrides: Option<LogOverrides>,
    pub host: String,
    pub kind: &'static str,
    pub title: String,
    /// The user stopped logging this tab: new sessions in it do not log until it is started again.
    pub stopped: bool,
}

impl LogMeta {
    /// The spec for a new session, `None` when logging is off for it or was stopped for this tab.
    pub fn spec(&self, global: &LogSettings) -> Option<LogSpec> {
        let eff = effective(global, self.overrides.as_ref());
        (eff.kind != LogKind::Off && !self.stopped).then(|| LogSpec {
            eff,
            host: self.host.clone(),
            title: self.title.clone(),
            kind: self.kind,
        })
    }

    /// Is this tab kept out of logging that would otherwise run? True when the user stopped it
    /// (`stopped`, which a reconnect keeps) while the settings in force (global or the bookmark's
    /// own) would log it. Nothing else on screen says so, so the tab strip, the status bar and the
    /// toolbar show it until "Start logging".
    pub fn excluded(&self, global: &LogSettings) -> bool {
        self.stopped && effective(global, self.overrides.as_ref()).kind != LogKind::Off
    }

    /// The spec for "Start logging" on a running tab: the settings, with the mode text when they say off.
    pub fn spec_forced(&self, global: &LogSettings) -> LogSpec {
        let mut eff = effective(global, self.overrides.as_ref());
        if eff.kind == LogKind::Off {
            eff.kind = LogKind::Text;
        }
        LogSpec {
            eff,
            host: self.host.clone(),
            title: self.title.clone(),
            kind: self.kind,
        }
    }

    /// The folder this tab's logs go to.
    pub fn directory(&self, global: &LogSettings) -> PathBuf {
        directory(&effective(global, self.overrides.as_ref()))
    }
}

/// What the tab strip shows for a pane's recording: the live log (`REC`, a failure), else `CAST`
/// while it records an asciicast (a recording that is happening beats one that is not), else "log
/// off" for a pane that was stopped and would otherwise log.
pub fn tab_badge(status: &LogStatus, casting: bool, excluded: bool) -> Option<&'static str> {
    status
        .badge()
        .or_else(|| casting.then_some(CAST_BADGE))
        .or_else(|| excluded.then_some(STOPPED_BADGE))
}

/// The mark for a pane that records an asciicast.
pub const CAST_BADGE: &str = "\u{25cf} CAST";

/// The mark for a tab that "Stop logging this tab" keeps out of logging.
pub const STOPPED_BADGE: &str = "\u{25cb} LOG OFF";

/// Tooltip and toolbar text for that state.
pub const STOPPED_HINT: &str =
    "Logging was stopped for this tab, so nothing is recorded. Click to start logging it again.";

/// What a tab's log is doing, read from the live log handle (the one source of truth for the
/// indicators): there is no copy of this to go stale.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LogStatus {
    /// Not logging (never started, or stopped by the user).
    #[default]
    Off,
    /// Logging to this file (the planned name while the file is being opened).
    Logging(PathBuf),
    /// Logging stopped on an error: the file and the reason the engine gave.
    Failed(PathBuf, String),
}

impl LogStatus {
    pub fn of(shared: &Shared) -> LogStatus {
        use nekoterm_core::log::LogState;
        match shared.log_snapshot() {
            None => LogStatus::Off,
            Some((p, LogState::Failed(why))) => LogStatus::Failed(p, why),
            Some((p, _)) => LogStatus::Logging(p),
        }
    }

    /// The text for a tab strip or status bar, `None` when there is nothing to show.
    pub fn badge(&self) -> Option<&'static str> {
        match self {
            LogStatus::Off => None,
            LogStatus::Logging(_) => Some("\u{25cf} REC"),
            LogStatus::Failed(..) => Some("\u{26a0} LOG STOPPED"),
        }
    }

    /// The file name only (the folder is a click away: "Open the log folder").
    pub fn file_name(&self) -> Option<String> {
        match self {
            LogStatus::Off => None,
            LogStatus::Logging(p) | LogStatus::Failed(p, _) => {
                p.file_name().map(|n| n.to_string_lossy().into_owned())
            }
        }
    }
}

/// Start logging a tab's terminal. The previous log, if any, is finished first. Returns at once.
pub fn start(shared: &std::sync::Arc<Shared>, e: &Effective, path: &Path) {
    stop(shared);
    shared.attach_log(open(e, path));
}

/// Stop logging. The file is flushed and closed on a helper thread (never on the UI thread).
pub fn stop(shared: &Shared) -> Option<()> {
    shared.detach_log().map(|log| {
        let _ = std::thread::Builder::new()
            .name("log-finish".into())
            .spawn(move || {
                let _ = log.finish_timeout(Duration::from_secs(10));
            });
    })
}

/// Can other accounts read this folder? Asked off the UI thread (a share can hang); a folder that
/// does not exist yet counts as private (it is created private). Never changes anything.
pub fn dir_is_shared(dir: PathBuf) -> futures::channel::oneshot::Receiver<bool> {
    let (tx, rx) = futures::channel::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("log-dir-check".into())
        .spawn(move || {
            let _ = tx.send(nekoterm_core::platform::dir_is_shared(&dir));
        });
    rx
}

/// Open a folder in the system file manager, off the UI thread (checking a folder on a network
/// share can hang). The folder is never created or changed here. The result comes back on the
/// returned channel.
pub fn open_folder(dir: PathBuf) -> futures::channel::oneshot::Receiver<std::io::Result<()>> {
    let (tx, rx) = futures::channel::oneshot::channel();
    // If the thread cannot start, `tx` is dropped with the closure and the receiver reports it.
    let _ = std::thread::Builder::new()
        .name("open-folder".into())
        .spawn(move || {
            let r = if dir.is_dir() {
                nekoterm_core::platform::open_in_file_manager(&dir)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the folder does not exist yet (it is created when a session is first logged)",
                ))
            };
            let _ = tx.send(r);
        });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn dates_are_civil_utc() {
        assert_eq!(date_time(at(0)), ("1970-01-01".into(), "000000".into()));
        assert_eq!(
            date_time(at(951_782_400 + 3600 * 13 + 61)),
            ("2000-02-29".into(), "130101".into())
        );
        assert_eq!(date_time(at(1_795_000_000)).0, "2026-11-18");
    }

    #[test]
    fn patterns_expand_and_cannot_escape_the_folder() {
        let n = at(1_000_000_000);
        assert_eq!(
            expand_pattern("{date}_{host}", "router.example", "t", "telnet", n),
            "2001-09-09_router.example"
        );
        assert_eq!(
            expand_pattern("{kind}-{title}-{time}", "h", "my box/../x", "serial", n),
            "serial-my_box_.._x-014640"
        );
        assert_eq!(
            expand_pattern("../../etc/{host}", "h", "t", "k", n),
            "etc_h"
        );
        assert_eq!(
            expand_pattern("{host}", "/dev/ttyUSB0", "t", "serial", n),
            "dev_ttyUSB0"
        );
        assert_eq!(expand_pattern("{nope}", "h", "t", "k", n), "nope");
        assert_eq!(expand_pattern("{host", "h", "t", "k", n), "host");
        assert_eq!(expand_pattern("", "h", "t", "k", n), "session");
    }

    #[test]
    fn windows_device_names_get_a_prefix_with_or_without_an_extension() {
        let n = at(1_000_000_000);
        for dev in [
            "CON", "con", "PRN", "Aux", "NUL", "COM1", "com9", "LPT1", "lpt9", "con.txt", "COM3.x",
        ] {
            let got = expand_pattern("{host}", dev, "t", "k", n);
            assert_eq!(got, format!("_{dev}"), "{dev}");
            assert!(!is_reserved_name(&got), "{got}");
        }
        // Names that merely start like a device name are fine, and so are COM0 / COM10.
        for ok in ["console", "COM0", "COM10", "LPT", "auxiliary", "nul-x"] {
            assert_eq!(expand_pattern("{host}", ok, "t", "k", n), ok, "{ok}");
        }
        // The pattern itself can name a device.
        assert_eq!(expand_pattern("nul", "h", "t", "k", n), "_nul");
        // After the date the host is no longer the whole name.
        assert_eq!(
            expand_pattern("{date}_{host}", "con", "t", "k", n),
            "2001-09-09_con"
        );
    }

    #[test]
    fn every_token_is_cut_on_its_own_so_the_time_survives() {
        let n = at(1_000_000_000);
        let long = "h".repeat(200);
        let got = expand_pattern("{host}_{title}_{time}", &long, &long, "telnet", n);
        assert!(got.ends_with("_014640"), "{got}");
        assert_eq!(got.len(), 60 + 1 + 60 + 1 + 6);
        // The whole stem is capped as well.
        let got = expand_pattern(&"x".repeat(400), "h", "t", "k", n);
        assert_eq!(got.len(), 150);
    }

    #[test]
    fn dots_separators_and_trailing_dots_or_spaces_cannot_escape_or_vanish() {
        let n = at(1_000_000_000);
        for (host, want) in [
            ("..", "session"),
            ("../..", "session"),
            ("/etc/passwd", "etc_passwd"),
            ("C:\\Windows\\x", "C__Windows_x"),
            ("name. ", "name"),
            ("name...", "name"),
            ("name . ", "name"),
            (" . ", "session"),
            ("\u{202e}evil\u{0}\n", "evil"),
        ] {
            assert_eq!(
                expand_pattern("{host}", host, "t", "k", n),
                want,
                "{host:?}"
            );
        }
        let p = file_path(
            &effective(
                &LogSettings {
                    directory: "/tmp/x".into(),
                    ..Default::default()
                },
                None,
            ),
            "../../..//etc",
            "t",
            "k",
            n,
        );
        assert_eq!(p.parent(), Some(Path::new("/tmp/x")));
        assert!(!p.file_name().unwrap().to_string_lossy().contains(".."));
    }

    #[test]
    fn keeping_zero_rotated_files_is_never_passed_on_to_the_writer() {
        let mut e = effective(&LogSettings::default(), None);
        e.rotate_mib = 1;
        e.keep = 0;
        assert_eq!(config(&e, Path::new("/tmp/x/a.log")).keep, 1);
        assert!(config(&e, Path::new("/tmp/x/a.log")).unique);
    }

    #[test]
    fn a_stopped_tab_has_no_spec_until_it_is_started_again() {
        let g = LogSettings {
            mode: LogKind::Text,
            ..Default::default()
        };
        let mut m = LogMeta {
            host: "h".into(),
            kind: "telnet",
            title: "t".into(),
            ..Default::default()
        };
        assert!(m.spec(&g).is_some());
        m.stopped = true;
        assert!(
            m.spec(&g).is_none(),
            "the next session of this tab does not log"
        );
        m.stopped = false;
        assert!(m.spec(&g).is_some());
        // With logging off globally a forced start still works for the running session.
        let off = LogSettings::default();
        assert!(m.spec(&off).is_none());
        assert_eq!(m.spec_forced(&off).eff.kind, LogKind::Text);
    }

    #[test]
    fn a_stopped_tab_shows_it_while_logging_would_otherwise_run() {
        let on = LogSettings {
            mode: LogKind::Text,
            ..Default::default()
        };
        let off = LogSettings::default();
        let mut m = LogMeta::default();
        assert!(!m.excluded(&on), "not stopped: nothing to say");
        m.stopped = true;
        assert!(m.excluded(&on), "global logging is on and this tab is out");
        assert!(
            !m.excluded(&off),
            "logging is off anyway: a stopped tab is not news"
        );
        // The bookmark's own settings count, not only the global ones.
        m.overrides = Some(LogOverrides {
            mode: Some(LogKind::Text),
            ..Default::default()
        });
        assert!(m.excluded(&off), "its own setting would log it");
        // Start logging clears it.
        m.stopped = false;
        assert!(!m.excluded(&on));
    }

    #[test]
    fn the_badge_is_the_live_state_else_log_off_for_a_stopped_tab() {
        let rec = LogStatus::Logging(PathBuf::from("a.log"));
        assert_eq!(tab_badge(&rec, false, false), Some("\u{25cf} REC"));
        assert_eq!(
            tab_badge(&rec, false, true),
            Some("\u{25cf} REC"),
            "live wins"
        );
        assert_eq!(tab_badge(&LogStatus::Off, false, false), None);
        assert_eq!(tab_badge(&LogStatus::Off, false, true), Some(STOPPED_BADGE));
        let failed = LogStatus::Failed(PathBuf::from("a.log"), "disk".into());
        assert!(
            tab_badge(&failed, false, true).is_some_and(|b| b.contains("LOG STOPPED")),
            "a failure keeps its own badge"
        );
        // A pane that records a cast keeps CAST even when it is also stopped from logging.
        assert_eq!(tab_badge(&LogStatus::Off, true, true), Some(CAST_BADGE));
        assert_eq!(tab_badge(&LogStatus::Off, true, false), Some(CAST_BADGE));
    }

    #[test]
    fn bookmark_overrides_beat_the_global_settings() {
        let g = LogSettings {
            mode: LogKind::Text,
            timestamps: true,
            log_input: false,
            ..Default::default()
        };
        assert_eq!(effective(&g, None).kind, LogKind::Text);
        let ov = LogOverrides {
            mode: Some(LogKind::Off),
            log_input: Some(true),
            ..Default::default()
        };
        let e = effective(&g, Some(&ov));
        assert_eq!(
            (e.kind, e.timestamps, e.log_input),
            (LogKind::Off, true, true)
        );
    }

    #[test]
    fn the_extension_follows_the_mode_and_input_logging_is_opt_in() {
        let mut e = effective(
            &LogSettings {
                directory: "/tmp/x".into(),
                ..Default::default()
            },
            None,
        );
        e.kind = LogKind::Raw;
        assert!(
            file_path(&e, "h", "t", "telnet", at(0))
                .to_string_lossy()
                .ends_with(".raw")
        );
        e.kind = LogKind::Text;
        assert!(
            file_path(&e, "h", "t", "telnet", at(0))
                .to_string_lossy()
                .ends_with(".log")
        );
        assert_eq!(
            file_path(&e, "h", "t", "telnet", at(0)).parent(),
            Some(Path::new("/tmp/x"))
        );
        let c = config(&e, Path::new("/tmp/x/a.log"));
        assert_eq!(c.max_bytes, 10 * 1024 * 1024);
        assert_eq!(c.keep, 5);
    }
}
