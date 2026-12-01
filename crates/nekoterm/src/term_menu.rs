//! The terminal's right-click menu: what it holds for a given state, the words that turn text
//! into a link or a web search, and the "Right-click with a selection" setting.
//!
//! Everything here is a pure function of plain data (no window, no clipboard), so each rule is
//! unit tested. The view decides *whether* a right click opens the menu ([`decide`], following
//! the mouse-reporting rules of `mouse.rs`) and what the text under it is; the root builds the
//! menu from [`items`] and runs the answer.

use crate::ui::menu::MenuItem;
use gpui::{Pixels, Point};
use nekoterm_store::settings::AppSettings;

/// The stored choice, under the generic `ui.*` settings keys (absent means the menu).
pub const KEY: &str = "ui.right_click";

/// What a right click does when no full-screen program wants it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RightClick {
    /// Open the menu (the default).
    #[default]
    Menu,
    /// PuTTY style: copy the selection and clear it; with no selection, paste.
    Copy,
}

pub fn serialize(m: RightClick) -> &'static str {
    match m {
        RightClick::Menu => "menu",
        RightClick::Copy => "copy",
    }
}

/// Unknown or missing text means the menu: a value from a newer build never breaks right click.
pub fn parse(s: &str) -> RightClick {
    match s {
        "copy" => RightClick::Copy,
        _ => RightClick::Menu,
    }
}

pub fn chosen(s: &AppSettings) -> RightClick {
    s.extra
        .get(KEY)
        .and_then(|v| v.as_str())
        .map_or(RightClick::Menu, parse)
}

/// What the view does with a right-button press on the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The program in the terminal asked for mouse events: the press goes to it.
    Report,
    OpenMenu,
    /// Copy the selection, then clear it.
    CopyAndClear,
    Paste,
}

/// `reporting` is `mouse::reporting(mode, shift)`: a mouse mode is on and Shift is not held.
/// Shift therefore opens the menu (or copies) even in a full-screen program, as it starts a local
/// selection there.
pub fn decide(mode: RightClick, has_selection: bool, reporting: bool) -> Decision {
    if reporting {
        return Decision::Report;
    }
    match (mode, has_selection) {
        (RightClick::Menu, _) => Decision::OpenMenu,
        (RightClick::Copy, true) => Decision::CopyAndClear,
        (RightClick::Copy, false) => Decision::Paste,
    }
}

/// A request from a terminal view to open its menu at a window position.
#[derive(Clone, Debug)]
pub struct MenuRequest {
    pub at: Point<Pixels>,
    /// The selected text (never empty), when there is a selection.
    pub selection: Option<String>,
    /// A web link: the selection when it is one, else the one under the cursor.
    pub url: Option<String>,
    /// Prompt line of the finished command block under the right-click, if any.
    pub block_prompt_line: Option<nekoterm_core::shell_integration::marks::LineId>,
}

/// What the menu is built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuState {
    pub selection: Option<String>,
    pub url: Option<String>,
    /// The pane is an SSH shell (so "Open files" has a host to open).
    pub ssh: bool,
    /// A plain split of this pane opens another session to the same host (`tab_label::split_target`):
    /// the entries say so.
    pub same_host: bool,
    /// How many panes the tab has.
    pub panes: usize,
    /// The tab shows one pane zoomed.
    pub zoomed: bool,
    /// The pane is currently floating above the tiled layout.
    pub floating: bool,
    /// Right-clicked inside a finished command block (offers Select/Copy command output).
    pub has_block: bool,
    /// Asciinema `.cast` recording is active in this pane.
    pub recording: bool,
    /// The chords shown next to the pane entries (the user's own bindings).
    pub keys: PaneKeys,
}

/// The shortcut text for the entries that close or zoom a pane; `None` when unbound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneKeys {
    pub zoom: Option<String>,
    pub float_pane: Option<String>,
    pub close_pane: Option<String>,
    pub close_tab: Option<String>,
    pub find: Option<String>,
    pub last_output: Option<String>,
    pub previous_prompt: Option<String>,
    pub next_prompt: Option<String>,
}

/// What a menu entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Copy,
    Paste,
    SelectAll,
    Find,
    CopyOneLine,
    OpenLink,
    SearchWeb,
    SplitRight,
    SplitDown,
    ZoomPane,
    FloatPane,
    ClosePane,
    OpenFiles,
    CopyLastOutput,
    SelectCommandOutput,
    CopyCommandOutput,
    PreviousPrompt,
    NextPrompt,
    ToggleAsciinemaRecord,
    ExportAsciinema,
}

