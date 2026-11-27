//! Typed errors. No variant ever carries secret material.

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("i/o error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("database schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("migration to version {version} failed: {reason}")]
    Migration { version: u32, reason: String },
    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },
    #[error("{kind} already exists: {id}")]
    AlreadyExists { kind: &'static str, id: String },
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("{0} is built in and read-only")]
    ReadOnly(String),
    #[error("moving a group beneath itself or its own descendant would create a cycle")]
    Cycle,
    #[error("the secret vault is locked")]
    VaultLocked,
    #[error("the secret vault has not been set up")]
    VaultNotInitialised,
    #[error("the secret vault is already set up")]
    VaultAlreadyInitialised,
    #[error("the vault was changed by another handle or process (password change or reset); unlock again")]
    VaultChanged,
    #[error(
        "the configured secret backend changed since this handle was created; request a new one"
    )]
    BackendChanged,
    #[error("this bookmark no longer points to {was}; it points to {now}")]
    DestinationChanged { was: String, now: String },
    #[error("wrong master password or passphrase")]
    WrongPassword,
    #[error("encrypted data failed authentication (corrupted or tampered)")]
    Tampered,
    #[error("key derivation or cipher failure: {0}")]
    Crypto(String),
    #[error("OS keychain unavailable: {0}")]
    KeychainUnavailable(String),
    /// A keychain call exceeded its deadline (or an earlier one did and the circuit breaker is
    /// open): see `keychain::Guard`. Distinct from `KeychainUnavailable` so callers can tell the
    /// user what to do and offer "try again".
    #[error("the system keychain did not answer")]
    KeychainNotAnswering,
    #[error("OS keychain error: {0}")]
    Keychain(String),
    #[error("unsupported export format: {0}")]
    BadExport(String),
    #[error("the import would now do something different from what was previewed (the data changed in between); nothing was imported. Preview it again")]
    ImportChanged,
    #[error("theme parse error: {0}")]
    ThemeParse(String),
    #[error("no suitable data directory could be determined")]
    NoDataDir,
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
    pub(crate) fn not_found(kind: &'static str, id: &str) -> Self {
        Error::NotFound {
            kind,
            id: id.to_string(),
        }
    }
}
