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
}

/// What differs between two routes (more than one can).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RouteChange {
    pub jumps: bool,
    pub proxy: bool,
    pub host_key: bool,
}

impl RouteIdentity {
    pub fn of_options(opts: &ConnectOptions, host_key: Option<&str>) -> RouteIdentity {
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
        }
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
/// the two differ at all, including one known and one not, because then the machine cannot be
/// told to be the same.
pub fn route_change(old: &RouteIdentity, new: &RouteIdentity) -> RouteChange {
    RouteChange {
        jumps: old.jumps != new.jumps,
        proxy: old.proxy != new.proxy,
        host_key: old.host_key != new.host_key,
    }
}

/// The notice shown when queued work was not carried over.
pub fn route_changed_notice(change: RouteChange) -> String {
    format!(
        "The connection route changed ({}), so queued transfers were not resumed.",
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
        RouteIdentity::of_options(o, key)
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
    fn the_notice_names_what_changed() {
        let c = RouteChange {
            jumps: true,
            proxy: false,
            host_key: true,
        };
        assert_eq!(
            route_changed_notice(c),
            "The connection route changed (the jump hosts and the server's host key), so queued transfers were not resumed."
        );
    }
}
