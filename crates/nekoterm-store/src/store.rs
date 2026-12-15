//! The `Store` handle: one SQLite connection behind a mutex, shared by clone.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;

use crate::error::{Error, Result};
use crate::migrations;
use crate::settings::SettingsChange;

pub(crate) type Listener = Arc<dyn Fn(&SettingsChange) + Send + Sync>;
pub(crate) type EventListener = Arc<dyn Fn(&StoreEvent) + Send + Sync>;

/// Change events emitted after local store mutations (never during `sync::apply_sync` pulls,
/// and never for machine-local usage counters like `touch_bookmark`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreEvent {
    Bookmarks,
    Groups,
    Profiles,
    Themes,
    QuickCommands,
    Layouts,
    PinnedPathsChanged,
    TransferLedgerChanged,
    Settings(Vec<String>),
}

pub(crate) struct Inner {
    pub(crate) conn: Mutex<Connection>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) listeners: Mutex<Vec<(u64, Listener)>>,
    pub(crate) next_listener: Mutex<u64>,
    pub(crate) profile_listeners: Mutex<Vec<(u64, crate::profiles::ProfileListener)>>,
    pub(crate) event_listeners: Mutex<Vec<(u64, EventListener)>>,
    /// Derived vault key while unlocked; shared by every `Vault` handle.
    pub(crate) vault_key: Mutex<Option<crate::vault::CachedKey>>,
    /// Lock generation and the holders to wipe when it advances (see `lease.rs`).
    pub(crate) lock_state: Arc<crate::lease::LockState>,
    /// Taken by every save, delete and move of saved secrets, so a move cannot read a target copy,
    /// have a save replace it, and then write the old one back.
    pub(crate) secret_lock: Mutex<()>,
    /// The keychain handle Store::purge_keychain_keys uses instead of the real keychain (tests).
    pub(crate) keychain_override: Mutex<Option<Arc<dyn crate::secrets::SecretStore>>>,
}

/// Handle to the persistent store. Cheap to clone; `Send + Sync`, so it can be
/// moved to or shared with background threads. All methods are blocking and
/// short; there is no async runtime involved.
#[derive(Clone)]
pub struct Store {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

/// File name of the database inside the data directory.
pub const DB_FILE_NAME: &str = "nekoterm.db";

/// Platform data directory: `$XDG_DATA_HOME/nekoterm` (Linux),
/// `~/Library/Application Support/nekoterm` (macOS), `%APPDATA%\nekoterm`
/// (Windows). `NEKOTERM_DATA_DIR` overrides it. The rule is [`crate::data_dir_rule`], shared with
/// the Windows setup's `/purge`.
pub fn default_data_dir() -> Result<PathBuf> {
    crate::data_dir_rule::data_dir_from_env(dirs::data_dir()).ok_or(Error::NoDataDir)
}

/// Where an export is proposed: the user's Documents folder, else the home directory, else the
/// working directory (never the application's own data folder, which is not a place to look for
/// a backup). `NEKOTERM_EXPORT_DIR` overrides it (the test scripts use it).
pub fn default_export_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("NEKOTERM_EXPORT_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

impl Store {
    /// Open (creating and migrating if needed) the store in the platform data dir.
    pub fn open_default() -> Result<Store> {
        Store::open_in_dir(default_data_dir()?)
    }

    /// Open `<dir>/nekoterm.db`, creating `dir` if needed.
    pub fn open_in_dir(dir: impl AsRef<Path>) -> Result<Store> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        warn_restrict("data directory", try_restrict_dir(dir));
        Store::open(dir.join(DB_FILE_NAME))
    }

    /// Open the database file at `path`, migrating it to the latest schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let path = path.as_ref().to_path_buf();
        let conn = open_conn(&path)?;
        let store = Store::from_conn(conn, Some(path.clone()))?;
        // The migrations just wrote the `-wal`/`-shm` sidecars (SQLite makes them lazily).
        restrict_database_files(&path);
        Ok(store)
    }

