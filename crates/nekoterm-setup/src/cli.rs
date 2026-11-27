//! Command line. Portable and unit-tested.
//!
//! `/S` silent, `/uninstall`, `/dir=<path>`, `/desktop`, `/purge`. Test hooks: `/regkey=<name>`,
//! `/startmenu=<dir>`, `/desktopdir=<dir>`. Internal: `/relocated` (the uninstaller copy that runs from %TEMP%).
//! Names are case-insensitive and accept `/`, `-` or `--`.

#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub silent: bool,
    pub uninstall: bool,
    pub purge: bool,
    pub desktop: bool,
    pub relocated: bool,
    /// Internal: process id of the uninstaller that started this copy (the cleanup helper waits for it).
    pub parent: Option<u32>,
    pub help: bool,
    pub dir: Option<String>,
    pub regkey: Option<String>,
    pub startmenu: Option<String>,
    pub desktopdir: Option<String>,
    /// Test hook: replace every dialog by a pause of this many milliseconds (and a fixed answer).
    pub uitest: Option<u64>,
}

pub const USAGE: &str = "NekoTerm Setup\n\n/S              silent (no windows; errors go to the log)\n/uninstall      remove NekoTerm\n/dir=<path>     install folder (default %LOCALAPPDATA%\\Programs\\NekoTerm)\n/desktop        also create a desktop shortcut\n/purge          with /uninstall: also delete the NekoTerm database and exports\n\nExit codes: 0 done, 1 failed, 2 bad command line, 3 NekoTerm is running.\nLog: %TEMP%\\NekoTerm-Setup.log";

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
            ("relocated", false) => o.relocated = true,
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
        let o = p(&["/S", r"/DIR=C:\a b", "/desktop"]).unwrap();
        assert!(o.silent && o.desktop && !o.uninstall);
        assert_eq!(o.dir.as_deref(), Some(r"C:\a b"));
        let o = p(&["--uninstall", "-purge", "/regkey=X.1"]).unwrap();
        assert!(o.uninstall && o.purge);
        assert_eq!(o.regkey.as_deref(), Some("X.1"));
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
