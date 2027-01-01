//! A list of short text items edited in its own small window: one item per row, with add, remove
//! and reorder. Settings rows that used to be a single typed line (shell arguments, blocked
//! command patterns, MCP server arguments) show a one-line summary and a button that opens this.
//!
//! The pure part ([`finish`], [`summary`], [`move_item`]) decides what is saved and what the row
//! shows; the dialog only draws it. What is stored does not change: the owner gets the same
//! `Vec<String>` it always stored.

use crate::app::AppRequest;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{T_BODY, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, message_slot};
use gpui::{
    App, AppContext, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, WeakEntity, Window,
    div, px,
};
use std::rc::Rc;

/// What a list may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListRules {
    pub max_items: usize,
    /// Longest item, in characters (in bytes when `bytes` is set).
    pub max_chars: usize,
    /// Count `max_chars` in bytes, as the stored form is limited.
    pub bytes: bool,
    /// Strip spaces around each item. Off for arguments, where a space may be part of the value.
    pub trim: bool,
}

/// The words a list is called by: "3 arguments".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Noun {
    pub one: &'static str,
    pub many: &'static str,
}

/// Shell and MCP server arguments.
pub const ARGUMENTS: Noun = Noun {
    one: "argument",
    many: "arguments",
};
/// Blocked command patterns.
pub const PATTERNS: Noun = Noun {
    one: "pattern",
    many: "patterns",
};

/// The rows to keep from what the window holds, or why it cannot be saved. A row with only spaces
/// is dropped (it is an unused row, not an empty argument).
#[cfg(test)]
pub fn finish(rows: &[String], rules: &ListRules) -> Result<Vec<String>, String> {
    finish_keeping(rows, rules, &[])
}

/// The stored entries that are blank (empty, or only spaces): saving the list again must not
/// change them, so [`finish_keeping`] keeps a blank row that matches one of them.
pub fn blank_entries(stored: &[String]) -> Vec<String> {
    stored
        .iter()
        .filter(|i| i.trim().is_empty())
        .cloned()
        .collect()
}

/// [`finish`], but a blank row that equals one of the `kept` entries (see [`blank_entries`]) is
/// kept, once per entry: the list was stored with it, and saving it again must not change it.
pub fn finish_keeping(
    rows: &[String],
    rules: &ListRules,
    kept: &[String],
) -> Result<Vec<String>, String> {
    let mut left: Vec<&String> = kept.iter().collect();
    let mut out = Vec::new();
    for raw in rows {
        let mut verbatim = false;
        if raw.trim().is_empty() {
            match left.iter().position(|k| *k == raw) {
                Some(i) => {
                    left.remove(i);
                    // Stored as it is: trimming it would change what the list holds.
                    verbatim = true;
                }
                _ => continue,
            }
        }
        let item = if rules.trim && !verbatim {
            raw.trim()
        } else {
            raw.as_str()
        };
        if item.chars().any(char::is_control) {
            return Err(
                "An entry cannot contain a line break, a tab or another control character.".into(),
            );
        }
        let len = if rules.bytes {
            item.len()
        } else {
            item.chars().count()
        };
        if len > rules.max_chars {
            return Err(format!(
                "An entry can be at most {} {}.",
                rules.max_chars,
                if rules.bytes { "bytes" } else { "characters" }
            ));
        }
        if out.len() >= rules.max_items {
            return Err(format!("At most {} entries are allowed.", rules.max_items));
        }
        out.push(item.to_string());
    }
    Ok(out)
}

/// One line for the Settings row: how many, and the first few, cut to `max_chars`.
pub fn summary(items: &[String], noun: Noun, max_chars: usize) -> String {
    if items.is_empty() {
        return "None".to_string();
    }
    let n = items.len();
    let head = format!("{n} {}", if n == 1 { noun.one } else { noun.many });
    let list = items
        .iter()
        .map(|i| display_text(i, 40))
        .collect::<Vec<_>>()
        .join(", ");
    let line = format!("{head}: {list}");
    if line.chars().count() <= max_chars {
        line
    } else {
        let keep = max_chars.saturating_sub(1);
        let mut cut: String = line.chars().take(keep).collect();
        while cut.ends_with(' ') || cut.ends_with(',') {
            cut.pop();
        }
        format!("{cut}\u{2026}")
    }
}

/// Move the item at `from` one place up (`delta < 0`) or down. Returns where it went, `None` when
/// it is already at that end.
pub fn move_item(items: &mut [String], from: usize, delta: isize) -> Option<usize> {
    let to = from.checked_add_signed(delta)?;
    if from >= items.len() || to >= items.len() {
        return None;
    }
    items.swap(from, to);
    Some(to)
}

