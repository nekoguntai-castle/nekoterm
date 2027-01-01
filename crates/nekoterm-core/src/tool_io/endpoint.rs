//! A validated API base URL and a hardened HTTP agent: https (plain http only to loopback), no
//! embedded credentials, no redirects, OS certificate verification, bounded timeouts.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use ureq::Agent;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig};

/// Connect timeout for HTTP discovery endpoints.
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum length of a configured discovery base URL.
pub const MAX_ENDPOINT_URL_LEN: usize = 2048;

/// Normalized, validated discovery endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "discovery"), allow(dead_code))]
pub struct ValidatedDiscoveryUrl {
    /// Base URL without trailing slash (e.g. `https://pve.example.com:8006`).
    pub base_url: String,
    /// Normalized `scheme://host[:port]` origin for strict same-origin pagination checks.
    pub origin: String,
    /// Host portion (without brackets for IPv6), useful for fallback display.
    pub host: String,
    pub is_loopback: bool,
}

fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" {
        return true;
    }
    if let Some(inner) = lower.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    }
    if let Ok(ip) = lower.parse::<Ipv4Addr>() {
        return ip.is_loopback();
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    false
}

/// Canonical `scheme://host[:port]` origin omitting default ports (`:443` for `https`, `:80` for
/// `http`) and normalizing integer port formatting (e.g. `:08443` -> `:8443`).
pub fn canonical_origin(scheme: &str, host_token: &str, port: Option<u16>) -> String {
    let scheme_lc = scheme.to_ascii_lowercase();
    let host_lc = host_token.to_ascii_lowercase();
    let effective_port = match (scheme_lc.as_str(), port) {
        ("https", Some(443)) | ("http", Some(80)) => None,
        (_, p) => p,
    };
    match effective_port {
        Some(p) => format!("{scheme_lc}://{host_lc}:{p}"),
        None => format!("{scheme_lc}://{host_lc}"),
    }
}

/// Validate a discovery API base URL (`https://` for remote hosts; `http://` only for loopback).
pub fn validate_endpoint_url(raw: &str) -> Result<ValidatedDiscoveryUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("endpoint URL is empty".into());
    }
    if trimmed.len() > MAX_ENDPOINT_URL_LEN {
        return Err(format!(
            "endpoint URL exceeds {MAX_ENDPOINT_URL_LEN} characters"
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '\\'))
    {
        return Err(
            "endpoint URL must not contain whitespace, control characters, query, fragment, or backslashes"
                .into(),
        );
    }

    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err("endpoint URL must start with https:// (or http:// for localhost)".into());
    };

    let (authority, path_raw) = match rest.find('/') {
        Some(ix) => (&rest[..ix], &rest[ix..]),
        None => (rest, ""),
    };

    if authority.is_empty() {
        return Err("endpoint URL is missing a host".into());
    }
    if authority.contains('@') {
        return Err("endpoint URL must not contain embedded credentials".into());
    }

    let (host_token, port_opt) = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err("endpoint URL has an unclosed IPv6 bracket".into());
        };
        let host_br = &authority[..=end];
        let after = &authority[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return Err("endpoint URL has an invalid authority after IPv6 host".into());
        };
        (host_br, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };

    if host_token.is_empty() {
        return Err("endpoint URL is missing a host".into());
    }

    let parsed_port: Option<u16> = match port_opt {
        Some(port_str) => {
            let port: u16 = port_str
                .parse()
                .map_err(|_| "endpoint URL has an invalid port".to_string())?;
            if port == 0 {
                return Err("endpoint URL port must be between 1 and 65535".into());
            }
            Some(port)
        }
        None => None,
    };

    let is_loopback = is_loopback_host(host_token);
    if scheme == "http" && !is_loopback {
        return Err(
            "plain http:// is allowed only for loopback hosts (localhost, 127.0.0.0/8, [::1]); use https://"
                .into(),
        );
    }

    let trimmed_path = path_raw.trim_end_matches('/');
    let origin = canonical_origin(scheme, host_token, parsed_port);
    let base_url = format!("{origin}{trimmed_path}");

    // Defense-in-depth: verify ureq's URI parser also accepts the normalized URL cleanly.
    let uri: Uri = base_url
        .parse()
        .map_err(|_| "malformed endpoint URL".to_string())?;
    let Some(uri_auth) = uri.authority() else {
        return Err("endpoint URL has an invalid authority".into());
    };
    if uri_auth.as_str().contains('@') || uri_auth.host().is_empty() {
        return Err("endpoint URL has an invalid authority".into());
    }

    let host_plain = host_token
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_token)
        .to_string();

    Ok(ValidatedDiscoveryUrl {
        base_url,
        origin: origin.to_ascii_lowercase(),
        host: host_plain,
        is_loopback,
    })
}

/// Build a hardened `ureq::Agent` with OS platform TLS verification, zero redirects,
/// bounded timeouts, and proxy disabled for loopback addresses.
pub fn build_http_agent(is_loopback: bool, timeout: Duration) -> Agent {
    let connect_timeout = HTTP_CONNECT_TIMEOUT.min(timeout);
    let mut builder = Agent::config_builder()
        .user_agent(concat!("NekoTerm/", env!("CARGO_PKG_VERSION")))
        .https_only(!is_loopback)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .timeout_connect(Some(connect_timeout))
        .timeout_per_read(Some(timeout))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(Arc::new(crate::tls_crypto_provider()))
                .build(),
        );
    if is_loopback {
        builder = builder.proxy(None);
    }
    builder.build().new_agent()
}
