//! "Watch only": a pane that does not send what is typed to its program (formerly "Observe
//! mode"). The words in one place, so the menus, the pane header, the badge and the notices
//! name it alike. What it does: key presses, pastes, quick commands and file transfers are not
//! sent to the pane; its output still shows.

/// The terminal menu's and the pane menu's entry: the pane header button's name, and while it is
/// off the short hint that says what it does (a menu row has no tooltip). The palette says both
/// names ("Watch only (typing is not sent) / allow typing").
pub fn menu_label(on: bool) -> &'static str {
    if on {
        button_label(true)
    } else {
        "Watch only (typing is not sent)"
    }
}

/// The word on the pane header's button.
pub fn button_label(on: bool) -> &'static str {
    if on { "Allow typing" } else { "Watch only" }
}

/// The tooltip of that button.
pub fn button_tip(on: bool) -> &'static str {
    if on {
        "Allow typing in this pane again"
    } else {
        "Watch only: your typing and broadcast input are not sent to this pane"
    }
}

/// The badge on a pane in this mode.
pub const BADGE: &str = "WATCH ONLY";

/// The badge's tooltip.
pub const BADGE_TIP: &str =
    "Watch only: your typing and broadcast input are not sent to this pane. Click to allow typing";

/// Why a key press, paste or other input was not sent.
pub const INPUT_BLOCKED: &str =
    "Watch only is on for this pane: typing is not sent. Turn it off in the pane's menu.";

/// Why a transfer was refused.
pub const TRANSFER_BLOCKED: &str = "Watch only is on for this pane. Turn it off to transfer files.";

/// Why a serial control was refused.
pub const SERIAL_BLOCKED: &str =
    "Watch only is on for this pane. Turn it off to change serial controls.";

/// After "this pane" in a refusal ("tmux was not started: this pane ...").
pub const PANE_IS: &str = "this pane is Watch only (typing is not sent)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_visible_says_observe_and_each_text_says_what_is_blocked() {
        let all = [
            menu_label(false),
            menu_label(true),
            button_label(false),
            button_label(true),
            button_tip(false),
            button_tip(true),
            BADGE,
            BADGE_TIP,
            INPUT_BLOCKED,
            TRANSFER_BLOCKED,
            SERIAL_BLOCKED,
            PANE_IS,
        ];
        for t in all {
            assert!(!t.to_lowercase().contains("observe"), "{t}");
        }
        assert!(menu_label(false).starts_with(button_label(false)));
        assert!(menu_label(false).contains("typing is not sent"));
        assert_eq!(menu_label(true), button_label(true));
        assert!(button_tip(false).contains("broadcast input are not sent"));
        assert!(BADGE_TIP.contains("broadcast input are not sent"));
    }

    #[test]
    fn the_button_and_the_menu_flip_with_the_state() {
        assert_ne!(menu_label(true), menu_label(false));
        assert_eq!(button_label(false), "Watch only");
        assert_eq!(button_label(true), "Allow typing");
    }
}
