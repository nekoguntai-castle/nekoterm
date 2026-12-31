//! The local browser: this computer's folders, in the same list widget as the remote one (the
//! same rows, selection, type-to-find and keys). On Windows the top level is the list of drives;
//! on Unix it starts in the home folder.
//!
//! It supports navigating, creating folders, renaming, deleting (with confirmation), copying
//! paths, inspecting properties (including async symlink target lookup), and dragging files to
//! and from the remote browser (`FilesView::upload_checked` / `download_to`). File names are
//! shown through the same escaping as a server's, because a name on disk can hold control or
//! bidi characters too.

use super::drag::{self, Place, Plan};
use super::model::{
    FileEntry, Listing, LoadState, Mods, Selection, SortKey, TypeFind, kind_label, safe_text,
};
use super::plural;
use super::rows::{self, DragData, DragSource, Hooks, ResolvedDrag};
use crate::app::{AppRequest, ConfirmSpec, DialogKind, PromptSpec};
use crate::left_panel::Nav;
use crate::transfer_strip::StripRoute;
use crate::ui::flex::LayoutExt;
use crate::ui::list::{scroll_to, virtual_list};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, UniformListScrollHandle, Window, div, px,
};
use nekoterm_core::ssh::sftp::FileType;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

/// The most entries one folder shows (as the remote browser's bound).
const MAX_LOCAL: usize = super::model::MAX_LISTED;

// ------------------------------------------------------------------ names and places

/// A file name as the bytes the list keeps. On Unix these are the exact bytes; elsewhere the
/// UTF-8 text (a name that is not valid Unicode keeps replacement characters).
pub fn raw_of(name: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().as_bytes().to_vec()
    }
}

/// The path of the entry `raw` in `dir`: the inverse of [`raw_of`].
pub fn path_from_raw(dir: &Path, raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        dir.join(OsStr::from_bytes(raw))
    }
    #[cfg(not(unix))]
    {
        dir.join(String::from_utf8_lossy(raw).as_ref())
    }
}

/// Where the local browser is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loc {
    /// The drives (Windows only).
    Drives,
    Dir(PathBuf),
}

impl Loc {
    /// The text of the path bar.
    pub fn text(&self) -> String {
        match self {
            Loc::Drives => "Drives".to_string(),
            Loc::Dir(p) => p.display().to_string(),
        }
    }

    /// The folder above, if there is one: a drive's root goes up to the list of drives, the
    /// root of a Unix file system has nothing above it.
    pub fn parent(&self) -> Option<Loc> {
        match self {
            Loc::Drives => None,
            Loc::Dir(p) => match p.parent() {
                Some(up) if !up.as_os_str().is_empty() => Some(Loc::Dir(up.to_path_buf())),
                _ if cfg!(windows) => Some(Loc::Drives),
                _ => None,
            },
        }
    }

    pub fn dir(&self) -> Option<&Path> {
        match self {
            Loc::Dir(p) => Some(p),
            Loc::Drives => None,
        }
    }
}

/// Where the browser starts: the drives on Windows; elsewhere the home folder, else the root.
pub fn start_loc() -> Loc {
    if cfg!(windows) {
        return Loc::Drives;
    }
    match nekoterm_core::platform::home_dir() {
        Some(h) if h.is_dir() => Loc::Dir(h),
        _ => Loc::Dir(PathBuf::from("/")),
    }
}

/// The parts of the path line: each folder from the top down with the place a click goes to.
/// On Windows the first part is "Drives".
pub fn crumbs_of(loc: &Loc) -> Vec<rows::Crumb<Loc>> {
    let mut out = Vec::new();
    if cfg!(windows) {
        out.push(rows::Crumb {
            text: "Drives".into(),
            to: Loc::Drives,
        });
    }
    if let Loc::Dir(p) = loc {
        use std::path::Component;
        let mut acc = PathBuf::new();
        // "C:" waits for the "\" after it: the drive's root is one part.
        let mut prefix = false;
        for c in p.components() {
            acc.push(c.as_os_str());
            let text = match c {
                Component::Prefix(_) => {
                    prefix = true;
                    continue;
                }
                Component::RootDir => acc.display().to_string(),
                Component::Normal(n) => safe_text(&raw_of(n)),
                other => other.as_os_str().to_string_lossy().into_owned(),
            };
            prefix = false;
            out.push(rows::Crumb {
                text,
                to: Loc::Dir(acc.clone()),
            });
        }
        if prefix {
            out.push(rows::Crumb {
                text: acc.display().to_string(),
                to: Loc::Dir(acc.clone()),
            });
        }
    }
    out
}

/// What the path bar's text means, given the folder shown (`~` is the home folder).
pub fn resolve_typed(text: &str, cwd: &Loc, home: Option<&Path>) -> Option<Loc> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("drives") && cfg!(windows) {
        return Some(Loc::Drives);
    }
    if t == "~" {
        return home.map(|h| Loc::Dir(h.to_path_buf()));
    }
    if let Some(rest) = t.strip_prefix("~/").or_else(|| t.strip_prefix("~\\")) {
        return home.map(|h| Loc::Dir(h.join(rest)));
    }
    let p = PathBuf::from(t);
    if p.is_absolute() || p.has_root() {
        return Some(Loc::Dir(p));
    }
    cwd.dir().map(|d| Loc::Dir(d.join(p)))
}

/// The drives of this computer ("C:\", ...). Empty where there are none.
pub fn drives() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        // SAFETY: GetLogicalDrives takes no arguments and returns a bit mask.
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        (0..26u32)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| PathBuf::from(format!("{}:\\", char::from(b'A' + i as u8))))
            .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn mtime_of(m: &std::fs::Metadata) -> Option<u32> {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| u32::try_from(d.as_secs()).ok())
}

#[cfg(unix)]
fn mode_of(m: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(m.permissions().mode())
}

#[cfg(not(unix))]
fn mode_of(_m: &std::fs::Metadata) -> Option<u32> {
    None
}

/// The entries of the drives list.
pub fn drive_entries() -> Vec<FileEntry> {
    drives()
        .into_iter()
        .map(|d| FileEntry::new(raw_of(d.as_os_str()), FileType::Dir, None, None, None))
        .collect()
}

/// Read one folder: its entries (links are not followed: a link is a link) and how many could
/// not be read. At most [`MAX_LOCAL`] entries; the third value says the bound was hit.
pub fn read_folder(dir: &Path) -> Result<(Vec<FileEntry>, usize, bool), String> {
    without_disk_box(|| read_folder_now(dir))
}

/// Run `f` with Windows told not to show its "no disk in the drive" box (and its kin) for what
/// `f` touches: an empty card reader or a dropped network drive becomes an error we word
/// ourselves. The mode is the thread's own and is put back afterwards.
#[cfg(windows)]
fn without_disk_box<T>(f: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Diagnostics::Debug::SetThreadErrorMode;
    const SEM_FAILCRITICALERRORS: u32 = 1;
    let mut old = 0u32;
    // SAFETY: both calls take plain integers and, for the first, a pointer to a local u32.
    let set = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old) } != 0;
    let r = f();
    if set {
        unsafe { SetThreadErrorMode(old, std::ptr::null_mut()) };
    }
    r
}

#[cfg(not(windows))]
fn without_disk_box<T>(f: impl FnOnce() -> T) -> T {
    f()
}

fn file_type_of(ft: std::fs::FileType) -> FileType {
    if ft.is_symlink() {
        FileType::Symlink
    } else if ft.is_dir() {
        FileType::Dir
    } else if ft.is_file() {
        FileType::File
    } else {
        FileType::Other
    }
}

/// Classify a local item from its `symlink_metadata`, treating Windows reparse points (including
/// directory junctions) as [`FileType::Symlink`] so they are never walked or recursively deleted.
pub(crate) fn local_file_type(meta: &std::fs::Metadata) -> FileType {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return FileType::Symlink;
        }
    }
    file_type_of(meta.file_type())
}

fn read_folder_now(dir: &Path) -> Result<(Vec<FileEntry>, usize, bool), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| plain_io(&e))?;
    let mut out = Vec::new();
    let mut rejected = 0;
    for ent in rd {
        let Ok(ent) = ent else {
            rejected += 1;
            continue;
        };
        if out.len() >= MAX_LOCAL {
            return Ok((out, rejected, true));
        }
        let Ok(ft) = ent.file_type() else {
            rejected += 1;
            continue;
        };
        // Size and time of the entry itself; a failure leaves them blank, not the row out.
        let meta = ent.metadata().ok();
        let kind = {
            #[cfg(windows)]
            {
                meta.as_ref()
                    .map(local_file_type)
                    .unwrap_or_else(|| file_type_of(ft))
            }
            #[cfg(not(windows))]
            {
                file_type_of(ft)
            }
        };
        let mut e = FileEntry::new(
            raw_of(&ent.file_name()),
            kind,
            meta.as_ref()
                .filter(|_| kind == FileType::File)
                .map(|m| m.len()),
            meta.as_ref().and_then(mtime_of),
            meta.as_ref().and_then(mode_of),
        );
        // A name that starts with a dot is hidden everywhere; on Windows so is the hidden attribute.
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta
                .as_ref()
                .is_some_and(|m| m.file_attributes() & 0x2 != 0)
            {
                e.hidden = true;
            }
        }
        #[cfg(not(windows))]
        {
            let _ = &mut e;
        }
        out.push(e);
    }
    Ok((out, rejected, false))
}

/// An I/O error in plain words (the system's own text can name paths and codes).
pub fn plain_io(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "That folder does not exist.".into(),
        PermissionDenied => "Access to that folder is denied.".into(),
        NotADirectory => "That is not a folder.".into(),
        _ => "That folder could not be read.".into(),
    }
}

pub fn plain_io_op(e: &std::io::Error, verb: &str) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "That item no longer exists.".into(),
        PermissionDenied => format!("Permission denied while trying to {verb}."),
        AlreadyExists => "An item with that name already exists.".into(),
        DirectoryNotEmpty => "That folder is not empty.".into(),
        InvalidInput => "Refused to follow a symbolic link or invalid path.".into(),
        _ => format!("Could not {verb}."),
    }
}

/// Pure single-segment local file/folder name validation parameterized by `windows` rules.
pub fn check_local_name_for(name: &str, windows: bool) -> Result<(), &'static str> {
    super::model::check_new_name(name)?;
    if name.trim().is_empty() {
        return Err("A name cannot be only spaces.");
    }
    if name.contains('\\') {
        return Err("A name cannot contain a backslash.");
    }
    // `check_new_name` already refuses "", ".", ".." and slashes, and backslashes are refused
    // above, so the name is a single segment. `Path` is not consulted: on a Windows host it reads
    // "a:" as a drive prefix, which would make these rules depend on the host and hide the colon
    // message below.
    if windows {
        if name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err("A Windows name cannot contain < > : \" | ? *.");
        }
        if name.ends_with(['.', ' ']) {
            return Err("A Windows name cannot end with a dot or a space.");
        }
        if nekoterm_core::ssh::sftp::path::is_windows_reserved_name(name) {
            return Err("That is a reserved Windows device name.");
        }
    }
    Ok(())
}

