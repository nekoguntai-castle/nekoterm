//! The app's actions and their keyboard shortcuts. Defaults live here; the user's
//! overrides come from the store setting `keybindings` (action id -> chord string).
//! Chords look like `ctrl-shift-t`. Resolution, conflict detection and validation are
//! pure functions so they are unit tested.

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    QuickConnect,
    ToggleSidebar,
    FocusSidebar,
    FocusSearch,
    NewBookmark,
    NewGroup,
    Settings,
    CommandPalette,
    FontIncrease,
    FontDecrease,
    FontReset,
    ImportExport,
    Secrets,
    LockVault,
    Themes,
    Reconnect,
    ToggleLogging,
    OpenLogFolder,
    /// Serial and telnet tabs: what the status bar offers with the mouse, for the keyboard.
    SerialToggleDtr,
    SerialToggleRts,
    SerialSendBreak,
    SerialBaudUp,
    SerialBaudDown,
    TelnetDetails,
    DismissNotices,
    NoticeHistory,
    /// Leave the application (asks first while sessions are running, like closing a tab does).
    Quit,
}

pub struct ActionInfo {
    pub action: Action,
    /// Stable id used in the settings file.
    pub id: &'static str,
    pub title: &'static str,
    /// Default chords (the first one is shown).
    pub defaults: &'static [&'static str],
}

/// Ctrl+Shift+Q on Linux and Windows (plain Ctrl+Q is the terminal's XON / quoted-insert key, which
/// the shell and its programs need). On macOS the shortcut is Cmd+Q, which the root handles itself
/// (chords here have no platform key), so no chord is listed.
#[cfg(not(target_os = "macos"))]
const QUIT_DEFAULTS: &[&str] = &["ctrl-shift-q"];
#[cfg(target_os = "macos")]
const QUIT_DEFAULTS: &[&str] = &[];

