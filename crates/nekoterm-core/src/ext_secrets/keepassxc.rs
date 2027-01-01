//! KeePassXC: `keepassxc-cli show -q -s -a ATTR [-k KEYFILE] [--no-password] -- DB ENTRY`, with
//! the database password on stdin.

use super::command::{Tool, failed, find_program, text};
use super::{Cancel, KeePassXcConfig, LookupError, Manager, Runtime};
use std::ffi::OsString;
use std::path::Path;
use zeroize::Zeroizing;

const PROGRAM: &str = "keepassxc-cli";

/// A configured file: absolute (so it is never taken for an option) and present.
fn local_file<'a>(path: Option<&'a Path>, what: &str) -> Result<Option<&'a Path>, LookupError> {
    let Some(path) = path.filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(None);
    };
    if !path.is_absolute() || !path.is_file() {
        return Err(LookupError::NotConfigured(format!(
            "the KeePassXC {what} is not a file with a full path"
        )));
    }
    Ok(Some(path))
}

fn database(config: &KeePassXcConfig) -> Result<&Path, LookupError> {
    local_file(config.database.as_deref(), "database")?
        .ok_or_else(|| LookupError::NotConfigured("no KeePassXC database is set".into()))
}

pub(super) fn lookup(
    rt: &Runtime,
    config: &KeePassXcConfig,
    entry: &str,
    attribute: &str,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    let database = database(config)?;
    let key_file = local_file(config.key_file.as_deref(), "key file")?;
    let password = config.password.as_deref().filter(|p| !p.is_empty());

    let mut args: Vec<OsString> = ["show", "-q", "-s", "-a", attribute]
        .map(OsString::from)
        .into();
    if let Some(key_file) = key_file {
        args.extend(["-k".into(), key_file.into()]);
    }
    let stdin = match password {
        Some(password) => {
            if password.contains(['\n', '\r']) {
                return Err(LookupError::NotConfigured(
                    "the saved KeePassXC database password has a line break".into(),
                ));
            }
            // Sized up front: a buffer that grows leaves copies behind.
            let mut line = Zeroizing::new(Vec::with_capacity(password.len() + 1));
            line.extend_from_slice(password.as_bytes());
            line.push(b'\n');
            Some(line)
        }
        None if key_file.is_some() => {
            args.push("--no-password".into());
            None
        }
        None => {
            return Err(LookupError::Locked(
                "no KeePassXC database password or key file is saved".into(),
            ));
        }
    };
    args.extend(["--".into(), database.into(), entry.into()]);

    let mut tool = Tool::new(rt, Manager::KeePassXc, PROGRAM, cancel).args(args);
    tool.stdin = stdin;
    tool.secrets.extend(password.map(String::as_str));
    let out = tool.run()?;
    if !out.success {
        return Err(classify(&out.said, &out.detail));
    }
    text(&out.stdout, PROGRAM)
}

fn classify(said: &str, detail: &str) -> LookupError {
    // With -q a wrong password gives exit 1 and no text.
    if said.is_empty() || said.contains("invalid credentials") {
        LookupError::Locked(
            "KeePassXC could not open the database; check the password and key file".into(),
        )
    } else if said.contains("could not find entry") {
        LookupError::NotFound("the KeePassXC database has no such entry".into())
    } else if said.contains("unknown attribute") {
        LookupError::NotFound("the KeePassXC entry has no such attribute".into())
    } else {
        failed(PROGRAM, detail)
    }
}

pub(super) fn probe(
    rt: &Runtime,
    config: &KeePassXcConfig,
    cancel: &Cancel,
) -> Result<String, LookupError> {
    find_program(rt, PROGRAM)?;
    database(config)?;
    local_file(config.key_file.as_deref(), "key file")?;
    let found = Tool::new(rt, Manager::KeePassXc, PROGRAM, cancel).version()?;
    let files = match config.key_file {
        Some(_) => "database file and the key file are",
        None => "database file is",
    };
    Ok(format!(
        "{found}. The {files} there. The database was not opened."
    ))
}
