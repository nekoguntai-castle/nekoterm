//! Passwords from external secret managers: 1Password (`op`), Bitwarden (`bw`), KeePassXC
//! (`keepassxc-cli`) and `pass` through their own command-line tools, HashiCorp Vault over HTTPS.
//!
//! [`lookup`] and [`probe`] block: call them off the UI thread. A manager that is not enabled
//! returns [`LookupError::Disabled`] before any program is looked for, file touched or socket
//! opened. No shell is used and no secret is ever an argument. Nothing is cached.

mod bitwarden;
mod command;
mod hashicorp_vault;
mod keepassxc;
mod onepassword;
mod unix_pass;

#[cfg(all(test, unix))]
mod fake_tool_tests;
#[cfg(all(test, unix))]
mod real_tool_tests;
#[cfg(test)]
mod vault_tests;

pub use crate::tool_io::run::Cancel;
use crate::tool_io::text::sanitize_text;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
use zeroize::Zeroizing;

/// The longest name, path or setting accepted.
const MAX_NAME_CHARS: usize = 512;
/// The longest text from a tool or server shown in an error.
const MAX_DETAIL_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Manager {
    OnePassword,
    Bitwarden,
    KeePassXc,
    HashiCorpVault,
    Pass,
}

impl Manager {
    pub const ALL: [Manager; 5] = [
        Manager::OnePassword,
        Manager::Bitwarden,
        Manager::KeePassXc,
        Manager::HashiCorpVault,
        Manager::Pass,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Manager::OnePassword => "1Password",
            Manager::Bitwarden => "Bitwarden",
            Manager::KeePassXc => "KeePassXC",
            Manager::HashiCorpVault => "HashiCorp Vault",
            Manager::Pass => "pass",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitwardenField {
    Password,
    Notes,
    /// A custom field, by its exact name.
    Custom(String),
}

/// What to look up. Holds entry names only; where to look is in [`Config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    OnePassword {
        vault: String,
        item: String,
        section: Option<String>,
        field: String,
    },
    Bitwarden {
        /// An item id or the exact item name.
        item: String,
        field: BitwardenField,
    },
    KeePassXc {
        entry: String,
        /// Usually `Password`.
        attribute: String,
    },
    HashiCorpVault {
        mount: String,
        path: String,
        field: String,
    },
    Pass {
        entry: String,
        /// `None`: the first line. Otherwise the `field: value` line.
        field: Option<String>,
    },
}

impl Lookup {
    pub fn manager(&self) -> Manager {
        match self {
            Lookup::OnePassword { .. } => Manager::OnePassword,
            Lookup::Bitwarden { .. } => Manager::Bitwarden,
            Lookup::KeePassXc { .. } => Manager::KeePassXc,
            Lookup::HashiCorpVault { .. } => Manager::HashiCorpVault,
            Lookup::Pass { .. } => Manager::Pass,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OnePasswordConfig {
    pub enabled: bool,
    pub account: Option<String>,
}

#[derive(Clone, Default)]
pub struct BitwardenConfig {
    pub enabled: bool,
    pub session: Option<Zeroizing<String>>,
    /// Use `BW_SESSION` from NekoTerm's environment when no session is saved.
    pub allow_env_session: bool,
}

#[derive(Clone, Default)]
pub struct KeePassXcConfig {
    pub enabled: bool,
    pub database: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
    pub password: Option<Zeroizing<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KvVersion {
    V1,
    #[default]
    V2,
}

#[derive(Clone, Default)]
pub struct HashiCorpConfig {
    pub enabled: bool,
    pub url: Option<String>,
    pub namespace: Option<String>,
    pub kv: KvVersion,
    pub token: Option<Zeroizing<String>>,
    /// Use `VAULT_TOKEN` from NekoTerm's environment when no token is saved.
    pub allow_env_token: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PassConfig {
    pub enabled: bool,
    /// `None`: `PASSWORD_STORE_DIR`, else `~/.password-store`.
    pub store_dir: Option<PathBuf>,
}

/// This computer's settings for every manager. All are off by default.
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub onepassword: OnePasswordConfig,
    pub bitwarden: BitwardenConfig,
    pub keepassxc: KeePassXcConfig,
    pub hashicorp: HashiCorpConfig,
    pub pass: PassConfig,
}

impl Config {
    pub fn is_enabled(&self, manager: Manager) -> bool {
        match manager {
            Manager::OnePassword => self.onepassword.enabled,
            Manager::Bitwarden => self.bitwarden.enabled,
            Manager::KeePassXc => self.keepassxc.enabled,
            Manager::HashiCorpVault => self.hashicorp.enabled,
            Manager::Pass => self.pass.enabled,
        }
    }
}

fn redacted(secret: &Option<Zeroizing<String>>) -> Option<&'static str> {
    secret.as_ref().map(|_| "[REDACTED]")
}

impl fmt::Debug for BitwardenConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitwardenConfig")
            .field("enabled", &self.enabled)
            .field("session", &redacted(&self.session))
            .field("allow_env_session", &self.allow_env_session)
            .finish()
    }
}

impl fmt::Debug for KeePassXcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeePassXcConfig")
            .field("enabled", &self.enabled)
            .field("database", &self.database)
            .field("key_file", &self.key_file)
            .field("password", &redacted(&self.password))
            .finish()
    }
}

