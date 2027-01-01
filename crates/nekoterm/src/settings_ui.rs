//! The Settings dialog (Ctrl+,): General, Terminal, Logging, Themes, Keybindings, Secrets, Profiles,
//! Quick commands.
//! Every change is written straight to the store (debounced for typed values); the root
//! listens to the store's settings subscription and applies it live to all terminals.

mod background;
pub mod dialog_size;
mod env_labels;
pub(crate) mod json_view;
mod lists;
mod pickers;
pub(crate) use lists::{ARGS_RULES, MCP_ARGS_RULES, SUMMARY_CHARS, args_preview, list_control};
mod logging;
mod page_plan;
mod preview;
mod profiles;
mod quick_commands;
mod resync;
mod search;
pub(crate) mod secrets_where;
mod sync_tag;
mod theme_editor;
pub(crate) mod theme_pick;
#[cfg(test)]
// (The comment keeps the marker `#[cfg(test)]` + `mod ` apart: the checkbox scan below cuts a file at it.)
mod ui_map;

use crate::actions::{Action, BindError, Chord, Keymap};
use crate::app::{
    AppRequest, ConfirmSpec, DialogKind, KeymapGlobal, PromptSpec, SettingsSection, with_store,
};
use crate::binding_trust::{self, Trust};
use crate::ui::combo::{Combo, ComboEvent};
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::number::{NumberEvent, NumberField};
use crate::ui::palette::{self, Palette, contrast, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_HEADING, T_SMALL, srem};
use crate::ui::scroll::scroll_container;
use crate::ui::select::{Select, SelectEvent, SelectOption};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{
    ButtonKind, button, checkbox, form_row, form_row_stacked, message, section_title, segment,
    segmented,
};
use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, PathPromptOptions,
    Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription,
    Task, Window, div, px,
};
use nekoterm_store::settings::{AppSettings, CursorStyle, SecretBackendChoice, UpdateChannel};
use nekoterm_store::{Color, Theme};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

// ===================================================================== pure logic

pub const SECTIONS: &[(SettingsSection, &str)] = &[
    (SettingsSection::Appearance, "Appearance"),
    (SettingsSection::Background, "Background"),
    (SettingsSection::Terminal, "Terminal"),
    (SettingsSection::Shell, "Shell"),
    (SettingsSection::Window, "Window"),
    (SettingsSection::Connections, "Connections"),
    (SettingsSection::Keybindings, "Keybindings"),
    (SettingsSection::QuickCommands, "Quick commands"),
    (SettingsSection::Profiles, "Profiles"),
    (SettingsSection::Logging, "Logging"),
    (SettingsSection::Secrets, "Security"),
    (SettingsSection::Updates, "Updates and sync"),
    (SettingsSection::Ai, "AI assistant"),
];

/// The line under "Startup layout": `known` are the ids of the saved layouts once read (None
/// before), `error` why they could not be read, `chosen` the layout the setting names.
pub fn startup_layout_hint(
    known: Option<&[&str]>,
    error: Option<&str>,
    chosen: Option<&str>,
) -> String {
    if let Some(e) = error {
        return format!("The saved layouts could not be read ({e}). Falls back to a local shell.");
    }
    match known {
        Some([]) => "No saved layouts yet — save a tab first. Falls back to a local shell.".into(),
        Some(ls) if chosen.is_some_and(|id| !ls.contains(&id)) => {
            "The selected layout no longer exists — falls back to a local shell.".into()
        }
        _ => "Remote connections in the layout open as Reconnect placeholders at startup.".into(),
    }
}

/// Does going from page `cur` to page `new` start at the top? A page change does; picking the
/// page that is already shown keeps the place the user has scrolled to.
pub fn scroll_resets(cur: SettingsSection, new: SettingsSection) -> bool {
    cur != new
}

/// Move the section selection (clamped, no wrap).
pub fn step_section(cur: SettingsSection, delta: isize) -> SettingsSection {
    let i = SECTIONS.iter().position(|(s, _)| *s == cur).unwrap_or(0) as isize;
    let n = (i + delta).clamp(0, SECTIONS.len() as isize - 1) as usize;
    SECTIONS[n].0
}

/// Which rows of the page list Tab stops on: only the marked page (the first when none is), so
/// one Tab passes the whole list and the arrow keys move inside it.
pub fn nav_tab_stops(count: usize, marked: Option<usize>) -> Vec<bool> {
    let on = marked.unwrap_or(0);
    (0..count).map(|i| i == on).collect()
}

const MONO_HINTS: &[&str] = &[
    "mono", "code", "courier", "console", "terminal", "fixed", "hack", "menlo", "consolas",
    "iosevka", "fira",
];

/// A theme row the keyboard should move to once the list shows it. Duplicating a theme closes
/// a dialog that hands the keyboard back to the Duplicate button; the new theme only appears in
/// the list a moment later, so the wish waits until its row exists.
#[derive(Default)]
struct PendingThemeFocus(Option<String>);

impl PendingThemeFocus {
    fn set(&mut self, id: String) {
        self.0 = Some(id);
    }

    /// Forget the wish (the user went elsewhere).
    fn clear(&mut self) {
        self.0 = None;
    }

    /// The id to focus when its row is among `shown`; the wish is then spent. A wish whose row
    /// is not there yet is kept.
    fn take_if_shown<'a>(&mut self, shown: impl IntoIterator<Item = &'a str>) -> Option<String> {
        let id = self.0.as_deref()?;
        if shown.into_iter().any(|s| s == id) {
            self.0.take()
        } else {
            None
        }
    }
}

/// Drop the focus handles of themes that are no longer listed (deleted ones).
fn prune_rows<'a, T>(rows: &mut HashMap<String, T>, shown: impl IntoIterator<Item = &'a str>) {
    let keep: Vec<&str> = shown.into_iter().collect();
    rows.retain(|id, _| keep.contains(&id.as_str()));
}

pub fn looks_monospace(name: &str) -> bool {
    let n = name.to_lowercase();
    MONO_HINTS.iter().any(|h| n.contains(h))
}

/// All installed families, de-duplicated; monospace-looking names first, each group sorted
/// case-insensitively. gpui cannot tell which fonts are really monospace.
pub fn order_fonts(names: &[String]) -> Vec<String> {
    let mut all: Vec<String> = names
        .iter()
        .filter(|n| !n.trim().is_empty())
        .cloned()
        .collect();
    all.sort_by_key(|n| n.to_lowercase());
    all.dedup();
    let (mut mono, rest): (Vec<String>, Vec<String>) =
        all.into_iter().partition(|n| looks_monospace(n));
    mono.extend(rest);
    mono
}

/// Is every glyph of `advances` (the advance widths of a few narrow and wide characters, in px)
/// the same width? `None` when a width could not be measured.
pub fn same_widths(advances: &[Option<f32>]) -> Option<bool> {
    let first = (*advances.first()?)?;
    let mut all = true;
    for a in advances {
        let a = (*a)?;
        if (a - first).abs() > 0.01 || a <= 0.0 {
            all = false;
        }
    }
    Some(all)
}

/// The installed families (`names`, in order) that measure as monospace. Falls back to the
/// families whose names look monospace when nothing could be measured.
pub fn monospace_families(
    names: &[String],
    measure: &mut dyn FnMut(&str) -> Option<bool>,
) -> Vec<String> {
    let mut measured_any = false;
    let mut out = Vec::new();
    for n in names {
        match measure(n) {
            Some(true) => {
                measured_any = true;
                out.push(n.clone());
            }
            Some(false) => measured_any = true,
            None => {}
        }
    }
    if measured_any {
        out
    } else {
        names
            .iter()
            .filter(|n| looks_monospace(n))
            .cloned()
            .collect()
    }
}

/// The monospace families of this system, measured once per process (a font installed while the
/// app runs is listed after a restart; it can still be typed). The font list of Settings offers
/// only these (rc.4 on-screen follow-up: it offered every installed font).
struct MonoFonts {
    from: usize,
    mono: Vec<String>,
}

impl gpui::Global for MonoFonts {}

fn compute_installed_monospace(names: &[String], window: &Window) -> Vec<String> {
    let ts = window.text_system().clone();
    let size = px(16.0);
    monospace_families(names, &mut |name| {
        let id = ts.resolve_font(&gpui::font(gpui::SharedString::from(name.to_string())));
        let w: Vec<Option<f32>> = ['i', 'W', 'm', '.']
            .iter()
            .map(|c| ts.advance(id, size, *c).ok().map(|s| f32::from(s.width)))
            .collect();
        same_widths(&w)
    })
}

fn installed_monospace(names: &[String], window: &Window, cx: &mut gpui::App) -> Vec<String> {
    if let Some(m) = cx
        .try_global::<MonoFonts>()
        .filter(|m| m.from == names.len())
    {
        return m.mono.clone();
    }
    #[cfg(test)]
    let mono = {
        static TEST_MONO: std::sync::OnceLock<(Vec<String>, Vec<String>)> =
            std::sync::OnceLock::new();
        let (cached_names, cached) =
            TEST_MONO.get_or_init(|| (names.to_vec(), compute_installed_monospace(names, window)));
        if cached_names.as_slice() == names {
            cached.clone()
        } else {
            compute_installed_monospace(names, window)
        }
    };
    #[cfg(not(test))]
    let mono = compute_installed_monospace(names, window);
    cx.set_global(MonoFonts {
        from: names.len(),
        mono: mono.clone(),
    });
    mono
}
/// Warning text for a typed font family that is not installed (it is still accepted).
/// `"monospace"` is the built-in default meaning "best installed monospace font".
pub fn font_warning(name: &str, installed: &[String]) -> Option<String> {
    let n = name.trim();
    if n.is_empty() {
        return Some("Enter a font family name.".into());
    }
    if n == "monospace" || installed.iter().any(|i| i == n) {
        None
    } else {
        Some(format!(
            "\"{n}\" is not installed; the terminal falls back to another font."
        ))
    }
}

/// Combined mouse preset on Settings -> Terminal derived from `copy_on_select` and
/// `ui.right_click` (`docs/ui-design.md` §9.7).
#[allow(clippy::upper_case_acronyms)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MousePreset {
    WindowsTerminal,
    PuTTY,
    Custom,
}

impl MousePreset {
    pub fn from_settings(copy_on_select: bool, right_click: crate::term_menu::RightClick) -> Self {
        match (copy_on_select, right_click) {
            (false, crate::term_menu::RightClick::Menu) => MousePreset::WindowsTerminal,
            (true, crate::term_menu::RightClick::Copy) => MousePreset::PuTTY,
            _ => MousePreset::Custom,
        }
    }

    pub fn of(s: &AppSettings) -> Self {
        Self::from_settings(s.copy_on_select, crate::term_menu::chosen(s))
    }

    pub fn pair(self) -> Option<(bool, crate::term_menu::RightClick)> {
        match self {
            MousePreset::WindowsTerminal => Some((false, crate::term_menu::RightClick::Menu)),
            MousePreset::PuTTY => Some((true, crate::term_menu::RightClick::Copy)),
            MousePreset::Custom => None,
        }
    }
}

/// Split a command line the way a shell would for simple cases. No Settings row types one any
/// more (arguments are edited one per row); this is the inverse of [`join_shell_args_for`] that the
/// tests use to show the text a list makes reads back as the same list.
/// Unix (`windows == false`): a backslash escapes the next character outside single quotes.
/// Windows: a backslash is a plain character, so `C:\Users\me\x.ps1` and `\\server\share` survive;
/// only inside double quotes does it follow the `CommandLineToArgvW` rule before a quote
/// (2n backslashes then a quote: n backslashes and the quote ends the group; 2n+1: n backslashes
/// and a literal quote).
#[cfg(test)]
pub fn split_shell_args_for(s: &str, windows: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !windows => {
                have = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => cur.push(ch),
                        None => return Err("unclosed single quote".into()),
                    }
                }
            }
            '"' if windows => {
                have = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => {
                            let mut n = 1;
                            while chars.peek() == Some(&'\\') {
                                chars.next();
                                n += 1;
                            }
                            if chars.peek() == Some(&'"') {
                                cur.extend(std::iter::repeat_n('\\', n / 2));
                                if n % 2 == 1 {
                                    chars.next();
                                    cur.push('"');
                                } else {
                                    chars.next();
                                    break;
                                }
                            } else {
                                cur.extend(std::iter::repeat_n('\\', n));
                            }
                        }
                        Some(ch) => cur.push(ch),
                        None => return Err("unclosed double quote".into()),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '\\')) => cur.push(e),
                            Some(e) => {
                                cur.push('\\');
                                cur.push(e);
                            }
                            None => return Err("unclosed double quote".into()),
                        },
                        Some(ch) => cur.push(ch),
                        None => return Err("unclosed double quote".into()),
                    }
                }
            }
            '\\' if windows => {
                have = true;
                cur.push('\\');
            }
            '\\' => match chars.next() {
                Some(e) => {
                    have = true;
                    cur.push(e);
                }
                None => return Err("trailing backslash".into()),
            },
            c if c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// The inverse of [`split_shell_args_for`] for display.
pub fn join_shell_args(args: &[String]) -> String {
    join_shell_args_for(args, cfg!(windows))
}

/// The inverse of [`split_shell_args_for`]: an argument is shown bare when it needs no quoting
/// (on Windows a backslash alone needs none), else quoted so it splits back to the same value.
pub fn join_shell_args_for(args: &[String], windows: bool) -> String {
    args.iter()
        .map(|a| {
            let plain = !a.is_empty()
                && !a.chars().any(|c| {
                    c.is_whitespace()
                        || c == '"'
                        || (!windows && c == '\'')
                        || (!windows && c == '\\')
                });
            if plain {
                a.clone()
            } else if windows {
                let mut out = String::from('"');
                let mut run = 0;
                for ch in a.chars() {
                    match ch {
                        '\\' => run += 1,
                        '"' => {
                            out.extend(std::iter::repeat_n('\\', run * 2 + 1));
                            out.push('"');
                            run = 0;
                        }
                        _ => {
                            out.extend(std::iter::repeat_n('\\', run));
                            out.push(ch);
                            run = 0;
                        }
                    }
                }
                out.extend(std::iter::repeat_n('\\', run * 2));
                out.push('"');
                out
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the Appearance page says above the preview. `tab_theme`: the active tab uses its own theme
/// (a bookmark or profile sets one), so Apply would not change what it shows.
pub fn themes_hint(pending: bool, tab_theme: Option<&str>) -> String {
    match (tab_theme, pending) {
        (Some(n), _) => format!(
            "This tab uses its own theme ({n}); a preview still shows on it. Apply saves the default for other tabs and this tab keeps {n}."
        ),
        (None, true) => "Previewing on the active terminal only. Apply saves this theme; leaving this page or closing Settings puts the saved one back.".to_string(),
        (None, false) => "Click a theme to preview it on the active terminal. Apply saves it.".to_string(),
    }
}

/// `None` when fine; empty means "use the default shell".
pub fn shell_problem(path: &str) -> Option<String> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    if Path::new(p).is_file() {
        None
    } else {
        Some("No such file.".into())
    }
}

/// The length a text window allows: its usual cap, but never less than the stored value has, so a
/// longer value that is already stored opens whole and is not cut.
pub fn window_cap(usual: usize, stored: &str) -> usize {
    usual.max(stored.chars().count())
}

/// Why `text` cannot be the AI endpoint (the text window shows it at once); empty is allowed.
pub fn ai_endpoint_problem(text: &str) -> Result<(), String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(());
    }
    nekoterm_core::ai::validate_endpoint_url(t)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Why `text` cannot be the AI model name; empty is allowed (the provider's default).
pub fn ai_model_problem(text: &str) -> Result<(), String> {
    if text.chars().any(char::is_control) {
        Err("A model name cannot contain a line break, a tab or another control character.".into())
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportKind {
    Itermcolors,
    Text,
    Json,
    Yaml,
    Reg,
}

/// Decide how to read a theme file: by extension first, then by content.
pub fn theme_import_kind(path: &Path, head: &[u8]) -> ImportKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "itermcolors" => return ImportKind::Itermcolors,
        "json" => return ImportKind::Json,
        "yaml" | "yml" => return ImportKind::Yaml,
        "reg" => return ImportKind::Reg,
        "nekotheme" | "txt" => return ImportKind::Text,
        _ => {}
    }
    let trimmed: Vec<u8> = head
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(8)
        .collect();
    if trimmed.starts_with(b"<?xml")
        || trimmed.starts_with(b"<plist")
        || trimmed.starts_with(b"bplist")
    {
        ImportKind::Itermcolors
    } else if trimmed.starts_with(b"{") || trimmed.starts_with(b"//") || trimmed.starts_with(b"/*")
    {
        ImportKind::Json
    } else {
        ImportKind::Text
    }
}

/// Parse one or more themes from a file: NekoTerm JSON/text, iTerm2 `.itermcolors`,
/// Windows Terminal `settings.json` / scheme JSON, Tabby `config.yaml` / scheme YAML,
/// Electerm theme / export JSON, or PuTTY `.reg`.
pub fn parse_themes_bytes(path: &Path, data: &[u8]) -> Result<Vec<Theme>, String> {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported theme");
    let clear_ids = |mut list: Vec<Theme>| -> Vec<Theme> {
        for t in &mut list {
            t.id = String::new(); // a fresh id is assigned on creation
        }
        list
    };
    match theme_import_kind(path, data) {
        ImportKind::Itermcolors => nekoterm_store::itermcolors::parse_itermcolors(data, name)
            .map(|t| vec![t])
            .map_err(|e| e.to_string()),
        ImportKind::Json => match serde_json::from_slice::<Theme>(data) {
            Ok(mut t) => {
                t.id = String::new();
                Ok(vec![t])
            }
            Err(native_err) => {
                match nekoterm_store::importers::parse_competitor_themes_bytes(path, data) {
                    Ok(themes) => Ok(clear_ids(themes)),
                    Err(comp_err) => {
                        let text = nekoterm_store::importers::common::decode_text(data);
                        if text.contains("\"schemes\"")
                            || text.contains("\"terminalThemes\"")
                            || text.contains("\"themeConfig\"")
                            || text.contains("\"profiles\"")
                        {
                            Err(comp_err.to_string())
                        } else {
                            Err(format!(
                                "not a NekoTerm, Windows Terminal, or Electerm theme: {native_err}"
                            ))
                        }
                    }
                }
            }
        },
        ImportKind::Yaml | ImportKind::Reg => {
            nekoterm_store::importers::parse_competitor_themes_bytes(path, data)
                .map(clear_ids)
                .map_err(|e| e.to_string())
        }
        ImportKind::Text => {
            if let Ok(s) = std::str::from_utf8(data)
                && let Ok(mut t) = Theme::from_text(s)
            {
                if t.name == "Imported theme" {
                    t.name = name.to_string();
                }
                return Ok(vec![t]);
            }
            match nekoterm_store::importers::parse_competitor_themes_bytes(path, data) {
                Ok(themes) => return Ok(clear_ids(themes)),
                Err(comp_err) => {
                    let decoded = nekoterm_store::importers::common::decode_text(data);
                    if nekoterm_store::importers::putty::looks_like_putty_reg(&decoded) {
                        return Err(comp_err.to_string());
                    }
                }
            }
            let s = std::str::from_utf8(data).map_err(|_| "the file is not text".to_string())?;
            Theme::from_text(s)
                .map(|t| vec![t])
                .map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
pub fn parse_theme_bytes(path: &Path, data: &[u8]) -> Result<Theme, String> {
    parse_themes_bytes(path, data)?
        .into_iter()
        .next()
        .ok_or_else(|| "no theme found in file".to_string())
}

const MAX_THEME_FILE_BYTES: u64 = nekoterm_store::importers::MAX_FILE_BYTES;

pub fn import_themes_file(path: &Path) -> Result<Vec<Theme>, String> {
    use std::io::Read;
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let md = file
        .metadata()
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !md.is_file() {
        return Err(format!(
            "cannot read {}: not a regular file",
            path.display()
        ));
    }
    if md.len() > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "cannot read {}: theme file exceeds {} bytes",
            path.display(),
            MAX_THEME_FILE_BYTES
        ));
    }
    let mut data = Vec::with_capacity((md.len() as usize).min(64 * 1024));
    file.take(MAX_THEME_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if data.len() as u64 > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "cannot read {}: theme file exceeds {} bytes",
            path.display(),
            MAX_THEME_FILE_BYTES
        ));
    }
    parse_themes_bytes(path, &data)
}

#[cfg(test)]
pub fn import_theme_file(path: &Path) -> Result<Theme, String> {
    import_themes_file(path)?
        .into_iter()
        .next()
        .ok_or_else(|| "no theme found in file".to_string())
}

/// What the theme list draws for one theme.
#[derive(Clone, Debug, PartialEq)]
pub struct ThemePreviewModel {
    pub background: Color,
    pub foreground: Color,
    pub ansi: [Color; 16],
    pub contrast: f32,
    pub warning: Option<String>,
}
/// Is this a light theme? (The list on the Appearance page says so in words and an icon.)
pub fn is_light(t: &Theme) -> bool {
    t.appearance == nekoterm_store::theme::Appearance::Light
}

pub fn theme_preview_model(t: &Theme) -> ThemePreviewModel {
    let c = contrast(t.foreground, t.background);
    ThemePreviewModel {
        background: t.background,
        foreground: t.foreground,
        ansi: t.ansi,
        contrast: c,
        warning: (c < 4.5).then(|| {
            format!(
                "Low contrast: text on background is {c:.1}:1 (4.5:1 or more reads comfortably)."
            )
        }),
    }
}

/// Safe suggested file name for exporting `theme_name` as `.nekotheme`.
pub fn theme_export_suggested_name(theme_name: &str) -> String {
    let mut stem: String = theme_name
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '-'
            } else {
                c
            }
        })
        .collect();
    stem = stem.trim_matches(['.', ' ', '-']).to_string();
    if stem.is_empty() {
        stem = "theme".to_string();
    }
    format!("{stem}.nekotheme")
}

/// Group keymap rows by `discover::Group` in `Group::ORDER`, filtered by whitespace-separated
/// query terms matching action title, resolved bookmark title, action id, pretty chords, or group
/// title (case-insensitive).
pub fn grouped_keybinding_rows(
    keymap: &Keymap,
    query: &str,
    bookmark_title: &dyn Fn(&str) -> Option<String>,
) -> Vec<(crate::discover::Group, Vec<Action>)> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut buckets: Vec<(crate::discover::Group, Vec<Action>)> = crate::discover::Group::ORDER
        .iter()
        .map(|g| (*g, Vec::new()))
        .collect();
    for a in keymap.rows() {
        let group = crate::discover::group_of(&a);
        if !words.is_empty() {
            let title = a
                .bookmark_id()
                .and_then(bookmark_title)
                .unwrap_or_else(|| a.title());
            let chords = keymap
                .chords(&a)
                .iter()
                .map(Chord::pretty)
                .collect::<Vec<_>>()
                .join(" ");
            // The key as the page shows it (Close tab shows Close pane's chord).
            let shown = page_plan::key_search_text(keymap, &a);
            let hay = format!(
                "{title} {} {chords} {shown} {} {}",
                a.text(),
                group.title(),
                a.search_aliases()
            )
            .to_lowercase();
            if !words.iter().all(|w| hay.contains(w.as_str())) {
                continue;
            }
        }
        if let Some((_, list)) = buckets.iter_mut().find(|(g, _)| *g == group) {
            list.push(a);
        }
    }
    buckets.retain(|(_, list)| !list.is_empty());
    buckets
}

/// Cached grouped keybinding rows, filtered quick-command bindings, overrides, and fold sections
/// for `SettingsDialog::render_keys`. Rebuilt only when inputs change, never on every render.
#[derive(Clone, Debug, Default)]
struct KeysCache {
    initialized: bool,
    keymap_gen: u64,
    quick_gen: u64,
    bookmarks_gen: u64,
    folds_gen: u64,
    query: String,
    overrides: BTreeMap<String, String>,
    groups: Vec<(crate::discover::Group, Vec<Action>)>,
    quick_rows: Vec<Action>,
    sections: Vec<page_plan::KeySection>,
}

impl KeysCache {
    /// Recompute cached rows and/or fold sections when inputs changed.
    /// Returns `(rows_rebuilt, sections_rebuilt)`.
    #[allow(clippy::too_many_arguments)]
    fn sync(
        &mut self,
        keymap_gen: u64,
        quick_gen: u64,
        bookmarks_gen: u64,
        folds_gen: u64,
        query: &str,
        keymap: &Keymap,
        quick_commands_list: &[nekoterm_store::QuickCommand],
        folds: &page_plan::Folds,
        bookmark_title: &dyn Fn(&str) -> Option<String>,
        action_title: &dyn Fn(&Action) -> String,
    ) -> (bool, bool) {
        let keymap_changed = !self.initialized || self.keymap_gen != keymap_gen;
        let rows_changed = keymap_changed
            || self.quick_gen != quick_gen
            || self.bookmarks_gen != bookmarks_gen
            || self.query != query;
        let sections_changed = rows_changed || self.folds_gen != folds_gen;
        if !sections_changed {
            return (false, false);
        }

        if keymap_changed {
            self.overrides = keymap.overrides();
        }
        if rows_changed {
            let mut groups = grouped_keybinding_rows(keymap, query, bookmark_title);
            for (_, actions) in &mut groups {
                actions.retain(|a| a.quick_command_id().is_none());
            }
            groups.retain(|(_, actions)| !actions.is_empty());

            let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
            let mut quick_rows: Vec<Action> = Vec::new();
            let mut seen_quick: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for q in quick_commands_list {
                seen_quick.insert(q.id.clone());
                quick_rows.push(Action::RunQuickCommand { id: q.id.clone() });
            }
            for a in keymap.rows() {
                if let Some(id) = a.quick_command_id()
                    && !seen_quick.contains(id)
                {
                    quick_rows.push(a);
                }
            }
            if !words.is_empty() {
                quick_rows.retain(|a| {
                    let title = action_title(a);
                    let chords = keymap
                        .chords(a)
                        .iter()
                        .map(Chord::pretty)
                        .collect::<Vec<_>>()
                        .join(" ");
                    let hay =
                        format!("{title} {} {chords} quick commands", a.text()).to_lowercase();
                    words.iter().all(|w| hay.contains(w.as_str()))
                });
            }

            self.groups = groups;
            self.quick_rows = quick_rows;
            self.keymap_gen = keymap_gen;
            self.quick_gen = quick_gen;
            self.bookmarks_gen = bookmarks_gen;
            self.query.clear();
            self.query.push_str(query);
        }

        let filtering = self.query.split_whitespace().next().is_some();
        let counts: Vec<(crate::discover::Group, usize)> =
            self.groups.iter().map(|(g, a)| (*g, a.len())).collect();
        self.sections = page_plan::key_sections(&counts, self.quick_rows.len(), filtering, folds);
        self.folds_gen = folds_gen;
        self.initialized = true;
        (rows_changed, true)
    }
}

/// Result of looking at a key press while capturing a shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capture {
    /// A modifier on its own: keep waiting.
    Ignore,
    Cancel,
    Unbind,
    Chord(Chord),
}

pub fn chord_from_keystroke(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    platform: bool,
) -> Capture {
    let k = key.to_lowercase();
    if matches!(
        k.as_str(),
        "control"
            | "ctrl"
            | "shift"
            | "alt"
            | "meta"
            | "super"
            | "platform"
            | "cmd"
            | "command"
            | "function"
            | ""
    ) {
        return Capture::Ignore;
    }
    if !ctrl && !alt && !shift && !platform {
        match k.as_str() {
            "escape" => return Capture::Cancel,
            "backspace" | "delete" => return Capture::Unbind,
            _ => {}
        }
    }
    Capture::Chord(Chord::from_modifiers(&k, ctrl, alt, shift, platform))
}

// ======================================================================= dialog

type Write = Arc<dyn Fn(&mut AppSettings) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingConflict {
    action: Action,
    chord: String,
    other: Action,
}

/// The single state machine for editing a keyboard shortcut on the Keybindings page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum KeyEdit {
    #[default]
    Idle,
    Capturing(Action),
    /// A chord that terminal programs rely on, waiting for "Bind anyway".
    WarnTerminal {
        action: Action,
        chord: String,
    },
    /// A chord already bound to another action, waiting for "Replace" or "Keep old".
    Conflict(PendingConflict),
}

impl KeyEdit {
    fn is_capturing(&self, action: &Action) -> bool {
        matches!(self, KeyEdit::Capturing(a) if a == action)
    }

    fn references(&self, action: &Action) -> bool {
        match self {
            KeyEdit::Idle => false,
            KeyEdit::Capturing(a) => a == action,
            KeyEdit::WarnTerminal { action: a, .. } => a == action,
            KeyEdit::Conflict(c) => &c.action == action || &c.other == action,
        }
    }

    fn toggle_capture(&mut self, action: Action) {
        *self = if self.is_capturing(&action) {
            KeyEdit::Idle
        } else {
            KeyEdit::Capturing(action)
        };
    }

    /// Whether key capture should intercept a keydown for the given section and search state.
    fn active_capture(&self, section: SettingsSection, search_empty: bool) -> Option<Action> {
        if section != SettingsSection::Keybindings || !search_empty {
            return None;
        }
        match self {
            KeyEdit::Capturing(a) => Some(a.clone()),
            _ => None,
        }
    }
}

/// Outcome of finishing one async store write tracked by [`WriteTracker`].
#[derive(Debug, PartialEq)]
enum WriteFinish {
    /// Other writes are still in flight (or pending edits remain before a deferred reconcile).
    Busy,
    /// All in-flight writes succeeded; settle against the highest-sequence persisted snapshot.
    Settle(Option<AppSettings>),
    /// At least one write in this burst failed and nothing else is pending; reconcile UI state
    /// against the highest-sequence persisted snapshot.
    Reconcile(Option<AppSettings>),
}

/// Orders overlapping async settings writes so an older completion cannot overwrite a newer
/// snapshot and a failure earlier in a burst still triggers reconciliation once all writes drain.
#[derive(Default)]
pub(super) struct WriteTracker {
    next_seq: u64,
    in_flight: u64,
    needs_reconcile: bool,
    latest_snapshot: Option<(u64, AppSettings)>,
}

impl WriteTracker {
    fn begin(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.in_flight += 1;
        self.next_seq
    }

    pub(super) fn is_busy(&self) -> bool {
        self.in_flight > 0
    }

    fn finish(
        &mut self,
        seq: u64,
        failed: bool,
        snapshot: Option<AppSettings>,
        has_pending: bool,
    ) -> WriteFinish {
        self.in_flight = self.in_flight.saturating_sub(1);
        if failed {
            self.needs_reconcile = true;
        }
        if let Some(snap) = snapshot
            && self
                .latest_snapshot
                .as_ref()
                .is_none_or(|(prev, _)| seq >= *prev)
        {
            self.latest_snapshot = Some((seq, snap));
        }
        if self.in_flight > 0 {
            return WriteFinish::Busy;
        }
        let snap = self.latest_snapshot.take().map(|(_, s)| s);
        if self.needs_reconcile {
            if has_pending {
                // Keep `needs_reconcile` set so the next pending write's completion reconciles
                // once all queued edits have settled.
                return WriteFinish::Busy;
            }
            self.needs_reconcile = false;
            WriteFinish::Reconcile(snap)
        } else {
            WriteFinish::Settle(snap)
        }
    }
}

/// What the Secrets page knows about where saved passwords are.
struct SecretsWhere {
    /// The counts, or why they could not be read (never a value).
    locations: Result<nekoterm_store::secrets::SecretLocations, String>,
    /// `None` when it could not be read.
    vault_exists: Option<bool>,
    /// The keychain was read for these counts (on request); otherwise only the vault was.
    keychain_checked: bool,
}

pub struct SettingsDialog {
    section: SettingsSection,
    s: AppSettings,
    focus: FocusHandle,
    scroll: ScrollHandle,
    fonts: Vec<String>,
    pending: HashMap<&'static str, Write>,
    flush_task: Option<Task<()>>,
    /// Tracks overlapping async settings writes and orders their post-write reconciliation.
    writes: WriteTracker,
    /// Numbers `apply_theme` writes so an older failed write cannot roll back a newer choice.
    theme_apply_checks: crate::bg_image::Latest,
    // widgets
    font: Entity<Combo>,
    size: Entity<NumberField>,
    scrollback: Entity<NumberField>,
    hist_conn: Entity<NumberField>,
    hist_quick: Entity<NumberField>,
    auto_lock: Entity<NumberField>,
    locale_select: Entity<Select>,
    ssh_connect_timeout: Entity<NumberField>,
    ssh_keepalive: Entity<NumberField>,
    visor_height: Entity<NumberField>,
    shell_select: Entity<Select>,
    shells: Vec<nekoterm_core::shell::ShellProfile>,
    /// The look for installed shells has finished (until then the drop-down says "Looking...").
    shells_found: bool,
    shell_err: Option<String>,
    startup_layout: Entity<Select>,
    startup_layouts: Option<Vec<nekoterm_store::layouts::SavedLayout>>,
    /// Why the saved layouts could not be read (the hint says so instead of "none yet").
    startup_layouts_error: Option<String>,
    import_path: Entity<TextField>,
    export_path: Entity<TextField>,
    sync_path: Entity<TextField>,
    /// The system file picker failed: the Sync row draws the typed path (otherwise a line and
    /// Browse).
    sync_type_fallback: bool,
    sync_status: Option<nekoterm_store::sync::SyncStatus>,
    sync_msg: Option<String>,
    ai_endpoint: Entity<TextField>,
    ai_endpoint_err: Option<String>,
    ai_model: Entity<TextField>,
    ai_discovered_models: Vec<String>,
    ai_models_loading: bool,
    ai_models_err: Option<String>,
    ai_models_gen: u64,
    ai_models_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ai_key_input: Entity<TextField>,
    aws_profile_select: Entity<Select>,
    aws_region_select: Entity<Select>,
    /// The profile names found in the AWS settings files (read when the dialog opens).
    aws_profiles: Vec<String>,
    /// The AWS settings files have been read (until then the profile drop-down says "Looking...").
    aws_found: bool,
    themes_msg: Option<(bool, String)>,
    pick: theme_pick::ThemePick,
    /// A theme whose row should get the keyboard once listed (after a duplicate).
    focus_theme: PendingThemeFocus,
    /// One focus handle per theme row, so a row can be focused from code.
    theme_rows: HashMap<String, FocusHandle>,
    /// Set while drawing: the row to focus once the frame is built.
    focus_now: Option<FocusHandle>,
    /// A theme copy, rename or delete is running in the store: a repeated Enter must not start it again.
    theme_op: crate::ui::in_flight::InFlight,
    /// Where the saved passwords are (read when the dialog opens, after a storage change and after
    /// a move); `None` until the first read arrives.
    secrets_where: Option<SecretsWhere>,
    /// A move of saved passwords is running: a second click must not start another.
    move_op: crate::ui::in_flight::InFlight,
    /// The storage choice was changed here and the write has not finished: read where the
    /// passwords are once it has.
    secrets_stale: bool,
    /// A look in the system keychain is running (the Check button waits for it).
    keychain_checking: bool,
    /// The keychain result no longer describes the storage (a move or a storage change).
    keychain_check_stale: bool,
    /// The kept keychain result is from before this visit to the page.
    keychain_result_old: bool,
    /// Something was typed in the font field since it got the focus.
    font_typed: bool,
    /// Bumped when the storage or the saved passwords change; a check that began before it does
    /// not clear the stale mark.
    secrets_epoch: u64,
    /// Bumped by each write start and each resync read; an older read is dropped.
    resync_gen: u64,
    /// Numbers the reads of where the passwords are, so a slow older read cannot replace a newer.
    secrets_gen: u64,
    /// The setting whose widget has the keyboard (set on focus in, cleared on focus out).
    focused_key: Option<&'static str>,
    /// Keys that changed elsewhere while their widget had the keyboard: set when it lets go.
    held_changed: std::collections::HashSet<&'static str>,
    /// A settings change arrived while a write was running and was not looked at.
    resync_deferred: bool,
    /// An external `ui.env_labels` change arrived while a write was running and must be applied
    /// once the write settles.
    pub(super) env_resync_deferred: bool,
    /// A write settled while `resync_deferred` was true: defer `json_on_writes_settled` until
    /// `resync_from_store` completes so any queued JSON open exports the resynced `self.s`.
    json_settle_after_resync: bool,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    test_json_settle: Option<std::rc::Rc<std::cell::RefCell<Vec<(bool, AppSettings)>>>>,
    log_ui: logging::LogUi,
    json: json_view::JsonView,
    quick: quick_commands::QuickUi,
    pf: profiles::ProfilesUi,
    /// The default profile as rows read it ("the default profile sets this"); set at the start of
    /// each draw so every row of that draw shares one skip list.
    default_layer: Option<profiles::DefaultLayer>,
    bg: background::BgUi,
    te: theme_editor::ThemeEditUi,
    env: env_labels::EnvUi,
    // keybindings
    keymap: Keymap,
    keymap_gen: u64,
    quick_meta_gen: u64,
    bookmarks_gen: u64,
    folds_gen: u64,
    keys_cache: KeysCache,
    /// The dialog is being resized by one of its grips.
    resize: Option<dialog_size::Drag>,
    /// Size while a resize is in progress (written to the store when the button is released).
    resize_to: Option<(f32, f32)>,
    key_edit: KeyEdit,
    kb_filter: Entity<TextField>,
    /// Which folds of the page are open; forgotten when the page is left.
    folds: page_plan::Folds,
    key_msg: Option<String>,
    /// What the bookmarks named by the keybindings are (title, what they run), once read.
    /// `None` until the read finishes; a bookmark that does not exist maps to `None`.
    bookmarks: Option<HashMap<String, Option<Trust>>>,
    /// Saved quick commands for Keybindings rows, trust fingerprints, and readable titles.
    quick_commands_meta: Option<HashMap<String, nekoterm_store::QuickCommand>>,
    quick_commands_list: Vec<nekoterm_store::QuickCommand>,
    /// The stored keybindings as this dialog last knew them (when it opened, then as last saved):
    /// a save applies only what the user changed here on top of what is stored now, so a change
    /// made elsewhere meanwhile (an import) is not overwritten.
    kb_base: BTreeMap<String, String>,
    // search, changed markers, revert (settings_ui/search.rs)
    search: Entity<TextField>,
    results: Vec<search::Hit>,
    sel: usize,
    /// The settings as they were when the dialog opened, for "Revert changes made since Settings
    /// opened".
    snapshot: AppSettings,
    /// The row a search result opened, highlighted for a moment.
    highlight: Option<&'static str>,
    highlight_task: Option<Task<()>>,
    /// The row key still waiting to be scrolled into view (read when the row is painted).
    scroll_to: Rc<Cell<Option<&'static str>>>,
    /// The page list scrolls in a short window; the marked page is scrolled into view when it
    /// changes (a search hit, the arrow keys, a page opened from elsewhere).
    nav_scroll: gpui::ScrollHandle,
    /// One focus handle per row of the page list, in `SECTIONS` order: the arrow keys move the
    /// keyboard focus along them, and only the marked row is a Tab stop.
    nav_focus: Vec<FocusHandle>,
    /// The page the list last scrolled into view, so a wheel scroll of the list is not undone.
    nav_shown: Option<SettingsSection>,
    /// The update controller (for the update mark and "Check now" on the Updates rows).
    update: Option<Entity<crate::update::UpdateController>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for SettingsDialog {}

impl Focusable for SettingsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The lasting line under "Saved passwords" while keychain copies are waiting to be removed.
fn keychain_pending_text(n: usize, names: nekoterm_core::platform::KeychainNames) -> String {
    let store = secrets_where::store_name(nekoterm_store::secrets::BackendKind::Keychain, names);
    format!(
        "{n} old {} in {store} could not be removed yet ({store} was not available or refused). \"Forget these\" gives up; the {} then stay in {store} until you remove {} there.",
        if n == 1 { "copy" } else { "copies" },
        if n == 1 { "copy" } else { "copies" },
        if n == 1 { "it" } else { "them" }
    )
}

impl SettingsDialog {
    /// What the window reports is in force for the global settings (a picture that is not shown,
    /// an effect that was replaced), for the preview card.
    fn preview_in_force(s: &AppSettings, cx: &gpui::App) -> preview::InForce {
        preview::InForce::of(
            cx.try_global::<crate::bg_image::Failure>(),
            cx.try_global::<crate::root::WindowStatus>()
                .map(|w| (&w.layer, &w.plan)),
            s,
        )
    }