    /// An in-memory store, for tests and previews.
    pub fn open_in_memory() -> Result<Store> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "secure_delete", true)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.set_prepared_statement_cache_capacity(64);
        Store::from_conn(conn, None)
    }

    fn from_conn(mut conn: Connection, path: Option<PathBuf>) -> Result<Store> {
        let v = migrations::current_version(&conn)?;
        if v > migrations::latest_version() {
            return Err(Error::SchemaTooNew {
                found: v,
                supported: migrations::latest_version(),
            });
        }
        if v < migrations::latest_version() {
            // Table rebuilds in migrations need enforcement off; it is switched on
            // afterwards, and each migration runs `foreign_key_check` itself.
            conn.pragma_update(None, "foreign_keys", false)?;
            migrations::migrate(&mut conn)?;
        }
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok(Store {
            inner: Arc::new(Inner {
                conn: Mutex::new(conn),
                path,
                listeners: Mutex::new(Vec::new()),
                next_listener: Mutex::new(1),
                profile_listeners: Mutex::new(Vec::new()),
                event_listeners: Mutex::new(Vec::new()),
                vault_key: Mutex::new(None),
                lock_state: Arc::default(),
                secret_lock: Mutex::new(()),
                keychain_override: Mutex::new(None),
            }),
        })
    }

    /// Path of the database file (`None` for in-memory stores).
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    /// Run raw SQL on the connection, bypassing every check. For tests that need data an older
    /// build or a hand edit could have left behind; not for application code.
    #[doc(hidden)]
    pub fn with_raw_for_tests(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<()>,
    ) -> Result<()> {
        self.with_conn(|c| Ok(f(c)?))
    }

    /// Current schema version of the open database.
    pub fn schema_version(&self) -> Result<u32> {
        self.with_conn(migrations::current_version)
    }

    pub(crate) fn lock(&self) -> ConnGuard<'_> {
        // A panic in another thread mid-query leaves SQLite itself consistent
        // (transactions roll back on drop), so recover from poisoning.
        let g = self.inner.conn.lock().unwrap_or_else(|e| e.into_inner());
        crate::secrets::LOCK_HELD.with(|h| h.set(true));
        ConnGuard(g)
    }

    pub(crate) fn with_conn<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        let out = {
            let guard = self.lock();
            f(&guard)
        };
        self.inner.lock_state.deliver();
        out
    }

    /// Run `f` inside one write transaction; commits on `Ok`, rolls back on `Err`.
    ///
    /// The transaction is `BEGIN IMMEDIATE`: the write lock is taken up front,
    /// so waiting for another connection honours the busy timeout instead of
    /// failing instantly when a read-then-write upgrade hits a held lock.
    pub(crate) fn with_tx<R>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<R>,
    ) -> Result<R> {
        self.with_tx_then(f, |r| r)
    }

    /// Run `f` inside one write transaction, then run `after_commit` while still holding the
    /// connection mutex (so in-memory caches stay atomic with the committed SQLite row with
    /// lock order `conn -> cache`). Lock observers are delivered after releasing the mutex.
    pub(crate) fn with_tx_then<R, Out>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<R>,
        after_commit: impl FnOnce(R) -> Out,
    ) -> Result<Out> {
        let out = (|| {
            let mut guard = self.lock();
            let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let r = f(&tx)?;
            tx.commit()?;
            Ok(after_commit(r))
        })();
        self.inner.lock_state.deliver();
        out
    }

    /// Like `with_tx` but always rolls back (dry runs).
    pub(crate) fn with_tx_rollback<R>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<R>,
    ) -> Result<R> {
        let out = (|| {
            let mut guard = self.lock();
            let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let out = f(&tx)?;
            tx.rollback()?;
            Ok(out)
        })();
        self.inner.lock_state.deliver();
        out
    }

    /// Run `f` in one read transaction (a consistent snapshot).
    pub(crate) fn with_read_tx<R>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<R>,
    ) -> Result<R> {
        // The read may notice a lock (`Vault::get` checks its key in this transaction), so the
        // observers are told once the connection is released, as in the other wrappers.
        let out = (|| {
            let mut guard = self.lock();
            let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            f(&tx)
        })();
        self.inner.lock_state.deliver();
        out
    }

    /// A token that changes whenever **another connection** (another `Store`
    /// handle opened separately, or another process) commits a change to the
    /// database. Changes made through this handle (or its clones) do not change
    /// it: the UI already knows about those. Poll it (it is a single pragma) or
    /// check it when the window regains focus, and reload when it differs from
    /// the value you last saw. Settings listeners are per `Store` handle and do
    /// not fire for external changes, so this is the way to notice them.
    pub fn external_change_token(&self) -> Result<u64> {
        self.with_conn(|c| {
            Ok(c.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))? as u64)
        })
    }

    /// Truncate the write-ahead log so superseded pages (old ciphertexts,
    /// salts) do not linger there. Best effort (a no-op for in-memory stores).
    pub(crate) fn checkpoint(&self) {
        let guard = self.lock();
        let _ = guard.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    }

    /// Checkpoint the WAL and run `PRAGMA optimize`. Safe to call at shutdown.
    pub fn close_gracefully(&self) -> Result<()> {
        self.with_conn(|c| {
            c.execute_batch("PRAGMA optimize;")?;
            if self.inner.path.is_some() {
                let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            }
            Ok(())
        })
    }

    /// Load initial profile existence, settings, themes, and profiles in a single read transaction.
    pub fn load_startup_snapshot(&self) -> Result<StartupSnapshot> {
        let (profile_existed, settings, user_themes, profiles) = self.with_read_tx(|tx| {
            let map = crate::settings::settings_map_on(tx)?;
            let profile_existed = if !map.is_empty() {
                true
            } else {
                let exists: i64 = tx
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM settings) OR EXISTS(SELECT 1 FROM bookmarks)",
                    )?
                    .query_row([], |r| r.get(0))?;
                exists != 0
            };
            let settings = crate::settings::AppSettings::from_map(map);
            let user_themes = crate::theme::list_user_themes_on(tx)?;
            let profiles = crate::profiles::list_raw(tx)?;
            Ok((profile_existed, settings, user_themes, profiles))
        })?;
        let mut themes = crate::theme::builtin_themes();
        themes.extend(user_themes);
        Ok(StartupSnapshot {
            profile_existed,
            settings,
            themes,
            profiles,
        })
    }

    /// Subscribe to local store mutation events (`StoreEvent`), invoked after commit and outside
    /// the database lock.
    pub fn subscribe_events(
        &self,
        cb: impl Fn(&StoreEvent) + Send + Sync + 'static,
    ) -> crate::settings::SubscriptionId {
        let mut next = self
            .inner
            .next_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let id = *next;
        *next += 1;
        self.inner
            .event_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Arc::new(cb)));
        crate::settings::SubscriptionId(id)
    }

    pub fn unsubscribe_events(&self, id: crate::settings::SubscriptionId) {
        self.inner
            .event_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(i, _)| *i != id.0);
    }

    pub(crate) fn notify_event(&self, event: &StoreEvent) {
        let snapshot: Vec<_> = self
            .inner
            .event_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for l in snapshot {
            l(event);
        }
    }
}