impl fmt::Debug for HashiCorpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashiCorpConfig")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .field("namespace", &self.namespace)
            .field("kv", &self.kv)
            .field("token", &redacted(&self.token))
            .field("allow_env_token", &self.allow_env_token)
            .finish()
    }
}

/// Why a lookup gave no value. The text inside is ready to show: it is short, cleaned and holds
/// no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupError {
    Disabled(Manager),
    NotConfigured(String),
    ToolNotFound(String),
    Locked(String),
    NotSignedIn(String),
    NotFound(String),
    Ambiguous(String),
    Refused(String),
    TimedOut(Manager),
    TooLarge(Manager),
    Cancelled,
    Unsupported(String),
    Failed(String),
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LookupError::Disabled(m) => {
                write!(f, "{} is turned off on this computer", m.label())
            }
            LookupError::TimedOut(m) => write!(f, "{} did not answer in time", m.label()),
            LookupError::TooLarge(m) => write!(f, "the answer from {} is too large", m.label()),
            LookupError::Cancelled => f.write_str("the lookup was cancelled"),
            LookupError::NotConfigured(text)
            | LookupError::ToolNotFound(text)
            | LookupError::Locked(text)
            | LookupError::NotSignedIn(text)
            | LookupError::NotFound(text)
            | LookupError::Ambiguous(text)
            | LookupError::Refused(text)
            | LookupError::Unsupported(text)
            | LookupError::Failed(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for LookupError {}

/// What a lookup takes from the process around it, so that tests can replace it.
struct Runtime {
    /// Where programs are looked for, and the `PATH` they get.
    path: Vec<PathBuf>,
    /// NekoTerm's environment.
    env: Vec<(OsString, OsString)>,
    /// Added to a child's inherited environment before secrets are removed (tests only).
    child_env: Vec<(OsString, OsString)>,
    timeout: Option<Duration>,
}

impl Runtime {
    fn system() -> Self {
        let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        Self {
            path: command::search_path(std::env::var_os("PATH")),
            env,
            child_env: Vec::new(),
            timeout: None,
        }
    }

    fn var(&self, name: &str) -> Option<&OsString> {
        self.env
            .iter()
            .find(|(k, v)| command::env_name_is(k, name) && !v.is_empty())
            .map(|(_, v)| v)
    }

    fn timeout_for(&self, manager: Manager) -> Duration {
        self.timeout.unwrap_or(match manager {
            // The desktop app may ask for a fingerprint, and GPG for the key's passphrase.
            Manager::OnePassword | Manager::Pass => Duration::from_secs(60),
            _ => Duration::from_secs(15),
        })
    }
}

/// Fetch the value `lookup` names. Blocks until it is there, fails, times out or is cancelled.
pub fn lookup(
    lookup: &Lookup,
    config: &Config,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    // Checked before the runtime is gathered: a disabled manager does nothing at all.
    if !config.is_enabled(lookup.manager()) {
        return Err(LookupError::Disabled(lookup.manager()));
    }
    lookup_in(&Runtime::system(), lookup, config, cancel)
}

/// Check that a manager can be used, for a "Test" button. Returns a short line about what was
/// found, never a secret. Blocks.
pub fn probe(manager: Manager, config: &Config) -> Result<String, LookupError> {
    if !config.is_enabled(manager) {
        return Err(LookupError::Disabled(manager));
    }
    probe_in(&Runtime::system(), manager, config, &Cancel::new())
}

fn lookup_in(
    rt: &Runtime,
    lookup: &Lookup,
    config: &Config,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, LookupError> {
    let manager = lookup.manager();
    if !config.is_enabled(manager) {
        return Err(LookupError::Disabled(manager));
    }
    check(lookup)?;
    if cancel.is_cancelled() {
        return Err(LookupError::Cancelled);
    }
    let value = match lookup {
        Lookup::OnePassword {
            vault,
            item,
            section,
            field,
        } => {
            let parts = [Some(vault), Some(item), section.as_ref(), Some(field)];
            let parts: Vec<&str> = parts.into_iter().flatten().map(String::as_str).collect();
            onepassword::lookup(rt, &config.onepassword, &parts, cancel)
        }
        Lookup::Bitwarden { item, field } => {
            bitwarden::lookup(rt, &config.bitwarden, item, field, cancel)
        }
        Lookup::KeePassXc { entry, attribute } => {
            keepassxc::lookup(rt, &config.keepassxc, entry, attribute, cancel)
        }
        Lookup::HashiCorpVault { mount, path, field } => {
            hashicorp_vault::lookup(rt, &config.hashicorp, mount, path, field, cancel)
        }
        Lookup::Pass { entry, field } => {
            unix_pass::lookup(rt, &config.pass, entry, field.as_deref(), cancel)
        }
    }?;
    finish(value)
}

fn probe_in(
    rt: &Runtime,
    manager: Manager,
    config: &Config,
    cancel: &Cancel,
) -> Result<String, LookupError> {
    if !config.is_enabled(manager) {
        return Err(LookupError::Disabled(manager));
    }
    match manager {
        Manager::OnePassword => onepassword::probe(rt, cancel),
        Manager::Bitwarden => bitwarden::probe(rt, cancel),
        Manager::KeePassXc => keepassxc::probe(rt, &config.keepassxc, cancel),
        Manager::HashiCorpVault => hashicorp_vault::probe(rt, &config.hashicorp, cancel),
        Manager::Pass => unix_pass::probe(rt, &config.pass, cancel),
    }
}

/// Drop one trailing line ending, and refuse what cannot be a password. Spaces stay.
fn finish(mut value: Zeroizing<String>) -> Result<Zeroizing<String>, LookupError> {
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if value.is_empty() {
        return Err(LookupError::NotFound("the value is empty".into()));
    }
    if value.contains(['\n', '\r']) {
        return Err(LookupError::Refused(
            "the value has more than one line, so it cannot be used as a password".into(),
        ));
    }
    Ok(value)
}

/// Control, bidi and invisible characters: those [`sanitize_text`] removes.
fn has_hidden_chars(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{00ad}'
                    | '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
    })
}

