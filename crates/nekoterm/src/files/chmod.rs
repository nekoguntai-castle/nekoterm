//! SFTP `chmod` permissions editor: pure bitmask <-> checkbox/octal state and the
//! [`ChmodDialog`] modal.

use super::model::format_mode;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, checkbox};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, div, px,
};
use nekoterm_core::ssh::sftp::{FileType, mask_permission_bits};

/// POSIX permission role (row in the 3x3 matrix).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Group,
    Other,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Owner, Role::Group, Role::Other];

    pub fn label(self) -> &'static str {
        match self {
            Role::Owner => "Owner",
            Role::Group => "Group",
            Role::Other => "Other",
        }
    }
}

/// POSIX permission bit (column in the 3x3 matrix).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermBit {
    Read,
    Write,
    Execute,
}

impl PermBit {
    pub const ALL: [PermBit; 3] = [PermBit::Read, PermBit::Write, PermBit::Execute];

    pub fn label(self) -> &'static str {
        match self {
            PermBit::Read => "Read",
            PermBit::Write => "Write",
            PermBit::Execute => "Execute",
        }
    }
}

/// Bitmask for a single `(role, perm)` cell.
pub const fn bit_for(role: Role, perm: PermBit) -> u32 {
    match (role, perm) {
        (Role::Owner, PermBit::Read) => 0o400,
        (Role::Owner, PermBit::Write) => 0o200,
        (Role::Owner, PermBit::Execute) => 0o100,
        (Role::Group, PermBit::Read) => 0o040,
        (Role::Group, PermBit::Write) => 0o020,
        (Role::Group, PermBit::Execute) => 0o010,
        (Role::Other, PermBit::Read) => 0o004,
        (Role::Other, PermBit::Write) => 0o002,
        (Role::Other, PermBit::Execute) => 0o001,
    }
}

/// Parse a 3- or 4-digit octal permission string (`644`, `0644`, `755`, `0755`, `1777`).
pub fn parse_octal(input: &str) -> Result<u32, &'static str> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Enter 3 or 4 octal digits (e.g. 644 or 0755).");
    }
    if !(3..=4).contains(&s.len()) || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err("Enter 3 or 4 octal digits (0-7), e.g. 644 or 0755.");
    }
    u32::from_str_radix(s, 8)
        .map(mask_permission_bits)
        .map_err(|_| "Invalid octal mode.")
}

/// Format a permission mask as 4-digit octal (`0644`, `0755`, `1777`).
pub fn format_octal(mode: u32) -> String {
    format!("{:04o}", mask_permission_bits(mode))
}

/// Format a permission mask as 9 symbolic characters (`rwxr-xr-x`), preserving setuid/setgid/sticky.
pub fn format_symbolic(mode: u32) -> String {
    let m = mask_permission_bits(mode);
    let bit = |mask: u32, c: char| if m & mask != 0 { c } else { '-' };
    let exec = |mask: u32, special: u32, lo: char, hi: char| match (m & mask != 0, m & special != 0)
    {
        (true, true) => lo,
        (false, true) => hi,
        (true, false) => 'x',
        (false, false) => '-',
    };
    format!(
        "{}{}{}{}{}{}{}{}{}",
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        exec(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        exec(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        exec(0o001, 0o1000, 't', 'T'),
    )
}

/// Pure, bidirectionally synced state for the permissions editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChmodState {
    pub mode: u32,
    pub original_mode: Option<u32>,
    pub octal: String,
    pub valid: bool,
    pub error: Option<&'static str>,
}

impl ChmodState {
    pub fn new(initial: Option<u32>) -> ChmodState {
        let original_mode = initial.map(mask_permission_bits);
        let mode = original_mode.unwrap_or(0o644);
        ChmodState {
            mode,
            original_mode,
            octal: format_octal(mode),
            valid: true,
            error: None,
        }
    }

    pub fn get(&self, role: Role, perm: PermBit) -> bool {
        (self.mode & bit_for(role, perm)) != 0
    }

    pub fn toggle(&mut self, role: Role, perm: PermBit) {
        self.mode = mask_permission_bits(self.mode ^ bit_for(role, perm));
        self.octal = format_octal(self.mode);
        self.valid = true;
        self.error = None;
    }

    pub fn set_octal_input(&mut self, text: &str) {
        self.octal = text.to_string();
        match parse_octal(text) {
            Ok(mode) => {
                self.mode = mode;
                self.valid = true;
                self.error = None;
            }
            Err(err) => {
                self.valid = false;
                self.error = Some(err);
            }
        }
    }

    pub fn symbolic(&self) -> String {
        format_symbolic(self.mode)
    }
}

/// Result emitted by [`ChmodDialog`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChmodEvent {
    Apply(u32),
    Cancel,
}