pub const ACTIONS: &[ActionInfo] = &[
    ActionInfo {
        action: Action::NewTab,
        id: "new_tab",
        title: "New local tab",
        defaults: &["ctrl-shift-t"],
    },
    ActionInfo {
        action: Action::CloseTab,
        id: "close_tab",
        title: "Close tab",
        defaults: &["ctrl-shift-w"],
    },
    ActionInfo {
        action: Action::NextTab,
        id: "next_tab",
        title: "Next tab",
        defaults: &["ctrl-tab"],
    },
    ActionInfo {
        action: Action::PrevTab,
        id: "prev_tab",
        title: "Previous tab",
        defaults: &["ctrl-shift-tab"],
    },
    ActionInfo {
        action: Action::QuickConnect,
        id: "quick_connect",
        title: "SSH quick connect",
        defaults: &["ctrl-shift-n"],
    },
    ActionInfo {
        action: Action::ToggleSidebar,
        id: "toggle_sidebar",
        title: "Toggle sidebar",
        defaults: &["ctrl-shift-b"],
    },
    ActionInfo {
        action: Action::FocusSidebar,
        id: "focus_sidebar",
        title: "Focus the bookmark list",
        defaults: &["ctrl-shift-e"],
    },
    ActionInfo {
        action: Action::FocusSearch,
        id: "focus_search",
        title: "Search bookmarks",
        defaults: &["ctrl-shift-f"],
    },
    ActionInfo {
        action: Action::NewBookmark,
        id: "new_bookmark",
        title: "New bookmark",
        defaults: &["ctrl-shift-o"],
    },
    ActionInfo {
        action: Action::NewGroup,
        id: "new_group",
        title: "New group",
        defaults: &[],
    },
    ActionInfo {
        action: Action::Settings,
        id: "settings",
        title: "Settings",
        defaults: &["ctrl-,"],
    },
    ActionInfo {
        action: Action::CommandPalette,
        id: "command_palette",
        title: "Command palette",
        defaults: &["ctrl-shift-p"],
    },
    ActionInfo {
        action: Action::FontIncrease,
        id: "font_increase",
        title: "Increase font size",
        defaults: &["ctrl-=", "ctrl-shift-=", "ctrl-+"],
    },
    ActionInfo {
        action: Action::FontDecrease,
        id: "font_decrease",
        title: "Decrease font size",
        defaults: &["ctrl--"],
    },
    ActionInfo {
        action: Action::FontReset,
        id: "font_reset",
        title: "Reset font size",
        defaults: &["ctrl-0"],
    },
    ActionInfo {
        action: Action::ImportExport,
        id: "import_export",
        title: "Import / export",
        defaults: &[],
    },
    ActionInfo {
        action: Action::Secrets,
        id: "secrets",
        title: "Saved passwords",
        defaults: &[],
    },
    ActionInfo {
        action: Action::LockVault,
        id: "lock_vault",
        title: "Lock the password vault",
        defaults: &[],
    },
    ActionInfo {
        action: Action::Themes,
        id: "themes",
        title: "Themes",
        defaults: &[],
    },
    ActionInfo {
        action: Action::Reconnect,
        id: "reconnect",
        title: "Reconnect this tab",
        defaults: &[],
    },
    ActionInfo {
        action: Action::ToggleLogging,
        id: "toggle_logging",
        title: "Start / stop logging this tab",
        defaults: &[],
    },
    ActionInfo {
        action: Action::OpenLogFolder,
        id: "open_log_folder",
        title: "Open the log folder",
        defaults: &[],
    },
    ActionInfo {
        action: Action::SerialToggleDtr,
        id: "serial_toggle_dtr",
        title: "Serial: toggle DTR",
        defaults: &[],
    },
    ActionInfo {
        action: Action::SerialToggleRts,
        id: "serial_toggle_rts",
        title: "Serial: toggle RTS",
        defaults: &[],
    },
    ActionInfo {
        action: Action::SerialSendBreak,
        id: "serial_send_break",
        title: "Serial: send BREAK",
        defaults: &[],
    },
    ActionInfo {
        action: Action::SerialBaudUp,
        id: "serial_baud_up",
        title: "Serial: next faster baud rate",
        defaults: &[],
    },
    ActionInfo {
        action: Action::SerialBaudDown,
        id: "serial_baud_down",
        title: "Serial: next slower baud rate",
        defaults: &[],
    },
    ActionInfo {
        action: Action::TelnetDetails,
        id: "telnet_details",
        title: "Telnet: show negotiated options",
        defaults: &[],
    },
    ActionInfo {
        action: Action::DismissNotices,
        id: "dismiss_notices",
        title: "Dismiss this tab's notices",
        defaults: &[],
    },
    ActionInfo {
        action: Action::NoticeHistory,
        id: "notice_history",
        title: "Show this tab's notice history",
        defaults: &[],
    },
    ActionInfo {
        action: Action::Quit,
        id: "quit",
        title: "Quit NekoTerm",
        defaults: QUIT_DEFAULTS,
    },
];

pub fn info(a: Action) -> &'static ActionInfo {
    // ACTIONS lists every variant (a test checks it); a miss would be a programming error,
    // answered with the first entry rather than a panic.
    ACTIONS
        .iter()
        .find(|i| i.action == a)
        .unwrap_or(&ACTIONS[0])
}

#[cfg(test)]
pub fn from_id(id: &str) -> Option<Action> {
    ACTIONS.iter().find(|i| i.id == id).map(|i| i.action)
}

/// A parsed key chord.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: String,
}

impl Chord {
    pub fn parse(s: &str) -> Option<Chord> {
        let s = s.trim().to_lowercase();
        if s.is_empty() {
            return None;
        }
        let mut c = Chord {
            ctrl: false,
            alt: false,
            shift: false,
            key: String::new(),
        };
        // The key may itself be "-" ("ctrl--"), so split from the left on known modifiers only.
        let mut rest = s.as_str();
        loop {
            if let Some(r) = rest.strip_prefix("ctrl-") {
                c.ctrl = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("alt-") {
                c.alt = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("shift-") {
                c.shift = true;
                rest = r;
            } else {
                break;
            }
        }
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return None;
        }
        c.key = rest.to_string();
        Some(c)
    }

    /// From a key press. `key` is gpui's key name.
    pub fn from_key(key: &str, ctrl: bool, alt: bool, shift: bool) -> Chord {
        Chord {
            ctrl,
            alt,
            shift,
            key: key.to_lowercase(),
        }
    }

    pub fn to_string_canonical(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s += "ctrl-";
        }
        if self.alt {
            s += "alt-";
        }
        if self.shift {
            s += "shift-";
        }
        s + &self.key
    }

