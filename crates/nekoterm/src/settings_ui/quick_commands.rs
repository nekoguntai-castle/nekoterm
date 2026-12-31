//! The "Quick commands" section of Settings: the list (filter, add, edit, duplicate, delete with
//! a question, reorder with buttons or Alt+Up / Alt+Down) and the editor (name, text with optional
//! `{{placeholder}}` variables, Enter flag, description, folder, and bookmark scope).
//!
//! The list is read from the store when the section opens and after every change, never kept as
//! the truth: each action goes to the store and the list is read again. The text of a command is
//! shown only in the editor (monospace, several lines), never in the list, a toast or an error.
//! An error names a limit, not the content (`QuickCommandError` carries no text).

use super::SettingsDialog;
use crate::actions::Action;
use crate::app::{AppRequest, ConfirmSpec, DialogKind, with_store};
use crate::ui::combo::{Combo, ComboEvent};
use crate::ui::display::display_text;
use crate::ui::list::{SCROLLBAR_GUTTER, scroll_to, virtual_list};
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION};
use crate::ui::select::{Select, SelectEvent, SelectOption};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{
    ButtonKind, button, checkbox, focus_ring_edge, form_row, message, section_title,
};
use gpui::{
    AnyElement, AppContext, Context, Div, Entity, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, StatefulInteractiveElement, Styled, Subscription, UniformListScrollHandle,
    Window, div, px,
};
use nekoterm_store::quick_commands::{
    MAX_COMMANDS, MAX_DESCRIPTION_CHARS, MAX_FOLDER_CHARS, MAX_NAME_CHARS, MAX_TEXT_BYTES, Move,
    QuickCommandError, parse_placeholders,
};
use nekoterm_store::{Error as StoreError, QuickCommand, QuickCommandInput};
use std::collections::{BTreeSet, HashMap};

/// The one line shown whenever the text has a line break.
pub const LINE_BREAK_WARNING: &str = "Each line break runs the line.";

/// The question before the quick command editor closes with unsaved changes. Its way back says
/// what it does ("Keep editing"), not "Cancel".
pub(crate) fn discard_question(then: crate::app::ConfirmThen) -> ConfirmSpec {
    ConfirmSpec::leave_form(
        "Discard changes?",
        "This quick command has unsaved changes. Close the editor and lose them?",
        "Discard",
        then,
    )
}
/// What the editor is editing.
pub struct Editing {
    /// `None`: a new command.
    pub id: Option<String>,
    pub enter: bool,
    /// The last save was refused: why (a limit, never the text).
    pub err: Option<String>,
    /// The stored fields the editor was filled from (`None` for a new command). A save only
    /// replaces a row that still has them; if it changed meanwhile, the person is asked first.
    pub base: Option<QuickCommandInput>,
    /// A save found the stored command changed: `base` is now that stored version, and the editor
    /// offers to load it.
    pub stored_changed: bool,
}

/// Why a save did not happen.
enum SaveFailure {
    /// The stored command changed since the editor loaded it; what is stored now, read inside the
    /// failed compare-and-set transaction.
    Changed(Box<QuickCommandInput>),
    Other(String),
}

/// The line under the editor after a save met a command changed elsewhere.
pub const CHANGED_ELSEWHERE: &str = "This quick command was changed somewhere else since this list was read. Save again to replace it with what is here, load the stored version, or cancel.";

pub(crate) const QUICK_ROW_H: f32 = 46.0;
pub(crate) const QUICK_LIST_MAX_H: f32 = 276.0;

pub(crate) fn quick_list_height(visible_count: usize) -> f32 {
    (visible_count as f32 * QUICK_ROW_H).min(QUICK_LIST_MAX_H)
}

/// Cached bookmark lookup map, parsed placeholder counts, and filtered indices for [`QuickUi`].
#[derive(Clone, Debug, Default)]
pub(crate) struct QuickCache {
    initialized: bool,
    data_gen: u64,
    list_sig: Option<(usize, usize)>,
    bm_sig: (usize, usize),
    pub(crate) bm_map: HashMap<String, String>,
    pub(crate) placeholder_counts: Vec<usize>,
    query: String,
    pub(crate) filtered_indices: Vec<usize>,
}

impl QuickCache {
    fn is_fresh(
        &self,
        data_gen: u64,
        list: Option<&[QuickCommand]>,
        bookmarks: &[(String, String)],
        query: &str,
    ) -> bool {
        self.initialized
            && self.data_gen == data_gen
            && self.list_sig == list.map(|l| (l.as_ptr() as usize, l.len()))
            && self.bm_sig == (bookmarks.as_ptr() as usize, bookmarks.len())
            && self.query == query
    }

    /// Rebuild only the parts of the cache whose inputs changed. Returns `true` if
    /// `filtered_indices` was recomputed.
    pub(crate) fn sync(
        &mut self,
        data_gen: u64,
        list: Option<&[QuickCommand]>,
        bookmarks: &[(String, String)],
        query: &str,
    ) -> bool {
        let list_sig = list.map(|l| (l.as_ptr() as usize, l.len()));
        let bm_sig = (bookmarks.as_ptr() as usize, bookmarks.len());
        let data_bumped = !self.initialized || self.data_gen != data_gen;
        let bm_changed = data_bumped || self.bm_sig != bm_sig;
        let list_changed = data_bumped || self.list_sig != list_sig;
        let filter_changed = bm_changed || list_changed || self.query != query;
        if !filter_changed {
            return false;
        }
        if bm_changed {
            self.bm_map = bookmarks.iter().cloned().collect();
            self.bm_sig = bm_sig;
        }
        if list_changed {
            self.placeholder_counts = list
                .map(|items| {
                    items
                        .iter()
                        .map(|q| parse_placeholders(&q.text).len())
                        .collect()
                })
                .unwrap_or_default();
            self.list_sig = list_sig;
        }
        self.filtered_indices.clear();
        if let Some(items) = list {
            let q = query.trim().to_lowercase();
            let terms: Vec<&str> = q.split_whitespace().collect();
            for (ix, cmd) in items.iter().enumerate() {
                if quick_command_matches(cmd, &self.bm_map, &terms) {
                    self.filtered_indices.push(ix);
                }
            }
        }
        self.initialized = true;
        self.data_gen = data_gen;
        self.query.clear();
        self.query.push_str(query);
        true
    }
}

pub struct QuickUi {
    /// `None` while the first read is running.
    pub list: Option<Vec<QuickCommand>>,
    /// Saved bookmarks `(id, title)` for scoping.
    pub bookmarks: Vec<(String, String)>,
    pub(crate) data_gen: u64,
    pub(crate) cache: QuickCache,
    pub scroll: UniformListScrollHandle,
    pub search: Entity<TextField>,
    pub selected: Option<String>,
    pub editing: Option<Editing>,
    pub name: Entity<TextField>,
    pub text: Entity<TextField>,
    pub description: Entity<TextField>,
    pub folder_text: Entity<TextField>,
    pub folder_combo: Entity<Combo>,
    pub scope_select: Entity<Select>,
    pub msg: Option<(bool, String)>,
    /// Settings was opened only to make one new quick command (the drawer's "+ New"): the saved
    /// command ends the visit (see [`closes_after_save`]).
    pub close_after_save: bool,
    /// Guards quick-command save against duplicate submissions (e.g. double Enter).
    pub saving: crate::ui::in_flight::InFlight,
    /// Numbers editor sessions so a save completing after Cancel/reopen cannot corrupt a newer edit.
    pub edit_checks: crate::bg_image::Latest,
    /// Numbers list reloads so an older slow reload cannot overwrite a newer one.
    pub reload_checks: crate::bg_image::Latest,
    pub _subs: Vec<Subscription>,
}

