//! Lightweight, pre-sanitized, zero-HTML Markdown parser and GPUI renderer for AI Assistant replies.
//!
//! Security & performance invariants:
//! * Zero HTML parsing or evaluation; all text is treated as untrusted plain text.
//! * Input is sanitized (BiDi/invisible format chars and control characters other than `\n`/`\t`
//!   stripped) before parsing so hidden spoofing characters can never appear in headings, inline
//!   spans, or code blocks.
//! * `parse_markdown` is a pure function returning `Vec<MdBlock>` so callers pre-parse once when a
//!   message commits (zero re-parsing per frame).

use std::ops::Range;

use gpui::{
    AnyElement, ClipboardItem, ElementId, FontStyle, FontWeight, HighlightStyle, IntoElement,
    ParentElement, Styled, StyledText, div, px,
};
use nekoterm_core::ai::{MAX_SUGGESTED_COMMAND_BYTES, MAX_SUGGESTED_COMMAND_LINES};

use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::widgets::Btn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineKind {
    Bold,
    Italic,
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledLine {
    pub text: String,
    pub spans: Vec<(Range<usize>, InlineKind)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MdBlock {
    Heading {
        level: u8,
        content: StyledLine,
    },
    Paragraph(StyledLine),
    BulletItem(StyledLine),
    NumberedItem {
        marker: String,
        content: StyledLine,
    },
    CodeBlock {
        lang: Option<String>,
        code: String,
        /// Pre-formatted preview text with visible markers for tabs/control chars.
        preview: String,
        /// True when the fence language is a recognized shell language and within command caps.
        is_shell: bool,
    },
}

fn sanitize_md_input(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars() {
        if c == '\n' || c == '\t' {
            out.push(c);
        } else if c.is_control() || crate::quick_review::is_invisible(c) {
            // Strip control and invisible/BiDi characters.
        } else {
            out.push(c);
        }
    }
    out
}

fn is_shell_lang(lang: &str) -> bool {
    let tag = lang.split_whitespace().next().unwrap_or("");
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "powershell" | "cmd"
    )
}

fn count_leading_backticks(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b'`').count()
}

