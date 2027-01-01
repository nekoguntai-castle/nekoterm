//! Shared zero-trust HTTP/JSON helper for opt-in API host discovery providers (Proxmox VE, NetBox).
//!
//! Security invariants:
//! * Remote endpoints MUST use `https://`; `http://` is accepted ONLY for loopback
//!   (`localhost`, loopback IPv4 `127.0.0.0/8`, `[::1]`).
//! * Rejects embedded credentials (`@` in authority), query strings, fragments, backslashes,
//!   whitespace, control characters, and zero ports.
//! * Strictly disables HTTP redirects (`max_redirects(0)` + explicit 3xx failure) so API tokens
//!   are never bounced to another host.
//! * Uses OS system certificate verification (`RootCerts::PlatformVerifier` + shared `ring`
//!   provider) with zero cert-bypass flags; surfaces clear CA trust guidance on TLS verify errors.
//! * Enforces bounded body reads (`max_bytes`, default 2 MiB) plus upfront `Content-Length` check,
//!   and scrubs secrets from all error strings.

use super::sanitize_text;
use crate::tool_io::endpoint::canonical_origin;
pub use crate::tool_io::endpoint::{
    HTTP_CONNECT_TIMEOUT, MAX_ENDPOINT_URL_LEN, ValidatedDiscoveryUrl, build_http_agent,
    validate_endpoint_url,
};
use serde_json::Value;
use ureq::Agent;
use ureq::http::Uri;
use zeroize::Zeroizing;

/// Validate that a pagination `next` URL has the EXACT same scheme and authority (`host[:port]`)
/// as `base`, with no embedded credentials, control chars, whitespace, or fragment.
///
/// Prevents a compromised or misconfigured server from redirecting API tokens to a different host.
pub fn validate_same_origin_url(
    base: &ValidatedDiscoveryUrl,
    next_url: &str,
) -> Result<String, String> {
    let trimmed = next_url.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ENDPOINT_URL_LEN {
        return Err("pagination URL is empty or too long".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '#' | '\\'))
    {
        return Err("pagination URL contains disallowed characters".into());
    }

    // Relative path starting with `/` (not `//host`) is resolved against the same origin.
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        let resolved = format!("{}{}", base.origin, trimmed);
        let uri: Uri = resolved
            .parse()
            .map_err(|_| "malformed pagination URL".to_string())?;
        if uri.authority().is_none_or(|a| a.as_str().contains('@')) {
            return Err("pagination URL has an invalid authority".into());
        }
        return Ok(resolved);
    }

    let uri: Uri = trimmed
        .parse()
        .map_err(|_| "malformed pagination URL".to_string())?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| "pagination URL is missing a scheme".to_string())?
        .to_ascii_lowercase();
    let auth = uri
        .authority()
        .ok_or_else(|| "pagination URL is missing an authority".to_string())?;
    if auth.as_str().contains('@') || auth.host().is_empty() {
        return Err("pagination URL must not contain embedded credentials".into());
    }
    let next_port = auth.port_u16();
    if auth.port().is_some() && next_port.is_none_or(|p| p == 0) {
        return Err("pagination URL has an invalid port".into());
    }
    let next_origin = canonical_origin(&scheme, auth.host(), next_port);
    if next_origin != base.origin {
        return Err(
            "pagination next URL points to a different origin; refused to prevent token leakage"
                .into(),
        );
    }
    Ok(trimmed.to_string())
}

/// Scrub any occurrence of `secret`, ANSI escapes, control chars, and bidi chars from an error.
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let replaced = if let Some(s) = secret.filter(|s| !s.is_empty()) {
        text.replace(s, "[REDACTED]")
    } else {
        text.to_string()
    };
    sanitize_text(&replaced, 220)
}

fn looks_like_tls_cert_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("certificate")
        || lower.contains("unknownissuer")
        || lower.contains("unknown issuer")
        || lower.contains("invalidcert")
        || lower.contains("self-signed")
        || lower.contains("self signed")
        || lower.contains("tls")
}

