//! The words of the bottom bars and first-run toasts that have a long explanation: one brief
//! headline each, the rest behind Details or a tooltip. Kept here as pure strings so a unit test
//! can pin the headline length ([`crate::ui::display::BAR_HEADLINE_MAX`]) and they cannot grow
//! back into paragraphs drawn over the terminal.

use crate::ui::display::display_text;

/// The longest bookmark name shown in the save-password bar (longer ones are cut with an ellipsis).
const NAME_MAX: usize = 24;

/// The save-password bar's one line.
pub fn offer_headline(label: &str) -> String {
    let name = display_text(label, NAME_MAX);
    if name.is_empty() {
        "Save this password?".to_string()
    } else {
        format!("Save the password for \"{name}\"?")
    }
}

/// What "Details" of the save-password bar says.
pub const OFFER_DETAILS: &str = "The password goes to your password vault or the system keychain, never into the bookmark. You will not be asked for it next time.";

/// The quick-connect checkbox.
pub const PRIVATE_LABEL: &str = "Private: save nothing";

/// Its tooltip: everything "save nothing" covers.
pub const PRIVATE_TIP: &str = "A private connection leaves no trace: it is not added to Recent, no bookmark is made, and NekoTerm does not offer to save the password.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::display::BAR_HEADLINE_MAX;

    fn short(s: &str) {
        assert!(
            s.chars().count() <= BAR_HEADLINE_MAX,
            "{} chars (max {BAR_HEADLINE_MAX}): {s}",
            s.chars().count()
        );
    }

    #[test]
    fn every_bar_and_toast_headline_stays_one_brief_line() {
        short(&offer_headline("web"));
        short(&offer_headline(&"x".repeat(500)));
        short(&offer_headline(""));
        short(crate::shell_hint::TEXT);
        short(crate::shell_hint::ACTION);
        short(PRIVATE_LABEL);
    }

    #[test]
    fn the_offer_names_the_bookmark_and_cuts_a_long_name() {
        assert_eq!(offer_headline("web"), "Save the password for \"web\"?");
        assert_eq!(offer_headline(""), "Save this password?");
        assert!(offer_headline(&"x".repeat(500)).contains('\u{2026}'));
    }

    #[test]
    fn the_long_explanations_are_still_there_behind_details() {
        assert!(OFFER_DETAILS.contains("vault"));
        assert!(OFFER_DETAILS.contains("never into the bookmark"));
        assert!(PRIVATE_TIP.contains("Recent") && PRIVATE_TIP.contains("password"));
    }
}
