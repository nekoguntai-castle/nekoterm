//! The command line of the launcher forms: `nekoterm [URL]`, `--bookmark`, `--connect`,
//! `--dir`, `--help`, `--version`, and `--` to end options. A pure parser: it opens nothing and
//! prints nothing; `main` acts on the result.
//!
//! Nothing here can carry a password, a key passphrase, a command to run on the remote host or a
//! ProxyCommand: the only values are a link, a bookmark name, a `user@host[:port]` and a local
//! directory path, all held to the strict forms of [`crate::deep_link`]. Error messages are one
//! line and never repeat the argument they refuse (it may hold a password someone typed by mistake).
//!
//! The older forms (`nekoterm ssh ...`, `telnet`, `serial`, `--selftest`) are handled by `main`
//! before this parser is used.

use crate::deep_link::{self, Open};
use std::fmt;

#[derive(Debug, PartialEq, Eq)]
pub enum Cli {
    Help,
    Version,
    License,
    ThirdParty,
    /// Run a headless read-only stdio MCP JSON-RPC 2.0 server (`nekoterm --mcp`).
    Mcp,
    /// Start (or hand over to the running instance) with at most one thing to open.
    Run {
        open: Option<Open>,
        new_window: bool,
        toggle_visor: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum CliError {
    /// An option NekoTerm does not have. `Some` holds it only when it is a plain `--name`.
    UnknownOption(Option<String>),
    MissingValue(&'static str),
    /// More than one of a link, `--bookmark` and `--connect`, or two links.
    OnlyOne,
    /// A refused value; the text says why, never what.
    Refused(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CliError::UnknownOption(Some(o)) => write!(f, "unknown option {o} (see --help)"),
            CliError::UnknownOption(None) => write!(f, "unknown option (see --help)"),
            CliError::MissingValue(o) => write!(f, "{o} needs a value"),
            CliError::OnlyOne => write!(
                f,
                "give one thing to open: a link, --bookmark, --connect or --dir (see --help)"
            ),
            CliError::Refused(why) => write!(f, "{why}"),
        }
    }
}

pub const HELP: &str = "\
usage: nekoterm [--new-window] [URL]
       nekoterm [--new-window] --bookmark <name-or-id>
       nekoterm [--new-window] --connect <user@host[:port]>
       nekoterm [--new-window] --dir <path>
       nekoterm --toggle-visor
       nekoterm ssh [--mosh | --et] [-p port] [-l user] [-i identity-file] <[user@]host[:port] | config-alias>
       nekoterm telnet <host[:port]>
       nekoterm serial <port> [baud]
       nekoterm --mcp
       nekoterm --selftest <output-dir>

  URL                  ssh://[user@]host[:port], sftp://[user@]host[:port],
                       telnet://host[:port], rdp://[user@]host[:port], or vnc://host[:port].
                       A link comes from outside NekoTerm, so the window asks before it connects
                       (default: Cancel).
  --new-window         open a new NekoTerm window instead of reusing an existing one
  --toggle-visor       toggle the drop-down visor terminal window (bind to an OS global hotkey)
  --bookmark <name>    open a saved bookmark (its exact title, or its id)
  --connect <target>   connect over SSH to user@host[:port]
  --mosh, --et         with `ssh`: a Mosh or Eternal Terminal session, started over SSH
  --dir <path>         open a local shell in the given folder
  --mcp                run a read-only stdio MCP server (no GUI, zero secrets)
  --                   end of options
  -h, --help           show this help and exit
  -V, --version        show the version and exit
  --license            show the licence text and its required notice, and exit
  --third-party        show the licences of the third-party code in this program, and exit

Passwords, key passphrases, commands to run and proxy commands cannot be given on the command
line or in a link; NekoTerm asks for them itself. If NekoTerm is already running for this
profile, the request is handed to that window (or opens a new window with --new-window).
";

pub fn version_text() -> String {
    let v = format!("nekoterm {}", env!("CARGO_PKG_VERSION"));
    match crate::update::hooks_banner() {
        Some(b) => format!("{v} ({b})"),
        None => v,
    }
}

/// The repo's `LICENSE` file itself (terms, URL and the `Required Notice:` line), no second copy.
pub const LICENSE_TEXT: &str = include_str!("../../../LICENSE");

/// Printed after the licence text, so a user of the single-file portable exe finds the rest.
pub const LICENSE_POINTER: &str =
    "\nThe licences of the third-party code in NekoTerm: run `nekoterm --third-party`.\n";

/// The notices of every Rust crate in the Windows builds, written by
/// `scripts/windows/gen-third-party.ps1` (about 1 MB; embedded in Windows builds only).
#[cfg(windows)]
const THIRD_PARTY_RUST: &str =
    include_str!("../../../packaging/windows/licenses/THIRD-PARTY-RUST.txt");

/// What `--third-party` prints. The portable exe uses the console built into Windows, so it has no
/// ConPTY components to give notices for; those are in the installer package (`licenses\`).
pub fn third_party_text() -> String {
    #[cfg(windows)]
    {
        format!(
            "{THIRD_PARTY_RUST}\n\nThe installer package also holds ConPTY-NOTICE.txt and ConPTY-MIT-LICENSE.txt\n(Microsoft conpty.dll and OpenConsole.exe, which this program does not contain).\n"
        )
    }
    #[cfg(not(windows))]
    {
        "The list of third-party Rust crates is built into the Windows programs.\nFor this platform see docs/licences.md in the NekoTerm source.\n".to_string()
    }
}

fn plain_option_name(a: &str) -> Option<String> {
    let ok = a.len() <= 24
        && a.starts_with("--")
        && a.len() > 2
        && a[2..].bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
    ok.then(|| a.to_string())
}

fn refuse(e: impl fmt::Display) -> CliError {
    CliError::Refused(e.to_string())
}

/// Parse the arguments after the program name.
pub fn parse<I, S>(args: I) -> Result<Cli, CliError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let mut open: Option<Open> = None;
    let mut mcp = false;
    let mut new_window = false;
    let mut toggle_visor = false;
    let set = |o: Open, open: &mut Option<Open>, mcp: bool| -> Result<(), CliError> {
        if mcp || open.is_some() {
            return Err(CliError::OnlyOne);
        }
        *open = Some(o);
        Ok(())
    };
    let mut options_ended = false;
    while let Some(a) = it.next() {
        let a = a.as_ref();
        if options_ended || !a.starts_with('-') || a == "-" {
            set(Open::Url(checked_url(a)?), &mut open, mcp)?;
            continue;
        }
        // `--name=value` is the same as `--name value`.
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a, None),
        };
        match name {
            "--" if inline.is_none() => options_ended = true,
            "-h" | "--help" if inline.is_none() => return Ok(Cli::Help),
            "-V" | "--version" if inline.is_none() => return Ok(Cli::Version),
            "--license" if inline.is_none() => return Ok(Cli::License),
            "--third-party" if inline.is_none() => return Ok(Cli::ThirdParty),
            "--mcp" if inline.is_none() => {
                if open.is_some() || toggle_visor {
                    return Err(CliError::OnlyOne);
                }
                mcp = true;
            }
            "--new-window" if inline.is_none() => new_window = true,
            "--toggle-visor" if inline.is_none() => {
                if mcp {
                    return Err(CliError::OnlyOne);
                }
                toggle_visor = true;
            }
            "--bookmark" => {
                let v = match inline {
                    Some(v) => v,
                    None => it
                        .next()
                        .map(|s| s.as_ref().to_string())
                        .ok_or(CliError::MissingValue("--bookmark"))?,
                };
                deep_link::check_bookmark_name(&v).map_err(refuse)?;
                set(Open::Bookmark(v), &mut open, mcp)?;
            }
            "--connect" => {
                let v = match inline {
                    Some(v) => v,
                    None => it
                        .next()
                        .map(|s| s.as_ref().to_string())
                        .ok_or(CliError::MissingValue("--connect"))?,
                };
                deep_link::parse_connect(&v).map_err(|e| refuse(format!("--connect: {e}")))?;
                set(Open::Connect(v), &mut open, mcp)?;
            }
            "--dir" => {
                let v = match inline {
                    Some(v) => v,
                    None => it
                        .next()
                        .map(|s| s.as_ref().to_string())
                        .ok_or(CliError::MissingValue("--dir"))?,
                };
                let dir =
                    deep_link::check_dir_path(&v).map_err(|e| refuse(format!("--dir: {e}")))?;
                set(Open::Dir(dir), &mut open, mcp)?;
            }
            _ => {
                // An option that was not understood might be a password typed into the wrong
                // place (`--password=...`): it is never echoed unless it is a plain `--name`.
                return Err(CliError::UnknownOption(plain_option_name(name)));
            }
        }
    }
    if mcp {
        Ok(Cli::Mcp)
    } else {
        Ok(Cli::Run {
            open,
            new_window,
            toggle_visor,
        })
    }
}

