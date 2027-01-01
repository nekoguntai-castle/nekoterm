//! HashiCorp Vault over its HTTP API: KV version 1 and 2. No redirects, https except to
//! loopback, a 256 KiB body cap. The token is never part of an error.

use super::{
    Cancel, HashiCorpConfig, KvVersion, LookupError, Manager, Runtime, clean_detail, wipe_json,
};
use crate::tool_io::endpoint::{ValidatedDiscoveryUrl, build_http_agent, validate_endpoint_url};
use crate::tool_io::run::{POLL, read_capped};
use serde_json::Value;
use std::fmt::Write as _;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_BODY: usize = 256 * 1024;
const MANAGER: Manager = Manager::HashiCorpVault;

/// Everything one request needs, checked.
struct Server {
    url: ValidatedDiscoveryUrl,
    token: Zeroizing<String>,
    namespace: Option<String>,
}

fn server(rt: &Runtime, config: &HashiCorpConfig) -> Result<Server, LookupError> {
    let url = config
        .url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| LookupError::NotConfigured("no Vault server address is set".into()))?;
    let url = validate_endpoint_url(url).map_err(|why| {
        LookupError::NotConfigured(format!("the Vault server address is not usable: {why}"))
    })?;

    let saved = config.token.as_deref().filter(|t| !t.trim().is_empty());
    let token = match saved {
        Some(token) => Some(token.as_str()),
        None if config.allow_env_token => rt.var("VAULT_TOKEN").and_then(|v| v.to_str()),
        None => None,
    };
    let token = token
        .map(|t| Zeroizing::new(t.trim().to_string()))
        .filter(|t| !t.is_empty())
        .ok_or_else(|| LookupError::NotSignedIn("no Vault token is saved".into()))?;
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(LookupError::NotConfigured(
            "the Vault token has characters that a token cannot have".into(),
        ));
    }

    let namespace = config.namespace.clone().filter(|n| !n.is_empty());
    if let Some(ns) = &namespace
        && !ns.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(LookupError::NotConfigured(
            "the Vault namespace has spaces or unusual characters".into(),
        ));
    }
    Ok(Server {
        url,
        token,
        namespace,
    })
}

