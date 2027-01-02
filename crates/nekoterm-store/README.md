# nekoterm-store

UI-agnostic persistent data for NekoTerm: bookmarks (with nested groups), saved
secrets, themes, settings, connection history, and export/import. No GUI or async-runtime dependency; every call is a short,
blocking SQLite operation, so it is safe to use from a background thread.

```rust
let store = nekoterm_store::Store::open_default()?;      // $XDG_DATA_HOME/nekoterm/nekoterm.db
let b = store.create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))?;
let tree = store.tree()?;                                  // groups + bookmark summaries, no JSON parsing
let hits = store.search_bookmarks("web prod", Some(20))?;
store.subscribe_settings(|change| { /* UI reacts to change.keys */ });
```

`Store` is `Clone + Send + Sync` (an `Arc` around one connection behind a
mutex). Most calls are short blocking SQLite operations. **These run Argon2id
(64 MiB, 3 passes; roughly 0.1-0.5 s) and must be called off the UI thread:**
`Vault::init`, `Vault::unlock`, `Vault::change_master_password`, exporting or
importing with a secrets passphrase, and `Store::secret_store()` (it probes the
OS keychain, which may block or prompt). Tests and tools open `Store::open_in_dir(tmp)` or
`Store::open_in_memory()`; `NEKOTERM_DATA_DIR` overrides the default location.

## Storage

SQLite via `rusqlite` (bundled SQLite), WAL mode, `synchronous=NORMAL`, 5 s busy
timeout. The data directory is created `0700` and the database `0600` on Unix.
Platform directory comes from the `dirs` crate: `$XDG_DATA_HOME/nekoterm`
(Linux), `~/Library/Application Support/nekoterm` (macOS), `%APPDATA%\nekoterm`
(Windows).

Every write is a `BEGIN IMMEDIATE` transaction: the write lock is taken first, so
a second handle or process waits up to the 5 s busy timeout instead of failing
a read-then-write upgrade with "database is locked". `secure_delete` is on
(freed pages are zeroed) and the WAL is truncated after a master-password change
or vault reset, so superseded ciphertexts and salts do not linger in the files.

Schema versions are tracked with `PRAGMA user_version`. Migrations are
forward-only, append-only, and each runs in its own transaction together with the
version bump (`src/migrations.rs`; `BEGIN IMMEDIATE` with a re-check of the version
inside, so two processes opening a fresh file cannot both migrate; `foreign_key_check`
before the commit). A database written by a newer build is refused with
`Error::SchemaTooNew` rather than opened and damaged. Nothing has shipped yet, so version 1 is the
initial schema (the first release freezes it); version 2 adds `secret_bindings` and records the bindings of the vault
secrets that already exist; version 3 adds the keyed digest column `mac` to it; version 4 the profile id, version 5 first-class
telnet and serial rows, version 6 the `quick_commands` table (additive: an older database opens, keeps everything and gets an
empty table), version 7 the `profiles` table and rewrites every stored bookmark (the `terminal` object becomes the sparse
`overrides` map; see "Profiles" below). Later changes append version 8, ...

### Tables

* `groups(id, parent_id, name, color, sort_order, created_at, updated_at, extra)`.
  A tree through `parent_id`; `extra` is the JSON of unknown future fields.
* `bookmarks(id, group_id, kind, title, host, username, tags, color, sort_order,
  created_at, updated_at, last_used_at, use_count, search_text, data)`.
  `data` is the complete typed document as JSON and is the source of truth; the
  other columns are denormalised from it so that lists, the tree and search never
  parse JSON. `search_text` is the Unicode-lowercased title, host, user and tags;
  searching is `instr()` over it, so it is case-insensitive for non-ASCII too and
  user text is never interpreted as a `LIKE` pattern. There is **no column for a
  password**; a test asserts that.
* `settings(key, value, updated_at)`: one row per setting, JSON value. Missing
  row = default, so new settings never need a migration.
* `themes(id, name, ..., data)`.
* `history_connections`, `history_quick_connect`: capped, de-duplicated recents.
* `profiles(id, name, name_key, sort_order, data, created_at, updated_at)` (schema 7): named profiles; see "Profiles" below.
* `quick_commands(id, name, text, enter, description, sort_order, reviewed_fp, created_at, updated_at)`
  (schema 6): saved snippets of text; see "Quick commands" below.
* `vault_meta` (one row) and `vault_secrets(owner, slot, nonce, ct, updated_at)`.
* `secret_bindings(owner, slot, dest, mac)`: the destination (host, port, user; for a proxy its kind, host, port, user) a
  password-like secret was saved for, and a keyed digest of that destination together with the secret's value, kept here whichever
  backend holds the secret. See "Binding" below.

### Integrity

Foreign keys are enforced by SQLite (`foreign_keys=ON`) where the relationship
is strict: `groups.parent_id -> groups` and `bookmarks.group_id -> groups`
(`ON DELETE RESTRICT`), `history_connections.bookmark_id -> bookmarks`
(`ON DELETE CASCADE`: deleting a bookmark removes its connection history).
Not expressible as foreign keys, and therefore enforced in code: vault rows
(`owner` is a bookmark id) and jump-chain references to other
bookmarks. Deleting a bookmark never rewrites other bookmarks: the report
(`DeleteBookmarksReport` / `DeleteReport::dangling`) lists which bookmarks now
point at a missing one, and `dangling_jump_references()` finds them later.
Cycles or dangling parents in the group tree (corruption, a bad sync, a hand
edit) cannot hang or hide data: `tree()` promotes unreachable groups to the top
level, `delete_group` terminates, and `repair_groups()` makes the repair permanent.

### Forward compatibility