    /// Show the update mark and "Check now" on the Updates rows, and follow the controller.
    pub fn attach_update(
        &mut self,
        ctl: Entity<crate::update::UpdateController>,
        cx: &mut Context<Self>,
    ) {
        self._subs
            .push(cx.observe(&ctl, |_this, _c, cx| cx.notify()));
        self.update = Some(ctl);
    }

    pub fn new(
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SettingsDialog {
        let s: AppSettings = (*crate::app::settings(cx)).clone();
        let kb_base = s.keybindings.clone();
        let p = palette::current(cx);
        let fonts = order_fonts(&crate::app::all_fonts(cx));
        let mut subs: Vec<Subscription> = Vec::new();

        // The list offers only the families that measure as monospace (any name can still be
        // typed); `fonts` stays the whole installed list, for the "not installed" check.
        let mut mono = installed_monospace(&fonts, window, cx);
        mono.sort_by_key(|n| n.to_lowercase());
        let mono_count = mono.len();
        let font = crate::ui::combo::new_combo(
            "settings-font",
            &s.font_family,
            "type a family name or pick one",
            mono,
            mono_count,
            p,
            cx,
        );
        let size = cx.new(|cx| {
            NumberField::new(
                "settings-size",
                f64::from(s.font_size),
                6.0,
                72.0,
                1.0,
                true,
                cx,
            )
        });
        let scrollback = cx.new(|cx| {
            NumberField::new(
                "settings-scrollback",
                f64::from(s.scrollback_lines),
                0.0,
                1_000_000.0,
                1000.0,
                true,
                cx,
            )
        });
        let hist_conn = cx.new(|cx| {
            NumberField::new(
                "settings-hist-conn",
                f64::from(s.history_max_connections),
                0.0,
                100_000.0,
                10.0,
                true,
                cx,
            )
        });
        let hist_quick = cx.new(|cx| {
            NumberField::new(
                "settings-hist-quick",
                f64::from(s.history_max_quick_connect),
                0.0,
                100_000.0,
                10.0,
                true,
                cx,
            )
        });
        let al = f64::from(s.auto_lock_minutes);
        let auto_lock = cx.new(|cx| {
            NumberField::new(
                "settings-autolock",
                al,
                0.0,
                f64::from(nekoterm_store::settings::MAX_AUTO_LOCK_MINUTES),
                1.0,
                true,
                cx,
            )
        });
        let locale_options: Vec<SelectOption> = crate::i18n::Locale::ALL
            .iter()
            .map(|l| SelectOption::new(l.as_setting_str(), l.label()))
            .collect();
        let initial_locale = crate::i18n::from_settings(&s).as_setting_str().to_string();
        let locale_select = cx.new(|cx| {
            let mut sel = Select::new(locale_options, Some(initial_locale), p, cx);
            sel.set_width(px(220.0));
            sel
        });
        subs.push(cx.subscribe(
            &locale_select,
            |this, _sel, ev: &SelectEvent, cx| match ev {
                SelectEvent::Changed(val) => {
                    let v = val.clone();
                    this.queue(
                        crate::i18n::SETTING_KEY,
                        move |s| {
                            if v == "auto" {
                                s.extra.remove(crate::i18n::SETTING_KEY);
                            } else {
                                s.extra
                                    .insert(crate::i18n::SETTING_KEY.to_string(), v.clone().into());
                            }
                        },
                        cx,
                    );
                    this.flush(cx);
                    cx.notify();
                }
            },
        ));
        let ct = crate::connect::mapping::ssh_connect_timeout_secs(&s) as f64;
        let ssh_connect_timeout = cx.new(|cx| {
            NumberField::new(
                "settings-ssh-connect-timeout",
                ct,
                crate::connect::mapping::MIN_SSH_CONNECT_TIMEOUT_SECS as f64,
                crate::connect::mapping::MAX_SSH_CONNECT_TIMEOUT_SECS as f64,
                1.0,
                true,
                cx,
            )
        });
        let ka = crate::connect::mapping::ssh_keepalive_secs(&s) as f64;
        let ssh_keepalive = cx.new(|cx| {
            NumberField::new(
                "settings-ssh-keepalive",
                ka,
                0.0,
                crate::connect::mapping::MAX_SSH_KEEPALIVE_SECS as f64,
                1.0,
                true,
                cx,
            )
        });
        let vh = f64::from(crate::visor::height_pct(&s));
        let visor_height = cx.new(|cx| {
            NumberField::new(
                "settings-visor-height",
                vh,
                f64::from(crate::visor::MIN_HEIGHT_PCT),
                f64::from(crate::visor::MAX_HEIGHT_PCT),
                1.0,
                true,
                cx,
            )
        });
        let default_exec = nekoterm_core::shell::default_profile();
        let shells = vec![default_exec.clone()];
        let (shell_opts, shell_sel) = pickers::looking_options();
        let shell_select = cx.new(|cx| {
            let mut sel = Select::new(shell_opts, Some(shell_sel), p, cx);
            sel.set_width(px(260.0));
            sel.set_disabled(true, cx);
            sel
        });
        let import_path = cx.new(|cx| {
            TextField::new("settings-import-path", cx)
                .placeholder("Path to theme (.itermcolors, .json, .yaml, .nekotheme)")
        });
        let export_path =
            cx.new(|cx| TextField::new("settings-export-path", cx).placeholder("file to write"));
        let sync_path_init = crate::sync_ui::sync_path_of(&s);
        let sync_disabled = crate::sync_ui::is_sync_disabled(cx);
        let sync_path = cx.new(|cx| {
            let mut f = TextField::new("settings-sync-path", cx)
                .placeholder("Path to .nekosync file (OneDrive, iCloud, Dropbox, Syncthing, Git)")
                .with_text(&sync_path_init);
            if sync_disabled {
                f.set_enabled(false, cx);
            }
            f
        });
        let ai_endpoint_val = s
            .extra
            .get(crate::ai_panel::AI_ENDPOINT_KEY)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let ai_endpoint = cx.new(|cx| {
            TextField::new("settings-ai-endpoint", cx)
                .placeholder("https://api.openai.com/v1 or http://localhost:11434/v1")
                .with_text(ai_endpoint_val)
        });
        let ai_endpoint_err = if ai_endpoint_val.trim().is_empty() {
            None
        } else {
            nekoterm_core::ai::validate_endpoint_url(ai_endpoint_val)
                .err()
                .map(|e| e.to_string())
        };
        let ai_model_val = s
            .extra
            .get(crate::ai_panel::AI_MODEL_KEY)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let ai_model = cx.new(|cx| {
            TextField::new("settings-ai-model", cx)
                .placeholder("llama3.2 / gpt-4o-mini / claude-sonnet-4-5")
                .with_text(ai_model_val)
        });
        let ai_key_input = cx.new(|cx| {
            TextField::new("settings-ai-key", cx)
                .masked()
                .placeholder("Enter API key to save in Vault / Keychain")
        });
        let (aws_profile_opts, aws_profile_sel) = pickers::looking_options();
        let aws_profile_select = cx.new(|cx| {
            let mut sel = Select::new(aws_profile_opts, Some(aws_profile_sel), p, cx);
            sel.set_width(px(220.0));
            sel.set_disabled(true, cx);
            sel
        });
        let (aws_region_opts, aws_region_sel) =
            pickers::aws_region_options(&crate::host_discovery_ui::aws_region(&s));
        let aws_region_select = cx.new(|cx| {
            let mut sel = Select::new(aws_region_opts, Some(aws_region_sel), p, cx);
            sel.set_width(px(220.0));
            sel
        });

        // The font family: a combo (installed fonts to pick from, free text accepted).
        subs.push(
            cx.subscribe(&font, |this, c, ev: &ComboEvent, cx| match ev {
                ComboEvent::Picked(name) => {
                    this.font_typed = false;
                    this.held_changed.remove("font_family");
                    this.set_font(name.clone(), cx);
                    cx.notify();
                }
                ComboEvent::Typed => {
                    this.font_typed = true;
                    // Only a name that is installed (or the built-in "monospace" default) is used
                    // while typing; any other name waits for Enter, a pick or leaving the field
                    // (a half-typed name would restyle the terminal with a fallback font).
                    let name = c.read(cx).field().read(cx).text().trim().to_string();
                    if name == "monospace" || this.fonts.contains(&name) {
                        this.queue("font_family", move |s| s.font_family = name.clone(), cx);
                    }
                    cx.notify();
                }
                ComboEvent::Submit => {
                    let name = c.read(cx).field().read(cx).text().trim().to_string();
                    if !name.is_empty() {
                        this.font_typed = false;
                        this.held_changed.remove("font_family");
                        this.set_font(name, cx);
                    }
                    cx.notify();
                }
                ComboEvent::Cancel => this.close(cx),
            }),
        );
        // Leaving the field with a name typed in full applies it (the other ways are Enter and a pick).
        let font_focus = font.read(cx).focus_handle(cx);
        subs.push(cx.on_focus_out(&font_focus, window, |this, _ev, _w, cx| {
            // Typed text is applied; otherwise the field follows what is stored (it may have
            // changed elsewhere while the field had the focus).
            let held = this.held_changed.remove("font_family");
            if this.font_typed {
                this.font_typed = false;
                this.commit_font_text(cx);
            } else if held {
                this.sync_widgets(&["font_family"], cx);
            }
        }));
        // Numbers: write when valid.
        macro_rules! num {
            ($field:ident, $apply:expr) => {{
                let ent = self_ent(&$field);
                subs.push(
                    cx.subscribe(&ent, |this, n, ev: &NumberEvent, cx| match ev {
                        NumberEvent::Changed => {
                            if let Some(v) = n.read(cx).value(cx) {
                                let f: fn(&mut Self, f64, &mut Context<Self>) = $apply;
                                f(this, v, cx);
                            }
                        }
                        NumberEvent::Submit => this.flush(cx),
                        NumberEvent::Cancel => this.close(cx),
                    }),
                );
            }};
        }
        fn self_ent<T: 'static>(e: &Entity<T>) -> Entity<T> {
            e.clone()
        }
        num!(size, |t, v, cx| t.queue(
            "font_size",
            move |s| s.font_size = v as f32,
            cx
        ));
        num!(scrollback, |t, v, cx| t.queue(
            "scrollback_lines",
            move |s| s.scrollback_lines = v as u32,
            cx
        ));
        num!(hist_conn, |t, v, cx| t.queue(
            "history_max_connections",
            move |s| s.history_max_connections = v as u32,
            cx
        ));
        num!(hist_quick, |t, v, cx| t.queue(
            "history_max_quick_connect",
            move |s| s.history_max_quick_connect = v as u32,
            cx
        ));
        num!(auto_lock, |t, v, cx| t.queue(
            "auto_lock",
            move |s| s.auto_lock_minutes = v as u32,
            cx
        ));
        num!(ssh_connect_timeout, |t, v, cx| t.queue(
            crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY,
            move |s| crate::connect::mapping::set_ssh_connect_timeout_secs(s, v as u64),
            cx
        ));
        num!(ssh_keepalive, |t, v, cx| t.queue(
            crate::connect::mapping::SSH_KEEPALIVE_KEY,
            move |s| crate::connect::mapping::set_ssh_keepalive_secs(s, v as u64),
            cx
        ));
        num!(visor_height, |t, v, cx| t.queue(
            crate::visor::VISOR_HEIGHT_PCT_KEY,
            move |s| crate::visor::set_height_pct(s, v.round() as u8),
            cx
        ));
        // Text fields.
        subs.push(
            cx.subscribe(&shell_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                this.apply_shell_choice(&v.clone(), cx);
            }),
        );
        subs.push(
            cx.subscribe(&import_path, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Submit => {
                    let p = f.read(cx).text().trim().to_string();
                    this.import_from(p.into(), cx);
                }
                FieldEvent::Cancel => this.close(cx),
                FieldEvent::Changed => {}
            }),
        );
        subs.push(
            cx.subscribe(&export_path, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Submit => this.export_selected(cx),
                FieldEvent::Cancel => this.close(cx),
                FieldEvent::Changed => {}
            }),
        );
        subs.push(
            cx.subscribe(&sync_path, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    let t = f.read(cx).text().trim().to_string();
                    this.sync_msg = None;
                    this.queue(
                        crate::sync_ui::SYNC_PATH_KEY,
                        move |s| {
                            if t.is_empty() {
                                s.extra.remove(crate::sync_ui::SYNC_PATH_KEY);
                            } else {
                                s.extra.insert(
                                    crate::sync_ui::SYNC_PATH_KEY.to_string(),
                                    t.clone().into(),
                                );
                            }
                        },
                        cx,
                    );
                }
                FieldEvent::Submit => this.flush(cx),
                FieldEvent::Cancel => this.close(cx),
            }),
        );
        subs.push(
            cx.subscribe(&ai_endpoint, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    let t = f.read(cx).text().trim().to_string();
                    this.ai_endpoint_changed(t, cx);
                }
                FieldEvent::Submit => this.flush(cx),
                FieldEvent::Cancel => this.close(cx),
            }),
        );
        subs.push(cx.subscribe_in(
            &aws_profile_select,
            window,
            |this, _s, ev: &SelectEvent, window, cx| {
                let SelectEvent::Changed(v) = ev;
                this.apply_aws_choice(true, v.clone(), window, cx);
            },
        ));
        subs.push(cx.subscribe_in(
            &aws_region_select,
            window,
            |this, _s, ev: &SelectEvent, window, cx| {
                let SelectEvent::Changed(v) = ev;
                this.apply_aws_choice(false, v.clone(), window, cx);
            },
        ));
        subs.push(
            cx.subscribe(&ai_model, |this, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    let t = f.read(cx).text().trim().to_string();
                    this.ai_model_changed(t, cx);
                }
                FieldEvent::Submit => this.flush(cx),
                FieldEvent::Cancel => this.close(cx),
            }),
        );
        subs.push(
            cx.subscribe(&ai_key_input, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Submit => this.save_ai_api_key(cx),
                FieldEvent::Cancel => this.close(cx),
                FieldEvent::Changed => {}
            }),
        );
        let startup_layout = cx.new(|cx| {
            let mut sel = Select::new(Vec::new(), crate::layouts_ui::startup_layout_id(&s), p, cx);
            sel.set_placeholder("Select a saved layout...");
            sel
        });
        subs.push(
            cx.subscribe(&startup_layout, |this, _sel, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(id) = ev;
                let id = id.clone();
                this.queue(
                    crate::layouts_ui::STARTUP_LAYOUT_ID_KEY,
                    move |s| {
                        if id.is_empty() {
                            s.extra.remove(crate::layouts_ui::STARTUP_LAYOUT_ID_KEY);
                        } else {
                            s.extra.insert(
                                crate::layouts_ui::STARTUP_LAYOUT_ID_KEY.to_string(),
                                serde_json::json!(id),
                            );
                        }
                    },
                    cx,
                );
            }),
        );

        let search = cx.new(|cx| {
            TextField::new("settings-search", cx)
                .placeholder("Search settings")
                .with_padding(search::ICON_ROOM, search::HINT_ROOM)
        });
        let kb_filter =
            cx.new(|cx| TextField::new("settings-kb-filter", cx).placeholder("Filter shortcuts"));
        subs.push(
            cx.subscribe(&kb_filter, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    this.clear_key_edit();
                    this.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
                    cx.notify();
                }
                FieldEvent::Cancel => {
                    if matches!(this.key_edit, KeyEdit::Capturing(_)) {
                        this.key_edit = KeyEdit::Idle;
                        this.key_msg = None;
                        cx.notify();
                    } else if !this.kb_filter.read(cx).text().is_empty() {
                        this.kb_filter.update(cx, |f, cx| f.clear(cx));
                        cx.notify();
                    } else {
                        this.escape(cx);
                    }
                }
                FieldEvent::Submit => {}
            }),
        );
        subs.push(
            cx.subscribe(&search, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => this.search_changed(cx),
                FieldEvent::Submit => this.open_selected_result(cx),
                FieldEvent::Cancel => this.escape(cx),
            }),
        );
        // An import (or another window / modal like MCP Servers) changed the settings: resync live rows.
        subs.push(cx.observe_global_in::<crate::app::SettingsGlobal>(
            window,
            |this: &mut SettingsDialog, window, cx| {
                this.env_resync(Some(window), cx);
                this.sync_resync(cx);
            },
        ));
        // The stored themes changed (sync, an import, another window): redraw, so a theme being
        // edited without changes reopens on what is stored now and the terminal follows it.
        subs.push(cx.observe_global::<crate::app::ThemesGlobal>(
            |_this: &mut SettingsDialog, cx| {
                cx.notify();
            },
        ));
        subs.push(cx.observe_global::<crate::sync_auto::SyncAutoGlobal>(
            |_this: &mut SettingsDialog, cx| {
                cx.notify();
            },
        ));
        // The root ended the preview by itself (another tab came to the front): the theme shown
        // as chosen goes with it.
        subs.push(cx.observe_global::<crate::app::PreviewDropped>(
            |this: &mut SettingsDialog, cx| {
                this.pick.follow(&this.s.theme_id);
                cx.notify();
            },
        ));
        let snapshot = s.clone();
        let log_ui = logging::LogUi::new(&s, cx);
        let quick = quick_commands::QuickUi::new(p, cx);
        let pf = profiles::ProfilesUi::new(&s, &fonts, p, window, cx);
        let bg = background::BgUi::new(&s, cx);
        // The widget with the keyboard keeps what is typed in it while the stored value changes
        // elsewhere; it is set from the settings when focus leaves.
        {
            let fields: Vec<(&'static str, FocusHandle)> = vec![
                ("font_family", font.read(cx).focus_handle(cx)),
                ("font_size", size.read(cx).focus_handle(cx)),
                ("scrollback_lines", scrollback.read(cx).focus_handle(cx)),
                (
                    "history_max_connections",
                    hist_conn.read(cx).focus_handle(cx),
                ),
                (
                    "history_max_quick_connect",
                    hist_quick.read(cx).focus_handle(cx),
                ),
                ("auto_lock_minutes", auto_lock.read(cx).focus_handle(cx)),
                (
                    crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY,
                    ssh_connect_timeout.read(cx).focus_handle(cx),
                ),
                (
                    crate::connect::mapping::SSH_KEEPALIVE_KEY,
                    ssh_keepalive.read(cx).focus_handle(cx),
                ),
                (
                    crate::visor::VISOR_HEIGHT_PCT_KEY,
                    visor_height.read(cx).focus_handle(cx),
                ),
                (
                    crate::sync_ui::SYNC_PATH_KEY,
                    sync_path.read(cx).focus_handle(cx),
                ),
                (
                    crate::ai_panel::AI_ENDPOINT_KEY,
                    ai_endpoint.read(cx).focus_handle(cx),
                ),
                (
                    crate::ai_panel::AI_MODEL_KEY,
                    ai_model.read(cx).focus_handle(cx),
                ),
                (
                    "session_log.rotate_mib",
                    log_ui.rotate.read(cx).focus_handle(cx),
                ),
                ("session_log.keep", log_ui.keep.read(cx).focus_handle(cx)),
                (crate::bg_image::KEY, bg.path.read(cx).focus_handle(cx)),
            ];
            for (key, handle) in fields {
                subs.push(cx.on_focus_in(&handle, window, move |this, _w, _cx| {
                    this.focused_key = Some(key);
                    if key == "font_family" {
                        this.font_typed = false;
                    }
                }));
                subs.push(cx.on_focus_out(&handle, window, move |this, _ev, _w, cx| {
                    if this.focused_key == Some(key) {
                        this.focused_key = None;
                    }
                    // The font field applies what was typed in its own handler.
                    if key != "font_family" && this.held_changed.remove(key) {
                        this.sync_widgets(&[key], cx);
                    }
                }));
            }
        }
        let keymap = cx
            .try_global::<KeymapGlobal>()
            .map(|k| k.0.clone())
            .unwrap_or_else(|| Keymap::from_overrides(&s.keybindings));
        let pick = theme_pick::ThemePick::new(&s.theme_id);
        let focus = cx.focus_handle();
        let search_focus = search.read(cx).focus_handle(cx);
        window.focus(&search_focus);
        let mut dialog = SettingsDialog {
            section,
            s,
            focus,
            scroll: ScrollHandle::new(),
            fonts,
            pending: HashMap::new(),
            flush_task: None,
            writes: WriteTracker::default(),
            theme_apply_checks: Default::default(),
            font,
            size,
            scrollback,
            hist_conn,
            hist_quick,
            auto_lock,
            locale_select,
            ssh_connect_timeout,
            ssh_keepalive,
            visor_height,
            shell_select,
            shells,
            shell_err: None,
            shells_found: false,
            startup_layout,
            startup_layouts: None,
            startup_layouts_error: None,
            import_path,
            export_path,
            sync_path,
            sync_type_fallback: false,
            sync_status: None,
            sync_msg: None,
            ai_endpoint,
            ai_endpoint_err,
            ai_model,
            ai_discovered_models: Vec::new(),
            ai_models_loading: false,
            ai_models_err: None,
            ai_models_gen: 0,
            ai_models_cancel: None,
            ai_key_input,
            aws_profile_select,
            aws_region_select,
            aws_profiles: Vec::new(),
            aws_found: false,
            themes_msg: None,
            pick,
            focus_theme: Default::default(),
            theme_rows: HashMap::new(),
            focus_now: None,
            theme_op: Default::default(),
            secrets_where: None,
            move_op: Default::default(),
            secrets_stale: false,
            keychain_checking: false,
            keychain_check_stale: false,
            keychain_result_old: false,
            font_typed: false,
            secrets_epoch: 0,
            resync_gen: 0,
            secrets_gen: 0,
            resync_deferred: false,
            env_resync_deferred: false,
            json_settle_after_resync: false,
            #[cfg(test)]
            test_json_settle: None,
            focused_key: None,
            held_changed: Default::default(),
            log_ui,
            quick,
            pf,
            default_layer: None,
            bg,
            te: Default::default(),
            env: Default::default(),
            keymap,
            keymap_gen: 0,
            quick_meta_gen: 0,
            bookmarks_gen: 0,
            folds_gen: 0,
            keys_cache: KeysCache::default(),
            resize: None,
            resize_to: None,
            key_edit: KeyEdit::Idle,
            kb_filter,
            folds: page_plan::Folds::default(),
            key_msg: None,
            bookmarks: None,
            quick_commands_meta: None,
            quick_commands_list: Vec::new(),
            kb_base,
            search,
            results: Vec::new(),
            sel: 0,
            snapshot,
            json: Default::default(),
            highlight: None,
            highlight_task: None,
            scroll_to: Rc::new(Cell::new(None)),
            nav_scroll: gpui::ScrollHandle::new(),
            nav_focus: SECTIONS.iter().map(|_| cx.focus_handle()).collect(),
            nav_shown: None,
            update: None,
            _subs: subs,
        };
        dialog.load_bookmark_info(cx);
        dialog.load_sync_status(cx);
        dialog.load_secrets_where(false, cx);
        dialog.load_quick_command_info(cx);
        dialog.reload_startup_layouts(cx);
        // The shells on this computer and the AWS profiles are looked for off the UI thread.
        crate::app::bg(
            cx,
            nekoterm_core::shell::discover,
            |this: &mut Self, found, cx| {
                if !found.is_empty() {
                    this.shells = found;
                }
                this.shells_found = true;
                this.refresh_shell_select(cx);
            },
        );
        crate::app::bg(
            cx,
            pickers::read_aws_profiles,
            |this: &mut Self, found, cx| {
                this.aws_profiles = found;
                this.aws_found = true;
                this.refresh_aws_selects(cx);
            },
        );
        dialog
    }

    /// Read where the saved passwords are. The vault is read by name (it need not be unlocked).
    /// The system keychain is read only when `check_keychain` is set, which only a click on
    /// "Check the system keychain" or a successful move does: reading it can ask the user to
    /// unlock it, and nothing may do that on its own when Settings opens or a setting changes.
    /// A keychain result is kept across page re-entry and reloads until a move or a storage
    /// change makes it stale. The temporary profile never reaches the keychain. A read that
    /// finishes after a newer one was started is dropped.
    fn load_secrets_where(&mut self, check_keychain: bool, cx: &mut Context<Self>) {
        let check_keychain = check_keychain && !crate::app::is_temporary(cx);
        if !check_keychain && self.keychain_checking {
            // A look at the keychain is running; a vault-only read would drop its result.
            return;
        }
        if !check_keychain
            && secrets_where::keychain_result_stands(
                self.secrets_where
                    .as_ref()
                    .is_some_and(|w| w.locations.is_ok()),
                self.secrets_where
                    .as_ref()
                    .is_some_and(|w| w.keychain_checked),
                self.keychain_check_stale,
            )
        {
            return;
        }
        self.secrets_gen += 1;
        let generation = self.secrets_gen;
        let epoch = self.secrets_epoch;
        if check_keychain {
            self.keychain_checking = true;
        }
        with_store(
            cx,
            move |svc| {
                let store = svc.store();
                let kc = nekoterm_store::keychain::Keychain::new();
                // Tests never reach a keychain.
                let ask = check_keychain && !cfg!(test);
                let locations = store
                    .secret_locations(ask.then_some(&kc as &dyn nekoterm_store::SecretStore))
                    .map_err(|e| crate::app::describe_store_error_for(svc, &e));
                SecretsWhere {
                    locations,
                    // A read error is "unknown": the auto-lock row stays shown.
                    vault_exists: store.vault().is_initialised().ok(),
                    keychain_checked: ask,
                }
            },
            move |this, r, cx| {
                if check_keychain {
                    this.keychain_checking = false;
                }
                if let Some(w) = r
                    && generation == this.secrets_gen
                {
                    if keychain_check_is_stale(check_keychain, epoch, this.secrets_epoch) {
                        // A storage change happened while this keychain check ran: drop the
                        // pre-change result and reload the current backend's vault counts.
                        this.load_secrets_where(false, cx);
                        cx.notify();
                        return;
                    }
                    if check_keychain {
                        this.keychain_check_stale = false;
                        this.keychain_result_old = false;
                    }
                    this.secrets_where = Some(w);
                }
                cx.notify();
            },
        );
    }

    /// The keychain result (if any) no longer describes the storage: forget it and look again at
    /// the vault only.
    fn secrets_changed(&mut self, cx: &mut Context<Self>) {
        self.keychain_check_stale = true;
        self.secrets_epoch += 1;
        self.load_secrets_where(false, cx);
    }

    /// Move the saved passwords that are not in `target` into it. `target` is the storage the
    /// button named; if the choice has changed since, nothing moves. A password whose two copies
    /// differ stays in both and is reported. Nothing is written in the clear or logged; this
    /// may ask the user to unlock the keychain (it was asked for by a click).
    fn move_saved_passwords(
        &mut self,
        target: nekoterm_store::secrets::BackendKind,
        cx: &mut Context<Self>,
    ) {
        if crate::app::is_temporary(cx) {
            return;
        }
        if self.writes.is_busy() || self.pending.contains_key("secret_backend") {
            self.toast(
                ToastLevel::Info,
                "Wait for the storage change to finish, then move the saved passwords.",
                cx,
            );
            return;
        }
        if !self.move_op.begin() {
            return;
        }
        cx.notify();
        with_store(
            cx,
            move |svc| {
                let run = || -> nekoterm_store::Result<_> {
                    let s = svc.store().settings()?;
                    let now =
                        secrets_where::chosen_backend(s.secret_backend, s.secret_backend_resolved);
                    if now != Some(target) {
                        return Err(nekoterm_store::Error::Invalid(
                            "the storage choice changed; look again and then move".into(),
                        ));
                    }
                    let kc = nekoterm_store::keychain::Keychain::new();
                    let vault = svc.store().vault();
                    let report = svc.store().move_secrets_to(target, &kc, &vault)?;
                    Ok((target, report))
                };
                run().map_err(|e| crate::app::describe_store_error_for(svc, &e))
            },
            |this, r, cx| {
                this.move_op.finish();
                match r {
                    Some(Ok((target, report))) => {
                        let (text, warn) = secrets_where::move_summary(
                            &report,
                            target,
                            nekoterm_core::platform::keychain_names(),
                        );
                        this.toast(
                            if warn {
                                ToastLevel::Warning
                            } else {
                                ToastLevel::Info
                            },
                            text,
                            cx,
                        );
                        // The move read the keychain (and it was unlocked for it): look again.
                        this.keychain_check_stale = true;
                        this.load_secrets_where(true, cx);
                        // Dialogs underneath (the bookmark editor) say where a password is.
                        cx.emit(AppRequest::SecretsMoved);
                    }
                    Some(Err(msg)) => {
                        // A failed move says nothing new about the keychain: it is not read again
                        // (that could ask for an unlock a second time). What was seen is just no
                        // longer trusted.
                        this.secrets_changed(cx);
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not move the saved passwords: {msg}"),
                            cx,
                        );
                    }
                    // Cancelled: nothing ran to completion; no second keychain read.
                    None => this.secrets_changed(cx),
                }
            },
        );
    }

    fn load_sync_status(&mut self, cx: &mut Context<Self>) {
        if crate::sync_ui::is_sync_disabled(cx) {
            self.sync_status = None;
            return;
        }
        with_store(
            cx,
            |svc| {
                let dir = crate::sync_ui::state_dir_for(svc)?;
                nekoterm_store::sync::load_sync_status(&dir)
            },
            |this, r, cx| {
                if let Some(status) = r {
                    this.sync_status = status;
                    cx.notify();
                }
            },
        );
    }

    pub(crate) fn reload_startup_layouts(&mut self, cx: &mut Context<Self>) {
        with_store(
            cx,
            |svc| svc.store().list_layouts().map_err(|e| e.to_string()),
            |this, list, cx| {
                this.startup_layouts_error = match &list {
                    Some(Err(e)) => Some(e.clone()),
                    _ => None,
                };
                let layouts = list.and_then(Result::ok).unwrap_or_default();
                let opts: Vec<SelectOption> = layouts
                    .iter()
                    .map(|l| {
                        let panes = l.tree.leaf_count();
                        let label = if panes == 1 {
                            format!("{} (1 pane)", display_text(&l.name, 48))
                        } else {
                            format!("{} ({panes} panes)", display_text(&l.name, 48))
                        };
                        SelectOption::new(l.id.clone(), label)
                    })
                    .collect();
                let selected = crate::layouts_ui::startup_layout_id(&this.s);
                this.startup_layout.update(cx, |sel, cx| {
                    sel.set_options(opts, cx);
                    sel.set_selected(selected.as_deref(), cx);
                });
                this.startup_layouts = Some(layouts);
                cx.notify();
            },
        );
    }

    /// The stored settings changed under the open dialog (another window, a sync pull, an
    /// import): take over every key except those with an edit still waiting to be written.
    fn sync_resync(&mut self, cx: &mut Context<Self>) {
        self.load_sync_status(cx);
        if self.writes.is_busy() {
            // The write's own completion looks again, at the newest stored settings.
            self.resync_deferred = true;
            return;
        }
        self.resync_from_store(cx);
    }

    /// Read the stored settings now and take them over. The app-wide copy is not used: it can
    /// predate this dialog's own write, and applying it would put the old value back. If a write
    /// starts while the read runs, its completion looks again.
    fn resync_from_store(&mut self, cx: &mut Context<Self>) {
        self.resync_gen += 1;
        let read_id = self.resync_gen;
        with_store(
            cx,
            |svc| svc.store().settings().ok(),
            move |this, r, cx| {
                if this.writes.is_busy() {
                    this.resync_deferred = true;
                    return;
                }
                if this.resync_gen != read_id {
                    // A newer read (or a write that began and ended) took over.
                    return;
                }
                match r {
                    Some(Some(fresh)) => {
                        this.apply_resync(&fresh, cx);
                        if !this
                            .pending
                            .contains_key(nekoterm_store::env_label::SETTING_KEY)
                            && std::mem::take(&mut this.env_resync_deferred)
                        {
                            this.env_settle_after_write(&fresh, cx);
                        }
                        if std::mem::take(&mut this.json_settle_after_resync) {
                            this.settle_json_open(true, cx);
                        }
                    }
                    _ => {
                        this.env_resync_deferred = false;
                        if std::mem::take(&mut this.json_settle_after_resync) {
                            this.settle_json_open(false, cx);
                        }
                    }
                }
            },
        );
    }

    /// Lay the edits that are still queued over `fresh`, make that the dialog's copy and move the
    /// widgets whose value changed (see [`resync::resync`]).
    fn apply_resync(&mut self, fresh: &AppSettings, cx: &mut Context<Self>) {
        let pending: Vec<Write> = self.pending.values().cloned().collect();
        let r = resync::resync(&self.s, fresh, &pending);
        if r.changed.is_empty() && r.settings == self.s {
            return;
        }
        let keybindings_changed = r.changed.contains(&"keybindings");
        let storage_changed = r
            .changed
            .iter()
            .any(|k| matches!(*k, "secret_backend" | "secret_backend_resolved"));
        self.s = r.settings;
        if keybindings_changed {
            self.keymap = Keymap::from_overrides(&self.s.keybindings);
            self.keymap_gen = self.keymap_gen.wrapping_add(1);
            self.kb_base = self.s.keybindings.clone();
            // A shortcut being recorded is not interrupted by a change made elsewhere.
            if !matches!(self.key_edit, KeyEdit::Capturing(_)) {
                self.key_edit = KeyEdit::Idle;
                self.key_msg = None;
            }
        }
        let changed: Vec<&'static str> = r
            .changed
            .iter()
            .copied()
            .filter(|k| *k != "keybindings")
            .collect();
        let (now, held) = resync::split_held(&changed, self.focused_key);
        self.held_changed.extend(held);
        self.sync_widgets(&now, cx);
        if storage_changed {
            self.secrets_changed(cx);
        }
    }

    /// Read the bookmarks the keybindings open, to show their titles instead of bare ids.
    fn load_bookmark_info(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .keymap
            .rows()
            .iter()
            .filter_map(|a| a.bookmark_id().map(str::to_string))
            .collect();
        if ids.is_empty() {
            self.bookmarks = Some(HashMap::new());
            self.bookmarks_gen = self.bookmarks_gen.wrapping_add(1);
            return;
        }
        with_store(
            cx,
            move |svc| {
                ids.into_iter()
                    .map(|id| {
                        let store = svc.store();
                        let info = store.get_bookmark(&id).ok().map(|b| {
                            let r = binding_trust::resolve(&b, &|i| store.get_bookmark(i).ok());
                            Trust::of(svc.trust_key(), &r)
                        });
                        (id, info)
                    })
                    .collect::<HashMap<_, _>>()
            },
            |this, r, cx| {
                this.bookmarks = Some(r.unwrap_or_default());
                this.bookmarks_gen = this.bookmarks_gen.wrapping_add(1);
                cx.notify();
            },
        );
    }

    /// Read all saved quick commands so Keybindings shows a recorder row per quick command and
    /// computes trust fingerprints when binding one here.
    fn load_quick_command_info(&mut self, cx: &mut Context<Self>) {
        with_store(
            cx,
            |svc| svc.store().list_quick_commands().ok(),
            |this, r, cx| {
                if let Some(Some(list)) = r {
                    this.set_quick_commands_meta(&list);
                } else {
                    this.quick_commands_meta.get_or_insert_with(HashMap::new);
                    this.quick_meta_gen = this.quick_meta_gen.wrapping_add(1);
                }
                cx.notify();
            },
        );
    }

    pub(super) fn set_quick_commands_meta(&mut self, list: &[nekoterm_store::QuickCommand]) {
        self.quick_commands_list = list.to_vec();
        self.quick_commands_meta = Some(list.iter().map(|q| (q.id.clone(), q.clone())).collect());
        self.quick_meta_gen = self.quick_meta_gen.wrapping_add(1);
    }

    pub(super) fn upsert_quick_command_meta(&mut self, q: &nekoterm_store::QuickCommand) {
        if let Some(slot) = self
            .quick_commands_list
            .iter_mut()
            .find(|item| item.id == q.id)
        {
            *slot = q.clone();
        } else {
            self.quick_commands_list.push(q.clone());
        }
        self.quick_commands_meta
            .get_or_insert_with(HashMap::new)
            .insert(q.id.clone(), q.clone());
        self.quick_meta_gen = self.quick_meta_gen.wrapping_add(1);
    }

    /// Remove any keybinding pointing to a deleted quick command so no stale chord remains.
    pub(super) fn unbind_deleted_quick_command(&mut self, id: &str, cx: &mut Context<Self>) {
        let action = Action::RunQuickCommand { id: id.to_string() };
        if self.key_edit.references(&action) {
            self.key_edit = KeyEdit::Idle;
            self.key_msg = None;
        }
        self.quick_commands_list.retain(|q| q.id != id);
        if let Some(meta) = self.quick_commands_meta.as_mut() {
            meta.remove(id);
        }
        self.quick_meta_gen = self.quick_meta_gen.wrapping_add(1);
        let had_in_store = self
            .s
            .keybindings
            .keys()
            .any(|k| crate::actions::parse(k).ok().as_ref() == Some(&action));
        let had_in_keymap = !self.keymap.chords(&action).is_empty()
            || self
                .keymap
                .overrides()
                .keys()
                .any(|k| crate::actions::parse(k).ok().as_ref() == Some(&action));
        if had_in_store || had_in_keymap {
            let _ = self.keymap.unbind(&action);
            let stale: Vec<String> = self
                .keymap
                .overrides()
                .keys()
                .filter(|k| crate::actions::parse(k).ok().as_ref() == Some(&action))
                .cloned()
                .collect();
            for k in stale {
                self.keymap.remove_problem(&k);
            }
            let o = self.keymap.overrides();
            let base = std::mem::replace(&mut self.kb_base, o.clone());
            let action_for_store = action.clone();
            self.queue(
                "keybindings",
                move |s| {
                    s.keybindings = merge_keybindings(&base, &o, &s.keybindings);
                    s.keybindings.retain(|k, _| {
                        crate::actions::parse(k).ok().as_ref() != Some(&action_for_store)
                    });
                    binding_trust::apply(s, &[]);
                },
                cx,
            );
            // If `s.keybindings` still differed (e.g., an over-limit entry removed above),
            // rebuild `keymap` + `kb_base` when the store was the source of bindings.
            if had_in_store {
                self.keymap = Keymap::from_overrides(&self.s.keybindings);
            }
            self.keymap_gen = self.keymap_gen.wrapping_add(1);
            self.kb_base = self.s.keybindings.clone();
            self.flush(cx);
        }
    }

    /// The fingerprint a confirmation of this binding is bound to; `None` while the bookmark or
    /// quick command info has not loaded (or does not exist).
    fn fingerprint_of(&self, a: &Action, cx: &App) -> Option<String> {
        if let Some(word) = a.fixed_fingerprint() {
            return crate::app::services(cx).map(|svc| svc.trust_key().fixed_fingerprint(word));
        }
        if let Some(id) = a.quick_command_id() {
            let q = self.quick_commands_meta.as_ref()?.get(id)?;
            return crate::app::services(cx).map(|svc| {
                svc.trust_key()
                    .quick_command_fingerprint(id, &q.fingerprint())
            });
        }
        a.bookmark_id()
            .and_then(|id| self.bookmarks.as_ref()?.get(id)?.as_ref())
            .map(|i| i.fingerprint.clone())
    }

    /// The bookmark's or quick command's info had not loaded when the binding was made: read it
    /// now and write the confirmation record when it arrives (a record with no fingerprint would
    /// never match and the binding would ask on its first use).
    fn record_when_known(&mut self, chord: Chord, action: Action, cx: &mut Context<Self>) {
        if let Some(id) = action.quick_command_id().map(str::to_string) {
            with_store(
                cx,
                move |svc| {
                    let q = svc.store().get_quick_command(&id).ok()?;
                    let fp = svc
                        .trust_key()
                        .quick_command_fingerprint(&q.id, &q.fingerprint());
                    Some((q, fp))
                },
                move |this, r, cx| {
                    let Some((q, fp)) = r.flatten() else {
                        return;
                    };
                    let rec = binding_trust::record(&chord, &action, &fp);
                    this.quick_commands_meta
                        .get_or_insert_with(HashMap::new)
                        .insert(q.id.clone(), q);
                    this.quick_meta_gen = this.quick_meta_gen.wrapping_add(1);
                    let (c2, a2) = (chord.to_string_canonical(), action.text());
                    this.queue(
                        "binding-record",
                        move |s| {
                            if s.keybindings.get(&a2) == Some(&c2) {
                                binding_trust::apply(s, std::slice::from_ref(&rec));
                            }
                        },
                        cx,
                    );
                    this.flush(cx);
                },
            );
            return;
        }
        let Some(id) = action.bookmark_id().map(str::to_string) else {
            return;
        };
        with_store(
            cx,
            move |svc| {
                let store = svc.store();
                let b = store.get_bookmark(&id).ok()?;
                let r = binding_trust::resolve(&b, &|i| store.get_bookmark(i).ok());
                Some((id, Trust::of(svc.trust_key(), &r)))
            },
            move |this, r, cx| {
                let Some((id, info)) = r.flatten() else {
                    return;
                };
                let rec = binding_trust::record(&chord, &action, &info.fingerprint);
                this.bookmarks
                    .get_or_insert_with(HashMap::new)
                    .insert(id, Some(info));
                this.bookmarks_gen = this.bookmarks_gen.wrapping_add(1);
                // Only while the binding is still the one the user made.
                let (c2, a2) = (chord.to_string_canonical(), action.text());
                this.queue(
                    "binding-record",
                    move |s| {
                        if s.keybindings.get(&a2) == Some(&c2) {
                            binding_trust::apply(s, std::slice::from_ref(&rec));
                        }
                    },
                    cx,
                );
                this.flush(cx);
            },
        );
    }

    // ------------------------------------------------------------- writing

    /// Apply to the local copy now and to the store after a short pause (a burst of typing
    /// becomes one write; a newer value for the same key replaces the older one).
    fn queue(
        &mut self,
        key: &'static str,
        f: impl Fn(&mut AppSettings) + Send + Sync + 'static,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            key,
            crate::ai_panel::AI_PROVIDER_KEY
                | crate::ai_panel::AI_ENDPOINT_KEY
                | crate::ai_panel::AI_KEY_SOURCE_KEY
        ) {
            self.reset_ai_model_discovery();
        }
        let w: Write = Arc::new(f);
        w(&mut self.s);
        self.pending.insert(key, w);
        self.flush_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update(cx, |d, cx| d.flush(cx));
        }));
        cx.notify();
    }

    /// A row that is one check box (see [`bool_box`]).
    #[allow(clippy::too_many_arguments)]
    fn bool_row(
        &self,
        key: &'static str,
        id: &'static str,
        label: impl Into<SharedString>,
        read: fn(&AppSettings) -> bool,
        set: impl Fn(&mut AppSettings, bool) + Send + Sync + Copy + 'static,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let b = bool_box(key, id, label, read, set, &self.s, p, cx);
        self.check_row(key, b, p, cx)
    }

    /// A row that is one `extra` flag check box (see [`flag_box`]).
    #[allow(clippy::too_many_arguments)]
    fn flag_row(
        &self,
        key: &'static str,
        id: &'static str,
        label: impl Into<SharedString>,
        read: fn(&AppSettings) -> bool,
        default: bool,
        enabled: bool,
        mode: WriteMode,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let flag = flag_box(key, id, label, read, default, enabled, mode, &self.s, p, cx);
        self.check_row(key, flag, p, cx)
    }

    fn flush(&mut self, cx: &mut Context<Self>) {
        self.flush_task = None;
        if self.pending.is_empty() {
            return;
        }
        let writes: Vec<Write> = self.pending.drain().map(|(_, w)| w).collect();
        self.write_all(writes, cx);
    }

    /// One store call that applies `writes` in order.
    pub(super) fn write_all(&mut self, writes: Vec<Write>, cx: &mut Context<Self>) -> u64 {
        let seq = self.writes.begin();
        self.resync_gen += 1;
        with_store(
            cx,
            move |svc| {
                let store = svc.store();
                match store.update_settings(|s| writes.iter().for_each(|w| w(s))) {
                    Ok(_) => Ok(store.settings().ok()),
                    Err(e) => Err(Box::new((e, store.settings().ok()))),
                }
            },
            move |this, r, cx| {
                let (failed, snap) = match r {
                    Some(Ok(saved)) => {
                        this.json.commit_pending_baseline(seq);
                        (false, saved)
                    }
                    Some(Err(err)) => {
                        this.json.drop_pending_baseline(seq);
                        let (e, current) = *err;
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Error,
                            format!(
                                "Could not save settings: {}",
                                crate::app::describe_store_error(&e)
                            ),
                        ));
                        (true, current)
                    }
                    None => {
                        this.json.drop_pending_baseline(seq);
                        (false, None)
                    }
                };
                this.finish_tracked_write(seq, failed, snap, cx);
            },
        );
        seq
    }

    fn finish_tracked_write(
        &mut self,
        seq: u64,
        failed: bool,
        snap: Option<AppSettings>,
        cx: &mut Context<Self>,
    ) {
        match self
            .writes
            .finish(seq, failed, snap, !self.pending.is_empty())
        {
            WriteFinish::Busy => {}
            WriteFinish::Settle(Some(saved)) => {
                if !self
                    .pending
                    .contains_key(nekoterm_store::env_label::SETTING_KEY)
                {
                    self.env_settle_after_write(&saved, cx);
                }
                if std::mem::take(&mut self.secrets_stale) {
                    self.secrets_changed(cx);
                }
                // What other windows or a sync pull changed while this write ran.
                if std::mem::take(&mut self.resync_deferred) || self.env_resync_deferred {
                    // Something else changed while this ran: the newest stored settings are the
                    // answer, not this write's own snapshot. Wait for the resync read to apply
                    // before settling any queued JSON open so it never exports stale `self.s`.
                    self.json_settle_after_resync = true;
                    self.resync_from_store(cx);
                } else {
                    self.json_settle_after_resync = false;
                    self.apply_resync(&saved, cx);
                    self.settle_json_open(true, cx);
                }
            }
            WriteFinish::Settle(None) => {
                self.json_settle_after_resync = false;
                if std::mem::take(&mut self.resync_deferred) || self.env_resync_deferred {
                    self.resync_from_store(cx);
                }
                self.settle_json_open(false, cx);
            }
            WriteFinish::Reconcile(current) => {
                let persisted = current.unwrap_or_else(|| (*crate::app::settings(cx)).clone());
                // Everything is taken from what is stored: nothing is left to look at again.
                self.resync_deferred = false;
                self.env_resync_deferred = false;
                self.json_settle_after_resync = false;
                self.reconcile_from_persisted(persisted, cx);
            }
        }
    }

    fn settle_json_open(&mut self, persisted: bool, cx: &mut Context<Self>) {
        #[cfg(test)]
        if let Some(hook) = &self.test_json_settle {
            hook.borrow_mut().push((persisted, self.s.clone()));
        }
        self.json_on_writes_settled(persisted, cx);
    }

    fn reconcile_from_persisted(&mut self, persisted: AppSettings, cx: &mut Context<Self>) {
        self.theme_apply_checks.next();
        if !self
            .pending
            .contains_key(nekoterm_store::env_label::SETTING_KEY)
        {
            self.env_settle_after_write(&persisted, cx);
        }
        self.s = persisted;
        self.json.abort_pending_on_reconcile(&self.s);
        self.keymap = Keymap::from_overrides(&self.s.keybindings);
        self.keymap_gen = self.keymap_gen.wrapping_add(1);
        self.kb_base = self.s.keybindings.clone();
        self.key_edit = KeyEdit::Idle;
        self.key_msg = None;
        let all_keys: Vec<&str> = nekoterm_store::settings_registry::all()
            .iter()
            .map(|i| i.key)
            .collect();
        self.sync_widgets(&all_keys, cx);
    }

    pub(super) fn clear_key_edit(&mut self) {
        if self.key_edit != KeyEdit::Idle {
            self.key_edit = KeyEdit::Idle;
            self.key_msg = None;
        }
    }

    /// Forget a host key that was allowed trusted X11 forwarding. Written at once (not with the
    /// delayed settings writes) so a connection that asks right after is asked, not waved through.
    fn revoke_x11_host(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        crate::x11::revoke(&mut self.s, &fingerprint);
        // The root applies it to its own copy at once and writes the store (and says so when the
        // write fails): the list that decides for the next connection is the root's.
        cx.emit(AppRequest::RevokeX11Host(fingerprint));
        cx.notify();
    }

    /// Forget one pinned RDP certificate: the exact record the row showed, removed in the store's
    /// own write (guarded against a damaged row), then the list is read again. A record that is
    /// already gone (another window forgot or replaced it) is not touched.
    fn forget_rdp_pin(&mut self, item: serde_json::Value, cx: &mut Context<Self>) {
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        match crate::rdp_pins::forget_in_store(svc.store(), &item) {
            Ok(true) => {}
            Ok(false) => self.toast(ToastLevel::Info, "That entry was already gone.", cx),
            Err(e) => self.toast(
                ToastLevel::Error,
                format!("Could not forget the pinned certificate: {e}"),
                cx,
            ),
        }
        if let Ok(now) = svc.store().settings() {
            match now.extra.get(crate::rdp_pins::SETTING_KEY) {
                Some(v) => {
                    self.s
                        .extra
                        .insert(crate::rdp_pins::SETTING_KEY.into(), v.clone());
                }
                None => {
                    self.s.extra.remove(crate::rdp_pins::SETTING_KEY);
                }
            }
        }
        cx.notify();
    }

    fn revoke_agent_fwd_host(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        crate::agent_fwd::revoke(&mut self.s, &fingerprint);
        cx.emit(AppRequest::RevokeAgentFwdHost(fingerprint));
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn render_trusted_host_list(
        &self,
        records: &[String],
        parse: for<'a> fn(&crate::binding_trust::TrustKey, &'a str) -> Option<(&'a str, &'a str)>,
        trust_key: &crate::binding_trust::TrustKey,
        empty_msg: &'static str,
        id_prefix: &'static str,
        on_revoke: fn(&mut Self, String, &mut Context<Self>),
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut list = div().flex().flex_col().gap(px(4.0));
        if records.is_empty() {
            list = list.child(message(empty_msg, p.text_dim));
        }
        for (i, r) in records.iter().enumerate() {
            let Some((fp, label)) = parse(trust_key, r) else {
                continue;
            };
            let fp = fp.to_string();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_color(hsla(p.text))
                            .child(format!(
                                "{}  ({})",
                                display_text(label, 80),
                                display_text(&fp, 80)
                            )),
                    )
                    .child(button(
                        gpui::ElementId::Name(format!("{id_prefix}-{i}").into()),
                        "Remove",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| on_revoke(this, fp.clone(), cx)),
                    )),
            );
        }
        list
    }

    pub(crate) fn close_from_backdrop(&mut self, cx: &mut Context<Self>) {
        if matches!(self.key_edit, KeyEdit::Capturing(_)) {
            self.key_edit = KeyEdit::Idle;
            self.key_msg = None;
            cx.notify();
            return;
        }
        if self.quick.editing.is_some()
            || self.pf.editing.is_some()
            || self.te.draft.as_ref().is_some_and(|d| d.is_dirty())
            || self.theme_op.is_running()
        {
            return;
        }
        self.close(cx);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.pf_flush(cx);
        self.flush(cx);
        // A theme that was only previewed goes back to the saved one (the root also clears it
        // when the last dialog goes, for every other way of closing).
        cx.emit(AppRequest::ThemePreview(None));
        cx.emit(AppRequest::CloseDialog);
    }

    fn toast(&self, level: ToastLevel, text: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(AppRequest::Toast(level, text.into()));
    }

    /// Live warning for the current text in the font field (always derived from the field so it
    /// can never go stale across typing, combo picks, resets, or resyncs).
    pub(super) fn font_warn(&self, cx: &App) -> Option<String> {
        let name = self.font.read(cx).field().read(cx).text();
        font_warning(name, &self.fonts)
    }

    /// Apply the family typed in the font field (left unfinished by Enter or a pick).
    /// Restores the field from `self.s.font_family` when cleared empty (or unchanged after trim)
    /// so an invalid empty edit never leaves a stale warning or drops a held resync.
    pub(super) fn commit_font_text(&mut self, cx: &mut Context<Self>) {
        let raw = self.font.read(cx).field().read(cx).text().to_string();
        let name = raw.trim().to_string();
        if name.is_empty() {
            self.sync_widgets(&["font_family"], cx);
            cx.notify();
        } else if name != self.s.font_family {
            self.set_font(name, cx);
            cx.notify();
        } else if raw != name {
            self.sync_widgets(&["font_family"], cx);
            cx.notify();
        }
    }

    /// Apply a mouse preset by queueing `copy_on_select` and `ui.right_click` separately so they
    /// flush in one transaction while still composing cleanly with individual overrides.
    pub(super) fn apply_mouse_preset(&mut self, preset: MousePreset, cx: &mut Context<Self>) {
        let Some((copy_on_select, right_click)) = preset.pair() else {
            return;
        };
        self.queue(
            "copy_on_select",
            move |s| s.copy_on_select = copy_on_select,
            cx,
        );
        self.queue(
            crate::term_menu::KEY,
            move |s| {
                if right_click == crate::term_menu::RightClick::Menu {
                    s.extra.remove(crate::term_menu::KEY);
                } else {
                    s.extra.insert(
                        crate::term_menu::KEY.to_string(),
                        crate::term_menu::serialize(right_click).into(),
                    );
                }
            },
            cx,
        );
    }

    fn set_font(&mut self, name: String, cx: &mut Context<Self>) {
        self.queue("font_family", move |s| s.font_family = name.clone(), cx);
        self.flush(cx);
    }

    /// The theme the sample in Appearance is drawn in: one only being tried (or edited) there; on
    /// every other page `leave_section` has put the saved one back, so it is the saved theme.
    fn sample_theme(&self, cx: &App) -> Theme {
        let themes = crate::app::themes(cx);
        preview::resolve_preview_theme(&themes, self.pick.chosen(), self.te.draft.as_ref())
    }

    /// Choose a theme on the Appearance page: the active terminal previews it (the window chrome
    /// keeps the saved theme), nothing is saved until Apply.
    fn preview_theme(&mut self, id: String, cx: &mut Context<Self>) {
        self.theme_apply_checks.next();
        let target = self.pick.choose(&id, &self.s.theme_id);
        cx.emit(AppRequest::ThemePreview(target));
        cx.notify();
    }

    /// Save the chosen theme (the preview stays until the saved setting arrives, so nothing
    /// flickers). A save that fails puts the old theme back, in the dialog and on the terminal,
    /// and says so.
    fn apply_theme(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.pick.apply(&self.s.theme_id) else {
            return;
        };
        let previous = self.s.theme_id.clone();
        // Earlier typed values go first, so the order of the writes is the order of the edits.
        self.flush(cx);
        self.s.theme_id = id.clone();
        let seq = self.writes.begin();
        self.resync_gen += 1;
        let theme_tok = self.theme_apply_checks.next();
        let id2 = id.clone();
        with_store(
            cx,
            move |svc| {
                let store = svc.store();
                match store.update_settings(|s| s.theme_id = id2.clone()) {
                    Ok(_) => Ok(store.settings().ok()),
                    Err(e) => Err(Box::new((
                        crate::app::describe_store_error(&e),
                        store.settings().ok(),
                    ))),
                }
            },
            move |this, r, cx| {
                let (failed, snap) = match r {
                    Some(Ok(saved)) => (false, saved),
                    Some(Err(err)) => {
                        let (e, current) = *err;
                        if this.theme_apply_checks.is_current(theme_tok) {
                            this.s.theme_id = previous.clone();
                            this.pick.rollback(&previous);
                            cx.emit(AppRequest::ThemePreview(None));
                        }
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not save the theme: {e}"),
                            cx,
                        );
                        cx.notify();
                        (true, current)
                    }
                    None => (false, None),
                };
                this.finish_tracked_write(seq, failed, snap, cx);
            },
        );
        cx.emit(AppRequest::ThemePreview(Some(id)));
        if let Some(name) = cx
            .try_global::<crate::app::TabThemeOverride>()
            .and_then(|g| g.0.clone())
        {
            self.toast(
                ToastLevel::Info,
                format!(
                    "Saved. This tab keeps its own theme ({name}); other tabs use the new one."
                ),
                cx,
            );
        }
    }

    /// Drop a chosen but unapplied theme and its preview (leaving the page, closing Settings).
    fn revert_theme_pick(&mut self, cx: &mut Context<Self>) {
        if self.pick.revert(&self.s.theme_id) {
            self.theme_apply_checks.next();
            cx.emit(AppRequest::ThemePreview(None));
            cx.notify();
        }
    }

    /// Discard per-section transient edits (key capture, theme preview, unsaved theme draft)
    /// when leaving the active page.
    /// Open on the page already shown with the row `key` in view: scrolled to, highlighted, and
    /// its Advanced fold open (`DialogKind::SettingsAt`).
    pub(crate) fn open_at_row(&mut self, key: &'static str, cx: &mut Context<Self>) {
        self.show_row(self.section, key, cx);
    }

    fn leave_section(&mut self, cx: &mut Context<Self>) {
        self.bg.forget_shown();
        self.folds.clear();
        self.folds_gen = self.folds_gen.wrapping_add(1);
        self.clear_key_edit();
        self.pf_cancel_edit(cx);
        self.quick_cancel_edit(cx);
        self.revert_theme_pick(cx);
        self.te.clear_draft();
        self.te_push(cx);
    }

    /// Show another page. A theme that was only previewed or edited without saving does not come along.
    fn go_to(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if section != self.section {
            self.leave_section(cx);
            if section == SettingsSection::Secrets {
                self.keychain_result_old = true;
                // Passwords can have been saved, deleted or moved since the last look.
                self.load_secrets_where(false, cx);
            }
        }
        self.section = section;
    }

    // --------------------------------------------------------------- themes

    fn theme_by_id(&self, id: &str, cx: &App) -> Option<Theme> {
        crate::app::themes(cx).iter().find(|t| t.id == id).cloned()
    }

    fn import_from(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        if path.as_os_str().is_empty() {
            self.themes_msg = Some((false, "Enter the path of a theme file.".into()));
            cx.notify();
            return;
        }
        with_store(
            cx,
            move |svc| {
                let themes = import_themes_file(&path)?;
                svc.store()
                    .create_themes(themes)
                    .map_err(|e| crate::app::describe_store_error(&e))
            },
            |this, r, cx| match r {
                Some(Ok(themes)) if !themes.is_empty() => {
                    let first = &themes[0];
                    let shown = crate::ui::display::display_text(&first.name, 80);
                    let (msg, toast) = if themes.len() == 1 {
                        (
                            format!("Imported \"{shown}\"."),
                            format!("Theme \"{shown}\" imported"),
                        )
                    } else {
                        (
                            format!("Imported {} themes (showing \"{shown}\").", themes.len()),
                            format!("Imported {} themes", themes.len()),
                        )
                    };
                    this.themes_msg = Some((true, msg));
                    this.preview_theme(first.id.clone(), cx);
                    cx.emit(AppRequest::ThemesChanged);
                    this.toast(ToastLevel::Success, toast, cx);
                    cx.notify();
                }
                Some(Ok(_)) => {
                    this.themes_msg = Some((false, "No themes were found in that file.".into()));
                    cx.notify();
                }
                Some(Err(e)) => {
                    this.themes_msg = Some((false, e));
                    cx.notify();
                }
                None => {}
            },
        );
    }

    fn browse_import(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import theme".into()),
        });
        cx.spawn(async move |this, cx| {
            let msg = match rx.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(p) = paths.into_iter().next() {
                        let _ = this.update(cx, |d, cx| {
                            let s = p.to_string_lossy().to_string();
                            d.import_path.update(cx, |f, cx| f.set_text(&s, cx));
                            d.import_from(p, cx);
                        });
                    }
                    return;
                }
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    format!("The system file picker is not available ({e}). Type the path instead.")
                }
                Err(_) => "The file picker closed unexpectedly. Type the path instead.".to_string(),
            };
            let _ = this.update(cx, |d, cx| {
                d.themes_msg = Some((false, msg));
                cx.notify();
            });
        })
        .detach();
    }

    fn browse_export(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.theme_by_id(self.pick.chosen(), cx) else {
            return;
        };
        let text = t.to_text();
        let cur = self.export_path.read(cx).text().trim().to_string();
        let dir = Path::new(&cur)
            .parent()
            .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(nekoterm_store::default_export_dir);
        let suggested = theme_export_suggested_name(&t.name);
        let rx = cx.prompt_for_new_path(&dir, Some(&suggested));
        self.spawn_browse_export(rx, text, cx);
    }

    fn spawn_browse_export(
        &mut self,
        rx: futures::channel::oneshot::Receiver<gpui::Result<Option<std::path::PathBuf>>>,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let msg = match rx.await {
                Ok(Ok(Some(p))) => {
                    let _ = this.update(cx, |d, cx| {
                        let s = p.to_string_lossy().to_string();
                        d.export_path.update(cx, |f, cx| f.set_text(&s, cx));
                        d.export_theme_text(s.trim().to_string(), text, cx);
                    });
                    return;
                }
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    format!("The system file picker is not available ({e}). Type the path instead.")
                }
                Err(_) => "The file picker closed unexpectedly. Type the path instead.".to_string(),
            };
            let _ = this.update(cx, |d, cx| {
                d.themes_msg = Some((false, msg));
                cx.notify();
            });
        })
        .detach();
    }

    fn export_selected(&mut self, cx: &mut Context<Self>) {
        let path = self.export_path.read(cx).text().trim().to_string();
        let Some(t) = self.theme_by_id(self.pick.chosen(), cx) else {
            return;
        };
        self.export_theme_text(path, t.to_text(), cx);
    }

    fn export_theme_text(&mut self, path: String, text: String, cx: &mut Context<Self>) {
        if path.is_empty() {
            self.themes_msg = Some((false, "Enter a file path to write the theme to.".into()));
            cx.notify();
            return;
        }
        let p2 = path.clone();
        crate::app::bg(
            cx,
            move || std::fs::write(&p2, text).map_err(|e| format!("cannot write {p2}: {e}")),
            move |this, r, cx| {
                this.themes_msg = Some(match r {
                    Ok(()) => (true, format!("Wrote {path}")),
                    Err(e) => (false, e),
                });
                cx.notify();
            },
        );
    }

    /// Show another page. A different page starts at the top instead of keeping the previous
    /// page's scroll offset.
    fn switch_section(&mut self, sec: SettingsSection, cx: &mut Context<Self>) {
        self.bg.forget_shown();
        if sec != self.section {
            // Look at the pack folder again when a page that shows it is entered.
            self.bg.pack.probed = false;
        }
        self.font.update(cx, |c, cx| c.close(cx));
        if sec != self.section {
            self.leave_section(cx);
            if sec == SettingsSection::Secrets {
                self.keychain_result_old = true;
                self.load_secrets_where(false, cx);
            }
        }
        if scroll_resets(self.section, sec) {
            self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        }
        self.section = sec;
        self.focus_theme.clear();
        self.clear_search(cx);
    }

    fn duplicate_selected(&mut self, cx: &mut Context<Self>) {
        if self.theme_op.is_running() {
            return;
        }
        let Some(t) = self.theme_by_id(self.pick.chosen(), cx) else {
            return;
        };
        let me = cx.entity();
        let id = t.id.clone();
        cx.emit(AppRequest::Open(DialogKind::Prompt(PromptSpec {
            title: "Duplicate theme".into(),
            label: "Name of the copy".into(),
            initial: format!("{} copy", t.name),
            allow_empty: false,
            shown: None,
            confirm_label: "Duplicate".into(),
            then: std::rc::Rc::new(move |name, _w, cx| {
                let id = id.clone();
                me.update(cx, |d, cx| {
                    if !d.theme_op.begin() {
                        return;
                    }
                    with_store(
                        cx,
                        move |svc| {
                            svc.store()
                                .duplicate_theme(&id, &name)
                                .map_err(|e| crate::app::describe_store_error(&e))
                        },
                        |this, r, cx| {
                            this.theme_op_done(
                                r.map(|r| r.map(|t| t.id)),
                                "Theme duplicated.",
                                true,
                                cx,
                            )
                        },
                    );
                });
            }),
        })));
    }

    fn rename_selected(&mut self, cx: &mut Context<Self>) {
        if self.theme_op.is_running() {
            return;
        }
        let Some(t) = self.theme_by_id(self.pick.chosen(), cx) else {
            return;
        };
        if t.is_builtin() {
            return;
        }
        let me = cx.entity();
        let id = t.id.clone();
        cx.emit(AppRequest::Open(DialogKind::Prompt(PromptSpec {
            title: "Rename theme".into(),
            label: "New name".into(),
            initial: t.name.clone(),
            allow_empty: false,
            shown: None,
            confirm_label: "Rename".into(),
            then: std::rc::Rc::new(move |name, _w, cx| {
                let id = id.clone();
                me.update(cx, |d, cx| {
                    if !d.theme_op.begin() {
                        return;
                    }
                    with_store(
                        cx,
                        move |svc| {
                            let store = svc.store();
                            let mut fresh = store
                                .get_theme(&id)
                                .map_err(|e| crate::app::describe_store_error(&e))?;
                            fresh.name = name;
                            store
                                .update_theme(&fresh)
                                .map(|_| fresh.id.clone())
                                .map_err(|e| crate::app::describe_store_error(&e))
                        },
                        |this, r, cx| this.theme_op_done(r, "Theme renamed.", false, cx),
                    );
                });
            }),
        })));
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        if self.theme_op.is_running() {
            return;
        }
        let Some(t) = self.theme_by_id(self.pick.chosen(), cx) else {
            return;
        };
        if t.is_builtin() {
            return;
        }
        let me = cx.entity();
        let id = t.id.clone();
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Delete theme".into(),
            message: format!(
                "Delete the theme \"{}\"? Bookmarks that use it fall back to the default theme.",
                t.name
            ),
            confirm_label: "Delete".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_w, cx| {
                let id = id.clone();
                me.update(cx, |d, cx| {
                    if !d.theme_op.begin() {
                        return;
                    }
                    let deleted_id = id.clone();
                    with_store(
                        cx,
                        move |svc| {
                            svc.store()
                                .delete_theme(&id)
                                .map(|_| String::new())
                                .map_err(|e| crate::app::describe_store_error(&e))
                        },
                        move |this, r, cx| {
                            if matches!(r, Some(Ok(_))) {
                                this.on_theme_deleted(&deleted_id, cx);
                            }
                            this.theme_op_done(r, "Theme deleted.", false, cx)
                        },
                    );
                });
            }),
        })));
    }

    fn on_theme_deleted(&mut self, deleted_id: &str, cx: &mut Context<Self>) {
        if self.s.theme_id == deleted_id {
            let deleted_for_store = deleted_id.to_string();
            self.queue(
                "theme_id",
                move |s| {
                    if s.theme_id == deleted_for_store {
                        s.theme_id = nekoterm_store::theme::DEFAULT_DARK_ID.to_string();
                    }
                },
                cx,
            );
            self.flush(cx);
        }
        self.preview_theme(nekoterm_store::theme::DEFAULT_DARK_ID.to_string(), cx);
    }

    fn theme_op_done(
        &mut self,
        r: Option<Result<String, String>>,
        ok: &str,
        focus_new: bool,
        cx: &mut Context<Self>,
    ) {
        self.theme_op.finish();
        // A wish from an earlier duplicate must not move the keyboard after a rename or delete.
        self.focus_theme.clear();
        match r {
            Some(Ok(id)) => {
                if !id.is_empty() {
                    if focus_new {
                        // The dialog that asked for the name gave the keyboard back to the
                        // Duplicate button; a second Enter there would copy the copy.
                        self.focus_theme.set(id.clone());
                    }
                    self.preview_theme(id, cx);
                }
                self.themes_msg = Some((true, ok.to_string()));
                cx.emit(AppRequest::ThemesChanged);
                self.toast(ToastLevel::Success, ok, cx);
            }
            Some(Err(e)) => self.themes_msg = Some((false, e)),
            None => {}
        }
        cx.notify();
    }

    // ----------------------------------------------------------- keybindings

    /// Save the keymap. `bound`: a binding the user has just made here, which counts as
    /// confirmed (an action that asks before its first run from an imported binding does not
    /// ask about this one).
    fn persist_keymap(&mut self, bound: Option<(&Action, &str)>, cx: &mut Context<Self>) {
        self.keymap_gen = self.keymap_gen.wrapping_add(1);
        let o = self.keymap.overrides();
        let base = std::mem::replace(&mut self.kb_base, o.clone());
        let mut add: Vec<String> = Vec::new();
        if let Some((a, c)) = bound.filter(|(a, _)| a.is_external())
            && let Some(c) = Chord::parse(c)
        {
            match self.fingerprint_of(a, cx) {
                Some(fp) => add.push(binding_trust::record(&c, a, &fp)),
                None => self.record_when_known(c, a.clone(), cx),
            }
        }
        self.queue(
            "keybindings",
            move |s| {
                s.keybindings = merge_keybindings(&base, &o, &s.keybindings);
                binding_trust::apply(s, &add);
            },
            cx,
        );
        self.flush(cx);
    }

    fn capture_key(&mut self, action: Action, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        match chord_from_keystroke(&ev.keystroke.key, m.control, m.alt, m.shift, m.platform) {
            Capture::Ignore => {}
            Capture::Cancel => {
                self.key_edit = KeyEdit::Idle;
                self.key_msg = None;
            }
            Capture::Unbind => {
                self.key_edit = KeyEdit::Idle;
                let title = self.action_title(&action);
                match self.keymap.unbind(&action) {
                    Ok(()) => {
                        self.key_msg = Some(format!("\"{title}\" is now unbound."));
                        self.persist_keymap(None, cx);
                    }
                    Err(e) => self.key_msg = Some(e.to_string()),
                }
            }
            Capture::Chord(c) => {
                let s = c.to_string_canonical();
                let title = self.action_title(&action);
                match self.keymap.rebind(&action, &s) {
                    Ok(_) => {
                        self.key_edit = KeyEdit::Idle;
                        self.key_msg = Some(format!("\"{title}\" is now {}.", c.pretty()));
                        self.persist_keymap(Some((&action, &s)), cx);
                    }
                    Err(BindError::TerminalNeeds(why)) => {
                        // Valid, but a program in the terminal wants this key: ask first.
                        self.key_msg = Some(format!(
                            "{} may break programs in the terminal: {why}.",
                            c.pretty()
                        ));
                        self.key_edit = KeyEdit::WarnTerminal { action, chord: s };
                    }
                    Err(BindError::Conflict(other)) => {
                        self.key_msg = Some(format!(
                            "{} is already used by \"{}\"",
                            c.pretty(),
                            self.action_title(&other)
                        ));
                        self.key_edit = KeyEdit::Conflict(PendingConflict {
                            action,
                            chord: s,
                            other,
                        });
                    }
                    Err(e) => self.key_msg = Some(format!("{}: {e}", c.pretty())),
                }
            }
        }
        self.show_key_message(cx);
    }

    /// The key message sits at the top of the list: scroll there so it cannot go unseen.
    fn show_key_message(&mut self, cx: &mut Context<Self>) {
        if self.key_msg.is_some() {
            self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        }
        cx.notify();
    }

    /// The user accepted the warning about a chord terminal programs use.
    fn bind_anyway(&mut self, cx: &mut Context<Self>) {
        if let KeyEdit::WarnTerminal { action, chord } = std::mem::take(&mut self.key_edit) {
            let title = self.action_title(&action);
            match self.keymap.rebind_confirmed(&action, &chord) {
                Ok(_) => {
                    self.key_msg = Some(format!(
                        "\"{title}\" is now {}.",
                        Chord::parse(&chord).map_or(chord.clone(), |c| c.pretty())
                    ));
                    self.persist_keymap(Some((&action, &chord)), cx);
                }
                Err(BindError::Conflict(other)) => {
                    let pretty = Chord::parse(&chord).map_or_else(|| chord.clone(), |c| c.pretty());
                    self.key_msg = Some(format!(
                        "{pretty} is already used by \"{}\"",
                        self.action_title(&other)
                    ));
                    self.key_edit = KeyEdit::Conflict(PendingConflict {
                        action,
                        chord,
                        other,
                    });
                }
                Err(e) => self.key_msg = Some(e.to_string()),
            }
        }
        cx.notify();
    }

    fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        self.clear_key_edit();
        self.kb_filter.update(cx, |f, cx| f.clear(cx));
        self.keymap.reset_all();
        self.keymap_gen = self.keymap_gen.wrapping_add(1);
        self.kb_base.clear();
        self.key_msg = Some("All shortcuts were reset to their defaults.".into());
        self.queue("keybindings", clear_all_keybindings, cx);
        self.flush(cx);
        self.show_key_message(cx);
    }

    fn ask_reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        if matches!(self.key_edit, KeyEdit::Capturing(_)) {
            self.key_edit = KeyEdit::Idle;
            cx.notify();
        }
        let me = cx.entity();
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Reset all shortcuts?".into(),
            message: "Reset all keyboard shortcuts to their defaults? Custom shortcuts and unbound actions will be lost.".into(),
            confirm_label: "Reset all".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_w, cx| {
                me.update(cx, |d, cx| d.reset_all_keybindings(cx));
            }),
        })));
    }

    fn replace_conflict(&mut self, cx: &mut Context<Self>) {
        if let KeyEdit::Conflict(c) = std::mem::take(&mut self.key_edit) {
            let mut staged = self.keymap.clone();
            if let Err(e) = staged.unbind(&c.other) {
                // The other action must keep its shortcut (settings, palette): keep the old binding.
                self.key_msg = Some(e.to_string());
                cx.notify();
                return;
            }
            let action_title = self.action_title(&c.action);
            let mut unbound_actions = std::collections::HashSet::from([c.other.clone()]);
            let mut unbound_titles = vec![self.action_title(&c.other)];
            loop {
                match staged.rebind_confirmed(&c.action, &c.chord) {
                    Ok(_) => {
                        self.keymap = staged;
                        let unbound_msg = unbound_titles
                            .into_iter()
                            .map(|t| format!("\"{t}\""))
                            .collect::<Vec<_>>()
                            .join(", ");
                        self.key_msg = Some(format!(
                            "\"{action_title}\" now uses it; {unbound_msg} is unbound."
                        ));
                        self.persist_keymap(Some((&c.action, &c.chord)), cx);
                        break;
                    }
                    Err(BindError::Conflict(next_other)) => {
                        if !unbound_actions.insert(next_other.clone()) {
                            self.key_msg = Some(BindError::Conflict(next_other).to_string());
                            break;
                        }
                        if let Err(e) = staged.unbind(&next_other) {
                            self.key_msg = Some(e.to_string());
                            break;
                        }
                        unbound_titles.push(self.action_title(&next_other));
                    }
                    Err(e) => {
                        self.key_msg = Some(e.to_string());
                        break;
                    }
                }
            }
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- render

    fn push_palettes(&mut self, p: Palette, cx: &mut Context<Self>) {
        let field = self.font.read(cx).field().clone();
        field.update(cx, |f, _| f.set_palette(p));
        self.font.update(cx, |c, _| c.set_palette(p));
        for n in [
            &self.size,
            &self.scrollback,
            &self.hist_conn,
            &self.hist_quick,
            &self.auto_lock,
            &self.ssh_connect_timeout,
            &self.ssh_keepalive,
            &self.visor_height,
        ] {
            n.update(cx, |n, cx| n.set_palette(p, cx));
        }
        for f in [
            &self.import_path,
            &self.export_path,
            &self.sync_path,
            &self.ai_endpoint,
            &self.ai_model,
            &self.ai_key_input,
            &self.bg.path,
            &self.search,
            &self.kb_filter,
        ] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        self.log_ui.push_palette(p, cx);
        self.quick.push_palette(p, cx);
        self.pf.push_palette(p, cx);
        self.te.push_palette(p, cx);
        self.env.push_palette(p, cx);
        for sel in [
            &self.shell_select,
            &self.aws_profile_select,
            &self.aws_region_select,
        ] {
            sel.update(cx, |s, _| s.set_palette(p));
        }
        self.locale_select.update(cx, |s, _| s.set_palette(p));
    }

    /// The Updates row with the update mark, the time of the last check and "Check now".
    fn update_status_row(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let Some(ctl) = self.update.clone() else {
            return div();
        };
        let (mark, checking, last, enabled) = {
            let c = ctl.read(cx);
            (c.mark(), c.checking(), c.last_check(), c.enabled())
        };
        if !enabled {
            // A build whose version does not parse never checks: say so, offer no button.
            return form_row(
                "Updates",
                Some("Updating is off in this build.".into()),
                div(),
                p,
            );
        }
        let off_reasons = ctl.read(cx).checks_off_reasons(cx);
        let skipped = ctl.read(cx).skipped();
        let mut hint = format!(
            "Last checked: {}.",
            crate::update::mark::last_check_text(crate::update::now_secs(), last)
        );
        if let Some(why) = crate::update::status::checks_text(&off_reasons) {
            hint = format!("{why} {hint}");
        }
        let mut control = div().flex().flex_row().items_center().gap_2();
        if let Some(v) = mark {
            let ctl2 = ctl.clone();
            control = control.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(crate::update::mark::mark_button(
                        "settings-update-mark",
                        v,
                        *p,
                        ctl2,
                    ))
                    .child(
                        div()
                            .text_size(srem(T_SMALL))
                            .text_color(hsla(p.text))
                            .child(crate::update::mark::mark_tooltip(v)),
                    ),
            );
        }
        let ctl_reset = ctl.clone();
        control = control.child(button(
            "update-check-now",
            if checking { "Checking..." } else { "Check now" },
            ButtonKind::Secondary,
            !checking,
            p,
            move |_e, _w, cx| ctl.update(cx, |c, cx| c.manual_check(cx)),
        ));
        let row = form_row("Updates", Some(hint.into()), control, p);
        let Some(skipped_hint) = crate::update::status::skipped_text(skipped) else {
            return row;
        };
        div().flex().flex_col().child(row).child(form_row(
            "Skipped version",
            Some(skipped_hint.into()),
            compact_button(
                "update-reset-skipped",
                "Reset",
                ButtonKind::Secondary,
                true,
                p,
                move |_e, _w, cx| ctl_reset.update(cx, |c, cx| c.reset_skipped(cx)),
            ),
            p,
        ))
    }

    fn set_toolbar_position(
        &mut self,
        position: nekoterm_store::toolbar::ToolbarPosition,
        cx: &mut Context<Self>,
    ) {
        self.queue(
            "toolbar.position",
            move |s| {
                let mut c = nekoterm_store::toolbar::load_from_settings(s);
                c.position = position;
                nekoterm_store::toolbar::save_to_settings(s, &c);
            },
            cx,
        );
    }

    fn set_toolbar_label_mode(
        &mut self,
        label_mode: nekoterm_store::toolbar::ToolbarLabelMode,
        cx: &mut Context<Self>,
    ) {
        self.queue(
            "toolbar.label_mode",
            move |s| {
                let mut c = nekoterm_store::toolbar::load_from_settings(s);
                c.label_mode = label_mode;
                nekoterm_store::toolbar::save_to_settings(s, &c);
            },
            cx,
        );
    }

    fn toolbar_row(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        use nekoterm_store::toolbar::{
            SETTING_KEY, ToolbarLabelMode, ToolbarPosition, load_from_settings,
        };
        let cfg = load_from_settings(&self.s);
        let pos_segs = vec![
            segment(
                "tb-pos-hidden",
                "Hidden",
                cfg.position == ToolbarPosition::Hidden,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.set_toolbar_position(ToolbarPosition::Hidden, cx);
                }),
            ),
            segment(
                "tb-pos-top",
                "Top",
                cfg.position == ToolbarPosition::Top,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.set_toolbar_position(ToolbarPosition::Top, cx);
                }),
            ),
        ];
        let label_segs = vec![
            segment(
                "tb-lbl-icons",
                "Icons",
                cfg.label_mode == ToolbarLabelMode::Icons,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.set_toolbar_label_mode(ToolbarLabelMode::Icons, cx);
                }),
            ),
            segment(
                "tb-lbl-both",
                "Icons + labels",
                cfg.label_mode == ToolbarLabelMode::IconsAndLabels,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.set_toolbar_label_mode(ToolbarLabelMode::IconsAndLabels, cx);
                }),
            ),
            segment(
                "tb-lbl-labels",
                "Labels",
                cfg.label_mode == ToolbarLabelMode::Labels,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.set_toolbar_label_mode(ToolbarLabelMode::Labels, cx);
                }),
            ),
        ];
        let control = div()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .child(segmented("toolbar-position", p, pos_segs))
            .child(segmented("toolbar-labels", p, label_segs))
            .child(button(
                "toolbar-customize",
                "Customize top toolbar...",
                ButtonKind::Secondary,
                true,
                p,
                cx.listener(|this, _e, _w, cx| {
                    let cfg = load_from_settings(&this.s);
                    this.close(cx);
                    cx.emit(AppRequest::CustomizeToolbar(cfg));
                }),
            ));
        self.setting_row_stacked(
            SETTING_KEY,
            form_row_stacked(
                "Top toolbar",
                Some("Quick action buttons, dropdown menus and live status widgets below the tab strip".into()),
                control,
                p,
            ),
            p,
            cx,
        )
    }

    /// The pages that were once the one General page: Window, Connections, Updates and sync, and
    /// AI assistant. They share the controls built at the top.
    fn render_general(
        &mut self,
        section: SettingsSection,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        use crate::i18n::{Msg, from_settings, t};
        let locale = from_settings(&self.s);
        let s = &self.s;
        let uc_segs = choice_segs(
            "update_channel",
            self.s.update_channel,
            &[
                ("uc-follow", "Follow this build", UpdateChannel::Follow),
                ("uc-stable", "Stable", UpdateChannel::Stable),
                ("uc-rc", "Release candidates", UpdateChannel::Rc),
            ],
            |s, v| s.update_channel = v,
            p,
            cx,
        );
        let sr_mode = crate::layouts_ui::StartupRestoreMode::from_settings(s);
        let sr_segs = extra_choice_segs(
            crate::layouts_ui::STARTUP_RESTORE_KEY,
            sr_mode,
            crate::layouts_ui::StartupRestoreMode::Off,
            |v| v.as_str(),
            &[
                (
                    "sr-off",
                    "New shell",
                    crate::layouts_ui::StartupRestoreMode::Off,
                ),
                (
                    "sr-last",
                    "Reopen my tabs",
                    crate::layouts_ui::StartupRestoreMode::LastSession,
                ),
                (
                    "sr-layout",
                    "Saved layout",
                    crate::layouts_ui::StartupRestoreMode::Layout,
                ),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );
        self.startup_layout.update(cx, |sel, _| sel.set_palette(*p));
        let layout_row = (sr_mode == crate::layouts_ui::StartupRestoreMode::Layout).then(|| {
            let chosen = crate::layouts_ui::startup_layout_id(&self.s);
            let known: Option<Vec<&str>> = self
                .startup_layouts
                .as_ref()
                .map(|ls| ls.iter().map(|l| l.id.as_str()).collect());
            let hint = startup_layout_hint(
                known.as_deref(),
                self.startup_layouts_error.as_deref(),
                chosen.as_deref(),
            );
            form_row(
                "Startup layout",
                Some(hint.into()),
                self.startup_layout.clone(),
                p,
            )
        });
        let page = div().flex().flex_col();
        match section {
            SettingsSection::Window => {
                use crate::ui::tabs::{TAB_BAR_POSITION_KEY, TabBarPosition};
                let tab_pos = TabBarPosition::chosen(&self.s);
                let tab_pos_segs = extra_choice_segs(
                    TAB_BAR_POSITION_KEY,
                    tab_pos,
                    TabBarPosition::Top,
                    TabBarPosition::serialize,
                    &[
                        ("tab-pos-top", "Top", TabBarPosition::Top),
                        ("tab-pos-left", "Left", TabBarPosition::Left),
                        ("tab-pos-right", "Right", TabBarPosition::Right),
                    ],
                    WriteMode::Debounced,
                    p,
                    cx,
                );
                let adv: Vec<AnyElement> = vec![
                    self.setting_row_stacked(
                        TAB_BAR_POSITION_KEY,
                        form_row_stacked(
                            "Tab bar position",
                            Some("Show open tabs across the top or in a vertical strip on the left or right.".into()),
                            segmented("tab-bar-position", p, tab_pos_segs),
                            p,
                        ),
                        p,
                        cx,
                    ).into_any_element(),
                    self.flag_row(crate::ui::tab_number::KEY, "tab-numbers", t(locale, Msg::ShowTabNumbers), crate::ui::tab_number::enabled, true, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.flag_row(crate::tab_activity::KEY, "tab-activity", t(locale, Msg::ShowTabActivity), crate::tab_activity::enabled, true, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.setting_row(
                        crate::ui::titlebar::KEY,
                        form_row(
                            "Title bar",
                            Some("Applies to new windows; restart to take effect.".into()),
                            flag_box(crate::ui::titlebar::KEY, "custom-titlebar", "Custom title bar with tabs", crate::ui::titlebar::enabled, true, true, WriteMode::Debounced, &self.s, p, cx),
                            p,
                        ),
                        p,
                        cx,
                    ).into_any_element(),
                    self.flag_row(crate::rail_place::keys::LABELS, "rail-labels", "Show names on the side toolbar", crate::rail_window::labels_in, false, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.flag_row(crate::status_bar::CWD_KEY, "sb-cwd", "Show working directory in status bar", crate::status_bar::cwd_enabled, true, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.flag_row(crate::status_bar::GIT_KEY, "sb-git", "Show Git branch in status bar", crate::status_bar::git_enabled, true, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.flag_row(crate::status_bar::COMMAND_STATUS_KEY, "sb-cmd-status", "Show last command status in status bar", crate::status_bar::command_status_enabled, true, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.flag_row(crate::status_bar::CLOCK_KEY, "sb-clock", "Show clock in status bar", crate::status_bar::clock_enabled, false, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.flag_row(crate::visor::VISOR_ENABLED_KEY, "visor-enabled", "Enable drop-down visor window", crate::visor::enabled, false, true, WriteMode::Debounced, p, cx).into_any_element(),
                    self.setting_row(
                        crate::visor::VISOR_HEIGHT_PCT_KEY,
                        form_row(
                            "Visor height (%)",
                            Some("Screen height share (20\u{2013}90%). Bind an OS shortcut to nekoterm --toggle-visor.".into()),
                            self.visor_height.clone(),
                            p,
                        ),
                        p,
                        cx,
                    ).into_any_element(),
                    self.flag_row(crate::visor::MINIMIZE_TO_TRAY_KEY, "minimize-to-tray", "Minimize to system tray on close", crate::visor::minimize_to_tray, false, true, WriteMode::Debounced, p, cx).into_any_element(),
                ];
                // Start-up first: what happens to my tabs when the program starts is the question
                // people look for on this page (B3-7).
                page
                    .child(search::scoped_title(SettingsSection::Window, "startup", "Startup", p))
                    .child(self.setting_row_stacked(
                        crate::layouts_ui::STARTUP_RESTORE_KEY,
                        form_row_stacked(
                            "When NekoTerm starts",
                            Some("New shell opens one local shell. Reopen my tabs brings back the tabs and splits you had open when you quit (not Private ones); remote tabs wait for you to press Reconnect.".into()),
                            segmented("startup-restore", p, sr_segs),
                            p,
                        ),
                        p,
                        cx,
                    ))
                    .children(layout_row)
                    .child(search::scoped_title(SettingsSection::Window, "window", t(locale, Msg::SecWindow), p))
                    .child(self.setting_row(
                        crate::i18n::SETTING_KEY,
                        form_row(
                            t(locale, Msg::LanguageTitle),
                            Some(t(locale, Msg::LanguageHint).into()),
                            self.locale_select.clone(),
                            p,
                        ),
                        p,
                        cx,
                    ))
                    .child(self.bool_row("confirm_on_close", "confirm-close", t(locale, Msg::ConfirmOnClose), |s| s.confirm_on_close, |s, v| s.confirm_on_close = v, p, cx))
                    .child(self.bool_row(crate::status_bar::KEY, "status-bar", "Show bottom status bar", crate::status_bar::enabled, crate::status_bar::set_enabled, p, cx))
                    .child(self.toolbar_row(p, cx))
                    .child(self.advanced_fold(SettingsSection::Window, adv, p, cx))
            }
            SettingsSection::Connections => {
                let (discovery, discovery_adv) = self.render_host_discovery_section(p, cx);
                let (shield, shield_adv) = self.prod_shield_rows(p, cx);
                let mut adv: Vec<AnyElement> = vec![
                (self.setting_row(
                crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY,
                form_row(
                    "SSH connect timeout",
                    Some("seconds (5\u{2013}120); ssh_config overrides".into()),
                    self.ssh_connect_timeout.clone(),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                (self.setting_row(
                crate::connect::mapping::SSH_KEEPALIVE_KEY,
                form_row(
                    "SSH keepalive interval",
                    Some("seconds (0 = off); bookmark or ssh_config overrides".into()),
                    self.ssh_keepalive.clone(),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                (self.bool_row("ssh.connection_sharing", "ssh-connection-sharing", "Share SSH connections across panes and Files", |s| s.ssh_connection_sharing, |s, v| s.ssh_connection_sharing = v, p, cx)).into_any_element(),
                (self.setting_row(
                "history_max_connections",
                form_row(t(locale, Msg::ConnectionsKept), None, self.hist_conn.clone(), p),
                p,
                cx,
            )).into_any_element(),
                (self.setting_row(
                "history_max_quick_connect",
                form_row(
                    t(locale, Msg::QuickConnectKept),
                    None,
                    self.hist_quick.clone(),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                ];
                adv.extend(discovery);
                adv.extend(discovery_adv);
                adv.extend(shield_adv);
                page
            .child(search::scoped_title(SettingsSection::Connections, "connections", "Connections", p))
            .child(self.bool_row(crate::reconnect::AUTO_RECONNECT_KEY, "auto-reconnect", "Automatically reconnect dropped SSH and telnet sessions", crate::reconnect::enabled, crate::reconnect::set_enabled, p, cx))
            .child(search::scoped_title(SettingsSection::Connections, "history", t(locale, Msg::HistorySection), p))
            .child(self.bool_row("history_enabled", "history-enabled", t(locale, Msg::HistoryEnabled), |s| s.history_enabled, |s, v| s.history_enabled = v, p, cx))
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .py(px(4.0))
                    .child(button(
                        "clear-conn",
                        t(locale, Msg::ClearConnHistory),
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|this, _e, _w, cx| this.clear_history(false, cx)),
                    ))
                    .child(button(
                        "clear-quick",
                        t(locale, Msg::ClearQuickHistory),
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|this, _e, _w, cx| this.clear_history(true, cx)),
                    )),
            )
                .child(self.render_env_labels(p, cx))
                .child(search::scoped_title(SettingsSection::Connections, "safety", "Production safety", p))
                .child(message("These apply to panes whose bookmark has the Production label (set in Environment labels above).", p.text_dim))
                .children(shield)
                .child(self.advanced_fold(SettingsSection::Connections, adv, p, cx))
            }
            SettingsSection::Updates => {
                page
            .child(search::scoped_title(SettingsSection::Updates, "updates", t(locale, Msg::UpdatesSection), p))
            .child(self.bool_row("check_updates", "check-updates", t(locale, Msg::CheckUpdates), |s| s.check_updates, |s, v| s.check_updates = v, p, cx))
            .child(self.update_status_row(p, cx))
            .child(form_row(
                t(locale, Msg::AboutApp),
                Some("the version, the build, the update channel and the time of the last update check".into()),
                compact_button(
                    "about-open",
                    "About NekoTerm...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::Open(DialogKind::About))),
                ),
                p,
            ))
            .child(form_row(
                t(locale, Msg::ReportProblem),
                Some("shows a report you can copy: your version, system and recent log lines, with names, addresses and secrets removed. Nothing is sent".into()),
                compact_button(
                    "report-problem-open",
                    "Report a problem...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::ReportProblem))
                    }),
                ),
                p,
            ))
                .child(self.render_sync_section(p, cx))
                .child(self.advanced_fold(SettingsSection::Updates, vec![
                (self.bool_row("reopen_tabs_after_update", "reopen-tabs-after-update", t(locale, Msg::ReopenTabsAfterUpdate), |s| s.reopen_tabs_after_update, |s, v| s.reopen_tabs_after_update = v, p, cx)).into_any_element(),
                (self.setting_row_stacked(
                "update_channel",
                form_row_stacked(
                    t(locale, Msg::UpdateChannel),
                    Some("Stable offers final releases only; Release candidates also offers newer release candidates. Follow this build uses release candidates in a release-candidate build.".into()),
                    segmented("update-channel", p, uc_segs),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                ], p, cx))
            }
            _ => page.child(self.render_ai_mcp(p, cx)),
        }
    }

    fn save_ai_api_key(&mut self, cx: &mut Context<Self>) {
        enum SaveErr {
            NeedsUnlock(String),
            Message(String),
        }
        let raw = self.ai_key_input.read(cx).text().trim().to_string();
        if raw.is_empty() {
            self.toast(ToastLevel::Info, "Enter an API key first.", cx);
            return;
        }
        let secret = nekoterm_store::SecretString::new(raw);
        with_store(
            cx,
            move |svc| -> Result<nekoterm_store::secrets::BackendKind, SaveErr> {
                // The storage the key went to, for the toast (the handle that took the write).
                let save_once = || {
                    let secrets = svc.secret_store()?;
                    svc.store().save_ai_api_key(&*secrets, &secret)?;
                    Ok::<_, nekoterm_store::Error>(secrets.kind())
                };
                let res = match save_once() {
                    Err(nekoterm_store::Error::BackendChanged) => {
                        svc.forget_secret_store();
                        save_once()
                    }
                    r => r,
                };
                res.map_err(|e| {
                    if matches!(
                        e,
                        nekoterm_store::Error::VaultLocked
                            | nekoterm_store::Error::VaultNotInitialised
                            | nekoterm_store::Error::VaultChanged
                    ) {
                        SaveErr::NeedsUnlock(crate::app::describe_store_error(&e))
                    } else {
                        SaveErr::Message(crate::app::describe_store_error_for(svc, &e))
                    }
                })
            },
            |this, res, cx| match res {
                Some(Ok(kind)) => {
                    this.ai_key_input.update(cx, |f, cx| f.clear(cx));
                    this.queue(
                        crate::ai_panel::AI_KEY_SOURCE_KEY,
                        |s| {
                            s.extra
                                .insert(crate::ai_panel::AI_KEY_SOURCE_KEY.into(), "vault".into());
                        },
                        cx,
                    );
                    this.toast(
                        ToastLevel::Success,
                        secrets_where::ai_key_saved_text(
                            kind,
                            nekoterm_core::platform::keychain_names(),
                        ),
                        cx,
                    );
                }
                Some(Err(SaveErr::NeedsUnlock(why))) => {
                    this.toast(ToastLevel::Info, why, cx);
                    cx.emit(AppRequest::Open(DialogKind::Unlock {
                        reason: "Unlock to save your AI API key.".into(),
                    }));
                }
                Some(Err(SaveErr::Message(why))) => {
                    this.toast(ToastLevel::Error, why, cx);
                }
                None => {}
            },
        );
    }

    fn clear_ai_api_key(&mut self, cx: &mut Context<Self>) {
        enum ClearErr {
            NeedsUnlock(String),
            Message(String),
        }
        with_store(
            cx,
            |svc| -> Result<bool, ClearErr> {
                let del_once = || {
                    let secrets = svc.secret_store()?;
                    svc.store().delete_ai_api_key(&*secrets)
                };
                let res = match del_once() {
                    Err(nekoterm_store::Error::BackendChanged) => {
                        svc.forget_secret_store();
                        del_once()
                    }
                    r => r,
                };
                res.map_err(|e| {
                    if matches!(
                        e,
                        nekoterm_store::Error::VaultLocked
                            | nekoterm_store::Error::VaultNotInitialised
                            | nekoterm_store::Error::VaultChanged
                    ) {
                        ClearErr::NeedsUnlock(crate::app::describe_store_error(&e))
                    } else {
                        ClearErr::Message(crate::app::describe_store_error_for(svc, &e))
                    }
                })
            },
            |this, res, cx| match res {
                Some(Ok(true)) => {
                    this.toast(ToastLevel::Success, "Saved AI API key removed.", cx);
                }
                Some(Ok(false)) => {
                    this.toast(ToastLevel::Info, "No AI API key was saved.", cx);
                }
                Some(Err(ClearErr::NeedsUnlock(why))) => {
                    this.toast(ToastLevel::Info, why, cx);
                    cx.emit(AppRequest::Open(DialogKind::Unlock {
                        reason: "Unlock to remove your saved AI API key.".into(),
                    }));
                }
                Some(Err(ClearErr::Message(why))) => {
                    this.toast(ToastLevel::Error, why, cx);
                }
                None => {}
            },
        );
    }

    /// The host discovery switches, and the two AWS rows for the Connections page's Advanced fold.
    fn render_host_discovery_section(
        &mut self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> (Vec<AnyElement>, Vec<AnyElement>) {
        let mut profile_col = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(self.aws_profile_select.clone());
        if let Some(err) = crate::host_discovery_ui::aws_stored_problem(
            &crate::host_discovery_ui::aws_profile(&self.s),
            "AWS profile",
        ) {
            profile_col = profile_col.child(message(err, p.danger));
        }
        let mut region_col = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(self.aws_region_select.clone());
        if let Some(err) = crate::host_discovery_ui::aws_stored_problem(
            &crate::host_discovery_ui::aws_region(&self.s),
            "AWS region",
        ) {
            region_col = region_col.child(message(err, p.danger));
        }

        (
            vec![
                self.flag_row(
                    crate::host_discovery_ui::KEY_TAILSCALE,
                    "discovery-tailscale",
                    "Discover Tailscale peers",
                    crate::host_discovery_ui::tailscale_enabled,
                    true,
                    true,
                    WriteMode::Debounced,
                    p,
                    cx,
                )
                .into_any_element(),
                self.flag_row(
                    crate::host_discovery_ui::KEY_LOCAL_VMS,
                    "discovery-local-vms",
                    "Discover local VMs (WSL, Multipass, Lima)",
                    crate::host_discovery_ui::local_vms_enabled,
                    true,
                    true,
                    WriteMode::Debounced,
                    p,
                    cx,
                )
                .into_any_element(),
                self.flag_row(
                    crate::host_discovery_ui::KEY_AWS_EC2,
                    "discovery-aws-ec2",
                    "Discover AWS EC2 instances (opt-in)",
                    crate::host_discovery_ui::aws_ec2_enabled,
                    false,
                    true,
                    WriteMode::Debounced,
                    p,
                    cx,
                )
                .into_any_element(),
                self.flag_row(
                    crate::host_discovery_ui::KEY_AWS_SSM,
                    "discovery-aws-ssm",
                    "Discover AWS SSM managed instances (opt-in)",
                    crate::host_discovery_ui::aws_ssm_enabled,
                    false,
                    true,
                    WriteMode::Debounced,
                    p,
                    cx,
                )
                .into_any_element(),
            ],
            vec![
                (self.setting_row(
                    crate::host_discovery_ui::KEY_AWS_PROFILE,
                    form_row(
                        "AWS profile",
                        Some("For AWS discovery. Profiles come from your AWS settings files. This computer only".into()),
                        profile_col,
                        p,
                    ),
                    p,
                    cx,
                ))
                .into_any_element(),
                (self.setting_row(
                    crate::host_discovery_ui::KEY_AWS_REGION,
                    form_row(
                        "AWS region",
                        Some("For AWS discovery. Empty uses the AWS default. This computer only".into()),
                        region_col,
                        p,
                    ),
                    p,
                    cx,
                ))
                .into_any_element(),
                (self.setting_row_group(
                    crate::host_discovery_ui::KEY_GCP,
                    &[
                        crate::host_discovery_ui::KEY_GCP_PROJECT,
                        crate::host_discovery_ui::KEY_GCP_ZONE,
                        crate::host_discovery_ui::KEY_AZURE,
                        crate::host_discovery_ui::KEY_AZURE_SUBSCRIPTION,
                        crate::host_discovery_ui::KEY_AZURE_RESOURCE_GROUP,
                        crate::host_discovery_ui::KEY_ANSIBLE,
                        crate::host_discovery_ui::KEY_ANSIBLE_PATHS,
                        crate::host_discovery_ui::KEY_PROXMOX,
                        crate::host_discovery_ui::KEY_PROXMOX_URL,
                        crate::host_discovery_ui::KEY_NETBOX,
                        crate::host_discovery_ui::KEY_NETBOX_URL,
                    ],
                    form_row(
                        "Cloud & inventory sources",
                        Some("Configure opt-in GCP, Azure, Ansible, Proxmox VE, and NetBox discovery. This computer only".into()),
                        button(
                            "settings-discovery-sources",
                            "Configure cloud & inventory sources...",
                            ButtonKind::Secondary,
                            true,
                            p,
                            cx.listener(|_this, _e, _w, cx| {
                                cx.emit(AppRequest::Open(DialogKind::DiscoverySources))
                            }),
                        ),
                        p,
                    ),
                    p,
                    cx,
                ))
                .into_any_element(),
            ],
        )
    }

    fn render_ai_mcp(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        use nekoterm_core::ai::{AiKeySource, AiProvider};
        let (provider, _ep, _model, key_source) = crate::ai_panel::read_ai_settings(&self.s);
        let prov_segs = extra_choice_segs(
            crate::ai_panel::AI_PROVIDER_KEY,
            provider,
            AiProvider::Disabled,
            |v| v.as_str(),
            &[
                ("ai-prov-off", "Disabled", AiProvider::Disabled),
                (
                    "ai-prov-openai",
                    "OpenAI-compatible",
                    AiProvider::OpenAiCompat,
                ),
                ("ai-prov-ant", "Anthropic", AiProvider::Anthropic),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );

        let ks_segs = extra_choice_segs(
            crate::ai_panel::AI_KEY_SOURCE_KEY,
            key_source,
            AiKeySource::None,
            |v| v.as_str(),
            &[
                ("ai-ks-none", "None", AiKeySource::None),
                ("ai-ks-vault", "Vault / Keychain", AiKeySource::Vault),
                ("ai-ks-env", "Env variable", AiKeySource::Env),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );

        let bridge_mode = crate::mcp_bridge::bridge_mode(&self.s);
        let bridge_segs = extra_choice_segs(
            crate::mcp_bridge::MCP_BRIDGE_MODE_KEY,
            bridge_mode,
            nekoterm_ipc::mcp_bridge::BridgeMode::Off,
            |v| v.as_str(),
            &[
                (
                    "mcp-bridge-off",
                    "Off",
                    nekoterm_ipc::mcp_bridge::BridgeMode::Off,
                ),
                (
                    "mcp-bridge-read",
                    "Read-only",
                    nekoterm_ipc::mcp_bridge::BridgeMode::Read,
                ),
                (
                    "mcp-bridge-act",
                    "Read + Act",
                    nekoterm_ipc::mcp_bridge::BridgeMode::Act,
                ),
            ],
            WriteMode::Immediate,
            p,
            cx,
        );

        let mut ep_col = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(lists::value_control(
                "ai-endpoint-edit",
                lists::value_summary(self.ai_endpoint.read(cx).text(), "Provider default"),
                p,
                cx.listener(|this, _e, w, cx| this.edit_ai_endpoint(w, cx)),
            ));
        if let Some(err) = &self.ai_endpoint_err {
            ep_col = ep_col.child(
                div()
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.danger))
                    .child(err.clone()),
            );
        }

        let servers = crate::mcp_modal::load_servers(&self.s);
        let enabled_count = servers.iter().filter(|s| s.may_spawn()).count();
        let mcp_hint = format!(
            "{} configured, {} confirmed & enabled (machine-local, never exported)",
            servers.len(),
            enabled_count
        );

        let key_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(div().flex_1().min_w_0().child(self.ai_key_input.clone()))
            .child(button(
                "ai-key-save",
                "Save key",
                ButtonKind::Secondary,
                true,
                p,
                cx.listener(|this, _e, _w, cx| this.save_ai_api_key(cx)),
            ))
            .child(button(
                "ai-key-clear",
                "Clear key",
                ButtonKind::Secondary,
                true,
                p,
                cx.listener(|this, _e, _w, cx| this.clear_ai_api_key(cx)),
            ));

        div()
            .flex()
            .flex_col()
            .child(search::scoped_title(SettingsSection::Ai, "ai", "AI Assistant & MCP", p))
            .child(self.setting_row_stacked(
                crate::ai_panel::AI_PROVIDER_KEY,
                form_row_stacked(
                    "AI assistant provider",
                    Some("Disabled by default. Zero network calls are made until enabled and sent.".into()),
                    segmented("ai-provider", p, prov_segs),
                    p,
                ),
                p,
                cx,
            ))
            .child(self.setting_row(
                crate::ai_panel::AI_ENDPOINT_KEY,
                form_row(
                    "AI endpoint URL",
                    Some("https:// for remote hosts; http:// allowed only for localhost/127.0.0.1/[::1]".into()),
                    ep_col,
                    p,
                ),
                p,
                cx,
            ))
            .child(self.setting_row_stacked(
                crate::ai_panel::AI_MODEL_KEY,
                {
                    let cur_model = self.ai_model.read(cx).text().to_string();
                    let can_discover = provider != AiProvider::Disabled && !self.ai_models_loading;
                    let mut model_col = div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().flex_1().min_w_0().child(lists::value_control(
                                    "ai-model-edit",
                                    lists::value_summary(&cur_model, "Provider default"),
                                    p,
                                    cx.listener(|this, _e, w, cx| this.edit_ai_model(w, cx)),
                                )))
                                .child(compact_button(
                                    "ai-models-discover",
                                    if self.ai_models_loading {
                                        "Discovering..."
                                    } else {
                                        "Discover models"
                                    },
                                    ButtonKind::Secondary,
                                    can_discover,
                                    p,
                                    cx.listener(|this, _e, _w, cx| this.discover_ai_models(cx)),
                                )),
                        );
                    if let Some(err) = &self.ai_models_err {
                        model_col = model_col.child(
                            div()
                                .text_size(srem(T_CAPTION))
                                .text_color(hsla(p.danger))
                                .child(err.clone()),
                        );
                    }
                    if !self.ai_discovered_models.is_empty() {
                        let mut chips = div().flex().flex_row().flex_wrap().gap(px(4.0));
                        for (mi, mid) in self.ai_discovered_models.iter().take(24).enumerate() {
                            let is_cur = mid == cur_model.trim();
                            let picked = mid.clone();
                            let btn = if is_cur {
                                crate::ui::widgets::Btn::primary(
                                    gpui::ElementId::Name(format!("ai-model-pick-{mi}").into()),
                                    crate::ui::display::display_text(mid, 40),
                                    p,
                                )
                            } else {
                                crate::ui::widgets::Btn::secondary(
                                    gpui::ElementId::Name(format!("ai-model-pick-{mi}").into()),
                                    crate::ui::display::display_text(mid, 40),
                                    p,
                                )
                            };
                            chips = chips.child(btn.on(cx.listener(move |this, _e, _w, cx| {
                                let val = picked.clone();
                                this.ai_model.update(cx, |f, cx| f.set_text(&val, cx));
                                this.ai_model_changed(val, cx);
                                this.flush(cx);
                            })));
                        }
                        model_col = model_col.child(chips);
                    }
                    form_row_stacked("AI model", None, model_col, p)
                },
                p,
                cx,
            ))
            .child(self.setting_row_stacked(
                crate::ai_panel::AI_KEY_SOURCE_KEY,
                form_row_stacked(
                    "AI API key source",
                    Some(format!(
                        "Vault / Keychain keeps the key in the storage chosen under Security ({} or {}); Env uses NEKOTERM_AI_API_KEY.",
                        secrets_where::store_name(
                            nekoterm_store::secrets::BackendKind::Vault,
                            nekoterm_core::platform::keychain_names()
                        ),
                        secrets_where::store_name(
                            nekoterm_store::secrets::BackendKind::Keychain,
                            nekoterm_core::platform::keychain_names()
                        )
                    ).into()),
                    segmented("ai-key-source", p, ks_segs),
                    p,
                ),
                p,
                cx,
            ))
            .child(form_row_stacked(
                "AI API key (Vault / Keychain)",
                Some("Kept in the storage chosen under Security, apart from bookmark passwords (never shown in Saved Passwords or logs).".into()),
                key_controls,
                p,
            ))
            .child(self.setting_row_stacked(
                crate::mcp_modal::MCP_SERVERS_KEY,
                form_row_stacked(
                    "MCP servers",
                    Some(mcp_hint.into()),
                    compact_button(
                        "manage-mcp-open",
                        "Manage MCP servers...",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|_this, _e, _w, cx| {
                            cx.emit(AppRequest::Open(DialogKind::McpServers))
                        }),
                    ),
                    p,
                ),
                p,
                cx,
            ))
            .child(self.advanced_fold(
                SettingsSection::Ai,
                vec![
                    self.setting_row_stacked(
                        crate::mcp_bridge::MCP_BRIDGE_MODE_KEY,
                        form_row_stacked(
                            "Live MCP bridge",
                            Some("nekoterm --mcp always serves offline read-only metadata. Read-only inspects non-Private tabs; Read + Act adds approval-gated open_session and ssh_exec.".into()),
                            segmented("mcp-bridge-mode", p, bridge_segs),
                            p,
                        ),
                        p,
                        cx,
                    )
                    .into_any_element(),
                    self.flag_row(
                        crate::mcp_bridge::MCP_BRIDGE_SFTP_READ_KEY,
                        "mcp-bridge-sftp-read",
                        "Allow MCP SFTP read-only access",
                        crate::mcp_bridge::bridge_sftp_read,
                        false,
                        bridge_mode != nekoterm_ipc::mcp_bridge::BridgeMode::Off,
                        WriteMode::Immediate,
                        p,
                        cx,
                    )
                    .into_any_element(),
                    self.flag_row(
                        crate::mcp_bridge::MCP_BRIDGE_OPS_META_KEY,
                        "mcp-bridge-ops-meta",
                        "Allow MCP live ops metadata (host discovery, tunnels, Fleet Diff)",
                        crate::mcp_bridge::bridge_ops_meta,
                        false,
                        bridge_mode != nekoterm_ipc::mcp_bridge::BridgeMode::Off,
                        WriteMode::Immediate,
                        p,
                        cx,
                    )
                    .into_any_element(),
                    self.flag_row(
                        crate::mcp_bridge::MCP_BRIDGE_RESOURCES_KEY,
                        "mcp-bridge-resources",
                        "Expose MCP Resources (bookmarks and live panes)",
                        crate::mcp_bridge::bridge_resources,
                        false,
                        bridge_mode != nekoterm_ipc::mcp_bridge::BridgeMode::Off,
                        WriteMode::Immediate,
                        p,
                        cx,
                    )
                    .into_any_element(),
                    self.flag_row(
                        crate::mcp_bridge::MCP_BRIDGE_BLOCK_PROD_ACT_KEY,
                        "mcp-bridge-block-prod-act",
                        "Block MCP actions on PROD hosts (never prompt)",
                        crate::mcp_bridge::bridge_block_prod_act,
                        false,
                        bridge_mode == nekoterm_ipc::mcp_bridge::BridgeMode::Act,
                        WriteMode::Immediate,
                        p,
                        cx,
                    )
                    .into_any_element(),
                    self.flag_row(
                        crate::mcp_bridge::MCP_BRIDGE_SEND_TO_PANE_KEY,
                        "mcp-bridge-send-to-pane",
                        "Allow MCP input into live terminal panes (send_to_pane)",
                        crate::mcp_bridge::bridge_send_to_pane,
                        false,
                        bridge_mode == nekoterm_ipc::mcp_bridge::BridgeMode::Act,
                        WriteMode::Immediate,
                        p,
                        cx,
                    )
                    .into_any_element(),
                    self.flag_row(
                        crate::mcp_bridge::MCP_BRIDGE_SFTP_WRITE_KEY,
                        "mcp-bridge-sftp-write",
                        "Allow MCP SFTP file writes and deletes (sftp_write_file, sftp_delete)",
                        crate::mcp_bridge::bridge_sftp_write,
                        false,
                        bridge_mode == nekoterm_ipc::mcp_bridge::BridgeMode::Act,
                        WriteMode::Immediate,
                        p,
                        cx,
                    )
                    .into_any_element(),
                    {
                        let disabled_n = crate::mcp_bridge::bridge_disabled_tools(&self.s).len();
                        let hint = if disabled_n == 0 {
                            "All built-in MCP bridge tools enabled. Open activity window for per-tool toggles, JSON trace inspector, and Claude Desktop / Cursor / VS Code config snippets."
                                .to_string()
                        } else {
                            format!(
                                "{disabled_n} built-in MCP bridge tool(s) disabled. Open activity window for per-tool toggles, JSON trace inspector, and client config snippets."
                            )
                        };
                        self.setting_row_stacked(
                            crate::mcp_bridge::MCP_BRIDGE_DISABLED_TOOLS_KEY,
                            form_row_stacked(
                                "Disabled MCP bridge tools",
                                Some(hint.into()),
                                compact_button(
                                    "mcp-bridge-activity-open",
                                    "Bridge activity & client config...",
                                    ButtonKind::Secondary,
                                    true,
                                    p,
                                    cx.listener(|_this, _e, _w, cx| {
                                        cx.emit(AppRequest::Open(DialogKind::McpBridgeActivity))
                                    }),
                                ),
                                p,
                            ),
                            p,
                            cx,
                        )
                        .into_any_element()
                    },
                ],
                p,
                cx,
            ))
    }

    /// The endpoint text is now `t` (typed, or saved from its window): checked, and stored when
    /// it is acceptable. An empty text clears it.
    fn ai_endpoint_changed(&mut self, t: String, cx: &mut Context<Self>) {
        self.reset_ai_model_discovery();
        self.ai_endpoint_err = if t.is_empty() {
            None
        } else {
            nekoterm_core::ai::validate_endpoint_url(&t)
                .err()
                .map(|e| e.to_string())
        };
        if self.ai_endpoint_err.is_none() {
            self.queue(
                crate::ai_panel::AI_ENDPOINT_KEY,
                move |s| {
                    if t.is_empty() {
                        s.extra.remove(crate::ai_panel::AI_ENDPOINT_KEY);
                    } else {
                        s.extra
                            .insert(crate::ai_panel::AI_ENDPOINT_KEY.into(), t.clone().into());
                    }
                },
                cx,
            );
        }
        cx.notify();
    }

    fn ai_model_changed(&mut self, t: String, cx: &mut Context<Self>) {
        self.queue(
            crate::ai_panel::AI_MODEL_KEY,
            move |s| {
                if t.is_empty() {
                    s.extra.remove(crate::ai_panel::AI_MODEL_KEY);
                } else {
                    s.extra
                        .insert(crate::ai_panel::AI_MODEL_KEY.into(), t.clone().into());
                }
            },
            cx,
        );
        cx.notify();
    }

    /// Cancel any in-flight model discovery, bump the generation token so stale callbacks are
    /// ignored, and clear previously discovered models/errors (M1).
    fn reset_ai_model_discovery(&mut self) {
        if let Some(cancel) = self.ai_models_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.ai_models_gen = self.ai_models_gen.wrapping_add(1);
        self.ai_models_loading = false;
        self.ai_discovered_models.clear();
        self.ai_models_err = None;
    }

    /// Fetch available model IDs from `/v1/models` (or Ollama `/api/tags`) off the UI thread.
    fn discover_ai_models(&mut self, cx: &mut Context<Self>) {
        let (provider, ep_saved, _model, key_source) = crate::ai_panel::read_ai_settings(&self.s);
        if provider == nekoterm_core::ai::AiProvider::Disabled {
            self.reset_ai_model_discovery();
            self.ai_models_err = Some("Select an AI provider first.".into());
            cx.notify();
            return;
        }
        let endpoint = {
            let field_ep = self.ai_endpoint.read(cx).text().trim().to_string();
            if field_ep.is_empty() {
                ep_saved
            } else {
                field_ep
            }
        };
        if let Err(e) = nekoterm_core::ai::validate_endpoint_url(&endpoint) {
            self.reset_ai_model_discovery();
            self.ai_models_err = Some(e.to_string());
            cx.notify();
            return;
        }
        let svc = crate::app::services(cx);
        if let Some(prev_cancel) = self.ai_models_cancel.take() {
            prev_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.ai_models_gen = self.ai_models_gen.wrapping_add(1);
        let gen_id = self.ai_models_gen;
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        self.ai_models_cancel = Some(cancel);
        self.ai_models_loading = true;
        self.ai_models_err = None;
        cx.notify();

        crate::app::bg(
            cx,
            move || -> Result<Vec<String>, String> {
                let leased = crate::ai_panel::resolve_ai_key_material(key_source, svc)
                    .map_err(|e| crate::ai_panel::describe_send_failure(&e))?;
                let api_key = crate::ai_panel::extract_ai_api_key(leased.as_ref())
                    .map_err(|e| crate::ai_panel::describe_send_failure(&e))?;
                let cfg = nekoterm_core::ai::AiConfig {
                    provider,
                    endpoint,
                    model: String::new(),
                    api_key,
                };
                nekoterm_core::ai::fetch_models(&cfg, Some(&cancel_bg)).map_err(|e| e.to_string())
            },
            move |this, res, cx| {
                if this.ai_models_gen != gen_id {
                    return;
                }
                this.ai_models_loading = false;
                this.ai_models_cancel = None;
                match res {
                    Ok(models) if models.is_empty() => {
                        this.ai_discovered_models.clear();
                        this.ai_models_err = Some("Endpoint returned 0 models.".into());
                    }
                    Ok(models) => {
                        this.ai_discovered_models = models;
                        this.ai_models_err = None;
                    }
                    Err(err) => {
                        this.ai_models_err = Some(err);
                    }
                }
                cx.notify();
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn edit_ai_text_field(
        &mut self,
        field: &Entity<TextField>,
        title: &'static str,
        hint: &'static str,
        placeholder: &'static str,
        max_chars: usize,
        validate: fn(&str) -> Result<(), String>,
        on_changed: fn(&mut Self, String, &mut Context<Self>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = field.read(cx).text().to_string();
        let cap = window_cap(max_chars, &initial);
        let target = field.clone();
        crate::text_edit::open_text_editor(
            crate::text_edit::TextEditSpec {
                title: title.into(),
                hint: hint.into(),
                placeholder: placeholder.into(),
                initial,
                rows: 1,
                max_chars: cap,
                parts: Vec::new(),
                validate,
                preview: None,
            },
            move |this: &mut SettingsDialog, text, cx| {
                let t = text.trim().to_string();
                target.update(cx, |f, cx| f.set_text(&t, cx));
                on_changed(this, t, cx);
                this.flush(cx);
            },
            window,
            cx,
        );
    }

    /// The endpoint URL in its own window; Save stores it at once.
    fn edit_ai_endpoint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = self.ai_endpoint.clone();
        self.edit_ai_text_field(
            &field,
            "AI endpoint URL",
            "https:// for remote hosts; http:// is allowed only for localhost, 127.0.0.1 and [::1]. Empty uses the provider's own address.",
            "https://...",
            2048,
            ai_endpoint_problem,
            Self::ai_endpoint_changed,
            window,
            cx,
        );
    }

    /// The model name in its own window; Save stores it at once.
    fn edit_ai_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = self.ai_model.clone();
        self.edit_ai_text_field(
            &field,
            "AI model",
            "The model name the provider expects. Empty uses the provider's default.",
            "model name",
            200,
            ai_model_problem,
            Self::ai_model_changed,
            window,
            cx,
        );
    }

    fn browse_sync_path(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: false,
            prompt: Some("Choose sync file or folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let msg = match rx.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(p) = paths.into_iter().next() {
                        let chosen = if p.is_dir() {
                            p.join("nekoterm.nekosync")
                        } else {
                            p
                        };
                        let s = chosen.to_string_lossy().to_string();
                        let _ = this.update(cx, |d, cx| {
                            d.sync_msg = None;
                            d.sync_path.update(cx, |f, cx| f.set_text(&s, cx));
                            let s_val = s.clone();
                            d.queue(
                                crate::sync_ui::SYNC_PATH_KEY,
                                move |st| {
                                    st.extra.insert(
                                        crate::sync_ui::SYNC_PATH_KEY.to_string(),
                                        s_val.clone().into(),
                                    );
                                },
                                cx,
                            );
                            d.flush(cx);
                        });
                    }
                    return;
                }
                Ok(Ok(None)) => return,
                Ok(Err(_)) => background::PICKER_UNAVAILABLE,
                Err(_) => background::PICKER_CLOSED,
            };
            let _ = this.update(cx, |d, cx| {
                d.sync_type_fallback = true;
                d.sync_msg = Some(msg.to_string());
                cx.notify();
            });
        })
        .detach();
    }

    fn disconnect_sync(&mut self, cx: &mut Context<Self>) {
        if crate::sync_ui::is_sync_disabled(cx) {
            return;
        }
        self.sync_msg = None;
        self.sync_path.update(cx, |f, cx| f.set_text("", cx));
        self.queue(
            crate::sync_ui::SYNC_PATH_KEY,
            |s| {
                s.extra.remove(crate::sync_ui::SYNC_PATH_KEY);
            },
            cx,
        );
        self.flush(cx);
        with_store(
            cx,
            |svc| {
                let Some(dir) = crate::sync_ui::state_dir_for(svc) else {
                    return (None, false);
                };
                let _ = nekoterm_store::sync::clear_sync_state(&dir);
                let mut passphrase_locked = false;
                match crate::sync_ui::open_secret_store(svc) {
                    Ok(sec) => match sec.state() {
                        Ok(nekoterm_store::secrets::BackendState::Ready) => {
                            if let Ok(pid) = svc.store().profile_id() {
                                let key = nekoterm_store::sync::sync_passphrase_key(&pid);
                                if let Err(e) = sec.delete(&key)
                                    && matches!(
                                        e,
                                        nekoterm_store::Error::VaultLocked
                                            | nekoterm_store::Error::VaultNotInitialised
                                            | nekoterm_store::Error::VaultChanged
                                    )
                                {
                                    passphrase_locked = true;
                                }
                            }
                        }
                        Ok(nekoterm_store::secrets::BackendState::Locked)
                        | Err(
                            nekoterm_store::Error::VaultLocked
                            | nekoterm_store::Error::VaultChanged,
                        ) => {
                            passphrase_locked = true;
                        }
                        _ => {}
                    },
                    Err(
                        nekoterm_store::Error::VaultLocked | nekoterm_store::Error::VaultChanged,
                    ) => {
                        passphrase_locked = true;
                    }
                    Err(_) => {}
                }
                (
                    nekoterm_store::sync::load_sync_status(&dir),
                    passphrase_locked,
                )
            },
            |this, r, cx| {
                if let Some((status, locked)) = r {
                    this.sync_status = status;
                    if locked {
                        this.toast(
                            ToastLevel::Warning,
                            "Disconnected sync. Unlock the vault to remove the remembered passphrase.",
                            cx,
                        );
                    } else {
                        this.toast(ToastLevel::Info, "Sync disconnected", cx);
                    }
                } else {
                    this.toast(ToastLevel::Info, "Sync disconnected", cx);
                }
                cx.notify();
            },
        );
    }

    fn render_sync_section(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let sync_disabled = crate::sync_ui::is_sync_disabled(cx);
        let sync_auto = crate::sync_ui::sync_auto_check_of(&self.s);
        let sync_auto_sync = crate::sync_ui::sync_auto_sync_of(&self.s);
        let has_path = !crate::sync_ui::sync_path_of(&self.s).is_empty();
        let auto_state = cx
            .try_global::<crate::sync_auto::SyncAutoGlobal>()
            .map(|g| g.state.clone())
            .unwrap_or_default();
        let last_synced = cx
            .try_global::<crate::sync_auto::SyncAutoGlobal>()
            .and_then(|g| g.last_synced.clone());
        let waiting = cx
            .try_global::<crate::sync_auto::SyncAutoGlobal>()
            .map(|g| g.waiting.clone())
            .unwrap_or_default();
        let auto_badge = if sync_disabled {
            None
        } else {
            crate::sync_auto::status_badge(&auto_state, sync_auto_sync, has_path)
                .or_else(|| waiting.badge())
        };
        let has_state = self
            .sync_status
            .as_ref()
            .is_some_and(|st| st.last_synced_revision > 0);
        let status_line = if sync_disabled {
            "Sync is disabled in temporary sessions.".to_string()
        } else {
            let line =
                crate::sync_ui::last_synced_line(self.sync_status.as_ref(), last_synced.as_ref());
            match waiting.settings_line() {
                Some(w) => format!("{w} {line}"),
                None => line,
            }
        };

        let mut path_col = div().flex().flex_col().gap(px(4.0)).w_full().child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .child(
                    if background::picture_row_types_path(self.sync_type_fallback) {
                        div().flex_1().min_w(px(0.0)).child(self.sync_path.clone())
                    } else {
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(srem(T_BODY))
                            .child(lists::value_summary(
                                self.sync_path.read(cx).text(),
                                "No sync file chosen",
                            ))
                    },
                )
                .child(button(
                    "sync-browse",
                    "Browse...",
                    ButtonKind::Secondary,
                    !sync_disabled,
                    p,
                    cx.listener(|this, _e, _w, cx| this.browse_sync_path(cx)),
                )),
        );
        if let Some(msg) = &self.sync_msg {
            path_col = path_col.child(message(msg.clone(), p.danger));
        }

        let mut actions_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .py(px(4.0))
            .child(button(
                "sync-now-open",
                "Sync now...",
                ButtonKind::Primary,
                !sync_disabled,
                p,
                cx.listener(|this, _e, _w, cx| {
                    if crate::sync_ui::is_sync_disabled(cx) {
                        return;
                    }
                    this.flush(cx);
                    cx.emit(AppRequest::Open(DialogKind::Sync));
                }),
            ))
            .child(button(
                "sync-disconnect",
                "Disconnect sync",
                ButtonKind::Secondary,
                !sync_disabled && (has_path || has_state),
                p,
                cx.listener(|this, _e, _w, cx| this.disconnect_sync(cx)),
            ));
        if let Some(badge) = auto_badge {
            let (bg, fg) = match badge.kind {
                crate::sync_auto::SyncBadgeKind::Syncing => {
                    (p.accent, crate::ui::palette::text_on(p.accent))
                }
                crate::sync_auto::SyncBadgeKind::Synced => (p.hover, p.text),
                crate::sync_auto::SyncBadgeKind::Conflict => {
                    (p.danger, crate::ui::palette::text_on(p.danger))
                }
                crate::sync_auto::SyncBadgeKind::Attention => {
                    (p.warn, crate::ui::palette::text_on(p.warn))
                }
                crate::sync_auto::SyncBadgeKind::UpdatesWaiting => {
                    (p.accent, crate::ui::palette::text_on(p.accent))
                }
            };
            actions_row = actions_row.child(
                div()
                    .id("settings-sync-status-badge")
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(R_CONTROL))
                    .bg(hsla(bg))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(fg))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        if crate::sync_ui::is_sync_disabled(cx) {
                            return;
                        }
                        this.flush(cx);
                        cx.emit(AppRequest::Open(DialogKind::Sync));
                    }))
                    .child(badge.label),
            );
        }
        if !sync_disabled && waiting.revision().is_some() {
            actions_row = actions_row.child(button(
                "sync-waiting-dismiss",
                "Dismiss",
                ButtonKind::Secondary,
                true,
                p,
                cx.listener(|_this, _e, _w, cx| {
                    crate::sync_auto::update_waiting(cx, |w| w.dismiss());
                    cx.notify();
                }),
            ));
        }
        actions_row = actions_row.child(
            div()
                .text_size(srem(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(status_line),
        );

        let mut sec = div()
            .flex()
            .flex_col()
            .child(search::scoped_title(SettingsSection::Updates, "sync", "Sync", p))
            .child(self.setting_row_stacked(
                crate::sync_ui::SYNC_PATH_KEY,
                form_row_stacked(
                    "Sync file",
                    Some("Path to an encrypted .nekosync file in OneDrive, iCloud Drive, Dropbox, Syncthing, or a Git folder. Stays on this computer.".into()),
                    path_col,
                    p,
                ),
                p,
                cx,
            ))
            .child(self.check_row(
                crate::sync_ui::SYNC_AUTO_CHECK_KEY,
                checkbox(
                    "sync-auto-check",
                    "Check for sync updates automatically",
                    sync_auto,
                    !sync_disabled,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        if crate::sync_ui::is_sync_disabled(cx) {
                            return;
                        }
                        let on = !crate::sync_ui::sync_auto_check_of(&this.s);
                        this.queue(
                            crate::sync_ui::SYNC_AUTO_CHECK_KEY,
                            move |s| {
                                if on {
                                    s.extra.insert(
                                        crate::sync_ui::SYNC_AUTO_CHECK_KEY.to_string(),
                                        true.into(),
                                    );
                                } else {
                                    s.extra.remove(crate::sync_ui::SYNC_AUTO_CHECK_KEY);
                                }
                            },
                            cx,
                        )
                    }),
                ),
                p,
                cx,
            ))
            .child(self.check_row(
                crate::sync_ui::SYNC_AUTO_SYNC_KEY,
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(checkbox(
                        "settings-sync-auto-sync",
                        "Automatically sync when files or settings change",
                        sync_auto_sync,
                        !sync_disabled,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if crate::sync_ui::is_sync_disabled(cx) {
                                return;
                            }
                            let on = !crate::sync_ui::sync_auto_sync_of(&this.s);
                            this.queue(
                                crate::sync_ui::SYNC_AUTO_SYNC_KEY,
                                move |s| {
                                    if on {
                                        s.extra.insert(
                                            crate::sync_ui::SYNC_AUTO_SYNC_KEY.to_string(),
                                            true.into(),
                                        );
                                    } else {
                                        s.extra.remove(crate::sync_ui::SYNC_AUTO_SYNC_KEY);
                                    }
                                },
                                cx,
                            )
                        }),
                    ))
                    .child(
                        div()
                            .pl(px(22.0))
                            .min_w(px(0.0))
                            .text_size(srem(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(crate::sync_auto::AUTO_SYNC_CAPTION),
                    ),
                p,
                cx,
            ))
            .child(actions_row);
        if sync_auto_sync && !sync_disabled {
            sec = sec.child(
                div()
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(crate::sync_auto::format_auto_sync_status(
                        &auto_state,
                        sync_auto_sync,
                        has_path,
                        crate::sync_auto::env_blocks_auto_sync(),
                    )),
            );
        }
        sec
    }

    fn clear_history(&mut self, quick: bool, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| {
                if quick {
                    svc.store().clear_quick_connect_history()
                } else {
                    svc.store().clear_connection_history()
                }
            },
            move |this, r, cx| match r {
                Some(Ok(())) => {
                    if quick {
                        // The sidebar's Recent connections list shows what was just cleared.
                        cx.emit(AppRequest::BookmarksChanged);
                    }
                    this.toast(
                        ToastLevel::Success,
                        if quick {
                            "Quick-connect history cleared"
                        } else {
                            "Connection history cleared"
                        },
                        cx,
                    )
                }
                Some(Err(e)) => {
                    this.toast(ToastLevel::Error, crate::app::describe_store_error(&e), cx)
                }
                None => {}
            },
        );
    }

    /// The pages that were once the one Terminal page: Appearance (with the theme list),
    /// Background, Terminal (behaviour) and Shell. They share the controls built at the top.
    fn render_terminal(
        &mut self,
        section: SettingsSection,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let cs = self.s.cursor_style;
        let segs = choice_segs(
            "cursor_style",
            cs,
            &[
                ("cur-block", "Block", CursorStyle::Block),
                ("cur-beam", "Beam", CursorStyle::Beam),
                ("cur-underline", "Underline", CursorStyle::Underline),
            ],
            |s, v| s.cursor_style = v,
            p,
            cx,
        );
        let rc_chosen = crate::term_menu::chosen(&self.s);
        let rc_segs = extra_choice_segs(
            crate::term_menu::KEY,
            rc_chosen,
            crate::term_menu::RightClick::Menu,
            crate::term_menu::serialize,
            &[
                ("rc-menu", "Menu", crate::term_menu::RightClick::Menu),
                (
                    "rc-copy",
                    "Copy / paste",
                    crate::term_menu::RightClick::Copy,
                ),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );
        let osc52_chosen = crate::osc52::chosen(&self.s);
        let osc52_segs = extra_choice_segs(
            crate::osc52::KEY,
            osc52_chosen,
            crate::osc52::Osc52Mode::Write,
            crate::osc52::serialize,
            &[
                ("osc52-off", "Off", crate::osc52::Osc52Mode::Off),
                ("osc52-write", "Write only", crate::osc52::Osc52Mode::Write),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );
        let notif_chosen = crate::notifications::chosen(&self.s);
        let notif_segs = extra_choice_segs(
            crate::notifications::KEY,
            notif_chosen,
            crate::notifications::NotifyMode::Background,
            crate::notifications::serialize,
            &[
                ("notif-off", "Off", crate::notifications::NotifyMode::Off),
                (
                    "notif-bg",
                    "Background tabs",
                    crate::notifications::NotifyMode::Background,
                ),
                (
                    "notif-always",
                    "Always",
                    crate::notifications::NotifyMode::Always,
                ),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );
        let bell_chosen = crate::view::bell_chosen(&self.s);
        let bell_segs = extra_choice_segs(
            crate::view::BELL_KEY,
            bell_chosen,
            crate::view::BellMode::Visual,
            crate::view::serialize_bell,
            &[
                ("bell-off", "Off", crate::view::BellMode::Off),
                ("bell-visual", "Visual", crate::view::BellMode::Visual),
                ("bell-audible", "Audible", crate::view::BellMode::Audible),
            ],
            WriteMode::Debounced,
            p,
            cx,
        );
        let mut font_col = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(self.font.clone());
        if let Some(w) = self.font_warn(cx) {
            font_col = font_col.child(message(w, p.warn));
        }
        let preview = if matches!(
            section,
            SettingsSection::Appearance | SettingsSection::Background
        ) {
            let active_theme = self.sample_theme(cx);
            let mut preview_in_force = Self::preview_in_force(&self.s, cx);
            let (preview_img, local_failed) =
                self.preview_image(preview_in_force.picture_failed, cx);
            preview_in_force.picture_failed |= local_failed;
            let preview_spec = preview::PreviewSpec::in_force(
                &self.s,
                &active_theme,
                &self.fonts,
                preview_in_force,
            );
            Some(div().pb(px(8.0)).child(preview::render_terminal_preview(
                &preview_spec,
                p,
                preview_img.as_ref(),
            )))
        } else {
            None
        };
        let shell_col = self.shell_control(p, cx);
        let args_col = self.shell_args_control(p, cx);
        let dim_pct = crate::ui::tiles::unfocused_dim_percent(&self.s);
        let dim_me = cx.entity();
        let dim_control = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .min_w(px(0.0))
            .items_center()
            .gap_x(px(10.0))
            .gap_y(px(4.0))
            .child(crate::ui::slider::slider(
                "unfocused-pane-dim",
                f32::from(dim_pct),
                0.0,
                f32::from(crate::ui::tiles::MAX_UNFOCUSED_DIM_PCT),
                1.0,
                true,
                p,
                move |v, _w, app| {
                    let pct = (v.round() as u8).min(crate::ui::tiles::MAX_UNFOCUSED_DIM_PCT);
                    dim_me.update(app, |this, cx| {
                        this.queue(
                            crate::ui::tiles::UNFOCUSED_DIM_KEY,
                            move |s| {
                                if pct == 0 {
                                    s.extra.remove(crate::ui::tiles::UNFOCUSED_DIM_KEY);
                                } else {
                                    s.extra.insert(
                                        crate::ui::tiles::UNFOCUSED_DIM_KEY.to_string(),
                                        serde_json::json!(pct),
                                    );
                                }
                            },
                            cx,
                        );
                    });
                },
            ))
            .child(
                div()
                    .w(px(40.0))
                    .flex_none()
                    .text_size(srem(T_BODY))
                    .text_color(hsla(p.text))
                    .child(format!("{dim_pct}%")),
            );
        let ssh_bar_on =
            crate::app::extra_bool(&self.s, crate::app::ui_keys::SSH_RESOURCE_BAR).unwrap_or(false);
        let live_settings = crate::app::settings(cx);
        let trigger_count = nekoterm_store::triggers::load_rules(
            live_settings.extra.get(crate::app::ui_keys::TRIGGERS),
        )
        .len();
        let locale = crate::i18n::from_settings(&self.s);
        use crate::i18n::{Msg, t};
        let page = div().flex().flex_col();
        match section {
            SettingsSection::Appearance => page
                .child(search::title_with_sync_caption(
                    section_title(t(locale, Msg::ThemeLabel), p),
                    sync_tag::SyncedPage::Themes,
                    p,
                ))
                .child({
                    // The theme list is the theme setting's row: search scrolls to it and
                    // "Reset to default" sits under it.
                    let list = self.render_themes(p, cx);
                    self.setting_row_stacked("theme_id", list, p, cx)
                })
                .child(search::scoped_title(
                    SettingsSection::Appearance,
                    "font",
                    t(locale, Msg::FontSection),
                    p,
                ))
                // The sample shows the font and cursor below it in the theme chosen above.
                .children(preview)
                .child(self.setting_row(
                    "font_family",
                    form_row(
                        t(locale, Msg::FontFamily),
                        Some("Pick an installed monospace font, or type any name. A profile or bookmark can use its own.".into()),
                        font_col,
                        p,
                    ),
                    p,
                    cx,
                ))
                .child(self.setting_row(
                    "font_size",
                    form_row(t(locale, Msg::FontSize), None, self.size.clone(), p),
                    p,
                    cx,
                ))
                .child(self.bool_row(
                    crate::ligatures::KEY,
                    "font-ligatures",
                    "Font ligatures",
                    crate::ligatures::enabled,
                    crate::ligatures::set_enabled,
                    p,
                    cx,
                ))
                .child({
                    let cur_scale = crate::ui::scale::chrome_scale(&self.s);
                    let scale_segs = [
                        ("scale-90", "90%", 0.90_f32),
                        ("scale-100", "100%", 1.00_f32),
                        ("scale-110", "110%", 1.10_f32),
                        ("scale-125", "125%", 1.25_f32),
                        ("scale-135", "135%", 1.35_f32),
                    ]
                    .into_iter()
                    .map(|(id, label, val)| {
                        segment(
                            id,
                            label,
                            (cur_scale - val).abs() < 0.025,
                            p,
                            cx.listener(move |this, _e, _w, cx| {
                                this.queue(
                                    crate::ui::scale::CHROME_SCALE_KEY,
                                    move |s| crate::ui::scale::set_chrome_scale(s, val),
                                    cx,
                                );
                                this.flush(cx);
                            }),
                        )
                    })
                    .collect();
                    self.setting_row_stacked(
                        crate::ui::scale::CHROME_SCALE_KEY,
                        form_row_stacked(
                            "Interface scale",
                            Some("Scale tabs, menus, dialogs and panels independently of the terminal font size.".into()),
                            segmented("chrome-scale", p, scale_segs),
                            p,
                        ),
                        p,
                        cx,
                    )
                })
                .child(self.setting_row_stacked(
                    "cursor_style",
                    form_row_stacked(
                        t(locale, Msg::CursorLabel),
                        None,
                        segmented("cursor-style", p, segs),
                        p,
                    ),
                    p,
                    cx,
                ))
                .child(self.bool_row(
                    "cursor_blink",
                    "cursor-blink",
                    t(locale, Msg::CursorBlink),
                    |s| s.cursor_blink,
                    |s, v| s.cursor_blink = v,
                    p,
                    cx,
                ))
                .child(search::scoped_title(
                    SettingsSection::Appearance,
                    "accessibility",
                    "Accessibility",
                    p,
                ))
                .child({
                    use crate::readable::{REDUCED_MOTION_KEY, TriState, reduced_motion_setting};
                    let cur = reduced_motion_setting(&self.s);
                    let rm_segs = extra_choice_segs(
                        REDUCED_MOTION_KEY,
                        cur,
                        TriState::Auto,
                        TriState::serialize,
                        &[
                            ("rm-auto", "Automatic", TriState::Auto),
                            ("rm-on", "On", TriState::On),
                            ("rm-off", "Off", TriState::Off),
                        ],
                        WriteMode::Immediate,
                        p,
                        cx,
                    );
                    self.setting_row_stacked(
                        REDUCED_MOTION_KEY,
                        form_row_stacked(
                            "Reduced motion",
                            Some("Turns off fades, blinking cursor, and visual bell flashes. Automatic follows the OS setting.".into()),
                            segmented("reduced-motion", p, rm_segs),
                            p,
                        ),
                        p,
                        cx,
                    )
                })
                .child({
                    use crate::readable::{HIGH_CONTRAST_KEY, TriState, high_contrast_setting};
                    let cur = high_contrast_setting(&self.s);
                    let hc_segs = extra_choice_segs(
                        HIGH_CONTRAST_KEY,
                        cur,
                        TriState::Auto,
                        TriState::serialize,
                        &[
                            ("hc-auto", "Automatic", TriState::Auto),
                            ("hc-on", "On", TriState::On),
                            ("hc-off", "Off", TriState::Off),
                        ],
                        WriteMode::Immediate,
                        p,
                        cx,
                    );
                    self.setting_row_stacked(
                        HIGH_CONTRAST_KEY,
                        form_row_stacked(
                            "High contrast",
                            Some("Boosts text, borders, and focus rings to WCAG AAA and disables translucency. Automatic follows the OS setting.".into()),
                            segmented("high-contrast", p, hc_segs),
                            p,
                        ),
                        p,
                        cx,
                    )
                })
                .child(self.flag_row(
                    crate::readable::ALWAYS_SHOW_FOCUS_RING_KEY,
                    "always-show-focus-ring",
                    "Always show keyboard focus ring",
                    crate::readable::always_show_focus_ring,
                    false,
                    true,
                    WriteMode::Immediate,
                    p,
                    cx,
                )),
            SettingsSection::Background => {
                let dim_row = self
                    .setting_row(
                        crate::ui::tiles::UNFOCUSED_DIM_KEY,
                        form_row(
                            "Unfocused pane dimming",
                            Some("0% off, up to 50% when a tab has two or more panes".into()),
                            dim_control,
                            p,
                        ),
                        p,
                        cx,
                    )
                    .into_any_element();
                page.children(preview)
                    .child(self.render_background(dim_row, p, cx))
            }
            SettingsSection::Shell => page
                .child(search::scoped_title(
                    SettingsSection::Shell,
                    "integration",
                    t(locale, Msg::ShellIntegrationSection),
                    p,
                ))
                .child(self.flag_row(
                    crate::appearance::STICKY_PROMPT_KEY,
                    "sticky-prompt",
                    "Show sticky prompt header when scrolled inside a command block",
                    crate::appearance::sticky_prompt,
                    true,
                    true,
                    WriteMode::Debounced,
                    p,
                    cx,
                ))
                .child(self.flag_row(
                    crate::shell_ui::NEW_IN_CWD_KEY,
                    "shell-new-in-cwd",
                    t(locale, Msg::NewInCwd),
                    crate::shell_ui::new_in_cwd,
                    true,
                    true,
                    WriteMode::Debounced,
                    p,
                    cx,
                ))
                .child(form_row_stacked(
                    "Directory and prompt marks",
                    Some(
                        "off until you add a few lines to your shell; NekoTerm never changes it"
                            .into(),
                    ),
                    compact_button(
                        "shell-setup-open",
                        "Set up shell integration...",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|_this, _e, _w, cx| {
                            cx.emit(AppRequest::Open(DialogKind::ShellSetup))
                        }),
                    ),
                    p,
                ))
                .child(search::scoped_title(
                    SettingsSection::Shell,
                    "local",
                    t(locale, Msg::LocalShellSection),
                    p,
                ))
                .child(self.setting_row_stacked(
                    "default_shell",
                    form_row_stacked(
                        t(locale, Msg::ShellLabel),
                        Some("Choosing a shell also sets its arguments".into()),
                        shell_col,
                        p,
                    ),
                    p,
                    cx,
                ))
                .child(self.setting_row(
                    "default_shell_args",
                    form_row(t(locale, Msg::ShellArgsLabel), None, args_col, p),
                    p,
                    cx,
                )),
            _ => {
                let mouse_preset = MousePreset::of(&self.s);
                let mouse_preset_segs: Vec<crate::ui::widgets::Seg> = vec![
                    segment(
                        "mouse-wt",
                        "Windows Terminal",
                        mouse_preset == MousePreset::WindowsTerminal,
                        p,
                        cx.listener(|this, _e, _w, cx| {
                            this.apply_mouse_preset(MousePreset::WindowsTerminal, cx);
                        }),
                    ),
                    segment(
                        "mouse-putty",
                        "PuTTY",
                        mouse_preset == MousePreset::PuTTY,
                        p,
                        cx.listener(|this, _e, _w, cx| {
                            this.apply_mouse_preset(MousePreset::PuTTY, cx);
                        }),
                    ),
                ];
                let mut mouse_preset_row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(segmented("mouse-preset", p, mouse_preset_segs));
                if mouse_preset == MousePreset::Custom {
                    mouse_preset_row = mouse_preset_row.child(
                        div()
                            .id("mouse-custom-pill")
                            .flex_none()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(R_CONTROL))
                            .bg(hsla(p.panel))
                            .border_1()
                            .border_color(hsla(p.border))
                            .text_size(srem(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child("Custom")
                            .tooltip(crate::ui::tooltip::tooltip(
                                "Copy on select and Right-click are set independently.",
                                *p,
                            )),
                    );
                }
                // The preset writes the Settings value of copy_on_select (profile-scoped) and of
                // ui.right_click (global only): say when the default profile overrides the first.
                let mouse_preset_row = div().flex().flex_col().child(mouse_preset_row).children(
                    self.row_layer_note("copy_on_select", cx).map(|_| {
                        div()
                            .debug_selector(|| "profile-note:mouse-preset".to_string())
                            .pt(px(2.0))
                            .text_size(srem(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("Copy on select: the default profile sets its own value for local tabs, so the preset changes only the Settings value (see below). Right-click is not part of profiles and always applies.")
                    }),
                );
                page
            .child(search::scoped_title(SettingsSection::Terminal, "mouse", "Mouse and clipboard", p))
            .child(self.setting_row(
                "scrollback_lines",
                form_row(
                    t(locale, Msg::ScrollbackLines),
                    Some("0 to 1,000,000".into()),
                    self.scrollback.clone(),
                    p,
                ),
                p,
                cx,
            ))
            .child(form_row_stacked(
                "Mouse preset",
                Some("Sets the two rows below, the automatic copy and Right-click, together.".into()),
                mouse_preset_row,
                p,
            ))
            .child(self.bool_row("copy_on_select", "copy-on-select", t(locale, Msg::CopyOnSelect), |s| s.copy_on_select, |s, v| s.copy_on_select = v, p, cx))
            .child(self.bool_row(crate::paste_confirm::KEY, "paste-confirm", t(locale, Msg::PasteConfirm), crate::paste_confirm::enabled, crate::paste_confirm::set_enabled, p, cx))
            .child(self.setting_row_stacked(
                "ui.right_click",
                form_row_stacked(
                    t(locale, Msg::RightClick),
                    Some("Menu: right click opens a menu with Copy, Paste, Search the web and more (Shift+right-click while a full-screen program uses the mouse). Copy / paste: with a selection, right click copies it and clears the selection; with none, it pastes".into()),
                    segmented("right-click", p, rc_segs),
                    p,
                ),
                p,
                cx,
            ))
            .child(self.setting_row_stacked(
                "ui.bell",
                form_row_stacked(
                    "Bell",
                    Some(
                        crate::bell::audible_note(crate::bell::HAS_SOUND)
                            .unwrap_or(
                                "Visual flashes the pane; Audible plays the system alert sound",
                            )
                            .into(),
                    ),
                    segmented("bell-mode", p, bell_segs),
                    p,
                ),
                p,
                cx,
            ))
            .child(self.advanced_fold(SettingsSection::Terminal, vec![
                (self.setting_row_stacked(
                crate::notifications::KEY,
                form_row_stacked(
                    "Terminal notifications",
                    Some("Show a toast for OSC 9, 777 or 99 escape notifications. Background tabs notifies only when the pane is unfocused or the window is inactive".into()),
                    segmented("notifications-mode", p, notif_segs),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                (self.bool_row(crate::inband_ui::SETTING_KEY, "inband-transfers", "In-band file transfers (ZMODEM, XMODEM, YMODEM, trzsz)", crate::inband_ui::enabled, crate::inband_ui::set_enabled, p, cx)).into_any_element(),
                (self.setting_row(
                crate::appearance::TERMINAL_GRAPHICS_KEY,
                form_row(
                    "Inline images",
                    Some("Pictures sent by programs (Kitty, iTerm2, Sixel)".into()),
                    flag_box(
                        crate::appearance::TERMINAL_GRAPHICS_KEY,
                        "terminal-graphics",
                        "Show them in the terminal",
                        crate::appearance::terminal_graphics,
                        true,
                        true,
                        WriteMode::Debounced,
                        &self.s,
                        p,
                        cx,
                    ),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                (self.setting_row(
                crate::app::ui_keys::TRIGGERS,
                form_row(
                    t(locale, Msg::TriggersLabel),
                    Some(t(locale, Msg::TriggersHint).into()),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(srem(T_SMALL))
                                .text_color(hsla(p.text_dim))
                                .child(format!("{trigger_count} rule(s)")),
                        )
                        .child(button(
                            "triggers-manage",
                            t(locale, Msg::TriggersManageBtn),
                            ButtonKind::Secondary,
                            true,
                            p,
                            cx.listener(|_this, _e, _w, cx| {
                                cx.emit(AppRequest::Open(DialogKind::Triggers))
                            }),
                        )),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                (self.setting_row_stacked(
                crate::osc52::KEY,
                form_row_stacked(
                    "Clipboard access (OSC 52)",
                    Some("Write only lets programs such as tmux or Neovim copy text to the clipboard without ever letting remote programs read from it".into()),
                    segmented("osc52-mode", p, osc52_segs),
                    p,
                ),
                p,
                cx,
            )).into_any_element(),
                (self.check_row(
                crate::app::ui_keys::SSH_RESOURCE_BAR,
                checkbox(
                    "ssh-resource-bar",
                    t(locale, Msg::SshResourceBarLabel),
                    ssh_bar_on,
                    true,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        let next = !crate::app::extra_bool(&this.s, crate::app::ui_keys::SSH_RESOURCE_BAR)
                            .unwrap_or(false);
                        this.queue(
                            crate::app::ui_keys::SSH_RESOURCE_BAR,
                            move |s| {
                                if next {
                                    s.extra.insert(
                                        crate::app::ui_keys::SSH_RESOURCE_BAR.to_string(),
                                        true.into(),
                                    );
                                } else {
                                    s.extra.remove(crate::app::ui_keys::SSH_RESOURCE_BAR);
                                }
                            },
                            cx,
                        );
                        this.flush(cx);
                    }),
                ),
                p,
                cx,
            )).into_any_element(),
                ({
                use crate::tmux_ui::TmuxCcMode;
                let tmux_mode = crate::tmux_ui::mode(&self.s);
                let tmux_segs = [
                    (TmuxCcMode::Off, "Off", 0usize),
                    (TmuxCcMode::Ask, "Ask", 1usize),
                    (TmuxCcMode::Auto, "Auto", 2usize),
                ]
                .into_iter()
                .map(|(m, label, idx)| {
                    segment(
                        ("tmux-cc-mode", idx),
                        label,
                        tmux_mode == m,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.queue(
                                crate::tmux_ui::SETTING_KEY,
                                move |s| crate::tmux_ui::set_mode(s, m),
                                cx,
                            );
                            this.flush(cx);
                        }),
                    )
                })
                .collect();
                self.setting_row_stacked(
                    crate::tmux_ui::SETTING_KEY,
                    form_row_stacked(
                        "tmux control mode",
                        Some(crate::tmux_ui::MODE_HELP.into()),
                        segmented("tmux-cc-mode", p, tmux_segs),
                        p,
                    ),
                    p,
                    cx,
                )
            }).into_any_element(),
            ], p, cx))
            }
        }
    }

    /// The Prod Shield rows, drawn on the Connections page under the environment labels that make a
    /// pane Production: the two switches, and the rarely changed rows for the page's Advanced fold.
    fn prod_shield_rows(
        &mut self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> (Vec<AnyElement>, Vec<AnyElement>) {
        let shown = vec![
            ({
                let fw_on = crate::prod_shield::firewall_enabled(&self.s);
                self.check_row(
                    crate::prod_shield::FIREWALL_KEY,
                    checkbox(
                        "prod-shield-firewall",
                        "Confirm destructive commands on Production panes",
                        fw_on,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            let next = !crate::prod_shield::firewall_enabled(&this.s);
                            this.queue(
                                crate::prod_shield::FIREWALL_KEY,
                                move |s| crate::prod_shield::set_firewall_enabled(s, next),
                                cx,
                            );
                            this.flush(cx);
                        }),
                    ),
                    p,
                    cx,
                )
            })
            .into_any_element(),
            ({
                let lock_on = crate::prod_shield::sftp_lock_enabled(&self.s);
                self.check_row(
                    crate::prod_shield::SFTP_LOCK_KEY,
                    checkbox(
                        "prod-shield-sftp-lock",
                        "Protect Production SFTP deletes, overwrites, and edits",
                        lock_on,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            let next = !crate::prod_shield::sftp_lock_enabled(&this.s);
                            this.queue(
                                crate::prod_shield::SFTP_LOCK_KEY,
                                move |s| crate::prod_shield::set_sftp_lock_enabled(s, next),
                                cx,
                            );
                            this.flush(cx);
                        }),
                    ),
                    p,
                    cx,
                )
            })
            .into_any_element(),
        ];
        let advanced = vec![
            ({
                let col = self.prod_rules_control(p, cx);
                self.setting_row_stacked(
                    crate::prod_shield::CUSTOM_RULES_KEY,
                    form_row_stacked(
                        "Extra blocked command patterns",
                        Some("Commands containing one of these (any capitals) ask for confirmation on Production panes. Up to 64".into()),
                        col,
                        p,
                    ),
                    p,
                    cx,
                )
            }).into_any_element(),
            ({
                use crate::prod_shield::BroadcastGuardMode;
                let guard = crate::prod_shield::broadcast_guard(&self.s);
                let guard_segs = [
                    (BroadcastGuardMode::Confirm, "Ask before mixing", 0usize),
                    (BroadcastGuardMode::Block, "Block mixing", 1usize),
                    (BroadcastGuardMode::Off, "Off", 2usize),
                ]
                .into_iter()
                .map(|(m, label, idx)| {
                    segment(
                        ("prod-bcast-guard", idx),
                        label,
                        guard == m,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.queue(
                                crate::prod_shield::BROADCAST_GUARD_KEY,
                                move |s| crate::prod_shield::set_broadcast_guard(s, m),
                                cx,
                            );
                            this.flush(cx);
                        }),
                    )
                })
                .collect();
                self.setting_row_stacked(
                    crate::prod_shield::BROADCAST_GUARD_KEY,
                    form_row_stacked(
                        "Cross-environment broadcast guard",
                        Some("Guards broadcast typing when Production and non-Production panes are mixed".into()),
                        segmented("prod-bcast-guard-mode", p, guard_segs),
                        p,
                    ),
                    p,
                    cx,
                )
            }).into_any_element(),
        ];
        (shown, advanced)
    }

    fn render_themes(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let themes = crate::app::themes(cx);
        let active = self.s.theme_id.clone();
        let mut list = div()
            .flex()
            .flex_col()
            .w(px(220.0))
            .flex_none()
            .gap(px(1.0));
        prune_rows(&mut self.theme_rows, themes.iter().map(|t| t.id.as_str()));
        if let Some(id) = self
            .focus_theme
            .take_if_shown(themes.iter().map(|t| t.id.as_str()))
        {
            self.focus_now = self.theme_rows.get(&id).cloned();
            if self.focus_now.is_none() {
                // Its handle is made below; ask again on the next frame.
                self.focus_theme.set(id);
                cx.notify();
            }
        }
        for t in themes.iter() {
            let id = t.id.clone();
            let handle = self
                .theme_rows
                .entry(id.clone())
                .or_insert_with(|| cx.focus_handle())
                .clone();
            let sel = id == self.pick.chosen();
            let light = is_light(t);
            let name = if t.id == active {
                format!("{} (active)", t.name)
            } else {
                t.name.clone()
            };
            let dim = if sel { p.selected_text } else { p.text_dim };
            let row = div()
                .id(gpui::ElementId::Name(format!("theme-{}", t.id).into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if sel { p.selected } else { p.raised }))
                .text_size(srem(T_BODY))
                .bg(hsla(if sel { p.selected } else { p.raised }))
                .text_color(hsla(if sel { p.selected_text } else { p.text }))
                .track_focus(&handle)
                .tab_index(0)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _e, _w, cx| this.preview_theme(id.clone(), cx)))
                .child(div().flex_1().min_w(px(0.0)).truncate().child(name))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.0))
                        .text_size(srem(T_CAPTION))
                        .text_color(hsla(dim))
                        .child(theme_pick::appearance_icon(light))
                        .child(theme_pick::appearance_word(light)),
                );
            list = list.child(crate::ui::widgets::focus_ring_edge(row, p));
        }
        let shown = (!themes.is_empty())
            .then(|| crate::appearance::find_theme(&themes, self.pick.chosen()).clone());
        if let Some(ref t) = shown
            && t.id != self.pick.chosen()
        {
            self.pick.follow(&t.id);
        }
        self.te_sync(shown.as_ref(), cx);
        let cur = shown.map(|t| self.te_shown(t));
        let mut right = div().flex().flex_col().flex_1().min_w(px(0.0)).gap(px(8.0));
        // A slot of three lines whatever it says, so choosing a theme does not move what is below.
        let tab_theme = cx
            .try_global::<crate::app::TabThemeOverride>()
            .and_then(|g| g.0.clone());
        right = right.child(crate::ui::widgets::message_slot(
            Some((
                themes_hint(self.pick.pending(&self.s.theme_id), tab_theme.as_deref()).into(),
                p.text_dim,
            )),
            3,
        ));
        if let Some(t) = cur {
            let m = theme_preview_model(&t);
            let builtin = t.is_builtin();
            let mut strip = div().flex().flex_row().flex_wrap().gap(px(2.0));
            strip = strip.child(
                div()
                    .size(px(18.0))
                    .bg(hsla(m.background))
                    .border_1()
                    .border_color(hsla(p.border)),
            );
            strip = strip.child(
                div()
                    .size(px(18.0))
                    .bg(hsla(m.foreground))
                    .border_1()
                    .border_color(hsla(p.border)),
            );
            for c in m.ansi {
                // Every swatch has an edge: a colour equal to the dialog's ground (white on NekoTerm
                // Light) is otherwise not there at all.
                strip = strip.child(
                    div()
                        .size(px(18.0))
                        .bg(hsla(c))
                        .border_1()
                        .border_color(hsla(p.border)),
                );
            }
            let mut preview_in_force = Self::preview_in_force(&self.s, cx);
            let (preview_img, local_failed) =
                self.preview_image(preview_in_force.picture_failed, cx);
            preview_in_force.picture_failed |= local_failed;
            let preview_spec =
                preview::PreviewSpec::in_force(&self.s, &t, &self.fonts, preview_in_force);
            let sample =
                preview::render_terminal_preview_compact(&preview_spec, p, preview_img.as_ref());
            right = right
                .child(div().text_size(srem(T_HEADING)).child(t.name.clone()))
                .child(strip)
                .child(sample);
            if let Some(w) = m.warning {
                right = right.child(message(w, p.warn));
            }
            let can_edit = !builtin;
            right = right.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.0))
                    // Apply for a previewed theme is in the footer, in the row with Close.
                    .child(button(
                        "theme-dup",
                        "Duplicate",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|this, _e, _w, cx| this.duplicate_selected(cx)),
                    ))
                    .child(button(
                        "theme-rename",
                        "Rename",
                        ButtonKind::Secondary,
                        can_edit,
                        p,
                        cx.listener(|this, _e, _w, cx| this.rename_selected(cx)),
                    ))
                    .child(button(
                        "theme-delete",
                        "Delete",
                        ButtonKind::Danger,
                        can_edit,
                        p,
                        cx.listener(|this, _e, _w, cx| this.delete_selected(cx)),
                    )),
            );
            if builtin {
                right = right.child(
                    div()
                        .text_size(srem(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child("Built-in themes are read-only. Duplicate one to edit its colours and name."),
                );
            }
            if let Some(editor) = self.render_theme_editor(p, cx) {
                right = right.child(editor);
            }
            right = right
                .child(section_title("Export the selected theme", p))
                .child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(self.export_path.clone()),
                        )
                        .child(button(
                            "theme-export-browse",
                            "Browse...",
                            ButtonKind::Secondary,
                            true,
                            p,
                            cx.listener(|this, _e, _w, cx| this.browse_export(cx)),
                        ))
                        .child(button(
                            "theme-export",
                            "Export",
                            ButtonKind::Secondary,
                            true,
                            p,
                            cx.listener(|this, _e, _w, cx| this.export_selected(cx)),
                        )),
                );
        }
        right = right.child(section_title("Import", p)).child(
            div()
                .flex()
                .gap(px(6.0))
                .child(div().flex_1().child(self.import_path.clone()))
                .child(button(
                    "theme-browse",
                    "Browse...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|this, _e, _w, cx| this.browse_import(cx)),
                ))
                .child(button(
                    "theme-import",
                    "Import",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|this, _e, _w, cx| {
                        let p = this.import_path.read(cx).text().trim().to_string();
                        this.import_from(p.into(), cx);
                    }),
                )),
        );
        if let Some((ok, m)) = &self.themes_msg {
            right = right.child(message(m.clone(), if *ok { p.ok } else { p.danger }));
        }
        div()
            .flex()
            .flex_row()
            .gap(px(14.0))
            .child(list)
            .child(right)
    }

    fn action_title(&self, a: &Action) -> String {
        if let Some(id) = a.quick_command_id() {
            return match self.quick_commands_meta.as_ref().and_then(|m| m.get(id)) {
                Some(q) => format!("Run quick command \"{}\"", display_text(&q.name, 60)),
                None => format!("Run quick command ({})", display_text(id, 24)),
            };
        }
        a.title()
    }

    /// The name of a keybinding row. An action that opens a bookmark or runs a quick command shows
    /// its title/name (or that it is missing) with secondary context. All of it is untrusted text.
    fn row_title(&self, a: &Action, p: &Palette) -> Div {
        let flag = self.keymap.terminal_flag(a).map(|_| {
            div()
                .text_size(srem(T_CAPTION))
                .text_color(hsla(p.warn))
                .child("a key terminal programs use")
        });
        if let Some(id) = a.quick_command_id() {
            let (name, sub) = match self.quick_commands_meta.as_ref().map(|m| m.get(id)) {
                None => (
                    "Run quick command".to_string(),
                    format!("id {}", display_text(id, 60)),
                ),
                Some(Some(q)) => {
                    let sub = if !q.folder.is_empty() {
                        format!("folder: {}", display_text(&q.folder, 40))
                    } else if !q.description.is_empty() {
                        display_text(&q.description, 60)
                    } else {
                        "Quick command".to_string()
                    };
                    (
                        format!("Run quick command \"{}\"", display_text(&q.name, 60)),
                        sub,
                    )
                }
                Some(None) => (
                    "Run quick command (missing command)".to_string(),
                    format!("id {}", display_text(id, 60)),
                ),
            };
            return div()
                .flex_1()
                .min_w(px(0.0))
                .child(name)
                .child(
                    div()
                        .text_size(srem(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(sub),
                )
                .children(flag);
        }
        let Some(id) = a.bookmark_id() else {
            return div()
                .flex_1()
                .min_w(px(0.0))
                .child(display_text(&a.title(), 80))
                .children(flag);
        };
        let name = match self.bookmarks.as_ref().map(|m| m.get(id)) {
            None => "Open bookmark".to_string(),
            Some(Some(Some(i))) => format!("Open bookmark \"{}\"", display_text(&i.title, 60)),
            Some(_) => "Open bookmark (missing bookmark)".to_string(),
        };
        div()
            .flex_1()
            .min_w(px(0.0))
            .child(name)
            .child(
                div()
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!("id {}", display_text(id, 60))),
            )
            .children(flag)
    }

    fn render_key_row(
        &self,
        a: Action,
        overrides: &BTreeMap<String, String>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = a.text();
        let capturing = self.key_edit.is_capturing(&a);
        let shown = page_plan::shown_key(&self.keymap, &a);
        let label = if capturing {
            "Press keys...".to_string()
        } else {
            shown.chord.clone().unwrap_or_else(|| "unbound".into())
        };
        // A chord that belongs to another action says whose, under it.
        let via = if capturing { None } else { shown.via };
        let changed = overrides.contains_key(&id);
        let (a_change, a_reset) = (a.clone(), a.clone());
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .py(px(2.0))
            .child(self.row_title(&a, p))
            .child(
                div()
                    .w(px(150.0))
                    .text_color(hsla(if capturing { p.accent_fg } else { p.text }))
                    .child(label)
                    .children(via.map(|v| {
                        div()
                            .text_size(srem(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(v)
                    })),
            )
            .child(
                button(
                    gpui::ElementId::Name(format!("key-change-{id}").into()),
                    if capturing { "Cancel" } else { "Change" },
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(move |this, _e, w, cx| {
                        w.focus(&this.focus);
                        this.key_edit.toggle_capture(a_change.clone());
                        this.key_msg = None;
                        cx.notify();
                    }),
                )
                .debug_selector({
                    let id = id.clone();
                    move || format!("key-change-{id}")
                }),
            )
            .child(
                button(
                    gpui::ElementId::Name(format!("key-reset-{id}").into()),
                    if a.quick_command_id().is_some() {
                        "Unbind"
                    } else {
                        "Reset"
                    },
                    ButtonKind::Ghost,
                    changed,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.keymap.reset(&a_reset);
                        this.key_edit = KeyEdit::Idle;
                        this.key_msg = None;
                        this.persist_keymap(None, cx);
                    }),
                )
                .debug_selector(move || format!("key-reset-{id}")),
            )
    }

    /// The "Advanced" fold at the end of a page: a bar with how many settings are inside, closed
    /// until clicked (it remembers nothing: closed again when the page is left). The rows are
    /// the rarely changed ones of the page; a search hit on one opens the fold.
    fn advanced_fold(
        &self,
        section: SettingsSection,
        rows: Vec<AnyElement>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = page_plan::FoldId::Advanced(section);
        let open = self.folds.is_open(id, false);
        let n = rows.len();
        let mut col = div().flex().flex_col().child(
            crate::ui::widgets::collapsible_header(
                "advanced-fold",
                "Advanced",
                Some(page_plan::advanced_summary(section, n).into()),
                open,
                p,
                cx.listener(move |this, _e, _w, cx| {
                    this.folds.toggle(id, false);
                    this.folds_gen = this.folds_gen.wrapping_add(1);
                    cx.notify();
                }),
            )
            .debug_selector(|| "advanced-fold".to_string()),
        );
        if open {
            // The scope of the rows inside, once; a row that differs says so itself.
            if let Some(tag) = page_plan::section_scope_of(section, "advanced") {
                col = col.child(
                    div()
                        .pl(px(4.0))
                        .text_size(srem(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(tag.label()),
                );
            }
            col = col.children(rows);
        }
        col
    }

    /// The bar of a fold of the Keybindings page: arrow, area name and how many rows it holds.
    /// A click opens or closes it, except while the filter is in use (every match is open).
    fn fold_header(
        &self,
        sec: page_plan::KeySection,
        first: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = sec.id;
        crate::ui::widgets::collapsible_header(
            gpui::ElementId::Name(format!("key-fold-{}", sec.title).into()),
            sec.title,
            Some(format!("{}", sec.count).into()),
            sec.open,
            p,
            cx.listener(move |this, _e, _w, cx| {
                // While the filter has text every match is open: a click would look dead.
                if !this.kb_filter.read(cx).text().is_empty() {
                    return;
                }
                // A key being captured on a row that is about to be hidden ends.
                this.clear_key_edit();
                this.folds.toggle(id, first);
                this.folds_gen = this.folds_gen.wrapping_add(1);
                cx.notify();
            }),
        )
        .debug_selector(move || format!("key-fold-{}", sec.title))
    }

    fn ensure_keys_cache(&mut self, cx: &App) {
        let query = self.kb_filter.read(cx).text().to_string();
        let bookmarks = &self.bookmarks;
        let quick_commands_meta = &self.quick_commands_meta;
        let keymap = &self.keymap;
        let quick_commands_list = &self.quick_commands_list;
        let folds = &self.folds;
        self.keys_cache.sync(
            self.keymap_gen,
            self.quick_meta_gen,
            self.bookmarks_gen,
            self.folds_gen,
            &query,
            keymap,
            quick_commands_list,
            folds,
            &|id| {
                bookmarks
                    .as_ref()
                    .and_then(|m| m.get(id))
                    .and_then(|entry| entry.as_ref())
                    .map(|trust| trust.title.clone())
            },
            &|a| {
                if let Some(id) = a.quick_command_id() {
                    return match quick_commands_meta.as_ref().and_then(|m| m.get(id)) {
                        Some(q) => format!("Run quick command: {}", display_text(&q.name, 60)),
                        None => format!("Run quick command (removed: {})", display_text(id, 40)),
                    };
                }
                a.bookmark_id()
                    .and_then(|id| bookmarks.as_ref()?.get(id)?.as_ref())
                    .map(|t| format!("Open bookmark: {}", t.title))
                    .unwrap_or_else(|| a.title())
            },
        );
    }

    fn render_keys(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        self.ensure_keys_cache(cx);
        let mut col = div().flex().flex_col().gap(px(1.0));
        col = col.child(div().text_size(srem(T_SMALL)).text_color(hsla(p.text_dim)).pb(px(6.0)).child("Choose Change, then press the new key combination. Esc cancels; Backspace or Delete unbinds."));
        for c in self.keymap.conflicts() {
            col = col.child(message(
                format!(
                    "Conflict: \"{}\" and \"{}\" both use {}; neither runs until one is changed.",
                    display_text(&self.action_title(&c.0), 60),
                    display_text(&self.action_title(&c.1), 60),
                    c.2.pretty()
                ),
                p.danger,
            ));
        }
        if let Some(m) = &self.key_msg {
            col = col.child(message(
                m.clone(),
                if matches!(self.key_edit, KeyEdit::Conflict(_)) {
                    p.warn
                } else {
                    p.text_dim
                },
            ));
        }
        if matches!(self.key_edit, KeyEdit::WarnTerminal { .. }) {
            col = col.child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .py(px(4.0))
                    .child(
                        button(
                            "key-anyway",
                            "Bind anyway",
                            ButtonKind::Danger,
                            true,
                            p,
                            cx.listener(|this, _e, _w, cx| this.bind_anyway(cx)),
                        )
                        .debug_selector(|| "key-anyway".to_string()),
                    )
                    .child(button(
                        "key-cancel-warn",
                        "Cancel",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|this, _e, _w, cx| {
                            this.key_edit = KeyEdit::Idle;
                            this.key_msg = None;
                            cx.notify();
                        }),
                    )),
            );
        }
        if let KeyEdit::Conflict(c) = &self.key_edit {
            let other = self.action_title(&c.other);
            col = col.child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .py(px(4.0))
                    .child(button(
                        "key-replace",
                        format!("Replace (unbinds \"{other}\")"),
                        ButtonKind::Primary,
                        true,
                        p,
                        cx.listener(|this, _e, _w, cx| this.replace_conflict(cx)),
                    ))
                    .child(
                        button(
                            "key-keep",
                            "Keep old",
                            ButtonKind::Secondary,
                            true,
                            p,
                            cx.listener(|this, _e, _w, cx| {
                                this.key_edit = KeyEdit::Idle;
                                this.key_msg = None;
                                cx.notify();
                            }),
                        )
                        .debug_selector(|| "key-keep".to_string()),
                    ),
            );
        }
        for (i, pr) in self.keymap.problems().iter().enumerate() {
            let key = pr.key.clone();
            let over = pr.over_limit;
            let text = if over > 0 {
                display_text(&pr.reason, 160)
            } else {
                format!(
                    "Not applied, kept as stored: \"{}\" = \"{}\" ({}).",
                    display_text(&pr.key, 70),
                    display_text(&pr.value, 30),
                    display_text(&pr.reason, 120)
                )
            };
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().min_w(px(0.0)).child(message(text, p.warn)));
            if over > 0 {
                row = row.child(button(
                    gpui::ElementId::Name(format!("key-problem-remove-all-{i}").into()),
                    format!("Remove all {over}"),
                    ButtonKind::Ghost,
                    true,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.keymap.remove_over_limit();
                        this.key_edit = KeyEdit::Idle;
                        this.key_msg = None;
                        this.persist_keymap(None, cx);
                    }),
                ));
            } else {
                row = row.child(button(
                    gpui::ElementId::Name(format!("key-problem-remove-{i}").into()),
                    "Remove",
                    ButtonKind::Ghost,
                    true,
                    p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.keymap.remove_problem(&key);
                        this.key_edit = KeyEdit::Idle;
                        this.key_msg = None;
                        this.persist_keymap(None, cx);
                    }),
                ));
            }
            col = col.child(row);
        }
        let hidden = self.keymap.problem_count() - self.keymap.problems().len();
        if hidden > 0 {
            col = col.child(message(
                format!(
                    "{hidden} more stored keybindings were not applied; they are kept as stored."
                ),
                p.warn,
            ));
        }
        let has_overrides = !self.keys_cache.overrides.is_empty();
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .py(px(6.0))
                .child(div().flex_1().min_w(px(0.0)).child(self.kb_filter.clone()))
                // On the filter line, so the rows below keep their place.
                .child(
                    search::page_sync_caption(sync_tag::SyncedPage::Keybindings, p)
                        .flex_none()
                        .whitespace_nowrap(),
                )
                .child(button(
                    "key-reset-all",
                    "Reset all to defaults",
                    ButtonKind::Secondary,
                    has_overrides,
                    p,
                    cx.listener(|this, _e, _w, cx| this.ask_reset_all_keybindings(cx)),
                )),
        );

        if self.keys_cache.groups.is_empty() && self.keys_cache.quick_rows.is_empty() {
            col = col.child(message("No shortcuts match.", p.text_dim));
        }
        for (i, sec) in self.keys_cache.sections.iter().enumerate() {
            col = col.child(self.fold_header(*sec, i == 0, p, cx));
            if sec.open {
                let actions: &[Action] = match sec.id {
                    page_plan::FoldId::KeyQuick => &self.keys_cache.quick_rows,
                    page_plan::FoldId::KeyGroup(_) => self
                        .keys_cache
                        .groups
                        .get(i)
                        .map_or(&[][..], |(_, a)| a.as_slice()),
                    page_plan::FoldId::Advanced(_) => &[],
                };
                for a in actions {
                    col = col.child(self.render_key_row(
                        a.clone(),
                        &self.keys_cache.overrides,
                        p,
                        cx,
                    ));
                }
            }
        }
        col
    }

    /// Where the saved passwords are, a button to look in the system keychain (it can ask for an
    /// unlock, so it is never done on its own), and a button to move them to the chosen storage.
    /// One lasting line while saved passwords of deleted bookmarks could not be removed from the
    /// system keychain yet (it was not running or not answering), with a Retry.
    fn render_keychain_pending(&mut self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        let n = self.s.keychain_purge_pending.len();
        if n == 0 {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .child(message(
                    keychain_pending_text(n, nekoterm_core::platform::keychain_names()),
                    p.warn,
                ))
                .child(compact_button(
                    "retry-keychain-purge",
                    "Retry",
                    ButtonKind::Secondary,
                    !self.move_op.is_running() && !self.keychain_checking,
                    p,
                    cx.listener(|this, _e, _w, cx| this.retry_keychain_purge(cx)),
                ))
                .child(compact_button(
                    "forget-keychain-purge",
                    "Forget these",
                    ButtonKind::Secondary,
                    !self.move_op.is_running() && !self.keychain_checking,
                    p,
                    cx.listener(|this, _e, _w, cx| this.forget_keychain_purge(cx)),
                )),
        )
    }

    fn forget_keychain_purge(&mut self, cx: &mut Context<Self>) {
        if !self.move_op.begin() {
            return;
        }
        with_store(
            cx,
            |svc| {
                svc.store()
                    .forget_keychain_purge()
                    .map_err(|e| e.to_string())
            },
            |this, r, cx| {
                this.move_op.finish();
                if !matches!(r, Some(Ok(()))) {
                    this.toast(ToastLevel::Error, "Could not forget them.", cx);
                }
                cx.notify();
            },
        );
    }

    fn retry_keychain_purge(&mut self, cx: &mut Context<Self>) {
        if !self.move_op.begin() {
            return;
        }
        with_store(
            cx,
            |svc| {
                svc.store()
                    .retry_keychain_purge()
                    .map_err(|e| e.to_string())
            },
            |this, r, cx| {
                this.move_op.finish();
                let (level, text) = match r {
                    Some(Ok(0)) => (
                        ToastLevel::Success,
                        format!(
                            "The old copies in {} were removed.",
                            secrets_where::store_name(
                                nekoterm_store::secrets::BackendKind::Keychain,
                                nekoterm_core::platform::keychain_names()
                            )
                        ),
                    ),
                    Some(Ok(n)) => (
                        ToastLevel::Warning,
                        keychain_pending_text(n, nekoterm_core::platform::keychain_names()),
                    ),
                    Some(Err(e)) => (
                        ToastLevel::Error,
                        format!(
                            "Could not remove them from {}: {e}",
                            secrets_where::store_name(
                                nekoterm_store::secrets::BackendKind::Keychain,
                                nekoterm_core::platform::keychain_names()
                            )
                        ),
                    ),
                    None => (ToastLevel::Error, "Could not try again.".to_string()),
                };
                this.toast(level, text, cx);
                cx.notify();
            },
        );
    }

    fn render_secrets_where(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let chosen =
            secrets_where::chosen_backend(self.s.secret_backend, self.s.secret_backend_resolved);
        let mut col = div().flex().flex_col().gap(px(6.0));
        match &self.secrets_where {
            None => col = col.child(message("Looking for saved passwords...", p.text_dim)),
            Some(SecretsWhere {
                locations: Err(why),
                ..
            }) => {
                col = col.child(message(
                    format!("Could not tell where the saved passwords are: {why}"),
                    p.warn,
                ))
            }
            Some(SecretsWhere {
                locations: Ok(l),
                keychain_checked,
                ..
            }) => {
                let checked =
                    effective_keychain_checked(*keychain_checked, self.keychain_check_stale);
                let offer = secrets_where::move_offer(l, chosen, checked);
                let away = offer.is_some();
                let names = nekoterm_core::platform::keychain_names();
                col = col.child(message(
                    secrets_where::describe_locations(
                        l,
                        chosen,
                        checked,
                        self.keychain_result_old,
                        names,
                    ),
                    if away { p.warn } else { p.text_dim },
                ));
                let temporary = crate::app::is_temporary(cx);
                if !checked && !temporary {
                    col = col.child(compact_button(
                        "check-keychain",
                        secrets_where::check_label(nekoterm_core::platform::keychain_names()),
                        ButtonKind::Secondary,
                        !self.move_op.is_running() && !self.keychain_checking,
                        p,
                        cx.listener(|this, _e, _w, cx| {
                            if !this.keychain_checking {
                                this.load_secrets_where(true, cx);
                            }
                        }),
                    ));
                }
                if let Some(offer) = offer.filter(|_| !temporary) {
                    let target = offer.target;
                    let busy = self.move_op.is_running() || self.keychain_checking;
                    col = col.child(compact_button(
                        "move-secrets",
                        secrets_where::move_label(&offer),
                        ButtonKind::Secondary,
                        !busy,
                        p,
                        cx.listener(move |this, _e, _w, cx| this.move_saved_passwords(target, cx)),
                    ));
                }
            }
        }
        col
    }

    fn render_secrets(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let cur = self.s.secret_backend;
        let seg = |id: &'static str,
                   label: String,
                   v: SecretBackendChoice,
                   cx: &mut Context<Self>| {
            segment(id, label, cur == v, p, cx.listener(move |this, _e, _w, cx| {
                if crate::app::is_temporary(cx) {
                    // The temporary profile keeps its secrets in memory only; never the OS keychain.
                    this.toast(ToastLevel::Warning, "The temporary data folder always uses the in-memory vault; the storage cannot be changed.", cx);
                    return;
                }
                if this.move_op.is_running() {                    this.toast(ToastLevel::Info, "Wait for the move of the saved passwords to finish before changing the storage.", cx);                    return;                }
                this.queue("secret_backend", move |s| s.secret_backend = v, cx);
                this.flush(cx);
                this.secrets_stale = true;
            }))
        };
        let segs = vec![
            seg(
                "sb-auto",
                "Automatic".to_string(),
                SecretBackendChoice::Auto,
                cx,
            ),
            seg(
                "sb-keychain",
                secrets_where::store_choice_label(nekoterm_store::secrets::BackendKind::Keychain),
                SecretBackendChoice::Keychain,
                cx,
            ),
            seg(
                "sb-vault",
                secrets_where::store_choice_label(nekoterm_store::secrets::BackendKind::Vault),
                SecretBackendChoice::Vault,
                cx,
            ),
        ];
        // Hosts allowed trusted X11 forwarding: each bound to the host key it was allowed for.
        let key_holder = crate::app::services(cx);
        let ephemeral;
        let trust_key = match &key_holder {
            Some(svc) => svc.trust_key(),
            None => {
                ephemeral = crate::binding_trust::TrustKey::ephemeral();
                &ephemeral
            }
        };
        let recs = crate::x11::records(&self.s, trust_key);
        let hosts = self.render_trusted_host_list(
            &recs,
            crate::x11::parse_record,
            trust_key,
            "None. NekoTerm asks before the first trusted X11 forward to each host.",
            "x11-revoke",
            Self::revoke_x11_host,
            p,
            cx,
        );
        // Pinned certificates (RDP, VNC): one row per stored entry; a damaged entry has a row too.
        let mut pins = div().flex().flex_col().gap(px(4.0));
        match crate::rdp_pins::rows(&self.s) {
            Err(e) => pins = pins.child(message(display_text(&e, 240), p.warn)),
            Ok(rows) if rows.is_empty() => {
                pins = pins.child(message(
                    "None. The first certificate an accepted self-signed RDP server shows is pinned here.",
                    p.text_dim,
                ));
            }
            Ok(rows) => {
                for (i, r) in rows.into_iter().enumerate() {
                    let item = r.item.clone();
                    let full = r.fingerprint.clone();
                    let (shown, hover) = match &r.fingerprint {
                        Some(fp) if r.conflict => (
                            format!(
                                "{}, two pins for one host; Remove one",
                                crate::rdp_pins::short_fingerprint(fp)
                            ),
                            display_text(fp, 80),
                        ),
                        Some(fp) => (crate::rdp_pins::short_fingerprint(fp), display_text(fp, 80)),
                        None => (
                            "damaged entry".to_string(),
                            "This entry cannot be read. Remove it to repair the list.".to_string(),
                        ),
                    };
                    let target = if r.target.is_empty() {
                        "(not text)".to_string()
                    } else {
                        display_text(&r.target, 80)
                    };
                    let mut row = div().flex().items_center().gap(px(8.0)).child(
                        div()
                            .id(gpui::ElementId::Name(format!("rdp-pin-{i}").into()))
                            .flex_1()
                            .min_w(px(0.0))
                            .text_color(hsla(if r.fingerprint.is_some() && !r.conflict {
                                p.text
                            } else {
                                p.warn
                            }))
                            .child(format!("{target}  ({shown})"))
                            .tooltip(crate::ui::tooltip::tooltip(hover, *p)),
                    );
                    if let Some(fp) = full {
                        row = row.child(button(
                            gpui::ElementId::Name(format!("rdp-pin-copy-{i}").into()),
                            "Copy",
                            ButtonKind::Secondary,
                            true,
                            p,
                            cx.listener(move |_this, _e, _w, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(fp.clone()))
                            }),
                        ));
                    }
                    pins = pins.child(row.child(button(
                        gpui::ElementId::Name(format!("rdp-pin-forget-{i}").into()),
                        "Remove",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| this.forget_rdp_pin(item.clone(), cx)),
                    )));
                }
            }
        }
        let locale = crate::i18n::from_settings(&self.s);
        use crate::i18n::{Msg, t};
        let agent_recs = crate::agent_fwd::records(&self.s, trust_key);
        let agent_hosts = self.render_trusted_host_list(
            &agent_recs,
            crate::agent_fwd::parse_record,
            trust_key,
            "None. NekoTerm asks before forwarding your SSH agent to a new host.",
            "agent-fwd-revoke",
            Self::revoke_agent_fwd_host,
            p,
            cx,
        );
        div()
            .flex()
            .flex_col()
            .child(search::scoped_title(SettingsSection::Secrets, "passwords", "Saved passwords", p))
            .child(self.setting_row_stacked("secret_backend", form_row_stacked("Storage", Some(secrets_where::automatic_hint(nekoterm_core::platform::keychain_names()).into()), segmented("secret-backend", p, segs), p), p, cx))
            .child(message(secrets_where::storage_explanation(self.s.secret_backend, self.s.secret_backend_resolved, nekoterm_core::platform::keychain_names()), p.text_dim))
            .child(self.render_secrets_where(p, cx))
            .children(self.render_keychain_pending(p, cx))
            .child(if secrets_where::auto_lock_applies(self.s.secret_backend, self.s.secret_backend_resolved, self.secrets_where.as_ref().and_then(|w| w.vault_exists)) {
                self.setting_row("auto_lock_minutes", form_row("Auto-lock the vault after", Some("minutes idle; 0 = never".into()), self.auto_lock.clone(), p), p, cx).into_any_element()
            } else {
                // Kept in view but inert, so the setting does not seem to be missing.
                form_row("Auto-lock the vault after", secrets_where::auto_lock_note(false).map(Into::into), div(), p).into_any_element()
            })
            .child(
                compact_button(
                    "open-secrets",
                    "Saved passwords...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::SecretsManager))
                    }),
                )
                .py(px(8.0)),
            )
            .child(self.setting_row_stacked(
                "password_managers",
                compact_button(
                    "open-password-managers",
                    "Password managers...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::PasswordManagers))
                    }),
                )
                .py(px(8.0)),
                p,
                cx,
            ))
            .child(section_title(t(locale, Msg::SshKeysSection), p))
            .child(form_row(
                "SSH keypair",
                Some("Generate Ed25519 or ECDSA P-256 keys and install on a live SSH host".into()),
                compact_button(
                    "open-keygen",
                    t(locale, Msg::GenerateSshKeyBtn),
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::Keygen))
                    }),
                ),
                p,
            ))
            .child(form_row(
                t(locale, Msg::ViewSshKeysLabel),
                Some(t(locale, Msg::ViewSshKeysHint).into()),
                compact_button(
                    "open-keys",
                    t(locale, Msg::ViewSshKeysBtn),
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::Keys))
                    }),
                ),
                p,
            ))
            .child(section_title("Known SSH hosts", p))
            .child(message("Review or remove host keys trusted in your SSH known_hosts file. Removing a host key makes SSH prompt again on the next connection.", p.text_dim))
            .child(
                compact_button(
                    "open-known-hosts",
                    "Manage known hosts...",
                    ButtonKind::Secondary,
                    true,
                    p,
                    cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::KnownHosts))
                    }),
                )
                .py(px(8.0)),
            )
            .child(self.advanced_fold(SettingsSection::Secrets, vec![
                div().flex().flex_col().child(section_title("Trusted X11 hosts", p)).child(message("Hosts you allowed to forward X11 in trusted mode (full access to your X session). Each is tied to the host key it was allowed for. Revoking asks again at the next trusted connection; connections that are open now keep their mode until you reconnect.", p.text_dim)).child(hosts).into_any_element(),
                div().flex().flex_col().child(section_title("Trusted SSH agent hosts", p)).child(message("Hosts you allowed to receive SSH agent forwarding (signing access to your agent keys while connected). Each is tied to the host key it was allowed for. Revoking asks again at the next connection.", p.text_dim)).child(agent_hosts).into_any_element(),
                div().flex().flex_col().child(section_title("Pinned certificates (RDP, VNC)", p)).child(message("The certificate each RDP or VNC host showed the first time, for bookmarks that accept self-signed certificates. A pin is for the host name exactly as typed in the bookmark, and it stays when a bookmark is edited or deleted. Remove a pin to trust the next certificate the server shows (that is a first use again).", p.text_dim)).child(pins).into_any_element(),
            ], p, cx))
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(a) = self
            .key_edit
            .active_capture(self.section, self.search.read(cx).text().is_empty())
        {
            self.capture_key(a, ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.search_key(ev, window, cx) {
            cx.stop_propagation();
            return;
        }
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            // Esc inside the quick-command editor leaves the editor, not the dialog.
            if self.section == SettingsSection::QuickCommands
                && self.search.read(cx).text().is_empty()
                && self.quick_escape(cx)
            {
                cx.stop_propagation();
                return;
            }
            if self.section == SettingsSection::Profiles
                && self.search.read(cx).text().is_empty()
                && self.pf_escape(cx)
            {
                cx.stop_propagation();
                return;
            }
            self.escape(cx);
            cx.stop_propagation();
        }
    }
}

