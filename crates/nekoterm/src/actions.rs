//! The app's actions and their keyboard shortcuts. Defaults live here; the user's overrides
//! come from the store setting `keybindings` (action text -> chord string, see below).
//! Chords look like `ctrl-shift-t`. Parsing, printing, resolution, conflict detection and
//! validation are pure functions so they are unit tested.
//!
//! # Actions with arguments
//!
//! An [`Action`] is a kind plus typed arguments (`SwitchToTab { index: 3 }`). [`KINDS`] is the
//! one table describing each kind: id, title template, argument schema ([`ArgSpec`]: name,
//! [`ArgType`], default) and, for kinds with a fixed set of useful instances, named
//! [`Preset`]s (id, title, fixed arguments, default chords).
//!
//! `Root::run_action` is the single place an action runs. Split direction and pane target will
//! plug in as new kinds (`split` with a `Choice` direction, a pane-target argument) added to
//! [`KINDS`]; nothing else here needs to change. Nothing is reserved for them yet.
//!
//! # Text form (stored keybindings, later the toolbar)
//!
//! * `id` for an action without arguments: `new_tab`, `quit`. These are exactly the ids stored
//!   before arguments existed, so old settings load unchanged.
//! * `kind:name=value,name=value` for arguments: `switch_to_tab:index=3`,
//!   `open_bookmark:id=0b7f%2C1`. Names come from the kind's schema, in any order when
//!   parsing, in schema order when printing; an argument with a default may be left out when
//!   parsing and is always printed. Values are percent-encoded: every byte outside
//!   `A-Z a-z 0-9 . _ ~ -` is written `%XX`, so `, = : %` never occur raw inside a value.
//! * A preset prints as its own id (`next_tab`), so `cycle_tab:direction=next` parses to the
//!   same action and prints back as `next_tab`. Print then parse always gives the same action.
//!
//! Arguments are untrusted (an imported settings file): they are validated against the schema
//! when parsed ([`parse`]) and again when run ([`Action::validate`]). A stored key that does not
//! parse is kept verbatim and listed in [`Keymap::problems`]; it is never dropped or fatal.

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TabDirection {
    Next,
    Prev,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FontChange {
    Increase,
    Decrease,
    Reset,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    NewTab,
    CloseTab,
    CycleTab {
        direction: TabDirection,
    },
    QuickConnect,
    ToggleSidebar,
    FocusSidebar,
    FocusSearch,
    NewBookmark,
    NewGroup,
    Settings,
    CommandPalette,
    ChangeFontSize {
        change: FontChange,
    },
    ImportExport,
    Secrets,
    LockVault,
    Themes,
    Reconnect,
    /// Leave the application (asks first while sessions are running, like closing a tab does).
    Quit,
    /// Show the tab at this position (1 based, 1..=9). A position with no tab does nothing.
    SwitchToTab {
        index: u8,
    },
    /// Connect to a bookmark in a new tab (a dead connection to it in the active tab is reused).
    OpenBookmark {
        id: String,
    },
}

/// What an argument may hold. (Free text is not here: no action takes any yet.)
#[derive(Clone, Copy, Debug)]
pub enum ArgType {
    /// One of these words.
    Choice(&'static [&'static str]),
    /// A whole number in `min..=max`.
    Int { min: i64, max: i64 },
    /// A bookmark id: 1..=128 characters, no control characters. Whether the bookmark exists
    /// is checked when the action runs.
    BookmarkId,
}

#[derive(Clone, Copy, Debug)]
pub struct ArgSpec {
    pub name: &'static str,
    pub ty: ArgType,
    /// `None`: required.
    pub default: Option<&'static str>,
}

/// A named instance of a kind: its own id (stable, used in settings files), title, fixed
/// arguments and default chords.
pub struct Preset {
    pub id: &'static str,
    pub title: &'static str,
    pub args: &'static [(&'static str, &'static str)],
    pub defaults: &'static [&'static str],
}

pub struct KindInfo {
    pub id: &'static str,
    /// Title; `{name}` is replaced by that argument's value.
    pub title: &'static str,
    pub args: &'static [ArgSpec],
    /// Default chords of the argument-free kind (presets carry their own).
    pub defaults: &'static [&'static str],
    pub presets: &'static [Preset],
}

/// Ctrl+Shift+Q on Linux and Windows (plain Ctrl+Q is the terminal's XON / quoted-insert key, which
/// the shell and its programs need). On macOS the shortcut is Cmd+Q, which the root handles itself
/// (chords here have no platform key), so no chord is listed.
#[cfg(not(target_os = "macos"))]
const QUIT_DEFAULTS: &[&str] = &["ctrl-shift-q"];
#[cfg(target_os = "macos")]
const QUIT_DEFAULTS: &[&str] = &[];

const fn plain(
    id: &'static str,
    title: &'static str,
    defaults: &'static [&'static str],
) -> KindInfo {
    KindInfo {
        id,
        title,
        args: &[],
        defaults,
        presets: &[],
    }
}