The persisted structs (`Bookmark`, `Group`, the session structs, inline jump hosts,
terminal overrides, themes, settings) carry a flattened `extra` map, and `Session` has an
`Unknown(Value)` variant for a session `"type"` this build does not know. Such a bookmark is
kept verbatim, listed read-only ("not supported by this version"), never connected and never
rewritten by the app; a database round trip, a touch (last-used), and export/import write its
session back byte for byte (tests cover each layer). A known type with a field of the wrong
type is an error, not silent loss. `Proxy` and `PortForward` are enums without an `extra`:
a field a newer build adds to them is not preserved.

## Bookmark model

Common fields: `id`, `title`, `group_id`, `color`, `tags`, `sort_order`, `description`,
`created_at`, `updated_at`, `last_used_at`, `use_count`, `profile_id`, per-bookmark `overrides` (a sparse map of registry keys)
and a `session` tagged by `"type"`:

* `ssh`: host, port, username, `auth_order` (one default for every host:
  `default_auth_order()` = public key, password, keyboard-interactive), `use_agent`,
  `agent_path`, key and certificate path, `jump_chain` (a saved SSH bookmark by id, or an
  inline host with a stable id), `proxy`, `keepalive_interval_secs`, `keepalive_max`,
  `legacy_algorithms`, `start_directory`, `startup_input`, `env`, `term`, `forwards`, `x11`.
  * `x11` is `off` (the default, never written), `restricted` or `trusted` (`model::X11Mode`). Old
    databases and exports read as off; it is part of the session JSON, so a bookmark fingerprint covers it.
    The remembered trusted hosts are the machine-local setting `ui.trusted_x11_hosts` (host key fingerprint and label; never exported).
  * `transport` is `ssh` (the default, never written), `mosh` or `et` (`model::SshTransport`), with `transport_options`
    (`udp_ports`, `et_port`, `server_path`, `session_address`; empty ones are not written). A value or field of a newer
    version is kept as it is, and the bookmark is not connected. Both are part of the session JSON, so a fingerprint
    covers them; a server program that is set is listed as a risk.
  * `proxy` is one value: `socks5 {host, port, username}`, `http {...}` or
    `command {command}` (so a proxy and a ProxyCommand cannot both exist).
  * `forwards` are `local`, `remote` (name, `bind_host`, `bind_port`, `dest_host`,
    `dest_port`) or `dynamic` (name, `bind_host`, `bind_port`). `bind_host: None` is loopback
    only; `Some("")` is invalid. A saved forward starts when the connection comes up.
  * `startup_input` is typed into the shell after login (the engine's own `startup_command`
    is an `exec`, a different thing). `start_directory` and `startup_input` must be one line
    of plain text: any control character (below 0x20, or 0x7f) is rejected at validation,
    import and connect time, because a start directory of Ctrl-U + a command + CR would type
    that command into the shell.
* `local`: shell, args, start directory, `startup_input`, env.
* anything else: `Unknown`, see above. (Telnet, serial, RDP, VNC, SPICE and FTP are not
  implemented and have no types here; when one is designed it brings its own.)

Every write (create, update, import, bulk) goes through one validation: id, title, host of an
SSH bookmark, the control-character rule, forwards, unique non-empty inline hop ids.

Inline jump hosts have a stable `id` (generated when missing, preserved by
update and export/import, unique within the bookmark). Their credentials are
stored under it (`hop.<id>.password`), never under the array position.

Groups: `create_group`, `rename_group`, `move_group(id, parent, position)` (with
cycle detection), `reorder_groups`, `delete_group(id, DeleteMode::DeleteChildren
| Reparent)`. Bookmarks: CRUD (new ones are appended to their group), `search_bookmarks` (all
whitespace-separated terms must match title/host/user/tag; ranked title-prefix, title-substring,
rest by recency), `recent_bookmarks`, `touch_bookmark`, `bulk_create / bulk_delete /
bulk_move / bulk_update` (each one transaction, all-or-nothing).

## Secrets

Passwords, key passphrases, proxy passwords and jump-host credentials are never
in bookmark JSON or the `bookmarks` table. They are addressed by
`SecretKey { owner, slot }`, e.g. `("<bookmark id>", "password")`,
`("<id>", "passphrase")`, `("<id>", "proxy.password")`, `("<id>", "hop.<hop id>.password")`.
`SecretString` is zeroised on drop, has no `Display`/`Serialize`, and prints
`[REDACTED]` in `Debug`.

`trait SecretStore { kind, state, set, get, delete, delete_owner }` has two backends:

1. **OS keychain** (`keychain::Keychain`, `keyring` crate: macOS Keychain,
   Windows Credential Manager, Linux Secret Service). `Keychain::probe()` writes,
   reads back and deletes a throw-away entry; success means it works. Keychains
   cannot be enumerated, so deletions return the exact keys to purge.
2. **Encrypted vault** (`vault::Vault`, inside the same database). Master
   password -> Argon2id (64 MiB, 3 passes, 1 lane by default; parameters are
   stored next to the 16-byte random salt so they can be raised later) -> 32-byte
   key. Each secret is sealed with XChaCha20-Poly1305 under a fresh random
   192-bit nonce; the associated data is `owner || 0 || slot`, so a row cannot be
   moved to another slot undetected. A sealed verifier distinguishes a wrong
   password from corruption reliably (the AEAD tag). Only the derived key is
   held in memory while unlocked (`Zeroizing`, dropped on `lock()`); the master
   password is not stored. `change_master_password(old, new)` verifies the old
   password, re-encrypts every row and replaces salt and verifier in **one
   transaction** (a row that does not open under the old password does not abort the change: it is
   left exactly as it was, still under the old key, so it stays unreadable and cannot be
   recovered after the change; `change_master_password_report` returns its key and a count of
   damaged bookkeeping rows, and the app tells the person). `reset()` wipes the vault (forgotten password).