/// Whether a completed keychain check is stale because `secrets_epoch` advanced while it ran.
fn keychain_check_is_stale(check_keychain: bool, started_epoch: u64, current_epoch: u64) -> bool {
    check_keychain && started_epoch != current_epoch
}

/// Whether the displayed secrets summary counts as keychain-checked (never while stale).
fn effective_keychain_checked(keychain_checked: bool, stale: bool) -> bool {
    keychain_checked && !stale
}

/// Keeps a single action button sized to its label instead of stretching across the column or page.
fn compact_button(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    kind: ButtonKind,
    enabled: bool,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let btn = button(id, label, kind, enabled, p, on_click);
    #[cfg(all(test, not(windows)))]
    let btn = btn
        .debug_selector(move || format!("settings-btn-{}-{id}", crate::ui::widgets::probe_epoch()));
    div().flex().flex_row().items_center().child(btn)
}

/// Reset all stored keybindings and clear any recorded external-binding trust entries.
pub fn clear_all_keybindings(s: &mut AppSettings) {
    s.keybindings.clear();
    binding_trust::apply(s, &[]);
}

/// The stored keybindings after a save: what is stored now (`current`) with only the changes the
/// dialog made applied (`new` against `base`, the bindings the dialog last knew). With nothing
/// changed elsewhere this is `new`; a binding added or changed elsewhere meanwhile survives.
pub fn merge_keybindings(
    base: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
    current: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = current.clone();
    for (k, v) in new {
        if base.get(k) != Some(v) {
            out.insert(k.clone(), v.clone());
        }
    }
    for k in base.keys().filter(|k| !new.contains_key(*k)) {
        out.remove(k);
    }
    out
}

