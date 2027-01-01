//! 1Password: `op read --no-newline [--account A] -- op://vault/item[/section]/field`.

use super::command::{Tool, failed, text};
use super::{Cancel, LookupError, Manager, OnePasswordConfig, Runtime, check_name};
use zeroize::Zeroizing;

const PROGRAM: &str = "op";

pub(super) fn lookup(
    rt: &Runtime,
    config: &OnePasswordConfig,
    parts: &[&str],
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    let mut tool =
        Tool::new(rt, Manager::OnePassword, PROGRAM, cancel).args(["read", "--no-newline"]);
    if let Some(account) = config.account.as_deref().filter(|a| !a.is_empty()) {
        check_name("1Password account", account)?;
        tool = tool.args(["--account", account]);
    }
    let reference = format!("op://{}", parts.join("/"));
    let out = tool.args(["--", &reference]).run()?;
    if !out.success {
        return Err(classify(&out.said, &out.detail));
    }
    text(&out.stdout, PROGRAM)
}

fn classify(said: &str, detail: &str) -> LookupError {
    let has = |needles: &[&str]| needles.iter().any(|n| said.contains(n));
    if has(&[
        "not signed in",
        "not currently signed in",
        "no accounts configured",
        "session expired",
    ]) {
        LookupError::NotSignedIn(format!("1Password is not signed in: {detail}"))
    } else if has(&[
        "authorization prompt dismissed",
        "authorization denied",
        "authorization timeout",
    ]) {
        LookupError::Refused("1Password did not authorise the request".into())
    } else if has(&["more than one"]) {
        LookupError::Ambiguous(format!("1Password found more than one match: {detail}"))
    } else if has(&[
        "isn't a vault",
        "isn't an item",
        "isn't a field",
        "isn't a section",
        "not found",
    ]) {
        LookupError::NotFound(format!("1Password has no such entry: {detail}"))
    } else {
        failed(PROGRAM, detail)
    }
}

pub(super) fn probe(rt: &Runtime, cancel: &Cancel) -> Result<String, LookupError> {
    let found = Tool::new(rt, Manager::OnePassword, PROGRAM, cancel).version()?;
    Ok(format!(
        "{found}. Signing in was not tried, and no entry was read."
    ))
}
