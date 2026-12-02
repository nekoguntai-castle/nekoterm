//! Command line. Portable and unit-tested.
//!
//! `/S` silent, `/uninstall`, `/dir=<path>`, `/desktop`, `/purge`, `/no-os-integration`.
//! Test hooks: `/regkey=<name>`, `/startmenu=<dir>`, `/desktopdir=<dir>`, `/waittimeout=<ms>`.
//! Update flow: `/waitpid=<pid>` (wait for that process to exit first), `/relaunch` (start the
//! installed app afterwards). Internal: `/relocated` (the uninstaller copy that runs from %TEMP%).
//! Names are case-insensitive and accept `/`, `-` or `--`.

#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub silent: bool,
    pub uninstall: bool,
    pub purge: bool,
    pub desktop: bool,
    pub no_os_integration: bool,
    pub relocated: bool,
    /// Internal: process id of the uninstaller that started this copy (the cleanup helper waits for it).
    pub parent: Option<u32>,
    pub help: bool,
    /// Wait (bounded) for this process to exit before checking and installing.
    pub waitpid: Option<u32>,
    /// After a successful install, start the installed nekoterm.exe (same user, not elevated, no arguments).
    pub relaunch: bool,
    /// Test hook: the `/waitpid` wait limit in milliseconds (default `DEFAULT_WAIT_MS`).
    pub waittimeout: Option<u64>,
    pub dir: Option<String>,
    pub regkey: Option<String>,
    pub startmenu: Option<String>,
    pub desktopdir: Option<String>,
    /// Test hook: replace every dialog by a pause of this many milliseconds (and a fixed answer).
    pub uitest: Option<u64>,
}

pub const DEFAULT_WAIT_MS: u64 = 60_000;
pub const MAX_WAIT_MS: u64 = 600_000;

pub const USAGE: &str = "NekoTerm Setup\n\n/S              silent (no windows; errors go to the log)\n/uninstall      remove NekoTerm\n/dir=<path>     install folder (default %LOCALAPPDATA%\\Programs\\NekoTerm)\n/desktop        also create a desktop shortcut\n/purge          with /uninstall: also delete the NekoTerm database and exports\n/waitpid=<pid>  first wait up to 60 s for that process to exit (the in-app update)\n/relaunch       after a successful install, start the installed NekoTerm\n\nExit codes: 0 done, 1 failed, 2 bad command line, 3 NekoTerm is running, 4 timed out waiting for /waitpid.\nLog: %TEMP%\\NekoTerm-Setup.log";

/// A decimal number: ASCII digits only (no sign, no spaces, no hex), at most 10 digits.
fn digits(v: &str) -> Option<u64> {
    if v.is_empty() || v.len() > 10 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse().ok()
}

