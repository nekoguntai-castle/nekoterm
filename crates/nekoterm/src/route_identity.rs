//! Which road a connection took, so a Files browser knows when a reconnect is not "the same
//! connection again".
//!
//! A browser outlives a reconnect: its listing, its folder and its queue of transfers stay. That
//! is only right when the new session reaches the same machine the same way. The same internal
//! address behind a different bastion, or behind a different proxy, or answering with a different
//! host key, is not that: queued uploads and deletes would run on whatever is there now. So the
//! browser remembers the [`RouteIdentity`] of the session it was attached to and compares it with
//! the new one ([`route_change`]) before it takes the new session.
//!
//! Secrets are not part of it (a proxy password), and neither is anything that does not change
//! where the bytes go (keepalives, algorithms).

use nekoterm_core::ssh::{ConnectOptions, Endpoint, Proxy};

/// One hop's address: host (lower case), port and user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopId {
    host: String,
    port: u16,
    user: String,
}

impl HopId {
    fn of(e: &Endpoint) -> HopId {
        HopId {
            host: e.host.trim().to_ascii_lowercase(),
            port: e.port,
            user: e.user.clone(),
        }
    }

    #[cfg(test)]
    fn describe(&self) -> String {
        if self.user.is_empty() {
            format!("{}:{}", self.host, self.port)
        } else {
            format!("{}@{}:{}", self.user, self.host, self.port)
        }
    }
}

/// How the first hop is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyId {
    None,
    Socks5(HopId),
    HttpConnect(HopId),
    Command(String),
}

/// The road of one SSH session: the target, the jump chain in order, the proxy, and the
/// fingerprint of the host key the target presented (`None`: not known).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteIdentity {
    target: HopId,
    jumps: Vec<HopId>,
    proxy: ProxyId,
    host_key: Option<String>,
    /// The host key was already in `known_hosts` for this host when this session connected (not
    /// accepted just now). Only meaningful on the newer of two routes.
    host_key_trusted: bool,
}

/// What differs between two routes (more than one can).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RouteChange {
    pub jumps: bool,
    pub proxy: bool,
    pub host_key: bool,
}

impl RouteIdentity {
    /// A direct route to one test host.
    #[cfg(test)]
    pub(crate) fn for_test(host_key: Option<&str>) -> RouteIdentity {
        RouteIdentity {
            target: HopId {
                host: "h".into(),
                port: 22,
                user: "a".into(),
            },
            jumps: Vec::new(),
            proxy: ProxyId::None,
            host_key: host_key.map(str::to_string),
            host_key_trusted: true,
        }
    }

    pub fn of_options(
        opts: &ConnectOptions,
        host_key: Option<&str>,
        host_key_trusted: bool,
    ) -> RouteIdentity {
        let proxy = |p: &Proxy| match p {
            Proxy::Socks5 {
                host,
                port,
                username,
                ..
            } => ProxyId::Socks5(HopId {
                host: host.trim().to_ascii_lowercase(),
                port: *port,
                user: username.clone().unwrap_or_default(),
            }),
            Proxy::HttpConnect {
                host,
                port,
                username,
                ..
            } => ProxyId::HttpConnect(HopId {
                host: host.trim().to_ascii_lowercase(),
                port: *port,
                user: username.clone().unwrap_or_default(),
            }),
            Proxy::Command { command, .. } => ProxyId::Command(command.clone()),
        };
        RouteIdentity {
            target: HopId::of(&opts.target),
            jumps: opts.jumps.iter().map(HopId::of).collect(),
            proxy: opts.proxy.as_ref().map_or(ProxyId::None, proxy),
            host_key: host_key.map(str::to_string),
            host_key_trusted,
        }
    }
}

impl RouteIdentity {
    /// The same target over the same road with the same host key, which must be known. Stricter
    /// than [`route_change`]: an undo is refused on any doubt.
    pub fn same_machine(&self, other: &RouteIdentity) -> bool {
        self.host_key.is_some()
            && self.host_key == other.host_key
            && self.target == other.target
            && self.jumps == other.jumps
            && self.proxy == other.proxy
    }
}