/// Text for a store error that cannot contain a command's text.
fn describe(e: &StoreError) -> String {
    match e {
        StoreError::QuickCommand(q) => q.to_string(),
        other => crate::app::describe_store_error(other),
    }
}

/// Where the selection goes when `id` is removed from the list (the next one, else the previous).
pub fn selection_after_delete(ids: &[String], id: &str) -> Option<String> {
    let i = ids.iter().position(|x| x == id)?;
    ids.get(i + 1)
        .or_else(|| i.checked_sub(1).and_then(|j| ids.get(j)))
        .cloned()
}

/// Why `text` cannot be saved as the text of a quick command (the store's own rules), shown in the
/// text window at once.
pub fn text_problem(text: &str) -> Result<(), String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if text.trim().is_empty() {
        return Err("Enter the text to send.".into());
    }
    nekoterm_store::quick_commands::check_text(&text).map_err(|e| {
        let mut s = e.to_string();
        if let Some(c) = s.get(..1) {
            let up = c.to_uppercase();
            s.replace_range(..1, &up);
        }
        s
    })
}

/// The line the text window shows under the field: its size, the variables it asks for and the
/// line break warning.
pub fn text_notes(text: &str) -> String {
    let mut out = format!("{} of {MAX_TEXT_BYTES} bytes.", text.len());
    let vars = parse_placeholders(text);
    if !vars.is_empty() {
        let names: Vec<String> = vars
            .iter()
            .map(|v| match &v.default {
                Some(d) => format!(
                    "{} (default: {})",
                    display_text(&v.name, 24),
                    display_text(d, 20)
                ),
                None => display_text(&v.name, 24),
            })
            .collect();
        out.push_str(&format!(" Variables: {}.", names.join(", ")));
    }
    if nekoterm_store::quick_commands::has_line_break(text) {
        out.push(' ');
        out.push_str(LINE_BREAK_WARNING);
    }
    out
}

/// The one line the Settings row shows for the text: the first line (cut), and how many lines
/// there are when more than one.
pub fn text_summary(text: &str) -> String {
    if text.trim().is_empty() {
        return "No text yet".to_string();
    }
    let lines = nekoterm_store::quick_commands::line_count(text);
    let first = text.split(['\r', '\n']).next().unwrap_or("");
    let first = display_text(first, 50);
    if lines > 1 {
        format!("{first}  ({lines} lines)")
    } else {
        first
    }
}

/// The selection after the list was read again: kept when it still exists, else the first.
#[cfg(test)]
pub fn selection_after_reload(cur: Option<&str>, list: &[QuickCommand]) -> Option<String> {
    cur.filter(|c| list.iter().any(|q| q.id == *c))
        .map(str::to_string)
        .or_else(|| list.first().map(|q| q.id.clone()))
}

/// Reconcile selection against the currently visible (filtered) slice of quick commands.
pub fn selection_for_visible(cur: Option<&str>, visible: &[&QuickCommand]) -> Option<String> {
    cur.filter(|c| visible.iter().any(|q| q.id == *c))
        .map(str::to_string)
        .or_else(|| visible.first().map(|q| q.id.clone()))
}

/// Whether a saved command ends the Settings visit: Settings was opened for "+ New" and what was
/// saved is the new command (not an edit of another one made afterwards).
pub fn closes_after_save(opened_to_create: bool, saved_was_new: bool) -> bool {
    opened_to_create && saved_was_new
}

/// Whether the editor holds anything the store does not: a stored command compared with its
/// fields as loaded, a new one with an empty form. Esc asks before it throws such an edit away.
pub fn edit_is_dirty(base: Option<&QuickCommandInput>, now: &QuickCommandInput) -> bool {
    match base {
        Some(b) => b != now,
        None => *now != QuickCommandInput::default(),
    }
}

/// Unique sorted non-empty folder names across `list`.
pub fn unique_folders(list: &[QuickCommand]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for q in list {
        let f = q.folder.trim();
        if !f.is_empty() {
            set.insert(f.to_string());
        }
    }
    set.into_iter().collect()
}

fn quick_command_matches(
    cmd: &QuickCommand,
    bookmark_titles: &HashMap<String, String>,
    terms: &[&str],
) -> bool {
    if terms.is_empty() {
        return true;
    }
    let bm_title = cmd
        .bookmark_id
        .as_deref()
        .and_then(|id| bookmark_titles.get(id))
        .map(String::as_str)
        .unwrap_or("");
    let hay = format!(
        "{}\n{}\n{}\n{}\n{}",
        cmd.name, cmd.folder, cmd.description, cmd.text, bm_title
    )
    .to_lowercase();
    terms.iter().all(|t| hay.contains(t))
}

/// Filter quick commands by `query` across name, folder, description, command text, and bookmark title.
#[cfg(test)]
pub fn filter_quick_commands<'a>(
    list: &'a [QuickCommand],
    bookmark_titles: &HashMap<String, String>,
    query: &str,
) -> Vec<&'a QuickCommand> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return list.iter().collect();
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    list.iter()
        .filter(|cmd| quick_command_matches(cmd, bookmark_titles, &terms))
        .collect()
}

/// Build SelectOptions for bookmark scoping (`""` = Global).
pub fn scope_options(bookmarks: &[(String, String)], current: Option<&str>) -> Vec<SelectOption> {
    let mut opts = vec![SelectOption::new("", "Global (all connections)")];
    let mut seen_cur = current.is_none_or(str::is_empty);
    for (id, title) in bookmarks {
        if current == Some(id.as_str()) {
            seen_cur = true;
        }
        opts.push(SelectOption::new(id.clone(), display_text(title, 60)));
    }
    if !seen_cur && let Some(id) = current {
        opts.push(SelectOption::new(
            id.to_string(),
            format!("Missing bookmark ({})", display_text(id, 24)),
        ));
    }
    opts
}

