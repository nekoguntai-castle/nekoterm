//! Inline Send-Hex & Saved Serial Macros drawer inside `StreamView`.
//!
//! * Ad-hoc send: Hex or Text mode, `TextField` with in-memory 32-entry `Up`/`Down` history
//!   (never persisted), suffix selector (`Raw` | `CR` | `LF` | `CRLF` | `CRC16` | `XOR8`), live
//!   byte count or parse error preview, and `Save macro` (disabled in Private tabs).
//! * Saved macros row: one-click macro chips (global + current bookmark) backed by SQLite
//!   `serial_macros` (Migration v14), sending directly via `SerialSession::try_send_raw`.

use super::view::StreamView;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, StatefulInteractiveElement, Styled,
    Subscription, div, px,
};
use nekoterm_core::serial::{HexSuffix, apply_suffix, parse_hex};
use nekoterm_store::{SerialMacro, SerialMacroKind, SerialMacroSuffix};

type StreamClick = Box<dyn Fn(&mut StreamView, &mut Context<StreamView>) + 'static>;

/// Maximum in-memory ad-hoc send history entries kept per serial tab (never persisted).
const MAX_SEND_HISTORY: usize = 32;

pub(crate) fn suffix_to_store(s: HexSuffix) -> SerialMacroSuffix {
    match s {
        HexSuffix::None => SerialMacroSuffix::None,
        HexSuffix::Cr => SerialMacroSuffix::Cr,
        HexSuffix::Lf => SerialMacroSuffix::Lf,
        HexSuffix::CrLf => SerialMacroSuffix::CrLf,
        HexSuffix::Crc16Modbus => SerialMacroSuffix::Crc16Modbus,
        HexSuffix::Xor8 => SerialMacroSuffix::Xor8,
    }
}

pub(crate) fn suffix_from_store(s: SerialMacroSuffix) -> HexSuffix {
    match s {
        SerialMacroSuffix::None => HexSuffix::None,
        SerialMacroSuffix::Cr => HexSuffix::Cr,
        SerialMacroSuffix::Lf => HexSuffix::Lf,
        SerialMacroSuffix::CrLf => HexSuffix::CrLf,
        SerialMacroSuffix::Crc16Modbus => HexSuffix::Crc16Modbus,
        SerialMacroSuffix::Xor8 => HexSuffix::Xor8,
    }
}

/// Build wire bytes for a payload + kind + suffix, returning an error message if invalid.
pub(crate) fn encode_payload(
    kind: SerialMacroKind,
    raw: &str,
    suffix: HexSuffix,
) -> Result<Vec<u8>, String> {
    let mut bytes = match kind {
        SerialMacroKind::Hex => parse_hex(raw).map_err(|e| e.to_string())?,
        SerialMacroKind::Text => {
            if raw.is_empty() {
                return Err("Enter text to send.".into());
            }
            if raw.len() > nekoterm_core::serial::MAX_HEX_PAYLOAD_BYTES {
                return Err(format!(
                    "Text payload exceeds the {}-byte limit.",
                    nekoterm_core::serial::MAX_HEX_PAYLOAD_BYTES
                ));
            }
            raw.as_bytes().to_vec()
        }
    };
    apply_suffix(&mut bytes, suffix);
    Ok(bytes)
}

pub(crate) struct SendPanelState {
    pub open: bool,
    pub kind: SerialMacroKind,
    pub suffix: HexSuffix,
    pub payload_field: Entity<TextField>,
    pub name_field: Entity<TextField>,
    pub save_form_open: bool,
    pub save_for_bookmark: bool,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub history_draft: String,
    pub macros: Vec<SerialMacro>,
    pub error: Option<String>,
    pub focus_payload_next: bool,
    pub focus_name_next: bool,
    _subs: Vec<Subscription>,
}