Choice: setting `secret_backend` = `auto` (default) | `keychain` | `vault`.
`Store::secret_store()` returns an `Arc<dyn SecretStore>`. **`auto` is decided
once**: the first call probes the keychain and persists the concrete backend in
the machine-local setting `secret_backend_resolved`. After that the persisted
backend is used without probing again, so a transient keychain failure cannot
send new secrets to the vault while old ones sit in the keychain: if the
persisted backend is unavailable, operations fail loudly. An explicit `keychain`
choice probes when it has not been resolved yet and errors out instead of
downgrading. The returned handle re-checks the configured backend on every call
and fails with `Error::BackendChanged` if the setting moved on, so an old `Arc`
can never write to the wrong backend. To switch backends, change the setting and
run `Store::migrate_secrets(&from, &to, delete_source)` (copies everything first,
deletes the source only after all copies succeeded). Note that the `keyring`
crate caches its one-time initialisation result for the life of the process: a
keychain that failed to initialise stays failed until restart.

**The vault key can go stale** if another handle or process changes the master
password or resets the vault. The cached key carries the identity of the vault
it opens (salt + verifier nonce) and every read and write re-checks it *inside
its own transaction*: on mismatch the key is dropped and the call fails with
`Error::VaultChanged` instead of sealing a row under a dead key.
`SecretStore::state()` returns `Result` and never turns a database error into
"not initialised".

**Secrets are bound to where they were given.** `secrets::unbound_secret_keys(old, new)` names the
saved secrets that must not survive an edit: the bookmark password when (host, port, user)
changes (host names compare case-insensitively) or the type changes away from SSH, the proxy
password when the proxy's kind, host, port or user changes or the proxy is removed, an inline
hop's password when that hop's host, port or user changes, and both secrets of a removed hop.
A key passphrase stays (it only unlocks a local file). `update_bookmark` drops them in the same
transaction (`update_bookmark_with_report` returns the keys for a keychain), and import with
Overwrite does the same, so a document that re-uses a known bookmark id or inline hop id cannot
redirect a saved password to another host.

Deleting a bookmark or group removes its vault rows in the same transaction and
returns the `SecretKey`s it owned (`DeleteBookmarksReport::secret_keys`,
`DeleteReport::secret_keys`); with the OS keychain pass them to
`SecretStore::delete_keys`. Removing an inline jump host through
`update_bookmark` deletes its vault rows too (`update_bookmark_with_report`
returns the keys for a keychain). Vault row AAD is length-prefixed
(`nekoterm-secret-v2`); this changed before any release, so there is no
migration for the earlier NUL-joined format.

