//! Syntax checks for host and user names, and the one place where `%` tokens are
//! expanded.
//!
//! Host and user strings come from the command line, quick connect, ssh_config,
//! and later from bookmarks and URL handlers. They end up in process arguments,
//! ProxyCommand lines and remote commands, so they are checked once, early
//! (`parse_target_checked`, `SshConfig::resolve`, `SshConnection::connect`), and
//! again at the point where a shell would see them ([`expand`] with
//! [`Context::Shell`]). This is the CVE-2023-51385 class: a host such as
//! `x;touch /tmp/pwned;` must never reach `sh -c`.

use super::error::SshError;
use crate::platform::quote_untrusted;

/// Shell metacharacters (plus quoting, globbing and history characters).
const SHELL_META: &str = r#"'`"$\;&<>|(){}*?[]!#~"#;

/// Extra characters cmd.exe interprets (on top of [`SHELL_META`], which already covers
/// `& | < > ( ) ! " '` and the backslash): the escape `^`, the variable marker `%`,
/// the argument separators `,` and `=`, and the command separator `;`.
const CMD_META: &str = r#"^%,=;"#;

/// Which command interpreter a ProxyCommand line is handed to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Flavor {
    /// `sh -c line` (Unix).
    Sh,
    /// `cmd.exe /D /S /C "line"` (Windows).
    Cmd,
}

impl Flavor {
    pub(crate) fn native() -> Flavor {
        if cfg!(windows) {
            Flavor::Cmd
        } else {
            Flavor::Sh
        }
    }
}

/// A value that can be put into a command line for `flavor` without quoting.
/// `is_path` is for `%d` (the home directory): on cmd a backslash and a colon are
/// ordinary path characters, so `C:\Users\me` passes; spaces never do (there is no
/// quoting to protect them). For `sh` the check is the same either way. Names (host,
/// alias, users) get the strict set, and the cmd set is a superset of the sh set
/// apart from that one path exception.
pub(crate) fn safe_token_for(v: &str, flavor: Flavor, is_path: bool) -> bool {
    if v.is_empty() || v.starts_with('-') {
        return false;
    }
    v.chars().all(|c| {
        if c.is_whitespace() || c.is_control() {
            return false;
        }
        match flavor {
            Flavor::Sh => !SHELL_META.contains(c),
            Flavor::Cmd => {
                // ASCII only: cmd.exe runs programs under the ANSI code page, whose best-fit
                // mapping turns fullwidth look-alikes (U+FF02 quotation mark, U+FF0D hyphen,
                // U+FF1D equals sign, ...) into the real ASCII characters after our check.
                if !c.is_ascii() {
                    return false;
                }
                if is_path && (c == '\\' || c == ':') {
                    return true;
                }
                !(SHELL_META.contains(c) || CMD_META.contains(c))
            }
        }
    })
}

/// Host name, IPv4 or IPv6 literal (optionally with a `%zone`). No whitespace, control
/// characters, shell metacharacters, slashes or leading `-` (which a program would read as an option).
pub fn valid_host(h: &str) -> bool {
    if h.is_empty() || h.len() > 255 || h.starts_with('-') {
        return false;
    }
    if h.contains(':') {
        let (addr, zone) = match h.split_once('%') {
            Some((a, z)) => (a, Some(z)),
            None => (h, None),
        };
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        return match zone {
            None => true,
            Some(z) => {
                !z.is_empty()
                    && z.chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
            }
        };
    }
    h.chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Login name: no control or whitespace characters, no leading `-`. Shell metacharacters
/// other than a backslash (`DOMAIN\user`) are refused; a backslash is still refused where a
/// shell would see the name ([`Context::Shell`]).
pub fn valid_user(u: &str) -> bool {
    if u.is_empty() || u.len() > 255 || u.starts_with('-') {
        return false;
    }
    u.chars()
        .all(|c| !(c.is_control() || c.is_whitespace() || (c != '\\' && SHELL_META.contains(c))))
}

pub(crate) fn check_host(h: &str) -> Result<(), SshError> {
    if valid_host(h) {
        Ok(())
    } else {
        Err(SshError::Config(format!(
            "invalid host name {}",
            quote_untrusted(h, 40)
        )))
    }
}

pub(crate) fn check_user(u: &str) -> Result<(), SshError> {
    if valid_user(u) {
        Ok(())
    } else {
        Err(SshError::Config(format!(
            "invalid user name {}",
            quote_untrusted(u, 40)
        )))
    }
}

/// Where an expanded string ends up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Context {
    /// A file path: tokens are substituted as they are; an unknown token is left alone.
    Path,
    /// A command line for the local platform shell (`sh -c` or `cmd.exe /C`): every
    /// substituted value must pass [`safe_token_for`] with that shell's flavor and an
    /// unknown token is an error.
    Shell,
    /// A command line for the remote side's shell (`RemoteCommand`): always `sh` rules.
    RemoteShell,
}

