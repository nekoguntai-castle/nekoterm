//! `pass`: `pass show -- ENTRY`, only for an entry that is a file in the store (for a folder
//! `pass` prints a listing and succeeds). Unix only.

use super::command::{Tool, failed, find_program, text};
use super::{Cancel, LookupError, Manager, PassConfig, Runtime};
use std::path::PathBuf;
use zeroize::Zeroizing;

const PROGRAM: &str = "pass";

fn supported() -> Result<(), LookupError> {
    if cfg!(unix) {
        Ok(())
    } else {
        Err(LookupError::Unsupported(
            "pass works only on Linux and macOS".into(),
        ))
    }
}

fn store(rt: &Runtime, config: &PassConfig) -> Result<PathBuf, LookupError> {
    let set = config
        .store_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| rt.var("PASSWORD_STORE_DIR").map(PathBuf::from));
    let dir = set
        .or_else(|| {
            rt.var("HOME")
                .map(|h| PathBuf::from(h).join(".password-store"))
        })
        .filter(|d| d.is_absolute() && d.is_dir());
    dir.ok_or_else(|| LookupError::NotConfigured("the password store folder does not exist".into()))
}

pub(super) fn lookup(
    rt: &Runtime,
    config: &PassConfig,
    entry: &str,
    field: Option<&str>,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    supported()?;
    let store = store(rt, config)?;
    if !store.join(format!("{entry}.gpg")).is_file() {
        return Err(LookupError::NotFound(
            "the password store has no such entry".into(),
        ));
    }
    let mut tool = Tool::new(rt, Manager::Pass, PROGRAM, cancel).args(["show", "--", entry]);
    tool.set_env.push(("PASSWORD_STORE_DIR", store.into()));
    let out = tool.run()?;
    if !out.success {
        return Err(classify(&out.said, &out.detail));
    }
    pick(&text(&out.stdout, PROGRAM)?, field)
}

/// The first line, or the value of the one `field: value` line after it.
fn pick(body: &str, field: Option<&str>) -> Result<Zeroizing<String>, LookupError> {
    let mut lines = body.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let first = lines.next().unwrap_or_default();
    let Some(field) = field else {
        return Ok(Zeroizing::new(first.to_string()));
    };
    let wanted = field.to_lowercase();
    let mut values = lines.filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.to_lowercase() == wanted).then(|| value.strip_prefix(' ').unwrap_or(value))
    });
    let Some(value) = values.next() else {
        return Err(LookupError::NotFound(
            "the password store entry has no such field".into(),
        ));
    };
    if values.next().is_some() {
        return Err(LookupError::Ambiguous(
            "the password store entry has more than one field of that name".into(),
        ));
    }
    Ok(Zeroizing::new(value.to_string()))
}

fn classify(said: &str, detail: &str) -> LookupError {
    if said.contains("cancelled") || said.contains("canceled") {
        LookupError::Refused("the GPG passphrase request was cancelled".into())
    } else if said.contains("decryption failed") {
        LookupError::Locked(format!("GPG could not decrypt the entry: {detail}"))
    } else if said.contains("not in the password store") {
        LookupError::NotFound("the password store has no such entry".into())
    } else {
        failed(PROGRAM, detail)
    }
}

pub(super) fn probe(
    rt: &Runtime,
    config: &PassConfig,
    cancel: &Cancel,
) -> Result<String, LookupError> {
    supported()?;
    find_program(rt, PROGRAM)?;
    store(rt, config)?;
    let found = Tool::new(rt, Manager::Pass, PROGRAM, cancel).version()?;
    Ok(format!(
        "{found}. The store folder is there. No entry was decrypted."
    ))
}