/// Registry order is the order of the palette and the keybindings list.
pub const KINDS: &[KindInfo] = &[
    plain("new_tab", "New local tab", &["ctrl-shift-t"]),
    plain("close_tab", "Close tab", &["ctrl-shift-w"]),
    KindInfo {
        id: "cycle_tab",
        title: "Cycle tabs {direction}",
        args: &[ArgSpec {
            name: "direction",
            ty: ArgType::Choice(&["next", "prev"]),
            default: None,
        }],
        defaults: &[],
        presets: &[
            Preset {
                id: "next_tab",
                title: "Next tab",
                args: &[("direction", "next")],
                defaults: &["ctrl-tab"],
            },
            Preset {
                id: "prev_tab",
                title: "Previous tab",
                args: &[("direction", "prev")],
                defaults: &["ctrl-shift-tab"],
            },
        ],
    },
    plain("quick_connect", "SSH quick connect", &["ctrl-shift-n"]),
    plain("toggle_sidebar", "Toggle sidebar", &["ctrl-shift-b"]),
    plain(
        "focus_sidebar",
        "Focus the bookmark list",
        &["ctrl-shift-e"],
    ),
    plain("focus_search", "Search bookmarks", &["ctrl-shift-f"]),
    plain("new_bookmark", "New bookmark", &["ctrl-shift-o"]),
    plain("new_group", "New group", &[]),
    plain("settings", "Settings", &["ctrl-,"]),
    plain("command_palette", "Command palette", &["ctrl-shift-p"]),
    KindInfo {
        id: "change_font_size",
        title: "Change font size ({change})",
        args: &[ArgSpec {
            name: "change",
            ty: ArgType::Choice(&["increase", "decrease", "reset"]),
            default: None,
        }],
        defaults: &[],
        presets: &[
            Preset {
                id: "font_increase",
                title: "Increase font size",
                args: &[("change", "increase")],
                defaults: &["ctrl-=", "ctrl-shift-=", "ctrl-+"],
            },
            Preset {
                id: "font_decrease",
                title: "Decrease font size",
                args: &[("change", "decrease")],
                defaults: &["ctrl--"],
            },
            Preset {
                id: "font_reset",
                title: "Reset font size",
                args: &[("change", "reset")],
                defaults: &["ctrl-0"],
            },
        ],
    },
    plain("import_export", "Import / export", &[]),
    plain("secrets", "Saved passwords", &[]),
    plain("lock_vault", "Lock the password vault", &[]),
    plain("themes", "Themes", &[]),
    plain("reconnect", "Reconnect this tab", &[]),
    plain("quit", "Quit NekoTerm", QUIT_DEFAULTS),
    KindInfo {
        id: "switch_to_tab",
        title: "Switch to tab {index}",
        args: &[ArgSpec {
            name: "index",
            ty: ArgType::Int { min: 1, max: 9 },
            default: None,
        }],
        defaults: &[],
        presets: &[],
    },
    KindInfo {
        id: "open_bookmark",
        title: "Open bookmark {id}",
        args: &[ArgSpec {
            name: "id",
            ty: ArgType::BookmarkId,
            default: None,
        }],
        defaults: &[],
        presets: &[],
    },
];

/// Why a stored or typed action text was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    UnknownAction(String),
    /// The action takes no arguments (or not these).
    UnknownArg {
        action: String,
        arg: String,
    },
    DuplicateArg(String),
    MissingArg(String),
    BadValue {
        arg: String,
        why: String,
    },
    Syntax(&'static str),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Empty => write!(f, "empty action"),
            ParseError::UnknownAction(a) => write!(f, "unknown action \"{a}\""),
            ParseError::UnknownArg { action, arg } => {
                write!(f, "\"{action}\" has no argument \"{arg}\"")
            }
            ParseError::DuplicateArg(a) => write!(f, "argument \"{a}\" given twice"),
            ParseError::MissingArg(a) => write!(f, "missing argument \"{a}\""),
            ParseError::BadValue { arg, why } => write!(f, "argument \"{arg}\": {why}"),
            ParseError::Syntax(s) => write!(f, "{s}"),
        }
    }
}

fn kind_by_id(id: &str) -> Option<&'static KindInfo> {
    KINDS.iter().find(|k| k.id == id)
}

fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn check_value(spec: &ArgSpec, v: &str) -> Result<(), String> {
    match spec.ty {
        ArgType::Choice(words) if words.contains(&v) => Ok(()),
        ArgType::Choice(words) => Err(format!("must be one of {}", words.join(", "))),
        ArgType::Int { min, max } => match v.parse::<i64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(()),
            _ => Err(format!("must be a whole number from {min} to {max}")),
        },
        ArgType::BookmarkId if (1..=128).contains(&v.chars().count()) && !has_control(v) => Ok(()),
        ArgType::BookmarkId => Err("must be 1 to 128 characters without control characters".into()),
    }
}

