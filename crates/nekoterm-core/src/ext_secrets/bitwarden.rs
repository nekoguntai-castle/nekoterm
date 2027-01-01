//! Bitwarden: `bw --nointeraction get item -- ID_OR_NAME`. `get item` searches, so the answer is
//! used only when its id or name is exactly the one asked for.

use super::command::{Tool, failed};
use super::{BitwardenConfig, BitwardenField, Cancel, LookupError, Manager, Runtime};
use serde_json::Value;
use zeroize::Zeroizing;

const PROGRAM: &str = "bw";

pub(super) fn lookup(
    rt: &Runtime,
    config: &BitwardenConfig,
    item: &str,
    field: &BitwardenField,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    let session = config.session.as_deref().filter(|s| !s.is_empty());
    let mut tool = Tool::new(rt, Manager::Bitwarden, PROGRAM, cancel).args([
        "--nointeraction",
        "get",
        "item",
        "--",
        item,
    ]);
    tool.keep_own_secrets = config.allow_env_session;
    if let Some(session) = session {
        tool.set_env.push(("BW_SESSION", session.into()));
        tool.secrets.push(session);
    }
    let out = tool.run()?;
    if !out.success {
        return Err(classify(&out.said, &out.detail));
    }
    let mut json: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| LookupError::Failed("bw did not answer with an item".into()))?;
    let value = pick(&json, item, field);
    super::wipe_json(&mut json);
    value
}

fn pick(
    json: &Value,
    item: &str,
    field: &BitwardenField,
) -> Result<Zeroizing<String>, LookupError> {
    let is = |key: &str| json.get(key).and_then(Value::as_str) == Some(item);
    if !is("id") && !is("name") {
        return Err(LookupError::NotFound(
            "Bitwarden has no item with exactly that id or name".into(),
        ));
    }
    let value = match field {
        BitwardenField::Password => json.pointer("/login/password"),
        BitwardenField::Notes => json.get("notes"),
        BitwardenField::Custom(name) => {
            let mut named = json
                .get("fields")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|f| f.get("name").and_then(Value::as_str) == Some(name));
            let first = named.next();
            if named.next().is_some() {
                return Err(LookupError::Ambiguous(
                    "the Bitwarden item has more than one field of that name".into(),
                ));
            }
            first.and_then(|f| f.get("value"))
        }
    };
    value
        .and_then(Value::as_str)
        .map(|v| Zeroizing::new(v.to_string()))
        .ok_or_else(|| LookupError::NotFound("the Bitwarden item has no such field".into()))
}

fn classify(said: &str, detail: &str) -> LookupError {
    if said.contains("not logged in") {
        LookupError::NotSignedIn("Bitwarden is not logged in (run `bw login`)".into())
    } else if said.contains("vault is locked") || said.contains("master password") {
        LookupError::Locked("Bitwarden is locked, or the saved session has expired".into())
    } else if said.contains("more than one result") {
        LookupError::Ambiguous(
            "more than one Bitwarden item matches; use the item id instead of the name".into(),
        )
    } else if said.contains("not found") {
        LookupError::NotFound("Bitwarden has no such item".into())
    } else {
        failed(PROGRAM, detail)
    }
}

pub(super) fn probe(rt: &Runtime, cancel: &Cancel) -> Result<String, LookupError> {
    let mut tool = Tool::new(rt, Manager::Bitwarden, PROGRAM, cancel);
    tool.keep_own_secrets = false;
    let found = tool.version()?;
    Ok(format!(
        "{found}. The session key was not tried, and no entry was read."
    ))
}