fn format_code_preview(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for c in code.chars() {
        if c == '\n' {
            out.push('\n');
        } else if c == '\t' {
            out.push_str("    ");
        } else if c.is_control() || crate::quick_review::is_invisible(c) {
            out.push_str(&format!("\u{27E6}U+{:04X}\u{27E7}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse inline markdown spans (`**bold**`, `*italic*`, `` `code` ``) into plain text plus
/// non-overlapping UTF-8 byte ranges.
pub fn parse_inline(input: &str) -> StyledLine {
    let mut text = String::with_capacity(input.len());
    let mut spans: Vec<(Range<usize>, InlineKind)> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(rel_end) = input[i + 1..].find('`')
            && rel_end > 0
        {
            let inner = &input[i + 1..i + 1 + rel_end];
            let start = text.len();
            text.push_str(inner);
            let end = text.len();
            spans.push((start..end, InlineKind::Code));
            i += rel_end + 2;
            continue;
        }
        // Bold: **...**
        if i + 1 < bytes.len()
            && bytes[i] == b'*'
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = input[i + 2..].find("**")
            && rel_end > 0
        {
            let inner = &input[i + 2..i + 2 + rel_end];
            let start = text.len();
            text.push_str(inner);
            let end = text.len();
            spans.push((start..end, InlineKind::Bold));
            i += rel_end + 4;
            continue;
        }
        // Italic: *...* (single asterisk, not followed by space or another asterisk)
        if bytes[i] == b'*'
            && i + 1 < bytes.len()
            && bytes[i + 1] != b'*'
            && bytes[i + 1] != b' '
            && let Some(rel_end) = input[i + 1..].find('*')
            && rel_end > 0
            && !input[i + 1..i + 1 + rel_end].ends_with(' ')
        {
            let inner = &input[i + 1..i + 1 + rel_end];
            let start = text.len();
            text.push_str(inner);
            let end = text.len();
            spans.push((start..end, InlineKind::Italic));
            i += rel_end + 2;
            continue;
        }

        let ch = input[i..].chars().next().unwrap_or(' ');
        text.push(ch);
        i += ch.len_utf8();
    }

    StyledLine { text, spans }
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(after_space) = rest.strip_prefix(' ') {
            return Some((hashes as u8, after_space.trim()));
        }
    }
    None
}

fn parse_bullet(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches(' ');
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
}

fn parse_numbered(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=4).contains(&digits) {
        let rest = &trimmed[digits..];
        if let Some(after) = rest.strip_prefix(". ") {
            return Some((format!("{}.", &trimmed[..digits]), after));
        }
    }
    None
}

/// Parse sanitized Markdown text into structured blocks for GPUI rendering.
pub fn parse_markdown(raw: &str) -> Vec<MdBlock> {
    let clean = sanitize_md_input(raw);
    let mut blocks: Vec<MdBlock> = Vec::new();
    let mut para_lines: Vec<&str> = Vec::new();
    let mut in_fence: Option<(usize, Option<String>)> = None;
    let mut code_lines: Vec<&str> = Vec::new();

    let flush_para = |para: &mut Vec<&str>, out: &mut Vec<MdBlock>| {
        if !para.is_empty() {
            let joined = para.join("\n");
            if !joined.trim().is_empty() {
                out.push(MdBlock::Paragraph(parse_inline(&joined)));
            }
            para.clear();
        }
    };

    let push_code_block =
        |lang: Option<String>, lines: &[&str], closed: bool, out: &mut Vec<MdBlock>| {
            let code = lines.join("\n");
            let trimmed_code = code.trim();
            let line_count = trimmed_code.lines().count();
            // Only closed shell fences expose Insert/Run actions so truncated/streaming blocks
            // never offer half-complete commands (M5).
            let is_shell = closed
                && lang.as_deref().is_some_and(is_shell_lang)
                && !trimmed_code.is_empty()
                && trimmed_code.len() <= MAX_SUGGESTED_COMMAND_BYTES
                && line_count <= MAX_SUGGESTED_COMMAND_LINES;
            let preview = format_code_preview(&code);
            out.push(MdBlock::CodeBlock {
                lang,
                code,
                preview,
                is_shell,
            });
        };

    for line in clean.split('\n') {
        let trimmed_start = line.trim_start_matches(' ');
        let leading_spaces = line.len() - trimmed_start.len();
        let ticks = if leading_spaces <= 3 {
            count_leading_backticks(trimmed_start)
        } else {
            0
        };

        if let Some((open_ticks, ref lang)) = in_fence {
            if ticks >= open_ticks && trimmed_start[ticks..].trim().is_empty() {
                push_code_block(lang.clone(), &code_lines, true, &mut blocks);
                code_lines.clear();
                in_fence = None;
            } else {
                code_lines.push(line);
            }
            continue;
        }

        if ticks >= 3 {
            flush_para(&mut para_lines, &mut blocks);
            let info = trimmed_start[ticks..].trim();
            let tag = info.split_whitespace().next().unwrap_or("");
            let lang = (!tag.is_empty()).then(|| tag.to_string());
            in_fence = Some((ticks, lang));
            code_lines.clear();
            continue;
        }

        if line.trim().is_empty() {
            flush_para(&mut para_lines, &mut blocks);
            continue;
        }

        if let Some((level, heading_text)) = parse_heading(line) {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MdBlock::Heading {
                level,
                content: parse_inline(heading_text),
            });
            continue;
        }

        if let Some(item_text) = parse_bullet(line) {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MdBlock::BulletItem(parse_inline(item_text)));
            continue;
        }

        if let Some((marker, item_text)) = parse_numbered(line) {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MdBlock::NumberedItem {
                marker,
                content: parse_inline(item_text),
            });
            continue;
        }

        para_lines.push(line);
    }

    if let Some((_, lang)) = in_fence {
        // Unclosed fence (e.g. while streaming or truncated reply): render visually with Copy
        // only, never exposing shell Insert/Run actions (`closed = false`).
        push_code_block(lang, &code_lines, false, &mut blocks);
    }
    flush_para(&mut para_lines, &mut blocks);

    blocks
}