/// Validate a single-segment local file or folder name for this OS.
pub fn check_local_name(name: &str) -> Result<(), &'static str> {
    check_local_name_for(name, cfg!(windows))
}

/// Create a new subdirectory `name` inside `dir` without overwriting an existing entry.
pub fn local_mkdir(dir: &Path, name: &str) -> Result<Vec<u8>, String> {
    let name = name.trim();
    check_local_name(name).map_err(str::to_string)?;
    let target = dir.join(name);
    without_disk_box(|| std::fs::create_dir(&target))
        .map_err(|e| plain_io_op(&e, "create the folder"))?;
    Ok(name.as_bytes().to_vec())
}

/// Rename `from_raw` inside `dir` to `to_name` atomically without overwriting an existing file or
/// folder (nor treating distinct hard links as a case-only rename).
pub fn local_rename(dir: &Path, from_raw: &[u8], to_name: &str) -> Result<Vec<u8>, String> {
    let to_name = to_name.trim();
    check_local_name(to_name).map_err(str::to_string)?;
    let from = path_from_raw(dir, from_raw);
    let to = dir.join(to_name);
    without_disk_box(|| {
        if let Err(e) = std::fs::symlink_metadata(&from) {
            return Err(plain_io_op(&e, "rename"));
        }
        nekoterm_core::platform::rename_no_replace(&from, &to)
            .map_err(|e| plain_io_op(&e, "rename"))
    })?;
    Ok(to_name.as_bytes().to_vec())
}

/// Remove one local item (`path`) after verifying via `symlink_metadata` that its kind still
/// agrees with `confirmed_kind`. Symlinks and Windows directory junctions are ALWAYS unlinked
/// directly (`remove_file`, or `remove_dir` on Windows when `FILE_ATTRIBUTE_DIRECTORY` is set —
/// never `remove_dir_all`), so targets are never traversed.
pub fn local_delete_item(path: &Path, confirmed_kind: FileType) -> Result<(), String> {
    without_disk_box(|| {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(plain_io_op(&e, "remove")),
        };
        let actual = local_file_type(&meta);
        if !super::ops::kinds_agree(confirmed_kind, actual) {
            return Err(format!(
                "It was a different kind of item when you chose it ({}); now it is: {}. Nothing was removed.",
                kind_label(confirmed_kind),
                kind_label(actual)
            ));
        }
        let res = match actual {
            FileType::Dir => std::fs::remove_dir_all(path),
            FileType::Symlink => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                    // Directory symlinks and directory junctions on Windows must be unlinked with
                    // `remove_dir` (which unlinks only the reparse point without walking the target).
                    if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        std::fs::remove_dir(path)
                    } else {
                        std::fs::remove_file(path)
                    }
                }
                #[cfg(not(windows))]
                {
                    std::fs::remove_file(path)
                }
            }
            _ => std::fs::remove_file(path),
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(plain_io_op(&e, "remove")),
        }
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalDeleteSummary {
    pub removed: u64,
    pub failed: u64,
    pub first_problem: Option<String>,
}

impl LocalDeleteSummary {
    pub fn summary_text(&self) -> String {
        let items = |n: u64| format!("{n} item{}", if n == 1 { "" } else { "s" });
        let mut s = match self.failed {
            0 => return format!("Deleted {}.", items(self.removed)),
            f => format!("{} removed, {f} could not be removed.", self.removed),
        };
        if let Some(first) = &self.first_problem {
            s.push_str(&format!(" First problem: {first}"));
        }
        s
    }
}

pub fn local_delete_many(dir: &Path, items: &[(Vec<u8>, FileType)]) -> LocalDeleteSummary {
    let mut sum = LocalDeleteSummary::default();
    for (raw, kind) in items {
        let path = path_from_raw(dir, raw);
        match local_delete_item(&path, *kind) {
            Ok(()) => sum.removed += 1,
            Err(why) => {
                sum.failed += 1;
                if sum.first_problem.is_none() {
                    sum.first_problem = Some(format!("{}: {why}", safe_text(raw)));
                }
            }
        }
    }
    sum
}

// ------------------------------------------------------------------ the view

pub enum LocalEvent {
    /// A toast or a dialog for the root.
    App(AppRequest),
    /// Esc with nothing left to cancel: the keyboard goes back to the terminal.
    Leave,
    /// A right click on a row: the window draws the menu.
    Menu(super::menu::MenuRequest),
}

enum Msg {
    Listed(u64, Loc, Result<(Vec<FileEntry>, usize, bool), String>),
    OpDone {
        dir: PathBuf,
        what: &'static str,
        result: Result<Option<Vec<u8>>, String>,
    },
    Deleted {
        dir: PathBuf,
        summary: LocalDeleteSummary,
    },
    PropertiesTarget {
        seq: u64,
        dir: PathBuf,
        entry: FileEntry,
        path_text: String,
        target: Result<Vec<u8>, ()>,
    },
}

pub struct LocalView {
    /// The folder shown, and the one a running listing is taking the browser to.
    nav: Nav<Loc>,
    home: Option<PathBuf>,
    listing: Listing,
    sel: Selection,
    find: TypeFind,
    path_field: Entity<TextField>,
    _path_sub: Subscription,
    filter_field: Entity<TextField>,
    _filter_sub: Subscription,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    width: Rc<std::cell::Cell<f32>>,
    status: Option<(String, bool)>,
    refocus: bool,
    /// A name to put the cursor on when the next listing is done (the folder just left).
    want_select: Option<Vec<u8>>,
    /// The path line is the path field (after a click on it or Ctrl+L) until Enter or Esc.
    editing_path: bool,
    /// The shared toolbar acts on this browser (its path line is marked).
    marked: bool,
    properties_seq: u64,
    open_gen: u64,
}

impl EventEmitter<LocalEvent> for LocalView {}