pub struct ChmodDialog {
    path_display: String,
    kind: FileType,
    state: ChmodState,
    octal_field: Entity<TextField>,
    _octal_sub: Subscription,
    focus: FocusHandle,
    did_focus: bool,
    submitted: bool,
}

impl EventEmitter<ChmodEvent> for ChmodDialog {}

impl Focusable for ChmodDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ChmodDialog {
    pub fn new(
        path_display: String,
        kind: FileType,
        current_mode: Option<u32>,
        cx: &mut Context<Self>,
    ) -> ChmodDialog {
        let state = ChmodState::new(current_mode);
        let initial_octal = state.octal.clone();
        let octal_field = cx.new(|cx| {
            TextField::new("chmod-octal", cx)
                .with_text(&initial_octal)
                .with_max_chars(8)
        });
        let octal_sub = cx.subscribe(&octal_field, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                let text = f.read(cx).text().to_string();
                this.state.set_octal_input(&text);
                let invalid = !this.state.valid;
                f.update(cx, |f, cx| f.set_invalid(invalid, cx));
                cx.notify();
            }
            FieldEvent::Submit => {
                this.apply(cx);
            }
            FieldEvent::Cancel => {
                this.cancel(cx);
            }
        });
        ChmodDialog {
            path_display: crate::ui::display::display_text(&path_display, 200),
            kind,
            state,
            octal_field,
            _octal_sub: octal_sub,
            focus: cx.focus_handle(),
            did_focus: false,
            submitted: false,
        }
    }

    fn toggle_bit(&mut self, role: Role, perm: PermBit, cx: &mut Context<Self>) {
        self.state.toggle(role, perm);
        let next = self.state.octal.clone();
        self.octal_field.update(cx, |f, cx| {
            f.set_text(&next, cx);
            f.set_invalid(false, cx);
        });
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.submitted || !self.state.valid {
            return;
        }
        self.submitted = true;
        cx.emit(ChmodEvent::Apply(self.state.mode));
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        self.submitted = true;
        cx.emit(ChmodEvent::Cancel);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.cancel(cx);
            cx.stop_propagation();
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn state(&self) -> &ChmodState {
        &self.state
    }
}