const IDS: &[(&str, Cmd)] = &[
    ("copy", Cmd::Copy),
    ("paste", Cmd::Paste),
    ("select_all", Cmd::SelectAll),
    ("find", Cmd::Find),
    ("copy_one_line", Cmd::CopyOneLine),
    ("open_link", Cmd::OpenLink),
    ("search_web", Cmd::SearchWeb),
    ("split_right", Cmd::SplitRight),
    ("split_down", Cmd::SplitDown),
    ("zoom_pane", Cmd::ZoomPane),
    ("float_pane", Cmd::FloatPane),
    ("close_pane", Cmd::ClosePane),
    ("open_files", Cmd::OpenFiles),
    ("copy_last_output", Cmd::CopyLastOutput),
    ("select_command_output", Cmd::SelectCommandOutput),
    ("copy_command_output", Cmd::CopyCommandOutput),
    ("previous_prompt", Cmd::PreviousPrompt),
    ("next_prompt", Cmd::NextPrompt),
    ("toggle_asciinema_record", Cmd::ToggleAsciinemaRecord),
    ("export_asciinema", Cmd::ExportAsciinema),
];

pub fn cmd_of(id: &str) -> Option<Cmd> {
    IDS.iter().find(|(i, _)| *i == id).map(|(_, c)| *c)
}

/// The longest selection quoted in the "Search the web" entry.
const LABEL_CHARS: usize = 24;

/// The entries for `state`, top to bottom.
///
/// With a selection: Copy, Paste, Select all, Copy as one line, Open link (only for a link) and
/// Search the web. Without: Paste, Select all, Split right, Split down and, on an SSH pane, Open
/// files, then Zoom pane (several panes only) and Close pane (Close tab with one pane) last.
/// (A link under the cursor with no selection also gets Open link, on top.)
pub fn items(st: &MenuState) -> Vec<MenuItem> {
    let mut v = Vec::new();
    let has_sel = st.selection.is_some();
    if has_sel {
        v.push(MenuItem::new("copy", "Copy").shortcut("Ctrl+Shift+C"));
    } else if st.url.is_some() {
        v.push(MenuItem::new("open_link", "Open link"));
    }
    v.push(MenuItem::new("paste", "Paste").shortcut("Ctrl+Shift+V"));
    v.push(MenuItem::new("select_all", "Select all"));
    let mut find = MenuItem::new("find", "Find in terminal");
    if let Some(k) = &st.keys.find {
        find = find.shortcut(k.clone());
    }
    v.push(find);
    if let Some(sel) = &st.selection {
        v.push(MenuItem::new("copy_one_line", "Copy as one line"));
        if st.url.is_some() {
            v.push(MenuItem::new("open_link", "Open link").separator());
        }
        let mut item = MenuItem::new(
            "search_web",
            format!("Search the web for {}", short_label(sel)),
        );
        item.separator_before = st.url.is_none();
        v.push(item);
    } else {
        let (right, down) = if st.same_host {
            ("Split right (same host)", "Split down (same host)")
        } else {
            ("Split right", "Split down")
        };
        v.push(MenuItem::new("split_right", right).separator());
        v.push(MenuItem::new("split_down", down));
        let several = st.panes > 1;
        if several {
            let label = if st.zoomed {
                "Unzoom pane"
            } else {
                "Zoom pane"
            };
            let mut z = MenuItem::new("zoom_pane", label);
            if let Some(k) = &st.keys.zoom {
                z = z.shortcut(k.clone());
            }
            v.push(z);
        }
        let float_label = if st.floating {
            "Dock pane"
        } else {
            "Float pane"
        };
        let mut fl = MenuItem::new("float_pane", float_label);
        if let Some(k) = &st.keys.float_pane {
            fl = fl.shortcut(k.clone());
        }
        v.push(fl);
        if st.ssh {
            v.push(MenuItem::new("open_files", "Open files for this host"));
        }
        if st.has_block {
            v.push(MenuItem::new("select_command_output", "Select command output").separator());
            v.push(MenuItem::new("copy_command_output", "Copy command output"));
        }
        // The shell-integration commands: they say so when the shell sends no prompt marks.
        for (id, label, key) in [
            (
                "copy_last_output",
                "Copy the last command's output",
                &st.keys.last_output,
            ),
            (
                "previous_prompt",
                "Scroll to the previous prompt",
                &st.keys.previous_prompt,
            ),
            (
                "next_prompt",
                "Scroll to the next prompt",
                &st.keys.next_prompt,
            ),
        ] {
            let mut item = MenuItem::new(id, label);
            if let Some(k) = key {
                item = item.shortcut(k.clone());
            }
            v.push(item);
        }
        let rec_label = if st.recording {
            "Stop recording (.cast)"
        } else {
            "Record terminal (.cast)"
        };
        v.push(MenuItem::new("toggle_asciinema_record", rec_label).separator());
        v.push(MenuItem::new(
            "export_asciinema",
            "Export recording (.cast)...",
        ));
        let (label, key) = if several {
            ("Close pane", &st.keys.close_pane)
        } else {
            ("Close tab", &st.keys.close_tab)
        };
        let mut c = MenuItem::new("close_pane", label).separator();
        if let Some(k) = key {
            c = c.shortcut(k.clone());
        }
        v.push(c);
    }
    v
}