impl Focusable for LocalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LocalView {
    pub fn new(cx: &mut Context<Self>) -> LocalView {
        let filter_field = cx.new(|cx| {
            TextField::new("local-filter", cx)
                .placeholder("Filter this folder (or just type a name to jump)")
        });
        let filter_sub = cx.subscribe(&filter_field, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                let t = f.read(cx).text().to_string();
                this.listing.set_filter(&t);
                this.sel.prune(&this.listing);
                cx.notify();
            }
            FieldEvent::Submit => {
                this.refocus = true;
                cx.notify();
            }
            FieldEvent::Cancel => {
                this.clear_filter(cx);
                this.refocus = true;
                cx.notify();
            }
        });
        let path_field = cx.new(|cx| TextField::new("local-path", cx));
        let sub = cx.subscribe(&path_field, |this, _f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Submit => {
                this.editing_path = false;
                this.path_submitted(cx)
            }
            FieldEvent::Cancel => {
                this.editing_path = false;
                this.reset_path_text(cx);
                this.refocus = true;
                cx.notify();
            }
            FieldEvent::Changed => {}
        });
        let mut v = LocalView {
            nav: Nav::new(start_loc()),
            home: nekoterm_core::platform::home_dir(),
            listing: Listing::default(),
            sel: Selection::default(),
            find: TypeFind::default(),
            path_field,
            _path_sub: sub,
            filter_field,
            _filter_sub: filter_sub,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            width: Rc::new(std::cell::Cell::new(0.0)),
            status: None,
            refocus: false,
            want_select: None,
            editing_path: false,
            marked: false,
            properties_seq: 0,
            open_gen: 0,
        };
        v.list(cx);
        v.reset_path_text(cx);
        v
    }

    /// The folder shown (a folder is shown only once it has been read).
    fn cwd(&self) -> &Loc {
        self.nav.shown()
    }

    /// The current local folder path (`None` when showing the Windows Drives root).
    pub fn cwd_path(&self) -> Option<PathBuf> {
        self.cwd().dir().map(Path::to_path_buf)
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        vec![
            self.focus.clone(),
            self.path_field.read(cx).focus_handle(cx),
            self.filter_field.read(cx).focus_handle(cx),
        ]
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn filter_focus(&self, cx: &App) -> FocusHandle {
        self.filter_field.read(cx).focus_handle(cx)
    }

    /// The toolbar marks the browser it acts on.
    pub fn set_marked(&mut self, on: bool) {
        self.marked = on;
    }

    /// What the shared toolbar can do here. Upload and download belong to the server side;
    /// New folder, Rename and Delete act on local folders when not at the Windows drives list.
    pub fn bar_state(&self) -> super::BarState {
        let writable = self.cwd().dir().is_some();
        let picked = self.sel.visible_count(&self.listing);
        super::BarState {
            up: self.cwd().parent().is_some(),
            refresh: true,
            home: self.home.is_some(),
            new_folder: writable,
            rename: writable && picked == 1,
            delete: writable && picked > 0,
            copy_path: writable,
            hidden_on: self.listing.show_hidden(),
            drives: cfg!(windows) && *self.cwd() != Loc::Drives,
            ..Default::default()
        }
    }

    /// A command of the shared toolbar.
    pub fn bar(&mut self, a: super::BarAction, window: &mut Window, cx: &mut Context<Self>) {
        use super::BarAction as A;
        let s = self.bar_state();
        match a {
            A::Up => self.go_up(cx),
            A::Refresh => self.refresh(cx),
            A::Home => self.go_home(cx),
            A::Drives => self.go(Loc::Drives, cx),
            A::NewFolder if s.new_folder => self.new_folder_prompt(cx),
            A::Rename if s.rename => self.rename_prompt(cx),
            A::Delete if s.delete => self.delete_prompt(cx),
            A::ToggleHidden => {
                let s = !self.listing.show_hidden();
                self.listing.set_show_hidden(s);
                cx.notify();
            }
            A::CopyPath => {
                if self.sel.visible_count(&self.listing) > 0 {
                    self.menu_chosen(super::menu::Choice::CopyPath.id(), None, cx);
                } else if let Some(d) = self.cwd().dir() {
                    let (text, exact) =
                        super::model::copyable_path(d.display().to_string().as_bytes());
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    self.toast(
                        if exact { ToastLevel::Info } else { ToastLevel::Warning },
                        if exact {
                            "Path copied.".into()
                        } else {
                            "Copied, but the path has unusual characters: they are copied as visible marks.".into()
                        },
                        cx,
                    );
                }
            }
            A::EditPath => {
                self.editing_path = true;
                let f = self.path_field.clone();
                f.update(cx, |f, cx| {
                    f.select_all(cx);
                    f.focus(window);
                });
                cx.notify();
            }
            A::Filter => {
                let f = self.filter_field.clone();
                f.update(cx, |f, cx| {
                    f.select_all(cx);
                    f.focus(window);
                });
                cx.notify();
            }
            // The server side's commands (and local write commands when disabled at Drives).
            A::TogglePinCurrent
            | A::TogglePreview
            | A::Upload
            | A::UploadFolder
            | A::Download
            | A::CompareSync
            | A::NewFolder
            | A::Rename
            | A::Delete => {}
        }
    }

    /// The folder shown, as a place a drop lands in (None at the list of drives).
    pub fn here(&self) -> Option<Place> {
        self.cwd().dir().map(|d| Place::Local(d.to_path_buf()))
    }

    fn clear_filter(&mut self, cx: &mut Context<Self>) {
        if !self.filter_field.read(cx).text().is_empty() {
            self.filter_field.update(cx, |f, cx| f.set_text("", cx));
        }
        self.listing.set_filter("");
    }

    fn reset_path_text(&mut self, cx: &mut Context<Self>) {
        let t = self.cwd().text();
        self.path_field.update(cx, |f, cx| f.set_text(&t, cx));
    }

    fn toast(&mut self, level: ToastLevel, text: String, cx: &mut Context<Self>) {
        cx.emit(LocalEvent::App(AppRequest::Toast(level, text)));
    }

    // ------------------------------------------------------------ listing

    /// Read the folder the browser is going to (the one shown, for a refresh), on a background
    /// thread. The old rows stay until the new ones are in.
    fn list(&mut self, cx: &mut Context<Self>) {
        let gn = self.listing.begin(true);
        let loc = self.nav.target().clone();
        let task_loc = loc.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match &task_loc {
                        Loc::Drives => Ok((drive_entries(), 0, false)),
                        Loc::Dir(d) => read_folder(d),
                    }
                })
                .await;
            let _ = this.update(cx, |v, cx| v.on_msg(Msg::Listed(gn, loc, result), cx));
        })
        .detach();
        cx.notify();
    }

    fn on_msg(&mut self, m: Msg, cx: &mut Context<Self>) {
        match m {
            Msg::Listed(gn, loc, result) => {
                // A listing of a folder the user already left is dropped (the generation moved on).
                if gn != self.listing.generation() || loc != *self.nav.target() {
                    return;
                }
                match result {
                    Ok((entries, rejected, capped)) => {
                        if self.listing.batch(gn, entries) {
                            if capped {
                                self.listing.capped = true;
                            }
                            self.listing.finish(gn, rejected);
                            // The browser moves only now that the folder was read.
                            if self.nav.arrived(&loc) {
                                self.open_gen = self.open_gen.wrapping_add(1);
                                self.sel.clear();
                                self.find.reset();
                                self.status = None;
                                self.clear_filter(cx);
                                self.reset_path_text(cx);
                            }
                            self.sel.prune(&self.listing);
                            if let Some(n) = self.want_select.take()
                                && let Some(row) = self.listing.row_of(&n)
                            {
                                self.sel.move_to(row, false, &self.listing);
                                scroll_to(&self.scroll, row);
                            }
                        }
                    }
                    Err(why) => {
                        // The folder cannot be read: the browser stays where it was, with its rows.
                        self.listing.fail(gn, why.clone());
                        self.nav.failed(&loc);
                        self.want_select = None;
                        self.status = Some((why, true));
                        self.reset_path_text(cx);
                    }
                }
            }
            Msg::OpDone { dir, what, result } => {
                let here = self.cwd().dir() == Some(dir.as_path());
                let place = safe_text(dir.display().to_string().as_bytes());
                match result {
                    Ok(select) if here => {
                        self.status = Some((format!("{what}: done."), false));
                        self.want_select = select;
                        self.refresh(cx);
                    }
                    Ok(_) => self.toast(ToastLevel::Info, format!("{what}: done in {place}."), cx),
                    Err(why) if here => self.status = Some((format!("{what} failed: {why}"), true)),
                    Err(why) => self.toast(
                        ToastLevel::Warning,
                        format!("{what} in {place} failed: {why}"),
                        cx,
                    ),
                }
            }
            Msg::Deleted { dir, summary } => {
                let here = self.cwd().dir() == Some(dir.as_path());
                let text = summary.summary_text();
                let bad = summary.failed > 0;
                if here {
                    self.status = Some((text, bad));
                    self.sel.clear();
                    self.refresh(cx);
                } else {
                    let place = safe_text(dir.display().to_string().as_bytes());
                    self.toast(
                        if bad {
                            ToastLevel::Warning
                        } else {
                            ToastLevel::Info
                        },
                        format!("In {place}: {text}"),
                        cx,
                    );
                }
            }
            Msg::PropertiesTarget {
                seq,
                dir,
                entry,
                path_text,
                target,
            } => {
                if seq != self.properties_seq || self.cwd().dir() != Some(dir.as_path()) {
                    return;
                }
                let details = super::menu::properties_with_target(
                    &entry,
                    &path_text,
                    Some(target.as_deref().map_err(|_| ())),
                );
                self.open_properties_dialog(details, cx);
            }
        }
        cx.notify();
    }

    pub fn go(&mut self, to: Loc, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        self.open_gen = self.open_gen.wrapping_add(1);
        let from_name = self
            .cwd()
            .dir()
            .and_then(|d| d.file_name())
            .map(raw_of)
            .filter(|_| self.cwd().parent().as_ref() == Some(&to));
        self.nav.go(to);
        self.want_select = from_name;
        self.list(cx);
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        self.open_gen = self.open_gen.wrapping_add(1);
        let at = self.cwd().clone();
        self.nav.go(at);
        self.list(cx);
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.cwd().parent() {
            self.go(p, cx);
        }
    }

    fn go_home(&mut self, cx: &mut Context<Self>) {
        match self.home.clone() {
            Some(h) => self.go(Loc::Dir(h), cx),
            None => {
                self.status = Some(("The home folder is not known.".into(), true));
                cx.notify();
            }
        }
    }

    fn path_submitted(&mut self, cx: &mut Context<Self>) {
        let text = self.path_field.read(cx).text().to_string();
        self.refocus = true;
        match resolve_typed(&text, self.cwd(), self.home.as_deref()) {
            Some(to) if to == *self.cwd() => self.refresh(cx),
            Some(to) => self.go(to, cx),
            None => self.reset_path_text(cx),
        }
        cx.notify();
    }

    // ------------------------------------------------------------ rows and keys

    fn row_clicked(&mut self, name: &[u8], mods: Mods, count: usize, cx: &mut Context<Self>) {
        let Some(row) = self.listing.row_of(name) else {
            return;
        };
        self.sel.click(row, mods, &self.listing);
        self.find.reset();
        if count >= 2 && mods == Mods::None {
            self.open_row(row, cx);
        }
        cx.notify();
    }

    fn open_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.open_gen = self.open_gen.wrapping_add(1);
        let Some(e) = self.listing.at(row).cloned() else {
            return;
        };
        let path = match &self.cwd() {
            Loc::Drives => PathBuf::from(String::from_utf8_lossy(&e.raw).as_ref()),
            Loc::Dir(d) => path_from_raw(d, &e.raw),
        };
        // A link is followed only when it points at a folder (looked at now, off the UI thread).
        match e.kind {
            FileType::Dir => self.go(Loc::Dir(path), cx),
            FileType::Symlink => {
                let open_gen = self.open_gen;
                let origin_cwd = self.cwd().clone();
                let probe = path.clone();
                cx.spawn(async move |this, cx| {
                    let is_dir = cx
                        .background_executor()
                        .spawn(async move {
                            without_disk_box(|| std::fs::metadata(&probe).is_ok_and(|m| m.is_dir()))
                        })
                        .await;
                    let _ = this.update(cx, |v, cx| {
                        if v.open_gen != open_gen || *v.cwd() != origin_cwd {
                            return;
                        }
                        if is_dir {
                            v.go(Loc::Dir(path), cx);
                        } else {
                            v.status = Some((
                                "Files are not opened here. Drag a file to the server's side to upload it.".into(),
                                false,
                            ));
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            _ => {
                self.status = Some((
                    "Files are not opened here. Drag a file to the server's side to upload it."
                        .into(),
                    false,
                ));
                cx.notify();
            }
        }
    }

    fn move_cursor(&mut self, to: usize, extend: bool, cx: &mut Context<Self>) {
        self.sel.move_to(to, extend, &self.listing);
        scroll_to(&self.scroll, to);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            return;
        }
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let accel = if cfg!(target_os = "macos") {
            (m.control ^ m.platform) && !m.alt && !m.shift
        } else {
            m.control && !m.platform && !m.alt && !m.shift
        };
        let key = ks.key.as_str();
        if m.platform {
            let handled = if accel {
                match key {
                    "a" => {
                        self.sel.select_all(&self.listing);
                        cx.notify();
                        true
                    }
                    "f" => {
                        self.bar(super::BarAction::Filter, window, cx);
                        true
                    }
                    "l" => {
                        self.bar(super::BarAction::EditPath, window, cx);
                        true
                    }
                    _ => false,
                }
            } else {
                false
            };
            if handled {
                cx.stop_propagation();
            }
            return;
        }
        let len = self.listing.len();
        let cur = self.sel.cursor_row(&self.listing);
        let page = 10usize;
        let handled = match key {
            "down" | "up" | "home" | "end" | "pagedown" | "pageup" if !m.control && !m.alt => {
                if len > 0 {
                    let to = match key {
                        "down" => cur.map_or(0, |i| (i + 1).min(len - 1)),
                        "up" => cur.map_or(len - 1, |i| i.saturating_sub(1)),
                        "home" => 0,
                        "end" => len - 1,
                        "pagedown" => cur.map_or(0, |i| (i + page).min(len - 1)),
                        _ => cur.map_or(0, |i| i.saturating_sub(page)),
                    };
                    self.find.reset();
                    self.move_cursor(to, m.shift, cx);
                }
                true
            }
            "enter" if !m.control && !m.alt => {
                if let Some(c) = self.sel.target_row(&self.listing, None) {
                    self.open_row(c, cx);
                }
                true
            }
            "backspace" if !m.control && !m.alt => {
                self.go_up(cx);
                true
            }
            "f5" => {
                self.refresh(cx);
                true
            }
            "f2" if !m.control && !m.alt && !m.shift && !m.platform => {
                self.rename_prompt(cx);
                true
            }
            "f7" if !m.control && !m.alt && !m.shift && !m.platform => {
                self.new_folder_prompt(cx);
                true
            }
            "delete" if !m.control && !m.alt && !m.shift && !m.platform => {
                self.delete_prompt(cx);
                true
            }
            "a" if accel => {
                self.sel.select_all(&self.listing);
                cx.notify();
                true
            }
            "f" if accel => {
                self.bar(super::BarAction::Filter, window, cx);
                true
            }
            "l" if accel => {
                self.bar(super::BarAction::EditPath, window, cx);
                true
            }
            "escape" => {
                if self.sel.visible_count(&self.listing) > 0 || self.find.is_active(Instant::now())
                {
                    self.sel.clear();
                    self.find.reset();
                    cx.notify();
                } else {
                    cx.emit(LocalEvent::Leave);
                }
                true
            }
            _ => {
                let ch = ks
                    .key_char
                    .as_deref()
                    .and_then(|s| s.chars().next())
                    .filter(|c| !c.is_control() && !m.control && !m.alt && !m.platform);
                match ch {
                    Some(c) => {
                        self.find.push(c, Instant::now());
                        let l = &self.listing;
                        if let Some(r) = self.find.find(cur, len, |r| l.at(r).map(FileEntry::fold))
                        {
                            self.move_cursor(r, false, cx);
                        }
                        true
                    }
                    None => false,
                }
            }
        };
        if handled {
            cx.stop_propagation();
        }
    }

    fn row_menu(&mut self, name: &[u8], at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let Some(row) = self.listing.row_of(name) else {
            return;
        };
        if !self.sel.is_selected(name) {
            self.sel.click(row, Mods::None, &self.listing);
        } else {
            self.sel.set_cursor(name);
        }
        let target = name.to_vec();
        let kind = self.listing.at(row).map_or(FileType::Unknown, |e| e.kind);
        let writable = self.cwd().dir().is_some();
        let items = super::menu::local_items(kind, self.sel.visible_count(&self.listing), writable);
        let me = cx.weak_entity();
        cx.emit(LocalEvent::Menu(super::menu::MenuRequest {
            items,
            at,
            choose: Rc::new(move |id, cx| {
                let id = id.to_string();
                let target = target.clone();
                let _ = me.update(cx, |v, cx| v.menu_chosen(&id, Some(target), cx));
            }),
        }));
        cx.notify();
    }

    fn path_of(&self, e: &FileEntry) -> PathBuf {
        match &self.cwd() {
            Loc::Drives => PathBuf::from(String::from_utf8_lossy(&e.raw).as_ref()),
            Loc::Dir(d) => path_from_raw(d, &e.raw),
        }
    }

    fn new_folder_prompt(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        let Some(dir) = self.cwd().dir().map(Path::to_path_buf) else {
            return;
        };
        let this = cx.weak_entity();
        cx.emit(LocalEvent::App(AppRequest::Open(DialogKind::Prompt(
            PromptSpec {
                title: "New folder".into(),
                label: "Name of the new folder:".into(),
                initial: String::new(),
                allow_empty: false,
                confirm_label: "Create".into(),
                then: Rc::new(move |name, _w, cx| {
                    let dir = dir.clone();
                    let _ = this.update(cx, |v, cx| v.make_folder(dir, name, cx));
                }),
            },
        ))));
    }

    fn make_folder(&mut self, dir: PathBuf, name: String, cx: &mut Context<Self>) {
        let name = name.trim().to_string();
        if let Err(why) = check_local_name(&name) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let op_dir = dir.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { local_mkdir(&op_dir, &name).map(Some) })
                .await;
            let _ = this.update(cx, |v, cx| {
                v.on_msg(
                    Msg::OpDone {
                        dir,
                        what: "Create folder",
                        result: res,
                    },
                    cx,
                )
            });
        })
        .detach();
    }

    fn rename_prompt(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        let Some(dir) = self.cwd().dir().map(Path::to_path_buf) else {
            return;
        };
        let entries = self.sel.entries_in_order(&self.listing);
        let [e] = entries.as_slice() else {
            self.toast(ToastLevel::Info, "Select one item to rename.".into(), cx);
            return;
        };
        let (initial, label) = if e.altered {
            (
                String::new(),
                format!(
                    "\"{}\" has unusual characters, so it cannot be edited. New name:",
                    e.shown()
                ),
            )
        } else {
            (e.shown().to_string(), "New name:".to_string())
        };
        let this = cx.weak_entity();
        let from = e.raw.to_vec();
        cx.emit(LocalEvent::App(AppRequest::Open(DialogKind::Prompt(
            PromptSpec {
                title: "Rename".into(),
                label,
                initial,
                allow_empty: false,
                confirm_label: "Rename".into(),
                then: Rc::new(move |name, _w, cx| {
                    let (dir, from) = (dir.clone(), from.clone());
                    let _ = this.update(cx, |v, cx| v.rename_to(dir, from, name, cx));
                }),
            },
        ))));
    }

    fn rename_to(&mut self, dir: PathBuf, from: Vec<u8>, to: String, cx: &mut Context<Self>) {
        let to = to.trim().to_string();
        if let Err(why) = check_local_name(&to) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let op_dir = dir.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { local_rename(&op_dir, &from, &to).map(Some) })
                .await;
            let _ = this.update(cx, |v, cx| {
                v.on_msg(
                    Msg::OpDone {
                        dir,
                        what: "Rename",
                        result: res,
                    },
                    cx,
                )
            });
        })
        .detach();
    }

    fn delete_prompt(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        let Some(dir) = self.cwd().dir().map(Path::to_path_buf) else {
            return;
        };
        let items: Vec<(Vec<u8>, FileType)> = self
            .sel
            .entries_in_order(&self.listing)
            .into_iter()
            .map(|e| (e.raw.to_vec(), e.kind))
            .collect();
        if items.is_empty() {
            self.toast(ToastLevel::Info, "Select what to delete first.".into(), cx);
            return;
        }
        let n = items.len();
        let mut details: Vec<crate::binding_trust::DetailLine> = items
            .iter()
            .take(8)
            .map(|(raw, kind)| crate::binding_trust::DetailLine {
                label: kind_label(*kind).into(),
                text: safe_text(raw),
                danger: *kind == FileType::Dir,
            })
            .collect();
        if n > 8 {
            details.push(crate::binding_trust::DetailLine {
                label: String::new(),
                text: format!("and {} more", n - 8),
                danger: false,
            });
        }
        let this = cx.weak_entity();
        let spec = super::dialogs::delete_confirm_spec(
            format!("Delete {n} item{}?", plural(n as u64)),
            format!(
                "Delete {n} item{} from {}? This cannot be undone. Folders are deleted with everything inside them.",
                plural(n as u64),
                safe_text(dir.display().to_string().as_bytes())
            ),
            n,
            false,
            details,
            Rc::new(move |_w, cx| {
                let (dir, items) = (dir.clone(), items.clone());
                let _ = this.update(cx, |v, cx| v.start_delete(dir, items, cx));
            }),
        );
        cx.emit(LocalEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
    }

    fn start_delete(
        &mut self,
        dir: PathBuf,
        items: Vec<(Vec<u8>, FileType)>,
        cx: &mut Context<Self>,
    ) {
        let op_dir = dir.clone();
        cx.spawn(async move |this, cx| {
            let summary = cx
                .background_executor()
                .spawn(async move { local_delete_many(&op_dir, &items) })
                .await;
            let _ = this.update(cx, |v, cx| v.on_msg(Msg::Deleted { dir, summary }, cx));
        })
        .detach();
    }

    fn open_properties_dialog(&mut self, details: Vec<(String, String)>, cx: &mut Context<Self>) {
        cx.emit(LocalEvent::App(AppRequest::Open(DialogKind::Confirm(
            ConfirmSpec {
                title: "Properties".into(),
                message: String::new(),
                confirm_label: "OK".into(),
                cancel_label: None,
                danger: false,
                starts_on_confirm: false,
                unattended: false,
                quiet_period: false,
                alt: None,
                details: super::menu::detail_lines(details),
                require_phrase: None,
                then: Rc::new(|_w, _cx| {}),
            },
        ))));
    }

    fn menu_chosen(&mut self, id: &str, target: Option<Vec<u8>>, cx: &mut Context<Self>) {
        use super::menu::Choice;
        let cursor = self.sel.target_row(&self.listing, target.as_deref());
        match Choice::parse(id) {
            Some(Choice::Open) => {
                if let Some(r) = cursor {
                    self.open_row(r, cx);
                }
            }
            Some(Choice::Rename) => self.rename_prompt(cx),
            Some(Choice::Delete) => self.delete_prompt(cx),
            Some(Choice::CopyPath) => {
                let entries = self.sel.entries_in_order(&self.listing);
                // Control and bidi characters in a name are copied as visible marks, never raw.
                let text: Vec<(String, bool)> = entries
                    .into_iter()
                    .map(|e| {
                        super::model::copyable_path(
                            self.path_of(e).display().to_string().as_bytes(),
                        )
                    })
                    .collect();
                let exact = text.iter().all(|(_, ok)| *ok);
                let joined: Vec<String> = text.into_iter().map(|(t, _)| t).collect();
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(joined.join("\n")));
                if exact {
                    self.toast(ToastLevel::Info, "Path copied.".into(), cx);
                } else {
                    self.toast(
                        ToastLevel::Warning,
                        "Copied, but a name has unusual characters: they are copied as visible marks, not as the real bytes.".into(),
                        cx,
                    );
                }
            }
            Some(Choice::Properties) => {
                self.properties_seq = self.properties_seq.wrapping_add(1);
                let seq = self.properties_seq;
                if let Some(e) = cursor.and_then(|r| self.listing.at(r)).cloned() {
                    let full_path = self.path_of(&e);
                    let path_text = safe_text(full_path.display().to_string().as_bytes());
                    if e.kind == FileType::Symlink
                        && let Some(dir) = self.cwd().dir().map(Path::to_path_buf)
                    {
                        cx.spawn(async move |this, cx| {
                            let target = cx
                                .background_executor()
                                .spawn(async move {
                                    without_disk_box(|| std::fs::read_link(&full_path))
                                        .map(|p| raw_of(p.as_os_str()))
                                        .map_err(|_| ())
                                })
                                .await;
                            let _ = this.update(cx, |v, cx| {
                                v.on_msg(
                                    Msg::PropertiesTarget {
                                        seq,
                                        dir,
                                        entry: e,
                                        path_text,
                                        target,
                                    },
                                    cx,
                                )
                            });
                        })
                        .detach();
                    } else {
                        let details = super::menu::properties(&e, &path_text);
                        self.open_properties_dialog(details, cx);
                    }
                }
            }
            _ => {}
        }
        self.refocus = true;
        cx.notify();
    }

    /// Something was dropped on the folder `onto` of this browser.
    fn dropped(&mut self, d: &ResolvedDrag, onto: Place, cx: &mut Context<Self>) {
        match drag::plan(&d.from, &d.items, &onto) {
            Plan::Download { from, items, into } => {
                if let Some(origin) = d.origin.clone() {
                    let _ = origin.update(cx, |v, cx| {
                        v.download_to(from, items, into, StripRoute::Local, cx)
                    });
                }
            }
            Plan::Nothing(t) if !t.is_empty() => self.toast(ToastLevel::Info, t.into(), cx),
            _ => {}
        }
    }

    pub(super) fn resolve_drag(
        &self,
        anchor_raw: &[u8],
        anchor_kind: FileType,
        from: &Path,
    ) -> ResolvedDrag {
        if self.cwd().dir() != Some(from) || self.listing.row_of(anchor_raw).is_none() {
            return ResolvedDrag {
                from: Place::Local(from.to_path_buf()),
                label: String::new(),
                items: Vec::new(),
                origin: None,
            };
        }
        let items = drag::items_for_drag(&self.sel, &self.listing, anchor_raw, anchor_kind);
        let first = items
            .first()
            .map_or_else(String::new, |i| safe_text(&i.raw));
        ResolvedDrag {
            from: Place::Local(from.to_path_buf()),
            label: drag::label(&first, items.len()),
            items,
            origin: None,
        }
    }

    // ------------------------------------------------------------ drawing

    fn header_cell(
        &self,
        id: &'static str,
        label: &str,
        key: SortKey,
        width: Option<f32>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = self.listing.sort();
        let arrow = match (s.key == key, s.descending) {
            (true, true) => " \u{25BE}",
            (true, false) => " \u{25B4}",
            _ => "",
        };
        let mut c = div()
            .id(id)
            .flex_none()
            .whitespace_nowrap()
            .overflow_hidden()
            .cursor_pointer()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child(format!("{label}{arrow}"))
            .on_click(cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                let next = this.listing.sort().toggled(key);
                this.listing.set_sort(next);
                cx.notify();
            }));
        c = match width {
            Some(w) => c.w(px(w)),
            None => c.flex_1().min_w(px(0.0)),
        };
        if key == SortKey::Size {
            c = c.flex().justify_end();
        }
        c.into_any_element()
    }

    fn hooks(&self, me: &Entity<LocalView>) -> Hooks {
        let (m1, m3) = (me.clone(), me.clone());
        Hooks {
            key: "lrow",
            menu: Some(Rc::new({
                let m = me.clone();
                move |name, at, _w, cx| {
                    let name = name.to_vec();
                    m.update(cx, |v, cx| v.row_menu(&name, at, cx));
                }
            })),
            focus: self.focus.clone(),
            click: Rc::new(move |name, mods, count, _w, cx| {
                let name = name.to_vec();
                m1.update(cx, |v, cx| v.row_clicked(&name, mods, count, cx));
            }),
            // The drives are not dragged; non-drive rows resolve the selection lazily on drag.
            drag: self.cwd().dir().map(|d| DragSource::Local {
                view: me.downgrade(),
                from: Rc::new(d.to_path_buf()),
            }),
            drop_on_folder: Some(Rc::new(move |raw, kind, d, _w, cx| {
                let resolved = d.resolve(cx).clone();
                let raw = raw.to_vec();
                m3.update(cx, |v, cx| {
                    if let Some(base) = v.here() {
                        let onto = drag::drop_folder(&base, &raw, kind);
                        v.dropped(&resolved, onto, cx);
                    }
                });
            })),
        }
    }
}

