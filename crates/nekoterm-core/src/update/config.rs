//! What the update code trusts: the built-in key and the hosts it may talk to. A normal build has
//! exactly one configuration, [`Config::production`]. The overrides the tests need exist only in a
//! build with the cargo feature `update-test-hooks` (see the crate README).

use super::{PUBLIC_KEY, REPO};
use minisign_verify::PublicKey;
use ureq::http::Uri;

/// How many releases the list lookup asks for.
/// Kept in sync with `tests/update_support/mod.rs`, `scripts/e2e-update.sh`, and
/// `scripts/update_server.py`.
pub(crate) const RELEASES_PER_PAGE: u32 = 10;

/// Where a request goes next: the release lookup or a file download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hop {
    Api,
    Asset,
}

/// `scheme://authority` of a place releases are read from.
#[derive(Clone, Debug)]
struct Origin {
    scheme: String,
    authority: String,
}

impl Origin {
    #[cfg(any(test, feature = "update-test-hooks"))]
    fn of(url: &str) -> Option<Origin> {
        let uri: Uri = url.parse().ok()?;
        Some(Origin {
            scheme: uri.scheme_str()?.to_ascii_lowercase(),
            authority: uri.authority()?.as_str().to_ascii_lowercase(),
        })
    }

    fn base(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }
}

/// Hosts a download may be redirected to, besides the one it started on. GitHub serves a release
/// asset from `github.com` and redirects it to one of its asset hosts (the name changed over the
/// years, so the old ones are listed too). Exact names only, never a suffix match.
const REDIRECT_HOSTS: [&str; 4] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

#[derive(Clone)]
pub struct Config {
    keys: Vec<PublicKey>,
    api: Origin,
    assets: Origin,
    redirect_hosts: Vec<String>,
    loopback_http: bool,
}

impl Config {
    /// The configuration of a release build: the built-in key, GitHub, https only.
    pub fn production() -> Config {
        // A key that does not decode would leave no key: everything is then refused.
        let keys = PublicKey::from_base64(PUBLIC_KEY).into_iter().collect();
        Config {
            keys,
            api: Origin {
                scheme: "https".into(),
                authority: "api.github.com".into(),
            },
            assets: Origin {
                scheme: "https".into(),
                authority: "github.com".into(),
            },
            redirect_hosts: REDIRECT_HOSTS.iter().map(|h| h.to_string()).collect(),
            loopback_http: false,
        }
    }

    /// Test builds only (the unit tests of this crate and the cargo feature `update-test-hooks`):
    /// every request goes to `base`, and `extra_key` (a minisign public key, base64) is trusted
    /// besides the built-in one. The base must be a loopback address (`127.0.0.1`, `[::1]`,
    /// `localhost`, any port, http or https): a test configuration can never point the app at a
    /// host on the network, GitHub included.
    #[cfg(any(test, feature = "update-test-hooks"))]
    pub fn for_test(base: &str, extra_key: Option<&str>) -> Result<Config, String> {
        let origin = Origin::of(base).ok_or("the test base URL does not parse")?;
        if !matches!(origin.scheme.as_str(), "http" | "https") {
            return Err("the test base URL is not http or https".into());
        }
        if !is_loopback(&origin.authority) {
            return Err("the test base must be a loopback address".into());
        }
        let mut c = Config::production();
        if let Some(k) = extra_key {
            c.keys
                .push(PublicKey::from_base64(k).map_err(|e| e.to_string())?);
        }
        c.api = origin.clone();
        c.assets = origin;
        c.redirect_hosts = Vec::new();
        c.loopback_http = true;
        Ok(c)
    }

    pub(crate) fn keys(&self) -> &[PublicKey] {
        &self.keys
    }

    /// May plain http to loopback be used (test builds only)?
    pub(crate) fn loopback_http(&self) -> bool {
        self.loopback_http
    }

    pub(crate) fn api_url(&self) -> String {
        format!("{}/repos/{REPO}/releases/latest", self.api.base())
    }

    /// The list of recent releases (the release-candidate channel): at most
    /// [`RELEASES_PER_PAGE`] of them. The choice does not rely on their order.
    pub(crate) fn api_list_url(&self) -> String {
        format!(
            "{}/repos/{REPO}/releases?per_page={RELEASES_PER_PAGE}",
            self.api.base()
        )
    }

    /// The only address an asset named `name` of release `tag` may have: the browser download
    /// URL, exactly (no query, no fragment, no other path).
    pub(crate) fn asset_url(&self, tag: &str, name: &str) -> String {
        format!(
            "{}/{REPO}/releases/download/{tag}/{name}",
            self.assets.base()
        )
    }