    /// Display form, `Ctrl+Shift+T`.
    pub fn pretty(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        let mut k = self.key.clone();
        if k.chars().count() == 1 {
            k = k.to_uppercase();
        } else if let Some(f) = k.get(..1) {
            k = f.to_uppercase() + &k[1..];
        }
        parts.push(k);
        parts.join("+")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindError {
    Unparsable,
    /// Needs Ctrl or Alt (a bare key would be typed into the terminal).
    NeedsModifier,
    /// Ctrl+letter without Shift/Alt belongs to the shell (Ctrl+C, Ctrl+D, ...).
    ReservedByTerminal,
    Conflict(Action),
    /// Valid, but terminal programs use this key (the text says which): binding it needs an
    /// explicit confirmation.
    TerminalNeeds(&'static str),
    /// This action must keep a shortcut: without it the settings or the command palette
    /// would be unreachable from the keyboard.
    Essential(Action),
}

/// Actions that must always have a shortcut (the way back into every other setting).
pub const ESSENTIAL: &[Action] = &[Action::Settings, Action::CommandPalette];

/// Why a chord that is allowed to be bound still collides with what terminal programs expect.
pub fn terminal_use(c: &Chord) -> Option<&'static str> {
    let single = c.key.chars().count() == 1;
    let letter_or_digit = single && c.key.chars().all(|ch| ch.is_ascii_alphanumeric());
    if is_function_key(&c.key) && !c.ctrl && !c.alt && !c.shift {
        return Some(
            "plain function keys are used by full-screen programs (F1 help, F10 menus in htop, mc, vim)",
        );
    }
    if matches!(
        c.key.as_str(),
        "enter" | "tab" | "escape" | "backspace" | "space"
    ) && (c.ctrl || c.alt)
    {
        return Some(
            "Enter, Tab, Escape, Backspace and Space with Ctrl or Alt are sent to the program in the terminal",
        );
    }
    if c.alt && !c.ctrl && letter_or_digit {
        return Some(
            "Alt+letter is how shells and editors (readline, Emacs) receive their meta keys, for example word movement",
        );
    }
    if c.ctrl && !c.alt && matches!(c.key.as_str(), "\\" | "]" | "[" | "^" | "_" | "@") {
        return Some(
            "this is a control character (Ctrl+\\ quits a program, Ctrl+] is telnet's escape)",
        );
    }
    if c.ctrl
        && !c.alt
        && matches!(
            c.key.as_str(),
            "left" | "right" | "up" | "down" | "home" | "end" | "delete" | "pageup" | "pagedown"
        )
    {
        return Some(
            "Ctrl with arrows, Home, End, Delete or Page keys moves by words or lines in shells and editors",
        );
    }
    None
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::Unparsable => write!(f, "that is not a key combination"),
            BindError::NeedsModifier => write!(
                f,
                "use Ctrl or Alt with the key; a bare key would be typed into the terminal"
            ),
            BindError::ReservedByTerminal => write!(
                f,
                "Ctrl+letter is used by the shell (Ctrl+C, Ctrl+D, ...); add Shift or Alt"
            ),
            BindError::Conflict(a) => write!(f, "already used by \"{}\"", info(*a).title),
            BindError::TerminalNeeds(why) => write!(f, "{why}"),
            BindError::Essential(a) => write!(
                f,
                "\"{}\" must keep a shortcut: otherwise the settings or the command palette could not be reached from the keyboard",
                info(*a).title
            ),
        }
    }
}

/// Defaults plus the user's overrides.
#[derive(Clone, Debug, Default)]
pub struct Keymap {
    /// action -> chords (an override replaces the defaults with exactly one chord;
    /// an empty override string unbinds the action).
    bound: BTreeMap<Action, Vec<Chord>>,
}

impl Keymap {
    pub fn from_overrides(overrides: &BTreeMap<String, String>) -> Keymap {
        let mut bound = BTreeMap::new();
        for i in ACTIONS {
            let mut chords: Vec<Chord> = match overrides.get(i.id) {
                Some(o) => Chord::parse(o).into_iter().collect(),
                None => i.defaults.iter().filter_map(|d| Chord::parse(d)).collect(),
            };
            // A hand-edited or damaged override must not leave the settings or the palette without a key.
            if chords.is_empty() && ESSENTIAL.contains(&i.action) {
                chords = i.defaults.iter().filter_map(|d| Chord::parse(d)).collect();
            }
            bound.insert(i.action, chords);
        }
        Keymap { bound }
    }

