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
    /// A sync wrote the shared sync file but then failed to update this computer.
    #[error("the sync file was updated, but this computer was not ({cause}); nothing was lost, sync again to finish")]
    RemoteUpdatedLocalFailed { cause: String },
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
    /// The import failed after it had already written into an external secret store, and putting
    /// the previous values back failed too (the keychain stopped answering). The entries named
    /// by `keys` hold imported values that no binding vouches for; `bookmarks` are their titles.
    #[error("the import failed ({cause}), and the saved password(s) of {} bookmark(s) could not be put back in the system keychain; they must be entered again: {}", .bookmarks.len(), .bookmarks.join(", "))]
    ImportRestoreFailed {
        cause: String,
        keys: Vec<crate::secrets::SecretKey>,
        bookmarks: Vec<String>,
    },
    /// A keychain call exceeded its deadline (or an earlier one did and the circuit breaker is
    /// open): see `keychain::Guard`. Distinct from `KeychainUnavailable` so callers can tell the
    /// user what to do and offer "try again".
    #[error("the system keychain did not answer")]
    KeychainNotAnswering,
    /// The keychain answers (it is alive) but a real operation did not finish: the user cancelled
    /// the wait, or it ran out (a locked keyring waiting for an unlock nobody did). The keychain
    /// is **not** marked broken; nothing was decided or changed.
    #[error("waiting for the system keychain was cancelled or ran out of time")]
    KeychainCancelled,
    /// An earlier call was given up on (cancelled or out of time) and the keychain has not
    /// finished it yet, so it is still showing its unlock dialog; nothing else is asked of it
    /// until it does. Returned by "try again" (calls made meanwhile get `KeychainCancelled`).
    #[error("the system keychain is still waiting for its unlock dialog")]
    KeychainStillWaiting,
    /// No secret service owns its name on the session bus right now (it is installed but not
    /// started yet, or not installed). Nothing was started to find out. In `Auto` this decides
    /// nothing for good; "try again" may start it.
    #[error("the system keychain is not running")]
    KeychainNotRunning,
    #[error("OS keychain error: {0}")]
    Keychain(String),
    #[error("unsupported export format: {0}")]
    BadExport(String),
    #[error("the import would now do something different from what was previewed (the data changed in between); nothing was imported. Preview it again")]
    ImportChanged,
    #[error("theme parse error: {0}")]
    ThemeParse(String),
    #[error(transparent)]
    QuickCommand(#[from] crate::quick_commands::QuickCommandError),
    #[error(transparent)]
    Layout(#[from] crate::layouts::LayoutError),
    #[error(transparent)]
    PinnedPath(#[from] crate::pinned_paths::PinnedPathError),
    #[error(transparent)]
    SerialMacro(#[from] crate::serial_macros::SerialMacroError),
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