fn styled_text_element(line: &StyledLine, p: &Palette) -> AnyElement {
    if line.spans.is_empty() {
        return div().child(line.text.clone()).into_any_element();
    }
    let highlights = line.spans.iter().map(|(range, kind)| {
        let style = match kind {
            InlineKind::Bold => HighlightStyle {
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            },
            InlineKind::Italic => HighlightStyle {
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            },
            InlineKind::Code => HighlightStyle {
                color: Some(hsla(p.accent)),
                background_color: Some(hsla(p.panel)),
                ..Default::default()
            },
        };
        (range.clone(), style)
    });
    StyledText::new(line.text.clone())
        .with_highlights(highlights)
        .into_any_element()
}

pub type CodeBlockAction = std::rc::Rc<dyn Fn(String, &mut gpui::App)>;

/// Callbacks for interactive buttons on rendered Markdown code blocks.
pub struct CodeBlockCallbacks {
    pub on_copy: CodeBlockAction,
    pub on_insert: CodeBlockAction,
    pub on_run: CodeBlockAction,
}

/// Render pre-parsed Markdown blocks as GPUI elements.
pub fn render_markdown_blocks(
    id_prefix: &str,
    blocks: &[MdBlock],
    allow_shell_actions: bool,
    p: &Palette,
    callbacks: Option<&CodeBlockCallbacks>,
) -> AnyElement {
    let mut col = div().vbox().gap(px(5.0)).w_full();
    for (bi, block) in blocks.iter().enumerate() {
        match block {
            MdBlock::Heading { level, content } => {
                let size = if *level <= 2 { T_BODY } else { T_SMALL };
                col = col.child(
                    div()
                        .text_size(px(size))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(p.text))
                        .child(styled_text_element(content, p)),
                );
            }
            MdBlock::Paragraph(content) => {
                col = col.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text))
                        .child(styled_text_element(content, p)),
                );
            }
            MdBlock::BulletItem(content) => {
                col = col.child(
                    div()
                        .hbox()
                        .gap(px(6.0))
                        .pl(px(4.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text))
                        .child(div().flex_none().text_color(hsla(p.text_dim)).child("•"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(styled_text_element(content, p)),
                        ),
                );
            }
            MdBlock::NumberedItem { marker, content } => {
                col = col.child(
                    div()
                        .hbox()
                        .gap(px(6.0))
                        .pl(px(4.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text))
                        .child(
                            div()
                                .flex_none()
                                .text_color(hsla(p.text_dim))
                                .child(marker.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(styled_text_element(content, p)),
                        ),
                );
            }
            MdBlock::CodeBlock {
                lang,
                code,
                preview,
                is_shell,
            } => {
                let lang_label = match lang {
                    Some(l) => display_text(l, 24),
                    None => "code".to_string(),
                };
                let mut actions_row = div().hbox().flex_wrap().gap(px(6.0));
                let code_for_copy = code.clone();
                let copy_cb = callbacks.map(|c| c.on_copy.clone());
                actions_row = actions_row.child(
                    Btn::ghost(
                        ElementId::Name(format!("{id_prefix}-copy-{bi}").into()),
                        "Copy",
                        p,
                    )
                    .on(move |_e, _w, cx| {
                        if let Some(cb) = &copy_cb {
                            cb(code_for_copy.clone(), cx);
                        } else {
                            cx.write_to_clipboard(ClipboardItem::new_string(code_for_copy.clone()));
                        }
                    }),
                );

                if *is_shell
                    && allow_shell_actions
                    && let Some(cbs) = callbacks
                {
                    let cmd_trimmed = code.trim().to_string();
                    let ins_cmd = cmd_trimmed.clone();
                    let run_cmd = cmd_trimmed;
                    let on_insert = cbs.on_insert.clone();
                    let on_run = cbs.on_run.clone();
                    actions_row = actions_row
                        .child(
                            Btn::secondary(
                                ElementId::Name(format!("{id_prefix}-ins-{bi}").into()),
                                "Insert (no Enter)",
                                p,
                            )
                            .on(move |_e, _w, cx| on_insert(ins_cmd.clone(), cx)),
                        )
                        .child(
                            Btn::danger(
                                ElementId::Name(format!("{id_prefix}-run-{bi}").into()),
                                "Run in terminal...",
                                p,
                            )
                            .on(move |_e, _w, cx| on_run(run_cmd.clone(), cx)),
                        );
                }

                let code_card = div()
                    .vbox()
                    .gap(px(4.0))
                    .p(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.panel))
                    .child(
                        div().hbox_center().justify_between().gap(px(6.0)).child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text_dim))
                                .child(lang_label),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .child(preview.clone()),
                    )
                    .child(actions_row);
                col = col.child(code_card);
            }
        }
    }
    col.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_lists_inline_spans_and_code_blocks() {
        let md = concat!(
            "## Disk check\n",
            "Run **this** command with *care* using `df -h`.\n\n",
            "- First item\n",
            "- Second item\n\n",
            "1. Step one\n",
            "2. Step two\n\n",
            "```bash\n",
            "df -h\n",
            "```\n\n",
            "```json\n",
            "{\"ok\": true}\n",
            "```\n"
        );
        let blocks = parse_markdown(md);
        assert!(
            matches!(&blocks[0], MdBlock::Heading { level: 2, content } if content.text == "Disk check")
        );
        match &blocks[1] {
            MdBlock::Paragraph(line) => {
                assert_eq!(line.text, "Run this command with care using df -h.");
                assert_eq!(line.spans.len(), 3);
                assert_eq!(line.spans[0].1, InlineKind::Bold);
                assert_eq!(&line.text[line.spans[0].0.clone()], "this");
                assert_eq!(line.spans[1].1, InlineKind::Italic);
                assert_eq!(&line.text[line.spans[1].0.clone()], "care");
                assert_eq!(line.spans[2].1, InlineKind::Code);
                assert_eq!(&line.text[line.spans[2].0.clone()], "df -h");
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
        assert!(matches!(&blocks[2], MdBlock::BulletItem(c) if c.text == "First item"));
        assert!(matches!(&blocks[3], MdBlock::BulletItem(c) if c.text == "Second item"));
        assert!(
            matches!(&blocks[4], MdBlock::NumberedItem { marker, content } if marker == "1." && content.text == "Step one")
        );
        assert!(
            matches!(&blocks[5], MdBlock::NumberedItem { marker, content } if marker == "2." && content.text == "Step two")
        );
        assert!(matches!(
            &blocks[6],
            MdBlock::CodeBlock { lang: Some(l), code, is_shell: true, .. }
            if l == "bash" && code == "df -h"
        ));
        assert!(matches!(
            &blocks[7],
            MdBlock::CodeBlock { lang: Some(l), is_shell: false, .. }
            if l == "json"
        ));
    }

    #[test]
    fn strips_bidi_controls_and_handles_unclosed_streaming_fence_and_html_as_plain_text() {
        let hostile = "<script>alert(1)</script> \u{202e}spoof\n```sh\necho hi";
        let blocks = parse_markdown(hostile);
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            MdBlock::Paragraph(p) => {
                assert!(p.text.contains("<script>alert(1)</script>"));
                assert!(!p.text.contains('\u{202e}'));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
        // Unclosed shell fence must render as CodeBlock with `is_shell: false` (M5).
        assert!(matches!(
            &blocks[1],
            MdBlock::CodeBlock { lang: Some(l), code, is_shell: false, .. }
            if l == "sh" && code == "echo hi"
        ));
    }
}