    pub fn chords(&self, a: Action) -> &[Chord] {
        self.bound.get(&a).map_or(&[], Vec::as_slice)
    }

    /// The chord shown next to the action (first binding).
    pub fn label(&self, a: Action) -> Option<String> {
        self.chords(a).first().map(Chord::pretty)
    }

    pub fn lookup(&self, c: &Chord) -> Option<Action> {
        self.bound
            .iter()
            .find(|(_, v)| v.contains(c))
            .map(|(a, _)| *a)
    }

    /// Pairs of actions sharing a chord. Empty for a healthy keymap; loaded overrides
    /// are not trusted to be conflict free.
    pub fn conflicts(&self) -> Vec<(Action, Action, Chord)> {
        let mut seen: BTreeMap<&Chord, Action> = BTreeMap::new();
        let mut out = Vec::new();
        for (a, v) in &self.bound {
            for c in v {
                if let Some(prev) = seen.get(c) {
                    out.push((*prev, *a, c.clone()));
                } else {
                    seen.insert(c, *a);
                }
            }
        }
        out
    }

    /// Check a chord for `action` without changing anything. Chords that terminal programs
    /// rely on come back as [`BindError::TerminalNeeds`] until confirmed (see `validate_confirmed`).
    pub fn validate(&self, action: Action, chord: &str) -> Result<Chord, BindError> {
        let c = self.validate_confirmed(action, chord)?;
        match terminal_use(&c) {
            Some(why) => Err(BindError::TerminalNeeds(why)),
            None => Ok(c),
        }
    }

    /// Like `validate`, for a chord whose terminal-use warning the user has accepted.
    pub fn validate_confirmed(&self, action: Action, chord: &str) -> Result<Chord, BindError> {
        let c = Chord::parse(chord).ok_or(BindError::Unparsable)?;
        if !c.ctrl && !c.alt && !is_function_key(&c.key) {
            return Err(BindError::NeedsModifier);
        }
        if c.ctrl
            && !c.alt
            && !c.shift
            && c.key.chars().count() == 1
            && c.key.chars().all(|ch| ch.is_ascii_alphabetic())
        {
            return Err(BindError::ReservedByTerminal);
        }
        if let Some(other) = self.lookup(&c).filter(|o| *o != action) {
            return Err(BindError::Conflict(other));
        }
        Ok(c)
    }

    /// Bind `action` to `chord` (replacing its chords). The override to store is returned.
    pub fn rebind(&mut self, action: Action, chord: &str) -> Result<String, BindError> {
        let c = self.validate(action, chord)?;
        let s = c.to_string_canonical();
        self.bound.insert(action, vec![c]);
        Ok(s)
    }

    /// `rebind` after the user accepted the terminal-use warning.
    pub fn rebind_confirmed(&mut self, action: Action, chord: &str) -> Result<String, BindError> {
        let c = self.validate_confirmed(action, chord)?;
        let s = c.to_string_canonical();
        self.bound.insert(action, vec![c]);
        Ok(s)
    }

    /// Remove an action's shortcut. Refused for the settings and the command palette.
    pub fn unbind(&mut self, action: Action) -> Result<(), BindError> {
        if ESSENTIAL.contains(&action) {
            return Err(BindError::Essential(action));
        }
        self.bound.insert(action, Vec::new());
        Ok(())
    }

    pub fn reset(&mut self, action: Action) {
        let d = info(action)
            .defaults
            .iter()
            .filter_map(|d| Chord::parse(d))
            .collect();
        self.bound.insert(action, d);
    }

    /// The overrides map to store: only what differs from the defaults.
    pub fn overrides(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for i in ACTIONS {
            let defaults: Vec<Chord> = i.defaults.iter().filter_map(|d| Chord::parse(d)).collect();
            let cur = self.chords(i.action);
            if cur != defaults.as_slice() {
                out.insert(
                    i.id.to_string(),
                    cur.first()
                        .map(Chord::to_string_canonical)
                        .unwrap_or_default(),
                );
            }
        }
        out
    }
}

