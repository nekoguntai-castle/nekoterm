//! The local browser: this computer's folders, in the same list widget as the remote one (the
//! same rows, selection, type-to-find and keys). On Windows the top level is the list of drives;
//! on Unix it starts in the home folder.
//!
//! It only looks and drags. Copying to and from a server goes through the remote browser's
//! transfer queue (`FilesView::upload_checked` / `download_to`), so a drop asks the same
//! questions as the buttons there. File names are shown through the same escaping as a
//! server's, because a name on disk can hold control or bidi characters too.

use super::drag::{self, Place, Plan};
use super::model::{FileEntry, Listing, LoadState, Mods, Selection, SortKey, TypeFind, safe_text};
use super::plural;
use super::rows::{self, DragData, DragSource, Hooks, ResolvedDrag};
use crate::app::AppRequest;
use crate::left_panel::Nav;
use crate::ui::list::{scroll_to, virtual_list};
use crate::ui::palette::{self, Palette, hsla};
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
        let kind = if ft.is_symlink() {
            FileType::Symlink
        } else if ft.is_dir() {
            FileType::Dir
        } else if ft.is_file() {
            FileType::File
        } else {
            FileType::Other
        };
        // Size and time of the entry itself; a failure leaves them blank, not the row out.
        let meta = ent.metadata().ok();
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
        };
        v.list(cx);
        v.reset_path_text(cx);
        v
    }

    /// The folder shown (a folder is shown only once it has been read).
    fn cwd(&self) -> &Loc {
        self.nav.shown()
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        vec![
            self.focus.clone(),
            self.path_field.read(cx).focus_handle(cx),
            self.filter_field.read(cx).focus_handle(cx),
        ]
    }

    #[cfg(test)]
    pub(crate) fn filter_focus(&self, cx: &App) -> FocusHandle {
        self.filter_field.read(cx).focus_handle(cx)
    }

    /// The toolbar marks the browser it acts on.
    pub fn set_marked(&mut self, on: bool) {
        self.marked = on;
    }

    /// What the shared toolbar can do here. Upload, download, new folder, rename and delete are
    /// the server side's: they are off while the local side is the one acted on.
    pub fn bar_state(&self) -> super::BarState {
        super::BarState {
            up: self.cwd().parent().is_some(),
            refresh: true,
            home: self.home.is_some(),
            copy_path: self.cwd().dir().is_some(),
            hidden_on: self.listing.show_hidden(),
            drives: cfg!(windows) && *self.cwd() != Loc::Drives,
            ..Default::default()
        }
    }

    /// A command of the shared toolbar.
    pub fn bar(&mut self, a: super::BarAction, window: &mut Window, cx: &mut Context<Self>) {
        use super::BarAction as A;
        match a {
            A::Up => self.go_up(cx),
            A::Refresh => self.refresh(cx),
            A::Home => self.go_home(cx),
            A::Drives => self.go(Loc::Drives, cx),
            A::ToggleHidden => {
                let s = !self.listing.show_hidden();
                self.listing.set_show_hidden(s);
                cx.notify();
            }
            A::CopyPath => {
                if self.sel.visible_count(&self.listing) > 0 {
                    self.menu_chosen(super::menu::Choice::CopyPath.id(), cx);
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
            // The server side's commands.
            A::Upload | A::UploadFolder | A::Download | A::NewFolder | A::Rename | A::Delete => {}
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
        let Msg::Listed(gn, loc, result) = m;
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
        cx.notify();
    }

    pub fn go(&mut self, to: Loc, cx: &mut Context<Self>) {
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
        let Some(e) = self.listing.at(row).cloned() else {
            return;
        };
        let path = match &self.cwd() {
            Loc::Drives => PathBuf::from(String::from_utf8_lossy(&e.raw).as_ref()),
            Loc::Dir(d) => path_from_raw(d, &e.raw),
        };
        // A link is followed only when it points at a folder (looked at now, not at listing time).
        let is_dir = match e.kind {
            FileType::Dir => true,
            FileType::Symlink => std::fs::metadata(&path).is_ok_and(|m| m.is_dir()),
            _ => false,
        };
        if is_dir {
            self.go(Loc::Dir(path), cx);
        } else {
            self.status = Some((
                "Files are not opened here. Drag a file to the server's side to upload it.".into(),
                false,
            ));
            cx.notify();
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
                if let Some(c) = cur {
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
        }
        let kind = self.listing.at(row).map_or(FileType::Unknown, |e| e.kind);
        let items = super::menu::local_items(kind, self.sel.visible_count(&self.listing));
        let me = cx.weak_entity();
        cx.emit(LocalEvent::Menu(super::menu::MenuRequest {
            items,
            at,
            choose: Rc::new(move |id, cx| {
                let id = id.to_string();
                let _ = me.update(cx, |v, cx| v.menu_chosen(&id, cx));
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

    fn menu_chosen(&mut self, id: &str, cx: &mut Context<Self>) {
        use super::menu::Choice;
        let cursor = self.sel.cursor_row(&self.listing);
        match Choice::parse(id) {
            Some(Choice::Open) => {
                if let Some(r) = cursor {
                    self.open_row(r, cx);
                }
            }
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
                if let Some(e) = cursor.and_then(|r| self.listing.at(r)).cloned() {
                    let path = safe_text(self.path_of(&e).display().to_string().as_bytes());
                    let details = super::menu::properties(&e, &path);
                    cx.emit(LocalEvent::App(AppRequest::Open(
                        crate::app::DialogKind::Confirm(crate::app::ConfirmSpec {
                            title: "Properties".into(),
                            message: String::new(),
                            confirm_label: "OK".into(),
                            danger: false,
                            unattended: false,
                            quiet_period: false,
                            alt: None,
                            details: super::menu::detail_lines(details),
                            then: Rc::new(|_w, _cx| {}),
                        }),
                    )));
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
                    let _ = origin.update(cx, |v, cx| v.download_to(from, items, into, cx));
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
            .text_size(px(11.0))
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
            .flex()
            .flex_row()
            .items_center()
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
                .text_size(px(12.0))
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
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .h(px(crate::left_panel::metrics::STATUS))
            .flex_none()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(11.0))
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
            .flex()
            .flex_col()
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

    /// The height the plan gives the local browser in a window of `win` logical px, with Show
    /// and Browse both set to Both.
    fn planned(win: (f32, f32)) -> f32 {
        let p = left_panel::plan(&left_panel::DockInput {
            width: 260.0,
            height: win.1 - 30.0 - metrics::SHOW_BAR,
            state: left_panel::PanelState {
                mode: left_panel::PanelMode::Both,
                side: left_panel::FilesSide::Both,
                ..Default::default()
            },
            bookmarks_content: 214.0,
            prefer_bookmarks: false,
            active: left_panel::Which::Local,
            remote_extra: 0.0,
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
}