/// Data loaded once when the app opens the store.
#[derive(Debug, Clone)]
pub struct StartupSnapshot {
    pub profile_existed: bool,
    pub settings: crate::settings::AppSettings,
    pub themes: Vec<crate::theme::Theme>,
    pub profiles: Vec<crate::profiles::Profile>,
}

/// The connection mutex's guard. While one is held by a thread, [`crate::secrets::store_lock_held`]
/// is true for it, so code the store calls back into (the destination resolver) can refuse to do
/// slow I/O there.
pub(crate) struct ConnGuard<'a>(MutexGuard<'a, Connection>);

impl std::ops::Deref for ConnGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.0
    }
}
impl std::ops::DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}
impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        crate::secrets::LOCK_HELD.with(|h| h.set(false));
    }
}

fn retry_busy<T>(mut f: impl FnMut() -> rusqlite::Result<T>) -> Result<T> {
    let started = std::time::Instant::now();
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && started.elapsed() < std::time::Duration::from_secs(5) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn open_conn(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
    }
    // Created owner-only from the start (Unix); SQLite gives the -wal/-shm files the same mode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path);
    }
    let conn = Connection::open(path)?;
    // First thing: wait for locks (two processes may open a fresh database at once).
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // Query journal_mode read-only first so steady-state opens avoid an exclusive lock.
    let mode: String = retry_busy(|| conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)))?;
    if !mode.eq_ignore_ascii_case("wal") {
        // journal_mode returns a row, so query it rather than execute it. Switching a
        // fresh database to WAL needs an exclusive lock and SQLite may report BUSY
        // without consulting the busy handler when several processes open it at
        // once, so retry for as long as the busy timeout.
        retry_busy(|| conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)))?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // Overwrite deleted/superseded content with zeroes instead of leaving it in free pages.
    conn.pragma_update(None, "secure_delete", true)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -8000i64)?;
    conn.set_prepared_statement_cache_capacity(64);
    restrict_database_files(path);
    Ok(conn)
}