fn is_function_key(k: &str) -> bool {
    k.len() >= 2 && k.starts_with('f') && k[1..].chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_is_listed_once_with_unique_ids() {
        let mut ids: Vec<&str> = ACTIONS.iter().map(|i| i.id).collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n);
        for i in ACTIONS {
            assert_eq!(info(i.action).id, i.id);
            assert_eq!(from_id(i.id), Some(i.action));
        }
    }

    #[test]
    fn chords_parse_and_print() {
        let c = Chord::parse("Ctrl-Shift-T").expect("parse");
        assert_eq!(
            (c.ctrl, c.shift, c.alt, c.key.as_str()),
            (true, true, false, "t")
        );
        assert_eq!(c.to_string_canonical(), "ctrl-shift-t");
        assert_eq!(c.pretty(), "Ctrl+Shift+T");
        let minus = Chord::parse("ctrl--").expect("minus");
        assert_eq!(minus.key, "-");
        assert_eq!(Chord::parse("ctrl-,").expect("comma").key, ",");
        assert_eq!(Chord::parse("ctrl-tab").expect("tab").pretty(), "Ctrl+Tab");
        assert!(Chord::parse("").is_none());
        assert!(Chord::parse("ctrl-").is_none());
        assert!(Chord::parse("ctrl a").is_none());
    }

    #[test]
    fn default_keymap_has_no_conflicts_and_resolves_keys() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.conflicts().is_empty());
        assert_eq!(
            k.lookup(&Chord::from_key("t", true, false, true)),
            Some(Action::NewTab)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("b", true, false, true)),
            Some(Action::ToggleSidebar)
        );
        assert_eq!(
            k.lookup(&Chord::from_key(",", true, false, false)),
            Some(Action::Settings)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("=", true, false, false)),
            Some(Action::FontIncrease)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("-", true, false, false)),
            Some(Action::FontDecrease)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("0", true, false, false)),
            Some(Action::FontReset)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("c", true, false, false)),
            None,
            "Ctrl+C is the shell's"
        );
        assert_eq!(
            k.label(Action::CommandPalette).as_deref(),
            Some("Ctrl+Shift+P")
        );
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(
                k.lookup(&Chord::from_key("q", true, false, true)),
                Some(Action::Quit)
            );
            assert_eq!(
                k.lookup(&Chord::from_key("q", true, false, false)),
                None,
                "plain Ctrl+Q stays with the shell (XON, quoted insert)"
            );
            assert_eq!(k.label(Action::Quit).as_deref(), Some("Ctrl+Shift+Q"));
        }
    }

    #[test]
    fn rebinding_detects_conflicts_and_reserved_keys() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(
            k.rebind(Action::NewTab, "ctrl-shift-w"),
            Err(BindError::Conflict(Action::CloseTab))
        );
        assert_eq!(
            k.rebind(Action::NewTab, "ctrl-shift-w")
                .unwrap_err()
                .to_string(),
            "already used by \"Close tab\""
        );
        assert_eq!(k.rebind(Action::NewTab, "t"), Err(BindError::NeedsModifier));
        assert_eq!(
            k.rebind(Action::NewTab, "ctrl-c"),
            Err(BindError::ReservedByTerminal)
        );
        assert_eq!(
            k.rebind(Action::NewTab, "banana"),
            Err(BindError::NeedsModifier)
        );
        assert_eq!(
            k.rebind(Action::NewTab, "ctrl-"),
            Err(BindError::Unparsable)
        );
        // Re-binding an action to its own chord is not a conflict.
        assert_eq!(
            k.rebind(Action::NewTab, "ctrl-shift-t"),
            Ok("ctrl-shift-t".into())
        );
        // A free chord works and frees the old one.
        assert!(matches!(
            k.rebind(Action::NewTab, "alt-t"),
            Err(BindError::TerminalNeeds(_))
        ));
        assert_eq!(
            k.rebind_confirmed(Action::NewTab, "alt-t"),
            Ok("alt-t".into())
        );
        assert_eq!(
            k.lookup(&Chord::from_key("t", false, true, false)),
            Some(Action::NewTab)
        );
        assert_eq!(k.lookup(&Chord::from_key("t", true, false, true)), None);
        assert_eq!(
            k.rebind(Action::NewGroup, "ctrl-shift-t"),
            Ok("ctrl-shift-t".into())
        );
        // A bare function key is allowed, but only after a warning.
        assert!(matches!(
            k.rebind(Action::Settings, "f12"),
            Err(BindError::TerminalNeeds(_))
        ));
        assert_eq!(
            k.rebind_confirmed(Action::Settings, "f12"),
            Ok("f12".into())
        );
    }

    #[test]
    fn overrides_round_trip_and_hold_only_differences() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.overrides().is_empty());
        k.rebind_confirmed(Action::Settings, "alt-s")
            .expect("rebind");
        k.unbind(Action::CloseTab).expect("unbind");
        let o = k.overrides();
        assert_eq!(o.len(), 2);
        assert_eq!(o.get("settings").map(String::as_str), Some("alt-s"));
        assert_eq!(o.get("close_tab").map(String::as_str), Some(""));
        let k2 = Keymap::from_overrides(&o);
        assert_eq!(
            k2.lookup(&Chord::from_key("s", false, true, false)),
            Some(Action::Settings)
        );
        assert!(k2.chords(Action::CloseTab).is_empty());
        let mut k3 = k2.clone();
        k3.reset(Action::Settings);
        k3.reset(Action::CloseTab);
        assert!(k3.overrides().is_empty());
    }

    #[test]
    fn keys_the_terminal_needs_are_refused_or_warned_about() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        // Refused outright: a bare key, and Ctrl+letter (Ctrl+C, Ctrl+D, Ctrl+Z, ...).
        for c in ["c", "d", "z", "enter", "tab", "a"] {
            assert!(
                matches!(
                    k.validate(Action::NewGroup, c),
                    Err(BindError::NeedsModifier)
                ),
                "{c}"
            );
        }
        for c in ["ctrl-c", "ctrl-d", "ctrl-z", "ctrl-r", "ctrl-a"] {
            assert_eq!(
                k.validate(Action::NewGroup, c),
                Err(BindError::ReservedByTerminal),
                "{c}"
            );
        }
        // Allowed only with an explicit confirmation, and the text says why.
        for c in [
            "alt-b",
            "alt-enter",
            "ctrl-space",
            "ctrl-left",
            "f1",
            "alt-tab",
        ] {
            match k.validate(Action::NewGroup, c) {
                Err(BindError::TerminalNeeds(why)) => assert!(!why.is_empty(), "{c}"),
                other => panic!("{c}: {other:?}"),
            }
            assert!(
                k.validate_confirmed(Action::NewGroup, c).is_ok(),
                "{c} once confirmed"
            );
        }
        // Ordinary app chords pass without a warning.
        for c in ["ctrl-shift-j", "ctrl-alt-j", "ctrl-9", "ctrl-1"] {
            assert!(k.validate(Action::NewGroup, c).is_ok(), "{c}");
        }
    }

    #[test]
    fn settings_and_the_palette_cannot_be_left_without_a_shortcut() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(
            k.unbind(Action::Settings),
            Err(BindError::Essential(Action::Settings))
        );
        assert_eq!(
            k.unbind(Action::CommandPalette),
            Err(BindError::Essential(Action::CommandPalette))
        );
        assert!(!k.chords(Action::Settings).is_empty());
        assert!(
            k.unbind(Action::CloseTab).is_ok(),
            "other actions may be unbound"
        );
        // A stored override that is empty or garbage falls back to the default for those two.
        let mut o = BTreeMap::new();
        o.insert("settings".to_string(), String::new());
        o.insert(
            "command_palette".to_string(),
            "not a chord at all".to_string(),
        );
        o.insert("close_tab".to_string(), String::new());
        let k = Keymap::from_overrides(&o);
        assert!(!k.chords(Action::Settings).is_empty());
        assert!(!k.chords(Action::CommandPalette).is_empty());
        assert!(
            k.chords(Action::CloseTab).is_empty(),
            "a normal action can stay unbound"
        );
    }

    #[test]
    fn hand_edited_conflicting_overrides_are_reported() {
        let mut o = BTreeMap::new();
        o.insert("new_tab".to_string(), "alt-x".to_string());
        o.insert("close_tab".to_string(), "alt-x".to_string());
        let k = Keymap::from_overrides(&o);
        let c = k.conflicts();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].2.to_string_canonical(), "alt-x");
    }
}