impl Action {
    /// Kind id and the arguments as text, in schema order.
    fn parts(&self) -> (&'static str, Vec<(&'static str, String)>) {
        let word = |s: &str| s.to_string();
        match self {
            Action::NewTab => ("new_tab", vec![]),
            Action::CloseTab => ("close_tab", vec![]),
            Action::CycleTab { direction } => (
                "cycle_tab",
                vec![(
                    "direction",
                    word(if *direction == TabDirection::Next {
                        "next"
                    } else {
                        "prev"
                    }),
                )],
            ),
            Action::QuickConnect => ("quick_connect", vec![]),
            Action::ToggleSidebar => ("toggle_sidebar", vec![]),
            Action::FocusSidebar => ("focus_sidebar", vec![]),
            Action::FocusSearch => ("focus_search", vec![]),
            Action::NewBookmark => ("new_bookmark", vec![]),
            Action::NewGroup => ("new_group", vec![]),
            Action::Settings => ("settings", vec![]),
            Action::CommandPalette => ("command_palette", vec![]),
            Action::ChangeFontSize { change } => {
                let w = match change {
                    FontChange::Increase => "increase",
                    FontChange::Decrease => "decrease",
                    FontChange::Reset => "reset",
                };
                ("change_font_size", vec![("change", word(w))])
            }
            Action::ImportExport => ("import_export", vec![]),
            Action::Secrets => ("secrets", vec![]),
            Action::LockVault => ("lock_vault", vec![]),
            Action::Themes => ("themes", vec![]),
            Action::Reconnect => ("reconnect", vec![]),
            Action::Quit => ("quit", vec![]),
            Action::SwitchToTab { index } => ("switch_to_tab", vec![("index", index.to_string())]),
            Action::OpenBookmark { id } => ("open_bookmark", vec![("id", id.clone())]),
        }
    }

    fn kind(&self) -> Option<&'static KindInfo> {
        kind_by_id(self.parts().0)
    }

    fn preset(&self) -> Option<&'static Preset> {
        let (k, args) = self.parts();
        kind_by_id(k)?.presets.iter().find(|p| {
            p.args.len() == args.len()
                && p.args
                    .iter()
                    .zip(&args)
                    .all(|((n, v), (an, av))| n == an && v == av)
        })
    }

    /// Check the arguments against the schema. Run before every execution: an action can come
    /// from an imported settings file and a value must not be trusted because it once parsed.
    pub fn validate(&self) -> Result<(), ParseError> {
        let (id, args) = self.parts();
        let kind = kind_by_id(id).ok_or_else(|| ParseError::UnknownAction(id.into()))?;
        for (name, v) in &args {
            let spec = kind.args.iter().find(|s| s.name == *name).ok_or_else(|| {
                ParseError::UnknownArg {
                    action: id.into(),
                    arg: (*name).into(),
                }
            })?;
            check_value(spec, v).map_err(|why| ParseError::BadValue {
                arg: (*name).into(),
                why,
            })?;
        }
        Ok(())
    }

    /// Human title: the preset's, or the kind's template with the arguments filled in.
    pub fn title(&self) -> String {
        if let Some(p) = self.preset() {
            return p.title.to_string();
        }
        let (id, args) = self.parts();
        let mut t = kind_by_id(id).map_or(id, |k| k.title).to_string();
        for (n, v) in args {
            t = t.replace(&format!("{{{n}}}"), &v);
        }
        t
    }

    /// Default chords (only argument-free kinds and presets have any).
    pub fn defaults(&self) -> &'static [&'static str] {
        if let Some(p) = self.preset() {
            return p.defaults;
        }
        match self.kind() {
            Some(k) if k.args.is_empty() => k.defaults,
            _ => &[],
        }
    }

    /// The stable text form (see the module docs).
    pub fn text(&self) -> String {
        if let Some(p) = self.preset() {
            return p.id.to_string();
        }
        let (id, args) = self.parts();
        if args.is_empty() {
            return id.to_string();
        }
        let list: Vec<String> = args
            .iter()
            .map(|(n, v)| format!("{n}={}", pct_encode(v)))
            .collect();
        format!("{id}:{}", list.join(","))
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> Result<String, ParseError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            out.push(hex.ok_or(ParseError::Syntax("bad %XX escape in a value"))?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ParseError::Syntax("a value is not valid UTF-8"))
}

/// Parse the text form. Accepts every id stored before arguments existed.
pub fn parse(text: &str) -> Result<Action, ParseError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ParseError::Empty);
    }
    let (id, rest) = match text.split_once(':') {
        Some((id, rest)) => (id, Some(rest)),
        None => (text, None),
    };
    let mut given: Vec<(String, String)> = Vec::new();
    if let Some(rest) = rest {
        if rest.is_empty() {
            return Err(ParseError::Syntax("arguments expected after \":\""));
        }
        for item in rest.split(',') {
            let (n, v) = item
                .split_once('=')
                .ok_or(ParseError::Syntax("an argument must look like name=value"))?;
            if given.iter().any(|(g, _)| g == n) {
                return Err(ParseError::DuplicateArg(n.into()));
            }
            given.push((n.to_string(), pct_decode(v)?));
        }
    }
    // A preset id stands for its fixed arguments and takes none of its own.
    for k in KINDS {
        if let Some(p) = k.presets.iter().find(|p| p.id == id) {
            if let Some((n, _)) = given.first() {
                return Err(ParseError::UnknownArg {
                    action: id.into(),
                    arg: n.clone(),
                });
            }
            return build(
                k,
                p.args
                    .iter()
                    .map(|(n, v)| (n.to_string(), v.to_string()))
                    .collect(),
            );
        }
    }
    let kind = kind_by_id(id).ok_or_else(|| ParseError::UnknownAction(id.into()))?;
    build(kind, given)
}

