//! `nekoterm-store`: NekoTerm's persistent data, with no UI dependency.
//!
//! * [`Store`]: SQLite (WAL) with forward-only migrations; `Send + Sync`,
//!   cheap to clone, blocking and synchronous (no async runtime).
//! * Bookmarks and groups ([`model`], [`Store::create_bookmark`], [`Store::tree`], ...).
//! * Secrets ([`secrets::SecretStore`]) via the OS keychain or an encrypted
//!   in-database [`vault::Vault`]; secrets never appear in bookmark rows.
//! * Settings with change notification, themes (including iTerm2 import),
//!   connection history.
//! * Versioned JSON export/import.
//!
//! See the crate README for the schema, threat model and export format.

#![cfg_attr(test, recursion_limit = "512")]

pub mod ai_threads;
pub mod binding;
pub mod bookmarks;
pub mod crypto;
pub mod data_dir_rule;
pub mod env_label;
pub mod error;
pub mod exchange;
pub mod ext_secrets;
pub mod history;
pub mod importers;
pub mod itermcolors;
pub mod keychain;
pub(crate) mod keychain_live;
pub mod layouts;
pub mod lease;
pub mod migrations;
pub mod model;
pub mod pinned_paths;
pub mod profiles;
pub mod quick_commands;
pub mod secrets;
pub mod serial_macros;
pub mod settings;
pub mod settings_json;
pub mod settings_registry;
pub mod store;
pub mod stream_model;
pub mod sync;
mod sync_fs;
pub mod theme;
pub mod toolbar;
pub mod transfer_ledger;
pub mod triggers;
pub mod util;
pub mod vault;

pub use ai_threads::{AiThread, NewAiMessage, StoredAiMessage};
pub use binding::{Destination, SecretRead};
pub use error::{Error, Result};
pub use ext_secrets::{
    ExternalProvider, ExternalRef, ExternalSecretsSettings, ExternalToken, SavedVaultToken,
    VaultServer,
};
pub use layouts::{
    LayoutAxis, LayoutChild, LayoutError, LayoutNode, LayoutParam, PaneTemplate, PaneTemplateKind,
    SavedLayout,
};
pub use model::{Bookmark, BookmarkSummary, DeleteMode, Group, Session, SessionKind};
pub use pinned_paths::{PinnedPath, PinnedPathError};
pub use quick_commands::{QuickCommand, QuickCommandError, QuickCommandInput};
pub use secrets::{SecretKey, SecretStore, SecretString};
pub use serial_macros::{
    SerialMacro, SerialMacroError, SerialMacroInput, SerialMacroKind, SerialMacroSuffix,
};
pub use settings::AppSettings;
pub use store::{default_data_dir, default_export_dir, StartupSnapshot, Store, StoreEvent};
pub use theme::{Color, Theme};
pub use transfer_ledger::{
    TransferDirection, TransferLedgerEntry, TransferProtocol, TransferStatus, RETRY_NOTE_MARK,
    WAITING_NOTE_PREFIX,
};
pub use vault::Vault;