/// Permission work on the data directory and the database files is best effort: a volume without
/// permissions (FAT, some network shares) must not make the store unopenable, so a failure is
/// reported on stderr (never with the path or any content) and the store opens anyway.
fn warn_restrict(what: &str, r: std::io::Result<()>) {
    if let Err(e) = r {
        eprintln!(
            "nekoterm: could not restrict access to the {what} ({:?}); it keeps the permissions it has",
            e.kind()
        );
    }
}

/// `<db path>-wal` / `<db path>-shm`: where SQLite puts the sidecars of `path`.
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// The database file and the WAL sidecars that exist now get owner-only access.
fn restrict_database_files(path: &Path) {
    for p in [
        path.to_path_buf(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
    ] {
        if p.exists() {
            warn_restrict("database files", try_restrict_file(&p));
        }
    }
}

#[cfg(unix)]
pub(crate) fn try_restrict_dir(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
}
#[cfg(windows)]
pub(crate) fn try_restrict_dir(p: &Path) -> std::io::Result<()> {
    winacl::try_restrict_dir(p)
}
#[cfg(not(any(unix, windows)))]
pub(crate) fn try_restrict_dir(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn try_restrict_file(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))
}
#[cfg(windows)]
pub(crate) fn try_restrict_file(p: &Path) -> std::io::Result<()> {
    winacl::try_restrict_file(p)
}
#[cfg(not(any(unix, windows)))]
pub(crate) fn try_restrict_file(_: &Path) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn restrict_dir(p: &Path) {
    let _ = try_restrict_dir(p);
}

pub(crate) fn restrict_file(p: &Path) {
    let _ = try_restrict_file(p);
}