**A keychain that does not answer, and one that waits for the user.** The OS call underneath cannot
be cancelled, and two different things make it take long: a desktop secret service that is wedged
(never replies) and a locked keyring whose own unlock dialog is open (the call blocks until the
user is done). A deadline on the real call cannot tell them apart, so liveness is decided by a call
that never prompts (`keychain_live.rs`, the platform seam): on Linux `ReadAlias("default")` plus
a read of the collection's `Locked` property on a **fresh** session bus connection, under
`keychain::PROBE_TIMEOUT` (3 s). Only silence there is "not answering": the guard trips
(`keychain::Guard`, a circuit breaker), later calls fail at once with
`Error::KeychainNotAnswering`, and `secret_store()` refuses to hand out a keychain handle. (A bare
`Peer.Ping` is not used: the bus library answers it even when the daemon's main loop is wedged.)
When the service answers, the real operation runs on a helper thread under
`keychain::UNLOCK_TIMEOUT` (120 s) and can be cancelled (`keychain::cancel_waiting`, the
application's "Cancel"); while it waits longer than `WAIT_NOTICE_AFTER` (1 s) `keychain::waiting_for`
reports it so the UI can say "Waiting for the system keychain". Cancel or expiry gives
`Error::KeychainCancelled` and does **not** trip the breaker. A helper that returns after its
caller gave up and succeeds closes the breaker itself. A `set` that lands after its caller was
told it failed is taken back on the helper thread (unless a newer write of the key began) and
reported through `keychain::take_late_notices`, so no value is left without its binding digest.
The liveness call carries the bus's no-auto-start flag, so NekoTerm never starts a keyring daemon
just to look: nobody owning the name is `Error::KeychainNotRunning` at once (in `auto` the vault is
used for now and nothing is persisted until the vault exists). Real operations run one at a time, and
**at most one given-up operation exists**: the `keyring` crate serialises its D-Bus calls behind one
process-wide lock (taken per call, not per operation) and a call blocked on an unlock dialog holds
it, so while the abandoned call is still running every new call returns `KeychainCancelled` at
once (no thread, no wait shown) and one Cancel ends a whole multi-call save; when it ends, either
way, calls work again. A dismissed unlock dialog (`NoStorageAccess` after liveness passed) is
`KeychainCancelled`, not "unavailable". Every write and delete of a key gets a per-key number taken
under one lock; a late call acts only while its number is still the latest of the key, with check
and act one step under the key's lock. `Keychain::retry_probe()` (the app's "Try again") says
`KeychainStillWaiting` and trips nothing while a given-up call is outstanding; otherwise it closes
the breaker and asks the liveness call again (and, with no keyring running, once more in the way
that lets the bus start one, 10 s). `keychain::breaker_epoch()` changes whenever the breaker closes
so cached handles can be dropped. With nobody owning the keyring's name the probe asks the bus whether the name is activatable (`ListActivatableNames`, starts nothing): if not, `KeychainNotRunning` at once; if so (a lazily started keyring) it asks again allowing the start under `keychain::ACTIVATION_TIMEOUT` (10 s, no breaker), and a reply means alive. No reply in time sets `keychain::activation_pending()`: `auto` uses the vault for this run and, while no vault exists yet, pins nothing (the next start asks again); once a vault exists (metadata or any secret row) `auto` resolves to it and persists that before any probe, and `Vault::init` / `set_on` pin unconditionally, so a keyring that wakes up later can never take over from saved passwords. Windows and macOS have no non-prompting call in the crates in use: there
the probe (write, read, delete) keeps its short deadline as before and operations get the long
cancellable one. In `auto` mode with nothing resolved yet, a silent keychain uses the vault for
now and the choice is persisted **by the vault itself** in the same transaction that creates it or
first writes to it (`Vault::init`, `Vault::set_on`: `secrets::pin_vault_if_unresolved`), whatever
handle does it (the application keeps its first handle for the whole process); a locked keyring
whose unlock was cancelled or ran out decides nothing (`KeychainCancelled`, asked again next time);
with the `keychain` choice both are errors. A probe that waited minutes writes the resolved backend only if the choice and the stored resolution
are still what they were before it started (decided in the writing transaction); otherwise its
result is dropped and what is stored wins. A failed import into an external store puts the previous
values back from memory (zeroised on drop) and, when that fails too, returns
`Error::ImportRestoreFailed` naming the bookmarks whose saved passwords must be entered again.
Database locks: no keychain call runs while the connection mutex or a lease is held. An import into
an external store plans its database work in a rolled-back transaction, reads and writes the
keychain with no transaction held (each previous value kept, zeroised, to put back), commits the
bindings in the real transaction (which must find the same plan or fails with `ImportChanged`), then
removes the orphaned entries. The wrapped handle from `Store::secret_store` panics in a debug build
(and returns an error in a release build) when called while its thread holds the connection.

Tests never use the real keychain unless `NEKOTERM_REAL_KEYCHAIN_TESTS=1`. `tests/keychain_hang.rs`
reproduces a silent service on a private session bus (`dbus-daemon` plus
`tests/support/fake_secret_service.py`), and `tests/keychain_unlock.rs` a locked keyring whose unlock takes seconds; `tests/keychain_dismiss.rs`, `keychain_abandoned.rs` and `keychain_not_running.rs` the dismissed dialog, the abandoned call and a bus with no keyring; `keychain_activation.rs` a keyring the bus starts on demand (fast, too slow, not activatable; the private bus gets one service directory inside the test's temp dir whose activation file runs the fake service); all of them run on `tests/support/private-bus.conf` (no service directories except, in `keychain_activation.rs`, the one in the test's temp dir; a private runtime dir and home, so a real keyring can never be activated) and are skipped where the tools are missing, except when `CI` is set (then they fail; `scripts/ci/apt-deps.sh test` installs them).

Caveats: the keychain probe talks to D-Bus/the OS and may show an unlock prompt,
so call `secret_store()` from a background thread. The `String`s a
caller passes in (for example the master password `&str`) are the caller's to
zeroise; the crate zeroises the keys and secret values it owns, but cannot reach
copies made inside the OS keychain library or the allocator.

### Threat model

| attacker has | can learn | cannot learn |
| --- | --- | --- |
| the database file (or a backup, or a synced copy) with the **vault** backend | bookmark titles, hosts, usernames, tags, groups, settings, history; that a secret exists for `(bookmark id, slot)`, its approximate length, and when it changed; Argon2 parameters and salt | any password or passphrase without guessing the master password. Guessing costs one Argon2id evaluation (64 MiB, 3 passes) per attempt. Ciphertexts are authenticated, so edits are detected |
| the database file with the **keychain** backend | the same metadata | passwords: they are not in the file at all |
| the database file and the master password | everything | |
| a running, unlocked process (memory read, debugger, malware as the same user) | the derived key and any secret currently in use | nothing protects against this; `lock()` shortens the window |
| an unlocked OS session with the keychain backend | any secret, via the keychain API, as with every app | |

With `secure_delete` on and a WAL truncate after master-password changes and
resets, old salts and ciphertexts are overwritten rather than merely unlinked,
but this is best effort: filesystem journaling, SSD wear levelling and backups
made earlier can still hold old pages.

Not protected: metadata (hostnames, usernames, tags, history are plaintext), a
weak master password, deletion or rollback of vault rows (authentication is per
row, so removing a row or restoring an older database copy is not detected),
and an attacker who can replace the application binary. Exports exclude secrets
unless a passphrase is given, then add an encrypted section (below). The
database and its directory are created `0600`/`0700` on Unix, which does not
help once the file is copied.

### Lock generation and leases (`src/lease.rs`)

The store keeps one lock generation, advanced whenever the vault drops its key (`Vault::lock`, an idle lock, a reset, a key that
no longer matches the database). `Store::lock_token()` snapshots it **before** anything is decrypted; `Store::lease(token, value)`
holds the decrypted value in a `Leased<T>` that can only be read through `with()`, which compares the token with the current
generation at the moment of use and drops the value (zeroising it) when it is stale. Locking also wipes every live lease at once and
fires `Store::watch_lock` callbacks (the editor's connection test is cancelled that way). A new unlock never revives an old lease. A `lock()` that lands while `unlock` is deriving its key is not lost: that unlock fails with `Error::VaultLocked` and the vault stays locked (the unlock dialog asks again). `init` and `change_master_password` follow the same rule: a lock requested while they run leaves the vault locked, and a password change on a vault that was locked when it started leaves it locked (`change_master_password_unlocked` says which).
`LockToken::lost_to_another_handle()` tells a lock the user did not ask for (another handle or process re-keyed or reset the vault)
from an ordinary one. **A lock can be noticed inside a database transaction** (the vault checks its key in the transaction that uses
it), so the generation moves at once but the callbacks are only queued: `Store::with_conn` / `with_tx` run them after the connection
is released, so a watch may touch the store. Rule for new code: never call an observer while the connection mutex is held.

### Binding (`src/binding.rs`)

A secret that is sent to a host (the bookmark password, the proxy password, an inline jump host's password) is saved with the
destination it was given for **and a keyed digest of the secret's value**. The digest is HMAC-SHA-256 over owner, slot, destination
and value under a random key that lives in the same secret store as the secrets (encrypted by the master password in the vault, in the
OS keychain otherwise, entry `meta:binding/key`, never listed), so the database alone gives nobody a way to test guesses.

* `Store::save_secret(secrets, key, value, expect)`: check the bookmark (and `expect`, the destination a "save password" offer logged
  in to: `Error::DestinationChanged` otherwise), write the value through any backend, then record `(destination, digest)` in a second
  transaction that checks the bookmark again.
* `Store::read_secret(secrets, key, against)`: read the value, then the row; return the value only when the row's destination is the
  bookmark's current one (`against` lets the editor check an unsaved form) **and** the digest matches the value just read. Otherwise
  `SecretRead::Unbound` (recorded for another destination) or `SecretRead::Unrecorded` (nothing proves it). Export and the manager
  read through it as well.
* Crash points: a crash or failure before the value is written leaves old value and old row (correct); after the value and before
  the row, new value and old digest (refused); the bookmark moved meanwhile, new value and an old or missing digest (refused); a
  keychain entry replaced by another program (refused); a save landing between a reader's two reads (refused, because the digest
  covers both halves). Secrets that predate digests (migration 2 rows, keychain entries) read as `Unrecorded` until entered again.
* Export (`export_with_report`) leaves out secrets that are not `Value` and returns them; the file carries each secret's destination
  (authenticated with the entry, format version 2) and import accepts a secret only when it equals the destination of the imported
  bookmark. Files of version 1 are read, but their secrets carry no destination and are not imported.
* `set_destination_resolver` lets the application say where an SSH bookmark really connects (ssh_config aliases and `HostName`): the
  binding is computed on the result, so a changed `HostName` makes a saved password unusable instead of sending it to the new host.
* Key passphrases are not bound. The housekeeping that deletes the secrets of a retargeted bookmark (`update_bookmark_with_report`,
  import with Overwrite) still runs for every backend, but the guarantee is the check at use. `secrets::unbound_secret_keys` is
  defined through the same `binding_for` rule. Import writes the secrets and their digests in the same transaction.

## External password managers (`src/ext_secrets.rs`)

A bookmark's `external_refs` maps a slot (`password`, `passphrase`, `proxy.password`, `hop.<id>.password`,
`hop.<id>.passphrase`) to a reference (`op://`, `bw://`, `keepassxc://`, `vault://`, `pass://`): entry names only, omitted
when empty. How to reach a manager is in the machine-local `ui.ext_secrets` (JSON, everything off by default), and the
three tokens are in the secret store under `meta:ext_secrets`. The Vault token's entry also holds the server (origin and
namespace) it was saved for, and `lease_vault_token` gives it out only for that one. Only references that the editor adds or
changes are checked (`check_edited_refs`); every other write keeps entries as they are, also unknown ones. `ext_secret_approvals` (schema 15) holds an opaque tag per
bookmark and slot: approvals of this computer, never exported or synced, removed with the reference or the bookmark.
Nothing in this crate looks a secret up.

