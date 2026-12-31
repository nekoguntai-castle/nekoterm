//! The colour editor on the Appearance page: for a custom theme, a field per colour (hex text and a
//! swatch) with the preview above it showing the edits as they are typed. Built-in themes are
//! read-only (the page offers Duplicate for them). The model is `theme_edit`.

use super::SettingsDialog;
use crate::app::{AppRequest, with_store};
use crate::theme_edit::{self, Draft, Slot};
use crate::ui::color_picker::{DragOwner, color_picker};
use crate::ui::flex::LayoutExt;
use crate::ui::hsv::Hsv;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, focus_ring, message, section_title};
use gpui::{
    AppContext, Context, Div, Entity, InteractiveElement, ParentElement,
    StatefulInteractiveElement, Styled, Subscription, div, px,
};
use nekoterm_store::Theme;

#[derive(Default)]
pub struct ThemeEditUi {
    pub draft: Option<Draft>,
    pub fields: Vec<(Slot, Entity<TextField>)>,
    pub msg: Option<(bool, String)>,
    pub saving: crate::ui::in_flight::InFlight,
    /// Bumped whenever the draft is opened or cleared, so a save completing after switching
    /// away and back to the same theme (`A -> B -> A`) cannot corrupt the reopened draft.
    pub draft_gen: crate::bg_image::Latest,
    /// The colours last sent to the terminal (`AppRequest::ThemeEdits`), so each change is sent
    /// once and the terminal goes back to the stored colours when the draft goes.
    pub sent: Option<Theme>,
    /// The colour whose picker is open, with the picker's own hue/saturation/value (kept apart
    /// from the colour so dragging through grey does not lose the hue).
    pub picking: Option<(Slot, Hsv)>,
    pub drag: DragOwner,
    pub _subs: Vec<Subscription>,
}

impl ThemeEditUi {
    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
        for (_, f) in &self.fields {
            f.update(cx, |f, _| f.set_palette(p));
        }
    }

    pub(super) fn clear_draft(&mut self) {
        self.draft_gen.next();
        self.draft = None;
        self.picking = None;
        self.drag.set(None);
        self.fields.clear();
        self.msg = None;
        self._subs.clear();
    }

    /// Keep the open colour picker's HSV aligned with `draft` when `changed_slot` (or any slot if
    /// `None`) changes outside the picker drag itself (typed hex, revert, concurrent merge).
    pub(super) fn sync_picking_from_draft(&mut self, changed_slot: Option<Slot>) {
        let (Some(d), Some((slot, hsv))) = (&self.draft, &mut self.picking) else {
            return;
        };
        if changed_slot.is_none_or(|s| s == *slot) {
            *hsv = Hsv::from_rgb_keeping(d.color(*slot), *hsv);
        }
    }
}

impl SettingsDialog {
    /// Open or refresh the draft for the theme shown. Called before the page is drawn: a custom
    /// theme gets a draft and its fields; a built-in one (or none) drops them.
    pub(super) fn te_sync(&mut self, shown: Option<&Theme>, cx: &mut Context<Self>) {
        let Some(t) = shown.filter(|t| !t.is_builtin()) else {
            if self.te.draft.is_some() {
                self.te.clear_draft();
            }
            self.te_push(cx);
            return;
        };
        match &self.te.draft {
            Some(d) if d.id() == t.id => {
                // Changed elsewhere (renamed, imported over): follow it while there are no edits.
                if !d.is_dirty() && d.theme() != t {
                    self.te_open(t, cx);
                }
            }
            _ => self.te_open(t, cx),
        }
    }

