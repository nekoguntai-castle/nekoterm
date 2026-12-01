//! The model behind the theme editor: a draft of a custom theme whose colours are edited one
//! slot at a time (foreground, background, cursor, selection and the 16 ANSI colours) and then
//! saved. Built-in themes are read-only: they cannot be opened as a draft; the way to change one
//! is to duplicate it (the store's `duplicate_theme`) and edit the copy.

use nekoterm_store::{Color, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Foreground,
    Background,
    Cursor,
    Selection,
    Ansi(u8),
}

/// Every slot, in the order the editor shows them.
pub fn slots() -> Vec<Slot> {
    let mut v = vec![
        Slot::Foreground,
        Slot::Background,
        Slot::Cursor,
        Slot::Selection,
    ];
    v.extend((0..16).map(Slot::Ansi));
    v
}

const ANSI_NAMES: [&str; 8] = [
    "Black", "Red", "Green", "Yellow", "Blue", "Magenta", "Cyan", "White",
];

impl Slot {
    pub fn label(self) -> String {
        match self {
            Slot::Foreground => "Text".into(),
            Slot::Background => "Background".into(),
            Slot::Cursor => "Cursor".into(),
            Slot::Selection => "Selection".into(),
            Slot::Ansi(i) if i < 8 => ANSI_NAMES[usize::from(i)].into(),
            Slot::Ansi(i) => format!("Bright {}", ANSI_NAMES[usize::from(i % 8)].to_lowercase()),
        }
    }

    /// A stable id for a widget.
    pub fn id(self) -> String {
        match self {
            Slot::Foreground => "foreground".into(),
            Slot::Background => "background".into(),
            Slot::Cursor => "cursor".into(),
            Slot::Selection => "selection".into(),
            Slot::Ansi(i) => format!("ansi{i}"),
        }
    }
}

pub const READ_ONLY: &str = "Built-in themes are read-only. Duplicate it to edit the colours.";

/// A custom theme being edited. `saved` is what the store holds; `edited` has the changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    saved: Theme,
    edited: Theme,
}

impl Draft {
    /// Open `t` for editing; a built-in theme is refused.
    pub fn open(t: &Theme) -> Result<Draft, String> {
        if t.is_builtin() {
            return Err(READ_ONLY.into());
        }
        Ok(Draft {
            saved: t.clone(),
            edited: t.clone(),
        })
    }

    pub fn id(&self) -> &str {
        &self.edited.id
    }

    /// The theme with the edits (what the preview shows and what is saved).
    pub fn theme(&self) -> &Theme {
        &self.edited
    }

    pub fn color(&self, slot: Slot) -> Color {
        match slot {
            Slot::Foreground => self.edited.foreground,
            Slot::Background => self.edited.background,
            Slot::Cursor => self.edited.cursor,
            Slot::Selection => self.edited.selection_bg,
            Slot::Ansi(i) => self.edited.ansi[usize::from(i.min(15))],
        }
    }

    /// Set a slot from typed text (`#rrggbb`, `rrggbb` or `#rgb`). A bad value changes nothing.
    pub fn set_hex(&mut self, slot: Slot, text: &str) -> Result<Color, String> {
        let c = crate::tab_tint::parse(text)
            .ok_or_else(|| "Use a colour like #3b82f6 (six hex digits).".to_string())?;
        self.set(slot, c);
        Ok(c)
    }