## Settings

`AppSettings` (font family and size, theme id, scrollback, cursor style/blink,
copy-on-select, confirm-on-close, default shell and args, keybinding overrides, secret backend,
`auto_lock_minutes`, history switches and caps, plus `extra` for keys the build does not know,
which is where the app keeps its UI state such as `ui.sidebar_width`) over the key/value table.
There is no sync, language, update-check, opacity or word-separator setting: nothing reads
them. **Export and import use an allow-list**, `settings::PORTABLE_SETTINGS`: `font_family`,
`font_size`, `theme_id`, `scrollback_lines`, `cursor_style`, `cursor_blink`, `copy_on_select`,
`confirm_on_close`, `keybindings`, `history_enabled`, `history_max_connections`,
`history_max_quick_connect`. Everything else stays on this machine, every `extra` key and all UI
state included, and a settings key a later build adds is private until someone adds it to the
list. In particular an imported file cannot switch the secret backend, choose the shell, or
change `auto_lock_minutes` (a typed, non-portable field). Imported values are validated through
the typed path (types and ranges). Listeners are **per `Store` handle**; to notice
changes made through another handle or process poll `Store::external_change_token()`
(changes only when another connection commits). `settings()` fills defaults; `update_settings(|s| ..)`
reads, applies the closure and writes only changed keys in one transaction and then calls subscribers
(`subscribe_settings(|change| ..)`) on the calling thread, after commit and
outside the database lock. A row whose JSON has the wrong shape falls back to the
default for that key only.

## Profiles (`src/profiles.rs`)

Named profiles (`docs/profiles-proposal.md`; no UI in this crate). A profile is an id, a name, a position and a sparse JSON
object of registry keys to values. Values resolve in this order, later wins: registry default, the global settings, the
bookmark's profile (or the default profile), the bookmark's own `overrides`. A profile has no parent.

* **Scopes.** `Scope::Profile` is on `theme_id`, `font_family`, `font_size`, `cursor_style`, `cursor_blink`,
  `scrollback_lines`, `copy_on_select`, and the appearance keys held in `extra` (`ui.window_opacity`, `ui.window_backdrop`,
  `ui.bg_image`, `ui.bg_image_fit`, `ui.bg_image_position`, `ui.bg_image_dim`, `ui.min_contrast`, `ui.tab_tint`);
  `Scope::Connection` (what `Bookmark.overrides` accepts) on the first three. The typed keys are portable, so an import can
  never reach a machine-local value (shell, log folder, secret backend, auto-lock). The appearance keys are not in
  `PORTABLE_SETTINGS` (global `extra` keys never are) but do travel with an exported profile, except `ui.bg_image`: it is
  `SettingInfo::local_path`, a path on this PC, so `strip_local_paths` removes it from a profile on export and
  `sanitize_layer` drops it on import (a write through the store API from this machine still takes it). No migration.
  `AppSettings.default_profile_id` (machine-local) is the profile for local tabs and for bookmarks that name none.