    fn te_open(&mut self, t: &Theme, cx: &mut Context<Self>) {
        let Ok(draft) = Draft::open(t) else {
            self.te.clear_draft();
            self.te_push(cx);
            return;
        };
        let p = crate::ui::palette::current(cx);
        let mut fields = Vec::new();
        let mut subs = Vec::new();
        for slot in theme_edit::slots() {
            let text = draft.color(slot).to_hex();
            let f = cx.new(|cx| {
                TextField::new(format!("theme-color-{}", slot.id()), cx)
                    .with_text(&text)
                    .with_max_chars(9)
            });
            f.update(cx, |f, _| f.set_palette(p));
            subs.push(
                cx.subscribe(&f, move |this, f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Changed => {
                        let text = f.read(cx).text().to_string();
                        let ok = this
                            .te
                            .draft
                            .as_mut()
                            .is_some_and(|d| d.set_hex(slot, &text).is_ok());
                        f.update(cx, |f, cx| f.set_invalid(!ok, cx));
                        if ok {
                            this.te.sync_picking_from_draft(Some(slot));
                        }
                        this.te_push(cx);
                        this.te.msg = None;
                        cx.notify();
                    }
                    FieldEvent::Submit => this.te_save(cx),
                    FieldEvent::Cancel => this.close(cx),
                }),
            );
            fields.push((slot, f));
        }
        self.te.draft_gen.next();
        self.te.picking = None;
        self.te.drag.set(None);
        self.te.draft = Some(draft);
        self.te.fields = fields;
        self.te.msg = None;
        self.te._subs = subs;
        self.te_push(cx);
    }

    /// Send the draft's colours to the terminal when they differ from what it was last sent
    /// (none when there is no draft: the stored colours come back).
    pub(super) fn te_push(&mut self, cx: &mut Context<Self>) {
        let want = self.te.draft.as_ref().map(|d| d.theme().clone());
        if want != self.te.sent {
            self.te.sent = want.clone();
            cx.emit(AppRequest::ThemeEdits(want.map(Box::new)));
        }
    }

    /// The theme the page previews: the draft with its edits when there is one for it.
    pub(super) fn te_shown(&self, t: Theme) -> Theme {
        match &self.te.draft {
            Some(d) if d.id() == t.id => d.theme().clone(),
            _ => t,
        }
    }

    fn te_save(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &self.te.draft else { return };
        if !d.is_dirty() || !self.te.saving.begin() {
            return;
        }
        cx.notify();
        let draft = d.clone();
        let snapshot = draft.theme().clone();
        let draft_tok = self.te.draft_gen.current();
        with_store(
            cx,
            move |svc| {
                // Only the colours this editor changed go onto what the store holds now.
                let store = svc.store();
                let fresh = store
                    .get_theme(draft.id())
                    .map_err(|e| crate::app::describe_store_error(&e))?;
                let merged = draft.merged_onto(&fresh);
                store
                    .update_theme(&merged)
                    .map(|_| merged)
                    .map_err(|e| crate::app::describe_store_error(&e))
            },
            move |this, r, cx| {
                this.te.saving.finish();
                let same_draft = this.te.draft_gen.is_current(draft_tok);
                match r {
                    Some(Ok(merged)) => {
                        if same_draft
                            && let Some(d) = this.te.draft.as_mut()
                            && d.id() == merged.id
                        {
                            let updated = d.mark_saved_merged(&snapshot, &merged);
                            // Sync only slots whose stored colour changed concurrently so
                            // in-progress typing in other fields is never overwritten.
                            let sync: Vec<(usize, String)> = this
                                .te
                                .fields
                                .iter()
                                .enumerate()
                                .filter(|(_, (slot, _))| updated.contains(slot))
                                .map(|(idx, (slot, _))| (idx, d.color(*slot).to_hex()))
                                .collect();
                            for (idx, hex) in sync {
                                let (_, f) = &this.te.fields[idx];
                                if f.read(cx).text() != hex {
                                    f.update(cx, |f, cx| {
                                        f.set_text(&hex, cx);
                                        f.set_invalid(false, cx);
                                    });
                                }
                            }
                            if let Some((slot, _)) = this.te.picking
                                && updated.contains(&slot)
                            {
                                this.te.sync_picking_from_draft(Some(slot));
                            }
                            this.te.msg = Some((true, "Colours saved.".into()));
                        }
                        this.te_push(cx);
                        cx.emit(AppRequest::ThemesChanged);
                        this.toast(ToastLevel::Success, "Theme colours saved", cx);
                        cx.notify();
                    }
                    Some(Err(e)) => {
                        if same_draft && this.te.draft.is_some() {
                            this.te.msg = Some((false, e));
                        } else {
                            this.toast(
                                ToastLevel::Error,
                                format!("Could not save theme colours: {e}"),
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

    /// A swatch was clicked: open the picker for that colour, or close it when it is the one
    /// already open.
    fn te_pick(&mut self, slot: Slot, cx: &mut Context<Self>) {
        let Some(d) = &self.te.draft else { return };
        self.te.picking = match self.te.picking {
            Some((s, _)) if s == slot => None,
            _ => Some((slot, Hsv::from_rgb(d.color(slot)))),
        };
        self.te.drag.set(None);
        cx.notify();
    }

    /// A colour from the picker's square or strip: it becomes the draft's colour at once (the
    /// preview follows) and the hex shown beside the picker.
    fn te_picked(&mut self, slot: Slot, hsv: Hsv, cx: &mut Context<Self>) {
        let hex = hsv.to_rgb().to_hex();
        let ok = self
            .te
            .draft
            .as_mut()
            .is_some_and(|d| d.set_hex(slot, &hex).is_ok());
        if !ok {
            return;
        }
        self.te.picking = Some((slot, hsv));
        if let Some((_, f)) = self.te.fields.iter().find(|(s, _)| *s == slot) {
            f.update(cx, |f, cx| {
                f.set_text(&hex, cx);
                f.set_invalid(false, cx);
            });
        }
        self.te_push(cx);
        self.te.msg = None;
        cx.notify();
    }

    fn te_revert(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = self.te.draft.as_mut() {
            d.revert();
            let texts: Vec<(Slot, String)> = theme_edit::slots()
                .into_iter()
                .map(|s| (s, d.color(s).to_hex()))
                .collect();
            for ((slot, f), (s2, text)) in self.te.fields.iter().zip(texts) {
                debug_assert_eq!(*slot, s2);
                f.update(cx, |f, cx| {
                    f.set_text(&text, cx);
                    f.set_invalid(false, cx);
                });
            }
        }
        self.te.sync_picking_from_draft(None);
        self.te_push(cx);
        self.te.msg = None;
        cx.notify();
    }

    /// The editor below the preview. Nothing for a built-in theme (the page says to duplicate it).
    pub(super) fn render_theme_editor(
        &mut self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let d = self.te.draft.as_ref()?;
        let dirty = d.is_dirty();
        let mut grid = div().hbox().flex_wrap().gap_x(px(16.0)).gap_y(px(4.0));
        for (slot, _) in &self.te.fields {
            let c = d.color(*slot);
            let changed = d.slot_changed(*slot);
            let slot = *slot;
            let on = self.te.picking.is_some_and(|(s, _)| s == slot);
            grid = grid.child(focus_ring(
                div()
                    .id(gpui::ElementId::Name(
                        format!("theme-chip-{}", slot.id()).into(),
                    ))
                    .hbox_center()
                    .gap(px(6.0))
                    .w(px(250.0))
                    .px(px(4.0))
                    .py(px(2.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(if on { p.text } else { p.bg }))
                    .tab_index(0)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _e, _w, cx| this.te_pick(slot, cx)))
                    .child(
                        div()
                            .size(px(20.0))
                            .flex_none()
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(p.border))
                            .bg(hsla(c)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(if changed { p.accent_fg } else { p.text }))
                            .child(slot.label()),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child(c.to_hex()),
                    ),
                p,
            ));
        }
        let picker = self.te.picking.and_then(|(slot, hsv)| {
            let (_, f) = self.te.fields.iter().find(|(s, _)| *s == slot)?;
            let me = cx.entity();
            Some(
                div()
                    .hbox()
                    .flex_wrap()
                    .items_start()
                    .gap_x(px(12.0))
                    .gap_y(px(6.0))
                    .child(color_picker(
                        "theme-color",
                        hsv,
                        &self.te.drag,
                        p,
                        move |hsv, _w, app| {
                            me.update(app, |d, cx| d.te_picked(slot, hsv, cx));
                        },
                    ))
                    .child(
                        div()
                            .vbox()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(T_SMALL))
                                    .text_color(hsla(p.text_dim))
                                    .child(format!("{}: type a colour like #3b82f6", slot.label())),
                            )
                            .child(div().w(px(92.0)).child(f.clone())),
                    ),
            )
        });
        let mut col = div()
            .vbox()
            .gap(px(6.0))
            .child(section_title("Colours", p))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Click a colour to change it. The preview above shows the change; Save keeps it."),
            )
            .child(grid)
            .children(picker)
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(Btn::primary("theme-colors-save", "Save colours", p).enabled(dirty && !self.te.saving.is_running()).on(cx.listener(|this, _e, _w, cx| this.te_save(cx))))
                    .child(Btn::secondary("theme-colors-revert", "Revert", p).enabled(dirty).on(cx.listener(|this, _e, _w, cx| this.te_revert(cx)))),
            );
        if let Some((ok, m)) = &self.te.msg {
            col = col.child(message(m.clone(), if *ok { p.ok } else { p.danger }));
        }
        Some(col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::theme::builtin_themes;

    #[test]
    fn clear_draft_drops_dirty_draft_message_and_advances_generation() {
        let mut custom = builtin_themes().remove(0);
        custom.id = "custom:test-clear".into();
        let mut draft = Draft::open(&custom).expect("open custom draft");
        draft
            .set_hex(Slot::Foreground, "#112233")
            .expect("valid colour");
        assert!(draft.is_dirty());

        let mut ui = ThemeEditUi {
            draft: Some(draft),
            msg: Some((false, "unsaved".into())),
            picking: Some((Slot::Foreground, Hsv::new(0.5, 0.5, 0.5))),
            ..ThemeEditUi::default()
        };
        let prev_gen = ui.draft_gen.next();
        assert!(ui.draft_gen.is_current(prev_gen));

        ui.clear_draft();

        assert!(ui.draft.is_none());
        assert!(ui.fields.is_empty());
        assert!(ui.msg.is_none());
        assert!(
            ui.picking.is_none(),
            "an open picker never outlives its draft"
        );
        assert!(!ui.draft_gen.is_current(prev_gen));
    }

    #[test]
    fn sync_picking_from_draft_tracks_hex_edits_and_revert_preserving_hue_on_grey() {
        let mut custom = builtin_themes().remove(0);
        custom.id = "custom:test-picking-sync".into();
        let orig_fg = custom.foreground;
        let draft = Draft::open(&custom).expect("open custom draft");
        let mut ui = ThemeEditUi {
            picking: Some((Slot::Foreground, Hsv::from_rgb(orig_fg))),
            draft: Some(draft),
            ..ThemeEditUi::default()
        };

        // Typing a blue hex for the picked slot updates picking HSV to blue.
        ui.draft
            .as_mut()
            .expect("draft")
            .set_hex(Slot::Foreground, "#0000ff")
            .expect("valid blue");
        ui.sync_picking_from_draft(Some(Slot::Foreground));
        let (_, blue_hsv) = ui.picking.expect("picker stays open");
        assert_eq!(blue_hsv.to_rgb(), nekoterm_store::Color::new(0, 0, 255));
        assert!((blue_hsv.h - 240.0).abs() < 0.5, "got {}", blue_hsv.h);

        // Changing a different slot does not touch the open picker.
        ui.draft
            .as_mut()
            .expect("draft")
            .set_hex(Slot::Background, "#ff0000")
            .expect("valid red");
        ui.sync_picking_from_draft(Some(Slot::Background));
        assert_eq!(ui.picking, Some((Slot::Foreground, blue_hsv)));

        // Typing an achromatic grey keeps the previous hue via from_rgb_keeping.
        ui.draft
            .as_mut()
            .expect("draft")
            .set_hex(Slot::Foreground, "#808080")
            .expect("valid grey");
        ui.sync_picking_from_draft(Some(Slot::Foreground));
        let (_, grey_hsv) = ui.picking.expect("picker stays open");
        assert_eq!(
            grey_hsv.to_rgb(),
            nekoterm_store::Color::new(0x80, 0x80, 0x80)
        );
        assert!(
            (grey_hsv.h - 240.0).abs() < 0.5,
            "grey must keep previous hue 240, got {}",
            grey_hsv.h
        );

        // Reverting the draft and syncing with None aligns picking back to the original colour.
        ui.draft.as_mut().expect("draft").revert();
        ui.sync_picking_from_draft(None);
        let (_, reverted_hsv) = ui.picking.expect("picker stays open");
        assert_eq!(reverted_hsv.to_rgb(), orig_fg);
    }
}