fn build(kind: &'static KindInfo, given: Vec<(String, String)>) -> Result<Action, ParseError> {
    for (n, _) in &given {
        if !kind.args.iter().any(|s| s.name == n) {
            return Err(ParseError::UnknownArg {
                action: kind.id.into(),
                arg: n.clone(),
            });
        }
    }
    let mut vals: BTreeMap<&str, String> = BTreeMap::new();
    for spec in kind.args {
        let v = match given.iter().find(|(n, _)| n == spec.name) {
            Some((_, v)) => v.clone(),
            None => spec
                .default
                .map(str::to_string)
                .ok_or_else(|| ParseError::MissingArg(spec.name.into()))?,
        };
        check_value(spec, &v).map_err(|why| ParseError::BadValue {
            arg: spec.name.into(),
            why,
        })?;
        vals.insert(spec.name, v);
    }
    let get = |n: &str| vals.get(n).map(String::as_str).unwrap_or_default();
    let action = match kind.id {
        "new_tab" => Action::NewTab,
        "close_tab" => Action::CloseTab,
        "cycle_tab" => Action::CycleTab {
            direction: if get("direction") == "next" {
                TabDirection::Next
            } else {
                TabDirection::Prev
            },
        },
        "quick_connect" => Action::QuickConnect,
        "toggle_sidebar" => Action::ToggleSidebar,
        "focus_sidebar" => Action::FocusSidebar,
        "focus_search" => Action::FocusSearch,
        "new_bookmark" => Action::NewBookmark,
        "new_group" => Action::NewGroup,
        "settings" => Action::Settings,
        "command_palette" => Action::CommandPalette,
        "change_font_size" => Action::ChangeFontSize {
            change: match get("change") {
                "increase" => FontChange::Increase,
                "decrease" => FontChange::Decrease,
                _ => FontChange::Reset,
            },
        },
        "import_export" => Action::ImportExport,
        "secrets" => Action::Secrets,
        "lock_vault" => Action::LockVault,
        "themes" => Action::Themes,
        "reconnect" => Action::Reconnect,
        "quit" => Action::Quit,
        "switch_to_tab" => Action::SwitchToTab {
            index: get("index")
                .parse()
                .map_err(|_| ParseError::Syntax("index"))?,
        },
        "open_bookmark" => Action::OpenBookmark {
            id: get("id").to_string(),
        },
        other => return Err(ParseError::UnknownAction(other.into())),
    };
    Ok(action)
}

/// Every instance that is listed without asking for an argument, in registry order: the
/// palette entries and the keybinding rows. Argument-free kinds, presets, and kinds whose
/// arguments all have a small fixed set of values (one entry per value). Kinds with open
/// arguments (a bookmark id) are not listed; they exist as stored bindings and, later, toolbar
/// buttons.
pub fn listed() -> Vec<Action> {
    let mut out = Vec::new();
    for k in KINDS {
        if k.args.is_empty() {
            out.extend(parse(k.id).ok());
        } else if !k.presets.is_empty() {
            out.extend(k.presets.iter().filter_map(|p| parse(p.id).ok()));
        } else if let [spec] = k.args {
            let values: Vec<String> = match spec.ty {
                ArgType::Choice(w) => w.iter().map(|s| s.to_string()).collect(),
                ArgType::Int { min, max } if max - min < 16 => {
                    (min..=max).map(|n| n.to_string()).collect()
                }
                _ => Vec::new(),
            };
            out.extend(
                values
                    .into_iter()
                    .filter_map(|v| build(k, vec![(spec.name.to_string(), v)]).ok()),
            );
        }
    }
    out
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
            BindError::Conflict(a) => write!(f, "already used by \"{}\"", a.title()),
            BindError::TerminalNeeds(why) => write!(f, "{why}"),
            BindError::Essential(a) => write!(
                f,
                "\"{}\" must keep a shortcut: otherwise the settings or the command palette could not be reached from the keyboard",
                a.title()
            ),
        }
    }
}

/// A stored binding that was not understood. Kept verbatim (see [`Keymap::overrides`]) and shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyProblem {
    pub key: String,
    pub value: String,
    pub reason: String,
}

/// Defaults plus the user's overrides.
#[derive(Clone, Debug, Default)]
pub struct Keymap {
    /// action -> chords (an override replaces the defaults with exactly one chord;
    /// an empty override string unbinds the action). Holds every [`listed`] action and any
    /// further action (with arguments) the user bound.
    bound: BTreeMap<Action, Vec<Chord>>,
    /// Stored entries that do not parse, written back unchanged.
    unparsed: BTreeMap<String, String>,
    problems: Vec<KeyProblem>,
}