fn section_msg(s: SettingsSection) -> crate::i18n::Msg {
    use crate::i18n::Msg;
    match s {
        SettingsSection::Appearance => Msg::SecAppearance,
        SettingsSection::Background => Msg::SecBackground,
        SettingsSection::Terminal => Msg::SecTerminal,
        SettingsSection::Shell => Msg::SecShell,
        SettingsSection::Window => Msg::SecWindow,
        SettingsSection::Connections => Msg::SecConnections,
        SettingsSection::Updates => Msg::SecUpdates,
        SettingsSection::Ai => Msg::SecAi,
        SettingsSection::Logging => Msg::SecLogging,
        SettingsSection::Keybindings => Msg::SecKeybindings,
        SettingsSection::Secrets => Msg::SecSecrets,
        SettingsSection::QuickCommands => Msg::SecQuickCommands,
        SettingsSection::Profiles => Msg::SecProfiles,
    }
}

/// A check box that flips a setting: `read` gives the value and `set` writes the new one, queued
/// under `key`. The box shows the value as of this render; a click flips the value as it is at
/// the click, so a click before the next render never writes a stale value.
#[allow(clippy::too_many_arguments)]
fn bool_box(
    key: &'static str,
    id: &'static str,
    label: impl Into<SharedString>,
    read: fn(&AppSettings) -> bool,
    set: impl Fn(&mut AppSettings, bool) + Send + Sync + Copy + 'static,
    s: &AppSettings,
    p: &Palette,
    cx: &mut Context<SettingsDialog>,
) -> Stateful<Div> {
    checkbox(
        id,
        label,
        read(s),
        true,
        p,
        cx.listener(move |this, _e, _w, cx| {
            let v = !read(&this.s);
            this.queue(key, move |s| set(s, v), cx)
        }),
    )
}