impl RouteChange {
    pub fn any(self) -> bool {
        self.jumps || self.proxy || self.host_key
    }

    /// What changed, for the notice ("the jump hosts and the host key").
    pub fn describe(self) -> String {
        let mut parts = Vec::new();
        if self.jumps {
            parts.push("the jump hosts");
        }
        if self.proxy {
            parts.push("the proxy");
        }
        if self.host_key {
            parts.push("the server's host key");
        }
        match parts.as_slice() {
            [] => String::new(),
            [one] => (*one).to_string(),
            [a, b] => format!("{a} and {b}"),
            [a, b, c] => format!("{a}, {b} and {c}"),
            _ => parts.join(", "),
        }
    }
}

/// How the new route differs from the one the browser was attached to. A different target is not
/// a route change (the browser is dropped for that already); the host key counts as changed when
/// the two differ and the new one was not already trusted for the host (one known and one not
/// is a difference, because then the machine cannot be told to be the same).
pub fn route_change(old: &RouteIdentity, new: &RouteIdentity) -> RouteChange {
    RouteChange {
        jumps: old.jumps != new.jumps,
        proxy: old.proxy != new.proxy,
        // A server can present another of its keys on a later connection (another negotiated
        // algorithm, a key added by UpdateHostKeys). That is the same server when the new key was
        // already trusted for this host; a key that had to be accepted just now is not known to
        // be the same machine.
        host_key: old.host_key != new.host_key && !new.host_key_trusted,
    }
}

/// The notice shown when unfinished work was not carried over. What happens to it is what it
/// says: uploads, downloads and deletes that had not started are gone; transfers that had started are recorded as
/// cancelled in the ledger (`recorded`: not for a private connection, which keeps no ledger) and
/// can be resumed from Transfers on purpose.
pub fn route_changed_notice(change: RouteChange, recorded: bool) -> String {
    let tail = if recorded {
        "Uploads, downloads and deletes that had not started were dropped; transfers that had started are listed as cancelled in History, where you can resume them."
    } else {
        "Queued transfers were dropped (this private tab keeps no record of them)."
    };
    format!(
        "The connection route changed ({}), so queued transfers were not resumed. {tail}",
        change.describe()
    )
}