pub(crate) struct Tokens<'a> {
    pub host: &'a str,
    /// The name the user typed (`%n`).
    pub alias: &'a str,
    pub port: u16,
    /// The remote user (`%r`).
    pub user: &'a str,
    pub local_user: &'a str,
    pub home: &'a str,
}

/// Expand `%h %n %p %r %u %d %%`.
pub(crate) fn expand(tpl: &str, t: &Tokens<'_>, ctx: Context) -> Result<String, SshError> {
    expand_for(tpl, t, ctx, Flavor::native())
}

/// [`expand`] with the local shell flavor given (tests run both on Linux).
pub(crate) fn expand_for(
    tpl: &str,
    t: &Tokens<'_>,
    ctx: Context,
    local: Flavor,
) -> Result<String, SshError> {
    let flavor = if ctx == Context::RemoteShell {
        Flavor::Sh
    } else {
        local
    };
    let shell = ctx != Context::Path;
    let mut out = String::with_capacity(tpl.len());
    let mut it = tpl.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            // A Windows path written with `/` (`%d/.ssh/key`) gets `\` from the template side
            // too, so it does not end up as `C:\Users\u/.ssh/key`. Only for paths: in a command
            // line `/` is an option or part of a URL.
            out.push(
                if c == '/' && ctx == Context::Path && local == Flavor::Cmd {
                    '\\'
                } else {
                    c
                },
            );
            continue;
        }
        let (name, value): (&str, &str) = match it.next() {
            Some('%') => {
                out.push('%');
                continue;
            }
            Some('h') => ("%h", t.host),
            Some('n') => ("%n", t.alias),
            Some('r') => ("%r", t.user),
            Some('u') => ("%u", t.local_user),
            Some('d') => ("%d", t.home),
            Some('p') => {
                out.push_str(&t.port.to_string());
                continue;
            }
            Some(o) => {
                if shell {
                    return Err(SshError::Proxy(format!(
                        "unknown token %{o} in a command template"
                    )));
                }
                out.push('%');
                out.push(o);
                continue;
            }
            None => {
                out.push('%');
                continue;
            }
        };
        if shell && !safe_token_for(value, flavor, name == "%d") {
            let what = match name {
                "%h" => "host name",
                "%n" => "host alias",
                "%r" => "user name",
                "%u" => "local user name",
                _ => "home directory",
            };
            return Err(SshError::Proxy(format!(
                "the {what} contains characters not allowed in a command ({name})"
            )));
        }
        out.push_str(value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_user_syntax() {
        for ok in [
            "example.com",
            "10.0.0.1",
            "::1",
            "fe80::1%eth0",
            "a_b-c.d",
            "münchen.de",
        ] {
            assert!(valid_host(ok), "{ok}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "x;touch /tmp/p;",
            "a b",
            "a$(id)",
            "a`id`",
            "a/b",
            "a\nb",
            "a|b",
            "a%b",
            "h'",
            "x\"y",
        ] {
            assert!(!valid_host(bad), "{bad:?}");
        }
        assert!(valid_user("alice") && valid_user("a.b-c_d@corp") && valid_user("DOM\\user"));
        for bad in ["", "-x", "a b", "a;b", "$(id)", "a`b", "a\nb", "a'b"] {
            assert!(!valid_user(bad), "{bad:?}");
        }
    }

    #[test]
    fn cmd_flavor_is_at_least_as_strict_as_sh() {
        // Every character sh refuses in a name, cmd refuses too.
        for c in SHELL_META.chars() {
            let v = format!("a{c}b");
            assert!(!safe_token_for(&v, Flavor::Sh, false), "{c}");
            assert!(!safe_token_for(&v, Flavor::Cmd, false), "{c}");
        }
        // And cmd's own metacharacters, plus whitespace and controls.
        for c in [
            '&', '|', '<', '>', '^', '%', '"', '!', '(', ')', ',', ';', '=', '\'', ' ', '\t', '\n',
            '\r', '\0',
        ] {
            assert!(
                !safe_token_for(&format!("a{c}b"), Flavor::Cmd, false),
                "{c:?}"
            );
            if c != '\\' {
                assert!(
                    !safe_token_for(&format!("a{c}b"), Flavor::Cmd, true),
                    "{c:?} (path)"
                );
            }
        }
        for bad in ["", "-oFoo"] {
            assert!(
                !safe_token_for(bad, Flavor::Cmd, false) && !safe_token_for(bad, Flavor::Cmd, true)
            );
        }
        assert!(safe_token_for("host-1.example.com", Flavor::Cmd, false));
        assert!(
            safe_token_for("fe80::1", Flavor::Sh, false),
            "colons are fine for sh"
        );
        // Home directories: backslash and colon are allowed for %d on cmd only, never spaces or metacharacters.
        assert!(safe_token_for(r"C:\Users\me", Flavor::Cmd, true));
        assert!(!safe_token_for(r"C:\Users\me", Flavor::Cmd, false));
        assert!(!safe_token_for(r"C:\Users\me", Flavor::Sh, true));
        assert!(!safe_token_for(r"C:\Users\John Smith", Flavor::Cmd, true));
        assert!(!safe_token_for(r"C:\Users\a&b", Flavor::Cmd, true));
        assert!(!safe_token_for(r"C:\Users\%USERNAME%", Flavor::Cmd, true));
    }

    #[test]
    fn cmd_flavor_accepts_only_ascii_tokens() {
        // W14: fullwidth quote, hyphen-minus and equals sign are best-fit mapped to the real ones.
        for bad in [
            "a\u{FF02}b",
            "\u{FF0D}oProxyCommand",
            "a\u{FF1D}b",
            "a\u{FF05}b",
            "a\u{FF06}b",
            "m\u{fc}nchen.de",
            "\u{65e5}\u{672c}",
        ] {
            assert!(!safe_token_for(bad, Flavor::Cmd, false), "{bad:?}");
            assert!(!safe_token_for(bad, Flavor::Cmd, true), "{bad:?} (path)");
        }
        assert!(
            safe_token_for("m\u{fc}nchen.de", Flavor::Sh, false),
            "sh keeps non-ASCII names"
        );
        let t = Tokens {
            host: "a\u{FF02}b",
            alias: "al",
            port: 22,
            user: "bob",
            local_user: "me",
            home: r"C:\Users\me",
        };
        assert!(expand_for("ssh %h", &t, Context::Shell, Flavor::Cmd).is_err());
        let t = Tokens {
            host: "h",
            alias: "al",
            port: 22,
            user: "bob",
            local_user: "me",
            home: "C:\\Users\\Jos\u{e9}",
        };
        assert!(expand_for("echo %d", &t, Context::Shell, Flavor::Cmd).is_err());
        // paths and the remote shell are not cmd's business
        assert!(expand_for("echo %d", &t, Context::Path, Flavor::Cmd).is_ok());
        let t = Tokens {
            alias: "caf\u{e9}",
            ..t
        };
        assert!(expand_for("echo %n", &t, Context::RemoteShell, Flavor::Cmd).is_ok());
    }

    #[test]
    fn percent_d_in_paths_uses_one_separator_on_windows() {
        let t = Tokens {
            host: "h",
            alias: "al",
            port: 22,
            user: "bob",
            local_user: "me",
            home: r"C:\Users\u",
        };
        let p = |tpl: &str| expand_for(tpl, &t, Context::Path, Flavor::Cmd).expect("ok");
        assert_eq!(p("%d/.ssh/key"), r"C:\Users\u\.ssh\key");
        assert_eq!(p("%d/.ssh/%h_key"), r"C:\Users\u\.ssh\h_key");
        assert_eq!(
            p("~/.ssh/key"),
            r"~\.ssh\key",
            "tilde expansion finishes the job"
        );
        // Command lines are not paths: slashes there are options and URLs.
        assert_eq!(
            expand_for("ssh.exe /v %h/x # %d/y", &t, Context::Shell, Flavor::Cmd).expect("ok"),
            r"ssh.exe /v h/x # C:\Users\u/y"
        );
        assert_eq!(
            expand_for("cmd /c %u/x", &t, Context::RemoteShell, Flavor::Cmd).expect("ok"),
            "cmd /c me/x"
        );
        // Unix: unchanged.
        let u = Tokens {
            home: "/home/u",
            ..t
        };
        assert_eq!(
            expand_for("%d/.ssh/key", &u, Context::Path, Flavor::Sh).expect("ok"),
            "/home/u/.ssh/key"
        );
    }

    #[test]
    fn cmd_flavor_expansion() {
        let t = Tokens {
            host: "h.example",
            alias: "al",
            port: 22,
            user: "bob",
            local_user: "me",
            home: r"C:\Users\me",
        };
        let line = expand_for(
            "ssh.exe -W %h:%p %r@gw # %d",
            &t,
            Context::Shell,
            Flavor::Cmd,
        )
        .expect("ok");
        assert_eq!(line, r"ssh.exe -W h.example:22 bob@gw # C:\Users\me");
        for (field, bad) in [
            ("h", "a&b"),
            ("h", "a|b"),
            ("h", "a^b"),
            ("h", "%COMSPEC%"),
            ("h", "a\"b"),
            ("r", "x>y"),
            ("r", "x<y"),
            ("n", "a,b"),
        ] {
            let tk = match field {
                "h" => Tokens { host: bad, ..t },
                "r" => Tokens { user: bad, ..t },
                _ => Tokens { alias: bad, ..t },
            };
            assert!(
                expand_for("echo %h %r %n", &tk, Context::Shell, Flavor::Cmd).is_err(),
                "{field}={bad}"
            );
        }
        // RemoteCommand is judged by sh rules whatever the local shell is.
        let sh_bad = Tokens { alias: "a$b", ..t };
        assert!(expand_for("echo %n", &sh_bad, Context::RemoteShell, Flavor::Cmd).is_err());
        let cmd_only = Tokens { alias: "a%b", ..t };
        assert!(expand_for("echo %n", &cmd_only, Context::Shell, Flavor::Cmd).is_err());
        assert!(expand_for("echo %n", &cmd_only, Context::RemoteShell, Flavor::Cmd).is_ok());
    }

    #[test]
    fn shell_context_checks_every_value() {
        let t = Tokens {
            host: "h.example",
            alias: "al",
            port: 2222,
            user: "bob",
            local_user: "me",
            home: "/home/me",
        };
        assert_eq!(
            expand("nc %h %p # %r %n %u %d %%", &t, Context::Shell).expect("ok"),
            "nc h.example 2222 # bob al me /home/me %"
        );
        let bad = Tokens { alias: "a;b", ..t };
        assert!(expand("echo %n", &bad, Context::Shell).is_err());
        assert!(expand("echo %n", &bad, Context::Path).is_ok());
        let bad = Tokens { user: "$(id)", ..t };
        assert!(expand("echo %r", &bad, Context::Shell).is_err());
        assert!(
            expand("echo hi", &bad, Context::Shell).is_ok(),
            "unused tokens are not checked"
        );
        assert!(expand("echo %z", &t, Context::Shell).is_err());
        assert_eq!(expand("echo %z", &t, Context::Path).expect("ok"), "echo %z");
    }

    #[test]
    fn invalid_name_messages_show_backslashes_once() {
        let e = check_host(r"\\srv\share").unwrap_err().to_string();
        assert!(e.ends_with(r#"invalid host name "\\srv\share""#), "{e}");
        let e = check_user(r"DOM\us er").unwrap_err().to_string();
        assert!(e.ends_with(r#"invalid user name "DOM\us er""#), "{e}");
        let e = check_user("a\x1b[2J\"b").unwrap_err().to_string();
        assert!(e.ends_with(r#"invalid user name "a\u{1b}[2J\"b""#), "{e}");
    }
}