* **Store API.** `create_profile`, `rename_profile`, `reorder_profiles`, `update_profile_values` (a closure over the stored
  values, so keys this build does not know survive), `set_profile_value`, `delete_profile`, `list_profiles`, `get_profile`,
  `find_profile`, `set_default_profile`, `resolve_for(Option<&Bookmark>)`. Names are trimmed, 1 to 100 characters, no control,
  invisible or text-reordering characters (the rule for ids: `util::is_unsafe_id_char`); unique after Unicode lower-casing
  (`str::to_lowercase`; this is not full case folding, so "ß" and "SS" are different names); at most 200 profiles. Deleting a
  profile clears `profile_id` on every bookmark that names it (their `updated_at` moves) and `default_profile_id` if it was
  the default, in one transaction.
* **Resolver.** `profiles::resolve(global, profile, overrides) -> Resolved { values, source, skipped }` never fails: a value
  that is invalid at its layer, or a key without that layer's scope, is skipped and the layer below decides. A blank font
  family or theme means "not set here". `source` names the layer (`Default`, `Global`, `Profile`, `Connection`) of each
  profile-capable key. A skipped value is written once to stderr per profile and key (once per key for a bookmark's own
  overrides): `nekoterm: the value of font_size set by profile <id> is not valid and was skipped`, never the value, at most
  256 lines per process, and never while the database connection is held. A bookmark whose `profile_id` names no profile
  (an import or a sync brought the id) uses the default profile, exactly as one that names none.
* **Events.** `subscribe_profiles(cb)`: one `ProfileChange` per profile write (an import is one write), after the commit and
  outside the database lock; none when nothing changed or for a dry run. Deleting the default profile also sends the normal
  settings change for `default_profile_id` (before the profile event), so a cached `AppSettings` never keeps the deleted id;
  `set_default_profile` sends it too. `ProfileChange::affects(tab_profile_id, default_profile_id)` tells a tab whether to
  re-resolve; it is deliberately generous (a tab that recorded an id that no longer names a profile follows the default).
  What a tab does: `Created`, `ValuesChanged`, `Imported`: when `affects`, resolve again. `Deleted`: when `affects`, resolve
  again; a tab that recorded the deleted id first reads its bookmark again (the delete cleared `profile_id` in the same
  transaction) and records that id, so it never keeps the deleted id; a tab on another profile that still exists, or that
  only followed the default, keeps its recorded id. `Renamed`, `Reordered`: nothing. The settings window's revert never writes `default_profile_id` (it has no
  control, so it is not resettable).
* **Validation.** Only what is new or changed is checked on a write: a known key must belong at the layer and pass the
  registry; unknown keys are kept verbatim, never shown or resolved, and bounded (64 keys, 128 characters per key, 4 KiB per
  value, 64 KiB per object, as compact JSON; the two object limits only when the object is not smaller than the stored
  one). A key whose value equals the stored one is kept as it is, whatever it is, so a key or value written by a newer build
  never makes a bookmark or profile unwritable (the resolver skips it). An import drops offending keys one at a time with a
  warning that names the key and never the value (known keys are counted first). The checks live in `validate_layer_against`
  and `sanitize_layer`.
* **Old shape.** Bookmarks written before schema 7 have a `terminal` object (`theme_id`, `font_family`, `font_size`, unknown
  keys). Migration 7 moves its keys into `overrides` under the same names and runs the result through the same checks a write
  applies (`sanitize_layer`): an old unchecked `font_size` of 0 or 300, an extra over 4 KiB or beyond 64 keys is dropped, so
  every later write of the bookmark succeeds. Reading still accepts the old object (export files, sync data). The bookmark
  fingerprint of the app's confirmed shortcuts covers only the id and the session, so it does not change.
