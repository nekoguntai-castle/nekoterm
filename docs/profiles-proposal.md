# Named profiles: proposed shape (ui-design item 9)

Status: agreed with the Linux session on 2026-11-28 (answers to the questions are in the last section). Store layer built on `feat/profiles-store` and the app side on `feat/profiles-ui` (see "Built" at the end). Decision D7 in `docs/ui-design.md` says to add named profiles with inheritance through a store migration. This page proposes the store shape, the resolver and the migration, so the two sessions build on the same thing.

## What exists today

- `AppSettings` (one JSON row in the store) holds the global values.
- `Bookmark.terminal: TerminalOverrides` holds three optional per-bookmark overrides: `theme_id`, `font_family`, `font_size`, plus `extra`.
- `Bookmark.log: Option<LogOverrides>` holds per-bookmark logging.
- The app resolves values in two places: `appearance::term_settings` (font, size, other terminal values) and `appearance::theme_id_for` (preview, then override, then global).
- `settings_registry::Scope` already has `Global`, `Profile` and `Connection`. Only `Global` has a UI. `Connection` marks the values `TerminalOverrides` can set.
- Migrations are at version 6 (quick commands took schema 6).

## Proposal

### 1. One level of profiles, no profile-to-profile inheritance in v1

Values resolve in this order: Defaults, then Global, then Profile, then Connection. The settings preview sits above all of them, on the active tab only. A profile does not inherit from another profile.

Why: one chain is enough for D7's goals (per-profile theme, font, opacity, background). Nested profiles need cycle checks, a "where does this value come from" display several levels deep, and more sync conflicts. The table below leaves room to add a `parent_id` later without a second migration of bookmarks.

### 2. Store: a `profiles` table (migration 7)

| Column | Type | Notes |
|---|---|---|
| `id` | TEXT primary key | random id, like bookmarks |
| `name` | TEXT, unique, case-insensitive | shown in the UI; not empty after trimming |
| `sort_order` | INTEGER | |
| `values` | TEXT (JSON object) | sparse: only keys the profile sets |
| `created_at`, `updated_at` | INTEGER (ms) | `updated_at` for sync |

- `values` is keyed by registry key (`font_size`, `theme_id`, ...). A key is accepted only if its `SettingInfo.scopes` contains `Scope::Profile` and its value passes the registry's validation. An unknown key read from disk is kept verbatim and ignored, like `AppSettings.extra`, so a newer build's profile survives an older build.
- `AppSettings` gains `default_profile_id: Option<String>`: the profile for local tabs and for bookmarks that name none. `None` means no profile layer.
- `Bookmark` gains `profile_id: Option<String>`. `None` means the default profile.

### 3. Fold `TerminalOverrides` into a sparse connection layer

- `Bookmark.terminal` becomes `overrides: Map<String, Value>`, keyed by registry key, accepted under the same rules with `Scope::Connection`.
- Migration 7 rewrites every bookmark: `theme_id`, `font_family`, `font_size` move into `overrides` under the same names; `terminal.extra` keys are kept as they are.
- Deserialising still accepts the old `terminal` object, so export files from earlier builds import unchanged.
- **Bookmark fingerprint.** The fingerprint behind confirmed key bindings and X11 trust must come out the same for an unchanged bookmark before and after the migration. If it cannot, this page must say that every such confirmation is asked again once. The Linux session checks which it is before writing code and records the answer here.
- `Bookmark.log` stays a separate optional block, as D7 and item 9 say.

### 4. One resolver, in `nekoterm-store` (no UI)

```rust
pub struct Resolved {
    pub values: AppSettings,                     // the effective values
    pub source: BTreeMap<&'static str, Layer>,   // for the "set by profile X" marker
}
pub enum Layer { Default, Global, Profile, Connection }

pub fn resolve(global: &AppSettings, profile: Option<&Profile>, overrides: &Map<String, Value>) -> Resolved;
```

- `term_settings` and `theme_id_for` call it instead of reading `TerminalOverrides`. The theme preview stays in the app, above the resolver, because it is transient UI state.
- A value that fails validation at its layer is skipped, and the next lower layer wins. The resolver never fails. A skipped profile value is also reported once in the log, so a bad synced profile can be found.
- The settings window uses `source` to show where a value comes from and to offer "Reset to profile" or "Reset to global".