/// `/`-separated segments, each percent-encoded, appended to `out`.
fn push_encoded(out: &mut String, path: &str) {
    for segment in path.split('/') {
        out.push('/');
        for b in segment.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
}

struct Reply {
    status: u16,
    body: Zeroizing<Vec<u8>>,
}

fn request(server: Server, url: String, timeout: Duration) -> Result<Reply, LookupError> {
    let agent = build_http_agent(server.url.is_loopback, timeout);
    let mut request = agent
        .get(&url)
        .header("Accept", "application/json")
        .header("X-Vault-Token", server.token.as_str())
        .header("X-Vault-Request", "true");
    if let Some(namespace) = &server.namespace {
        request = request.header("X-Vault-Namespace", namespace);
    }
    let token = server.token.as_str();
    let response = request.call().map_err(|e| match e {
        ureq::Error::Timeout(_) => LookupError::TimedOut(MANAGER),
        other => {
            let detail = clean_detail(&other.to_string(), &[token]);
            let lower = detail.to_ascii_lowercase();
            if lower.contains("certificate") || lower.contains("unknownissuer") {
                LookupError::Failed(
                    "the Vault server's certificate was not accepted; trust its CA in the \
                     system certificate store"
                        .into(),
                )
            } else {
                LookupError::Failed(format!("the Vault request failed: {detail}"))
            }
        }
    })?;
    let status = response.status().as_u16();
    // A redirect body is of no use, and its target must never see the token.
    if (300..400).contains(&status) {
        return Err(LookupError::Refused(format!(
            "Vault answered with a redirect (HTTP {status}), which is not followed"
        )));
    }
    let body = read_capped(response.into_body().into_reader(), MAX_BODY + 1, false);
    if body.len() > MAX_BODY {
        return Err(LookupError::TooLarge(MANAGER));
    }
    Ok(Reply { status, body })
}

/// [`request`] on a thread of its own, so that a cancel is answered at once. An abandoned
/// request ends by its own timeout.
fn send(
    server: Server,
    url: String,
    timeout: Duration,
    cancel: &Cancel,
) -> Result<Reply, LookupError> {
    if cancel.is_cancelled() {
        return Err(LookupError::Cancelled);
    }
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("ext-secret-vault".into())
        .spawn(move || {
            let _ = tx.send(request(server, url, timeout));
        })
        .map_err(|_| LookupError::Failed("failed to start the request thread".into()))?;
    let deadline = Instant::now() + timeout;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(reply) => return reply,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(LookupError::Failed("the Vault request ended early".into()));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if cancel.is_cancelled() {
            return Err(LookupError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(LookupError::TimedOut(MANAGER));
        }
    }
}

fn status_error(status: u16) -> LookupError {
    match status {
        401 | 403 => LookupError::Refused(format!(
            "Vault refused the request (HTTP {status}): the token is not valid or may not read \
             this path"
        )),
        503 => LookupError::Locked("Vault is sealed or unavailable (HTTP 503)".into()),
        _ => LookupError::Failed(format!("Vault answered HTTP {status}")),
    }
}

/// Why a 404: a deleted version, the wrong KV version, or nothing there.
fn not_found(json: Option<&Value>) -> LookupError {
    let deleted = json.is_some_and(|j| j.pointer("/data/data").is_some_and(Value::is_null));
    let warned = json.is_some_and(|j| {
        j.get("warnings")
            .and_then(Value::as_array)
            .is_some_and(|w| !w.is_empty())
    });
    LookupError::NotFound(
        if deleted {
            "that version of the Vault secret was deleted"
        } else if warned {
            "Vault found nothing there; check the KV version set for this server"
        } else {
            "Vault has no secret at that path"
        }
        .into(),
    )
}

pub(super) fn lookup(
    rt: &Runtime,
    config: &HashiCorpConfig,
    mount: &str,
    path: &str,
    field: &str,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    let server = server(rt, config)?;
    let mut url = format!("{}/v1", server.url.base_url);
    push_encoded(&mut url, mount);
    if config.kv == KvVersion::V2 {
        url.push_str("/data");
    }
    push_encoded(&mut url, path);

    let reply = send(server, url, rt.timeout_for(MANAGER), cancel)?;
    let mut json: Option<Value> = serde_json::from_slice(&reply.body).ok();
    let value = match reply.status {
        200 => pick(json.as_ref(), config.kv, field),
        404 => Err(not_found(json.as_ref())),
        status => Err(status_error(status)),
    };
    if let Some(json) = &mut json {
        wipe_json(json);
    }
    value
}

fn pick(
    json: Option<&Value>,
    kv: KvVersion,
    field: &str,
) -> Result<Zeroizing<String>, LookupError> {
    let pointer = match kv {
        KvVersion::V1 => "/data",
        KvVersion::V2 => "/data/data",
    };
    let json = json.ok_or_else(|| {
        LookupError::Failed("the Vault answer is not readable or not complete".into())
    })?;
    let data = json
        .pointer(pointer)
        .and_then(Value::as_object)
        .ok_or_else(|| {
            LookupError::Failed(
                "the Vault answer has no secret data; check the KV version set for this server"
                    .into(),
            )
        })?;
    match data.get(field) {
        Some(Value::String(value)) => Ok(Zeroizing::new(value.clone())),
        Some(_) => Err(LookupError::Refused("the Vault field is not text".into())),
        None => Err(LookupError::NotFound(
            "the Vault secret has no such field".into(),
        )),
    }
}

/// Ask the server about the token itself; the answer is not kept.
pub(super) fn probe(
    rt: &Runtime,
    config: &HashiCorpConfig,
    cancel: &Cancel,
) -> Result<String, LookupError> {
    let server = server(rt, config)?;
    let url = format!("{}/v1/auth/token/lookup-self", server.url.base_url);
    let reply = send(server, url, rt.timeout_for(MANAGER), cancel)?;
    match reply.status {
        200 => Ok("Vault accepted the token".into()),
        status => Err(status_error(status)),
    }
}
