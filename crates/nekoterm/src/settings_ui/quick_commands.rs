//! The "Quick commands" section of Settings: the list (add, edit, duplicate, delete with a
//! question, reorder with buttons or Alt+Up / Alt+Down) and the editor.
//!
//! The list is read from the store when the section opens and after every change, never kept as
//! the truth: each action goes to the store and the list is read again. The text of a command is
//! shown only in the editor (monospace, several lines), never in the list, a toast or an error.
//! An error names a limit, not the content (`QuickCommandError` carries no text).

use super::SettingsDialog;
use crate::app::{AppRequest, ConfirmSpec, DialogKind, with_store};
use crate::ui::display::display_text;
use crate::ui::palette::{Palette, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{
    ButtonKind, button, checkbox, focus_ring_edge, form_row, message, section_title,
};
use gpui::{
    AppContext, Context, Div, Entity, InteractiveElement, KeyDownEvent, ParentElement,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nekoterm_store::quick_commands::{
    MAX_COMMANDS, MAX_DESCRIPTION_CHARS, MAX_NAME_CHARS, MAX_TEXT_BYTES, Move,
};
use nekoterm_store::{Error as StoreError, QuickCommand, QuickCommandInput};

/// The one line shown whenever the text has a line break.
pub const LINE_BREAK_WARNING: &str = "Each line break runs the line.";

/// What the editor is editing.
pub struct Editing {
    /// `None`: a new command.
    pub id: Option<String>,
    pub enter: bool,
    /// The last save was refused: why (a limit, never the text).
    pub err: Option<String>,
}

pub struct QuickUi {
    /// `None` while the first read is running.
    pub list: Option<Vec<QuickCommand>>,
    pub selected: Option<String>,
    pub editing: Option<Editing>,
    pub name: Entity<TextField>,
    pub text: Entity<TextField>,
    pub description: Entity<TextField>,
    pub msg: Option<(bool, String)>,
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

/// The selection after the list was read again: kept when it still exists, else the first.
pub fn selection_after_reload(cur: Option<&str>, list: &[QuickCommand]) -> Option<String> {
    cur.filter(|c| list.iter().any(|q| q.id == *c))
        .map(str::to_string)
        .or_else(|| list.first().map(|q| q.id.clone()))
}

impl QuickUi {
    pub fn new(cx: &mut Context<SettingsDialog>) -> QuickUi {
        let name = cx.new(|cx| {
            TextField::new("quick-name", cx)
                .placeholder("a short name")
                .with_max_chars(MAX_NAME_CHARS)
        });
        let text = cx.new(|cx| {
            TextField::new("quick-text", cx)
                .multiline(6)
                .placeholder("the text to send")
        });
        let description = cx.new(|cx| {
            TextField::new("quick-desc", cx)
                .placeholder("optional")
                .with_max_chars(MAX_DESCRIPTION_CHARS)
        });
        let mut subs = Vec::new();
        for f in [&name, &description] {
            subs.push(cx.subscribe(
                f,
                |this: &mut SettingsDialog, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Submit => this.quick_save(cx),
                    FieldEvent::Cancel => this.quick_cancel_edit(cx),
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
                FieldEvent::Cancel => this.quick_cancel_edit(cx),
                FieldEvent::Changed => {
                    if let Some(e) = this.quick.editing.as_mut() {
                        e.err = None;
                    }
                    cx.notify();
                }
                FieldEvent::Submit => {}
            },
        ));
        QuickUi {
            list: None,
            selected: None,
            editing: None,
            name,
            text,
            description,
            msg: None,
            saving: Default::default(),
            edit_checks: Default::default(),
            reload_checks: Default::default(),
            _subs: subs,
        }
    }

    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
        for f in [&self.name, &self.text, &self.description] {
            f.update(cx, |f, _| f.set_palette(p));
        }
    }
}

impl SettingsDialog {
    /// Read the list again (also the first time the section is shown).
    pub(super) fn quick_reload(&mut self, cx: &mut Context<Self>) {
        let token = self.quick.reload_checks.next();
        with_store(
            cx,
            |svc| svc.store().list_quick_commands().map_err(|e| describe(&e)),
            move |this, r, cx| {
                if !this.quick.reload_checks.is_current(token) {
                    return;
                }
                match r {
                    Some(Ok(list)) => {
                        this.quick.selected =
                            selection_after_reload(this.quick.selected.as_deref(), &list);
                        this.quick.list = Some(list);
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

    fn quick_selected(&self) -> Option<&QuickCommand> {
        let id = self.quick.selected.as_deref()?;
        self.quick.list.as_ref()?.iter().find(|q| q.id == id)
    }

    fn quick_begin_edit(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name, text, desc, enter) = match id
            .as_deref()
            .and_then(|i| self.quick.list.as_ref()?.iter().find(|q| q.id == i))
        {
            Some(q) => (
                q.name.clone(),
                q.text.clone(),
                q.description.clone(),
                q.enter,
            ),
            None => (String::new(), String::new(), String::new(), false),
        };
        self.quick.name.update(cx, |f, cx| f.set_text(&name, cx));
        self.quick.text.update(cx, |f, cx| f.set_text(&text, cx));
        self.quick
            .description
            .update(cx, |f, cx| f.set_text(&desc, cx));
        self.quick.edit_checks.next();
        self.quick.editing = Some(Editing {
            id,
            enter,
            err: None,
        });
        self.quick.msg = None;
        self.quick.name.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    pub(super) fn quick_cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.quick.editing.take().is_some() {
            self.quick.edit_checks.next();
            // The text left the fields too: nothing of it stays behind in a hidden widget.
            self.quick.text.update(cx, |f, cx| f.clear(cx));
            cx.notify();
        }
    }

    pub(super) fn quick_save(&mut self, cx: &mut Context<Self>) {
        if self.quick.saving.is_running() {
            return;
        }
        let Some(ed) = self.quick.editing.as_ref() else {
            return;
        };
        let (id, enter) = (ed.id.clone(), ed.enter);
        let input = QuickCommandInput {
            name: self.quick.name.read(cx).text().to_string(),
            text: self.quick.text.read(cx).text().to_string(),
            enter,
            description: self.quick.description.read(cx).text().to_string(),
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
                match &id {
                    Some(id) => s.update_quick_command(id, &input),
                    None => s.create_quick_command(&input),
                }
                .map_err(|e| describe(&e))
            },
            move |this, r, cx| {
                this.quick.saving.finish();
                let same_edit = this.quick.edit_checks.is_current(edit_tok);
                match r {
                    Some(Ok(q)) => {
                        if same_edit {
                            this.quick.selected = Some(q.id.clone());
                            this.quick.editing = None;
                            this.quick.text.update(cx, |f, cx| f.clear(cx));
                            this.quick.msg = Some((true, "Saved.".into()));
                        }
                        this.quick_reload(cx);
                        cx.emit(AppRequest::QuickCommandsChanged);
                    }
                    Some(Err(e)) => {
                        if same_edit && let Some(ed) = this.quick.editing.as_mut() {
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
        let Some(id) = self.quick.selected.clone() else {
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
        let Some(id) = self.quick.selected.clone() else {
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
                if let Some(Err(e)) = r {
                    this.quick.msg = Some((false, e));
                }
                this.quick_reload(cx);
            },
        );
    }

    fn quick_ask_delete(&mut self, cx: &mut Context<Self>) {
        let Some(q) = self.quick_selected() else {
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
                "Delete the quick command \"{name}\"? A shortcut that runs it stops working (it says the command no longer exists)."
            ),
            confirm_label: "Delete".into(),
            danger: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            then: std::rc::Rc::new(move |_w, cx| {
                let (id, ids) = (id.clone(), ids.clone());
                me.update(cx, |_d, cx| {
                    let next = selection_after_delete(&ids, &id);
                    with_store(
                        cx,
                        move |svc| {
                            svc.store()
                                .delete_quick_command(&id)
                                .map_err(|e| describe(&e))
                        },
                        move |this, r, cx| {
                            match r {
                                Some(Ok(_)) => {
                                    this.quick.selected = next;
                                    this.quick.msg = Some((true, "Deleted.".into()));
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
                let Some(list) = self.quick.list.as_ref() else {
                    return true;
                };
                let i = self
                    .quick
                    .selected
                    .as_deref()
                    .and_then(|s| list.iter().position(|q| q.id == s))
                    .unwrap_or(0);
                let j = if key == "up" {
                    i.saturating_sub(1)
                } else {
                    (i + 1).min(list.len().saturating_sub(1))
                };
                self.quick.selected = list.get(j).map(|q| q.id.clone());
                cx.notify();
            }
            ("enter", false) => {
                if let Some(id) = self.quick.selected.clone() {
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
            self.quick_cancel_edit(cx);
            return true;
        }
        false
    }

    pub(super) fn render_quick_commands(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        if self.quick.list.is_none() {
            self.quick.list = Some(Vec::new());
            self.quick_reload(cx);
        }
        if self.quick.editing.is_some() {
            return self.render_quick_editor(p, cx);
        }
        let list = self.quick.list.clone().unwrap_or_default();
        let mut rows = div().flex().flex_col().gap(px(1.0));
        if list.is_empty() {
            rows = rows.child(
                div()
                    .py(px(8.0))
                    .text_size(px(13.0))
                    .text_color(hsla(p.text_dim))
                    .child("No quick commands yet. Add one, then run it from the command palette (Run quick command)."),
            );
        }
        for q in &list {
            let id = q.id.clone();
            let sel = self.quick.selected.as_deref() == Some(q.id.as_str());
            let sub = if !q.reviewed {
                "from an imported file: asks before its first run".to_string()
            } else if q.description.is_empty() {
                format!(
                    "{} line{}{}",
                    q.lines(),
                    if q.lines() == 1 { "" } else { "s" },
                    if q.enter { ", then Enter" } else { "" }
                )
            } else {
                display_text(&q.description, 80)
            };
            let row = div()
                .id(gpui::ElementId::Name(format!("quick-{}", q.id).into()))
                .flex()
                .flex_col()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(3.0))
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
                .child(div().text_size(px(13.0)).child(display_text(&q.name, 80)))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(hsla(if sel {
                            p.selected_text
                        } else if q.reviewed {
                            p.text_dim
                        } else {
                            p.warn
                        }))
                        .child(sub),
                );
            rows = rows.child(focus_ring_edge(row, p));
        }
        let has_sel = self.quick_selected().is_some();
        let n = list.len();
        let pos = self
            .quick
            .selected
            .as_deref()
            .and_then(|s| list.iter().position(|q| q.id == s));
        let can_up = has_sel && pos.is_some_and(|i| i > 0);
        let can_down = has_sel && pos.is_some_and(|i| i + 1 < n);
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
                    if let Some(id) = this.quick.selected.clone() {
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
            .child(section_title("Quick commands", p))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .pb(px(6.0))
                    .child("Saved text that is sent to the active terminal like a paste. Run one from the command palette (Ctrl+Shift+P, \"Run quick command\"). A command that came from an imported file asks before its first run. Up / Down select, Alt+Up / Alt+Down move, Enter edits, Delete deletes."),
            )
            .child(rows)
            .child(buttons);
        if let Some((ok, m)) = &self.quick.msg {
            c = c.child(message(m.clone(), if *ok { p.ok } else { p.danger }));
        }
        c
    }

    fn render_quick_editor(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let (enter, err, is_new) = match &self.quick.editing {
            Some(e) => (e.enter, e.err.clone(), e.id.is_none()),
            None => (false, None, true),
        };
        let has_break =
            nekoterm_store::quick_commands::has_line_break(self.quick.text.read(cx).text());
        let text_len = self.quick.text.read(cx).text().len();
        // The terminal's own font (the best installed monospace font for the default setting):
        // the generic name "monospace" is not resolved by the text system on its own.
        let family = crate::appearance::font_for_setting(&self.s.font_family, &self.fonts).family;
        self.quick
            .text
            .update(cx, |f, cx| f.set_family(Some(family), cx));
        let mut text_col = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(self.quick.text.clone());
        text_col = text_col.child(
            div()
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child(format!(
                    "{text_len} of {MAX_TEXT_BYTES} bytes. Stored as plain text and included in exports: do not put passwords in it."
                )),
        );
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
                Some("Sent as typed, no placeholders".into()),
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
                )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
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
        let q = |id: &str| QuickCommand {
            id: id.into(),
            name: id.into(),
            text: "x".into(),
            enter: false,
            description: String::new(),
            sort_order: 0,
            reviewed: true,
        };
        let l = vec![q("a"), q("b")];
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
}
