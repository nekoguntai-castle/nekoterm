//! The one HTTP client of the update code (`ureq`, rustls on the `ring` provider, the operating
//! system's certificate store). It follows redirects itself, one at a time, so every hop is checked
//! against the host list before a request is made: https only, only the hosts GitHub serves
//! releases from, at most [`MAX_REDIRECTS`] hops. Timeouts on connect, on each read and on the
//! whole request: one deadline is fixed when the client is made and every hop gets what is left of
//! it, so a chain of redirects cannot take longer than `total` altogether (the body is read inside
//! the last hop's remaining time). The only header the app adds is `User-Agent: NekoTerm/<version>`.

use super::config::{Config, Hop};
use super::error::{UpdateError, short};
use super::{CONNECT_TIMEOUT, MAX_REDIRECTS, READ_TIMEOUT};
use std::time::{Duration, Instant};
use ureq::Agent;
use ureq::Body;
use ureq::http::{Response, Uri};
use ureq::tls::{RootCerts, TlsConfig};

pub(crate) struct Client {
    agent: Agent,
    cfg: Config,
    /// When the whole exchange (all hops and the body) must be over.
    deadline: Instant,
}

fn map_err(e: ureq::Error) -> UpdateError {
    match e {
        ureq::Error::Timeout(_) => UpdateError::Network("timed out".into()),
        ureq::Error::BodyExceedsLimit(_) => UpdateError::TooLarge,
        other => UpdateError::Network(short(&other.to_string())),
    }
}

impl Client {
    /// `total` bounds the whole request, body included.
    pub(crate) fn new(cfg: &Config, app_version: &str, total: Duration) -> Client {
        let mut b = Agent::config_builder()
            .user_agent(format!("NekoTerm/{app_version}"))
            .https_only(!cfg.loopback_http())
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .timeout_global(Some(total))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_per_read(Some(READ_TIMEOUT))
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .unversioned_rustls_crypto_provider(std::sync::Arc::new(
                        rustls::crypto::ring::default_provider(),
                    ))
                    .build(),
            );
        if cfg.loopback_http() {
            // A test build talks to loopback only: no proxy in the way.
            b = b.proxy(None);
        }
        Client {
            agent: b.build().new_agent(),
            cfg: cfg.clone(),
            deadline: Instant::now() + total,
        }
    }

    /// `GET url`, following up to [`MAX_REDIRECTS`] checked redirects. Returns the response of
    /// the final hop when it is a `200`; any other status is an error.
    pub(crate) fn get(
        &self,
        url: &str,
        hop: Hop,
        accept: &str,
    ) -> Result<Response<Body>, UpdateError> {
        let mut current = self
            .cfg
            .check_hop(url, hop)
            .map_err(UpdateError::BadRedirect)?;
        let mut redirects = 0u32;
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(UpdateError::Network("timed out".into()));
            }
            let resp = self
                .agent
                .get(current.to_string())
                .config()
                .timeout_global(Some(left))
                .build()
                .header("Accept", accept)
                .call()
                .map_err(map_err)?;
            let status = resp.status().as_u16();
            match status {
                200 => return Ok(resp),
                301 | 302 | 303 | 307 | 308 => {
                    redirects += 1;
                    if redirects > MAX_REDIRECTS {
                        return Err(UpdateError::TooManyRedirects);
                    }
                    let loc = resp
                        .headers()
                        .get("location")
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| {
                            UpdateError::BadRedirect("a redirect without an address".into())
                        })?;
                    let next = resolve(&current, loc)?;
                    current = self
                        .cfg
                        .check_hop(&next, hop)
                        .map_err(UpdateError::BadRedirect)?;
                }
                other => return Err(UpdateError::Status(other)),
            }
        }
    }
}

/// The address a `Location` header names: an absolute address, or a path on the same host.
/// Anything else (a protocol-relative `//host/..`, a relative path) is refused.
fn resolve(from: &Uri, location: &str) -> Result<String, UpdateError> {
    if location.len() > 4096 {
        return Err(UpdateError::BadRedirect("an address that long".into()));
    }
    if location.starts_with('/') && !location.starts_with("//") {
        let scheme = from.scheme_str().unwrap_or("https");
        let auth = from.authority().map(|a| a.as_str()).unwrap_or("");
        return Ok(format!("{scheme}://{auth}{location}"));
    }
    if location.contains("://") {
        return Ok(location.to_string());
    }
    Err(UpdateError::BadRedirect(
        "an address NekoTerm cannot follow".into(),
    ))
}

/// Read a whole body of at most `max` bytes. A body that is bigger (declared or actual) is an error.
pub(crate) fn read_bounded(resp: Response<Body>, max: u64) -> Result<Vec<u8>, UpdateError> {
    if let Some(declared) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && declared > max
    {
        return Err(UpdateError::TooLarge);
    }
    let mut body = resp.into_body();
    body.with_config().limit(max).read_to_vec().map_err(map_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_are_absolute_or_same_host_paths() {
        let from: Uri = "https://github.com/a/b".parse().unwrap();
        assert_eq!(
            resolve(&from, "https://x.test/p").unwrap(),
            "https://x.test/p"
        );
        assert_eq!(
            resolve(&from, "/c/d?x=1").unwrap(),
            "https://github.com/c/d?x=1"
        );
        assert_eq!(
            resolve(&from, "/download?next=https://example.test/ok").unwrap(),
            "https://github.com/download?next=https://example.test/ok"
        );
        assert!(resolve(&from, "//evil.test/x").is_err());
        assert!(resolve(&from, "c/d").is_err());
        assert!(resolve(&from, "").is_err());
        assert!(resolve(&from, &format!("https://x/{}", "a".repeat(5000))).is_err());
    }
}
