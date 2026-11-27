//! Session logging for tabs: which settings apply, where the file goes and what it is called,
//! and starting and stopping the core's `SessionLog` on a tab's terminal.
//!
//! The log never blocks the UI or the parser: output is queued to a writer thread (the core drops and
//! counts when the queue is full, and the tab says so once). Typed input is logged only when the
//! settings say so (it captures passwords typed at prompts that do not echo). Files are created with
//! private permissions in a directory that is created private as well.

use crate::terminal::Shared;
use nekoterm_core::log::{LogConfig, SessionLog};
use nekoterm_store::model::{LogKind, LogOverrides, LogSettings};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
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

/// Make text safe as a part of a file name: letters, digits, `.`, `_`, `-`; everything else becomes `_`.
pub fn clean_part(s: &str) -> String {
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
    let t = t.trim_matches(|c| c == '.' || c == '_').to_string();
    let t: String = t.chars().take(60).collect();
    if t.is_empty() { "session".into() } else { t }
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
    clean_part(&out)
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
        c = c.rotate(u64::from(e.rotate_mib) * 1024 * 1024, e.keep as usize);
    }
    if e.log_input {
        c = c.log_input();
    }
    c
}

/// Create the log directory (private) and open the log.
pub fn open(e: &Effective, path: &Path) -> std::io::Result<SessionLog> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        nekoterm_core::platform::restrict_dir(dir);
    }
    SessionLog::open(config(e, path))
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

    /// Open the log this spec describes (private directory and file).
    pub fn open(&self) -> std::io::Result<(SessionLog, PathBuf)> {
        let path = self.path();
        open(&self.eff, &path).map(|l| (l, path))
    }
}

/// Where a tab's logging settings come from, kept with the tab.
#[derive(Clone, Debug, Default)]
pub struct LogMeta {
    pub overrides: Option<LogOverrides>,
    pub host: String,
    pub kind: &'static str,
    pub title: String,
}

impl LogMeta {
    /// The spec for a new session, `None` when logging is off for it.
    pub fn spec(&self, global: &LogSettings) -> Option<LogSpec> {
        let eff = effective(global, self.overrides.as_ref());
        (eff.kind != LogKind::Off).then(|| LogSpec {
            eff,
            host: self.host.clone(),
            title: self.title.clone(),
            kind: self.kind,
        })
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

/// Start logging a tab's terminal. The previous log, if any, is finished first.
pub fn start(shared: &Shared, e: &Effective, path: &Path) -> std::io::Result<()> {
    stop(shared);
    let log = open(e, path)?;
    *shared
        .log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(log);
    shared.logging.store(true, Ordering::SeqCst);
    Ok(())
}

/// Stop logging. The file is flushed and closed on a helper thread (never on the UI thread).
pub fn stop(shared: &Shared) -> Option<()> {
    shared.logging.store(false, Ordering::SeqCst);
    let log = shared
        .log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()?;
    let _ = std::thread::Builder::new()
        .name("log-finish".into())
        .spawn(move || {
            let _ = log.finish_timeout(Duration::from_secs(10));
        });
    Some(())
}

/// Open a folder in the system file manager.
pub fn open_folder(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    nekoterm_core::platform::restrict_dir(dir);
    #[cfg(target_os = "windows")]
    let prog = "explorer";
    #[cfg(target_os = "macos")]
    let prog = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let prog = "xdg-open";
    std::process::Command::new(prog)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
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