/// Did the tab change under an open menu in a way that changes what Zoom pane / Close pane mean
/// (the tab went from several panes to one, or the other way, or its zoom was switched)? The
/// choice is then dropped: it was made for a different menu.
pub fn pane_entries_stale(st: &MenuState, panes_now: usize, zoomed_now: bool) -> bool {
    (st.panes > 1) != (panes_now > 1) || st.zoomed != zoomed_now
}

/// The selection as it reads in a menu label: one line, short, quoted.
fn short_label(sel: &str) -> String {
    // Control characters become spaces; bidi controls, zero-width and other invisible format
    // characters are dropped (they could reorder or hide what the label shows).
    let one: String = one_line(sel)
        .chars()
        .filter(|c| !crate::ui::display::is_hidden_format_char(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut shown: String = one.chars().take(LABEL_CHARS).collect();
    if one.chars().count() > LABEL_CHARS {
        shown.push('\u{2026}');
    }
    format!("\"{shown}\"")
}

/// The text with every line break (and the spaces around it) replaced by one space: a command
/// that wrapped over several lines, or a list, pasted into one line.
pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

/// Must the open menu close without an answer? The window lost focus, its pane is no longer the
/// active one (closed, another tab or pane), or a palette or dialog opened over it.
pub fn menu_is_stale(
    window_active: bool,
    pane_is_active: bool,
    palette_open: bool,
    modal_open: bool,
) -> bool {
    !window_active || !pane_is_active || palette_open || modal_open
}

// ---------------------------------------------------------------- links and web search

/// Longest link that is recognised or opened.
const URL_MAX: usize = 2048;

/// Longest text sent to a search engine; more is cut (the confirmation shows what is sent).
pub const SEARCH_MAX_CHARS: usize = 200;

/// The search engine's address, up to the encoded query.
pub const SEARCH_BASE: &str = "https://duckduckgo.com/?q=";

/// A web link as it will be opened: the parsed address and its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// `Url::as_str()` of the parsed address: what opens, exactly (a backslash is a slash, a
    /// non-ASCII character is percent-encoded, an upper-case host is lower-case).
    pub href: String,
    /// The host as the address means it: letters, digits, dots (an internationalised name in its
    /// `xn--` form), or an IP address.
    pub host: String,
}

/// `s` as a web link: `http` or `https`, parsed by the `url` crate, with a host and no user name
/// or password (`https://good.example@evil.example/` is refused: the part before `@` is a
/// disguise more often than a login), no spaces, control or invisible characters, and an address
/// that stays within [`URL_MAX`] characters after parsing. Only the parsed form is ever used.
pub fn parse_link(s: &str) -> Option<Link> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > URL_MAX {
        return None;
    }
    if s.chars().any(|c| {
        c.is_whitespace() || c.is_control() || crate::ui::display::is_hidden_format_char(c)
    }) {
        return None;
    }
    // The parser forgives extra slashes (`https:///x` becomes `https://x/`); what is shown and
    // opened must be what was written, so an empty authority is refused here.
    if let Some((_, rest)) = s.split_once("://")
        && rest.starts_with(['/', '\\'])
    {
        return None;
    }
    let u = url::Url::parse(s).ok()?;
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some()
    {
        return None;
    }
    let host = u.host_str().filter(|h| !h.is_empty())?.to_string();
    let href = u.as_str().to_string();
    (href.chars().count() <= URL_MAX).then_some(Link { href, host })
}

/// The address [`parse_link`] makes of `s`.
pub fn as_http_url(s: &str) -> Option<String> {
    parse_link(s).map(|l| l.href)
}