impl Keymap {
    /// Keys are action texts (see the module docs); `id` keys are the ones stored before
    /// actions had arguments.
    pub fn from_overrides(overrides: &BTreeMap<String, String>) -> Keymap {
        let mut bound = BTreeMap::new();
        let mut handled: Vec<String> = Vec::new();
        for a in listed() {
            let key = a.text();
            let mut chords: Vec<Chord> = match overrides.get(&key) {
                Some(o) => Chord::parse(o).into_iter().collect(),
                None => a
                    .defaults()
                    .iter()
                    .filter_map(|d| Chord::parse(d))
                    .collect(),
            };
            // A hand-edited or damaged override must not leave the settings or the palette without a key.
            if chords.is_empty() && ESSENTIAL.contains(&a) {
                chords = a
                    .defaults()
                    .iter()
                    .filter_map(|d| Chord::parse(d))
                    .collect();
            }
            handled.push(key);
            bound.insert(a, chords);
        }
        let mut km = Keymap {
            bound,
            unparsed: BTreeMap::new(),
            problems: Vec::new(),
        };
        for (k, v) in overrides.iter().filter(|(k, _)| !handled.contains(k)) {
            let reason = match parse(k) {
                Err(e) => Some(e.to_string()),
                Ok(a) => match Chord::parse(v) {
                    None => Some("not a key combination".to_string()),
                    // A second spelling of a listed action (`cycle_tab:direction=next` next to
                    // `next_tab`) or of one already bound: the first one wins.
                    Some(_) if km.bound.contains_key(&a) => {
                        Some(format!("same action as \"{}\"", a.text()))
                    }
                    Some(c) => {
                        km.bound.insert(a, vec![c]);
                        None
                    }
                },
            };
            if let Some(reason) = reason {
                km.unparsed.insert(k.clone(), v.clone());
                km.problems.push(KeyProblem {
                    key: k.clone(),
                    value: v.clone(),
                    reason,
                });
            }
        }
        km
    }

    /// Stored bindings that were not accepted (unknown id, bad argument, bad chord).
    pub fn problems(&self) -> &[KeyProblem] {
        &self.problems
    }

    /// The rows of the keybindings list: every listed action in registry order, then the
    /// others the user bound.
    pub fn rows(&self) -> Vec<Action> {
        let mut rows = listed();
        for a in self.bound.keys() {
            if !rows.contains(a) {
                rows.push(a.clone());
            }
        }
        rows
    }

    pub fn chords(&self, a: &Action) -> &[Chord] {
        self.bound.get(a).map_or(&[], Vec::as_slice)
    }

    /// The chord shown next to the action (first binding).
    pub fn label(&self, a: &Action) -> Option<String> {
        self.chords(a).first().map(Chord::pretty)
    }

    pub fn lookup(&self, c: &Chord) -> Option<Action> {
        self.bound
            .iter()
            .find(|(_, v)| v.contains(c))
            .map(|(a, _)| a.clone())
    }

    /// Pairs of actions (kind and arguments both compared) sharing a chord. Empty for a
    /// healthy keymap; loaded overrides are not trusted to be conflict free.
    pub fn conflicts(&self) -> Vec<(Action, Action, Chord)> {
        let mut seen: BTreeMap<&Chord, &Action> = BTreeMap::new();
        let mut out = Vec::new();
        for (a, v) in &self.bound {
            for c in v {
                if let Some(prev) = seen.get(c) {
                    out.push(((*prev).clone(), a.clone(), c.clone()));
                } else {
                    seen.insert(c, a);
                }
            }
        }
        out
    }

    /// Check a chord for `action` without changing anything. Chords that terminal programs
    /// rely on come back as [`BindError::TerminalNeeds`] until confirmed (see `validate_confirmed`).
    pub fn validate(&self, action: &Action, chord: &str) -> Result<Chord, BindError> {
        let c = self.validate_confirmed(action, chord)?;
        match terminal_use(&c) {
            Some(why) => Err(BindError::TerminalNeeds(why)),
            None => Ok(c),
        }
    }

    /// Like `validate`, for a chord whose terminal-use warning the user has accepted.
    pub fn validate_confirmed(&self, action: &Action, chord: &str) -> Result<Chord, BindError> {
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
        if let Some(other) = self.lookup(&c).filter(|o| o != action) {
            return Err(BindError::Conflict(other));
        }
        Ok(c)
    }

    /// Bind `action` to `chord` (replacing its chords). The override to store is returned.
    pub fn rebind(&mut self, action: &Action, chord: &str) -> Result<String, BindError> {
        let c = self.validate(action, chord)?;
        let s = c.to_string_canonical();
        self.bound.insert(action.clone(), vec![c]);
        Ok(s)
    }

    /// `rebind` after the user accepted the terminal-use warning.
    pub fn rebind_confirmed(&mut self, action: &Action, chord: &str) -> Result<String, BindError> {
        let c = self.validate_confirmed(action, chord)?;
        let s = c.to_string_canonical();
        self.bound.insert(action.clone(), vec![c]);
        Ok(s)
    }

    /// Remove an action's shortcut. Refused for the settings and the command palette.
    pub fn unbind(&mut self, action: &Action) -> Result<(), BindError> {
        if ESSENTIAL.contains(action) {
            return Err(BindError::Essential(action.clone()));
        }
        self.bound.insert(action.clone(), Vec::new());
        Ok(())
    }

    pub fn reset(&mut self, action: &Action) {
        let d: Vec<Chord> = action
            .defaults()
            .iter()
            .filter_map(|d| Chord::parse(d))
            .collect();
        if d.is_empty() && !listed().contains(action) {
            // A binding the user added: resetting removes it.
            self.bound.remove(action);
        } else {
            self.bound.insert(action.clone(), d);
        }
    }