impl Render for LocalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let me = cx.entity();
        if self.refocus {
            self.refocus = false;
            window.focus(&self.focus);
        }
        self.path_field.update(cx, |f, _| f.set_palette(p));
        self.filter_field.update(cx, |f, _| f.set_palette(p));
        let focused = self.focus.is_focused(window);
        // The local browser only lives in the docked view: name and size, the date in a tooltip.
        let layout = super::model::Layout::Compact;
        let rows_n = self.listing.len();

        let filter_focused = self
            .filter_field
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let filtering = filter_focused || !self.filter_field.read(cx).text().is_empty();
        if self.editing_path && !self.path_field.read(cx).focus_handle(cx).is_focused(window) {
            self.editing_path = false;
            self.reset_path_text(cx);
        }
        // The path line: the crumbs, or the path field while it is edited, or the filter box
        // while there is a filter (the line keeps its one-line height in every case).
        let field: Option<AnyElement> = if self.editing_path {
            Some(self.path_field.clone().into_any_element())
        } else if filtering {
            Some(self.filter_field.clone().into_any_element())
        } else {
            None
        };
        let crumbs = rows::elide(crumbs_of(self.cwd()), 2)
            .into_iter()
            .map(|c| {
                let (to, m) = (c.to, me.clone());
                rows::Crumb {
                    text: c.text,
                    to: Rc::new(move |_w: &mut Window, cx: &mut App| {
                        let to = to.clone();
                        m.update(cx, |v, cx| v.go(to, cx))
                    }) as Rc<dyn Fn(&mut Window, &mut App)>,
                }
            })
            .collect();
        let me_edit = me.clone();
        let crumb = rows::crumb_line(
            "local-path-line",
            if filtering && !self.editing_path {
                "Local \u{b7} filter".into()
            } else {
                "Local".into()
            },
            p.side_local,
            self.marked,
            crumbs,
            field,
            move |w, cx| me_edit.update(cx, |v, cx| v.bar(super::BarAction::EditPath, w, cx)),
            None,
            &p,
            window,
        );

        let header = div()
            .debug_selector(|| "local-header".to_string())
            .hbox_center()
            .gap(px(6.0))
            .px(px(6.0))
            .h(px(crate::left_panel::metrics::HEADER))
            .flex_none()
            .border_b_1()
            .border_color(hsla(p.border))
            .child(div().w(px(12.0)).flex_none())
            .child(self.header_cell("local-h-name", "Name", SortKey::Name, None, &p, cx))
            .child(self.header_cell(
                "local-h-size",
                "Size",
                SortKey::Size,
                Some(layout.size_w()),
                &p,
                cx,
            ));

        let body: AnyElement = if rows_n == 0 {
            let msg = match &self.listing.state {
                LoadState::Loading => "Reading the folder...".to_string(),
                LoadState::Failed(why) => format!("The folder could not be read: {why}"),
                _ if self.listing.hidden_count() > 0 => format!(
                    "Nothing to show: {} hidden item{} (\"...\" > Show hidden files).",
                    self.listing.hidden_count(),
                    plural(self.listing.hidden_count() as u64)
                ),
                _ => "This folder is empty.".to_string(),
            };
            div()
                .flex_1()
                .min_h(px(0.0))
                .overflow_hidden()
                .px(px(10.0))
                .py(px(6.0))
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(msg)
                .into_any_element()
        } else {
            let (me2, hooks) = (me.clone(), self.hooks(&me));
            div()
                .flex_1()
                .min_h(px(0.0))
                .child(virtual_list(
                    "local-list",
                    rows_n,
                    &self.scroll,
                    &p,
                    move |range, _w, cx| {
                        let v = me2.read(cx);
                        rows::render_rows(
                            range,
                            &v.listing,
                            &v.sel,
                            v.width.get(),
                            layout,
                            focused,
                            p,
                            &hooks,
                        )
                    },
                ))
                .into_any_element()
        };

        let l = &self.listing;
        let mut count = format!("{} item{}", l.len(), plural(l.len() as u64));
        if !l.filter().is_empty() {
            count.push_str(" matching the filter");
        }
        if l.hidden_count() > 0 {
            count.push_str(&format!(" ({} hidden)", l.hidden_count()));
        }
        let picked = self.sel.visible_count(l);
        if picked > 0 {
            count.push_str(&format!(", {picked} selected"));
        }
        let mut status = div()
            .debug_selector(|| "local-status".to_string())
            .hbox_center()
            .gap(px(8.0))
            .px(px(8.0))
            .h(px(crate::left_panel::metrics::STATUS))
            .flex_none()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child(div().flex_none().child(count));
        if let Some((t, err)) = &self.status {
            status = status.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_color(hsla(if *err { p.danger } else { p.text_dim }))
                    .child(safe_text(t.as_bytes())),
            );
        }

        let (cell, me_w) = (self.width.clone(), me.clone());
        let measure = gpui::canvas(
            move |b, window, cx| {
                let w = f32::from(b.size.width);
                if (cell.get() - w).abs() > 1.0 {
                    cell.set(w);
                    let me = me_w.clone();
                    window.defer(cx, move |_w, cx| me.update(cx, |_, cx| cx.notify()));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let drop_me = me.clone();
        div()
            .id("local-view")
            .relative()
            .size_full()
            .vbox()
            .overflow_hidden()
            .bg(hsla(p.local_tint))
            .text_color(hsla(p.text))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            // A drag over the list shows where it lands (the whole browser is the target).
            .drag_over::<DragData>(move |s, _, _, _| s.bg(hsla(p.hover)))
            .on_drop::<DragData>(move |d, _w, cx| {
                let resolved = d.resolve(cx).clone();
                drop_me.update(cx, |v, cx| {
                    if let Some(onto) = v.here() {
                        v.dropped(&resolved, onto, cx);
                    }
                });
            })
            .child(measure)
            .child(crumb)
            .child(header)
            .child(body)
            .child(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One rule set for reserved device names: the table both the Files pane and the SFTP download
    /// sanitiser must agree with (`nekoterm_core::ssh::sftp::path`).
    #[test]
    fn the_files_pane_reserves_the_same_windows_device_names_as_the_download_rules() {
        for n in [
            "CON",
            "con.txt",
            "PRN",
            "Aux",
            "NUL",
            "nul .txt",
            "CONIN$",
            "CONOUT$",
            "COM0",
            "COM1",
            "com9.tar.gz",
            "LPT0",
            "lpt5",
            "LPT9.log",
            "COM\u{b9}",
            "COM\u{b2}.txt",
            "LPT\u{b3}",
        ] {
            assert!(
                check_local_name_for(n, true).is_err(),
                "{n:?} is reserved on Windows"
            );
        }
        for n in [
            "COM10",
            "COM",
            "COMX",
            "LPT",
            "CONSOLE",
            "xcon",
            "COM\u{b9}x",
            "COM1x",
            "a.com1",
            "NULL",
        ] {
            assert!(
                check_local_name_for(n, true).is_ok(),
                "{n:?} is a usable name"
            );
        }
    }

    #[test]
    fn a_name_survives_the_trip_through_raw_bytes() {
        let dir = PathBuf::from("base");
        for n in ["plain.txt", "with space", "\u{e9}t\u{e9}", "a;b"] {
            let raw = raw_of(OsStr::new(n));
            assert_eq!(path_from_raw(&dir, &raw), dir.join(n));
        }
    }

    #[test]
    fn the_browser_starts_at_the_drives_on_windows_and_at_home_elsewhere() {
        if cfg!(windows) {
            assert_eq!(start_loc(), Loc::Drives);
        } else {
            assert!(matches!(start_loc(), Loc::Dir(_)));
        }
    }

    #[test]
    fn the_path_line_has_one_part_per_folder_and_the_drive_root_is_one_part() {
        let texts = |l: &Loc| -> Vec<String> { crumbs_of(l).into_iter().map(|c| c.text).collect() };
        if cfg!(windows) {
            let at = Loc::Dir(PathBuf::from(r"C:\Users\someone"));
            assert_eq!(texts(&at), ["Drives", r"C:\", "Users", "someone"]);
            let c = crumbs_of(&at);
            assert_eq!(c[0].to, Loc::Drives);
            assert_eq!(c[1].to, Loc::Dir(PathBuf::from(r"C:\")));
            assert_eq!(c[3].to, at);
            assert_eq!(texts(&Loc::Drives), ["Drives"]);
        } else {
            let at = Loc::Dir(PathBuf::from("/home/someone"));
            assert_eq!(texts(&at), ["/", "home", "someone"]);
            assert_eq!(crumbs_of(&at)[1].to, Loc::Dir(PathBuf::from("/home")));
        }
    }

    #[test]
    fn up_goes_to_the_parent_and_stops_at_the_top() {
        let p = Loc::Dir(PathBuf::from("a").join("b"));
        assert_eq!(p.parent(), Some(Loc::Dir(PathBuf::from("a"))));
        assert_eq!(Loc::Drives.parent(), None);
        let top = Loc::Dir(PathBuf::from("a")).parent();
        if cfg!(windows) {
            assert_eq!(top, Some(Loc::Drives));
            assert_eq!(Loc::Dir(PathBuf::from("C:\\")).parent(), Some(Loc::Drives));
        } else {
            assert_eq!(top, None);
            assert_eq!(Loc::Dir(PathBuf::from("/")).parent(), None);
        }
    }

    #[test]
    fn typed_paths_resolve_against_the_folder_shown_and_the_home_folder() {
        let home = std::env::temp_dir().join("nt-home");
        let cwd = Loc::Dir(std::env::temp_dir().join("nt-cwd"));
        assert_eq!(resolve_typed("  ", &cwd, Some(&home)), None);
        assert_eq!(
            resolve_typed("~", &cwd, Some(&home)),
            Some(Loc::Dir(home.clone()))
        );
        assert_eq!(
            resolve_typed("~/docs", &cwd, Some(&home)),
            Some(Loc::Dir(home.join("docs")))
        );
        assert_eq!(resolve_typed("~", &cwd, None), None);
        assert_eq!(
            resolve_typed("sub", &cwd, Some(&home)),
            Some(Loc::Dir(std::env::temp_dir().join("nt-cwd").join("sub")))
        );
        let abs = std::env::temp_dir();
        assert_eq!(
            resolve_typed(&abs.display().to_string(), &cwd, None),
            Some(Loc::Dir(abs))
        );
        // Nothing to resolve a relative name against at the list of drives.
        assert_eq!(resolve_typed("sub", &Loc::Drives, None), None);
    }

    #[test]
    fn a_folder_is_listed_with_kinds_sizes_and_hidden_names() {
        let t = tempfile::tempdir().expect("temp dir");
        std::fs::write(t.path().join("a.txt"), b"hello").expect("write");
        std::fs::write(t.path().join(".dot"), b"x").expect("write");
        std::fs::create_dir(t.path().join("sub")).expect("mkdir");
        let (mut es, rejected, capped) = read_folder(t.path()).expect("read");
        assert_eq!((rejected, capped), (0, false));
        es.sort_by(|a, b| a.raw.cmp(&b.raw));
        let names: Vec<&str> = es.iter().map(FileEntry::shown).collect();
        assert_eq!(names, [".dot", "a.txt", "sub"]);
        assert!(es[0].hidden && !es[1].hidden);
        assert_eq!(es[1].kind, FileType::File);
        assert_eq!(es[1].size, Some(5));
        assert_eq!(es[2].kind, FileType::Dir);
        assert!(es[2].size.is_none());
    }

    #[test]
    fn an_unreadable_folder_says_so_in_plain_words() {
        let t = tempfile::tempdir().expect("temp dir");
        let gone = t.path().join("missing");
        let e = read_folder(&gone).expect_err("must fail");
        assert_eq!(e, "That folder does not exist.");
        // The message never carries the system's own text or the path.
        assert!(!e.contains(&gone.display().to_string()));
        let file = t.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        assert!(read_folder(&file).is_err());
    }

    #[test]
    fn a_name_with_an_escape_is_drawn_harmlessly() {
        let e = FileEntry::new(b"a\x1b[31mred".to_vec(), FileType::File, None, None, None);
        assert!(e.altered);
        assert!(!e.shown().contains('\u{1b}'));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_listed_as_a_link_not_followed() {
        let t = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(t.path().join("real")).expect("mkdir");
        std::os::unix::fs::symlink(t.path().join("real"), t.path().join("ln")).expect("link");
        let (es, _, _) = read_folder(t.path()).expect("read");
        let ln = es.iter().find(|e| e.shown() == "ln").expect("ln");
        assert_eq!(ln.kind, FileType::Symlink);
    }

    #[test]
    fn local_name_validation_rejects_traversal_and_separators() {
        for windows in [false, true] {
            assert!(check_local_name_for("valid-name_1.txt", windows).is_ok());
            for bad in [
                "",
                "   ",
                "\t ",
                ".",
                "..",
                "a/b",
                "a\\b",
                "../escape",
                "..\\escape",
                "a\0b",
                "a\nb",
            ] {
                assert!(
                    check_local_name_for(bad, windows).is_err(),
                    "windows={windows} {bad:?}"
                );
            }
            assert!(check_local_name_for(&"x".repeat(256), windows).is_err());
        }
        // Windows-specific rules: drive-relative prefix, ADS, reserved chars, trailing dots/spaces,
        // and reserved device stems (with or without extensions/trailing spaces).
        for bad_win in [
            "C:foo",
            "C:foo.txt",
            "file.txt:stream",
            "foo:$DATA",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "trailing.",
            "trailing ",
            "CON",
            "con.txt",
            "PRN",
            "AUX",
            "NUL",
            "COM1",
            "COM9.log",
            "COM\u{00B9}",
            "COM\u{00B2}.txt",
            "COM\u{00B3}",
            "LPT1",
            "LPT9",
            "LPT\u{00B9}",
            "LPT\u{00B2}",
            "LPT\u{00B3}.dat",
            "CONIN$",
            "CONOUT$.txt",
            "CON .txt",
        ] {
            assert!(
                check_local_name_for(bad_win, true).is_err(),
                "windows should reject {bad_win:?}"
            );
        }
        // Unix allows colons/trailing dots (unless slash/NUL/control/dot-dot).
        assert!(check_local_name_for("a:b", false).is_ok());
        assert!(check_local_name_for("CON.txt", false).is_ok());
    }

    #[test]
    fn local_name_rules_do_not_depend_on_the_host_path_parser() {
        // On a Windows host `Path` reads "a:" as a drive prefix. The rules must still name the
        // real problem (the colon), and the Unix rules must still accept it.
        assert_eq!(
            check_local_name_for("a:b", true),
            Err("A Windows name cannot contain < > : \" | ? *.")
        );
        assert_eq!(
            check_local_name_for("C:", true),
            Err("A Windows name cannot contain < > : \" | ? *.")
        );
        assert!(check_local_name_for("a:b", false).is_ok());
        assert!(check_local_name_for("C:", false).is_ok());
        for bad in [".", "..", "a/b", "a\\b", "/", "\\"] {
            assert!(check_local_name_for(bad, false).is_err(), "{bad:?}");
            assert!(check_local_name_for(bad, true).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_rename_refuses_distinct_hard_links_and_allows_case_only_rename() {
        let t = tempfile::tempdir().expect("temp dir");
        let foo = t.path().join("foo.txt");
        std::fs::write(&foo, b"data").expect("write");

        // Two hard links to the same inode must NEVER succeed as a no-op rename.
        let bar = t.path().join("bar.txt");
        std::fs::hard_link(&foo, &bar).expect("hard_link");
        let err = local_rename(t.path(), b"foo.txt", "bar.txt").unwrap_err();
        assert_eq!(err, "An item with that name already exists.");
        assert!(foo.exists() && bar.exists());

        // On case-sensitive filesystems where `foo.txt` and `Foo.txt` can be distinct hard links
        // to the same inode, `local_rename` must also return AlreadyExists instead of a no-op!
        let foo_cap = t.path().join("Foo.txt");
        if std::fs::hard_link(&foo, &foo_cap).is_ok() {
            let err2 = local_rename(t.path(), b"foo.txt", "Foo.txt").unwrap_err();
            assert_eq!(err2, "An item with that name already exists.");
            std::fs::remove_file(&foo_cap).unwrap();
        }
        std::fs::remove_file(&bar).unwrap();

        // Now `foo.txt` has nlink == 1: case-only rename on case-insensitive FS (e.g. macOS APFS)
        // succeeds and updates the filename casing.
        assert_eq!(
            local_rename(t.path(), b"foo.txt", "Foo.txt").unwrap(),
            b"Foo.txt"
        );
        let names: Vec<String> = std::fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["Foo.txt"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn local_rename_allows_unicode_nfd_case_only_rename_on_macos() {
        let t = tempfile::tempdir().expect("temp dir");
        let nfd = "cafe\u{0301}.txt";
        let nfc_upper = "CAF\u{00C9}.txt";
        std::fs::write(t.path().join(nfd), b"coffee").expect("write");
        assert_eq!(
            local_rename(t.path(), nfd.as_bytes(), nfc_upper).unwrap(),
            nfc_upper.as_bytes()
        );
        assert_eq!(std::fs::read(t.path().join(nfc_upper)).unwrap(), b"coffee");
    }

    #[test]
    fn local_mkdir_creates_folder_and_refuses_overwrite_or_traversal() {
        let t = tempfile::tempdir().expect("temp dir");
        assert!(local_mkdir(t.path(), "sub").is_ok());
        assert!(t.path().join("sub").is_dir());
        assert!(local_mkdir(t.path(), "sub").is_err(), "must not overwrite");
        assert!(local_mkdir(t.path(), "../escape").is_err());
        assert!(local_mkdir(t.path(), "a\\b").is_err());
    }

    #[test]
    fn local_rename_renames_and_refuses_clobbering_or_traversal() {
        let t = tempfile::tempdir().expect("temp dir");
        std::fs::write(t.path().join("a.txt"), b"alpha").expect("write a");
        std::fs::write(t.path().join("b.txt"), b"beta").expect("write b");

        assert!(
            local_rename(t.path(), b"a.txt", "b.txt").is_err(),
            "must not overwrite"
        );
        assert_eq!(std::fs::read(t.path().join("b.txt")).unwrap(), b"beta");
        assert!(local_rename(t.path(), b"a.txt", "../c.txt").is_err());
        assert!(local_rename(t.path(), b"a.txt", "sub\\c.txt").is_err());

        assert_eq!(
            local_rename(t.path(), b"a.txt", "renamed.txt").unwrap(),
            b"renamed.txt"
        );
        assert!(!t.path().join("a.txt").exists());
        assert_eq!(
            std::fs::read(t.path().join("renamed.txt")).unwrap(),
            b"alpha"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_delete_never_follows_symlinks_and_verifies_kind() {
        let t = tempfile::tempdir().expect("temp dir");
        let target_dir = t.path().join("precious");
        std::fs::create_dir(&target_dir).expect("mkdir");
        std::fs::write(target_dir.join("keep.txt"), b"important").expect("write");

        let link = t.path().join("dir-link");
        std::os::unix::fs::symlink(&target_dir, &link).expect("symlink");

        // Deleting a symlink removes only the link, never traversing into `precious`.
        local_delete_item(&link, FileType::Symlink).expect("delete symlink");
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(target_dir.join("keep.txt").exists());

        // Kind mismatch check: if a file became a folder, delete refuses.
        let swapped = t.path().join("swapped");
        std::fs::create_dir(&swapped).expect("mkdir swapped");
        std::fs::write(swapped.join("data"), b"1").expect("write");
        assert!(local_delete_item(&swapped, FileType::File).is_err());
        assert!(swapped.join("data").exists());

        // Confirmed real directory removes recursively.
        local_delete_item(&swapped, FileType::Dir).expect("delete real dir");
        assert!(!swapped.exists());
    }
}

#[cfg(all(test, not(windows)))]
mod focus_tests {
    use super::*;
    use gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext, size};

    /// Every field the browser can hold the keyboard in is listed in `handles`, so the window
    /// knows the keyboard is inside the docked view (a field missing from the list loses the
    /// keyboard to the terminal at the next focus check). Add a field: add it here and there.
    #[gpui::test]
    fn the_local_browser_lists_every_focusable_child(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| LocalView::new(cx));
        cx.update(|_, cx| {
            let v = view.read(cx);
            let listed = v.handles(cx);
            assert_eq!(listed.len(), 3, "list, path bar, filter box");
            assert!(listed.contains(&v.focus));
            assert!(listed.contains(&v.path_field.read(cx).focus_handle(cx)));
            assert!(listed.contains(&v.filter_field.read(cx).focus_handle(cx)));
        });
    }

    #[gpui::test]
    fn stale_local_drag_dir_or_missing_anchor_resolves_empty(cx: &mut TestAppContext) {
        let dir_a = tempfile::tempdir().expect("dir_a");
        let dir_b = tempfile::tempdir().expect("dir_b");
        std::fs::write(dir_a.path().join("same.txt"), b"a").expect("write a");
        std::fs::write(dir_b.path().join("same.txt"), b"b").expect("write b");

        let (view, cx) = cx.add_window_view(|_, cx| LocalView::new(cx));
        let path_a = dir_a.path().to_path_buf();
        let path_b = dir_b.path().to_path_buf();

        view.update(cx, |v, _| {
            v.nav = Nav::new(Loc::Dir(path_a.clone()));
            let gn = v.listing.begin(false);
            v.listing.batch(
                gn,
                vec![FileEntry::new(
                    b"same.txt".to_vec(),
                    FileType::File,
                    Some(1),
                    None,
                    None,
                )],
            );
            v.listing.finish(gn, 0);
        });
        cx.update(|_, cx| {
            let v = view.read(cx);
            let ok = v.resolve_drag(b"same.txt", FileType::File, &path_a);
            assert_eq!(ok.items.len(), 1);
            assert_eq!(ok.label, "same.txt");
            let missing = v.resolve_drag(b"gone.txt", FileType::File, &path_a);
            assert!(missing.items.is_empty());
            assert!(missing.label.is_empty());
        });

        view.update(cx, |v, _| {
            v.nav = Nav::new(Loc::Dir(path_b.clone()));
            let gn = v.listing.begin(false);
            v.listing.batch(
                gn,
                vec![FileEntry::new(
                    b"same.txt".to_vec(),
                    FileType::File,
                    Some(1),
                    None,
                    None,
                )],
            );
            v.listing.finish(gn, 0);
        });
        cx.update(|_, cx| {
            let v = view.read(cx);
            let stale = v.resolve_drag(b"same.txt", FileType::File, &path_a);
            assert!(stale.items.is_empty());
            assert!(stale.label.is_empty());
        });
    }

    #[gpui::test]
    fn local_delete_prompt_requires_danger_confirmation_before_deleting(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("bye.txt");
        std::fs::write(&file, b"hello").expect("write");

        let (view, cx) = cx.add_window_view(|_, cx| LocalView::new(cx));
        let path = dir.path().to_path_buf();
        let specs: Rc<std::cell::RefCell<Vec<ConfirmSpec>>> = Rc::new(Default::default());
        let specs_sub = specs.clone();

        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let LocalEvent::App(AppRequest::Open(DialogKind::Confirm(spec))) = ev {
                    specs_sub.borrow_mut().push(spec.clone());
                }
            })
            .detach();
            view.update(cx, |v, cx| v.go(Loc::Dir(path.clone()), cx));
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let row = v.listing.row_of(b"bye.txt").expect("bye.txt listed");
                v.sel.click(row, Mods::None, &v.listing);
                v.delete_prompt(cx);
            });
        });

        let spec = {
            let guard = specs.borrow();
            assert_eq!(guard.len(), 1);
            assert!(guard[0].danger);
            guard[0].clone()
        };
        assert!(file.exists(), "file must not be deleted before confirm");

        cx.update(|window, cx| {
            (spec.then)(window, cx);
        });
        cx.run_until_parked();
        assert!(!file.exists(), "file is removed after danger confirm");
    }

    #[gpui::test]
    fn stale_local_properties_symlink_target_is_dropped(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let (view, cx) = cx.add_window_view(|_, cx| LocalView::new(cx));
        let path = dir.path().to_path_buf();
        let opened: Rc<std::cell::RefCell<Vec<String>>> = Rc::new(Default::default());
        let opened_sub = opened.clone();

        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let LocalEvent::App(AppRequest::Open(DialogKind::Confirm(spec))) = ev {
                    opened_sub.borrow_mut().push(spec.title.clone());
                }
            })
            .detach();
            view.update(cx, |v, cx| v.go(Loc::Dir(path.clone()), cx));
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let entry = FileEntry::new(
                    b"ln".to_vec(),
                    FileType::Symlink,
                    Some(0),
                    Some(0),
                    Some(0o120_777),
                );
                v.properties_seq = 1;
                let stale_seq = 1;
                v.properties_seq = 2;
                let current_seq = 2;

                // Stale seq=1 response must be dropped.
                v.on_msg(
                    Msg::PropertiesTarget {
                        seq: stale_seq,
                        dir: path.clone(),
                        entry: entry.clone(),
                        path_text: path.join("ln").display().to_string(),
                        target: Ok(b"old".to_vec()),
                    },
                    cx,
                );
                assert!(opened.borrow().is_empty());

                // Current seq=2 response opens the dialog.
                let path_str = path.join("ln").display().to_string();
                v.on_msg(
                    Msg::PropertiesTarget {
                        seq: current_seq,
                        dir: path,
                        entry,
                        path_text: path_str,
                        target: Ok(b"new".to_vec()),
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert_eq!(opened.borrow().len(), 1);
    }

    struct LocalKeyHost {
        view: Entity<LocalView>,
        propagated: Rc<std::cell::Cell<usize>>,
    }

    impl Render for LocalKeyHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let propagated = self.propagated.clone();
            div()
                .size_full()
                .on_key_down(move |_ev, _w, _cx| {
                    propagated.set(propagated.get() + 1);
                })
                .child(self.view.clone())
        }
    }

    #[gpui::test]
    fn cmd_keys_outside_afl_do_not_navigate_or_type_to_find(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let child = tmp.path().join("child");
        std::fs::create_dir(&child).expect("mkdir child");
        let propagated = Rc::new(std::cell::Cell::new(0));
        let prop_in = propagated.clone();
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(move |_, cx| {
            let view = cx.new(LocalView::new);
            LocalKeyHost {
                view,
                propagated: prop_in,
            }
        });
        cx.simulate_resize(size(px(800.0), px(500.0)));
        let view = host.read_with(cx, |h, _| h.view.clone());
        let child_loc = Loc::Dir(child);
        let child_cmp = child_loc.clone();
        cx.update(|window, cx| {
            view.update(cx, |v, _cx| {
                v.nav = Nav::new(child_loc);
                let gn = v.listing.begin(false);
                v.listing.batch(
                    gn,
                    vec![
                        FileEntry::new(b"alpha.txt".to_vec(), FileType::File, None, None, None),
                        FileEntry::new(b"charlie.txt".to_vec(), FileType::File, None, None, None),
                        FileEntry::new(b"kilo.txt".to_vec(), FileType::File, None, None, None),
                    ],
                );
                v.listing.finish(gn, 0);
                v.sel.move_to(0, false, &v.listing);
                v.focus.focus(window);
            });
            window.refresh();
        });
        cx.run_until_parked();

        for (key, key_char) in [
            ("k", Some("k")),
            ("c", Some("c")),
            ("backspace", None),
            ("delete", None),
            ("down", None),
        ] {
            cx.simulate_event(KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: Modifiers::command(),
                    key: key.into(),
                    key_char: key_char.map(Into::into),
                },
                is_held: false,
            });
            cx.run_until_parked();
        }

        view.read_with(cx, |v, _| {
            assert!(
                !v.find.is_active(Instant::now()),
                "Cmd+K / Cmd+C must not trigger type-to-find"
            );
            assert_eq!(
                v.sel.cursor_row(&v.listing),
                Some(0),
                "Cmd+Down / Cmd+K / Cmd+C must not move cursor"
            );
            assert_eq!(
                v.cwd(),
                &child_cmp,
                "Cmd+Backspace must not navigate to parent"
            );
        });
        assert_eq!(
            propagated.get(),
            5,
            "unhandled Cmd keys must propagate without stop_propagation"
        );
    }

    #[gpui::test]
    fn row_menu_moves_cursor_and_targets_right_clicked_entry(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("alpha.txt"), b"a").expect("write");
        std::fs::write(dir.path().join("beta.txt"), b"b").expect("write");
        let path = dir.path().to_path_buf();

        let (view, cx) = cx.add_window_view(|_, cx| LocalView::new(cx));
        type OpenedLog = Rc<std::cell::RefCell<Vec<(String, Vec<String>)>>>;
        let opened_titles: OpenedLog = Rc::new(Default::default());
        let opened_sub = opened_titles.clone();
        let menus: Rc<std::cell::RefCell<Vec<crate::files::menu::MenuRequest>>> =
            Rc::new(Default::default());
        let menus_sub = menus.clone();

        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| match ev {
                LocalEvent::Menu(req) => menus_sub.borrow_mut().push(req.clone()),
                LocalEvent::App(AppRequest::Open(DialogKind::Confirm(spec))) => {
                    let texts = spec.details.iter().map(|d| d.text.clone()).collect();
                    opened_sub.borrow_mut().push((spec.title.clone(), texts));
                }
                _ => {}
            })
            .detach();
            view.update(cx, |v, cx| v.go(Loc::Dir(path.clone()), cx));
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                // Select alpha, then Ctrl-click beta so {alpha, beta} selected and cursor=beta.
                let r_alpha = v.listing.row_of(b"alpha.txt").unwrap();
                let r_beta = v.listing.row_of(b"beta.txt").unwrap();
                v.sel.click(r_alpha, Mods::None, &v.listing);
                v.sel.click(r_beta, Mods::Ctrl, &v.listing);
                assert_eq!(v.sel.cursor_name(), Some(b"beta.txt".as_slice()));

                // Right-click alpha: cursor moves to alpha and Properties inspects alpha (not beta).
                v.row_menu(b"alpha.txt", gpui::point(px(10.0), px(10.0)), cx);
                assert_eq!(v.sel.cursor_name(), Some(b"alpha.txt".as_slice()));
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let req = menus.borrow_mut().pop().expect("menu request");
            (req.choose)(crate::files::menu::Choice::Properties.id(), cx);
        });
        cx.run_until_parked();
        let opened = opened_titles.borrow();
        assert_eq!(opened.len(), 1);
        assert!(
            opened[0].1.iter().any(|t| t.contains("alpha.txt")),
            "expected alpha.txt in properties: {:?}",
            opened[0]
        );
    }
}