/// The link under column `col` of a row of text (one char per cell), if the word there is one.
/// A word is what lies between white space and the quote and bracket characters that never end
/// up inside a link; sentence punctuation and a closing bracket at the end are not part of it.
pub fn url_in_row(row: &[char], col: usize) -> Option<String> {
    if col >= row.len() {
        return None;
    }
    let stop = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\0');
    // A cell that holds the second half of a wide character is `\0` in the caller's row; it is
    // part of the word, never its edge.
    let edge = |c: char| c != '\0' && stop(c);
    if edge(row[col]) {
        return None;
    }
    let mut a = col;
    while a > 0 && !edge(row[a - 1]) {
        a -= 1;
    }
    let mut b = col;
    while b + 1 < row.len() && !edge(row[b + 1]) {
        b += 1;
    }
    let word: String = row[a..=b].iter().filter(|c| **c != '\0').collect();
    as_http_url(trim_link(&word))
}

/// A link as it is usually written inside a sentence: no opening bracket in front, no sentence
/// punctuation or unbalanced closing bracket behind.
fn trim_link(w: &str) -> &str {
    let mut w = w.trim_start_matches(['(', '[', '{']);
    while let Some(last) = w.chars().last() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => w.matches(')').count() > w.matches('(').count(),
            ']' => w.matches(']').count() > w.matches('[').count(),
            '}' => w.matches('}').count() > w.matches('{').count(),
            _ => false,
        };
        if !strip {
            break;
        }
        w = &w[..w.len() - last.len_utf8()];
    }
    w
}

/// The address a web search for `text` opens, or None when there is nothing to search for.
/// White space collapses to one space, the text is cut at [`SEARCH_MAX_CHARS`] characters, control
/// and invisible characters are dropped, and everything but letters, digits and `-_.~` is
/// percent-encoded (a space as `%20`), so the text cannot add a parameter or change the address.
pub fn search_url(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !crate::ui::display::is_hidden_format_char(*c))
        .map(|c| {
            if c.is_whitespace() || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned: String = cleaned.chars().take(SEARCH_MAX_CHARS).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    let mut url = String::from(SEARCH_BASE);
    for b in cleaned.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                url.push(b as char)
            }
            _ => url.push_str(&format!("%{b:02X}")),
        }
    }
    Some(url)
}