/// What the window is opened with.
pub struct ListEditSpec {
    pub title: String,
    /// One line under the title saying what the entries are.
    pub hint: String,
    pub placeholder: String,
    pub add_label: String,
    pub items: Vec<String>,
    pub rules: ListRules,
    /// A line shown under the rows made from the entries as they are now (how a command line
    /// will look), if any.
    pub preview: Option<fn(&[String]) -> String>,
}

type Save = Rc<dyn Fn(Vec<String>, &mut App)>;
/// Ask the owner to close the window `id`; false when the owner is gone and could not.
type Close = Rc<dyn Fn(EntityId, &mut App) -> bool>;

pub struct ListEditDialog {
    spec: ListEditSpec,
    fields: Vec<Entity<TextField>>,
    subs: Vec<Subscription>,
    error: Option<String>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    /// What had the keyboard when the window opened (the button that opened it): the keyboard
    /// goes back there when the window closes.
    back: Option<FocusHandle>,
    window: gpui::AnyWindowHandle,
    /// The entries that were stored blank; saving keeps them.
    kept: Vec<String>,
    done: bool,
    save: Save,
    close: Close,
}

impl EventEmitter<AppRequest> for ListEditDialog {}

impl Focusable for ListEditDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Open the list window for the view `owner` is. `on_save` runs on the owner with the entries
/// when the person presses Save; Cancel and Esc change nothing.
pub fn open_list_editor<V: EventEmitter<AppRequest> + 'static>(
    spec: ListEditSpec,
    on_save: impl Fn(&mut V, Vec<String>, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let me: WeakEntity<V> = cx.entity().downgrade();
    let save: Save = {
        let me = me.clone();
        let on_save = Rc::new(on_save);
        Rc::new(move |items, app| {
            let on_save = on_save.clone();
            let _ = me.update(app, |v, cx| on_save(v, items, cx));
        })
    };
    let close: Close = Rc::new(move |id, app| {
        me.update(app, |_, cx| cx.emit(AppRequest::CloseDialogOf(id)))
            .is_ok()
    });
    let dlg = cx.new(|cx| ListEditDialog::new(spec, save, close, window, cx));
    let focus = dlg.read(cx).focus.clone();
    cx.emit(AppRequest::Open(crate::app::DialogKind::Custom {
        view: dlg.into(),
        focus,
    }));
}

impl ListEditDialog {
    fn new(
        spec: ListEditSpec,
        save: Save,
        close: Close,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let back = window.focused(cx);
        let mut d = ListEditDialog {
            spec,
            fields: Vec::new(),
            subs: Vec::new(),
            error: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            back,
            window: window.window_handle(),
            kept: Vec::new(),
            done: false,
            save,
            close,
        };
        let items = std::mem::take(&mut d.spec.items);
        d.kept = blank_entries(&items);
        // An empty list starts with one empty row to type into.
        let items = if items.is_empty() {
            vec![String::new()]
        } else {
            items
        };
        // The first row has the keyboard, as the first field of a confirm dialog does.
        d.rebuild(items, Some(0), window, cx);
        d
    }

    /// The text of every row now.
    fn rows(&self, cx: &App) -> Vec<String> {
        self.fields
            .iter()
            .map(|f| f.read(cx).text().to_string())
            .collect()
    }

    /// Replace the rows with `items` (new fields), putting the keyboard in row `focus`.
    fn rebuild(
        &mut self,
        items: Vec<String>,
        focus: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fields.clear();
        self.subs.clear();
        for (i, text) in items.iter().enumerate() {
            let placeholder = self.spec.placeholder.clone();
            let field = cx.new(|cx| {
                TextField::new(format!("list-edit-row-{i}"), cx)
                    .placeholder(placeholder)
                    .with_text(text)
            });
            self.subs.push(cx.subscribe_in(
                &field,
                window,
                move |this, _f, ev: &FieldEvent, window, cx| match ev {
                    FieldEvent::Changed => {
                        this.error = None;
                        cx.notify();
                    }
                    FieldEvent::Submit => this.enter_in(i, window, cx),
                    FieldEvent::Cancel => this.cancel(cx),
                },
            ));
            self.fields.push(field);
        }
        if let Some(i) = focus
            && let Some(f) = self.fields.get(i)
        {
            f.update(cx, |f, cx| {
                f.select_all(cx);
                f.focus(window);
            });
        }
        cx.notify();
    }