    /// May a request go to `url`? `first` is the address from the release document or the API
    /// base; later hops are redirects.
    pub(crate) fn check_hop(&self, url: &str, hop: Hop) -> Result<Uri, String> {
        let uri: Uri = url
            .parse()
            .map_err(|_| "the address does not parse".to_string())?;
        let scheme = uri.scheme_str().unwrap_or("").to_ascii_lowercase();
        let auth = uri
            .authority()
            .ok_or_else(|| "the address has no host".to_string())?
            .as_str()
            .to_ascii_lowercase();
        if auth.contains('@') {
            return Err("the address carries a user name".into());
        }
        let start = match hop {
            Hop::Api => &self.api,
            Hop::Asset => &self.assets,
        };
        let on_list =
            auth == start.authority || (hop == Hop::Asset && self.redirect_hosts.contains(&auth));
        if !on_list {
            return Err(format!(
                "{} is not a host NekoTerm downloads from",
                shown(&auth)
            ));
        }
        match scheme.as_str() {
            "https" => {}
            "http" if self.loopback_http && is_loopback(&auth) => {}
            _ => return Err("the address is not https".into()),
        }
        Ok(uri)
    }
}

fn is_loopback(authority: &str) -> bool {
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    matches!(host, "127.0.0.1" | "[::1]" | "localhost")
}

/// A host name from the network, short and printable, for a message.
fn shown(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_graphic())
        .take(60)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_configuration_accepts_loopback_only() {
        for ok in [
            "http://127.0.0.1:8080",
            "http://[::1]:9",
            "http://localhost:1",
            "https://127.0.0.1:443",
        ] {
            assert!(Config::for_test(ok, None).is_ok(), "{ok}");
        }
        for bad in [
            "https://api.github.com",
            "https://github.com",
            "http://api.github.com",
            "http://example.com:80",
            "http://127.0.0.1.evil.test:80",
            "http://127.0.0.1@evil.test:80",
            "http://evil.test",
            "ftp://127.0.0.1",
            "127.0.0.1:80",
            "",
        ] {
            assert!(Config::for_test(bad, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn built_in_key_decodes_and_has_the_announced_id() {
        let c = Config::production();
        assert_eq!(c.keys().len(), 1);
        // Base64 of: "Ed", 8 bytes of key id (little endian), 32 bytes of key.
        let raw = b64(PUBLIC_KEY);
        assert_eq!(raw.len(), 42);
        assert_eq!(&raw[..2], b"Ed");
        let id: Vec<u8> = raw[2..10].iter().rev().copied().collect();
        let hex: String = id.iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(hex, "EA8BA53E8E3CAB99");
    }

    fn b64(s: &str) -> Vec<u8> {
        let v = |c: u8| -> u32 {
            match c {
                b'A'..=b'Z' => (c - b'A') as u32,
                b'a'..=b'z' => (c - b'a') as u32 + 26,
                b'0'..=b'9' => (c - b'0') as u32 + 52,
                b'+' => 62,
                _ => 63,
            }
        };
        let mut out = Vec::new();
        for ch in s.as_bytes().chunks(4) {
            let n = ch.iter().fold(0u32, |a, &c| (a << 6) | v(c));
            let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
            out.extend_from_slice(&bytes[..ch.len() * 6 / 8]);
        }
        out
    }

    #[test]
    fn production_accepts_only_github_over_https() {
        let c = Config::production();
        let ok = |u: &str, h| c.check_hop(u, h).is_ok();
        assert!(ok("https://api.github.com/repos/x", Hop::Api));
        assert!(ok("https://github.com/a/b", Hop::Asset));
        assert!(ok(
            "https://objects.githubusercontent.com/x?y=1",
            Hop::Asset
        ));
        assert!(ok(
            "https://release-assets.githubusercontent.com/x",
            Hop::Asset
        ));
        assert!(ok("HTTPS://GitHub.com/a", Hop::Asset));
        // Not https.
        assert!(!ok("http://github.com/a", Hop::Asset));
        assert!(!ok("http://127.0.0.1:1/a", Hop::Asset));
        // Not on the list, including look-alikes and user-name tricks.
        for bad in [
            "https://evil.com/a",
            "https://github.com.evil.com/a",
            "https://evilgithub.com/a",
            "https://notgithubusercontent.com/a",
            "https://a.objects.githubusercontent.com/a",
            "https://github.com@evil.com/a",
            "https://user@github.com/a",
            "https://github.com:8443/a",
            "ftp://github.com/a",
            "//github.com/a",
            "/a",
            "github.com/a",
        ] {
            assert!(!ok(bad, Hop::Asset), "{bad}");
        }
        // The lookup never goes to an asset host.
        assert!(!ok("https://github.com/a", Hop::Api));
        assert!(!ok("https://objects.githubusercontent.com/a", Hop::Api));
    }
}