/// The jump chain as text, for tests and diagnostics.
#[cfg(test)]
fn jump_text(r: &RouteIdentity) -> Vec<String> {
    r.jumps.iter().map(HopId::describe).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(host: &str, port: u16, user: &str) -> Endpoint {
        Endpoint {
            host: host.into(),
            port,
            user: user.into(),
            ..Endpoint::default()
        }
    }

    fn opts() -> ConnectOptions {
        ConnectOptions {
            target: ep("10.0.0.5", 22, "deploy"),
            ..ConnectOptions::default()
        }
    }

    fn id(o: &ConnectOptions, key: Option<&str>) -> RouteIdentity {
        RouteIdentity::of_options(o, key, false)
    }

    #[test]
    fn the_same_route_is_not_a_change() {
        let mut o = opts();
        o.jumps = vec![ep("Bastion.Example", 22, "jump")];
        let mut p = o.clone();
        p.jumps = vec![ep("bastion.example", 22, "jump")];
        let c = route_change(&id(&o, Some("SHA256:a")), &id(&p, Some("SHA256:a")));
        assert!(!c.any(), "host case does not matter");
    }

    #[test]
    fn a_different_bastion_for_the_same_target_is_a_change() {
        let mut a = opts();
        a.jumps = vec![ep("bastion-a.example", 22, "jump")];
        let mut b = opts();
        b.jumps = vec![ep("bastion-b.example", 22, "jump")];
        let c = route_change(&id(&a, Some("k")), &id(&b, Some("k")));
        assert_eq!(
            c,
            RouteChange {
                jumps: true,
                proxy: false,
                host_key: false
            }
        );
        assert_eq!(jump_text(&id(&b, None)), ["jump@bastion-b.example:22"]);
    }

    #[test]
    fn a_bastion_added_removed_or_reordered_is_a_change() {
        let direct = opts();
        let mut one = opts();
        one.jumps = vec![ep("a.example", 22, "u")];
        let mut ab = opts();
        ab.jumps = vec![ep("a.example", 22, "u"), ep("b.example", 22, "u")];
        let mut ba = opts();
        ba.jumps = vec![ep("b.example", 22, "u"), ep("a.example", 22, "u")];
        assert!(route_change(&id(&direct, None), &id(&one, None)).jumps);
        assert!(route_change(&id(&one, None), &id(&direct, None)).jumps);
        assert!(route_change(&id(&ab, None), &id(&ba, None)).jumps);
        let mut port = one.clone();
        port.jumps[0].port = 2222;
        assert!(route_change(&id(&one, None), &id(&port, None)).jumps);
    }

    #[test]
    fn a_proxy_added_or_changed_is_a_change_and_its_password_is_not_part_of_it() {
        let direct = opts();
        let mut socks = opts();
        socks.proxy = Some(Proxy::Socks5 {
            host: "proxy.example".into(),
            port: 1080,
            username: Some("u".into()),
            password: None,
        });
        let mut other = socks.clone();
        other.proxy = Some(Proxy::Socks5 {
            host: "proxy2.example".into(),
            port: 1080,
            username: Some("u".into()),
            password: None,
        });
        let mut http = socks.clone();
        http.proxy = Some(Proxy::HttpConnect {
            host: "proxy.example".into(),
            port: 1080,
            username: Some("u".into()),
            password: None,
        });
        let mut cmd = opts();
        cmd.proxy = Some(Proxy::Command {
            command: "nc %h %p".into(),
            name: None,
        });
        assert!(route_change(&id(&direct, None), &id(&socks, None)).proxy);
        assert!(route_change(&id(&socks, None), &id(&other, None)).proxy);
        assert!(route_change(&id(&socks, None), &id(&http, None)).proxy);
        assert!(route_change(&id(&socks, None), &id(&cmd, None)).proxy);
        assert!(!route_change(&id(&socks, None), &id(&socks.clone(), None)).any());
    }

    #[test]
    fn a_different_host_key_is_a_change_and_an_unknown_one_is_not_trusted() {
        let o = opts();
        let c = route_change(&id(&o, Some("SHA256:a")), &id(&o, Some("SHA256:b")));
        assert!(c.host_key && !c.jumps && !c.proxy);
        assert!(route_change(&id(&o, Some("SHA256:a")), &id(&o, None)).host_key);
        assert!(route_change(&id(&o, None), &id(&o, Some("SHA256:a"))).host_key);
        assert!(!route_change(&id(&o, None), &id(&o, None)).any());
    }

    #[test]
    fn the_notice_names_what_changed_and_what_happened_to_the_work() {
        let c = RouteChange {
            jumps: true,
            proxy: false,
            host_key: true,
        };
        let n = route_changed_notice(c, true);
        assert!(n.starts_with(
            "The connection route changed (the jump hosts and the server's host key), so queued transfers were not resumed."
        ));
        assert!(
            n.contains("Uploads, downloads and deletes that had not started were dropped")
                && n.contains("listed as cancelled")
        );
        let p = route_changed_notice(c, false);
        assert!(p.contains("private") && !p.contains("listed as cancelled"));
    }

    fn trusted(o: &ConnectOptions, key: &str) -> RouteIdentity {
        RouteIdentity::of_options(o, Some(key), true)
    }

    #[test]
    fn another_key_of_the_same_trusted_server_is_not_a_change() {
        // The server presents its ed25519 key one time and its rsa key the next, both in known_hosts.
        let o = opts();
        let old = id(&o, Some("SHA256:ed25519"));
        assert!(!route_change(&old, &trusted(&o, "SHA256:rsa")).any());
    }

    #[test]
    fn a_different_key_that_had_to_be_accepted_is_a_change() {
        let o = opts();
        let old = trusted(&o, "SHA256:ed25519");
        let c = route_change(&old, &id(&o, Some("SHA256:other")));
        assert!(c.host_key);
        // The trusted flag of the OLD route never excuses the new key.
        let c = route_change(&trusted(&o, "SHA256:a"), &id(&o, Some("SHA256:b")));
        assert!(c.host_key);
    }
}