fn refuse(what: &str, why: &str) -> LookupError {
    LookupError::Refused(format!("the {what} {why}"))
}

/// A name that is one argument or part of one.
fn check_name(what: &str, value: &str) -> Result<(), LookupError> {
    if value.is_empty() {
        return Err(refuse(what, "is empty"));
    }
    if value.chars().count() > MAX_NAME_CHARS {
        return Err(refuse(what, "is too long"));
    }
    if has_hidden_chars(value) {
        return Err(refuse(what, "has control or invisible characters"));
    }
    if value.starts_with('-') {
        return Err(refuse(what, "starts with '-'"));
    }
    if value == "." || value == ".." {
        return Err(refuse(what, "is '.' or '..'"));
    }
    Ok(())
}

/// A name made of `/`-separated parts.
fn check_path(what: &str, value: &str) -> Result<(), LookupError> {
    if value.chars().count() > MAX_NAME_CHARS {
        return Err(refuse(what, "is too long"));
    }
    value.split('/').try_for_each(|part| check_name(what, part))
}

fn check(lookup: &Lookup) -> Result<(), LookupError> {
    match lookup {
        Lookup::OnePassword {
            vault,
            item,
            section,
            field,
        } => {
            let parts = [
                ("vault", Some(vault)),
                ("item", Some(item)),
                ("section", section.as_ref()),
                ("field", Some(field)),
            ];
            for (what, part) in parts {
                if let Some(part) = part {
                    check_name(what, part)?;
                    if part.contains(['/', '?']) {
                        return Err(refuse(what, "has '/' or '?'"));
                    }
                }
            }
            Ok(())
        }
        Lookup::Bitwarden { item, field } => {
            check_path("item", item)?;
            match field {
                BitwardenField::Custom(name) => check_name("field", name),
                BitwardenField::Password | BitwardenField::Notes => Ok(()),
            }
        }
        Lookup::KeePassXc { entry, attribute } => {
            check_path("entry", entry)?;
            check_name("attribute", attribute)
        }
        Lookup::HashiCorpVault { mount, path, field } => {
            check_path("mount", mount)?;
            check_path("path", path)?;
            check_name("field", field)?;
            let first = mount.split('/').next().unwrap_or_default();
            if ["sys", "auth", "cubbyhole", "identity"]
                .iter()
                .any(|m| first.eq_ignore_ascii_case(m))
            {
                return Err(refuse("mount", "is not a secrets engine"));
            }
            Ok(())
        }
        Lookup::Pass { entry, field } => {
            check_path("entry", entry)?;
            field.as_deref().map_or(Ok(()), |f| check_name("field", f))
        }
    }
}

/// Text from a tool or server, made safe to show: every known secret removed, cleaned and short.
fn clean_detail(raw: &str, secrets: &[&str]) -> String {
    let remove = |text: &str| {
        let mut text = Zeroizing::new(text.to_string());
        for secret in secrets {
            let secret = secret.trim();
            if !secret.is_empty() {
                text = Zeroizing::new(text.replace(secret, "[REDACTED]"));
            }
        }
        text
    };
    // Again after cleaning: removing escape sequences can join the parts of a secret.
    let cleaned = Zeroizing::new(sanitize_text(&remove(raw), usize::MAX));
    sanitize_text(&remove(&cleaned), MAX_DETAIL_CHARS)
}

/// Wipe every string of a parsed answer. The parser's own scratch space is out of reach.
fn wipe_json(value: &mut serde_json::Value) {
    use serde_json::Value;
    use zeroize::Zeroize;
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(items) => items.iter_mut().for_each(wipe_json),
        Value::Object(map) => map.values_mut().for_each(wipe_json),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}