impl QuickUi {
    pub fn new(p: Palette, cx: &mut Context<SettingsDialog>) -> QuickUi {
        let search = cx.new(|cx| {
            TextField::new("quick-list-search", cx)
                .placeholder("Filter by name, folder, or command...")
        });
        let name = cx.new(|cx| {
            TextField::new("quick-name", cx)
                .placeholder("a short name")
                .with_max_chars(MAX_NAME_CHARS)
        });
        let text = cx.new(|cx| {
            TextField::new("quick-text", cx)
                .multiline(6)
                .placeholder("the text to send (optional {{name}} or {{name=default}})")
        });
        let description = cx.new(|cx| {
            TextField::new("quick-desc", cx)
                .placeholder("optional")
                .with_max_chars(MAX_DESCRIPTION_CHARS)
        });
        let folder_text = cx.new(|cx| {
            TextField::new("quick-folder", cx)
                .placeholder("optional folder")
                .with_max_chars(MAX_FOLDER_CHARS)
        });
        let folder_combo = cx.new(|cx| {
            let mut c = Combo::new(folder_text.clone(), Vec::new(), 0, p, cx);
            c.set_width(240.0);
            c
        });
        let scope_select = cx.new(|cx| {
            let mut s = Select::new(scope_options(&[], None), Some(String::new()), p, cx);
            s.set_width(px(240.0));
            s
        });
        let mut subs = Vec::new();
        subs.push(cx.subscribe(
            &search,
            |this: &mut SettingsDialog, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    this.quick_reconcile_selection(cx);
                    cx.notify();
                }
                FieldEvent::Cancel => {
                    if !f.read(cx).text().is_empty() {
                        f.update(cx, |tf, cx| tf.clear(cx));
                        this.quick_reconcile_selection(cx);
                        cx.notify();
                    }
                }
                FieldEvent::Submit => {}
            },
        ));
        for f in [&name, &description] {
            subs.push(cx.subscribe(
                f,
                |this: &mut SettingsDialog, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Submit => this.quick_save(cx),
                    FieldEvent::Cancel => this.quick_request_cancel(cx),
                    FieldEvent::Changed => {
                        if let Some(e) = this.quick.editing.as_mut() {
                            e.err = None;
                        }
                        cx.notify();
                    }
                },
            ));
        }
        // Enter in the multi-line text adds a line; Esc leaves the editor.
        subs.push(cx.subscribe(
            &text,
            |this: &mut SettingsDialog, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Cancel => this.quick_request_cancel(cx),
                FieldEvent::Changed => {
                    if let Some(e) = this.quick.editing.as_mut() {
                        e.err = None;
                    }
                    cx.notify();
                }
                FieldEvent::Submit => {}
            },
        ));
        subs.push(cx.subscribe(
            &folder_combo,
            |this: &mut SettingsDialog, _f, ev: &ComboEvent, cx| match ev {
                ComboEvent::Submit => this.quick_save(cx),
                ComboEvent::Cancel => this.quick_request_cancel(cx),
                ComboEvent::Typed | ComboEvent::Picked(_) => {
                    if let Some(e) = this.quick.editing.as_mut() {
                        e.err = None;
                    }
                    cx.notify();
                }
            },
        ));
        subs.push(cx.subscribe(
            &scope_select,
            |this: &mut SettingsDialog, _s, ev: &SelectEvent, cx| match ev {
                SelectEvent::Changed(_) => {
                    if let Some(e) = this.quick.editing.as_mut() {
                        e.err = None;
                    }
                    cx.notify();
                }
            },
        ));
        QuickUi {
            list: None,
            bookmarks: Vec::new(),
            data_gen: 0,
            cache: QuickCache::default(),
            scroll: UniformListScrollHandle::new(),
            search,
            selected: None,
            editing: None,
            name,
            text,
            description,
            folder_text,
            folder_combo,
            scope_select,
            msg: None,
            close_after_save: false,
            saving: Default::default(),
            edit_checks: Default::default(),
            reload_checks: Default::default(),
            _subs: subs,
        }
    }

    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
        for f in [
            &self.search,
            &self.name,
            &self.text,
            &self.description,
            &self.folder_text,
        ] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        self.folder_combo.update(cx, |c, _| c.set_palette(p));
        self.scope_select.update(cx, |s, _| s.set_palette(p));
    }
}

impl SettingsDialog {
    /// The store's quick commands changed in another window, a sync or an import: read the list
    /// again if the section was ever shown (an open editor keeps its fields and its base).
    pub(crate) fn quick_changed_elsewhere(&mut self, cx: &mut Context<Self>) {
        if self.quick.list.is_some() {
            self.quick_reload(cx);
        }
    }