impl SendPanelState {
    pub fn new(cx: &mut Context<StreamView>) -> Self {
        let payload_field = cx.new(|cx| {
            TextField::new("serial-send-payload", cx)
                .placeholder("Hex bytes (e.g. 01 03 00 00 00 0A) or switch to Text")
                .with_max_chars(nekoterm_core::serial::MAX_HEX_PAYLOAD_BYTES * 3)
        });
        let name_field = cx.new(|cx| {
            TextField::new("serial-macro-name", cx)
                .placeholder("Macro name")
                .with_max_chars(nekoterm_store::serial_macros::MAX_MACRO_NAME_CHARS)
        });
        let s1 = cx.subscribe(&payload_field, |this, _f, ev, cx| match ev {
            FieldEvent::Submit => this.submit_send_panel(cx),
            FieldEvent::Cancel => this.close_send_panel(cx),
            FieldEvent::Changed => {
                this.on_send_payload_changed(cx);
            }
        });
        let s2 = cx.subscribe(&name_field, |this, _f, ev, cx| match ev {
            FieldEvent::Submit => this.save_current_macro(cx),
            FieldEvent::Cancel => this.close_save_macro_form(cx),
            FieldEvent::Changed => {
                this.clear_send_panel_error(cx);
            }
        });
        SendPanelState {
            open: false,
            kind: SerialMacroKind::Hex,
            suffix: HexSuffix::None,
            payload_field,
            name_field,
            save_form_open: false,
            save_for_bookmark: false,
            history: Vec::new(),
            history_idx: None,
            history_draft: String::new(),
            macros: Vec::new(),
            error: None,
            focus_payload_next: false,
            focus_name_next: false,
            _subs: vec![s1, s2],
        }
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        if !self.open {
            return Vec::new();
        }
        let mut v = vec![self.payload_field.read(cx).focus_handle(cx)];
        if self.save_form_open {
            v.push(self.name_field.read(cx).focus_handle(cx));
        }
        v
    }

    pub fn push_history(&mut self, entry: String) {
        if entry.is_empty() {
            return;
        }
        if self.history.last().is_some_and(|last| last == &entry) {
            self.history_idx = None;
            return;
        }
        self.history.push(entry);
        if self.history.len() > MAX_SEND_HISTORY {
            self.history.remove(0);
        }
        self.history_idx = None;
        self.history_draft.clear();
    }

    pub fn step_history(&mut self, up: bool, cx: &mut Context<StreamView>) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next_idx = match (self.history_idx, up) {
            (None, true) => {
                self.history_draft = self.payload_field.read(cx).text().to_string();
                Some(self.history.len() - 1)
            }
            (None, false) => return false,
            (Some(i), true) => Some(i.saturating_sub(1)),
            (Some(i), false) => {
                if i + 1 < self.history.len() {
                    Some(i + 1)
                } else {
                    None
                }
            }
        };
        self.history_idx = next_idx;
        let text = match next_idx {
            Some(i) => self.history[i].clone(),
            None => self.history_draft.clone(),
        };
        self.payload_field.update(cx, |f, cx| f.set_text(&text, cx));
        self.error = None;
        true
    }
}