    /// Enter in a row: the next row, or a new row after the last one when it has text.
    fn enter_in(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i + 1 < self.fields.len() {
            if let Some(f) = self.fields.get(i + 1) {
                f.update(cx, |f, cx| {
                    f.select_all(cx);
                    f.focus(window);
                });
            }
        } else if !self.rows(cx)[i].trim().is_empty() {
            self.add(window, cx);
        } else {
            self.submit(cx);
        }
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut rows = self.rows(cx);
        if rows.len() >= self.spec.rules.max_items {
            return;
        }
        rows.push(String::new());
        let last = rows.len() - 1;
        self.error = None;
        self.rebuild(rows, Some(last), window, cx);
        self.scroll.scroll_to_bottom();
    }

    fn remove(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut rows = self.rows(cx);
        if i < rows.len() {
            rows.remove(i);
        }
        let focus = (!rows.is_empty()).then(|| i.min(rows.len() - 1));
        self.error = None;
        self.rebuild(rows, focus, window, cx);
    }

    fn shift(&mut self, i: usize, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let mut rows = self.rows(cx);
        if let Some(to) = move_item(&mut rows, i, delta) {
            self.rebuild(rows, Some(to), window, cx);
        }
    }

    /// Put the keyboard back where it was, once the close has been handled.
    fn give_back(&self, cx: &mut Context<Self>) {
        if let Some(h) = self.back.clone() {
            let win = self.window;
            // A little later, so the key-up of an Enter that saved the window does not click the
            // button it comes back to (a key-up on a focused button is a click).
            cx.defer(move |cx| {
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let _ = cx.update(|cx| win.update(cx, |_, window, _| window.focus(&h)));
                })
                .detach();
            });
        }
    }

    /// Close the window. When the owner cannot (it is gone), ask for the top window to close, so
    /// this one can always be dismissed. Done is set once a close was asked for.
    fn close_now(&mut self, cx: &mut Context<Self>) {
        if !(self.close)(cx.entity_id(), cx) {
            cx.emit(AppRequest::CloseDialog);
        }
        self.done = true;
        self.give_back(cx);
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.done {
            return;
        }
        self.close_now(cx);
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.done {
            return;
        }
        match finish_keeping(&self.rows(cx), &self.spec.rules, &self.kept) {
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
            Ok(items) => {
                self.close_now(cx);
                (self.save)(items, cx);
            }
        }
    }
}