    /// The first read of the list, as showing the page does.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn quick_first_read_for_test(&mut self, cx: &mut Context<Self>) {
        self.quick_reload(cx);
    }

    /// How many commands the list holds (`None` before the first read).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn quick_list_len_for_test(&self) -> Option<usize> {
        self.quick.list.as_ref().map(Vec::len)
    }

    /// Read the list and bookmark list again (also the first time the section is shown).
    pub(super) fn quick_reload(&mut self, cx: &mut Context<Self>) {
        let token = self.quick.reload_checks.next();
        with_store(
            cx,
            |svc| {
                let list = svc
                    .store()
                    .list_quick_commands()
                    .map_err(|e| describe(&e))?;
                let mut bms: Vec<(String, String)> = svc
                    .store()
                    .list_summaries()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b| (b.id, b.title))
                    .collect();
                bms.sort_by_key(|a| a.1.to_lowercase());
                Ok::<_, String>((list, bms))
            },
            move |this, r, cx| {
                if !this.quick.reload_checks.is_current(token) {
                    return;
                }
                match r {
                    Some(Ok((list, bms))) => {
                        let folders = unique_folders(&list);
                        let n_folders = folders.len();
                        this.quick
                            .folder_combo
                            .update(cx, |c, cx| c.set_options(folders, n_folders, cx));
                        let cur_scope = this
                            .quick
                            .scope_select
                            .read(cx)
                            .selected()
                            .map(str::to_string);
                        this.quick.scope_select.update(cx, |s, cx| {
                            s.set_options(scope_options(&bms, cur_scope.as_deref()), cx);
                        });
                        this.quick.bookmarks = bms;
                        this.set_quick_commands_meta(&list);
                        this.quick.list = Some(list);
                        this.quick.data_gen = this.quick.data_gen.wrapping_add(1);
                        this.quick_ensure_cache(cx);
                        this.quick_reconcile_selection(cx);
                        #[cfg(feature = "test-hooks")]
                        eprintln!(
                            "E2E_EVENT quick_list n={}",
                            this.quick.list.as_ref().map_or(0, Vec::len)
                        );
                    }
                    Some(Err(e)) => {
                        this.quick.list.get_or_insert_with(Vec::new);
                        this.quick.msg = Some((false, format!("Could not read the list: {e}")));
                    }
                    None => {}
                }
                cx.notify();
            },
        );
    }

    fn quick_ensure_cache(&mut self, cx: &gpui::App) {
        let query = self.quick.search.read(cx).text().to_string();
        self.quick.cache.sync(
            self.quick.data_gen,
            self.quick.list.as_deref(),
            &self.quick.bookmarks,
            &query,
        );
    }

    fn quick_reconcile_selection(&mut self, cx: &gpui::App) {
        self.quick_ensure_cache(cx);
        let Some(list) = self.quick.list.as_ref() else {
            self.quick.selected = None;
            return;
        };
        let visible: Vec<&QuickCommand> = self
            .quick
            .cache
            .filtered_indices
            .iter()
            .filter_map(|&ix| list.get(ix))
            .collect();
        self.quick.selected = selection_for_visible(self.quick.selected.as_deref(), &visible);
    }

    fn quick_selected(&self, cx: &gpui::App) -> Option<&QuickCommand> {
        let id = self.quick.selected.as_deref()?;
        let list = self.quick.list.as_ref()?;
        let query = self.quick.search.read(cx).text();
        if self.quick.cache.is_fresh(
            self.quick.data_gen,
            Some(list.as_slice()),
            &self.quick.bookmarks,
            query,
        ) {
            return self
                .quick
                .cache
                .filtered_indices
                .iter()
                .filter_map(|&ix| list.get(ix))
                .find(|q| q.id == id);
        }
        let q = query.trim().to_lowercase();
        let terms: Vec<&str> = q.split_whitespace().collect();
        let cmd = list.iter().find(|q| q.id == id)?;
        if self.quick.cache.initialized
            && self.quick.cache.data_gen == self.quick.data_gen
            && self.quick.cache.bm_sig
                == (
                    self.quick.bookmarks.as_ptr() as usize,
                    self.quick.bookmarks.len(),
                )
        {
            quick_command_matches(cmd, &self.quick.cache.bm_map, &terms).then_some(cmd)
        } else {
            let bm_map: HashMap<String, String> = self.quick.bookmarks.iter().cloned().collect();
            quick_command_matches(cmd, &bm_map, &terms).then_some(cmd)
        }
    }

    /// The drawer's "+ New": Settings opens on an empty editor and closes once the command is
    /// saved, so making a command is the form and the text window, not a visit to Settings.
    pub fn open_quick_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.quick_reload(cx);
        self.quick_begin_edit(None, window, cx);
        self.quick.close_after_save = true;
    }

    pub(super) fn quick_begin_edit(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name, text, desc, folder, bookmark_id, enter) = match id
            .as_deref()
            .and_then(|i| self.quick.list.as_ref()?.iter().find(|q| q.id == i))
        {
            Some(q) => (
                q.name.clone(),
                q.text.clone(),
                q.description.clone(),
                q.folder.clone(),
                q.bookmark_id.clone(),
                q.enter,
            ),
            None => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                None,
                false,
            ),
        };
        self.quick.name.update(cx, |f, cx| f.set_text(&name, cx));
        self.quick.text.update(cx, |f, cx| f.set_text(&text, cx));
        self.quick
            .description
            .update(cx, |f, cx| f.set_text(&desc, cx));
        self.quick
            .folder_text
            .update(cx, |f, cx| f.set_text(&folder, cx));
        self.quick.folder_combo.update(cx, |c, cx| c.close(cx));
        let bms = self.quick.bookmarks.clone();
        let scope_val = bookmark_id.as_deref().unwrap_or("");
        self.quick.scope_select.update(cx, |s, cx| {
            s.set_options(scope_options(&bms, Some(scope_val)), cx);
            s.set_selected(Some(scope_val), cx);
        });
        self.quick.edit_checks.next();
        self.quick.editing = Some(Editing {
            base: id
                .as_deref()
                .and_then(|i| self.quick.list.as_ref()?.iter().find(|q| q.id == i))
                .map(QuickCommandInput::of),
            stored_changed: false,
            id,
            enter,
            err: None,
        });
        self.quick.msg = None;
        self.quick.name.update(cx, |f, _| f.focus(window));
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT quick_editor_open");
        cx.notify();
    }

    pub(super) fn quick_cancel_edit(&mut self, cx: &mut Context<Self>) {
        // Cancelling the editor that Settings was opened for keeps Settings open: the visit is
        // over only when a command was saved.
        self.quick.close_after_save = false;
        if self.quick.editing.take().is_some() {
            self.quick.edit_checks.next();
            self.quick.folder_combo.update(cx, |c, cx| c.close(cx));
            // The text left the fields too: nothing of it stays behind in a hidden widget.
            self.quick.text.update(cx, |f, cx| f.clear(cx));
            cx.notify();
        }
    }

    /// The fields as they stand in the editor now.
    fn quick_current_input(&self, cx: &gpui::App) -> Option<QuickCommandInput> {
        let ed = self.quick.editing.as_ref()?;
        Some(QuickCommandInput {
            name: self.quick.name.read(cx).text().to_string(),
            text: self.quick.text.read(cx).text().to_string(),
            enter: ed.enter,
            description: self.quick.description.read(cx).text().to_string(),
            folder: self.quick.folder_text.read(cx).text().to_string(),
            bookmark_id: self
                .quick
                .scope_select
                .read(cx)
                .selected()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    }

    /// Esc: leave the editor at once when nothing was changed, else ask first and start on Keep.
    /// (The Cancel button is a deliberate click and does not ask.)
    pub(super) fn quick_request_cancel(&mut self, cx: &mut Context<Self>) {
        let Some(now) = self.quick_current_input(cx) else {
            return;
        };
        let base = self.quick.editing.as_ref().and_then(|e| e.base.as_ref());
        if !edit_is_dirty(base, &now) {
            self.quick_cancel_edit(cx);
            return;
        }
        let me = cx.entity();
        cx.emit(AppRequest::Open(DialogKind::Confirm(discard_question(
            std::rc::Rc::new(move |_w, cx| {
                me.update(cx, |d, cx| d.quick_cancel_edit(cx));
            }),
        ))));
    }

    /// "Load stored version": the editor takes the fields of the stored command it just found
    /// changed, dropping what was typed.
    pub(super) fn quick_load_stored(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = self.quick.editing.as_mut() else {
            return;
        };
        let Some(base) = ed.base.clone() else {
            return;
        };
        ed.enter = base.enter;
        ed.err = None;
        ed.stored_changed = false;
        self.quick
            .name
            .update(cx, |f, cx| f.set_text(&base.name, cx));
        self.quick
            .text
            .update(cx, |f, cx| f.set_text(&base.text, cx));
        self.quick
            .description
            .update(cx, |f, cx| f.set_text(&base.description, cx));
        self.quick
            .folder_text
            .update(cx, |f, cx| f.set_text(&base.folder, cx));
        let bms = self.quick.bookmarks.clone();
        let scope_val = base.bookmark_id.clone().unwrap_or_default();
        self.quick.scope_select.update(cx, |s, cx| {
            s.set_options(scope_options(&bms, Some(scope_val.as_str())), cx);
            s.set_selected(Some(scope_val.as_str()), cx);
        });
        cx.notify();
    }

    pub(super) fn quick_save(&mut self, cx: &mut Context<Self>) {
        if self.quick.saving.is_running() {
            return;
        }
        let Some(ed) = self.quick.editing.as_ref() else {
            return;
        };
        let (id, enter, base) = (ed.id.clone(), ed.enter, ed.base.clone());
        let was_new = id.is_none();
        let scope = self
            .quick
            .scope_select
            .read(cx)
            .selected()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let input = QuickCommandInput {
            name: self.quick.name.read(cx).text().to_string(),
            text: self.quick.text.read(cx).text().to_string(),
            enter,
            description: self.quick.description.read(cx).text().to_string(),
            folder: self.quick.folder_text.read(cx).text().to_string(),
            bookmark_id: scope,
        };
        if let Err(e) = input.validated() {
            if let Some(ed) = self.quick.editing.as_mut() {
                ed.err = Some(e.to_string());
            }
            cx.notify();
            return;
        }
        if !self.quick.saving.begin() {
            return;
        }
        cx.notify();
        let edit_tok = self.quick.edit_checks.current();
        with_store(
            cx,
            move |svc| {
                let s = svc.store();
                let saved = match (&id, &base) {
                    (Some(id), Some(base)) => s.update_quick_command_if_unchanged(id, base, &input),
                    // Never an unconditional write over an existing command.
                    (Some(_), None) => {
                        return Err(SaveFailure::Other(
                            "This quick command was not loaded for editing. Cancel and open it again."
                                .to_string(),
                        ));
                    }
                    (None, _) => s.create_quick_command(&input),
                };
                saved.map_err(|e| match e {
                    StoreError::QuickCommand(QuickCommandError::ChangedMeanwhile(now)) => {
                        SaveFailure::Changed(now)
                    }
                    other => SaveFailure::Other(describe(&other)),
                })
            },
            move |this, r, cx| {
                this.quick.saving.finish();
                let same_edit = this.quick.edit_checks.is_current(edit_tok);
                let mut end_visit = false;
                match r {
                    Some(Ok(q)) => {
                        if same_edit {
                            this.quick.selected = Some(q.id.clone());
                            this.quick.editing = None;
                            this.quick.text.update(cx, |f, cx| f.clear(cx));
                            this.quick.msg = Some((true, "Saved.".into()));
                            end_visit = closes_after_save(this.quick.close_after_save, was_new);
                            this.quick.close_after_save = false;
                            #[cfg(feature = "test-hooks")]
                            eprintln!("E2E_EVENT quick_saved");
                        }
                        this.upsert_quick_command_meta(&q);
                        this.quick_reload(cx);
                        cx.emit(AppRequest::QuickCommandsChanged);
                        if end_visit {
                            this.close(cx);
                        }
                    }
                    Some(Err(SaveFailure::Changed(now))) => {
                        // Ask: the next Save replaces what is stored now with this version.
                        if same_edit && let Some(ed) = this.quick.editing.as_mut() {
                            ed.base = Some(*now);
                            ed.stored_changed = true;
                            ed.err = Some(CHANGED_ELSEWHERE.into());
                        } else {
                            this.toast(
                                crate::ui::toast::ToastLevel::Error,
                                String::from(
                                    "Could not save quick command: it was changed somewhere else.",
                                ),
                                cx,
                            );
                        }
                        this.quick_reload(cx);
                        cx.notify();
                    }
                    Some(Err(SaveFailure::Other(e))) => {
                        if same_edit && let Some(ed) = this.quick.editing.as_mut() {
                            // An unrelated refusal: the "changed elsewhere" question is over.
                            ed.stored_changed = false;
                            ed.err = Some(e);
                        } else {
                            this.toast(
                                crate::ui::toast::ToastLevel::Error,
                                format!("Could not save quick command: {e}"),
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    None => cx.notify(),
                }
            },
        );
    }

    fn quick_duplicate(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.quick_selected(cx).map(|q| q.id.clone()) else {
            return;
        };
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .duplicate_quick_command(&id)
                    .map_err(|e| describe(&e))
            },
            |this, r, cx| {
                match r {
                    Some(Ok(q)) => {
                        this.quick.selected = Some(q.id);
                        this.quick.msg = Some((true, "Duplicated.".into()));
                        cx.emit(AppRequest::QuickCommandsChanged);
                    }
                    Some(Err(e)) => this.quick.msg = Some((false, e)),
                    None => {}
                }
                this.quick_reload(cx);
                cx.emit(AppRequest::QuickCommandsChanged);
            },
        );
    }

    fn quick_move(&mut self, dir: Move, cx: &mut Context<Self>) {
        if !self.quick.search.read(cx).text().trim().is_empty() {
            return;
        }
        let Some(id) = self.quick_selected(cx).map(|q| q.id.clone()) else {
            return;
        };
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .move_quick_command(&id, dir)
                    .map_err(|e| describe(&e))
            },
            |this, r, cx| {
                match r {
                    Some(Ok(true)) => cx.emit(AppRequest::QuickCommandsChanged),
                    Some(Ok(false)) => {}
                    Some(Err(e)) => this.quick.msg = Some((false, e)),
                    None => {}
                }
                this.quick_reload(cx);
            },
        );
    }

    fn quick_ask_delete(&mut self, cx: &mut Context<Self>) {
        let Some(q) = self.quick_selected(cx) else {
            return;
        };
        let (id, name) = (q.id.clone(), display_text(&q.name, 60));
        let ids: Vec<String> = self
            .quick
            .list
            .iter()
            .flatten()
            .map(|q| q.id.clone())
            .collect();
        let me = cx.entity();
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Delete quick command".into(),
            message: format!(
                "Delete the quick command \"{name}\"? Any keyboard shortcut bound to it will also be removed."
            ),
            confirm_label: "Delete".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_w, cx| {
                let (id, ids) = (id.clone(), ids.clone());
                me.update(cx, |_d, cx| {
                    let next = selection_after_delete(&ids, &id);
                    let deleted_id = id.clone();
                    with_store(
                        cx,
                        move |svc| {
                            svc.store()
                                .delete_quick_command(&id)
                                .map_err(|e| describe(&e))
                        },
                        move |this, r, cx| {
                            match r {
                                Some(Ok(removed)) => {
                                    this.quick.selected = next;
                                    this.quick.msg = Some((true, "Deleted.".into()));
                                    if removed {
                                        this.unbind_deleted_quick_command(&deleted_id, cx);
                                        cx.emit(AppRequest::QuickCommandsChanged);
                                    }
                                }
                                Some(Err(e)) => this.quick.msg = Some((false, e)),
                                None => {}
                            }
                            this.quick_reload(cx);
                            cx.emit(AppRequest::QuickCommandsChanged);
                        },
                    );
                });
            }),
        })));
    }

    /// Keys on the list: Up / Down select, Alt+Up / Alt+Down move the command, Enter edits,
    /// Delete asks to delete. Returns whether the key was used.
    fn quick_list_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let m = ev.keystroke.modifiers;
        if m.control || m.platform || m.shift {
            return false;
        }
        let key = ev.keystroke.key.as_str();
        match (key, m.alt) {
            ("up", true) => self.quick_move(Move::Up, cx),
            ("down", true) => self.quick_move(Move::Down, cx),
            ("up", false) | ("down", false) => {
                self.quick_ensure_cache(cx);
                let Some(list) = self.quick.list.as_ref() else {
                    return true;
                };
                let visible = &self.quick.cache.filtered_indices;
                if visible.is_empty() {
                    return true;
                }
                let i = self
                    .quick
                    .selected
                    .as_deref()
                    .and_then(|s| {
                        visible
                            .iter()
                            .position(|&ix| list.get(ix).is_some_and(|q| q.id == s))
                    })
                    .unwrap_or(0);
                let j = if key == "up" {
                    i.saturating_sub(1)
                } else {
                    (i + 1).min(visible.len().saturating_sub(1))
                };
                self.quick.selected = visible
                    .get(j)
                    .and_then(|&ix| list.get(ix))
                    .map(|q| q.id.clone());
                scroll_to(&self.quick.scroll, j);
                cx.notify();
            }
            ("enter", false) => {
                if let Some(id) = self.quick_selected(cx).map(|q| q.id.clone()) {
                    self.quick_begin_edit(Some(id), window, cx);
                }
            }
            ("delete", false) => self.quick_ask_delete(cx),
            _ => return false,
        }
        true
    }

    pub(super) fn quick_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quick.editing.is_some() {
            if self.quick.folder_combo.read(cx).is_open() {
                self.quick.folder_combo.update(cx, |c, cx| c.close(cx));
                return true;
            }
            self.quick_request_cancel(cx);
            return true;
        }
        false
    }

    fn render_quick_rows(
        &self,
        range: std::ops::Range<usize>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(list) = self.quick.list.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(range.len());
        for vis_ix in range {
            let Some(&list_ix) = self.quick.cache.filtered_indices.get(vis_ix) else {
                continue;
            };
            let Some(q) = list.get(list_ix) else {
                continue;
            };
            let id = q.id.clone();
            let sel = self.quick.selected.as_deref() == Some(q.id.as_str());
            let var_count = self
                .quick
                .cache
                .placeholder_counts
                .get(list_ix)
                .copied()
                .unwrap_or(0);
            let sub = if !q.reviewed {
                "from an imported file: asks before its first run".to_string()
            } else if q.description.is_empty() {
                let var_note = if var_count == 0 {
                    String::new()
                } else {
                    format!(
                        ", {} variable{}",
                        var_count,
                        if var_count == 1 { "" } else { "s" }
                    )
                };
                format!(
                    "{} line{}{}{}",
                    q.lines(),
                    if q.lines() == 1 { "" } else { "s" },
                    var_note,
                    if q.enter { ", then Enter" } else { "" }
                )
            } else {
                display_text(&q.description, 80)
            };
            let chord = self
                .keymap
                .label(&Action::RunQuickCommand { id: q.id.clone() });
            let scope_badge = q.bookmark_id.as_deref().map(|bid| {
                self.quick
                    .cache
                    .bm_map
                    .get(bid)
                    .map(|t| format!("Host: {}", display_text(t, 28)))
                    .unwrap_or_else(|| "Host: missing".into())
            });

            let mut header_row = div().flex().flex_row().items_center().gap(px(6.0)).child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_size(px(T_BODY))
                    .child(display_text(&q.name, 60)),
            );
            if !q.folder.is_empty() {
                header_row = header_row.child(
                    div()
                        .flex_none()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(p.border))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                        .child(display_text(&q.folder, 24)),
                );
            }
            if let Some(badge) = scope_badge {
                header_row = header_row.child(
                    div()
                        .flex_none()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(p.border))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(if sel { p.selected_text } else { p.accent_fg }))
                        .child(badge),
                );
            }
            if let Some(ch) = chord {
                header_row = header_row.child(
                    div()
                        .flex_none()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                        .child(ch),
                );
            }

            let row = div()
                .id(gpui::ElementId::Name(format!("quick-{}", q.id).into()))
                .h_full()
                .flex()
                .flex_col()
                .justify_center()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.raised))
                .bg(hsla(if sel { p.selected } else { p.raised }))
                .text_color(hsla(if sel { p.selected_text } else { p.text }))
                .tab_index(0)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    this.quick.selected = Some(id.clone());
                    cx.notify();
                }))
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    if this.quick_list_key(ev, window, cx) {
                        cx.stop_propagation();
                    }
                }))
                .child(header_row)
                .child(
                    div()
                        .truncate()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(if sel {
                            p.selected_text
                        } else if q.reviewed {
                            p.text_dim
                        } else {
                            p.warn
                        }))
                        .child(sub),
                );
            out.push(
                div()
                    .h(px(QUICK_ROW_H))
                    .pb(px(1.0))
                    .pr(px(SCROLLBAR_GUTTER))
                    .child(focus_ring_edge(row, &p))
                    .into_any_element(),
            );
        }
        out
    }

    pub(super) fn render_quick_commands(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        if self.quick.list.is_none() {
            self.quick.list = Some(Vec::new());
            self.quick_reload(cx);
        }
        if self.quick.editing.is_some() {
            return self.render_quick_editor(p, cx);
        }
        self.quick_ensure_cache(cx);
        let n = self.quick.list.as_ref().map_or(0, Vec::len);
        let filtering = !self.quick.search.read(cx).text().trim().is_empty();
        let visible_len = self.quick.cache.filtered_indices.len();

        let rows: AnyElement = if n == 0 {
            div()
                .py(px(8.0))
                .text_size(px(T_BODY))
                .text_color(hsla(p.text_dim))
                .child("No quick commands yet. Add one, then run it from the Quick commands drawer, command palette, or a shortcut.")
                .into_any_element()
        } else if visible_len == 0 {
            div()
                .py(px(8.0))
                .text_size(px(T_BODY))
                .text_color(hsla(p.text_dim))
                .child("No quick commands match the filter.")
                .into_any_element()
        } else {
            let this = cx.entity();
            let pal = *p;
            div()
                .w_full()
                .h(px(quick_list_height(visible_len)))
                .child(virtual_list(
                    "quick-list",
                    visible_len,
                    &self.quick.scroll,
                    p,
                    move |range, _w, cx| {
                        this.update(cx, |d, cx| d.render_quick_rows(range, pal, cx))
                    },
                ))
                .into_any_element()
        };
        let has_sel = self.quick_selected(cx).is_some();
        let pos = self.quick.selected.as_deref().and_then(|s| {
            self.quick
                .list
                .as_ref()
                .and_then(|list| list.iter().position(|q| q.id == s))
        });
        let can_up = !filtering && has_sel && pos.is_some_and(|i| i > 0);
        let can_down = !filtering && has_sel && pos.is_some_and(|i| i + 1 < n);
        let buttons = div()
            .flex()
            .flex_wrap()
            .gap(px(8.0))
            .py(px(6.0))
            .child(button(
                "quick-add",
                "Add",
                ButtonKind::Primary,
                n < MAX_COMMANDS,
                p,
                cx.listener(|this, _e, window, cx| this.quick_begin_edit(None, window, cx)),
            ))
            .child(button(
                "quick-edit",
                "Edit",
                ButtonKind::Secondary,
                has_sel,
                p,
                cx.listener(|this, _e, window, cx| {
                    if let Some(id) = this.quick_selected(cx).map(|q| q.id.clone()) {
                        this.quick_begin_edit(Some(id), window, cx);
                    }
                }),
            ))
            .child(button(
                "quick-dup",
                "Duplicate",
                ButtonKind::Secondary,
                has_sel && n < MAX_COMMANDS,
                p,
                cx.listener(|this, _e, _w, cx| this.quick_duplicate(cx)),
            ))
            .child(button(
                "quick-up",
                "Move up",
                ButtonKind::Secondary,
                can_up,
                p,
                cx.listener(|this, _e, _w, cx| this.quick_move(Move::Up, cx)),
            ))
            .child(button(
                "quick-down",
                "Move down",
                ButtonKind::Secondary,
                can_down,
                p,
                cx.listener(|this, _e, _w, cx| this.quick_move(Move::Down, cx)),
            ))
            .child(button(
                "quick-delete",
                "Delete",
                ButtonKind::Danger,
                has_sel,
                p,
                cx.listener(|this, _e, _w, cx| this.quick_ask_delete(cx)),
            ));
        let mut c = div()
            .flex()
            .flex_col()
            .child(super::search::title_with_sync_caption(
                section_title("Quick commands", p),
                super::sync_tag::SyncedPage::QuickCommands,
                p,
            ))
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .pb(px(6.0))
                    .child("Saved text sent to the active terminal. Supports {{name}} and {{name=default}} variables. Run from the Quick commands drawer, command palette (Ctrl+Shift+P), or bind a key in Settings > Keybindings."),
            );
        if n > 0 {
            c = c.child(div().pb(px(6.0)).child(self.quick.search.clone()));
        }
        c = c.child(rows).child(buttons);
        if let Some((ok, m)) = &self.quick.msg {
            c = c.child(message(m.clone(), if *ok { p.ok } else { p.danger }));
        }
        c
    }

    /// The text of the command is typed in its own window (it can have many lines); the field
    /// behind it only holds the text between the two.
    fn quick_edit_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::text_edit::open_text_editor(
            crate::text_edit::TextEditSpec {
                title: "Quick command text".into(),
                hint: "The text to send to the terminal. Supports {{name}} and {{name=default}} (escape with {{{{ and }}}}). Stored as plain text and included in exports: do not put passwords in it.".into(),
                placeholder: "the text to send".into(),
                initial: self.quick.text.read(cx).text().to_string(),
                rows: 8,
                max_chars: MAX_TEXT_BYTES,
                parts: Vec::new(),
                validate: text_problem,
                preview: Some(text_notes),
            },
            |this: &mut SettingsDialog, text, cx| {
                this.quick.text.update(cx, |f, cx| f.set_text(&text, cx));
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn render_quick_editor(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let (enter, err, is_new, stored_changed) = match &self.quick.editing {
            Some(e) => (e.enter, e.err.clone(), e.id.is_none(), e.stored_changed),
            None => (false, None, true, false),
        };
        let raw_text = self.quick.text.read(cx).text().to_string();
        let has_break = nekoterm_store::quick_commands::has_line_break(&raw_text);
        let text_len = raw_text.len();
        let vars = parse_placeholders(&raw_text);
        let mut text_col = div().flex().flex_col().gap(px(2.0)).child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(T_BODY))
                        .child(text_summary(&raw_text)),
                )
                .child(button(
                    "quick-text-edit",
                    "Edit...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|this, _e, w, cx| this.quick_edit_text(w, cx)),
                )),
        );
        text_col = text_col.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(format!(
                    "{text_len} of {MAX_TEXT_BYTES} bytes. Stored as plain text and included in exports: do not put passwords in it."
                )),
        );
        if !vars.is_empty() {
            let var_names: Vec<String> = vars
                .iter()
                .map(|v| match &v.default {
                    Some(d) => format!(
                        "{} (default: {})",
                        display_text(&v.name, 24),
                        display_text(d, 20)
                    ),
                    None => display_text(&v.name, 24),
                })
                .collect();
            text_col = text_col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.accent_fg))
                    .child(format!("Variables: {}", var_names.join(", "))),
            );
        }
        if has_break {
            text_col = text_col.child(message(LINE_BREAK_WARNING, p.warn));
        }
        let mut c = div()
            .flex()
            .flex_col()
            .child(section_title(
                if is_new {
                    "New quick command"
                } else {
                    "Edit quick command"
                },
                p,
            ))
            .child(form_row("Name", None, self.quick.name.clone(), p))
            .child(form_row(
                "Text",
                Some("Supports {{name}} and {{name=default}} (escape with {{{{ and }}}})".into()),
                text_col,
                p,
            ))
            .child(form_row(
                "Enter",
                None,
                checkbox(
                    "quick-enter",
                    "Press Enter at the end",
                    enter,
                    true,
                    p,
                    cx.listener(|this, _e, _w, cx| {
                        if let Some(e) = this.quick.editing.as_mut() {
                            e.enter = !e.enter;
                        }
                        cx.notify();
                    }),
                ),
                p,
            ))
            .child(form_row(
                "Description",
                Some("Shown in the palette and searched".into()),
                self.quick.description.clone(),
                p,
            ))
            .child(form_row(
                "Folder",
                Some("Optional group in the Quick commands drawer".into()),
                self.quick.folder_combo.clone(),
                p,
            ))
            .child(form_row(
                "Scope",
                Some("Global or highlighted for one bookmark".into()),
                self.quick.scope_select.clone(),
                p,
            ));
        if let Some(e) = err {
            c = c.child(message(e, p.danger));
        }
        c.child(
            div()
                .flex()
                .gap(px(8.0))
                .py(px(8.0))
                .child(button(
                    "quick-save",
                    "Save",
                    ButtonKind::Primary,
                    !self.quick.saving.is_running(),
                    p,
                    cx.listener(|this, _e, _w, cx| this.quick_save(cx)),
                ))
                .child(button(
                    "quick-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|this, _e, _w, cx| this.quick_cancel_edit(cx)),
                ))
                .children(stored_changed.then(|| {
                    button(
                        "quick-load-stored",
                        "Load stored version",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|this, _e, _w, cx| this.quick_load_stored(cx)),
                    )
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn cmd(id: &str, name: &str, folder: &str, text: &str, bm: Option<&str>) -> QuickCommand {
        QuickCommand {
            id: id.into(),
            name: name.into(),
            text: text.into(),
            enter: false,
            description: String::new(),
            folder: folder.into(),
            bookmark_id: bm.map(str::to_string),
            sort_order: 0,
            reviewed: true,
        }
    }

    /// Scrub 2 F9: the way back from the discard question says what it does.
    #[test]
    fn the_discard_question_offers_keep_editing_not_cancel() {
        let mut spec = discard_question(std::rc::Rc::new(|_w, _cx| {}));
        assert_eq!(spec.cancel_text(), "Keep editing");
        spec.cancel_label = None;
        assert_eq!(spec.cancel_text(), "Cancel", "no label: the usual word");
        spec.cancel_label = Some("Keep editing");
        assert_eq!(spec.confirm_label, "Discard");
    }
    #[test]
    fn a_new_command_saved_from_the_drawers_new_button_ends_the_visit() {
        assert!(closes_after_save(true, true));
        assert!(
            !closes_after_save(true, false),
            "an edit of another command"
        );
        assert!(
            !closes_after_save(false, true),
            "Settings opened on its own"
        );
        assert!(!closes_after_save(false, false));
    }

    #[test]
    fn esc_asks_only_when_the_editor_holds_changes() {
        // A new command: an empty form is nothing to lose, any typed field is.
        let empty = QuickCommandInput::default();
        assert!(!edit_is_dirty(None, &empty));
        for changed in [
            QuickCommandInput {
                name: "n".into(),
                ..empty.clone()
            },
            QuickCommandInput {
                text: "ls\nls".into(),
                ..empty.clone()
            },
            QuickCommandInput {
                enter: true,
                ..empty.clone()
            },
            QuickCommandInput {
                bookmark_id: Some("b".into()),
                ..empty.clone()
            },
        ] {
            assert!(edit_is_dirty(None, &changed));
        }
        // A stored command: the fields as loaded are clean, one edit is dirty.
        let stored = QuickCommandInput::of(&cmd("a", "Name", "Dir", "echo hi", None));
        assert!(!edit_is_dirty(Some(&stored), &stored));
        let edited = QuickCommandInput {
            text: "echo hi there".into(),
            ..stored.clone()
        };
        assert!(edit_is_dirty(Some(&stored), &edited));
    }

    #[test]
    fn selection_moves_to_the_neighbour_after_a_delete() {
        let l = ids(&["a", "b", "c"]);
        assert_eq!(selection_after_delete(&l, "b").as_deref(), Some("c"));
        assert_eq!(selection_after_delete(&l, "c").as_deref(), Some("b"));
        assert_eq!(selection_after_delete(&l, "a").as_deref(), Some("b"));
        assert_eq!(selection_after_delete(&ids(&["a"]), "a"), None);
        assert_eq!(selection_after_delete(&l, "zzz"), None);
    }

    #[test]
    fn selection_survives_a_reload_or_falls_back_to_the_first() {
        let l = vec![cmd("a", "a", "", "x", None), cmd("b", "b", "", "x", None)];
        assert_eq!(selection_after_reload(Some("b"), &l).as_deref(), Some("b"));
        assert_eq!(
            selection_after_reload(Some("gone"), &l).as_deref(),
            Some("a")
        );
        assert_eq!(selection_after_reload(None, &l).as_deref(), Some("a"));
        assert_eq!(selection_after_reload(Some("a"), &[]), None);
    }

    #[test]
    fn the_line_break_warning_is_one_line() {
        assert!(!LINE_BREAK_WARNING.contains('\n'));
        assert!(LINE_BREAK_WARNING.contains("line break runs the line"));
    }

    #[test]
    fn filter_and_folder_extraction_match_name_folder_command_and_bookmark() {
        let list = vec![
            cmd("1", "Logs", "Ops", "journalctl -f", None),
            cmd(
                "2",
                "Restart",
                "Deploy",
                "systemctl restart web",
                Some("b1"),
            ),
            cmd("3", "Disk", "", "df -h", None),
        ];
        assert_eq!(unique_folders(&list), vec!["Deploy", "Ops"]);
        let mut bms = HashMap::new();
        bms.insert("b1".into(), "Prod Server".into());

        assert_eq!(filter_quick_commands(&list, &bms, "").len(), 3);
        assert_eq!(filter_quick_commands(&list, &bms, "ops")[0].id, "1");
        assert_eq!(filter_quick_commands(&list, &bms, "df -h")[0].id, "3");
        assert_eq!(filter_quick_commands(&list, &bms, "prod")[0].id, "2");
        assert!(filter_quick_commands(&list, &bms, "nonexistent").is_empty());
    }

    #[test]
    fn selection_for_visible_keeps_visible_or_falls_back_to_first_visible() {
        let a = cmd("1", "Logs", "Ops", "journalctl -f", None);
        let b = cmd("2", "Restart", "Deploy", "systemctl restart", None);
        let vis = vec![&b];
        assert_eq!(selection_for_visible(Some("1"), &vis).as_deref(), Some("2"));
        assert_eq!(selection_for_visible(Some("2"), &vis).as_deref(), Some("2"));
        assert_eq!(selection_for_visible(Some("1"), &[]), None);
        assert_eq!(
            selection_for_visible(Some("2"), &[&a, &b]).as_deref(),
            Some("2")
        );
    }

    #[test]
    fn quick_cache_caches_bm_map_placeholders_and_filters_with_invalidation() {
        let mut list = vec![
            cmd(
                "1",
                "Deploy",
                "Ops",
                "deploy {{env}} {{tag=latest}}",
                Some("b1"),
            ),
            cmd("2", "Status", "", "systemctl status web", None),
        ];
        let mut bms = vec![("b1".to_string(), "Prod Server".to_string())];
        let mut cache = QuickCache::default();

        // First sync populates bm_map, placeholder_counts, and filtered_indices.
        assert!(cache.sync(1, Some(&list), &bms, ""));
        assert_eq!(
            cache.bm_map.get("b1").map(String::as_str),
            Some("Prod Server")
        );
        assert_eq!(cache.placeholder_counts, vec![2, 0]);
        assert_eq!(cache.filtered_indices, vec![0, 1]);

        // Unchanged inputs hit cache without recomputing.
        assert!(!cache.sync(1, Some(&list), &bms, ""));

        // Search change invalidates filter and matches filter_quick_commands.
        assert!(cache.sync(1, Some(&list), &bms, "prod"));
        assert!(!cache.sync(1, Some(&list), &bms, "prod"));
        assert_eq!(cache.filtered_indices, vec![0]);

        // Bookmark rename invalidates bm_map and filter results.
        bms[0].1 = "Staging Server".into();
        assert!(cache.sync(2, Some(&list), &bms, "prod"));
        assert!(cache.filtered_indices.is_empty());
        assert!(cache.sync(2, Some(&list), &bms, "staging"));
        assert_eq!(cache.filtered_indices, vec![0]);

        // Command text edit updates cached placeholder count.
        list[1].text = "echo {{host}}".into();
        assert!(cache.sync(3, Some(&list), &bms, ""));
        assert_eq!(cache.placeholder_counts, vec![2, 1]);
        assert_eq!(cache.filtered_indices, vec![0, 1]);

        // Bounded list height caps at QUICK_LIST_MAX_H.
        assert_eq!(quick_list_height(0), 0.0);
        assert_eq!(quick_list_height(3), 3.0 * QUICK_ROW_H);
        assert_eq!(quick_list_height(50), QUICK_LIST_MAX_H);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn quick_selection_reconciles_on_search_and_reload_and_never_acts_on_filtered_out(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let q1 = store
            .create_quick_command(&QuickCommandInput {
                name: "Alpha".into(),
                text: "echo alpha".into(),
                enter: true,
                description: String::new(),
                folder: String::new(),
                bookmark_id: None,
            })
            .unwrap();
        let q2 = store
            .create_quick_command(&QuickCommandInput {
                name: "Beta".into(),
                text: "echo beta".into(),
                enter: true,
                description: String::new(),
                folder: String::new(),
                bookmark_id: None,
            })
            .unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc.clone()));

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::QuickCommands, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        dialog.update(cx, |d, cx| {
            d.quick_reload(cx);
        });
        cx.run_until_parked();

        dialog.read_with(cx, |d, app| {
            assert_eq!(d.quick.selected.as_deref(), Some(q1.id.as_str()));
            assert!(d.quick_selected(app).is_some());
        });

        // Filter to Beta: selection must reconcile to q2.
        dialog.update(cx, |d, cx| {
            d.quick.search.update(cx, |f, cx| f.insert_text("beta", cx));
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, app| {
            assert_eq!(d.quick.selected.as_deref(), Some(q2.id.as_str()));
            assert_eq!(
                d.quick_selected(app).map(|q| q.id.as_str()),
                Some(q2.id.as_str())
            );
        });

        // Filter to nothing: selection becomes None and quick_selected is None.
        dialog.update(cx, |d, cx| {
            d.quick
                .search
                .update(cx, |f, cx| f.insert_text("-nomatch", cx));
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, app| {
            assert_eq!(d.quick.selected, None);
            assert!(d.quick_selected(app).is_none());
        });

        // Even if selected was somehow stale (e.g. q1 while filter is "beta"), quick_selected rejects it.
        dialog.update(cx, |d, cx| {
            d.quick.search.update(cx, |f, cx| f.set_text("beta", cx));
            d.quick.selected = Some(q1.id.clone());
            assert!(d.quick_selected(cx).is_none());
            d.quick_duplicate(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            svc.store().list_quick_commands().unwrap().len(),
            2,
            "quick_duplicate must not act on filtered-out command"
        );

        // Reload while filter is "beta" must reconcile selection to q2, not q1.
        dialog.update(cx, |d, cx| {
            d.quick_reload(cx);
        });
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.quick.selected.as_deref(), Some(q2.id.as_str()));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn quick_list_refreshes_after_a_pull(cx: &mut gpui::TestAppContext) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .create_quick_command(&QuickCommandInput {
                name: "Alpha".into(),
                text: "echo alpha".into(),
                ..Default::default()
            })
            .unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc.clone()));
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::QuickCommands, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();
        dialog.update(cx, |d, cx| d.quick_reload(cx));
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.quick.list.as_ref().map(Vec::len), Some(1))
        });

        // A sync pull (or another window) adds one behind the open dialog.
        svc.store()
            .create_quick_command(&QuickCommandInput {
                name: "Pulled".into(),
                text: "echo pulled".into(),
                ..Default::default()
            })
            .unwrap();
        dialog.update(cx, |d, cx| d.quick_changed_elsewhere(cx));
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.quick.list.as_ref().map(Vec::len), Some(2))
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn a_stale_save_in_the_editor_asks_before_replacing(cx: &mut gpui::TestAppContext) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let q = store
            .create_quick_command(&QuickCommandInput {
                name: "Deploy".into(),
                text: "make deploy".into(),
                ..Default::default()
            })
            .unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc.clone()));
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::QuickCommands, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();
        dialog.update(cx, |d, cx| d.quick_reload(cx));
        cx.run_until_parked();
        dialog.update_in(cx, |d, window, cx| {
            d.quick_begin_edit(Some(q.id.clone()), window, cx)
        });
        // Another window saves newer text while the editor is open.
        svc.store()
            .update_quick_command(
                &q.id,
                &QuickCommandInput {
                    name: "Deploy".into(),
                    text: "make deploy-prod".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        dialog.update(cx, |d, cx| {
            d.quick
                .text
                .update(cx, |f, cx| f.set_text("make deploy-mine", cx));
            d.quick_save(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            svc.store().get_quick_command(&q.id).unwrap().text,
            "make deploy-prod",
            "the first save must not replace the newer text"
        );
        dialog.read_with(cx, |d, _| {
            let e = d.quick.editing.as_ref().expect("editor stays open");
            assert_eq!(e.err.as_deref(), Some(CHANGED_ELSEWHERE));
        });
        // Asked once; saving again replaces it knowingly.
        dialog.update(cx, |d, cx| d.quick_save(cx));
        cx.run_until_parked();
        assert_eq!(
            svc.store().get_quick_command(&q.id).unwrap().text,
            "make deploy-mine"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn load_stored_version_takes_the_stored_fields_after_a_conflict(cx: &mut gpui::TestAppContext) {
        use super::super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let q = store
            .create_quick_command(&QuickCommandInput {
                name: "Deploy".into(),
                text: "make deploy".into(),
                ..Default::default()
            })
            .unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc.clone()));
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::QuickCommands, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();
        dialog.update(cx, |d, cx| d.quick_reload(cx));
        cx.run_until_parked();
        dialog.update_in(cx, |d, window, cx| {
            d.quick_begin_edit(Some(q.id.clone()), window, cx)
        });
        svc.store()
            .update_quick_command(
                &q.id,
                &QuickCommandInput {
                    name: "Deploy".into(),
                    text: "make deploy-prod".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        dialog.update(cx, |d, cx| {
            d.quick
                .text
                .update(cx, |f, cx| f.set_text("make deploy-mine", cx));
            d.quick_save(cx);
        });
        cx.run_until_parked();
        dialog.update(cx, |d, cx| d.quick_load_stored(cx));
        dialog.read_with(cx, |d, app| {
            assert_eq!(d.quick.text.read(app).text(), "make deploy-prod");
            let e = d.quick.editing.as_ref().expect("editor stays open");
            assert!(e.err.is_none() && !e.stored_changed);
        });
        assert_eq!(
            svc.store().get_quick_command(&q.id).unwrap().text,
            "make deploy-prod"
        );
    }
}