/// Whether a Settings control write waits for the 300 ms debounce timer or flushes at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteMode {
    Debounced,
    Immediate,
}

/// A check box for a flag stored under an `extra` key; the key is absent while the value is
/// `default`. `read` gives the value: the box shows it as of this render, and a click flips the
/// value as it is at the click, so a click before the next render never writes a stale value.
#[allow(clippy::too_many_arguments)]
fn flag_box(
    key: &'static str,
    id: &'static str,
    label: impl Into<SharedString>,
    read: fn(&AppSettings) -> bool,
    default: bool,
    enabled: bool,
    mode: WriteMode,
    s: &AppSettings,
    p: &Palette,
    cx: &mut Context<SettingsDialog>,
) -> Stateful<Div> {
    checkbox(
        id,
        label,
        read(s),
        enabled,
        p,
        cx.listener(move |this, _e, _w, cx| {
            let v = !read(&this.s);
            this.queue(
                key,
                move |s| crate::host_discovery_ui::set_bool_key(s, key, default, v),
                cx,
            );
            if mode == WriteMode::Immediate {
                this.flush(cx);
            }
        }),
    )
}

/// Segments for a choice written by `set`: one per `(id, label, value)`, the one equal to
/// `cur` selected; picking one queues `set` under `key` (and flushes immediately when `mode` is
/// [`WriteMode::Immediate`]).
fn choice_segs_with<T: Copy + PartialEq + Send + Sync + 'static>(
    key: &'static str,
    cur: T,
    opts: &[(&'static str, &'static str, T)],
    set: impl Fn(&mut AppSettings, T) + Send + Sync + Copy + 'static,
    mode: WriteMode,
    p: &Palette,
    cx: &mut Context<SettingsDialog>,
) -> Vec<crate::ui::widgets::Seg> {
    opts.iter()
        .map(|&(id, label, v)| {
            segment(
                id,
                label,
                cur == v,
                p,
                cx.listener(move |this, _e, _w, cx| {
                    this.queue(key, move |s| set(s, v), cx);
                    if mode == WriteMode::Immediate {
                        this.flush(cx);
                    }
                }),
            )
        })
        .collect()
}