* **Export and import.** **Exports are version 3 now; builds that know only version 2 or older refuse such a file** (rather
  than dropping the profiles and per-bookmark settings silently); version 1 and 2 files still import. Version 3 has
  `profiles` and, in each bookmark, `overrides` and `profile_id`; the default profile is never exported.
  `ImportOptions::profile_name_clash`: `KeepBoth` (a new profile whose name is taken becomes `name (copy)`) or `Replace` (the
  local profile keeps its id and place, bookmarks that name the file's id follow it). By id: `Skip` keeps, `Overwrite`
  updates (never renames to "(copy)": a name another profile has is not taken, with a warning; an update that changes nothing
  is counted as skipped and sends no event), `Duplicate` always makes a new profile (whatever the name-clash choice) with a
  free name.

## Themes

`Theme`: id, name, author, source/licence note, appearance, foreground,
background, cursor, `cursor_text`, `selection_bg`, `selection_fg`, 16 ANSI
colours, optional `ui` (accent, tab bar, active tab, tab text, dim tab text;
derived from the palette when absent via `ui_colors()`). Colours serialise as
`"#rrggbb"`. Built-ins (`builtin_themes()`): NekoTerm Dark (the app's current
palette, with its current chrome colours) and NekoTerm Light, plus Dracula, Nord,
Gruvbox Dark/Light, Tokyo Night, Solarized Dark/Light and One Half Dark; sources
and licences are cited in `src/theme.rs`. Built-ins are read-only; user themes
are CRUD (`create_theme`, `update_theme`, `delete_theme`, `duplicate_theme`).

`itermcolors::parse_itermcolors(bytes, name)` reads `.itermcolors` property lists
(XML or binary): 16 ANSI, foreground, background, cursor, cursor text,
selection, selected text; real or integer components; `sRGB`/`Device`/
`Calibrated` colour spaces are used as is, `P3` is converted to sRGB (matrix
cross-checked against an independent derivation from the primaries) and
gamut-clipped. Our own compact format is `Theme::to_text()/from_text()`
(`key = #rrggbb` lines) and the JSON serde form.

Adopting the model in `crates/nekoterm/src/theme.rs` is a field-by-field copy:
`Color { r, g, b }` is `alacritty_terminal::vte::ansi::Rgb { r, g, b }`;
`foreground`, `background`, `cursor`, `ansi[0..16]` map directly; the app's
`selection` is `selection_bg`; `tab_bar_bg`, `tab_active_bg`, `tab_text`,
`tab_text_dim` come from `theme.ui_colors()`. `cursor_text` and `selection_fg`
have no UI counterpart yet (`None` means "renderer decides").

## History

`record_connection`, `recent_connections`, `clear_connection_history`,
`record_quick_connect`, `recent_quick_connects`, `remove_quick_connect`,
`clear_quick_connect_history`. Quick-connect text has a password in URL
userinfo (`ssh://me:secret@host`, `me:secret@host`) stripped before storage;
other forms of typed secrets (command-line flags) are not recognised. De-duplicated (reconnecting moves the entry up),
capped by `history_max_connections` / `history_max_quick_connect`, disabled
entirely by `history_enabled = false`.

## Quick commands (`src/quick_commands.rs`)

Saved text that the app sends to the active terminal (the app side is in the root README). A command
is an id, a name, the text (line breaks allowed), a "press Enter at the end" flag, an optional
description and a position. No placeholders: the text is sent as stored. API: `list_quick_commands`,
`get_quick_command`, `create_quick_command`, `update_quick_command`, `duplicate_quick_command`,
`delete_quick_command`, `move_quick_command` (`Move::Up/Down/Top/Bottom`),
`mark_quick_command_reviewed`.

* **Bounded in the store, with typed errors** (`QuickCommandError`): name 100 characters, text
  16 KiB and 200 lines (so the question before a run lists a bounded number of rows and needs no
  virtual list), description 300 characters, 500 commands. A breach is refused, never cut. The app
  checks the text again when it runs one (`QuickCommand::check`): a text read from the database
  that breaks these rules is "damaged" and is not sent. The text may hold
  tabs and line breaks (stored as `\n`) and no other control character. An import skips an invalid
  or surplus item with a warning that names it.
* **The text is never in an error, a warning, a log line or `Debug` output** (a snippet may hold a
  secret the user typed into it): the errors name limits, `Debug` prints the name and the size.
  The text is not encrypted: it is stored and exported as plain text, and the editor says so.
* **Ids are never reused by the app.** They are random UUIDs; deleting frees nothing, and a binding
  or palette entry that still names a deleted id gets `Error::NotFound`. An import can bring a
  deleted id back (a file carries its own ids), and then the command is unreviewed. Ids read from a
  file follow the rules of action ids (`util::valid_id`: 1 to 128 characters, no control, bidi,
  zero-width or tag characters); one that does not is skipped with a warning.
* **The reviewed mark follows the content.** Text that came from a file must be looked at before
  its first run. The column `reviewed_fp` holds the fingerprint (SHA-256 of the text and the Enter
  flag) of the content the user has looked at, and a command *is* reviewed only while that equals the
  fingerprint of its current content (`QuickCommand::reviewed`). There is no second flag that could
  go stale: a text changed by anything that does not also record the new fingerprint is unreviewed
  by construction. Creating in the app records it (the user is looking at it). Editing in the app
  does not review what it did not change: when the text and the Enter flag are as they were
  (a rename, a new description) the mark is left exactly as it was; when they change, the new
  content is reviewed only if the command was reviewed before, so an imported (unreviewed) command
  stays unreviewed however it is edited and its first run shows the escaped question. Duplicating
  copies the original's state. `mark_quick_command_reviewed(id, shown)` is compare-and-set: it marks
  only when the content still has the fingerprint that was shown, so an edit or import between the
  question and the answer marks nothing.
* **Export and import.** `ExportDoc::quick_commands` carries id, name, text, enter, description and
  position, never the mark; a mark written in a file is ignored. Import merges by id like bookmarks:
  `Skip` keeps the local one, `Overwrite` replaces the fields and keeps the position (and the mark
  only if text and Enter flag did not change), `Duplicate` makes a copy with a new id and a
  "name (copy)" name. New commands go to the end of the list in file order, always unreviewed. Names
  are not unique: two commands with one name round-trip as two. The report counts them
  (`ImportReport::quick_commands`) and say how many are unreviewed after the import
  (`ImportReport::quick_unreviewed`: counted after the writes, so an overwrite that changed nothing
  of a reviewed command does not count).

## Export / import format

One JSON document (`Store::export_json`, `Store::import_json`):

```json
{
  "format": "nekoterm-export",
  "version": 3,
  "exported_at": 1764000000000,
  "app": "nekoterm-store 0.1.0",
  "groups":         [ { "id": "..", "name": "..", "parent_id": null, "sort_order": 0, ... } ],
  "bookmarks":      [ { "id": "..", "title": "..", "group_id": "..", "session": { "type": "ssh", ... }, ... } ],
  "themes":         [ { "id": "..", "name": "..", "ansi": ["#rrggbb", ...16], ... } ],
  "quick_commands": [ { "id": "..", "name": "..", "text": "..", "enter": false, "description": "", "sort_order": 0 } ],
  "profiles":       [ { "id": "..", "name": "..", "sort_order": 0, "values": { "font_size": 14.0 }, "created_at": 1764000000000, "updated_at": 1764000000000 } ],
  "settings":       { "font_size": 14.0, ... },   // portable settings only
  "secrets": {
    "cipher": "xchacha20poly1305",
    "kdf": { "m_kib": 65536, "t": 3, "p": 1 },
    "salt": "<base64>", "verifier_nonce": "<base64>", "verifier_ct": "<base64>",
    "entries": [ { "owner": "<bookmark id>", "slot": "password", "dest": "<binding>", "nonce": "<base64>", "ct": "<base64>" } ]
  }
}
```

* `secrets` is **omitted by default**. With `ExportOptions { secrets: Some((store,
  passphrase)), .. }` every bookmark secret is read from `store`
  and sealed under a key derived from the export passphrase (a different salt and
  key than the vault). Entry names (owner, slot) stay visible, values do not. The
  store must be unlocked.
* Unknown top-level keys and unknown fields inside items are preserved.
  `version` greater than this build's is refused; `format` must match.
* Built-in themes are never exported (the user's own are).

Import (`ImportOptions { strategy, dry_run, passphrase, secrets, include_settings, expect, profile_name_clash }`)
merges **by id**:

| strategy | an item whose id already exists |
| --- | --- |
| `Skip` | kept as is; the imported one is ignored (its secrets are not imported) |
| `Overwrite` | replaced by the imported one |
| `Duplicate` | imported under a fresh id; group and jump-host references are remapped |

Settings have no identity: `Skip`/`Duplicate` add only missing keys, `Overwrite`
replaces; only `PORTABLE_SETTINGS` are considered, every other key is named in a warning and
ignored. Database changes **and secrets are one unit**. With the vault backend the
secrets are written inside the same SQL transaction. With another backend (the
OS keychain) they are written just before the commit, remembering each previous
value; if any write or the commit fails, the database rolls back and the
entries already written are restored or removed, and the error is returned, so
a retry starts clean. `dry_run` runs the same pre-flight checks (a locked or
uninitialised secret store is an error in a dry run too) and the same database
work, then rolls back: no secret is written and no subscriber is notified.
`ImportReport` (per-kind counts, per-item `changes`, plain-language `warnings`)
is what the real run would produce, except that **new ids generated by
`Duplicate` differ between a dry and a real run**; compare with
`ImportReport::comparable()`, which ignores ids. A wrong passphrase
(`Error::WrongPassword`) or tampered secrets (`Error::Tampered`) abort before any
change, as does a locked or uninitialised target vault. Invalid items (empty
title, missing host) are skipped with a warning rather than failing the batch;
a cycle between groups in the document is rejected.

### A native export is untrusted input

Unknown keys survive for forward compatibility, so the importer must not let them smuggle
anything in. Before any insert or update:

* **Credentials in unknown keys are dropped.** `exchange::scrub` removes, recursively, every key
  whose name looks like a credential (password, passphrase, private key, certificate, token,
  secret, credential, api key, interactive) from every `extra` map: bookmark, terminal
  overrides, session, inline jump hosts, groups, themes, and the whole raw value of an
  `Unknown` session. Each dropped key is named (with its path) in `warnings`, never its value.
  A `"password": "x"` inside an ssh session is therefore not stored; secrets travel only in the
  encrypted `secrets` section.
* **What runs or types something is listed.** `ImportReport::risky` has one entry (bookmark id,
  title, `Risk`) for every imported bookmark with a proxy command, startup input, a chosen local
  shell or arguments, or environment variables; `host_changes` lists bookmarks (and inline jump
  hosts) whose host, port or user changes under Overwrite, old and new; `secrets_dropped` the saved
  secrets removed for that reason. `needs_confirmation()` is true when either list is non-empty;
  a front end must show both and ask for an explicit extra confirmation.
* **A new bookmark for a place already saved is listed.** `ImportReport::same_target` has one
  entry for every bookmark the import creates whose `Session::destination_key` (protocol, host,
  port, user; the key Recent and "Save as bookmark" use) matches a bookmark already here, read
  before the import writes any, and that also gets there the same way (SSH: the same jump hosts
  and proxy; RDP: the same domain, case-insensitive), naming that bookmark and the
  `user@host:port` as written (not resolved through ssh_config). Ids differ between programs
  and formats, so this is how the same machine imported from two exports shows up. It decides
  nothing (the bookmark is still created); the front end shows it before Import, and
  `same_effect` compares it, so a list that changed since the preview is not applied. A stored
  row that cannot be read is left out of this check. Compared as written, so these are not
  matched: an empty SSH user against an explicit one, `[::1]` against `::1`, a trailing dot or
  whitespace in a host, an ssh_config alias against the host it names.
* **Saved secrets are bound to their destination** (see Secrets): an Overwrite that moves a
  bookmark or hop deletes the secrets of the old place, in the vault in the same transaction and,
  through `ImportOptions::secrets`, in an external store (a keychain handle must be passed for
  that to reach it).
* `created_at` / `updated_at` of 0 become now. Bookmarks that fail validation (control
  characters, a forward without a destination, a blank bind host) are skipped with a warning.
* **Preview equals apply.** The dry run and the real run share all code. A front end keeps the
  document it previewed and applies those same bytes, passing the confirmed report as
  `ImportOptions::expect`: if the real run would now do anything different
  (`ImportReport::same_effect`), it rolls back with `Error::ImportChanged`.

## Tests

`cargo test --release -p nekoterm-store`: unit tests per module plus
`tests/profiles.rs` (migration from schema 6, the old bookmark shape, profile import and export, name clashes, bounds), `tests/migrations.rs` (fresh database, reopen, newer-build refusal, failed-migration rollback, schema shape),
`tests/import_hostile.rs` (hostile native imports: credential scrub, risky lists, moved
hosts and saved secrets, control characters, preview equals apply, `Unknown` round trip),
`tests/secrets_no_leak.rs` (Debug, errors, exports, raw database bytes), `tests/review_fixes.rs` (multi-handle vault staleness, busy locks, migration race, backend resolution, import atomicity, cycles, leak scans), `tests/perf.rs` (5,000 bookmarks in 200
groups; run with `-- --nocapture` for timings). `tests/fixtures/*.itermcolors`
are real schemes from
[mbadolato/iTerm2-Color-Schemes](https://github.com/mbadolato/iTerm2-Color-Schemes)
(MIT); the built-in third-party themes are asserted equal to them. The OS keychain
test runs only if a working keychain is detected and prints `SKIPPED` otherwise.
