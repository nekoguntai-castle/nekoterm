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
                hint: "One pattern per row. A command that contains one of these (any capitals) asks for confirmation on a Production tab.".into(),
                placeholder: "for example redis-cli flushall".into(),
                add_label: "Add a pattern".into(),
                items: crate::prod_shield::custom_rules(&self.s),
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