/// Segments for a choice written by `set` (debounced).
fn choice_segs<T: Copy + PartialEq + Send + Sync + 'static>(
    key: &'static str,
    cur: T,
    opts: &[(&'static str, &'static str, T)],
    set: impl Fn(&mut AppSettings, T) + Send + Sync + Copy + 'static,
    p: &Palette,
    cx: &mut Context<SettingsDialog>,
) -> Vec<crate::ui::widgets::Seg> {
    choice_segs_with(key, cur, opts, set, WriteMode::Debounced, p, cx)
}

/// [`choice_segs_with`] for a choice stored as text under an `extra` key (removed for `default`).
#[allow(clippy::too_many_arguments)]
fn extra_choice_segs<T: Copy + PartialEq + Send + Sync + 'static>(
    key: &'static str,
    cur: T,
    default: T,
    ser: fn(T) -> &'static str,
    opts: &[(&'static str, &'static str, T)],
    mode: WriteMode,
    p: &Palette,
    cx: &mut Context<SettingsDialog>,
) -> Vec<crate::ui::widgets::Seg> {
    let set = move |s: &mut AppSettings, v: T| {
        if v == default {
            s.extra.remove(key);
        } else {
            s.extra.insert(key.to_string(), ser(v).into());
        }
    };
    choice_segs_with(key, cur, opts, set, mode, p, cx)
}

