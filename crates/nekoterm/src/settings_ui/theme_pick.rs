//! The state of picking a theme in Settings, as pure logic: which theme the list shows as
//! chosen, what the active terminal previews, and what Apply saves. The saved theme is not
//! copied here (the dialog keeps it in its settings copy), so the two cannot drift apart:
//! every answer takes it as an argument.
//!
//! Rules:
//! - Clicking a theme only chooses it. The active terminal previews the choice (and only the
//!   terminal: the window chrome keeps the saved theme).
//! - Apply saves the choice. Until the saved setting arrives the preview stays, so nothing
//!   flickers.
//! - Leaving the Appearance page, or closing Settings, without Apply drops the choice and the
//!   preview.

/// The theme chosen on the Appearance page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePick {
    chosen: String,
}

impl ThemePick {
    /// Starts on the saved theme: nothing to preview.
    pub fn new(saved: &str) -> ThemePick {
        ThemePick {
            chosen: saved.to_string(),
        }
    }

    /// The theme the list shows as chosen.
    pub fn chosen(&self) -> &str {
        &self.chosen
    }

    /// What the active terminal shows: the choice when it differs from the saved theme,
    /// otherwise nothing special (`None`: the saved theme).
    pub fn preview(&self, saved: &str) -> Option<String> {
        (self.chosen != saved).then(|| self.chosen.clone())
    }

    /// Choose a theme; returns the preview to show.
    pub fn choose(&mut self, id: &str, saved: &str) -> Option<String> {
        self.chosen = id.to_string();
        self.preview(saved)
    }

    /// Is there a choice that Apply would save?
    pub fn pending(&self, saved: &str) -> bool {
        self.chosen != saved
    }

    /// What Apply saves (`None`: the choice is the saved theme already).
    pub fn apply(&self, saved: &str) -> Option<String> {
        self.pending(saved).then(|| self.chosen.clone())
    }

    /// Drop the choice (leaving the page, closing Settings, a revert): back to the saved
    /// theme. Returns whether there was a choice to drop.
    pub fn revert(&mut self, saved: &str) -> bool {
        let had = self.pending(saved);
        self.chosen = saved.to_string();
        had
    }

    /// A save of the chosen theme failed: the choice goes back to what was saved before.
    pub fn rollback(&mut self, previous: &str) {
        self.chosen = previous.to_string();
    }

    /// The saved theme changed under the page (a reset, a revert of all changes, an import):
    /// the choice follows it.
    pub fn follow(&mut self, saved: &str) {
        self.chosen = saved.to_string();
    }
}

/// The name shown beside a theme in the list: whether it is light or dark, as text.
pub fn appearance_word(light: bool) -> &'static str {
    if light { "Light" } else { "Dark" }
}

/// The icon drawn beside the word: a sun for a light theme, a moon for a dark one.
pub fn appearance_icon(light: bool) -> &'static str {
    if light { "\u{2600}" } else { "\u{263e}" }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED: &str = "builtin:neko-dark";
    const OTHER: &str = "builtin:neko-light";

    #[test]
    fn it_starts_on_the_saved_theme_with_nothing_to_preview() {
        let p = ThemePick::new(SAVED);
        assert_eq!(p.chosen(), SAVED);
        assert_eq!(p.preview(SAVED), None);
        assert!(!p.pending(SAVED));
        assert_eq!(p.apply(SAVED), None);
    }

    #[test]
    fn choosing_previews_and_does_not_save() {
        let mut p = ThemePick::new(SAVED);
        assert_eq!(p.choose(OTHER, SAVED), Some(OTHER.to_string()));
        assert!(p.pending(SAVED));
        assert_eq!(p.chosen(), OTHER);
    }

    #[test]
    fn choosing_the_saved_theme_again_ends_the_preview() {
        let mut p = ThemePick::new(SAVED);
        p.choose(OTHER, SAVED);
        assert_eq!(p.choose(SAVED, SAVED), None);
        assert!(!p.pending(SAVED));
    }

    #[test]
    fn apply_saves_the_choice_and_then_nothing_is_pending() {
        let mut p = ThemePick::new(SAVED);
        p.choose(OTHER, SAVED);
        assert_eq!(p.apply(SAVED), Some(OTHER.to_string()));
        // The saved setting arrives: the same choice is now the saved theme.
        assert_eq!(p.preview(OTHER), None);
        assert!(!p.pending(OTHER));
        assert_eq!(p.apply(OTHER), None);
    }

    #[test]
    fn leaving_without_apply_drops_the_choice() {
        let mut p = ThemePick::new(SAVED);
        p.choose(OTHER, SAVED);
        assert!(p.revert(SAVED), "there was a choice to drop");
        assert_eq!(p.chosen(), SAVED);
        assert_eq!(p.preview(SAVED), None);
        assert!(!p.revert(SAVED), "nothing left to drop");
    }

    #[test]
    fn a_saved_theme_changed_elsewhere_is_followed() {
        let mut p = ThemePick::new(SAVED);
        p.choose(OTHER, SAVED);
        p.follow("custom:x");
        assert_eq!(p.chosen(), "custom:x");
        assert_eq!(p.preview("custom:x"), None);
    }

    #[test]
    fn the_light_and_dark_marks_have_text_and_an_icon() {
        assert_eq!(appearance_word(true), "Light");
        assert_eq!(appearance_word(false), "Dark");
        assert_ne!(appearance_icon(true), appearance_icon(false));
    }

    #[test]
    fn a_failed_save_puts_the_previous_theme_back_with_no_preview() {
        let mut p = ThemePick::new(SAVED);
        p.choose(OTHER, SAVED);
        assert_eq!(p.apply(SAVED), Some(OTHER.to_string()));
        // The dialog's copy was set to OTHER, then the write failed: back to SAVED.
        p.rollback(SAVED);
        assert_eq!(p.chosen(), SAVED);
        assert_eq!(p.preview(SAVED), None);
    }
}