pub(crate) fn render_send_panel(
    state: &SendPanelState,
    private_tab: bool,
    has_bookmark: bool,
    can_send: bool,
    pal: &Palette,
    cx: &mut Context<StreamView>,
) -> AnyElement {
    let p = *pal;
    let payload_text = state.payload_field.read(cx).text().to_string();
    let is_empty = match state.kind {
        SerialMacroKind::Hex => payload_text.trim().is_empty(),
        SerialMacroKind::Text => payload_text.is_empty(),
    };
    let preview = if is_empty {
        Ok(0usize)
    } else {
        encode_payload(state.kind, &payload_text, state.suffix).map(|v| v.len())
    };

    let small_btn = |id: &'static str,
                     label: &'static str,
                     active: bool,
                     disabled: bool,
                     on_click: StreamClick| {
        let mut d = div()
            .id(id)
            .flex_none()
            .px(px(6.0))
            .h(px(22.0))
            .flex_items_center()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(if active { p.accent } else { p.border }))
            .bg(hsla(if active { p.accent } else { p.raised }))
            .text_color(hsla(if disabled {
                p.text_dim
            } else if active {
                p.accent_text
            } else {
                p.text
            }))
            .text_size(px(T_CAPTION));
        if !disabled {
            d = d
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(if active { p.accent } else { p.hover })))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _e, _w, cx| on_click(this, cx)));
        }
        d.child(label)
    };

    let mut suffix_bar = div().hbox_center().gap(px(3.0)).flex_none();
    for sfx in HexSuffix::ALL {
        let active = state.suffix == sfx;
        let id: &'static str = match sfx {
            HexSuffix::None => "send-sfx-none",
            HexSuffix::Cr => "send-sfx-cr",
            HexSuffix::Lf => "send-sfx-lf",
            HexSuffix::CrLf => "send-sfx-crlf",
            HexSuffix::Crc16Modbus => "send-sfx-crc16",
            HexSuffix::Xor8 => "send-sfx-xor8",
        };
        suffix_bar = suffix_bar.child(small_btn(
            id,
            sfx.label(),
            active,
            false,
            Box::new(move |this, cx| this.set_send_suffix(sfx, cx)),
        ));
    }

    let payload_wrap = div()
        .id("serial-send-payload-wrap")
        .flex_1()
        .min_w(px(140.0))
        .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
            let m = ev.keystroke.modifiers;
            if !m.control && !m.alt && !m.platform && !m.shift {
                if ev.keystroke.key == "up" {
                    if this.step_send_history(true, cx) {
                        cx.stop_propagation();
                    }
                } else if ev.keystroke.key == "down" && this.step_send_history(false, cx) {
                    cx.stop_propagation();
                }
            }
        }))
        .child(state.payload_field.clone());

    let preview_el = match (&state.error, &preview) {
        (Some(err), _) => div()
            .flex_none()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.danger))
            .child(err.clone()),
        (None, Ok(0)) => div()
            .flex_none()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child("0 B"),
        (None, Ok(n)) => div()
            .flex_none()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child(format!("{n} B")),
        (None, Err(e)) => div()
            .flex_none()
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.danger))
            .child(e.clone()),
    };

    let save_btn = {
        let mut b = small_btn(
            "send-save-macro",
            "Save macro",
            state.save_form_open,
            private_tab,
            Box::new(|this, cx| this.toggle_save_macro_form(cx)),
        );
        if private_tab {
            b = b.tooltip(crate::ui::tooltip::tooltip(
                "Cannot save macros from a Private tab",
                p,
            ));
        }
        b
    };

    let row1 = div()
        .hbox_center()
        .gap(px(6.0))
        .w_full()
        .child(small_btn(
            "send-mode-hex",
            "Hex",
            state.kind == SerialMacroKind::Hex,
            false,
            Box::new(|this, cx| this.set_send_kind(SerialMacroKind::Hex, cx)),
        ))
        .child(small_btn(
            "send-mode-text",
            "Text",
            state.kind == SerialMacroKind::Text,
            false,
            Box::new(|this, cx| this.set_send_kind(SerialMacroKind::Text, cx)),
        ))
        .child(payload_wrap)
        .child(suffix_bar)
        .child(preview_el)
        .child(small_btn(
            "send-submit",
            "Send",
            can_send && preview.as_ref().is_ok_and(|&n| n > 0),
            !can_send || preview.as_ref().is_err() || preview.as_ref().is_ok_and(|&n| n == 0),
            Box::new(|this, cx| this.submit_send_panel(cx)),
        ))
        .child(save_btn)
        .child(small_btn(
            "send-close",
            "\u{00d7}",
            false,
            false,
            Box::new(|this, cx| this.close_send_panel(cx)),
        ));

    let mut panel = div()
        .id("serial-send-panel")
        .vbox()
        .gap(px(6.0))
        .flex_none()
        .w_full()
        .px(px(8.0))
        .py(px(6.0))
        .bg(hsla(p.panel))
        .border_t_1()
        .border_color(hsla(p.border))
        .child(row1);

    if state.save_form_open && !private_tab {
        let mut save_row = div()
            .hbox_center()
            .gap(px(6.0))
            .w_full()
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Name:"),
            )
            .child(div().w(px(200.0)).child(state.name_field.clone()));
        if has_bookmark {
            save_row = save_row
                .child(small_btn(
                    "macro-scope-global",
                    "Global",
                    !state.save_for_bookmark,
                    false,
                    Box::new(|this, cx| this.set_macro_scope_bookmark(false, cx)),
                ))
                .child(small_btn(
                    "macro-scope-port",
                    "This port",
                    state.save_for_bookmark,
                    false,
                    Box::new(|this, cx| this.set_macro_scope_bookmark(true, cx)),
                ));
        }
        save_row = save_row
            .child(small_btn(
                "macro-save-confirm",
                "Save",
                true,
                false,
                Box::new(|this, cx| this.save_current_macro(cx)),
            ))
            .child(small_btn(
                "macro-save-cancel",
                "Cancel",
                false,
                false,
                Box::new(|this, cx| this.close_save_macro_form(cx)),
            ));
        panel = panel.child(save_row);
    }

    if !state.macros.is_empty() {
        let mut chips = div()
            .id("serial-macro-chips")
            .hbox_center()
            .flex_wrap()
            .gap(px(5.0))
            .w_full();
        for (idx, m) in state.macros.iter().enumerate() {
            let id_send = m.id.clone();
            let id_del = m.id.clone();
            let sfx = suffix_from_store(m.suffix);
            let byte_info = encode_payload(m.kind, &m.payload, sfx)
                .map(|b| format!("{} B", b.len()))
                .unwrap_or_else(|_| "invalid".into());
            let tip = format!(
                "{} ({}, {}, {})",
                crate::ui::display::display_text(&m.name, 64),
                match m.kind {
                    SerialMacroKind::Hex => "Hex",
                    SerialMacroKind::Text => "Text",
                },
                byte_info,
                sfx.label()
            );
            let name_clean = crate::ui::display::display_text(&m.name, 32);
            let mut chip = div()
                .id(("serial-macro-chip", idx))
                .hbox_center()
                .gap(px(4.0))
                .px(px(6.0))
                .h(px(20.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.border))
                .bg(hsla(p.raised))
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text))
                .tooltip(crate::ui::tooltip::tooltip(tip, p))
                .child(
                    div()
                        .id(("serial-macro-run", idx))
                        .cursor_pointer()
                        .hover(move |s| s.text_color(hsla(p.accent_fg)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            this.run_saved_macro(&id_send, cx);
                        }))
                        .child(name_clean),
                );
            if !private_tab {
                chip = chip.child(
                    div()
                        .id(("serial-macro-del", idx))
                        .px(px(2.0))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .cursor_pointer()
                        .hover(move |s| s.text_color(hsla(p.danger)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            this.delete_saved_macro(&id_del, cx);
                        }))
                        .child("\u{00d7}"),
                );
            }
            chips = chips.child(chip);
        }
        panel = panel.child(chips);
    }

    panel.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_payload_enforces_text_size_cap_and_allows_whitespace_text() {
        assert_eq!(
            encode_payload(SerialMacroKind::Text, " ", HexSuffix::None).unwrap(),
            b" "
        );
        let too_big = "A".repeat(nekoterm_core::serial::MAX_HEX_PAYLOAD_BYTES + 1);
        let err = encode_payload(SerialMacroKind::Text, &too_big, HexSuffix::None).unwrap_err();
        assert!(err.contains("limit"), "{err}");
    }
}