impl Render for SettingsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let locale = crate::i18n::from_settings(&self.s);
        self.push_palettes(p, cx);
        self.refresh_default_layer(cx);
        // Thirteen pages: in a short window the list scrolls on its own.
        let mut nav = div()
            .id("settings-nav")
            .debug_selector(|| "settings-nav".to_string())
            .flex()
            .flex_col()
            .w(px(130.0))
            .flex_none()
            .h_full()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.nav_scroll)
            .gap(px(2.0));
        let searching = !self.search.read(cx).text().is_empty();
        let marked = search::nav_marked(
            searching,
            self.results.get(self.sel).and_then(|h| h.section()),
            self.section,
        );
        if marked != self.nav_shown {
            self.nav_shown = marked;
            if let Some(ix) = marked.and_then(|m| SECTIONS.iter().position(|(s, _)| *s == m)) {
                self.nav_scroll.scroll_to_item(ix);
            }
        }
        let stops = nav_tab_stops(
            SECTIONS.len(),
            marked.and_then(|m| SECTIONS.iter().position(|(s, _)| *s == m)),
        );
        for (ix, (sec, name)) in SECTIONS.iter().enumerate() {
            let sec = *sec;
            let on = Some(sec) == marked;
            let handle = self.nav_focus[ix].clone().tab_stop(stops[ix]);
            let item = div()
                .id(gpui::ElementId::Name(format!("sec-{name}").into()))
                .px(px(10.0))
                .py(px(4.0))
                .flex_none()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.raised))
                .bg(hsla(if on { p.selected } else { p.raised }))
                .text_color(hsla(if on { p.selected_text } else { p.text }))
                .track_focus(&handle)
                .tab_index(0)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    this.switch_section(sec, cx);
                    cx.notify();
                }))
                .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                    let d = match ev.keystroke.key.as_str() {
                        "up" => -1,
                        "down" => 1,
                        _ => return,
                    };
                    let next = step_section(this.section, d);
                    this.switch_section(next, cx);
                    // The keyboard follows the page it opened, so the next arrow press goes on
                    // from there and one Tab leaves the list.
                    if let Some(i) = SECTIONS.iter().position(|(s, _)| *s == next) {
                        window.focus(&this.nav_focus[i]);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(crate::i18n::t(locale, section_msg(sec)))
                .debug_selector(move || format!("sec-{name}"));
            nav = nav.child(crate::ui::widgets::focus_ring_edge(item, &p));
        }
        let right = scroll_container("settings-pane", &self.scroll, &p)
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .pr(px(8.0))
            .debug_selector(|| "settings-pane".to_string());
        let right = if searching {
            right.children(self.render_results(&p, cx))
        } else {
            let pane = match self.section {
                s @ (SettingsSection::Appearance
                | SettingsSection::Background
                | SettingsSection::Terminal
                | SettingsSection::Shell) => self.render_terminal(s, &p, cx),
                s @ (SettingsSection::Window
                | SettingsSection::Connections
                | SettingsSection::Updates
                | SettingsSection::Ai) => self.render_general(s, &p, cx),
                SettingsSection::Logging => self.render_logging(&p, cx),
                SettingsSection::Keybindings => self.render_keys(&p, cx),
                SettingsSection::Secrets => self.render_secrets(&p, cx),
                SettingsSection::QuickCommands => self.render_quick_commands(&p, cx),
                SettingsSection::Profiles => self.render_profiles(&p, cx),
            };
            right.child(pane)
        };
        self.bg.preview_img.drain_retired(window);
        if let Some(h) = self.focus_now.take() {
            window.focus(&h);
        }
        let header = self.render_header(&p, cx);
        let vp = window.viewport_size();
        let (vw, vh) = (f32::from(vp.width), f32::from(vp.height));
        self.drop_stale_resize(cx);
        let (dialog_w, dialog_h) = match self.resize_to {
            Some(s) => dialog_size::fit(s, vw, vh),
            None => dialog_size::effective(dialog_size::chosen(&self.s), vw, vh),
        };
        let pane_h = dialog_size::pane_height(dialog_h);
        let body = div()
            .flex()
            .flex_col()
            .min_h_0()
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(14.0))
                    .h(px(pane_h))
                    // In a short window the dialog is capped in height: this area gives way
                    // (the page scrolls) instead of running out of the frame over the footer.
                    .flex_shrink()
                    .min_h_0()
                    .child(nav)
                    .child(right),
            )
            .into_any_element();
        // A theme picked but not yet saved: "Apply theme" in the row with Close (the owner's rule:
        // a page's Apply sits in the same row as Close), and it is the main button until used.
        let theme_pending = self.pick.pending(&self.s.theme_id);
        let close = button(
            "settings-close",
            crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
            if theme_pending {
                ButtonKind::Secondary
            } else {
                ButtonKind::Primary
            },
            true,
            &p,
            cx.listener(|this, _e: &ClickEvent, _w, cx| this.close(cx)),
        );
        let mut footer = dialog_footer();
        if let Some(r) = self.revert_button(&p, cx) {
            footer = footer.child(r);
        }
        if theme_pending {
            footer = footer.child(button(
                "theme-apply",
                "Apply theme",
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.apply_theme(cx)),
            ));
        }
        let footer = footer.child(close).into_any_element();
        let grips = self.resize_grips((dialog_w, dialog_h), &p, cx);
        dialog_root("settings-dialog", &self.focus, cx.listener(Self::on_key)).child(
            modal_frame(
                &p,
                window,
                crate::i18n::t(locale, crate::i18n::Msg::SettingsTitle),
                dialog_w,
                body,
                Some(footer),
            )
            .debug_selector(|| "settings-frame".to_string())
            .relative()
            .children(grips),
        )
    }
}

#[cfg(all(test, not(windows)))]
mod layout_sweep;

#[cfg(all(test, not(windows)))]
mod dialog_tests;

#[cfg(all(test, not(windows)))]
mod overflow_report;