/// The docked local browser at the least height the panel's plan gives a browser, and at the
/// heights the plan gives it in small windows: at least four whole rows, and the path line, the
/// header, the rows and the count line never overlap (before the fix the path, the buttons, the
/// hidden-files box and the filter box took all of it: no row at all at 1424x829 at 150%).
#[cfg(all(test, not(windows)))]
mod layout_tests {
    use super::*;
    use crate::left_panel::{self, metrics};
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, size};

    struct Host {
        view: Entity<LocalView>,
        h: f32,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(260.0))
                .h(px(self.h))
                .debug_selector(|| "host-box".to_string())
                .child(self.view.clone())
        }
    }

    fn b(cx: &mut VisualTestContext, s: &str) -> Option<Bounds<Pixels>> {
        let name: &'static str = Box::leak(s.to_string().into_boxed_str());
        cx.debug_bounds(name)
    }

    /// The height the plan gives the local browser in a window of `win` logical px, with This
    /// computer and Server shown together.
    fn planned(win: (f32, f32)) -> f32 {
        let p = left_panel::plan(&left_panel::DockInput {
            width: 260.0,
            height: win.1 - 30.0,
            state: left_panel::PanelState {
                mode: left_panel::PanelMode::BOTH_BROWSERS,
                ..Default::default()
            },
            bookmarks_content: 214.0,
            prefer_bookmarks: false,
            active: left_panel::Which::Local,
            remote_extra: 0.0,
            local_extra: 0.0,
        });
        match p.local {
            left_panel::Part::Shown(h) => h,
            other => panic!("{win:?}: the local browser is not shown: {other:?}"),
        }
    }

    #[gpui::test]
    fn the_docked_local_list_shows_four_rows_and_nothing_overlaps(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        for i in 0..40 {
            std::fs::write(dir.path().join(format!("file-{i:02}.txt")), b"x").expect("write");
        }
        let mut heights = vec![metrics::side_min()];
        for win in [(1280.0, 720.0), (1366.0, 768.0), (949.0, 553.0)] {
            heights.push(planned(win));
        }
        for h in heights {
            let path = dir.path().to_path_buf();
            let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(move |_, cx| Host {
                view: cx.new(LocalView::new),
                h,
            });
            cx.simulate_resize(size(px(400.0), px(900.0)));
            host.update(cx, |h, cx| {
                let v = h.view.clone();
                v.update(cx, |v, cx| v.go(Loc::Dir(path.clone()), cx));
            });
            for _ in 0..3 {
                cx.run_until_parked();
                cx.update(|window, _| window.refresh());
            }
            cx.run_until_parked();
            let frame = b(cx, "host-box").expect("host");
            let line = b(cx, "local-path-line-line").expect("path line");
            let header = b(cx, "local-header").expect("header");
            let status = b(cx, "local-status").expect("count line");
            let rows: Vec<Bounds<Pixels>> = (0..40)
                .filter_map(|i| b(cx, &format!("lrow-{i}")))
                .collect();
            let whole = rows
                .iter()
                .filter(|r| r.top() >= header.bottom() && r.bottom() <= status.top())
                .count();
            assert!(whole >= 4, "height {h}: {whole} whole rows");
            assert!(
                line.bottom() <= header.top(),
                "height {h}: path line over the header"
            );
            assert!(
                header.bottom() <= rows[0].top(),
                "height {h}: header over the rows"
            );
            assert!(
                status.bottom() <= frame.bottom() + px(0.5),
                "height {h}: count line cut off"
            );
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    fn open_row_symlink_resolves_off_ui_thread_and_cancels_on_stale_navigation(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("temp dir");
        let target_dir = dir.path().join("real_dir");
        let other_dir = dir.path().join("other_dir");
        let target_file = dir.path().join("real_file.txt");
        std::fs::create_dir(&target_dir).expect("mkdir");
        std::fs::create_dir(&other_dir).expect("mkdir other");
        std::fs::write(&target_file, b"hi").expect("write");
        let link_dir = dir.path().join("link_to_dir");
        let link_file = dir.path().join("link_to_file");
        symlink(&target_dir, &link_dir).expect("symlink dir");
        symlink(&target_file, &link_file).expect("symlink file");

        let (view, vcx) = cx.add_window_view(|_, cx| LocalView::new(cx));
        let root_path = dir.path().to_path_buf();
        view.update(vcx, |v, cx| v.go(Loc::Dir(root_path.clone()), cx));
        vcx.run_until_parked();

        // 1. Opening a symlink to a file sets the informational status message asynchronously.
        let file_row = view.read_with(vcx, |v, _| {
            v.listing.row_of(b"link_to_file").expect("link_to_file row")
        });
        view.update(vcx, |v, cx| v.open_row(file_row, cx));
        vcx.run_until_parked();
        view.read_with(vcx, |v, _| {
            assert_eq!(v.cwd_path().as_deref(), Some(root_path.as_path()));
            assert!(
                v.status
                    .as_ref()
                    .is_some_and(|(s, _)| s.contains("Files are not opened here")),
                "symlink to file must show non-openable status: {:?}",
                v.status
            );
        });

        // 2. Opening a symlink to a directory navigates into it asynchronously.
        let dir_row = view.read_with(vcx, |v, _| {
            v.listing.row_of(b"link_to_dir").expect("link_to_dir row")
        });
        view.update(vcx, |v, cx| v.open_row(dir_row, cx));
        vcx.run_until_parked();
        view.read_with(vcx, |v, _| {
            assert_eq!(v.cwd_path().as_deref(), Some(link_dir.as_path()));
        });

        // 3. Navigating elsewhere before the background symlink check completes cancels the stale open.
        view.update(vcx, |v, cx| v.go(Loc::Dir(root_path.clone()), cx));
        vcx.run_until_parked();
        let dir_row = view.read_with(vcx, |v, _| {
            v.listing.row_of(b"link_to_dir").expect("link_to_dir row")
        });
        view.update(vcx, |v, cx| {
            v.open_row(dir_row, cx);
            // Immediately navigate somewhere else before the async probe resolves.
            v.go(Loc::Dir(other_dir.clone()), cx);
        });
        vcx.run_until_parked();
        view.read_with(vcx, |v, _| {
            assert_eq!(
                v.cwd_path().as_deref(),
                Some(other_dir.as_path()),
                "stale symlink open_row must not override newer navigation"
            );
        });

        // 4. An in-flight navigation started BEFORE open_row whose Msg::Listed arrives before the
        //    symlink metadata probe resolves must cancel the stale open_row completion.
        view.update(vcx, |v, cx| v.go(Loc::Dir(root_path.clone()), cx));
        vcx.run_until_parked();
        let dir_row = view.read_with(vcx, |v, _| {
            v.listing.row_of(b"link_to_dir").expect("link_to_dir row")
        });
        view.update(vcx, |v, cx| {
            // Start navigating to `other_dir`: `nav.target()` is `other_dir`, while `cwd()` is
            // still `root_path` until Msg::Listed arrives.
            v.go(Loc::Dir(other_dir.clone()), cx);
            assert_eq!(v.cwd_path().as_deref(), Some(root_path.as_path()));
            let listed_gen = v.listing.generation();
            // User double-clicks the symlink row in `root_path` while the listing is in flight.
            v.open_row(dir_row, cx);
            // The listing for `other_dir` arrives before the symlink probe completes.
            v.on_msg(
                Msg::Listed(
                    listed_gen,
                    Loc::Dir(other_dir.clone()),
                    Ok((Vec::new(), 0, false)),
                ),
                cx,
            );
            assert_eq!(v.cwd_path().as_deref(), Some(other_dir.as_path()));
        });
        vcx.run_until_parked();
        view.read_with(vcx, |v, _| {
            assert_eq!(
                v.cwd_path().as_deref(),
                Some(other_dir.as_path()),
                "arrived listing must cancel an in-flight symlink open_row from the previous cwd"
            );
        });
    }
}
