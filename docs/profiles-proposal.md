# Named profiles: proposed shape (ui-design item 9)

Status: agreed with the Linux session on 2026-11-28 (answers to the questions are in the last section). Nothing is built yet. Decision D7 in `docs/ui-design.md` says to add named profiles with inheritance through a store migration. This page proposes the store shape, the resolver and the migration, so the two sessions build on the same thing. Nothing here is built.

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