    /// The overrides map to store: only what differs from the defaults, plus every stored
    /// entry that was not understood, unchanged.
    pub fn overrides(&self) -> BTreeMap<String, String> {
        let mut out = self.unparsed.clone();
        for (a, cur) in &self.bound {
            let defaults: Vec<Chord> = a
                .defaults()
                .iter()
                .filter_map(|d| Chord::parse(d))
                .collect();
            if *cur != defaults {
                out.insert(
                    a.text(),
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

    fn tab(i: u8) -> Action {
        Action::SwitchToTab { index: i }
    }

    fn bookmark(id: &str) -> Action {
        Action::OpenBookmark { id: id.into() }
    }

    #[test]
    fn ids_are_unique_and_every_listed_action_round_trips() {
        let mut ids: Vec<&str> = KINDS
            .iter()
            .map(|k| k.id)
            .chain(KINDS.iter().flat_map(|k| k.presets.iter().map(|p| p.id)))
            .collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "kind and preset ids share one namespace");
        for a in listed() {
            assert!(a.validate().is_ok(), "{a:?}");
            assert_eq!(parse(&a.text()), Ok(a.clone()), "{a:?}");
            assert!(!a.title().contains('{'), "{a:?} title template left open");
        }
        // Every kind builds from its schema (the match in `build` covers the whole table).
        for k in KINDS {
            if k.args.is_empty() {
                assert!(parse(k.id).is_ok(), "{}", k.id);
            }
        }
    }

    #[test]
    fn text_form_examples_and_round_trip() {
        assert_eq!(tab(3).text(), "switch_to_tab:index=3");
        assert_eq!(parse("switch_to_tab:index=3"), Ok(tab(3)));
        assert_eq!(Action::NewTab.text(), "new_tab");
        // A preset prints as its id; the long spelling parses to the same action.
        let next = Action::CycleTab {
            direction: TabDirection::Next,
        };
        assert_eq!(next.text(), "next_tab");
        assert_eq!(parse("cycle_tab:direction=next"), Ok(next.clone()));
        assert_eq!(parse("next_tab"), Ok(next));
        assert_eq!(
            parse("font_reset"),
            Ok(Action::ChangeFontSize {
                change: FontChange::Reset
            })
        );
        // Values with separators survive.
        for id in ["abc-123", "a,b=c:d%e f", "ünï", "x"] {
            let a = bookmark(id);
            let t = a.text();
            assert!(
                !t[t.find(':').unwrap_or(0) + 1..].contains([' ', ':']),
                "{t}"
            );
            assert_eq!(parse(&t), Ok(a), "{t}");
        }
        assert_eq!(bookmark("a,b").text(), "open_bookmark:id=a%2Cb");
        // Whitespace around the whole text is ignored; argument order is free.
        assert_eq!(parse("  switch_to_tab:index=9 "), Ok(tab(9)));
    }

    #[test]
    fn invalid_text_is_an_error_never_a_panic() {
        assert_eq!(parse(""), Err(ParseError::Empty));
        assert_eq!(parse("nope"), Err(ParseError::UnknownAction("nope".into())));
        assert!(matches!(
            parse("new_tab:index=1"),
            Err(ParseError::UnknownArg { .. })
        ));
        assert!(matches!(
            parse("next_tab:direction=next"),
            Err(ParseError::UnknownArg { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab"),
            Err(ParseError::MissingArg(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:"),
            Err(ParseError::Syntax(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:index"),
            Err(ParseError::Syntax(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:index=1,index=2"),
            Err(ParseError::DuplicateArg(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:index=0"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=10"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=-1"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=999999999999999999999999"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=x"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("cycle_tab:direction=sideways"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id="),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id=%00"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id=%0A"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse(&format!("open_bookmark:id={}", "a".repeat(129))),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id=%ZZ"),
            Err(ParseError::Syntax(_))
        ));
        assert!(
            matches!(parse("open_bookmark:id=%C3"), Err(ParseError::Syntax(_))),
            "a lone UTF-8 lead byte"
        );
        assert!(matches!(
            parse("open_bookmark:id=%4"),
            Err(ParseError::Syntax(_))
        ));
        // A value built in code is checked again at run time.
        assert!(tab(0).validate().is_err());
        assert!(tab(10).validate().is_err());
        assert!(bookmark("").validate().is_err());
        assert!(bookmark("bad\nid").validate().is_err());
        assert!(tab(5).validate().is_ok());
    }

    #[test]
    fn legacy_stored_overrides_load_and_save_unchanged() {
        // Exactly what older versions wrote: plain ids, "" for unbound.
        let mut o = BTreeMap::new();
        for (k, v) in [
            ("new_tab", "ctrl-t"),
            ("next_tab", "alt-n"),
            ("font_increase", "alt-i"),
            ("close_tab", ""),
            ("quit", "ctrl-alt-q"),
        ] {
            o.insert(k.to_string(), v.to_string());
        }
        let k = Keymap::from_overrides(&o);
        assert!(k.problems().is_empty());
        assert_eq!(
            k.lookup(&Chord::parse("ctrl-t").expect("c")),
            Some(Action::NewTab)
        );
        assert_eq!(
            k.lookup(&Chord::parse("alt-n").expect("c")),
            Some(Action::CycleTab {
                direction: TabDirection::Next
            })
        );
        assert_eq!(
            k.lookup(&Chord::parse("alt-i").expect("c")),
            Some(Action::ChangeFontSize {
                change: FontChange::Increase
            })
        );
        assert!(k.chords(&Action::CloseTab).is_empty());
        assert_eq!(k.overrides(), o, "written back exactly as stored");
    }

    #[test]
    fn unknown_and_bad_entries_are_kept_verbatim_and_reported() {
        let mut o = BTreeMap::new();
        o.insert("future_action".to_string(), "ctrl-alt-9".to_string());
        o.insert("switch_to_tab:index=42".to_string(), "alt-4".to_string());
        o.insert(
            "open_bookmark:id=srv".to_string(),
            "not a chord".to_string(),
        );
        o.insert("cycle_tab:direction=next".to_string(), "alt-m".to_string());
        o.insert("next_tab".to_string(), "alt-n".to_string());
        o.insert("switch_to_tab:index=1".to_string(), "alt-1".to_string());
        let k = Keymap::from_overrides(&o);
        let bad: Vec<&str> = k.problems().iter().map(|p| p.key.as_str()).collect();
        assert_eq!(bad.len(), 4, "{bad:?}");
        assert!(k.problems().iter().all(|p| !p.reason.is_empty()));
        // None of them bound anything, except the good one.
        assert_eq!(k.lookup(&Chord::parse("alt-1").expect("c")), Some(tab(1)));
        assert_eq!(k.lookup(&Chord::parse("alt-4").expect("c")), None);
        assert_eq!(k.lookup(&Chord::parse("alt-m").expect("c")), None);
        // Saving the keymap keeps all of them as they were.
        let out = k.overrides();
        assert_eq!(out, o);
    }

    #[test]
    fn parameterised_bindings_conflict_on_the_full_action() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(k.rebind_confirmed(&tab(1), "alt-1"), Ok("alt-1".into()));
        assert_eq!(
            k.rebind_confirmed(&bookmark("srv"), "alt-b"),
            Ok("alt-b".into())
        );
        // Same kind, other arguments: a different action, so a conflict.
        assert_eq!(
            k.validate_confirmed(&tab(2), "alt-1"),
            Err(BindError::Conflict(tab(1)))
        );
        assert_eq!(
            k.validate_confirmed(&bookmark("other"), "alt-b"),
            Err(BindError::Conflict(bookmark("srv")))
        );
        // The same action again is not.
        assert!(k.validate_confirmed(&tab(1), "alt-1").is_ok());
        assert!(k.validate_confirmed(&bookmark("srv"), "alt-b").is_ok());
        // Against a plain action too.
        assert_eq!(
            k.validate(&tab(2), "ctrl-shift-t"),
            Err(BindError::Conflict(Action::NewTab))
        );
        assert_eq!(k.conflicts(), vec![]);
        assert_eq!(
            BindError::Conflict(tab(1)).to_string(),
            "already used by \"Switch to tab 1\""
        );
        // Hand-edited duplicates are reported, with both full actions.
        let mut o = BTreeMap::new();
        o.insert("switch_to_tab:index=1".to_string(), "alt-x".to_string());
        o.insert("switch_to_tab:index=2".to_string(), "alt-x".to_string());
        let c = Keymap::from_overrides(&o).conflicts();
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].0.clone(), c[0].1.clone()), (tab(1), tab(2)));
    }

    #[test]
    fn extra_bindings_round_trip_show_as_rows_and_reset_removes_them() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.rows().contains(&tab(3)), "listed instances have rows");
        assert!(!k.rows().contains(&bookmark("srv")));
        k.rebind_confirmed(&bookmark("srv"), "alt-b").expect("bind");
        assert_eq!(
            k.rows().last(),
            Some(&bookmark("srv")),
            "added bindings follow the registry rows"
        );
        assert_eq!(k.label(&bookmark("srv")).as_deref(), Some("Alt+B"));
        let o = k.overrides();
        assert_eq!(
            o.get("open_bookmark:id=srv").map(String::as_str),
            Some("alt-b")
        );
        assert_eq!(
            Keymap::from_overrides(&o).lookup(&Chord::parse("alt-b").expect("c")),
            Some(bookmark("srv"))
        );
        k.reset(&bookmark("srv"));
        assert!(k.overrides().is_empty());
        assert!(!k.rows().contains(&bookmark("srv")));
        // A listed parameterised action resets to unbound but keeps its row.
        k.rebind(&tab(4), "ctrl-4").expect("bind");
        k.reset(&tab(4));
        assert!(k.rows().contains(&tab(4)) && k.overrides().is_empty());
        assert_eq!(bookmark("srv").title(), "Open bookmark srv");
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
        assert!(k.problems().is_empty());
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
        let font = |change| Some(Action::ChangeFontSize { change });
        assert_eq!(
            k.lookup(&Chord::from_key("=", true, false, false)),
            font(FontChange::Increase)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("+", true, false, false)),
            font(FontChange::Increase)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("-", true, false, false)),
            font(FontChange::Decrease)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("0", true, false, false)),
            font(FontChange::Reset)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("tab", true, false, false)),
            Some(Action::CycleTab {
                direction: TabDirection::Next
            })
        );
        assert_eq!(
            k.lookup(&Chord::from_key("tab", true, false, true)),
            Some(Action::CycleTab {
                direction: TabDirection::Prev
            })
        );
        assert_eq!(
            k.lookup(&Chord::from_key("c", true, false, false)),
            None,
            "Ctrl+C is the shell's"
        );
        assert_eq!(
            k.label(&Action::CommandPalette).as_deref(),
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
            assert_eq!(k.label(&Action::Quit).as_deref(), Some("Ctrl+Shift+Q"));
        }
    }

    #[test]
    fn rebinding_detects_conflicts_and_reserved_keys() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        let (new_tab, new_group, settings) = (Action::NewTab, Action::NewGroup, Action::Settings);
        assert_eq!(
            k.rebind(&new_tab, "ctrl-shift-w"),
            Err(BindError::Conflict(Action::CloseTab))
        );
        assert_eq!(
            k.rebind(&new_tab, "ctrl-shift-w").unwrap_err().to_string(),
            "already used by \"Close tab\""
        );
        assert_eq!(k.rebind(&new_tab, "t"), Err(BindError::NeedsModifier));
        assert_eq!(
            k.rebind(&new_tab, "ctrl-c"),
            Err(BindError::ReservedByTerminal)
        );
        assert_eq!(k.rebind(&new_tab, "banana"), Err(BindError::NeedsModifier));
        assert_eq!(k.rebind(&new_tab, "ctrl-"), Err(BindError::Unparsable));
        // Re-binding an action to its own chord is not a conflict.
        assert_eq!(
            k.rebind(&new_tab, "ctrl-shift-t"),
            Ok("ctrl-shift-t".into())
        );
        // A free chord works and frees the old one.
        assert!(matches!(
            k.rebind(&new_tab, "alt-t"),
            Err(BindError::TerminalNeeds(_))
        ));
        assert_eq!(k.rebind_confirmed(&new_tab, "alt-t"), Ok("alt-t".into()));
        assert_eq!(
            k.lookup(&Chord::from_key("t", false, true, false)),
            Some(Action::NewTab)
        );
        assert_eq!(k.lookup(&Chord::from_key("t", true, false, true)), None);
        assert_eq!(
            k.rebind(&new_group, "ctrl-shift-t"),
            Ok("ctrl-shift-t".into())
        );
        // A bare function key is allowed, but only after a warning.
        assert!(matches!(
            k.rebind(&settings, "f12"),
            Err(BindError::TerminalNeeds(_))
        ));
        assert_eq!(k.rebind_confirmed(&settings, "f12"), Ok("f12".into()));
    }

    #[test]
    fn overrides_round_trip_and_hold_only_differences() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.overrides().is_empty());
        k.rebind_confirmed(&Action::Settings, "alt-s")
            .expect("rebind");
        k.unbind(&Action::CloseTab).expect("unbind");
        let o = k.overrides();
        assert_eq!(o.len(), 2);
        assert_eq!(o.get("settings").map(String::as_str), Some("alt-s"));
        assert_eq!(o.get("close_tab").map(String::as_str), Some(""));
        let k2 = Keymap::from_overrides(&o);
        assert_eq!(
            k2.lookup(&Chord::from_key("s", false, true, false)),
            Some(Action::Settings)
        );
        assert!(k2.chords(&Action::CloseTab).is_empty());
        let mut k3 = k2.clone();
        k3.reset(&Action::Settings);
        k3.reset(&Action::CloseTab);
        assert!(k3.overrides().is_empty());
    }

    #[test]
    fn keys_the_terminal_needs_are_refused_or_warned_about() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        let g = Action::NewGroup;
        // Refused outright: a bare key, and Ctrl+letter (Ctrl+C, Ctrl+D, Ctrl+Z, ...).
        for c in ["c", "d", "z", "enter", "tab", "a"] {
            assert!(
                matches!(k.validate(&g, c), Err(BindError::NeedsModifier)),
                "{c}"
            );
        }
        for c in ["ctrl-c", "ctrl-d", "ctrl-z", "ctrl-r", "ctrl-a"] {
            assert_eq!(k.validate(&g, c), Err(BindError::ReservedByTerminal), "{c}");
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
            match k.validate(&g, c) {
                Err(BindError::TerminalNeeds(why)) => assert!(!why.is_empty(), "{c}"),
                other => panic!("{c}: {other:?}"),
            }
            assert!(k.validate_confirmed(&g, c).is_ok(), "{c} once confirmed");
        }
        // Ordinary app chords pass without a warning.
        for c in ["ctrl-shift-j", "ctrl-alt-j", "ctrl-9", "ctrl-1"] {
            assert!(k.validate(&g, c).is_ok(), "{c}");
        }
    }

    #[test]
    fn settings_and_the_palette_cannot_be_left_without_a_shortcut() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(
            k.unbind(&Action::Settings),
            Err(BindError::Essential(Action::Settings))
        );
        assert_eq!(
            k.unbind(&Action::CommandPalette),
            Err(BindError::Essential(Action::CommandPalette))
        );
        assert!(!k.chords(&Action::Settings).is_empty());
        assert!(
            k.unbind(&Action::CloseTab).is_ok(),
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
        assert!(!k.chords(&Action::Settings).is_empty());
        assert!(!k.chords(&Action::CommandPalette).is_empty());
        assert!(
            k.chords(&Action::CloseTab).is_empty(),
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