impl Render for ListEditDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in &self.fields {
            f.update(cx, |f, _| f.set_palette(p));
        }
        let n = self.fields.len();
        let mut list = scroll_container("list-edit-rows", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .max_h(px(300.0))
            .vbox()
            .gap(px(6.0));
        for (i, field) in self.fields.iter().enumerate() {
            list = list.child(
                div()
                    .flex_none()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(div().flex_1().min_w(px(0.0)).child(field.clone()))
                    .child(
                        Btn::ghost(("list-edit-up", i), "Up", &p)
                            .enabled(i > 0)
                            .on(cx.listener(move |this, _e, w, cx| this.shift(i, -1, w, cx))),
                    )
                    .child(
                        Btn::ghost(("list-edit-down", i), "Down", &p)
                            .enabled(i + 1 < n)
                            .on(cx.listener(move |this, _e, w, cx| this.shift(i, 1, w, cx))),
                    )
                    .child(
                        Btn::secondary(("list-edit-remove", i), "Remove", &p)
                            .on(cx.listener(move |this, _e, w, cx| this.remove(i, w, cx))),
                    ),
            );
        }
        let mut body = div().vbox().flex_1().min_h_0().gap(px(8.0)).child(
            div()
                .flex_none()
                .text_size(px(T_BODY))
                .text_color(hsla(p.text_dim))
                .child(self.spec.hint.clone()),
        );
        if n == 0 {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("The list is empty."),
            );
        }
        body = body.child(list).child(
            div().flex_none().hbox().child(
                Btn::secondary("list-edit-add", self.spec.add_label.clone(), &p)
                    .enabled(n < self.spec.rules.max_items)
                    .on(cx.listener(|this, _e, w, cx| this.add(w, cx))),
            ),
        );
        if let Some(make) = self.spec.preview {
            let shown =
                finish_keeping(&self.rows(cx), &self.spec.rules, &self.kept).unwrap_or_default();
            body = body.child(
                div()
                    .flex_none()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(display_text(&make(&shown), 200)),
            );
        }
        body = body.child(message_slot(
            self.error.as_ref().map(|e| (e.clone().into(), p.danger)),
            1,
        ));
        let footer = dialog_footer()
            .child(
                Btn::secondary("list-edit-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel(cx))),
            )
            .child(
                Btn::primary("list-edit-save", "Save", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.submit(cx))),
            )
            .into_any_element();
        dialog_root(
            "list-edit-dialog",
            &self.focus,
            cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    this.cancel(cx);
                    cx.stop_propagation();
                }
            }),
        )
        .child(modal_frame(
            &p,
            window,
            self.spec.title.clone(),
            520.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_ui::{join_shell_args_for, split_shell_args_for};

    const ARGS: ListRules = ListRules {
        max_items: 128,
        max_chars: 4096,
        bytes: false,
        trim: false,
    };
    const PATS: ListRules = ListRules {
        max_items: 64,
        max_chars: 200,
        bytes: false,
        trim: true,
    };

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn unused_rows_are_dropped_and_order_is_kept() {
        let got = finish(&v(&["-NoLogo", "", "   ", "-NoProfile"]), &ARGS).unwrap();
        assert_eq!(got, v(&["-NoLogo", "-NoProfile"]));
    }

    #[test]
    fn arguments_keep_their_spaces_and_patterns_do_not() {
        assert_eq!(
            finish(&v(&[" two words "]), &ARGS).unwrap(),
            v(&[" two words "])
        );
        assert_eq!(finish(&v(&[" dropdb "]), &PATS).unwrap(), v(&["dropdb"]));
    }

    #[test]
    fn a_comma_is_part_of_an_entry() {
        // The old one-line field split on commas, so this pattern could not be entered.
        assert_eq!(
            finish(&v(&["psql -c 'a,b'"]), &PATS).unwrap(),
            v(&["psql -c 'a,b'"])
        );
    }

    #[test]
    fn limits_and_control_characters_are_refused_with_a_reason() {
        assert!(
            finish(&v(&["a\nb"]), &PATS)
                .unwrap_err()
                .contains("control")
        );
        assert!(
            finish(&v(&[&"x".repeat(201)]), &PATS)
                .unwrap_err()
                .contains("200")
        );
        let many: Vec<String> = (0..65).map(|i| format!("p{i}")).collect();
        assert!(finish(&many, &PATS).unwrap_err().contains("64"));
        let exactly: Vec<String> = (0..64).map(|i| format!("p{i}")).collect();
        assert_eq!(finish(&exactly, &PATS).unwrap().len(), 64);
    }

    #[test]
    fn the_summary_is_one_short_line() {
        assert_eq!(summary(&[], ARGUMENTS, 60), "None");
        assert_eq!(
            summary(&v(&["-NoLogo"]), ARGUMENTS, 60),
            "1 argument: -NoLogo"
        );
        assert_eq!(
            summary(&v(&["-NoLogo", "-NoProfile"]), ARGUMENTS, 60),
            "2 arguments: -NoLogo, -NoProfile"
        );
        let long: Vec<String> = (0..30).map(|i| format!("--option-number-{i}")).collect();
        let s = summary(&long, ARGUMENTS, 60);
        assert!(s.chars().count() <= 60, "{s}");
        assert!(s.ends_with('\u{2026}'), "{s}");
        assert!(s.starts_with("30 arguments: --option-number-0"), "{s}");
    }

    #[test]
    fn the_summary_hides_control_characters_of_a_stored_value() {
        let s = summary(&v(&["a\u{1b}[31m\nb"]), ARGUMENTS, 60);
        assert!(!s.contains('\u{1b}') && !s.contains('\n'), "{s:?}");
    }

    #[test]
    fn items_move_up_and_down_and_stop_at_the_ends() {
        let mut items = v(&["a", "b", "c"]);
        assert_eq!(move_item(&mut items, 1, -1), Some(0));
        assert_eq!(items, v(&["b", "a", "c"]));
        assert_eq!(move_item(&mut items, 0, -1), None);
        assert_eq!(move_item(&mut items, 2, 1), None);
        assert_eq!(move_item(&mut items, 0, 1), Some(1));
        assert_eq!(items, v(&["a", "b", "c"]));
        assert_eq!(move_item(&mut items, 9, 1), None);
    }

    /// The window edits a list; the command-line text some places still show is made from it with
    /// `join_shell_args_for` and must split back to the same list on either system.
    #[test]
    fn a_list_survives_the_stored_command_line_text_on_both_systems() {
        let cases = [
            v(&["-NoLogo", "-File", r"C:\tools\start.ps1"]),
            v(&["-File", r"C:\Program Files\x y\a.ps1"]),
            v(&[r"\\server\share\run.cmd", "/c", "echo hi"]),
            v(&[r#"say "hi""#, r"ends with slash\"]),
            v(&["plain", "it's", "a b"]),
        ];
        for windows in [true, false] {
            for items in &cases {
                let text = join_shell_args_for(items, windows);
                let back = split_shell_args_for(&text, windows).unwrap();
                assert_eq!(&back, items, "windows={windows}: {text}");
            }
        }
    }

    #[test]
    fn a_windows_path_is_one_entry_and_keeps_its_backslashes() {
        let items = v(&["-File", r"C:\x\y.ps1"]);
        assert_eq!(join_shell_args_for(&items, true), r"-File C:\x\y.ps1");
        let got = finish(&items, &ARGS).unwrap();
        assert_eq!(got, items);
    }

    #[test]
    fn an_entry_stored_empty_stays_and_a_new_blank_row_is_dropped() {
        // Stored with one empty argument: the window shows it, and saving keeps it.
        let rows = v(&["-a", "", "-b", ""]);
        assert_eq!(
            finish_keeping(&rows, &ARGS, &v(&[""])).unwrap(),
            v(&["-a", "", "-b"])
        );
        // Nothing stored empty: every blank row is dropped.
        assert_eq!(finish_keeping(&rows, &ARGS, &[]).unwrap(), v(&["-a", "-b"]));
        // Spaces only are never kept.
        assert_eq!(
            finish_keeping(&v(&["  "]), &ARGS, &v(&[""])).unwrap(),
            v(&[])
        );
    }

    #[test]
    fn an_argument_of_only_spaces_survives_opening_and_saving_the_window() {
        // Stored: one argument that is a single space. The window shows it; Save returns it.
        let stored = v(&["-a", " ", "-b"]);
        let kept = blank_entries(&stored);
        assert_eq!(finish_keeping(&stored, &ARGS, &kept).unwrap(), stored);
        // A row typed in the window that was not stored is still dropped.
        let typed = v(&["-a", " ", "-b", "   "]);
        assert_eq!(
            finish_keeping(&typed, &ARGS, &kept).unwrap(),
            v(&["-a", " ", "-b"])
        );
        // Two stored blanks of different widths are each kept once, in place.
        let two = v(&[" ", "", "  "]);
        let kept = blank_entries(&two);
        assert_eq!(finish_keeping(&two, &ARGS, &kept).unwrap(), two);
    }

    #[test]
    fn a_stored_blank_entry_is_kept_as_it_is_even_where_entries_are_trimmed() {
        let stored = v(&["a", "  ", "b"]);
        let kept = blank_entries(&stored);
        assert_eq!(finish_keeping(&stored, &PATS, &kept).unwrap(), stored);
    }

    #[test]
    fn the_limit_can_be_counted_in_bytes() {
        let mcp = crate::settings_ui::MCP_ARGS_RULES;
        // 600 two-byte characters: 600 characters but 1200 bytes.
        let wide = "\u{e9}".repeat(600);
        assert!(
            finish(&v(&[&wide]), &mcp)
                .unwrap_err()
                .contains("1024 bytes")
        );
        assert!(finish(&v(&[&wide]), &ARGS).is_ok());
        let fits = "\u{e9}".repeat(512);
        assert!(finish(&v(&[&fits]), &mcp).is_ok());
    }

    /// The MCP window refuses what `McpServerConfig::validate` refuses, and nothing else.
    #[test]
    fn the_mcp_rules_match_the_servers_own_validation() {
        let mcp = crate::settings_ui::MCP_ARGS_RULES;
        let cfg = |args: Vec<String>| nekoterm_core::mcp::McpServerConfig {
            id: "x".into(),
            name: "x".into(),
            transport: nekoterm_core::mcp::McpTransportKind::Stdio,
            command: "npx".into(),
            args,
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: false,
            confirmed: false,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let cases: Vec<Vec<String>> = vec![
            vec!["a".repeat(1024)],
            vec!["a".repeat(1025)],
            vec!["\u{e9}".repeat(512)],
            vec!["\u{e9}".repeat(513)],
            (0..64).map(|i| format!("a{i}")).collect(),
            (0..65).map(|i| format!("a{i}")).collect(),
        ];
        for args in cases {
            let window_ok = finish(&args, &mcp).is_ok();
            let core_ok = cfg(args.clone()).validate().is_ok();
            assert_eq!(window_ok, core_ok, "{} entries", args.len());
        }
    }
}