/// A registry key name: no separators, no `.` or `..`, nothing but letters, digits and . _ -.
pub fn valid_regkey(v: &str) -> bool {
    v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Options, String> {
    let mut o = Options::default();
    for a in args {
        let t = a.trim_start_matches(['/', '-']);
        if t.len() == a.len() {
            return Err(format!("unexpected argument {a:?}"));
        }
        let (name, value) = match t.split_once('=') {
            Some((n, v)) => (n.to_ascii_lowercase(), Some(v.to_string())),
            None => (t.to_ascii_lowercase(), None),
        };
        let need = |v: Option<String>| match v {
            Some(v) if !v.is_empty() => Ok(v),
            _ => Err(format!("/{name} needs a value: /{name}=<value>")),
        };
        match (name.as_str(), value.is_some()) {
            ("s" | "silent", false) => o.silent = true,
            ("uninstall", false) => o.uninstall = true,
            ("purge", false) => o.purge = true,
            ("desktop", false) => o.desktop = true,
            ("no-os-integration", false) => o.no_os_integration = true,
            ("relocated", false) => o.relocated = true,
            ("relaunch", false) => o.relaunch = true,
            ("waitpid", _) => {
                o.waitpid = Some(
                    digits(&need(value)?)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n > 0)
                        .ok_or("/waitpid needs a process id (a positive whole number)")?,
                )
            }
            ("waittimeout", _) => {
                o.waittimeout = Some(
                    digits(&need(value)?)
                        .filter(|n| (1..=MAX_WAIT_MS).contains(n))
                        .ok_or("/waittimeout needs milliseconds from 1 to 600000")?,
                )
            }
            ("parent", _) => {
                o.parent = Some(
                    need(value)?
                        .parse::<u32>()
                        .map_err(|_| "/parent needs a process id".to_string())?,
                )
            }
            ("?" | "h" | "help", false) => o.help = true,
            ("dir", _) => o.dir = Some(need(value)?),
            ("startmenu", _) => o.startmenu = Some(need(value)?),
            ("desktopdir", _) => o.desktopdir = Some(need(value)?),
            ("uitest", _) => {
                o.uitest = Some(
                    need(value)?
                        .parse::<u64>()
                        .map_err(|_| "/uitest needs milliseconds".to_string())?,
                )
            }
            ("regkey", _) => {
                let v = need(value)?;
                if !valid_regkey(&v) {
                    return Err("/regkey must start with a letter or digit and use letters, digits, . _ - only".into());
                }
                o.regkey = Some(v);
            }
            _ => return Err(format!("unknown argument {a:?}")),
        }
    }
    if o.purge && !o.uninstall {
        return Err("/purge only goes with /uninstall".into());
    }
    if (o.relaunch || o.waitpid.is_some()) && o.uninstall {
        return Err("/relaunch and /waitpid do not go with /uninstall".into());
    }
    if o.waittimeout.is_some() && o.waitpid.is_none() {
        return Err("/waittimeout only goes with /waitpid".into());
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(a: &[&str]) -> Result<Options, String> {
        parse(a.iter().map(|s| s.to_string()))
    }
    #[test]
    fn flags() {
        let o = p(&["/S", r"/DIR=C:\a b", "/desktop", "/no-os-integration"]).unwrap();
        assert!(o.silent && o.desktop && o.no_os_integration && !o.uninstall);
        assert_eq!(o.dir.as_deref(), Some(r"C:\a b"));
        let o = p(&["--uninstall", "-purge", "/regkey=X.1"]).unwrap();
        assert!(o.uninstall && o.purge);
        assert_eq!(o.regkey.as_deref(), Some("X.1"));
    }
    #[test]
    fn update_flags() {
        let o = p(&["/S", "/waitpid=1234", "/relaunch"]).unwrap();
        assert!(o.silent && o.relaunch);
        assert_eq!(o.waitpid, Some(1234));
        assert_eq!(o.waittimeout, None);
        let o = p(&["/waitpid=7", "/waittimeout=1500"]).unwrap();
        assert_eq!(o.waittimeout, Some(1500));
        for bad in [
            "/waitpid",
            "/waitpid=",
            "/waitpid=0",
            "/waitpid=-1",
            "/waitpid=+5",
            "/waitpid=abc",
            "/waitpid=12 ",
            "/waitpid=0x10",
            "/waitpid=4294967296",
            "/waitpid=99999999999",
            "/waitpid=1.5",
            "/relaunch=1",
        ] {
            assert!(p(&[bad]).is_err(), "{bad}");
        }
        assert_eq!(p(&["/waitpid=4294967295"]).unwrap().waitpid, Some(u32::MAX));
        assert!(p(&["/waittimeout=100"]).is_err());
        assert!(p(&["/waitpid=1", "/waittimeout=0"]).is_err());
        assert!(p(&["/waitpid=1", "/waittimeout=600001"]).is_err());
        assert!(p(&["/uninstall", "/relaunch"]).is_err());
        assert!(p(&["/uninstall", "/waitpid=5"]).is_err());
    }
    #[test]
    fn errors() {
        assert!(p(&["/bogus"]).is_err());
        assert!(p(&["install"]).is_err());
        assert!(p(&["/dir"]).is_err());
        assert!(p(&["/dir="]).is_err());
        assert!(p(&["/S=1"]).is_err());
        assert!(p(&["/purge"]).is_err());
        assert!(p(&[r"/regkey=a\b"]).is_err());
        assert!(p(&["/regkey=.."]).is_err());
        assert!(p(&["/regkey=."]).is_err());
        assert!(p(&["/regkey=a/b"]).is_err());
        assert!(p(&["/uitest=x"]).is_err());
        assert_eq!(p(&["/uitest=50"]).unwrap().uitest, Some(50));
    }
}