/// The text a search for `text` really sends (what the confirmation shows next to the address).
pub fn search_text(text: &str) -> String {
    let url = search_url(text).unwrap_or_default();
    let q = url.strip_prefix(SEARCH_BASE).unwrap_or("");
    let mut bytes = Vec::new();
    let mut it = q.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let h: Vec<u8> = it.by_ref().take(2).collect();
            if let Some(v) = std::str::from_utf8(&h)
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                bytes.push(v);
            }
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(selection: Option<&str>, url: Option<&str>, ssh: bool) -> MenuState {
        MenuState {
            selection: selection.map(str::to_string),
            url: url.map(str::to_string),
            ssh,
            same_host: false,
            panes: 1,
            zoomed: false,
            floating: false,
            has_block: false,
            recording: false,
            keys: PaneKeys::default(),
        }
    }

    fn ids(st: &MenuState) -> Vec<String> {
        items(st).into_iter().map(|i| i.id).collect()
    }

    #[test]
    fn with_a_selection_the_menu_has_copy_paste_select_all_one_line_and_search() {
        assert_eq!(
            ids(&st(Some("ls -l"), None, false)),
            [
                "copy",
                "paste",
                "select_all",
                "find",
                "copy_one_line",
                "search_web"
            ]
        );
        // The pane actions are for the menu with no selection only.
        assert_eq!(
            ids(&st(Some("ls -l"), None, true)),
            [
                "copy",
                "paste",
                "select_all",
                "find",
                "copy_one_line",
                "search_web"
            ]
        );
    }

    #[test]
    fn a_pane_that_splits_to_the_same_host_says_so() {
        let mut s = st(None, None, true);
        assert_eq!(
            entry(&s, "split_right").map(|i| i.label),
            Some("Split right".into())
        );
        s.same_host = true;
        assert_eq!(
            entry(&s, "split_right").map(|i| i.label),
            Some("Split right (same host)".into())
        );
        assert_eq!(
            entry(&s, "split_down").map(|i| i.label),
            Some("Split down (same host)".into())
        );
    }

    #[test]
    fn open_link_shows_only_for_a_link() {
        let sel = st(
            Some("https://example.com/a"),
            Some("https://example.com/a"),
            false,
        );
        assert!(ids(&sel).contains(&"open_link".to_string()));
        assert!(!ids(&st(Some("plain words"), None, false)).contains(&"open_link".to_string()));
        // Under the cursor with nothing selected: first in the menu.
        let under = st(None, Some("https://example.com"), false);
        assert_eq!(ids(&under)[0], "open_link");
        assert!(!ids(&st(None, None, false)).contains(&"open_link".to_string()));
    }

    #[test]
    fn without_a_selection_it_has_paste_select_all_and_the_pane_actions() {
        assert_eq!(
            ids(&st(None, None, false)),
            [
                "paste",
                "select_all",
                "find",
                "split_right",
                "split_down",
                "float_pane",
                "copy_last_output",
                "previous_prompt",
                "next_prompt",
                "toggle_asciinema_record",
                "export_asciinema",
                "close_pane"
            ]
        );
        assert_eq!(
            ids(&st(None, None, true)),
            [
                "paste",
                "select_all",
                "find",
                "split_right",
                "split_down",
                "float_pane",
                "open_files",
                "copy_last_output",
                "previous_prompt",
                "next_prompt",
                "toggle_asciinema_record",
                "export_asciinema",
                "close_pane"
            ]
        );
        let mut with_block = st(None, None, false);
        with_block.has_block = true;
        with_block.recording = true;
        assert!(ids(&with_block).contains(&"select_command_output".to_string()));
        assert!(ids(&with_block).contains(&"copy_command_output".to_string()));
        assert_eq!(
            entry(&with_block, "toggle_asciinema_record").map(|i| i.label),
            Some("Stop recording (.cast)".into())
        );
    }

    fn multi(panes: usize, zoomed: bool) -> MenuState {
        MenuState {
            panes,
            zoomed,
            keys: PaneKeys {
                zoom: Some("Ctrl+Shift+Z".into()),
                close_pane: Some("Ctrl+Shift+X".into()),
                close_tab: Some("Ctrl+Shift+W".into()),
                find: Some("Ctrl+Shift+H".into()),
                ..PaneKeys::default()
            },
            ..st(None, None, false)
        }
    }

    fn entry(st: &MenuState, id: &str) -> Option<MenuItem> {
        items(st).into_iter().find(|i| i.id == id)
    }

    #[test]
    fn zoom_is_offered_only_with_several_panes_and_toggles_its_label() {
        assert!(entry(&multi(1, false), "zoom_pane").is_none());
        let z = entry(&multi(2, false), "zoom_pane").expect("zoom");
        assert_eq!(z.label, "Zoom pane");
        assert_eq!(z.shortcut.as_deref(), Some("Ctrl+Shift+Z"));
        let u = entry(&multi(3, true), "zoom_pane").expect("unzoom");
        assert_eq!(u.label, "Unzoom pane");
    }

    #[test]
    fn float_is_offered_and_toggles_between_float_and_dock() {
        let mut s = multi(1, false);
        s.keys.float_pane = Some("Ctrl+Alt+F".into());
        let f = entry(&s, "float_pane").expect("float");
        assert_eq!(f.label, "Float pane");
        assert_eq!(f.shortcut.as_deref(), Some("Ctrl+Alt+F"));
        s.floating = true;
        let d = entry(&s, "float_pane").expect("dock");
        assert_eq!(d.label, "Dock pane");
    }

    #[test]
    fn close_is_the_pane_with_several_panes_and_the_tab_with_one() {
        let one = entry(&multi(1, false), "close_pane").expect("close");
        assert_eq!(one.label, "Close tab");
        assert_eq!(one.shortcut.as_deref(), Some("Ctrl+Shift+W"));
        let many = entry(&multi(2, false), "close_pane").expect("close");
        assert_eq!(many.label, "Close pane");
        assert_eq!(many.shortcut.as_deref(), Some("Ctrl+Shift+X"));
        // Last in the menu, whatever else is there.
        let mut s = multi(2, false);
        s.ssh = true;
        assert_eq!(ids(&s).last().map(String::as_str), Some("close_pane"));
        assert!(ids(&s).contains(&"zoom_pane".to_string()));
    }

    #[test]
    fn a_choice_is_dropped_when_the_pane_count_or_zoom_changed_under_the_menu() {
        let open = multi(2, false);
        assert!(!pane_entries_stale(&open, 2, false));
        // The other pane exited: Close pane would now close the tab.
        assert!(pane_entries_stale(&open, 1, false));
        // Zoom was switched by a key or the chip.
        assert!(pane_entries_stale(&open, 2, true));
        // A third pane closing leaves the wording true.
        assert!(!pane_entries_stale(&multi(3, false), 2, false));
        // A second pane appeared: the menu said Close tab.
        assert!(pane_entries_stale(&multi(1, false), 2, false));
    }

    #[test]
    fn unbound_pane_actions_show_no_shortcut() {
        let mut s = multi(2, false);
        s.keys = PaneKeys::default();
        assert_eq!(entry(&s, "zoom_pane").expect("zoom").shortcut, None);
        assert_eq!(entry(&s, "close_pane").expect("close").shortcut, None);
    }

    #[test]
    fn a_selection_menu_has_no_pane_actions() {
        let mut s = multi(2, false);
        s.selection = Some("x".into());
        let v = ids(&s);
        assert!(!v.contains(&"zoom_pane".to_string()) && !v.contains(&"close_pane".to_string()));
    }

    #[test]
    fn nothing_without_a_selection_copies_or_searches() {
        let v = ids(&st(None, None, true));
        for gone in ["copy", "copy_one_line", "search_web"] {
            assert!(!v.contains(&gone.to_string()), "{gone}");
        }
    }

    #[test]
    fn every_entry_has_a_command_and_ids_are_unique() {
        let all = [
            st(Some("x"), Some("https://a.b"), true),
            st(None, Some("https://a.b"), true),
            st(None, None, false),
            MenuState {
                panes: 2,
                has_block: true,
                ..st(None, None, false)
            },
        ];
        let mut seen = std::collections::BTreeSet::new();
        for s in &all {
            let v = items(s);
            let mut local = std::collections::BTreeSet::new();
            for i in &v {
                assert!(cmd_of(&i.id).is_some(), "{}", i.id);
                assert!(local.insert(i.id.clone()), "{} twice", i.id);
                seen.insert(i.id.clone());
            }
        }
        for (id, _) in IDS {
            assert!(seen.contains(*id), "{id} is never offered");
        }
        assert_eq!(cmd_of("nonsense"), None);
    }

    #[test]
    fn the_search_entry_names_a_short_one_line_version_of_the_selection() {
        let s = st(
            Some("first\nsecond line that is long enough to be cut"),
            None,
            false,
        );
        let label = items(&s).pop().expect("items").label;
        assert_eq!(
            label,
            "Search the web for \"first second line that i\u{2026}\""
        );
        let s = st(Some("a\u{1b}[31mb"), None, false);
        let label = items(&s).pop().expect("items").label;
        assert!(!label.chars().any(|c| c.is_control()), "{label:?}");
    }

    #[test]
    fn right_click_goes_to_a_program_that_uses_the_mouse_unless_shift_is_held() {
        // `reporting` is `mouse::reporting(mode, shift)`.
        use crate::mouse::reporting;
        use alacritty_terminal::term::TermMode;
        let mouse = TermMode::MOUSE_REPORT_CLICK;
        for m in [RightClick::Menu, RightClick::Copy] {
            for sel in [false, true] {
                assert_eq!(decide(m, sel, reporting(mouse, false)), Decision::Report);
            }
        }
        assert_eq!(
            decide(RightClick::Menu, true, reporting(mouse, true)),
            Decision::OpenMenu
        );
        assert_eq!(
            decide(RightClick::Copy, true, reporting(mouse, true)),
            Decision::CopyAndClear
        );
        // No mouse mode: Shift changes nothing.
        assert_eq!(
            decide(RightClick::Menu, false, reporting(TermMode::empty(), false)),
            Decision::OpenMenu
        );
    }

    #[test]
    fn copy_mode_copies_a_selection_and_pastes_without_one() {
        assert_eq!(
            decide(RightClick::Copy, true, false),
            Decision::CopyAndClear
        );
        assert_eq!(decide(RightClick::Copy, false, false), Decision::Paste);
        assert_eq!(decide(RightClick::Menu, true, false), Decision::OpenMenu);
        assert_eq!(decide(RightClick::Menu, false, false), Decision::OpenMenu);
    }

    #[test]
    fn the_setting_defaults_to_the_menu_and_ignores_unknown_values() {
        let mut s = AppSettings::default();
        assert_eq!(chosen(&s), RightClick::Menu);
        s.extra.insert(KEY.into(), "copy".into());
        assert_eq!(chosen(&s), RightClick::Copy);
        s.extra.insert(KEY.into(), "something-newer".into());
        assert_eq!(chosen(&s), RightClick::Menu);
        s.extra.insert(KEY.into(), 5.into());
        assert_eq!(chosen(&s), RightClick::Menu);
        for m in [RightClick::Menu, RightClick::Copy] {
            assert_eq!(parse(serialize(m)), m);
        }
    }

    #[test]
    fn the_setting_choices_match_the_registry() {
        use nekoterm_store::settings_registry::{Kind, find};
        let info = find(KEY).expect("registered");
        let Kind::Choice(choices) = &info.kind else {
            panic!("a choice")
        };
        let words: Vec<&str> = choices.iter().map(|c| c.value).collect();
        assert_eq!(words, ["menu", "copy"]);
        for w in words {
            assert_eq!(serialize(parse(w)), w);
        }
    }

    #[test]
    fn lines_join_into_one() {
        assert_eq!(one_line("a\nb\nc"), "a b c");
        assert_eq!(
            one_line("  git commit \\\n    -m msg  \r\n"),
            "git commit \\ -m msg"
        );
        assert_eq!(one_line("a\n\n\nb\n"), "a b");
        assert_eq!(one_line("single"), "single");
        assert_eq!(one_line(""), "");
        assert_eq!(one_line("\n\n"), "");
    }

    #[test]
    fn the_search_address_is_encoded_and_cannot_add_a_parameter() {
        assert_eq!(
            search_url("rust borrow checker").as_deref(),
            Some("https://duckduckgo.com/?q=rust%20borrow%20checker")
        );
        let u = search_url("a&b=c#d?e/f").expect("url");
        assert_eq!(u, "https://duckduckgo.com/?q=a%26b%3Dc%23d%3Fe%2Ff");
        assert_eq!(u.matches('?').count(), 1);
        assert_eq!(u.matches('&').count(), 0);
        assert_eq!(u.matches('#').count(), 0);
        // Non-ASCII goes out as UTF-8 bytes.
        assert_eq!(
            search_url("caf\u{e9}").as_deref(),
            Some("https://duckduckgo.com/?q=caf%C3%A9")
        );
    }

    #[test]
    fn the_search_collapses_white_space_drops_control_text_and_is_bounded() {
        assert_eq!(
            search_url("  a \n\t b\r\nc ").as_deref(),
            Some("https://duckduckgo.com/?q=a%20b%20c")
        );
        assert_eq!(
            search_url("a\u{1b}[31mb\u{202e}c").as_deref(),
            Some("https://duckduckgo.com/?q=a%20%5B31mbc")
        );
        assert_eq!(search_url(""), None);
        assert_eq!(search_url(" \n\t "), None);
        assert_eq!(search_url("\u{200b}\u{202e}"), None);
        let long = "x".repeat(5000);
        let u = search_url(&long).expect("url");
        assert_eq!(u.len(), SEARCH_BASE.len() + SEARCH_MAX_CHARS);
    }

    #[test]
    fn the_search_text_is_what_the_address_carries() {
        assert_eq!(search_text("a &  b\nc"), "a & b c");
        assert_eq!(search_text("caf\u{e9}"), "caf\u{e9}");
        assert_eq!(search_text("   "), "");
    }

    fn row(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn a_link_is_found_under_any_cell_of_it() {
        let r = row("see https://example.com/path?q=1 now");
        for col in 4..=31 {
            assert_eq!(
                url_in_row(&r, col).as_deref(),
                Some("https://example.com/path?q=1"),
                "col {col}"
            );
        }
        assert_eq!(url_in_row(&r, 0), None);
        assert_eq!(url_in_row(&r, 3), None, "the space before it");
        assert_eq!(url_in_row(&r, 32), None, "the space after it");
        assert_eq!(url_in_row(&r, 99), None, "past the row");
    }

    #[test]
    fn sentence_punctuation_and_brackets_are_not_part_of_the_link() {
        let at = |s: &str| url_in_row(&row(s), 8);
        assert_eq!(
            at("go to: https://a.example/x."),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("(see https://a.example/x)"),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("<https://a.example/x>"),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("\"https://a.example/x\","),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("  https://en.example/wiki/Rust_(language)"),
            Some("https://en.example/wiki/Rust_(language)".into())
        );
    }

    #[test]
    fn only_http_and_https_with_a_host_are_links() {
        for s in [
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ssh://host",
            "http://",
            "https:///path",
            "example.com",
            "https://exa mple.com",
            "https://a.example/\u{1b}[31m",
            "https://a.example/\u{202e}x",
            "",
        ] {
            assert_eq!(as_http_url(s), None, "{s:?}");
        }
        // What opens is the parsed address, not the text.
        assert_eq!(
            as_http_url(" HTTP://Example.com "),
            Some("http://example.com/".into())
        );
        assert_eq!(
            as_http_url("https://example.com:8080/x"),
            Some("https://example.com:8080/x".into())
        );
        let long = format!("https://a.example/{}", "x".repeat(URL_MAX));
        assert_eq!(as_http_url(&long), None);
        assert_eq!(url_in_row(&row("ftp://example.com"), 3), None);
    }

    #[test]
    fn a_link_with_a_user_name_or_password_is_refused() {
        for s in [
            "https://good.example@evil.example/",
            "https://good.example:443@evil.example/",
            "https://user:pass@example.com/",
            "https://good.example%40evil.example@evil.example/",
        ] {
            assert_eq!(parse_link(s), None, "{s}");
        }
        // The same text in a row of the grid is no link either.
        assert_eq!(
            url_in_row(&row("x https://good.example@evil.example/ y"), 6),
            None
        );
    }

    #[test]
    fn a_backslash_is_read_the_way_the_parser_reads_it() {
        // `\` ends the host like `/` does: the host is evil.example, and the part after it is a
        // path; there is no userinfo to hide behind. The parsed address is what opens.
        let l = parse_link(r"http://evil.example\@good.example/").expect("a link");
        assert_eq!(l.host, "evil.example");
        assert_eq!(l.href, "http://evil.example/@good.example/");
    }

    #[test]
    fn the_host_is_shown_in_ascii_and_the_address_is_what_opens() {
        let l = parse_link("https://B\u{fc}cher.example/Path?q=\u{e9}").expect("a link");
        assert_eq!(l.host, "xn--bcher-kva.example");
        assert_eq!(l.href, "https://xn--bcher-kva.example/Path?q=%C3%A9");
        let l = parse_link("HTTPS://Example.COM:443/a/../b").expect("a link");
        assert_eq!(
            (l.host.as_str(), l.href.as_str()),
            ("example.com", "https://example.com/b")
        );
        let l = parse_link("http://[::1]:8080/").expect("a link");
        assert_eq!(l.host, "[::1]");
        assert_eq!(
            as_http_url("https://a.example/x").as_deref(),
            Some("https://a.example/x")
        );
    }

    #[test]
    fn the_full_address_is_always_within_the_cap_the_dialog_shows() {
        // A link whose parsed form would be longer than the cap is refused, not cut.
        let tail = "\u{e9}".repeat(URL_MAX / 3);
        assert_eq!(parse_link(&format!("https://a.example/{tail}")), None);
        let ok = format!("https://a.example/{}", "x".repeat(100));
        let l = parse_link(&ok).expect("a link");
        assert!(l.href.chars().count() <= URL_MAX);
        // A search address is shown whole by the dialog; its length is bounded by the text cap.
        let u = search_url(&"\u{10348}".repeat(500)).expect("url");
        assert!(u.len() <= SEARCH_BASE.len() + SEARCH_MAX_CHARS * 12);
    }

    #[test]
    fn the_menu_label_drops_bidi_and_invisible_characters() {
        let s = st(Some("pay\u{202e}drowssap\u{200b}x\u{2066}y"), None, false);
        let label = items(&s).pop().expect("items").label;
        assert_eq!(label, "Search the web for \"paydrowssapxy\"");
        for c in label.chars() {
            assert!(!crate::ui::display::is_hidden_format_char(c), "{c:?}");
        }
    }

    #[test]
    fn the_open_menu_closes_when_what_it_was_for_goes_away() {
        // (window active, pane active, palette open, dialog open)
        assert!(!menu_is_stale(true, true, false, false));
        assert!(
            menu_is_stale(false, true, false, false),
            "window lost focus"
        );
        assert!(
            menu_is_stale(true, false, false, false),
            "pane closed or not active"
        );
        assert!(menu_is_stale(true, true, true, false), "palette opened");
        assert!(menu_is_stale(true, true, false, true), "dialog opened");
    }
    #[test]
    fn the_second_half_of_a_wide_character_is_inside_a_word() {
        // `\0` marks that cell; it is skipped in the link and never ends the word. The address
        // that opens is the parsed one (the character is percent-encoded).
        let want = "https://a.example/%E3%81%82b";
        let r = row("https://a.example/\u{3042}\0b end");
        assert_eq!(url_in_row(&r, 2).as_deref(), Some(want));
        assert_eq!(url_in_row(&r, 19).as_deref(), Some(want));
    }
}