// ======================================================================== tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_layout_hint_says_when_the_layouts_could_not_be_read() {
        // Not "none yet": the saved layouts are there, they could not be read (audit 5 C7).
        let h = startup_layout_hint(Some(&[]), Some("database is locked"), None);
        assert!(
            h.contains("could not be read") && h.contains("database is locked"),
            "{h}"
        );
        assert!(startup_layout_hint(Some(&[]), None, None).contains("No saved layouts yet"));
        assert!(startup_layout_hint(Some(&["a"]), None, Some("b")).contains("no longer exists"));
        assert!(startup_layout_hint(Some(&["a"]), None, Some("a")).contains("Reconnect"));
        assert!(startup_layout_hint(None, None, None).contains("Reconnect"));
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_page_change_resets_the_scroll_but_the_same_page_does_not() {
        assert!(scroll_resets(
            SettingsSection::Window,
            SettingsSection::Terminal
        ));
        assert!(scroll_resets(
            SettingsSection::Profiles,
            SettingsSection::Appearance
        ));
        assert!(!scroll_resets(
            SettingsSection::Terminal,
            SettingsSection::Terminal
        ));
    }

    #[test]
    fn a_wish_is_forgotten_when_cleared() {
        let mut f = PendingThemeFocus::default();
        f.set("new".into());
        f.clear();
        assert_eq!(f.take_if_shown(["new"]), None);
    }

    #[test]
    fn handles_of_deleted_themes_are_pruned() {
        let mut rows: HashMap<String, u8> = HashMap::new();
        rows.insert("a".into(), 1);
        rows.insert("gone".into(), 2);
        prune_rows(&mut rows, ["a", "b"]);
        assert!(rows.contains_key("a"));
        assert!(!rows.contains_key("gone"));
    }

    #[test]
    fn theme_focus_waits_for_the_new_row_then_is_spent() {
        let mut f = PendingThemeFocus::default();
        assert_eq!(f.take_if_shown(["a", "b"]), None, "nothing wished");
        f.set("new".into());
        assert_eq!(f.take_if_shown(["a", "b"]), None, "row not listed yet");
        assert_eq!(f.take_if_shown(["a", "new"]).as_deref(), Some("new"));
        assert_eq!(f.take_if_shown(["a", "new"]), None, "spent");
    }

    #[test]
    fn only_fonts_that_measure_monospace_are_listed() {
        // rc.4 on-screen follow-up: the font list offered every installed font.
        assert_eq!(same_widths(&[Some(9.6), Some(9.6), Some(9.6)]), Some(true));
        assert_eq!(same_widths(&[Some(4.0), Some(14.0)]), Some(false));
        assert_eq!(same_widths(&[Some(9.6), None]), None);
        assert_eq!(same_widths(&[]), None);
        let names = s(&["Arial", "Consolas", "Segoe UI", "Cascadia Mono"]);
        let mono = monospace_families(&names, &mut |n| {
            Some(matches!(n, "Consolas" | "Cascadia Mono"))
        });
        assert_eq!(mono, s(&["Consolas", "Cascadia Mono"]));
        // Nothing measurable (a system that cannot say): the names decide.
        let guess = monospace_families(&names, &mut |_| None);
        assert_eq!(guess, s(&["Consolas", "Cascadia Mono"]));
    }

    #[test]
    fn fonts_are_ordered_monospace_first_and_deduplicated() {
        let o = order_fonts(&s(&[
            "Zapfino",
            "DejaVu Sans",
            "dejavu sans mono",
            "Arial",
            "JetBrains Mono",
            "Arial",
            "Fira Code",
            "",
        ]));
        assert_eq!(
            o,
            s(&[
                "dejavu sans mono",
                "Fira Code",
                "JetBrains Mono",
                "Arial",
                "DejaVu Sans",
                "Zapfino"
            ])
        );
        assert!(order_fonts(&[]).is_empty());
    }

    #[test]
    fn font_names_are_checked_against_the_installed_list() {
        let inst = s(&["DejaVu Sans Mono"]);
        assert_eq!(font_warning("DejaVu Sans Mono", &inst), None);
        assert_eq!(font_warning("monospace", &inst), None);
        assert!(
            font_warning("Nope", &inst)
                .expect("warn")
                .contains("not installed")
        );
        assert!(font_warning("  ", &inst).is_some());
    }

    #[test]
    fn mouse_preset_derives_and_maps_copy_on_select_and_right_click() {
        use crate::term_menu::{KEY as RC_KEY, RightClick, serialize};

        assert_eq!(
            MousePreset::from_settings(false, RightClick::Menu),
            MousePreset::WindowsTerminal
        );
        assert_eq!(
            MousePreset::from_settings(true, RightClick::Copy),
            MousePreset::PuTTY
        );
        assert_eq!(
            MousePreset::from_settings(true, RightClick::Menu),
            MousePreset::Custom
        );
        assert_eq!(
            MousePreset::from_settings(false, RightClick::Copy),
            MousePreset::Custom
        );

        assert_eq!(
            MousePreset::WindowsTerminal.pair(),
            Some((false, RightClick::Menu))
        );
        assert_eq!(MousePreset::PuTTY.pair(), Some((true, RightClick::Copy)));
        assert_eq!(MousePreset::Custom.pair(), None);

        let mut s = AppSettings::default();
        assert_eq!(MousePreset::of(&s), MousePreset::WindowsTerminal);

        let (cos, rc) = MousePreset::PuTTY.pair().unwrap();
        s.copy_on_select = cos;
        s.extra.insert(RC_KEY.to_string(), serialize(rc).into());
        assert_eq!(MousePreset::of(&s), MousePreset::PuTTY);

        // Diverging either setting enters Custom.
        s.copy_on_select = false;
        assert_eq!(MousePreset::of(&s), MousePreset::Custom);
    }

    #[test]
    fn shell_args_split_like_a_shell() {
        let sp = |t: &str| split_shell_args_for(t, false);
        assert_eq!(
            sp("-l  -c 'echo hi there'").expect("ok"),
            s(&["-l", "-c", "echo hi there"])
        );
        assert_eq!(sp(r#"a "b c" d\ e"#).expect("ok"), s(&["a", "b c", "d e"]));
        assert_eq!(sp(r#""say \"x\"""#).expect("ok"), s(&[r#"say "x""#]));
        assert_eq!(sp("''").expect("ok"), s(&[""]));
        assert_eq!(sp("   ").expect("ok"), Vec::<String>::new());
        assert!(sp("'open").is_err());
        assert!(sp("\"open").is_err());
        assert!(sp("x\\").is_err());
    }

    #[test]
    fn shell_args_round_trip_through_join() {
        let a = s(&["-l", "it's", "two words", ""]);
        assert_eq!(
            split_shell_args_for(&join_shell_args_for(&a, false), false).expect("ok"),
            a
        );
        assert_eq!(join_shell_args_for(&[], false), "");
    }

    #[test]
    fn windows_shell_args_keep_backslashes() {
        let sp = |t: &str| split_shell_args_for(t, true);
        assert_eq!(
            sp(r"-NoLogo -File C:\Users\me\x.ps1").expect("ok"),
            s(&["-NoLogo", "-File", r"C:\Users\me\x.ps1"])
        );
        assert_eq!(
            sp(r#"-File "C:\Program Files\Tool\x.ps1" -x"#).expect("ok"),
            s(&["-File", r"C:\Program Files\Tool\x.ps1", "-x"])
        );
        assert_eq!(
            sp(r"\\srv\share\x.cmd /c").expect("ok"),
            s(&[r"\\srv\share\x.cmd", "/c"])
        );
        // a trailing backslash is a path, not an unfinished escape
        assert_eq!(sp(r"C:\dir\").expect("ok"), s(&[r"C:\dir\"]));
        // CommandLineToArgvW rules for a quote: 2n backslashes then a quote close; 2n+1 keep it
        assert_eq!(sp(r#""a\"b""#).expect("ok"), s(&[r#"a"b"#]));
        assert_eq!(sp(r#""C:\a b\\""#).expect("ok"), s(&[r"C:\a b\"]));
        assert!(sp(r#""open"#).is_err());
        // a single quote is an ordinary character on Windows (CommandLineToArgvW), so a path
        // with an apostrophe needs no quoting
        assert_eq!(
            sp(r"-File C:\Users\O'Brien\x.ps1").expect("ok"),
            s(&["-File", r"C:\Users\O'Brien\x.ps1"])
        );
    }

    #[test]
    fn windows_shell_args_round_trip_through_join() {
        for a in [
            s(&["-NoLogo", "-File", r"C:\Users\me\x.ps1"]),
            s(&[r"C:\Program Files\Tool\x.ps1", "two words", ""]),
            s(&[r"\\srv\share\x.cmd", r"C:\dir\"]),
            s(&[r"C:\a b\"]),
            s(&[r#"say "x""#, r#"back\"slash"#, r"it's"]),
            s(&[r"a b\\", r#"q\\"z w"#]),
        ] {
            let text = join_shell_args_for(&a, true);
            assert_eq!(split_shell_args_for(&text, true).expect("ok"), a, "{text}");
        }
        // plain paths are shown as typed
        assert_eq!(
            join_shell_args_for(&s(&["-File", r"C:\Users\me\x.ps1"]), true),
            r"-File C:\Users\me\x.ps1"
        );
    }

    #[test]
    fn the_themes_page_says_when_the_tab_has_its_own_theme() {
        assert!(themes_hint(false, Some("Nord")).contains("its own theme (Nord)"));
        assert!(themes_hint(true, Some("Nord")).contains("keeps Nord"));
        assert!(themes_hint(true, None).contains("Previewing"));
        assert!(themes_hint(false, None).contains("Click a theme"));
    }

    #[test]
    fn built_in_themes_are_marked_light_or_dark_by_their_appearance() {
        let all = nekoterm_store::theme::builtin_themes();
        assert!(all.iter().any(is_light), "a light theme exists");
        assert!(all.iter().any(|t| !is_light(t)), "a dark theme exists");
    }

    #[test]
    fn shell_path_validation() {
        assert_eq!(shell_problem(""), None);
        assert!(shell_problem("/definitely/not/here").is_some());
        let exe = std::env::current_exe().expect("exe");
        assert_eq!(shell_problem(&exe.to_string_lossy()), None);
    }

    #[test]
    fn the_ai_endpoint_and_model_windows_say_at_once_what_cannot_be_saved() {
        assert!(ai_endpoint_problem("").is_ok(), "empty means the default");
        assert!(ai_endpoint_problem("https://api.example.com/v1").is_ok());
        assert!(ai_endpoint_problem("http://localhost:11434/v1").is_ok());
        assert!(ai_endpoint_problem("http://example.com").is_err());
        assert!(ai_endpoint_problem("not a url").is_err());
        assert!(ai_model_problem("").is_ok());
        assert_eq!(window_cap(200, "short"), 200);
        assert_eq!(window_cap(5, "a stored value that is longer"), 29);
        assert!(ai_model_problem("gpt-4o-mini").is_ok());
        assert!(ai_model_problem("a\nb").is_err());
        assert_eq!(
            lists::value_summary("  ", "Provider default"),
            "Provider default"
        );
        assert_eq!(lists::value_summary(" m1 ", "x"), "m1");
    }

    #[test]
    fn theme_files_are_dispatched_by_extension_then_content() {
        let k = |p: &str, h: &[u8]| theme_import_kind(Path::new(p), h);
        assert_eq!(k("a.itermcolors", b""), ImportKind::Itermcolors);
        assert_eq!(k("a.JSON", b""), ImportKind::Json);
        assert_eq!(k("a.nekotheme", b""), ImportKind::Text);
        assert_eq!(k("a.txt", b"<?xml"), ImportKind::Text, "the extension wins");
        assert_eq!(k("noext", b"  <?xml version"), ImportKind::Itermcolors);
        assert_eq!(k("noext", b"bplist00"), ImportKind::Itermcolors);
        assert_eq!(k("noext", b"{\"id\":1}"), ImportKind::Json);
        assert_eq!(k("noext", b"# nekoterm theme v1"), ImportKind::Text);
    }

    #[test]
    fn text_theme_round_trips_through_import() {
        let t = nekoterm_store::theme::builtin_themes().remove(1);
        let back =
            parse_theme_bytes(Path::new("x.nekotheme"), t.to_text().as_bytes()).expect("parse");
        assert_eq!(back.ansi, t.ansi);
        assert_eq!(back.name, t.name);
        assert!(parse_theme_bytes(Path::new("x.txt"), b"name = x").is_err());
        assert!(parse_theme_bytes(Path::new("x.json"), b"{nope").is_err());
    }

    #[test]
    fn json_theme_import_clears_the_id() {
        let t = nekoterm_store::theme::builtin_themes().remove(2);
        let json = serde_json::to_vec(&t).expect("json");
        let back = parse_theme_bytes(Path::new("t.json"), &json).expect("parse");
        assert!(back.id.is_empty(), "the store assigns a fresh id");
        assert_eq!(back.foreground, t.foreground);
    }

    #[test]
    fn competitor_themes_import_from_wt_tabby_and_electerm() {
        assert_eq!(
            theme_import_kind(Path::new("config.yaml"), b""),
            ImportKind::Yaml
        );
        assert_eq!(
            theme_import_kind(Path::new("config.yml"), b""),
            ImportKind::Yaml
        );

        let wt = r##"{
            // JSONC comment
            "schemes": [
                {
                    "name": "WT One",
                    "foreground": "#eeeeee", "background": "#101010",
                    "black": "#000000", "red": "#cc0000", "green": "#00cc00", "yellow": "#cccc00",
                    "blue": "#0000cc", "purple": "#9900cc", "cyan": "#00cccc", "white": "#cccccc",
                    "brightBlack": "#555555", "brightRed": "#ff5555", "brightGreen": "#55ff55",
                    "brightYellow": "#ffff55", "brightBlue": "#5555ff", "brightPurple": "#dd55ff",
                    "brightCyan": "#55ffff", "brightWhite": "#ffffff",
                },
                {
                    "name": "WT Two",
                    "foreground": "#111111", "background": "#f8f8f8",
                    "black": "#000000", "red": "#aa0000", "green": "#00aa00", "yellow": "#aa6600",
                    "blue": "#0000aa", "purple": "#8800aa", "cyan": "#0088aa", "white": "#aaaaaa",
                    "brightBlack": "#444444", "brightRed": "#ee4444", "brightGreen": "#44ee44",
                    "brightYellow": "#eeee44", "brightBlue": "#4444ee", "brightPurple": "#cc44ee",
                    "brightCyan": "#44eeee", "brightWhite": "#ffffff",
                },
            ]
        }"##;
        let wt_list = parse_themes_bytes(Path::new("settings.json"), wt.as_bytes()).expect("wt");
        assert_eq!(wt_list.len(), 2);
        assert!(wt_list.iter().all(|t| t.id.is_empty()));
        assert_eq!(wt_list[0].ansi[5], Color::hex(0x9900cc));
        assert_eq!(wt_list[0].ansi[13], Color::hex(0xdd55ff));

        let tabby = "terminal:\n  colorScheme:\n    name: Tabby Solo\n    foreground: '#f8f8f2'\n    background: '#282a36'\n    colors: ['#000000','#ff5555','#50fa7b','#f1fa8c','#bd93f9','#ff79c6','#8be9fd','#f8f8f2','#6272a4','#ff6e6e','#69ff94','#ffffa5','#d6acff','#ff92df','#a4ffff','#ffffff']\n";
        let tabby_list =
            parse_themes_bytes(Path::new("config.yaml"), tabby.as_bytes()).expect("tabby");
        assert_eq!(tabby_list.len(), 1);
        assert_eq!(tabby_list[0].name, "Tabby Solo");
        assert!(tabby_list[0].id.is_empty());

        let electerm = r##"{"name":"El Single","themeConfig":{"foreground":"#eee","background":"#222","black":"#000","red":"#a00","green":"#0a0","yellow":"#aa0","blue":"#00a","magenta":"#a0a","cyan":"#0aa","white":"#aaa","brightBlack":"#555","brightRed":"#f55","brightGreen":"#5f5","brightYellow":"#ff5","brightBlue":"#55f","brightMagenta":"#f5f","brightCyan":"#5ff","brightWhite":"#fff"}}"##;
        let el_list =
            parse_themes_bytes(Path::new("theme.json"), electerm.as_bytes()).expect("electerm");
        assert_eq!(el_list.len(), 1);
        assert_eq!(el_list[0].name, "El Single");
        assert!(el_list[0].id.is_empty());

        // Hostless UTF-16LE PuTTY Default Settings theme .reg imports cleanly, and a .reg without
        // custom colours reports the PuTTY error instead of "the file is not text".
        assert_eq!(
            theme_import_kind(Path::new("dracula.reg"), b""),
            ImportKind::Reg
        );
        let reg = "Windows Registry Editor Version 5.00\r\n\r\n\
            [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Default%20Settings]\r\n\
            \"Colour0\"=\"248,248,242\"\r\n\"Colour1\"=\"255,255,255\"\r\n\
            \"Colour2\"=\"40,42,54\"\r\n\"Colour3\"=\"68,71,90\"\r\n\
            \"Colour4\"=\"40,42,54\"\r\n\"Colour5\"=\"248,248,242\"\r\n\
            \"Colour6\"=\"33,34,44\"\r\n\"Colour7\"=\"98,114,164\"\r\n\
            \"Colour8\"=\"255,85,85\"\r\n\"Colour9\"=\"255,110,110\"\r\n\
            \"Colour10\"=\"80,250,123\"\r\n\"Colour11\"=\"105,255,148\"\r\n\
            \"Colour12\"=\"241,250,140\"\r\n\"Colour13\"=\"255,255,165\"\r\n\
            \"Colour14\"=\"189,147,249\"\r\n\"Colour15\"=\"214,172,255\"\r\n\
            \"Colour16\"=\"255,121,198\"\r\n\"Colour17\"=\"255,146,223\"\r\n\
            \"Colour18\"=\"139,233,253\"\r\n\"Colour19\"=\"164,255,255\"\r\n\
            \"Colour20\"=\"248,248,242\"\r\n\"Colour21\"=\"255,255,255\"\r\n";
        let mut reg_utf16 = vec![0xFF, 0xFE];
        for u in reg.encode_utf16() {
            reg_utf16.extend_from_slice(&u.to_le_bytes());
        }
        let reg_list = parse_themes_bytes(Path::new("dracula.reg"), &reg_utf16).expect("putty reg");
        assert_eq!(reg_list.len(), 1);
        assert!(reg_list[0].id.is_empty());

        let empty_reg = "Windows Registry Editor Version 5.00\r\n\r\n\
            [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Plain]\r\n\"HostName\"=\"h\"\r\n";
        let mut empty_utf16 = vec![0xFF, 0xFE];
        for u in empty_reg.encode_utf16() {
            empty_utf16.extend_from_slice(&u.to_le_bytes());
        }
        let reg_err = parse_themes_bytes(Path::new("plain.reg"), &empty_utf16).unwrap_err();
        assert!(
            reg_err.contains("no custom PuTTY colour schemes"),
            "{reg_err}"
        );
    }

    #[test]
    fn itermcolors_fixture_imports() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../nekoterm-store/tests/fixtures");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut n = 0;
        for e in rd.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) == Some("itermcolors") {
                let t = import_theme_file(&e.path()).expect("import fixture");
                assert!(!t.name.is_empty());
                n += 1;
            }
        }
        assert!(n > 0, "fixtures present");
    }

    #[test]
    fn preview_model_warns_on_low_contrast_only() {
        for t in nekoterm_store::theme::builtin_themes() {
            let m = theme_preview_model(&t);
            assert_eq!(m.warning.is_some(), m.contrast < 4.5, "{}", t.name);
        }
        let mut t = nekoterm_store::theme::builtin_themes().remove(0);
        t.foreground = Color::hex(0x202020);
        t.background = Color::hex(0x1e1e1e);
        let m = theme_preview_model(&t);
        assert!(m.warning.expect("low contrast").contains("Low contrast"));
        assert_eq!(m.ansi, t.ansi);
    }

    #[test]
    fn write_tracker_keeps_newest_snapshot_on_out_of_order_completion_and_reconciles_after_failure()
    {
        let mut wt = WriteTracker::default();
        let s1 = AppSettings {
            font_size: 16.0,
            ..AppSettings::default()
        };
        let s2 = AppSettings {
            font_size: 20.0,
            ..AppSettings::default()
        };

        // Two overlapping writes: seq 2 finishes before seq 1 -> seq 2's snapshot wins.
        let a = wt.begin();
        let b = wt.begin();
        assert!(wt.is_busy());
        assert_eq!(
            wt.finish(b, false, Some(s2.clone()), false),
            WriteFinish::Busy
        );
        assert_eq!(
            wt.finish(a, false, Some(s1.clone()), false),
            WriteFinish::Settle(Some(s2.clone()))
        );
        assert!(!wt.is_busy());

        // Earlier write fails while later write succeeds -> reconcile still fires when drained,
        // using the newer snapshot (not the older one).
        let a = wt.begin();
        let b = wt.begin();
        assert_eq!(wt.finish(a, true, Some(s1), false), WriteFinish::Busy);
        assert_eq!(
            wt.finish(b, false, Some(s2.clone()), false),
            WriteFinish::Reconcile(Some(s2.clone()))
        );

        // Failure while a pending edit is still queued defers reconciliation until that pending
        // edit finishes writing.
        let c = wt.begin();
        assert_eq!(wt.finish(c, true, None, true), WriteFinish::Busy);
        let d = wt.begin();
        assert_eq!(
            wt.finish(d, false, Some(s2.clone()), false),
            WriteFinish::Reconcile(Some(s2))
        );
    }

    #[test]
    fn key_edit_capture_is_gated_to_keybindings_section_with_empty_search() {
        let mut ke = KeyEdit::Idle;
        assert_eq!(ke.active_capture(SettingsSection::Keybindings, true), None);
        ke.toggle_capture(Action::NewTab);
        assert!(ke.is_capturing(&Action::NewTab));
        assert_eq!(
            ke.active_capture(SettingsSection::Keybindings, true),
            Some(Action::NewTab)
        );
        // On another section or while search results are shown, capture does not swallow keys.
        assert_eq!(ke.active_capture(SettingsSection::Window, true), None);
        assert_eq!(ke.active_capture(SettingsSection::Keybindings, false), None);
        // Clicking Change on the same action cancels; on a different action switches cleanly.
        ke.toggle_capture(Action::CloseTab);
        assert!(ke.is_capturing(&Action::CloseTab));
        ke.toggle_capture(Action::CloseTab);
        assert_eq!(ke, KeyEdit::Idle);
    }

    #[test]
    fn chord_capture() {
        use Capture::*;
        assert_eq!(
            chord_from_keystroke("control", true, false, false, false),
            Ignore
        );
        assert_eq!(
            chord_from_keystroke("shift", false, false, true, false),
            Ignore
        );
        assert_eq!(
            chord_from_keystroke("platform", false, false, false, true),
            Ignore
        );
        assert_eq!(
            chord_from_keystroke("cmd", false, false, false, true),
            Ignore
        );
        assert_eq!(
            chord_from_keystroke("escape", false, false, false, false),
            Cancel
        );
        assert_eq!(
            chord_from_keystroke("backspace", false, false, false, false),
            Unbind
        );
        assert_eq!(
            chord_from_keystroke("delete", false, false, false, false),
            Unbind
        );
        assert_eq!(
            chord_from_keystroke("T", true, false, true, false),
            Chord(crate::actions::Chord::parse("ctrl-shift-t").expect("p"))
        );
        assert_eq!(
            chord_from_keystroke("escape", true, false, false, false),
            Chord(crate::actions::Chord::parse("ctrl-escape").expect("p"))
        );
        assert_eq!(
            chord_from_keystroke("tab", true, false, false, false).clone(),
            Chord(crate::actions::Chord::parse("ctrl-tab").expect("p"))
        );
        assert_eq!(
            chord_from_keystroke("K", false, false, false, true),
            Chord(crate::actions::Chord::parse("cmd-k").expect("p"))
        );
        assert_eq!(
            chord_from_keystroke("P", false, false, true, true),
            Chord(crate::actions::Chord::parse("cmd-shift-p").expect("p"))
        );
    }

    #[test]
    fn keys_cache_rebuilds_only_when_inputs_or_folds_change() {
        let mut km = Keymap::from_overrides(&BTreeMap::new());
        let mut quicks = vec![nekoterm_store::QuickCommand {
            id: "q1".into(),
            name: "Restart Web".into(),
            text: "systemctl restart web".into(),
            enter: true,
            description: String::new(),
            folder: String::new(),
            bookmark_id: None,
            sort_order: 0,
            reviewed: true,
        }];
        let mut folds = page_plan::Folds::default();
        let mut cache = KeysCache::default();
        let title_of = |a: &Action| match a.quick_command_id() {
            Some("q1") => "Run quick command: Restart Web".to_string(),
            Some("q2") => "Run quick command: Tail Logs".to_string(),
            _ => a.title(),
        };

        // Initial build populates groups, quick rows, overrides, and fold sections.
        assert_eq!(
            cache.sync(1, 1, 1, 1, "", &km, &quicks, &folds, &|_| None, &title_of),
            (true, true)
        );
        assert!(!cache.groups.is_empty());
        assert_eq!(cache.quick_rows.len(), 1);
        assert!(cache.sections[0].open);
        assert!(
            cache
                .sections
                .last()
                .is_some_and(|s| s.id == page_plan::FoldId::KeyQuick && !s.open)
        );

        // Unchanged inputs do zero work.
        assert_eq!(
            cache.sync(1, 1, 1, 1, "", &km, &quicks, &folds, &|_| None, &title_of),
            (false, false)
        );

        // Toggling a fold recomputes only sections, not grouped/quick rows.
        folds.toggle(page_plan::FoldId::KeyQuick, false);
        assert_eq!(
            cache.sync(1, 1, 1, 2, "", &km, &quicks, &folds, &|_| None, &title_of),
            (false, true)
        );
        assert!(
            cache
                .sections
                .last()
                .is_some_and(|s| s.id == page_plan::FoldId::KeyQuick && s.open)
        );

        // Query change filters both groups and quick commands and opens matching folds.
        assert_eq!(
            cache.sync(
                1,
                1,
                1,
                2,
                "restart web",
                &km,
                &quicks,
                &folds,
                &|_| None,
                &title_of
            ),
            (true, true)
        );
        assert!(cache.groups.is_empty());
        assert_eq!(cache.quick_rows.len(), 1);
        assert_eq!(cache.sections.len(), 1);
        assert!(cache.sections[0].open);

        // Adding a quick command invalidates rows.
        quicks.push(nekoterm_store::QuickCommand {
            id: "q2".into(),
            name: "Tail Logs".into(),
            text: "journalctl -f".into(),
            enter: true,
            description: String::new(),
            folder: String::new(),
            bookmark_id: None,
            sort_order: 1,
            reviewed: true,
        });
        assert_eq!(
            cache.sync(1, 2, 1, 2, "", &km, &quicks, &folds, &|_| None, &title_of),
            (true, true)
        );
        assert_eq!(cache.quick_rows.len(), 2);

        // Rebinding updates cached overrides.
        km.rebind(&Action::NewGroup, "ctrl-alt-g").expect("rebind");
        assert_eq!(
            cache.sync(2, 2, 1, 2, "", &km, &quicks, &folds, &|_| None, &title_of),
            (true, true)
        );
        assert!(!cache.overrides.is_empty());

        // Async bookmark title resolution (bookmarks_gen bump) invalidates rows so bookmark
        // search picks up the newly-known title.
        let mut bm_overrides = km.overrides();
        bm_overrides.insert("open_bookmark:id=bm-42".into(), "ctrl-alt-b".into());
        let km_bm = Keymap::from_overrides(&bm_overrides);
        assert_eq!(
            cache.sync(
                3,
                2,
                1,
                2,
                "prod bastion",
                &km_bm,
                &quicks,
                &folds,
                &|_| None,
                &title_of
            ),
            (true, true)
        );
        assert!(
            cache.groups.is_empty(),
            "unknown bookmark title does not match"
        );
        assert_eq!(
            cache.sync(
                3,
                2,
                2,
                2,
                "prod bastion",
                &km_bm,
                &quicks,
                &folds,
                &|id| (id == "bm-42").then(|| "Prod Bastion".to_string()),
                &title_of
            ),
            (true, true)
        );
        assert!(
            cache
                .groups
                .iter()
                .flat_map(|(_, actions)| actions.iter())
                .any(|a| *a == Action::OpenBookmark { id: "bm-42".into() }),
            "bumping bookmarks_gen must rebuild rows with the resolved bookmark title"
        );

        // Revealing a fold via folds_gen invalidates sections without recomputing rows.
        folds.set_open(page_plan::FoldId::KeyQuick, false);
        assert_eq!(
            cache.sync(
                3,
                2,
                2,
                3,
                "",
                &km_bm,
                &quicks,
                &folds,
                &|_| None,
                &title_of
            ),
            (true, true)
        );
        assert!(
            cache
                .sections
                .last()
                .is_some_and(|s| s.id == page_plan::FoldId::KeyQuick && !s.open)
        );
        folds.set_open(page_plan::FoldId::KeyQuick, true);
        assert_eq!(
            cache.sync(
                3,
                2,
                2,
                4,
                "",
                &km_bm,
                &quicks,
                &folds,
                &|_| None,
                &title_of
            ),
            (false, true)
        );
        assert!(
            cache
                .sections
                .last()
                .is_some_and(|s| s.id == page_plan::FoldId::KeyQuick && s.open)
        );
    }

    #[test]
    fn captured_chords_validate_against_the_keymap() {
        let km = Keymap::from_overrides(&Default::default());
        let Capture::Chord(c) = chord_from_keystroke("w", true, false, true, false) else {
            panic!("chord")
        };
        assert_eq!(
            km.validate(&Action::NewTab, &c.to_string_canonical()),
            Err(BindError::Conflict(Action::ClosePane))
        );
        let Capture::Chord(c) = chord_from_keystroke("c", true, false, false, false) else {
            panic!("chord")
        };
        assert_eq!(
            km.validate(&Action::NewTab, &c.to_string_canonical()),
            Err(BindError::ReservedByTerminal)
        );
        let Capture::Chord(c) = chord_from_keystroke("k", false, false, false, true) else {
            panic!("chord")
        };
        assert!(
            km.validate(&Action::NewGroup, &c.to_string_canonical())
                .is_ok()
        );
    }

    #[test]
    fn section_navigation_clamps() {
        assert_eq!(
            step_section(SettingsSection::Appearance, -1),
            SettingsSection::Appearance
        );
        assert_eq!(
            step_section(SettingsSection::Appearance, 1),
            SettingsSection::Background
        );
        assert_eq!(
            step_section(SettingsSection::Keybindings, 1),
            SettingsSection::QuickCommands
        );
        assert_eq!(step_section(SettingsSection::Ai, 1), SettingsSection::Ai);
    }

    #[test]
    fn the_page_list_is_one_tab_stop() {
        let n = SECTIONS.len();
        for marked in [None, Some(0), Some(5), Some(n - 1)] {
            let stops = nav_tab_stops(n, marked);
            assert_eq!(stops.len(), n);
            assert_eq!(stops.iter().filter(|s| **s).count(), 1, "{marked:?}");
            assert!(stops[marked.unwrap_or(0)], "{marked:?}");
        }
        assert!(nav_tab_stops(0, None).is_empty());
    }

    /// The pages by topic, in the order the owner chose (2026-12-03): what a terminal looks like
    /// first, then how it behaves, then the window, connections, keys and the rest. Every page
    /// is listed once, and the store's pages each have one.
    #[test]
    fn the_pages_are_by_topic_and_each_registry_page_has_one() {
        let names: Vec<&str> = SECTIONS.iter().map(|(_, n)| *n).collect();
        assert_eq!(
            names,
            [
                "Appearance",
                "Background",
                "Terminal",
                "Shell",
                "Window",
                "Connections",
                "Keybindings",
                "Quick commands",
                "Profiles",
                "Logging",
                "Security",
                "Updates and sync",
                "AI assistant",
            ]
        );
        for info in nekoterm_store::settings_registry::all() {
            if let Some(page) = info.page {
                let sec = search::section_of(page);
                assert!(
                    SECTIONS.iter().any(|(s, _)| *s == sec),
                    "{} has no page",
                    info.key
                );
                assert_eq!(search::section_label(sec), page.label(), "{}", info.key);
            }
        }
    }

    #[test]
    fn theme_export_suggested_name_sanitizes_and_adds_extension() {
        assert_eq!(
            theme_export_suggested_name("NekoTerm Dark"),
            "NekoTerm Dark.nekotheme"
        );
        assert_eq!(theme_export_suggested_name("a/b:c*d"), "a-b-c-d.nekotheme");
        assert_eq!(theme_export_suggested_name("..."), "theme.nekotheme");
    }

    #[test]
    fn keybindings_are_grouped_and_filtered() {
        let mut overrides = BTreeMap::new();
        overrides.insert("open_bookmark:id=bm1".to_string(), "ctrl-alt-j".to_string());
        let km = Keymap::from_overrides(&overrides);
        let groups = grouped_keybinding_rows(&km, "", &|id| {
            (id == "bm1").then(|| "Staging Web".to_string())
        });
        assert!(!groups.is_empty());
        let order: Vec<_> = groups.iter().map(|(g, _)| *g).collect();
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(order, sorted);

        let filtered = grouped_keybinding_rows(&km, "staging", &|id| {
            (id == "bm1").then(|| "Staging Web".to_string())
        });
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, crate::discover::Group::Connections);
        assert_eq!(
            filtered[0].1,
            vec![Action::OpenBookmark {
                id: "bm1".to_string()
            }]
        );

        let by_chord = grouped_keybinding_rows(&km, "ctrl+shift+t", &|_| None);
        assert!(by_chord.iter().any(|(_, v)| v.contains(&Action::NewTab)));

        assert!(grouped_keybinding_rows(&km, "no-such-xyz", &|_| None).is_empty());
    }
}

#[cfg(test)]
mod merge_tests {
    use super::merge_keybindings;
    use std::collections::BTreeMap;

    fn m(v: &[(&str, &str)]) -> BTreeMap<String, String> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    /// Settings opened with one set of keybindings; an import wrote others; the dialog saves its
    /// own change: the import's bindings must survive.
    #[test]
    fn a_save_keeps_bindings_changed_elsewhere_since_the_dialog_opened() {
        let base = m(&[("new_tab", "alt-1")]);
        let new = m(&[("new_tab", "alt-1"), ("close_tab", "alt-2")]);
        let stored_now = m(&[("new_tab", "alt-1"), ("open_bookmark:id=x", "ctrl-alt-j")]);
        let merged = merge_keybindings(&base, &new, &stored_now);
        assert_eq!(
            merged.get("open_bookmark:id=x").map(String::as_str),
            Some("ctrl-alt-j")
        );
        assert_eq!(merged.get("close_tab").map(String::as_str), Some("alt-2"));
        // Nothing changed elsewhere: the result is exactly the dialog's list.
        assert_eq!(merge_keybindings(&base, &new, &base), new);
        // A reset in the dialog removes the stored entry.
        assert!(!merge_keybindings(&new, &base, &new).contains_key("close_tab"));
    }

    #[test]
    fn clear_all_keybindings_wipes_externally_added_entries_outside_kb_base() {
        let mut s = nekoterm_store::settings::AppSettings::default();
        s.keybindings.insert("new_tab".into(), "alt-1".into());
        s.keybindings
            .insert("open_bookmark:id=ext".into(), "ctrl-alt-k".into());
        super::clear_all_keybindings(&mut s);
        assert!(s.keybindings.is_empty());
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn toolbar_position_and_label_mode_queued_together_both_persist(cx: &mut gpui::TestAppContext) {
        use super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, px, size};
        use nekoterm_store::toolbar::{ToolbarLabelMode, ToolbarPosition, load_from_settings};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc.clone()));

        let (dialog, cx): (_, &mut VisualTestContext) = cx
            .add_window_view(|window, cx| SettingsDialog::new(SettingsSection::Window, window, cx));
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        dialog.update(cx, |d, cx| {
            d.set_toolbar_position(ToolbarPosition::Top, cx);
            d.set_toolbar_label_mode(ToolbarLabelMode::Labels, cx);
            assert!(d.pending.contains_key("toolbar.position"));
            assert!(d.pending.contains_key("toolbar.label_mode"));
            d.flush(cx);
        });
        cx.run_until_parked();

        let saved = svc.store().settings().unwrap();
        let cfg = load_from_settings(&saved);
        assert_eq!(cfg.position, ToolbarPosition::Top);
        assert_eq!(cfg.label_mode, ToolbarLabelMode::Labels);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn replace_conflict_is_atomic_on_essential_second_conflict_and_multiway_non_essential(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{KeyEdit, PendingConflict, SettingsDialog, SettingsSection};
        use crate::actions::{Action, Keymap};
        use gpui::{VisualTestContext, px, size};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc));

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Keybindings, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // Case 1: two-way conflict where the second conflicting action is essential (Settings) -> must NOT unbind first action!
        dialog.update(cx, |d, cx| {
            let essential_chord = Keymap::from_overrides(&BTreeMap::new())
                .chords(&Action::Settings)
                .first()
                .expect("Settings default chord")
                .to_string_canonical();
            let mut overrides = BTreeMap::new();
            overrides.insert(Action::ToggleSidebar.text(), essential_chord.clone());
            d.keymap = Keymap::from_overrides(&overrides);
            let before = d.keymap.overrides();
            d.key_edit = KeyEdit::Conflict(PendingConflict {
                action: Action::CloseTab,
                chord: essential_chord,
                other: Action::ToggleSidebar,
            });
            d.replace_conflict(cx);
            assert_eq!(
                d.keymap.overrides(),
                before,
                "failing on second essential conflict must leave self.keymap completely untouched"
            );
            assert!(d.key_msg.is_some());
        });

        // Case 2: two-way conflict where both conflicting actions are non-essential -> both unbound atomically!
        dialog.update(cx, |d, cx| {
            let mut overrides = BTreeMap::new();
            overrides.insert(Action::ToggleSidebar.text(), "alt-7".into());
            overrides.insert(Action::FocusSidebar.text(), "alt-7".into());
            d.keymap = Keymap::from_overrides(&overrides);
            d.key_edit = KeyEdit::Conflict(PendingConflict {
                action: Action::FocusSearch,
                chord: "alt-7".into(),
                other: Action::ToggleSidebar,
            });
            d.replace_conflict(cx);
            assert!(d.keymap.chords(&Action::ToggleSidebar).is_empty());
            assert!(d.keymap.chords(&Action::FocusSidebar).is_empty());
            assert_eq!(d.keymap.chords(&Action::FocusSearch).len(), 1);
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn deleting_active_theme_resets_saved_theme_id_and_render_themes_never_blanks(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, px, size};
        use nekoterm_store::theme::{DEFAULT_DARK_ID, builtin_themes};

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let custom = store
            .duplicate_theme(DEFAULT_DARK_ID, "Custom Active")
            .unwrap();
        store
            .update_settings(|s| s.theme_id = custom.id.clone())
            .unwrap();
        let all_themes = store.list_themes().unwrap();
        let saved = store.settings().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(saved)));
            app.set_global(crate::app::ThemesGlobal(std::sync::Arc::new(all_themes)));
        });

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::Appearance, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // Simulate deleting the active custom theme from ThemesGlobal before pick updates:
        // render_themes must fall back via find_theme and follow the fallback id.
        cx.update(|_, app| {
            app.set_global(crate::app::ThemesGlobal(std::sync::Arc::new(
                builtin_themes(),
            )));
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        dialog.read_with(cx, |d, _| {
            assert_eq!(d.pick.chosen(), DEFAULT_DARK_ID);
        });

        // Also verify delete_selected's callback resets active s.theme_id in store to DEFAULT_DARK_ID.
        let custom2 = svc
            .store()
            .duplicate_theme(DEFAULT_DARK_ID, "Custom Active 2")
            .unwrap();
        svc.store()
            .update_settings(|s| s.theme_id = custom2.id.clone())
            .unwrap();
        dialog.update(cx, |d, cx| {
            d.s.theme_id = custom2.id.clone();
            d.on_theme_deleted(&custom2.id, cx);
            assert_eq!(d.s.theme_id, DEFAULT_DARK_ID);
            assert_eq!(d.pick.chosen(), DEFAULT_DARK_ID);
        });
        cx.run_until_parked();
        assert_eq!(svc.store().settings().unwrap().theme_id, DEFAULT_DARK_ID);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn deferred_resync_completes_before_json_on_writes_settled_exports_settings(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{SettingsDialog, SettingsSection};
        use gpui::{VisualTestContext, px, size};
        use std::cell::RefCell;
        use std::rc::Rc;

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc.clone()));

        let (dialog, cx): (_, &mut VisualTestContext) = cx
            .add_window_view(|window, cx| SettingsDialog::new(SettingsSection::Window, window, cx));
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        let settled: Rc<RefCell<Vec<(bool, nekoterm_store::settings::AppSettings)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let settled_hook = settled.clone();

        // Case 1: Write settles while resync_deferred is true. Store already holds newer
        // scrollback_lines = 4242 written elsewhere. json_on_writes_settled must NOT run
        // synchronously with stale pre-resync self.s; it must run after apply_resync with 4242.
        let stale_saved = svc.store().settings().unwrap();
        assert_ne!(stale_saved.scrollback_lines, 4242);
        svc.store()
            .update_settings(|s| s.scrollback_lines = 4242)
            .unwrap();

        dialog.update(cx, |d, cx| {
            d.test_json_settle = Some(settled_hook);
            let seq = d.writes.begin();
            d.sync_resync(cx);
            assert!(d.resync_deferred);
            d.finish_tracked_write(seq, false, Some(stale_saved.clone()), cx);
        });
        assert!(
            settled.borrow().is_empty(),
            "json_on_writes_settled must wait for deferred resync_from_store before exporting"
        );
        cx.run_until_parked();
        {
            let calls = settled.borrow();
            assert_eq!(
                calls.len(),
                1,
                "expected exactly one settled call: {calls:?}"
            );
            assert!(calls[0].0, "resynced settle must pass persisted=true");
            assert_eq!(
                calls[0].1.scrollback_lines, 4242,
                "exported settings must reflect resynced store state, not stale pre-resync self.s"
            );
            let exported = nekoterm_store::settings_json::export(&calls[0].1);
            assert!(
                exported.contains("\"scrollback_lines\": 4242"),
                "{exported}"
            );
        }
        settled.borrow_mut().clear();

        // Case 2: Superseded resync (a second sync_resync bumps resync_gen while the first
        // deferred resync is in flight) must still settle once with the newest store state.
        svc.store()
            .update_settings(|s| s.scrollback_lines = 7777)
            .unwrap();
        dialog.update(cx, |d, cx| {
            let seq = d.writes.begin();
            d.sync_resync(cx);
            d.finish_tracked_write(seq, false, Some(stale_saved.clone()), cx);
            // Supersede the in-flight resync_from_store with a newer one.
            d.sync_resync(cx);
        });
        cx.run_until_parked();
        {
            let calls = settled.borrow();
            assert_eq!(calls.len(), 1, "superseded resync must settle exactly once");
            assert!(calls[0].0);
            assert_eq!(calls[0].1.scrollback_lines, 7777);
        }
        settled.borrow_mut().clear();

        // Case 3: Normal settle with resync_deferred == false settles immediately.
        let mut immediate_saved = svc.store().settings().unwrap();
        immediate_saved.scrollback_lines = 8888;
        dialog.update(cx, |d, cx| {
            let seq = d.writes.begin();
            assert!(!d.resync_deferred);
            d.finish_tracked_write(seq, false, Some(immediate_saved), cx);
        });
        {
            let calls = settled.borrow();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].0);
            assert_eq!(calls[0].1.scrollback_lines, 8888);
        }
        settled.borrow_mut().clear();

        // Case 4: Resync failure (Services unavailable) settles with persisted=false so
        // pending_open is never stranded.
        cx.update(|_, app| {
            app.remove_global::<crate::app::Services>();
        });
        dialog.update(cx, |d, cx| {
            let seq = d.writes.begin();
            d.sync_resync(cx);
            d.finish_tracked_write(seq, false, Some(stale_saved), cx);
        });
        cx.run_until_parked();
        {
            let calls = settled.borrow();
            assert_eq!(
                calls.len(),
                1,
                "failed resync must still settle pending_open"
            );
            assert!(
                !calls[0].0,
                "failed resync must settle with persisted=false"
            );
        }
    }

    #[test]
    fn stale_keychain_check_predicate_rejects_epoch_mismatch_and_masks_checked_flag() {
        assert!(!super::keychain_check_is_stale(true, 2, 2));
        assert!(super::keychain_check_is_stale(true, 2, 3));
        assert!(!super::keychain_check_is_stale(false, 2, 3));

        assert!(super::effective_keychain_checked(true, false));
        assert!(
            !super::effective_keychain_checked(true, true),
            "stale keychain check must not hide the Check button"
        );
        assert!(!super::effective_keychain_checked(false, false));
        assert!(!super::effective_keychain_checked(false, true));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn leave_section_clears_quick_and_profile_editing_so_backdrop_can_close(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{SettingsDialog, SettingsSection, profiles, quick_commands};
        use crate::app::AppRequest;
        use gpui::{VisualTestContext, px, size};
        use std::cell::Cell;
        use std::rc::Rc;

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc));

        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            SettingsDialog::new(SettingsSection::QuickCommands, window, cx)
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        let closed = Rc::new(Cell::new(0usize));
        let closed2 = closed.clone();
        let _sub = cx.update(|_, app| {
            app.subscribe(&dialog, move |_, ev: &AppRequest, _| {
                if matches!(ev, AppRequest::CloseDialog) {
                    closed2.set(closed2.get() + 1);
                }
            })
        });

        // Open quick-command editor, then switch to Profiles: quick.editing must be cleared.
        dialog.update(cx, |d, cx| {
            d.quick.editing = Some(quick_commands::Editing {
                id: None,
                enter: false,
                err: None,
                base: None,
                stored_changed: false,
            });
            d.switch_section(SettingsSection::Profiles, cx);
            assert!(
                d.quick.editing.is_none(),
                "leaving QuickCommands must clear quick.editing"
            );
            // Open profile name editor, then switch to Terminal: pf.editing must be cleared.
            d.pf.editing = Some(profiles::NameEdit::New);
            d.switch_section(SettingsSection::Terminal, cx);
            assert!(
                d.pf.editing.is_none(),
                "leaving Profiles must clear pf.editing"
            );
            d.close_from_backdrop(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            closed.get(),
            1,
            "backdrop click on Terminal must close dialog once transient section edits were cleared"
        );
    }
}

#[cfg(test)]
mod checkbox_click_scan {
    //! A click listener must read the value it flips at the click. A name bound outside the
    //! listener (a render-time local) is what was true when the row was drawn; two clicks before
    //! the next frame then write the same value. This scans the source of the files below.

    /// The source files scanned: the Settings dialog and its pages, the bookmark editor, the
    /// Fleet Diff panel and the AI panel. Other files with click listeners are not covered.
    const FILES: &[(&str, &str)] = &[
        ("settings_ui.rs", include_str!("settings_ui.rs")),
        (
            "settings_ui/background.rs",
            include_str!("settings_ui/background.rs"),
        ),
        (
            "settings_ui/env_labels.rs",
            include_str!("settings_ui/env_labels.rs"),
        ),
        (
            "settings_ui/json_view.rs",
            include_str!("settings_ui/json_view.rs"),
        ),
        (
            "settings_ui/logging.rs",
            include_str!("settings_ui/logging.rs"),
        ),
        (
            "settings_ui/preview.rs",
            include_str!("settings_ui/preview.rs"),
        ),
        (
            "settings_ui/profiles.rs",
            include_str!("settings_ui/profiles.rs"),
        ),
        (
            "settings_ui/quick_commands.rs",
            include_str!("settings_ui/quick_commands.rs"),
        ),
        (
            "settings_ui/resync.rs",
            include_str!("settings_ui/resync.rs"),
        ),
        (
            "settings_ui/search.rs",
            include_str!("settings_ui/search.rs"),
        ),
        (
            "settings_ui/secrets_where.rs",
            include_str!("settings_ui/secrets_where.rs"),
        ),
        (
            "settings_ui/theme_editor.rs",
            include_str!("settings_ui/theme_editor.rs"),
        ),
        (
            "settings_ui/theme_pick.rs",
            include_str!("settings_ui/theme_pick.rs"),
        ),
        ("editor/mod.rs", include_str!("editor/mod.rs")),
        ("editor/stream_ui.rs", include_str!("editor/stream_ui.rs")),
        ("toolbar_editor.rs", include_str!("toolbar_editor.rs")),
        ("fleet_diff_panel.rs", include_str!("fleet_diff_panel.rs")),
        ("ai_panel.rs", include_str!("ai_panel.rs")),
    ];

    const TEST_MOD: &str = "\n#[cfg(test)]\nmod ";

    /// The code of a file: line endings as LF, and nothing from its first test module on.
    fn code_of(name: &str, src: &str) -> String {
        let src = src.replace("\r\n", "\n");
        let cut = src.find(TEST_MOD);
        // settings_ui.rs holds this very test: without the cut it would scan its own samples.
        assert!(
            cut.is_some() || name != "settings_ui.rs",
            "the test-module marker is gone from {name}; the scan would read its own tests"
        );
        let code = &src[..cut.unwrap_or(src.len())];
        assert!(code.len() > 500, "{name}: almost nothing left to scan");
        code.to_string()
    }

    fn is_ident(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }

    /// `src` with comments, string literals and char literals blanked (same length), so
    /// brackets and names inside them do not count.
    fn blank_literals(src: &str) -> String {
        let cs: Vec<char> = src.chars().collect();
        let mut out = cs.clone();
        let mut i = 0;
        while i < cs.len() {
            match cs[i] {
                '/' if cs.get(i + 1) == Some(&'/') => {
                    while i < cs.len() && cs[i] != '\n' {
                        out[i] = ' ';
                        i += 1;
                    }
                }
                '"' => {
                    out[i] = ' ';
                    i += 1;
                    while i < cs.len() && cs[i] != '"' {
                        if cs[i] == '\\' && i + 1 < cs.len() {
                            out[i] = ' ';
                            i += 1;
                        }
                        if cs[i] != '\n' {
                            out[i] = ' ';
                        }
                        i += 1;
                    }
                    if i < cs.len() {
                        out[i] = ' ';
                    }
                    i += 1;
                }
                '\'' => {
                    // A char literal ('x' or '\x') but not a lifetime ('a).
                    let close = if cs.get(i + 1) == Some(&'\\') {
                        i + 3
                    } else {
                        i + 2
                    };
                    if cs.get(close) == Some(&'\'') {
                        for o in out.iter_mut().take(close + 1).skip(i) {
                            *o = ' ';
                        }
                        i = close + 1;
                    } else {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        out.into_iter().collect()
    }

    /// The body of every `cx.listener(` call in `src` (already blanked), paren-balanced.
    fn listener_bodies(src: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(i) = src[from..].find("cx.listener(") {
            let start = from + i + "cx.listener(".len();
            let mut depth = 1usize;
            let mut end = src.len();
            for (k, ch) in src[start..].char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = start + k;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push(&src[start..end]);
            from = start;
        }
        out
    }

    /// The identifier that starts `s`, if any.
    fn ident_at(s: &str) -> &str {
        let n = s.find(|c: char| !is_ident(c)).unwrap_or(s.len());
        &s[..n]
    }

    /// The names a listener binds itself, each with the offset in `body` from which it is bound:
    /// closure parameters from the start; a `let` or `for` pattern only after its statement
    /// (up to the next `;` or `{`), so `let on = !on;` does not excuse its own initializer.
    fn bound_names(body: &str) -> Vec<(&str, usize)> {
        let mut names: Vec<(&str, usize)> = Vec::new();
        if let Some(a) = body.find('|')
            && let Some(b) = body[a + 1..].find('|')
        {
            for part in body[a + 1..a + 1 + b].split(',') {
                let n = ident_at(
                    part.trim()
                        .trim_start_matches("mut ")
                        .trim_start_matches('&'),
                );
                if !n.is_empty() {
                    names.push((n, 0));
                }
            }
        }
        for kw in ["let ", "for "] {
            for (i, _) in body.match_indices(kw) {
                if i > 0 && is_ident(body[..i].chars().next_back().unwrap_or(' ')) {
                    continue;
                }
                let rest = body[i + kw.len()..].trim_start();
                let rest = rest.strip_prefix("mut ").unwrap_or(rest).trim_start();
                let rest = rest.trim_start_matches(['(', '&']);
                let from = body[i..].find([';', '{']).map_or(body.len(), |k| i + k);
                names.push((ident_at(rest), from));
            }
        }
        names
    }

    /// Plain local names the listener flips or branches on that it does not bind itself:
    /// `!name` (not a call, field, path or comparison) and `if name {`. They hold what was
    /// drawn, not what is now.
    fn captured_negations(body: &str) -> Vec<String> {
        let bound = bound_names(body);
        let mut found = Vec::new();
        let check = |name: &str, at: usize, after: &str, found: &mut Vec<String>| {
            if name.is_empty()
                || !name.starts_with(|c: char| c.is_ascii_lowercase())
                || matches!(name, "let" | "true" | "false" | "self" | "this" | "if")
                || bound.iter().any(|(n, from)| *n == name && at >= *from)
            {
                return;
            }
            let after = after.trim_start();
            if after.starts_with(['(', '.', ':', '=', '!', '[']) {
                return;
            }
            found.push(name.to_string());
        };
        for (i, _) in body.match_indices('!') {
            if i > 0 && is_ident(body[..i].chars().next_back().unwrap_or(' ')) {
                continue;
            }
            let rest = &body[i + 1..];
            let name = ident_at(rest);
            check(name, i, &rest[name.len()..], &mut found);
        }
        for (i, _) in body.match_indices("if ") {
            if i > 0 && is_ident(body[..i].chars().next_back().unwrap_or(' ')) {
                continue;
            }
            let rest = &body[i + 3..];
            let name = ident_at(rest);
            let after = rest[name.len()..].trim_start();
            if after.starts_with('{') {
                check(name, i, "", &mut found);
            }
        }
        found
    }

    #[test]
    fn every_settings_checkbox_reads_the_value_at_the_click() {
        let mut bad: Vec<String> = Vec::new();
        for (name, src) in FILES {
            let code = blank_literals(&code_of(name, src));
            for body in listener_bodies(&code) {
                for n in captured_negations(body) {
                    bad.push(format!("{name}: {n}"));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "a click listener flips a value captured at render ({bad:?}); read it at the click (this.s, this.m, the live store)"
        );
    }

    #[test]
    fn the_scan_sees_a_captured_flip_and_ignores_a_read_at_the_click() {
        let scan = |b: &str| captured_negations(&blank_literals(b));
        assert_eq!(
            scan("move |this, _e, _w, cx| { let on = !sync_auto; }"),
            vec!["sync_auto".to_string()]
        );
        assert!(scan("move |this, _e, _w, cx| { let on = !read(&this.s); }").is_empty());
        assert!(scan("move |this, _e, _w, cx| { if !this.open {} }").is_empty());
        assert!(scan("move |this, _e, _w, cx| { let a = 1; let on = !a; }").is_empty());
        // Shadowing: the initializer of `let on = !on;` still reads the captured one.
        assert_eq!(
            scan("move |this, _e, _w, cx| { let on = !on; this.set(on); }"),
            vec!["on".to_string()]
        );
        assert!(scan("move |this, _e, _w, cx| { let on = this.read(); let v = !on; }").is_empty());
        // A binding of a longer name does not bind the shorter one.
        assert_eq!(
            scan("move |this, _e, _w, cx| { let only = 1; let v = !on; }"),
            vec!["on".to_string()]
        );
        // A captured name as the condition of an `if`.
        assert_eq!(
            scan(
                "move |this, _e, _w, cx| { let next = if is_override { None } else { Some(1) }; }"
            ),
            vec!["is_override".to_string()]
        );
        assert!(scan("move |this, _e, _w, cx| { if let Some(x) = y {} }").is_empty());
        // Brackets and negations inside text do not count.
        let bodies = |s: &str| listener_bodies(&blank_literals(s)).len();
        assert_eq!(
            bodies("a(cx.listener(move |t| { f(\")\"); g('('); !x }), 1) b(cx.listener(|t| 1))"),
            2
        );
        assert!(scan("move |this| { log(\"!nope\"); }").is_empty());
    }
}