### 5. Life cycle rules (each one is a test)

- **Deleting a profile** sets `profile_id` to `None` on every bookmark that names it, and clears `default_profile_id` if it was the default, all in one transaction.
- **A dangling `profile_id`** (from sync or an import) resolves as `None`. The bookmark editor shows "Profile not found".
- **Deleting the default profile while tabs are open** re-resolves those tabs in the same change event.
- **Editing a profile** re-resolves the open tabs that use it: the bookmarks naming it, plus local tabs and unnamed bookmarks when it is the default. The store sends one change event per profile write. Tabs do not cache resolved values past that event.
- **A deleted theme** named in any layer falls back the same way it does today (`find_theme`).
- **Renaming** changes only `name`. Bookmarks refer to the `id`.

### 6. Export, import and sync

- Profiles go into the export file next to bookmarks. Export files use the new shape (`overrides`, `profile_id`).
- The importer checks bookmark overrides and profile values key by key against the registry at import time, not only at resolve time.
- Unknown keys kept verbatim are never shown or resolved, and an import limits how many there are and how large they are.
- Only portable keys (`PORTABLE_SETTINGS`) may appear in a profile's `values`. Machine-local values (shell path, log folder, secret backend, auto-lock) stay global-only, so an imported profile cannot switch on "log typed input" or change the shell.
- An import with a profile name that already exists asks: keep both (rename the new one), or replace it.
- `default_profile_id` is machine-local.

## Answers (agreed with the Linux session, 2026-11-28)

1. **First keys with `Scope::Profile`:** as proposed: `theme_id`, `font_family`, `font_size`, `cursor_style`, `cursor_blink`, `scrollback_lines`, `copy_on_select`. Nothing that sends, logs or connects gets profile scope in v1.
2. **Shell in a profile:** not in v1. It is a product choice for the owner and stays out unless the owner asks for it.
3. **Replacing `TerminalOverrides`:** in the same migration, with the old `terminal` object still accepted on import. The conditions are written into sections 3 and 6: the fingerprint rule, the new export shape with key-by-key validation at import, and unknown keys never shown or resolved and bounded on import.
4. **Who writes it:** the Linux session writes migration 7, the `Profile` type, the life-cycle rules and the resolver in `nekoterm-store`, as a PR of its own with no UI, after auto-update merges. The Windows session then builds the settings UI for profiles on top of it.
## Built (`feat/profiles-store`)

What the store layer does, where it differs from the text above, and what is still open.