#[cfg(windows)]
#[path = "winacl.rs"]
mod winacl;

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn store_is_send_sync() {
        assert_send_sync::<Store>();
    }

    #[cfg(unix)]
    #[test]
    fn the_database_and_its_sidecars_are_owner_only_after_open() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("data");
        let _store = Store::open_in_dir(&dir).unwrap();
        for name in ["nekoterm.db", "nekoterm.db-wal", "nekoterm.db-shm"] {
            let mode = std::fs::metadata(dir.join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name} is {mode:o}");
        }
    }

    #[test]
    fn open_creates_dir_wal_and_latest_schema() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b");
        let s = Store::open_in_dir(&nested).unwrap();
        assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
        let mode: String = s
            .with_conn(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(mode, "wal");
        assert!(nested.join(DB_FILE_NAME).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(nested.join(DB_FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o077, 0, "db file must not be group/world accessible");
        }
    }

    #[test]
    fn reopen_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::open_in_dir(dir.path()).unwrap());
        let s = Store::open_in_dir(dir.path()).unwrap();
        assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    }

    #[test]
    fn newer_database_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.db");
        {
            let c = Connection::open(&p).unwrap();
            c.pragma_update(None, "user_version", 999).unwrap();
        }
        match Store::open(&p) {
            Err(Error::SchemaTooNew { found: 999, .. }) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn data_dir_env_override() {
        // Only checks the pure function with the variable unset or set; avoid
        // mutating process env in parallel tests.
        let d = default_data_dir();
        assert!(d.is_ok());
    }

    #[test]
    fn works_from_background_thread() {
        let s = Store::open_in_memory().unwrap();
        let s2 = s.clone();
        let h = std::thread::spawn(move || s2.schema_version().unwrap());
        assert_eq!(h.join().unwrap(), migrations::latest_version());
    }

    #[test]
    fn load_startup_snapshot_and_pragmas_work_on_fresh_and_reopened_store() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            let snap = s.load_startup_snapshot().unwrap();
            assert!(!snap.profile_existed);
            assert_eq!(snap.settings, crate::settings::AppSettings::default());
            assert_eq!(snap.themes.len(), crate::theme::builtin_themes().len());
            assert!(snap.profiles.is_empty());

            // Verify pragmas on fresh file store.
            s.with_conn(|c| {
                let fk: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
                let ts: i64 = c.query_row("PRAGMA temp_store", [], |r| r.get(0))?;
                let cs: i64 = c.query_row("PRAGMA cache_size", [], |r| r.get(0))?;
                assert_eq!(fk, 1);
                assert_eq!(ts, 2); // MEMORY
                assert_eq!(cs, -8000);
                Ok(())
            })
            .unwrap();

            s.update_settings(|c| c.font_size = 19.0).unwrap();
            s.create_profile("Work", Default::default()).unwrap();
            let mut t = crate::theme::builtin_theme(crate::theme::DEFAULT_DARK_ID).unwrap();
            t.id = "user-theme".into();
            t.name = "My Dark".into();
            s.create_theme(t).unwrap();
            s.close_gracefully().unwrap();
        }

        // Steady-state reopen where version == latest_version() and journal_mode == wal.
        let s = Store::open_in_dir(dir.path()).unwrap();
        s.with_conn(|c| {
            let fk: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
            let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            assert_eq!(fk, 1);
            assert_eq!(mode.to_lowercase(), "wal");
            Ok(())
        })
        .unwrap();

        let snap = s.load_startup_snapshot().unwrap();
        assert!(snap.profile_existed);
        assert_eq!(snap.settings.font_size, 19.0);
        assert_eq!(snap.profiles.len(), 1);
        assert_eq!(snap.profiles[0].name, "Work");
        assert_eq!(snap.themes.len(), crate::theme::builtin_themes().len() + 1);
        assert!(snap.themes.iter().any(|t| t.id == "user-theme"));
    }

    #[test]
    fn load_startup_snapshot_matches_profile_exists_when_settings_row_is_corrupt() {
        let s = Store::open_in_memory().unwrap();
        assert!(!s.profile_exists().unwrap());
        assert!(!s.load_startup_snapshot().unwrap().profile_existed);

        s.with_raw_for_tests(|c| {
            c.execute(
                "INSERT INTO settings(key, value, updated_at) VALUES ('corrupt_key', 'not-valid-json', 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        assert!(s.profile_exists().unwrap());
        assert!(s.load_startup_snapshot().unwrap().profile_existed);
    }

    #[cfg(windows)]
    mod windows_acl {
        use super::super::winacl::test_support::*;
        use super::super::{restrict_dir, restrict_file};
        use crate::Store;

        #[test]
        fn restrict_works_on_paths_over_260_chars() {
            let t = tempfile::tempdir().expect("tmp");
            let mut dir = t.path().to_path_buf();
            while dir.as_os_str().len() < 300 {
                dir.push("n".repeat(50));
            }
            std::fs::create_dir_all(&dir).expect("long mkdir");
            let file = dir.join("nekoterm.db");
            std::fs::write(&file, b"").expect("long write");
            restrict_dir(&dir);
            restrict_file(&file);
            let expected = expected_sids();
            for p in [&dir, &file] {
                let d = dacl_of(p);
                assert!(d.protected, "{p:?}: {d:?}");
                assert_eq!(sorted_sids(&d), expected, "{p:?}");
            }
        }

        #[test]
        fn a_dir_holding_only_the_instance_guard_files_is_restricted() {
            // The single-instance guard creates its lock and hand-over files before the store opens.
            let t = tempfile::tempdir().expect("tmp");
            let dir = t.path().join("d");
            std::fs::create_dir(&dir).expect("mkdir");
            for n in ["nekoterm.lock", "nekoterm.handoff", "nekoterm.handoff.tmp"] {
                std::fs::write(dir.join(n), b"x").expect("write");
            }
            restrict_dir(&dir);
            let d = dacl_of(&dir);
            assert!(d.protected, "{d:?}");
            assert_eq!(sorted_sids(&d), expected_sids());
        }

        #[test]
        fn restrict_dir_and_file_set_a_protected_three_sid_dacl() {
            let t = tempfile::tempdir().expect("tmp");
            let dir = t.path().join("d");
            std::fs::create_dir(&dir).expect("mkdir");
            let file = t.path().join("f");
            std::fs::write(&file, b"x").expect("write");
            restrict_dir(&dir);
            restrict_file(&file);
            let expected = expected_sids();

            let d = dacl_of(&dir);
            assert!(d.protected, "{d:?}");
            assert_eq!(d.aces.len(), 3, "{d:?}");
            assert_eq!(sorted_sids(&d), expected);
            for a in &d.aces {
                assert_eq!(a.kind, 0, "ACCESS_ALLOWED_ACE_TYPE: {a:?}");
                assert_eq!(
                    a.flags & (OBJECT_INHERIT | CONTAINER_INHERIT),
                    OBJECT_INHERIT | CONTAINER_INHERIT,
                    "{a:?}"
                );
                assert_eq!(
                    a.mask,
                    windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS,
                    "{a:?}"
                );
            }

            let f = dacl_of(&file);
            assert!(f.protected, "{f:?}");
            assert_eq!(f.aces.len(), 3, "{f:?}");
            assert_eq!(sorted_sids(&f), expected);
            for a in &f.aces {
                assert_eq!(a.kind, 0);
                assert_eq!(
                    a.flags & (OBJECT_INHERIT | CONTAINER_INHERIT),
                    0,
                    "file ACEs are not inheritable: {a:?}"
                );
            }
        }

        #[test]
        fn the_database_and_its_wal_and_shm_files_carry_the_protected_dacl() {
            let t = tempfile::tempdir().expect("tmp");
            let dir = t.path().join("data");
            let _store = Store::open_in_dir(&dir).expect("open");
            for name in ["nekoterm.db", "nekoterm.db-wal", "nekoterm.db-shm"] {
                let p = dir.join(name);
                assert!(p.exists(), "{name} exists while the store is open");
                let d = dacl_of(&p);
                assert!(d.protected, "{name}: {d:?}");
                assert_eq!(sorted_sids(&d), expected_sids(), "{name}");
            }
        }

        #[test]
        fn a_file_created_in_a_restricted_dir_inherits_only_the_three_sids() {
            let t = tempfile::tempdir().expect("tmp");
            let dir = t.path().join("d");
            std::fs::create_dir(&dir).expect("mkdir");
            restrict_dir(&dir);
            let file = dir.join("inner.db-wal");
            std::fs::write(&file, b"x").expect("write");
            let f = dacl_of(&file);
            assert!(!f.protected, "inherits from the directory: {f:?}");
            assert_eq!(sorted_sids(&f), expected_sids());
            for a in &f.aces {
                assert_eq!(a.kind, 0);
                assert_ne!(a.flags & INHERITED, 0, "{a:?}");
            }
        }

        #[test]
        fn open_in_dir_protects_the_data_dir_and_database_file() {
            let t = tempfile::tempdir().expect("tmp");
            let nested = t.path().join("data");
            let s = Store::open_in_dir(&nested).expect("open");
            let expected = expected_sids();
            let d = dacl_of(&nested);
            assert!(d.protected, "{d:?}");
            assert_eq!(sorted_sids(&d), expected);
            let f = dacl_of(&nested.join(super::super::DB_FILE_NAME));
            assert!(f.protected, "{f:?}");
            assert_eq!(sorted_sids(&f), expected);
            drop(s);
        }

        #[test]
        fn restrict_dir_leaves_a_directory_with_unrelated_files_alone() {
            let t = tempfile::tempdir().expect("tmp");
            let dir = t.path().join("Documents");
            std::fs::create_dir(&dir).expect("mkdir");
            let other = dir.join("report.docx");
            std::fs::write(&other, b"x").expect("write");
            let (dir_before, file_before) = (
                format!("{:?}", dacl_of(&dir)),
                format!("{:?}", dacl_of(&other)),
            );
            restrict_dir(&dir);
            assert_eq!(format!("{:?}", dacl_of(&dir)), dir_before);
            assert_eq!(format!("{:?}", dacl_of(&other)), file_before);
            assert!(!dacl_of(&dir).protected);
            // Own files next to a foreign one: still not ours.
            std::fs::write(dir.join("nekoterm.db-wal"), b"x").expect("write");
            restrict_dir(&dir);
            assert_eq!(format!("{:?}", dacl_of(&dir)), dir_before);
        }

        #[test]
        fn restrict_dir_protects_an_empty_dir_and_one_holding_only_our_files() {
            let t = tempfile::tempdir().expect("tmp");
            let expected = expected_sids();
            let empty = t.path().join("empty");
            std::fs::create_dir(&empty).expect("mkdir");
            restrict_dir(&empty);
            let d = dacl_of(&empty);
            assert!(d.protected, "{d:?}");
            assert_eq!(sorted_sids(&d), expected);

            let ours = t.path().join("ours");
            std::fs::create_dir(&ours).expect("mkdir");
            std::fs::write(ours.join("nekoterm.db"), b"x").expect("write");
            std::fs::write(ours.join("nekoterm.db-shm"), b"x").expect("write");
            std::fs::write(ours.join("nekoterm-export-1.json"), b"x").expect("write");
            restrict_dir(&ours);
            let d = dacl_of(&ours);
            assert!(d.protected, "{d:?}");
            assert_eq!(sorted_sids(&d), expected);

            // A data dir that already holds nekoterm.db is NekoTerm's, whatever else is there.
            let mixed = t.path().join("mixed");
            std::fs::create_dir(&mixed).expect("mkdir");
            std::fs::write(mixed.join("nekoterm.db"), b"x").expect("write");
            std::fs::write(mixed.join("notes.txt"), b"x").expect("write");
            restrict_dir(&mixed);
            assert!(dacl_of(&mixed).protected);
        }

        #[test]
        fn sqlite_sidecars_carry_only_the_three_sids() {
            let t = tempfile::tempdir().expect("tmp");
            let dir = t.path().join("data");
            let s = Store::open_in_dir(&dir).expect("open");
            s.with_conn(|c| {
                c.execute_batch(
                    "CREATE TABLE IF NOT EXISTS acl_probe(x); INSERT INTO acl_probe VALUES (1);",
                )?;
                Ok(())
            })
            .expect("write");
            let expected = expected_sids();
            let mut seen = 0;
            for e in std::fs::read_dir(&dir).expect("read_dir") {
                let p = e.expect("entry").path();
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                if name.ends_with("-wal") || name.ends_with("-shm") {
                    seen += 1;
                    let d = dacl_of(&p);
                    assert_eq!(sorted_sids(&d), expected, "{name}: {d:?}");
                }
            }
            assert!(
                seen >= 1,
                "WAL mode creates sidecar files while the store is open"
            );
            drop(s);
        }
    }
}