impl Render for ChmodDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            let f = self.octal_field.clone();
            f.update(cx, |f, cx| {
                f.select_all(cx);
                f.focus(window);
            });
        }
        let p = palette::current(cx);
        self.octal_field.update(cx, |f, _| f.set_palette(p));

        let current_text = match self.state.original_mode {
            Some(m) => format!(
                "Current mode: {} ({})",
                format_mode(self.kind, Some(m)),
                format_octal(m)
            ),
            None => "Current mode: unknown".to_string(),
        };

        let mut grid = div().flex().flex_col().gap(px(6.0));
        // Column headers.
        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(div().w(px(72.0)));
        for perm in PermBit::ALL {
            header = header.child(
                div()
                    .w(px(90.0))
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(perm.label()),
            );
        }
        grid = grid.child(header);

        for (ri, role) in Role::ALL.into_iter().enumerate() {
            let mut row = div().flex().flex_row().items_center().gap(px(12.0)).child(
                div()
                    .w(px(72.0))
                    .text_size(px(13.0))
                    .text_color(hsla(p.text))
                    .child(role.label()),
            );
            for (ci, perm) in PermBit::ALL.into_iter().enumerate() {
                let checked = self.state.get(role, perm);
                row = row.child(div().w(px(90.0)).child(checkbox(
                    ("chmod-cell", ri * 3 + ci),
                    perm.label(),
                    checked,
                    true,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.toggle_bit(role, perm, cx);
                    }),
                )));
            }
            grid = grid.child(row);
        }

        let mut octal_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .pt(px(4.0))
            .child(
                div()
                    .w(px(72.0))
                    .text_size(px(13.0))
                    .text_color(hsla(p.text))
                    .child("Octal"),
            )
            .child(
                div()
                    .w(px(crate::ui::text_field::MIN_FIELD_WIDTH))
                    .child(self.octal_field.clone()),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Preview: {}", self.state.symbolic())),
            );
        if self.state.mode & 0o7000 != 0 {
            octal_row = octal_row.child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("(special bits {:04o})", self.state.mode & 0o7000)),
            );
        }

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .text_color(hsla(p.text))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Path: {}", self.path_display)),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(current_text),
            )
            .child(grid)
            .child(octal_row);
        if let Some(err) = self.state.error {
            body = body.child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.danger))
                    .child(err),
            );
        }

        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "chmod-cancel",
                "Cancel",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| this.cancel(cx)),
            ))
            .child(button(
                "chmod-apply",
                "Apply",
                ButtonKind::Primary,
                self.state.valid,
                &p,
                cx.listener(|this, _e, _w, cx| this.apply(cx)),
            ))
            .into_any_element();

        div()
            .id("chmod-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "Permissions".to_string(),
                460.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octal_parsing_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_octal("0644"), Ok(0o0644));
        assert_eq!(parse_octal("644"), Ok(0o0644));
        assert_eq!(parse_octal("755"), Ok(0o0755));
        assert_eq!(parse_octal("0755"), Ok(0o0755));
        assert_eq!(parse_octal("1777"), Ok(0o1777));
        assert_eq!(parse_octal("4755"), Ok(0o4755));
        assert_eq!(parse_octal(" 0600 "), Ok(0o0600));

        for bad in [
            "",
            "   ",
            "7",
            "75",
            "888",
            "0899",
            "12345",
            "rwxr-xr-x",
            "-755",
        ] {
            assert!(parse_octal(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn symbolic_formatting_covers_standard_and_special_bits() {
        assert_eq!(format_symbolic(0o644), "rw-r--r--");
        assert_eq!(format_symbolic(0o755), "rwxr-xr-x");
        assert_eq!(format_symbolic(0o000), "---------");
        assert_eq!(format_symbolic(0o4755), "rwsr-xr-x");
        assert_eq!(format_symbolic(0o2750), "rwxr-s---");
        assert_eq!(format_symbolic(0o1777), "rwxrwxrwt");
        assert_eq!(format_symbolic(0o1666), "rw-rw-rwT");
    }

    #[test]
    fn bitmask_and_checkbox_round_trip_stays_synced_with_octal() {
        let mut s = ChmodState::new(Some(0o100_644));
        assert_eq!(s.mode, 0o0644);
        assert_eq!(s.octal, "0644");
        assert_eq!(s.symbolic(), "rw-r--r--");
        assert!(s.get(Role::Owner, PermBit::Read));
        assert!(s.get(Role::Owner, PermBit::Write));
        assert!(!s.get(Role::Owner, PermBit::Execute));
        assert!(!s.get(Role::Group, PermBit::Write));

        s.toggle(Role::Owner, PermBit::Execute);
        s.toggle(Role::Group, PermBit::Execute);
        s.toggle(Role::Other, PermBit::Execute);
        assert_eq!(s.mode, 0o0755);
        assert_eq!(s.octal, "0755");
        assert_eq!(s.symbolic(), "rwxr-xr-x");

        s.set_octal_input("1777");
        assert!(s.valid);
        assert_eq!(s.mode, 0o1777);
        assert!(s.get(Role::Other, PermBit::Write));
        // Toggling a permission bit preserves the sticky bit.
        s.toggle(Role::Other, PermBit::Write);
        assert_eq!(s.mode, 0o1775);
        assert_eq!(s.octal, "1775");

        // Invalid octal marks invalid without corrupting the last valid bitmask.
        s.set_octal_input("999");
        assert!(!s.valid);
        assert!(s.error.is_some());
        assert_eq!(s.mode, 0o1775);

        // Toggling a checkbox recovers from invalid octal input.
        s.toggle(Role::Other, PermBit::Write);
        assert!(s.valid);
        assert_eq!(s.octal, "1777");
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn chmod_dialog_syncs_checkboxes_and_octal_field(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = cx.add_window_view(|_, cx| {
            ChmodDialog::new("/srv/app.sh".into(), FileType::File, Some(0o100_644), cx)
        });
        cx.update(|_, cx| {
            dialog.update(cx, |d, cx| {
                assert_eq!(d.state().mode, 0o0644);
                d.toggle_bit(Role::Owner, PermBit::Execute, cx);
                assert_eq!(d.state().mode, 0o0744);
                assert_eq!(d.octal_field.read(cx).text(), "0744");
            });
            let field = dialog.read(cx).octal_field.clone();
            field.update(cx, |f, cx| {
                f.set_text("", cx);
                f.insert_text("1755", cx);
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let d = dialog.read(cx);
            assert!(d.state().valid);
            assert_eq!(d.state().mode, 0o1755);
            assert!(d.state().get(Role::Other, PermBit::Execute));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn chmod_dialog_double_apply_emits_only_once(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = cx.add_window_view(|_, cx| {
            ChmodDialog::new("/srv/app.sh".into(), FileType::File, Some(0o100_644), cx)
        });
        let events: std::rc::Rc<std::cell::RefCell<Vec<ChmodEvent>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let events_sub = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&dialog, move |_, ev: &ChmodEvent, _| {
                events_sub.borrow_mut().push(*ev);
            })
            .detach();
            dialog.update(cx, |d, cx| {
                d.apply(cx);
                d.apply(cx);
                d.cancel(cx);
            });
        });
        assert_eq!(*events.borrow(), vec![ChmodEvent::Apply(0o0644)]);
    }
}
