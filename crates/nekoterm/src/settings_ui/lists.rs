//! Settings rows that hold a list of short items (shell arguments, blocked command patterns):
//! the row shows a one-line summary and an Edit button that opens the list in its own window
//! (`crate::list_edit`). What is stored is the same list as before.

use super::SettingsDialog;
use crate::list_edit::{self, ARGUMENTS, ListEditSpec, ListRules, PATTERNS};
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::T_SMALL;
use crate::ui::widgets::Btn;
use gpui::{Context, Div, ParentElement, Styled, div, px};

/// What the shell arguments may hold.
pub const ARGS_RULES: ListRules = ListRules {
    max_items: 128,
    max_chars: 4096,
    bytes: false,
    trim: false,
};

/// What the arguments of an MCP server may hold: what `McpServerConfig::validate` accepts (64
/// arguments of at most 1024 bytes, not characters).
pub const MCP_ARGS_RULES: ListRules = ListRules {
    max_items: 64,
    max_chars: 1024,
    bytes: true,
    trim: false,
};

/// What the blocked command patterns may hold (the limits `prod_shield` applies when reading).
pub const PATTERN_RULES: ListRules = ListRules {
    max_items: crate::prod_shield::MAX_CUSTOM_RULES,
    max_chars: crate::prod_shield::MAX_CUSTOM_RULE_CHARS,
    bytes: false,
    trim: true,
};

/// The widest a summary may be before it is cut (the row is narrow).
pub(crate) const SUMMARY_CHARS: usize = 56;

pub(crate) fn args_preview(items: &[String]) -> String {
    format!("Passed as: {}", super::join_shell_args(items))
}

/// The summary line and the Edit button of a list row.
pub(crate) fn list_control(
    id: &'static str,
    summary: String,
    p: &Palette,
    on_edit: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> Div {
    div()
        .hbox_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(summary),
        )
        .child(Btn::secondary(id, "Edit...", p).on(on_edit))
}

/// The one line a one-value text row shows: the value, or what an empty one means.
pub(crate) fn value_summary(value: &str, when_empty: &str) -> String {
    let v = value.trim();
    if v.is_empty() {
        when_empty.to_string()
    } else {
        crate::ui::display::display_text(v, SUMMARY_CHARS)
    }
}

/// A one-line value and a "Change..." button that opens it in its own window.
pub(crate) fn value_control(
    id: &'static str,
    summary: String,
    p: &Palette,
    on_change: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> Div {
    div()
        .hbox_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(summary),
        )
        .child(Btn::secondary(id, "Change...", p).on(on_change))
}

impl SettingsDialog {
    pub(super) fn shell_args_control(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let s = list_edit::summary(&self.s.default_shell_args, ARGUMENTS, SUMMARY_CHARS);
        list_control(
            "shell-args-edit",
            s,
            p,
            cx.listener(|this, _e, w, cx| this.edit_shell_args(w, cx)),
        )
    }

    pub(super) fn prod_rules_control(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let s = list_edit::summary(
            &crate::prod_shield::custom_rules(&self.s),
            PATTERNS,
            SUMMARY_CHARS,
        );
        list_control(
            "prod-rules-edit",
            s,
            p,
            cx.listener(|this, _e, w, cx| this.edit_prod_rules(w, cx)),
        )
    }

    fn edit_shell_args(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        list_edit::open_list_editor(
            ListEditSpec {
                title: "Shell arguments".into(),
                hint:
                    "One argument per row, passed to the shell in this order when a new tab starts."
                        .into(),
                placeholder: "an argument, for example -NoLogo".into(),
                add_label: "Add an argument".into(),
                items: self.s.default_shell_args.clone(),
                rules: ARGS_RULES,
                preview: Some(args_preview),
            },
            |this: &mut SettingsDialog, items, cx| {
                this.queue(
                    "default_shell_args",
                    move |s| s.default_shell_args = items.clone(),
                    cx,
                );
                this.flush(cx);
            },
            window,
            cx,
        );
    }

    fn edit_prod_rules(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        list_edit::open_list_editor(
            ListEditSpec {
                title: "Blocked command patterns".into(),
                hint: "One pattern per row. A command with these words in this order (any capitals; extra spaces, quotes and options between them are fine) asks for confirmation on a Production tab.".into(),
                placeholder: "for example redis-cli flushall".into(),
                add_label: "Add a pattern".into(),
                items: crate::prod_shield::stored_custom_rules(&self.s),
                rules: PATTERN_RULES,
                preview: None,
            },
            |this: &mut SettingsDialog, items, cx| {
                this.queue(
                    crate::prod_shield::CUSTOM_RULES_KEY,
                    move |s| crate::prod_shield::set_custom_rules(s, items.clone()),
                    cx,
                );
                this.flush(cx);
            },
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::settings::AppSettings;

    fn with_stored(entries: Vec<String>) -> AppSettings {
        let mut s = AppSettings::default();
        s.extra.insert(
            crate::prod_shield::CUSTOM_RULES_KEY.to_string(),
            serde_json::Value::Array(entries.into_iter().map(Into::into).collect()),
        );
        s
    }

    /// What the Save button of the pattern window does with what the window was opened with.
    fn save_unchanged(s: &AppSettings) -> Result<Vec<String>, String> {
        let opened = crate::prod_shield::stored_custom_rules(s);
        list_edit::finish_keeping(&opened, &PATTERN_RULES, &list_edit::blank_entries(&opened))
    }

    #[test]
    fn saving_the_pattern_window_never_drops_a_stored_pattern_unseen() {
        // 70 patterns: the reader uses 64, the window used to open with those and Save deleted
        // the rest. Now the window holds all 70 and Save names the limit.
        let s = with_stored((0..70).map(|i| format!("rule {i}")).collect());
        assert_eq!(crate::prod_shield::custom_rules(&s).len(), 64);
        let err = save_unchanged(&s).expect_err("70 patterns cannot be saved as they are");
        assert!(err.contains("64"), "{err}");
        // A pattern over the length limit: named too, not deleted.
        let s = with_stored(vec!["ok".into(), "x".repeat(250)]);
        assert!(save_unchanged(&s).expect_err("too long").contains("200"));
        // A pattern with a tab: named.
        let s = with_stored(vec!["a\tb".into()]);
        assert!(save_unchanged(&s).is_err());
        // A list the reader fully uses is saved as it was.
        let s = with_stored(vec!["redis-cli flushall".into(), "dropdb".into()]);
        assert_eq!(
            save_unchanged(&s).expect("saves"),
            vec!["redis-cli flushall".to_string(), "dropdb".to_string()]
        );
    }
}