/// Issue a bounded HTTP GET expecting a JSON body (`<= max_bytes`), attaching an optional
/// `Authorization` header wrapped in `Zeroizing<String>`.
pub fn get_json_bounded(
    agent: &Agent,
    url: &str,
    auth_header: Option<&Zeroizing<String>>,
    secret_to_scrub: Option<&str>,
    max_bytes: usize,
    provider_name: &str,
) -> Result<Value, String> {
    let mut req = agent.get(url).header("Accept", "application/json");
    if let Some(auth) = auth_header {
        req = req.header("Authorization", auth.as_str());
    }

    let resp = req.call().map_err(|e| match e {
        ureq::Error::Timeout(_) => format!("{provider_name} request timed out"),
        other => {
            let raw = other.to_string();
            if looks_like_tls_cert_error(&raw) {
                format!(
                    "{provider_name} TLS certificate verification failed; trust its CA in the system certificate store"
                )
            } else {
                format!(
                    "{provider_name} request failed: {}",
                    redact_secret(&raw, secret_to_scrub)
                )
            }
        }
    })?;

    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!(
            "{provider_name} returned HTTP {status} redirect; redirects are refused"
        ));
    }
    if status == 401 || status == 403 {
        return Err(format!(
            "{provider_name} rejected authentication (HTTP {status})"
        ));
    }
    if !(200..300).contains(&status) {
        return Err(format!("{provider_name} returned HTTP {status}"));
    }

    if let Some(declared) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && declared > max_bytes as u64
    {
        return Err(format!(
            "{provider_name} response exceeded {max_bytes} byte limit"
        ));
    }

    let raw = resp
        .into_body()
        .with_config()
        .limit(max_bytes as u64)
        .read_to_vec()
        .map_err(|e| match e {
            ureq::Error::Timeout(_) => format!("{provider_name} response timed out"),
            ureq::Error::BodyExceedsLimit(_) => {
                format!("{provider_name} response exceeded {max_bytes} byte limit")
            }
            other => format!(
                "{provider_name} read error: {}",
                redact_secret(&other.to_string(), secret_to_scrub)
            ),
        })?;

    serde_json::from_slice::<Value>(&raw).map_err(|e| {
        format!(
            "invalid {provider_name} JSON: {}",
            redact_secret(&e.to_string(), secret_to_scrub)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_url_validator_enforces_https_loopback_and_no_creds() {
        let ok = validate_endpoint_url("https://pve.example.com:8006/").unwrap();
        assert_eq!(ok.base_url, "https://pve.example.com:8006");
        assert_eq!(ok.origin, "https://pve.example.com:8006");
        assert_eq!(ok.host, "pve.example.com");
        assert!(!ok.is_loopback);

        let local = validate_endpoint_url("http://127.0.0.1:8080/api").unwrap();
        assert!(local.is_loopback);
        assert_eq!(local.origin, "http://127.0.0.1:8080");

        let v6 = validate_endpoint_url("http://[::1]:8000").unwrap();
        assert!(v6.is_loopback);
        assert_eq!(v6.host, "::1");

        // Plain HTTP remote refused.
        assert!(validate_endpoint_url("http://pve.example.com:8006").is_err());
        // Embedded credentials refused.
        assert!(validate_endpoint_url("https://user:pass@pve.example.com").is_err());
        // Query, fragment, backslash, port 0 refused.
        assert!(validate_endpoint_url("https://pve.example.com?a=1").is_err());
        assert!(validate_endpoint_url("https://pve.example.com#frag").is_err());
        assert!(validate_endpoint_url("https://pve.example.com\\path").is_err());
        assert!(validate_endpoint_url("https://pve.example.com:0").is_err());
    }

    #[test]
    fn same_origin_pagination_guard_blocks_cross_origin_and_creds() {
        let base = validate_endpoint_url("https://netbox.example.com:8443").unwrap();
        assert!(
            validate_same_origin_url(
                &base,
                "https://netbox.example.com:8443/api/dcim/devices/?limit=200&offset=200"
            )
            .is_ok()
        );
        assert_eq!(
            validate_same_origin_url(&base, "/api/dcim/devices/?offset=200").unwrap(),
            "https://netbox.example.com:8443/api/dcim/devices/?offset=200"
        );
        // Default port normalization: https://host matches https://host:443 (and http://127.0.0.1 matches :80).
        let base_default_https = validate_endpoint_url("https://netbox.example.com").unwrap();
        assert_eq!(base_default_https.origin, "https://netbox.example.com");
        assert!(
            validate_same_origin_url(
                &base_default_https,
                "https://netbox.example.com:443/api/dcim/devices/?offset=200"
            )
            .is_ok()
        );
        let base_explicit_443 = validate_endpoint_url("https://netbox.example.com:443").unwrap();
        assert_eq!(base_explicit_443.origin, "https://netbox.example.com");
        assert!(
            validate_same_origin_url(
                &base_explicit_443,
                "https://netbox.example.com/api/dcim/devices/?offset=200"
            )
            .is_ok()
        );
        let base_local = validate_endpoint_url("http://127.0.0.1:80").unwrap();
        assert!(
            validate_same_origin_url(&base_local, "http://127.0.0.1/api/dcim/devices/").is_ok()
        );
        let base_v6 = validate_endpoint_url("http://[::1]:80").unwrap();
        assert_eq!(base_v6.origin, "http://[::1]");
        assert!(validate_same_origin_url(&base_v6, "http://[::1]/api/dcim/devices/").is_ok());
        // Different host, scheme, port, protocol-relative, or credentials must fail.
        assert!(validate_same_origin_url(&base, "https://evil.example.com/api/").is_err());
        assert!(validate_same_origin_url(&base, "http://netbox.example.com:8443/api/").is_err());
        assert!(validate_same_origin_url(&base, "https://netbox.example.com/api/").is_err());
        assert!(validate_same_origin_url(&base, "//evil.example.com/api/").is_err());
        assert!(
            validate_same_origin_url(&base, "https://u:p@netbox.example.com:8443/api/").is_err()
        );
    }

    #[test]
    fn redact_secret_scrubs_token_and_ansi() {
        let out = redact_secret("auth failed for tok_12345\x1b[31m!", Some("tok_12345"));
        assert!(!out.contains("tok_12345"));
        assert!(out.contains("[REDACTED]"));
        assert!(!out.contains('\x1b'));
    }
}