fn checked_url(a: &str) -> Result<String, CliError> {
    deep_link::parse_url(a).map_err(|e| refuse(format!("not opened: {e}")))?;
    Ok(a.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Cli, CliError> {
        parse(args.iter().copied())
    }
    fn refused(args: &[&str]) -> CliError {
        match p(args) {
            Ok(c) => panic!("{args:?} should be refused, got {c:?}"),
            Err(e) => e,
        }
    }

    fn run(open: Option<Open>, new_window: bool) -> Cli {
        Cli::Run {
            open,
            new_window,
            toggle_visor: false,
        }
    }

    #[test]
    fn toggle_visor_accepted_and_mutually_exclusive_with_mcp() {
        assert_eq!(
            p(&["--toggle-visor"]),
            Ok(Cli::Run {
                open: None,
                new_window: false,
                toggle_visor: true,
            })
        );
        assert_eq!(
            refused(&["--toggle-visor=1"]),
            CliError::UnknownOption(Some("--toggle-visor".into()))
        );
        assert_eq!(refused(&["--toggle-visor", "--mcp"]), CliError::OnlyOne);
        assert_eq!(refused(&["--mcp", "--toggle-visor"]), CliError::OnlyOne);
        assert!(HELP.contains("--toggle-visor"));
    }

    #[test]
    fn accepted_forms() {
        assert_eq!(p(&[]), Ok(run(None, false)));
        assert_eq!(p(&["--new-window"]), Ok(run(None, true)));
        assert_eq!(
            p(&["--new-window", "ssh://u@h:22"]),
            Ok(run(Some(Open::Url("ssh://u@h:22".into())), true))
        );
        assert_eq!(
            p(&["--bookmark", "My server", "--new-window"]),
            Ok(run(Some(Open::Bookmark("My server".into())), true))
        );
        assert_eq!(p(&["--help"]), Ok(Cli::Help));
        assert_eq!(p(&["-h"]), Ok(Cli::Help));
        assert_eq!(p(&["--version"]), Ok(Cli::Version));
        assert_eq!(p(&["-V"]), Ok(Cli::Version));
        assert_eq!(p(&["--license"]), Ok(Cli::License));
        assert_eq!(p(&["--third-party"]), Ok(Cli::ThirdParty));
        assert_eq!(p(&["--mcp"]), Ok(Cli::Mcp));
        assert_eq!(
            p(&["ssh://u@h:22"]),
            Ok(run(Some(Open::Url("ssh://u@h:22".into())), false))
        );
        assert_eq!(
            p(&["sftp://u@h:2222"]),
            Ok(run(Some(Open::Url("sftp://u@h:2222".into())), false))
        );
        assert_eq!(
            p(&["--new-window", "sftp://files.example"]),
            Ok(run(Some(Open::Url("sftp://files.example".into())), true))
        );
        assert_eq!(
            p(&["telnet://h"]),
            Ok(run(Some(Open::Url("telnet://h".into())), false))
        );
        assert_eq!(
            p(&["--bookmark", "My server"]),
            Ok(run(Some(Open::Bookmark("My server".into())), false))
        );
        assert_eq!(
            p(&["--bookmark=abc"]),
            Ok(run(Some(Open::Bookmark("abc".into())), false))
        );
        assert_eq!(
            p(&["--connect", "u@h:2200"]),
            Ok(run(Some(Open::Connect("u@h:2200".into())), false))
        );
        assert_eq!(
            p(&["--connect=h"]),
            Ok(run(Some(Open::Connect("h".into())), false))
        );
        assert_eq!(
            p(&["--dir", r"C:\Users\demo"]),
            Ok(run(Some(Open::Dir(r"C:\Users\demo".into())), false))
        );
        assert_eq!(
            p(&[r"--dir=C:\."]),
            Ok(run(Some(Open::Dir(r"C:\".into())), false))
        );
        assert_eq!(
            p(&["--new-window", "--dir", "/tmp/work/."]),
            Ok(run(Some(Open::Dir("/tmp/work".into())), true))
        );
        // `--` ends options: what follows is a link even if it looked like an option.
        assert_eq!(
            p(&["--", "ssh://h"]),
            Ok(run(Some(Open::Url("ssh://h".into())), false))
        );
        // Help after the options still wins when it comes before `--`.
        assert_eq!(p(&["--help", "--bogus"]), Ok(Cli::Help));
        assert_eq!(p(&["--new-window", "--help"]), Ok(Cli::Help));
    }

    #[test]
    fn refused_forms() {
        assert_eq!(
            refused(&["--new-window=1"]),
            CliError::UnknownOption(Some("--new-window".into()))
        );
        assert_eq!(
            refused(&["--bogus"]),
            CliError::UnknownOption(Some("--bogus".into()))
        );
        assert_eq!(refused(&["-x"]), CliError::UnknownOption(None));
        assert_eq!(
            refused(&["--bookmark"]),
            CliError::MissingValue("--bookmark")
        );
        assert_eq!(refused(&["--connect"]), CliError::MissingValue("--connect"));
        assert_eq!(refused(&["--dir"]), CliError::MissingValue("--dir"));
        assert_eq!(
            refused(&["--bookmark", "a", "--connect", "h"]),
            CliError::OnlyOne
        );
        assert_eq!(refused(&["--dir", "/tmp", "ssh://a"]), CliError::OnlyOne);
        assert_eq!(
            refused(&["--bookmark", "a", "--dir", "/tmp"]),
            CliError::OnlyOne
        );
        assert_eq!(
            refused(&["--connect", "h", "--dir", "/tmp"]),
            CliError::OnlyOne
        );
        assert_eq!(refused(&["--dir", "/tmp", "--mcp"]), CliError::OnlyOne);
        assert_eq!(refused(&["--mcp", "--dir", "/tmp"]), CliError::OnlyOne);
        assert_eq!(refused(&["ssh://a", "ssh://b"]), CliError::OnlyOne);
        assert_eq!(refused(&["--connect", "h", "ssh://a"]), CliError::OnlyOne);
        assert_eq!(refused(&["--mcp", "ssh://a"]), CliError::OnlyOne);
        assert_eq!(refused(&["--bookmark", "a", "--mcp"]), CliError::OnlyOne);
        // After `--` an option-looking word is not an option, and is not a link either.
        assert!(matches!(refused(&["--", "--help"]), CliError::Refused(_)));
        assert!(matches!(refused(&["-"]), CliError::Refused(_)));
        for bad in [
            "http://h",
            "ssh://u:pw@h",
            "sftp://u:pw@h",
            "sftp://h/path",
            "sftp://-host",
            "ssh://h/;rm -rf",
            "ssh://h/x",
            "ssh://-oProxyCommand=x",
            "ssh://h?x=1",
            "host",
        ] {
            assert!(matches!(refused(&[bad]), CliError::Refused(_)), "{bad}");
        }
        for bad in [
            "u:pw@h",
            "-oProxyCommand=x",
            "-u@h",
            "u@-h",
            "u@h/x",
            "ssh://h",
            "",
        ] {
            assert!(
                matches!(refused(&["--connect", bad]), CliError::Refused(_)),
                "{bad:?}"
            );
        }
        for bad in ["", "  ", "a\nb"] {
            assert!(
                matches!(refused(&["--bookmark", bad]), CliError::Refused(_)),
                "{bad:?}"
            );
        }
        assert!(matches!(
            refused(&["--bookmark", &"x".repeat(1000)]),
            CliError::Refused(_)
        ));
    }

    #[test]
    fn nothing_can_carry_a_secret_or_a_command() {
        for opt in [
            "--password",
            "--password=hunter2",
            "--passphrase=hunter2",
            "--command=ls",
            "--exec=ls",
            "--proxy-command=nc",
            "--ProxyCommand=nc",
            "--identity=hunter2",
            "-e",
            "-o",
        ] {
            let e = refused(&[opt]);
            assert!(matches!(e, CliError::UnknownOption(_)), "{opt}: {e:?}");
            assert!(!e.to_string().contains("hunter2"), "{e}");
        }
        // The value of an option that exists is checked too.
        let e = refused(&["--connect", "user:hunter2@host"]);
        assert!(!e.to_string().contains("hunter2"), "{e}");
        let e = refused(&["ssh://user:hunter2@host"]);
        assert!(!e.to_string().contains("hunter2"), "{e}");
        assert!(
            e.to_string()
                .contains("passwords in links are not accepted")
        );
        for bad in ["", "  ", "a\nb", "a\0b", "a\x7fb"] {
            assert!(
                matches!(refused(&["--dir", bad]), CliError::Refused(_)),
                "{bad:?}"
            );
        }
        assert!(matches!(
            refused(&["--dir", &"x".repeat(4097)]),
            CliError::Refused(_)
        ));
        let e = refused(&["--dir", "secret\0path"]);
        assert!(!e.to_string().contains("secret"), "{e}");
    }

    #[test]
    fn help_and_version_text() {
        assert!(
            HELP.contains("--bookmark")
                && HELP.contains("--connect")
                && HELP.contains("--dir")
                && HELP.contains("--version")
                && HELP.contains("--new-window")
                && HELP.contains("sftp://")
        );
        assert!(version_text().starts_with("nekoterm "));
        assert!(
            LICENSE_TEXT.contains("PolyForm Noncommercial")
                && LICENSE_TEXT.contains("\nRequired Notice: Copyright ")
        );
        assert!(HELP.contains("--third-party") && LICENSE_POINTER.contains("--third-party"));
    }

    #[cfg(not(any(feature = "test-hooks", feature = "update-test-hooks")))]
    #[test]
    fn version_text_has_no_test_hooks_in_default_build() {
        assert!(!version_text().contains("test hooks"));
    }

    #[test]
    fn third_party_text_lists_crates_and_licences() {
        let t = third_party_text().replace("\r\n", "\n");
        #[cfg(windows)]
        {
            assert!(t.contains("PART 1: CRATES") && t.contains("PART 2: LICENCE TEXTS"));
            // A crate nekoterm.exe really links, and the Apache-2.0 text.
            assert!(t.contains("\ngpui 0.2.2\n") && t.contains("Apache License"));
            assert!(t.contains("ConPTY-NOTICE.txt"));
        }
        #[cfg(not(windows))]
        assert!(t.contains("docs/licences.md"));
    }
}