- **Fingerprint (checked, stable).** The bookmark fingerprint behind confirmed key bindings is `binding_trust::TrustKey::fingerprint`, an HMAC over `Resolved::canonical`, which serialises each entry's `id` and its whole `session` and nothing else. `terminal`, `overrides`, `profile_id`, title, tags and `log` are not in it. So folding `terminal` into `overrides` cannot change it, and no confirmation is asked again. A test (`the_fingerprint_does_not_depend_on_appearance_settings_or_profiles`) builds a bookmark in the old shape, writes it in the new one and compares. Remembered trusted-X11 hosts (`ui.trusted_x11_hosts`) are keyed by the host key, not by the bookmark, so they are not affected either. The `x11` mode itself is part of the session JSON and still counts.
- **Table.** `profiles(id, name, name_key, sort_order, data, created_at, updated_at)`. The values column is called `data` (as in `bookmarks` and `themes`), not `values`, which is an SQL keyword. `name_key` is the name after `str::to_lowercase` with a `UNIQUE` index: names are unique without regard to case (Unicode lower-casing, not full case folding: "ß" and "SS" differ). Names reject control, invisible and text-reordering characters.
- **Bookmark.** `overrides` and `profile_id` are written only when set. Reading still accepts the old `terminal` object (database rows are rewritten by migration 7; export files and sync data on the fly) and folds its keys into `overrides`, the new keys winning. `Bookmark::override_str`, `override_f64`, `set_override` are the accessors.
- **Scopes.** `Scope::Profile` is on `theme_id`, `font_family`, `font_size`, `cursor_style`, `cursor_blink`, `scrollback_lines`, `copy_on_select`; `Scope::Connection` stays on the first three. A key with a scope the layer does not have (`cursor_style` in a bookmark, `default_shell` anywhere) is refused on write, dropped with a warning on import and never resolved.
- **Resolver.** `profiles::resolve(global, profile, overrides) -> Resolved { values, source, skipped }` (`skipped` is added to the two fields above). A blank font family or theme at a layer means "not set here", as the old override did. `source` says `Default` when the global row holds the registry default (a value set to the default looks the same). `Store::resolve_for(Option<&Bookmark>)` picks the profile: the bookmark's if it exists, else the default profile; a `profile_id` that names nothing resolves as the default profile, like `None` (sections 2 and 5). A skipped value is written once to stderr (per profile and key; per key for bookmark overrides; never while the database is held) as `nekoterm: the value of <key> set by <profile id or "a bookmark"> is not valid and was skipped` (never the value), at most 256 distinct lines per process. The store has no other logging.
- **Events.** The store had one event channel, for settings. Profiles get their own: `Store::subscribe_profiles`, one `ProfileChange { kind, ids, default_cleared, bookmarks_cleared }` per write (create, rename, reorder, values, delete, and one for a whole import), after the commit and outside the database lock. No event for a write that changed nothing, none for a dry run. `ProfileChange::affects(tab_profile_id, default_profile_id)` says whether a tab must re-resolve (a rename or reorder never). Deleting the default profile sends one profile event with `default_cleared` set and also the normal settings change for `default_profile_id` (after the commit, before the profile event); `set_default_profile` sends the settings change too. `affects` is generous on purpose (a tab that recorded an id that no longer exists follows the default); what a tab does on each event kind is written in the store README ("Events").
- **Limits** (`profiles.rs`): name 100 characters, 200 profiles; per layer object (a profile's values, a bookmark's overrides) 64 keys, 128 characters per key, 4 KiB per value, 64 KiB in all, as compact JSON. On import, known keys are counted first, so unknown keys never push a real setting out; surplus unknown keys are dropped with one warning. A store write over a limit is an error.
- **Export and import.** Export version 3 (older builds refuse the file instead of losing the settings silently; version 1 and 2 files still import). Profiles are in `profiles`, bookmarks carry `overrides` and `profile_id`; `default_profile_id` is never exported. Import checks profile values and bookmark overrides key by key; credential-looking key names are scrubbed as everywhere else. `ImportOptions::profile_name_clash` is `KeepBoth` (default: `name (copy)`, `name (copy 2)`) or `Replace` (the local profile keeps its id and place and takes the file's name and values; imported bookmarks that name the file's id follow it). By id the usual strategies apply (`Skip`, `Overwrite`, `Duplicate`), and a bookmark's `profile_id` follows a renamed, replaced or copied profile.
- **App (store PR).** `appearance::term_settings` and `theme_id_for` called the resolver with no profile, so behaviour was as before, with two small differences: a bookmark font size outside 1 to 200 is skipped instead of clamped (the editor now saves a size clamped to 6 to 72, which is what was shown), and an existing 6 to 72 clamp still applies at use.
- **App side (`feat/profiles-ui`).** Settings, Profiles page (list, create, rename, duplicate, delete with the bookmark count, reorder, default, the seven keys with "Inherited from Settings" and "Use global value"); the bookmark editor's Profile choice and "Profile not found (uses the default)"; command palette "Open profiles"; tabs record the profile id their bookmark named and resolve again on `ProfileChange` and on settings changes (`profile_events.rs`, `Root::reload_all`; reads apply in the order they started). On a delete, only a tab that recorded the deleted id reads its bookmark again; other tabs just resolve again. The window chrome still follows the global theme only.
- **Not done:** sync of profiles; per-profile chrome theme; the bookmark editor and the Settings page follow the list live but a tab keeps the profile its bookmark named when it opened.
- **Write rule (review round).** A write checks only keys that are new or changed against the stored row; a key written by a newer build (no scope here, value out of this build's range) stays as stored and never blocks a write. Migration 7 applies the same checks to what it folds in (a legacy font size of 0 or 300, oversized or surplus extras are dropped). The editor takes `profile_id` from the stored bookmark when it saves and drops an id that no longer exists.