    pub fn set(&mut self, slot: Slot, c: Color) {
        match slot {
            Slot::Foreground => self.edited.foreground = c,
            Slot::Background => self.edited.background = c,
            Slot::Cursor => self.edited.cursor = c,
            Slot::Selection => self.edited.selection_bg = c,
            Slot::Ansi(i) => self.edited.ansi[usize::from(i.min(15))] = c,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.edited != self.saved
    }

    /// Whether `slot` differs from the saved theme.
    pub fn slot_changed(&self, slot: Slot) -> bool {
        let before = Draft {
            saved: self.saved.clone(),
            edited: self.saved.clone(),
        };
        before.color(slot) != self.color(slot)
    }

    /// What to write: resh (the theme as the store holds it now) with only the colours this
    /// draft changed put on it, so a rename or other change made meanwhile is not undone.
    pub fn merged_onto(&self, fresh: &Theme) -> Theme {
        let mut out = fresh.clone();
        for slot in slots() {
            if self.slot_changed(slot) {
                match slot {
                    Slot::Foreground => out.foreground = self.edited.foreground,
                    Slot::Background => out.background = self.edited.background,
                    Slot::Cursor => out.cursor = self.edited.cursor,
                    Slot::Selection => out.selection_bg = self.edited.selection_bg,
                    Slot::Ansi(i) => {
                        out.ansi[usize::from(i.min(15))] = self.edited.ansi[usize::from(i.min(15))]
                    }
                }
            }
        }
        out
    }

    /// Drop the edits.
    pub fn revert(&mut self) {
        self.edited = self.saved.clone();
    }

    /// `written` (the snapshot that went to the store) is the saved theme now. Edits made after
    /// the snapshot was taken stay unsaved.
    #[cfg(test)]
    pub fn mark_saved(&mut self, written: &Theme) {
        self.saved = written.clone();
    }

    /// `merged` (what was actually written to the store, merged from `snapshot` onto a fresh store
    /// read) is now the saved theme. Non-colour metadata and any colour slot not modified since
    /// `snapshot` advance to `merged`; slots edited after `snapshot` remain unsaved in `edited`.
    /// Returns only the slots that adopted a different colour from `merged` (changed externally
    /// while the save was in flight) so the UI can sync those fields without disturbing unrelated
    /// in-progress typing.
    pub fn mark_saved_merged(&mut self, snapshot: &Theme, merged: &Theme) -> Vec<Slot> {
        let mut next_edited = merged.clone();
        let mut externally_updated = Vec::new();
        for slot in slots() {
            let cur = theme_color(&self.edited, slot);
            let snap = theme_color(snapshot, slot);
            if cur != snap {
                set_theme_color(&mut next_edited, slot, cur);
            } else if theme_color(merged, slot) != snap {
                externally_updated.push(slot);
            }
        }
        self.saved = merged.clone();
        self.edited = next_edited;
        externally_updated
    }
}

fn theme_color(t: &Theme, slot: Slot) -> Color {
    match slot {
        Slot::Foreground => t.foreground,
        Slot::Background => t.background,
        Slot::Cursor => t.cursor,
        Slot::Selection => t.selection_bg,
        Slot::Ansi(i) => t.ansi[usize::from(i.min(15))],
    }
}

fn set_theme_color(t: &mut Theme, slot: Slot, c: Color) {
    match slot {
        Slot::Foreground => t.foreground = c,
        Slot::Background => t.background = c,
        Slot::Cursor => t.cursor = c,
        Slot::Selection => t.selection_bg = c,
        Slot::Ansi(i) => t.ansi[usize::from(i.min(15))] = c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::Store;
    use nekoterm_store::theme::builtin_themes;

    fn custom() -> Theme {
        let mut t = builtin_themes()[0].clone();
        t.id = "custom-1".into();
        t.name = "Mine".into();
        t
    }

    #[test]
    fn a_built_in_theme_cannot_be_opened() {
        for t in builtin_themes() {
            assert_eq!(Draft::open(&t), Err(READ_ONLY.to_string()), "{}", t.id);
        }
    }

    #[test]
    fn a_duplicate_of_a_built_in_can_be_edited_and_the_original_stays() {
        let store = Store::open_in_memory().expect("in-memory store");
        let base = builtin_themes()[0].clone();
        let copy = store.duplicate_theme(&base.id, "Copy").expect("duplicate");
        assert!(!copy.is_builtin());
        let mut d = Draft::open(&copy).expect("a copy is editable");
        d.set_hex(Slot::Background, "#102030").unwrap();
        store.update_theme(d.theme()).expect("custom themes save");
        let written = d.theme().clone();
        d.mark_saved(&written);
        assert!(!d.is_dirty());
        let back = store.get_theme(&copy.id).unwrap();
        assert_eq!(back.background, Color::new(0x10, 0x20, 0x30));
        // The built-in is untouched and still refuses writes.
        let orig = store.get_theme(&base.id).unwrap();
        assert_eq!(orig.background, base.background);
        let mut forged = orig.clone();
        forged.background = Color::new(1, 2, 3);
        assert!(store.update_theme(&forged).is_err());
    }

    #[test]
    fn an_edit_typed_while_the_write_runs_stays_unsaved() {
        let mut d = Draft::open(&custom()).unwrap();
        d.set_hex(Slot::Background, "#102030").unwrap();
        // The snapshot handed to the background write.
        let written = d.theme().clone();
        // Typed while the write runs.
        d.set_hex(Slot::Cursor, "#0a0b0c").unwrap();
        d.mark_saved(&written);
        assert!(d.is_dirty(), "the newer edit is still unsaved");
        assert!(d.slot_changed(Slot::Cursor));
        assert!(
            !d.slot_changed(Slot::Background),
            "the written edit is saved"
        );
        assert_eq!(d.color(Slot::Cursor), Color::new(0x0a, 0x0b, 0x0c));
    }

    #[test]
    fn saving_writes_only_the_changed_colours_onto_a_fresh_read() {
        let store = Store::open_in_memory().expect("in-memory store");
        let base = builtin_themes()[0].clone();
        let copy = store.duplicate_theme(&base.id, "Copy").expect("duplicate");
        let mut d = Draft::open(&copy).expect("editable");
        d.set_hex(Slot::Background, "#102030").unwrap();
        // Meanwhile the theme is renamed (and another colour changed) elsewhere.
        let mut other = store.get_theme(&copy.id).unwrap();
        other.name = "Renamed".into();
        other.cursor = Color::new(9, 9, 9);
        store.update_theme(&other).unwrap();
        let fresh = store.get_theme(&copy.id).unwrap();
        store.update_theme(&d.merged_onto(&fresh)).unwrap();
        let back = store.get_theme(&copy.id).unwrap();
        assert_eq!(
            back.background,
            Color::new(0x10, 0x20, 0x30),
            "the edit is saved"
        );
        assert_eq!(back.name, "Renamed", "the rename stays");
        assert_eq!(
            back.cursor,
            Color::new(9, 9, 9),
            "a colour not edited here stays"
        );
    }

    #[test]
    fn every_colour_slot_can_be_edited_and_reverted() {
        let mut d = Draft::open(&custom()).unwrap();
        assert_eq!(slots().len(), 20);
        assert!(!d.is_dirty());
        for (n, s) in slots().into_iter().enumerate() {
            let c = Color::new(n as u8, 200, 100);
            d.set(s, c);
            assert_eq!(d.color(s), c, "{s:?}");
            assert!(d.slot_changed(s));
        }
        assert!(d.is_dirty());
        assert_eq!(d.theme().ansi[15], Color::new(19, 200, 100));
        assert_eq!(d.theme().selection_bg, Color::new(3, 200, 100));
        d.revert();
        assert!(!d.is_dirty());
        assert_eq!(d.theme(), &custom());
    }

    #[test]
    fn typed_colours_are_checked_and_a_bad_one_changes_nothing() {
        let mut d = Draft::open(&custom()).unwrap();
        let before = d.color(Slot::Cursor);
        assert!(d.set_hex(Slot::Cursor, "blue").is_err());
        assert!(d.set_hex(Slot::Cursor, "#12345").is_err());
        assert!(d.set_hex(Slot::Cursor, "").is_err());
        assert_eq!(d.color(Slot::Cursor), before);
        assert!(!d.is_dirty());
        assert_eq!(
            d.set_hex(Slot::Cursor, "ABCDEF"),
            Ok(Color::new(0xab, 0xcd, 0xef))
        );
        assert_eq!(
            d.set_hex(Slot::Cursor, "#fff"),
            Ok(Color::new(255, 255, 255))
        );
    }

    #[test]
    fn setting_the_same_colour_is_not_a_change() {
        let mut d = Draft::open(&custom()).unwrap();
        let c = d.color(Slot::Foreground);
        d.set(Slot::Foreground, c);
        assert!(!d.is_dirty());
    }

    #[test]
    fn mark_saved_merged_adopts_concurrent_rename_and_keeps_post_snapshot_edits() {
        let mut d = Draft::open(&custom()).unwrap();
        d.set_hex(Slot::Background, "#102030").unwrap();
        let snapshot = d.theme().clone();
        // Store had a concurrent rename and an edit to an unrelated slot (Selection).
        let mut fresh = custom();
        fresh.name = "Renamed".into();
        fresh.selection_bg = Color::new(1, 2, 3);
        let merged = d.merged_onto(&fresh);
        // Meanwhile the user edited Cursor after pressing Save.
        d.set_hex(Slot::Cursor, "#0a0b0c").unwrap();
        let updated = d.mark_saved_merged(&snapshot, &merged);
        assert_eq!(
            updated,
            vec![Slot::Selection],
            "only externally changed unedited slots are reported for field sync"
        );
        assert_eq!(d.theme().name, "Renamed", "rename adopted");
        assert_eq!(
            d.color(Slot::Selection),
            Color::new(1, 2, 3),
            "concurrent external slot adopted"
        );
        assert!(!d.slot_changed(Slot::Background), "saved edit is clean");
        assert!(
            !d.slot_changed(Slot::Selection),
            "adopted external slot is clean"
        );
        assert!(d.is_dirty(), "post-snapshot Cursor edit stays unsaved");
        assert!(d.slot_changed(Slot::Cursor));
        assert_eq!(d.color(Slot::Cursor), Color::new(0x0a, 0x0b, 0x0c));
    }

    #[test]
    fn slots_have_distinct_labels_and_ids() {
        let all = slots();
        let mut labels: Vec<_> = all.iter().map(|s| s.label()).collect();
        let mut ids: Vec<_> = all.iter().map(|s| s.id()).collect();
        labels.sort();
        labels.dedup();
        ids.sort();
        ids.dedup();
        assert_eq!(labels.len(), 20);
        assert_eq!(ids.len(), 20);
        assert_eq!(Slot::Ansi(9).label(), "Bright red");
    }
}
