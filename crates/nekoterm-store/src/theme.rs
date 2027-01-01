//! Terminal colour themes: model, built-ins, own text format, user-theme CRUD.
//!
//! Conversion to the GUI's current `crates/nekoterm/src/theme.rs::Theme` is
//! mechanical (see the crate README): `Color { r, g, b }` maps 1:1 to
//! `alacritty_terminal::vte::ansi::Rgb { r, g, b }`, `selection_bg` becomes
//! `selection`, and `ui_colors()` supplies the four window-chrome colours.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::util::{new_id, now_ms};

pub const DEFAULT_DARK_ID: &str = "builtin:neko-dark";
pub const DEFAULT_LIGHT_ID: &str = "builtin:neko-light";
pub const HIGH_CONTRAST_DARK_ID: &str = "builtin:high-contrast-dark";
pub const HIGH_CONTRAST_LIGHT_ID: &str = "builtin:high-contrast-light";

/// 8-bit sRGB colour, serialised as `"#rrggbb"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const fn new(r: u8, g: u8, b: u8) -> Color {
        Color { r, g, b }
    }
    pub const fn hex(v: u32) -> Color {
        Color {
            r: (v >> 16) as u8,
            g: (v >> 8) as u8,
            b: v as u8,
        }
    }
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
    pub fn parse(s: &str) -> Result<Color> {
        let t = s.trim().trim_start_matches('#');
        let bad = || Error::ThemeParse(format!("bad colour {s:?}"));
        let v = match t.len() {
            6 => u32::from_str_radix(t, 16).map_err(|_| bad())?,
            3 => {
                let n = u32::from_str_radix(t, 16).map_err(|_| bad())?;
                let (r, g, b) = ((n >> 8) & 15, (n >> 4) & 15, n & 15);
                (r * 17) << 16 | (g * 17) << 8 | (b * 17)
            }
            _ => return Err(bad()),
        };
        Ok(Color::hex(v))
    }
    /// `#rrggbb` exactly: a `#` and six hex digits, nothing around them. Stricter than
    /// [`Color::parse`], for stored values whose shape is checked (`ui.window_tint`).
    pub fn parse_hex6(s: &str) -> Option<Color> {
        let digits = s.strip_prefix('#')?;
        if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(digits, 16).ok().map(Color::hex)
    }
    /// Linear blend: `t = 0` is `self`, `t = 1` is `other`.
    pub fn mix(self, other: Color, t: f32) -> Color {
        let f = |a: u8, b: u8| {
            (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Color {
            r: f(self.r, other.r),
            g: f(self.g, other.g),
            b: f(self.b, other.b),
        }
    }
    /// Relative luminance in 0..1 (sRGB, rec. 709 weights on gamma values).
    pub fn luma(self) -> f32 {
        (0.2126 * f32::from(self.r) + 0.7152 * f32::from(self.g) + 0.0722 * f32::from(self.b))
            / 255.0
    }
}

impl From<(u8, u8, u8)> for Color {
    fn from((r, g, b): (u8, u8, u8)) -> Self {
        Color { r, g, b }
    }
}

impl Serialize for Color {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}
impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Color::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    Dark,
    Light,
}

/// Window-chrome colours (tab bar, accents).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiColors {
    pub accent: Color,
    pub tab_bar_bg: Color,
    pub tab_active_bg: Color,
    pub tab_text: Color,
    pub tab_text_dim: Color,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Theme {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Where the palette comes from / licence note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub appearance: Appearance,
    pub foreground: Color,
    pub background: Color,
    pub cursor: Color,
    /// Colour of the glyph under a block cursor; `None` = renderer decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_text: Option<Color>,
    pub selection_bg: Color,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_fg: Option<Color>,
    /// 0-7 normal, 8-15 bright.
    pub ansi: [Color; 16],
    /// Explicit window-chrome colours; derived from the palette when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<UiColors>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Theme {
    /// The chrome colours: explicit if set, otherwise derived from the palette.
    pub fn ui_colors(&self) -> UiColors {
        if let Some(u) = self.ui {
            return u;
        }
        let toward = Color::new(0, 0, 0);
        let amount = if self.appearance == Appearance::Dark {
            0.25
        } else {
            0.06
        };
        UiColors {
            accent: self.ansi[4],
            tab_bar_bg: self.background.mix(toward, amount),
            tab_active_bg: self.background,
            tab_text: self.foreground,
            tab_text_dim: self.foreground.mix(self.background, 0.5),
        }
    }

    pub fn is_builtin(&self) -> bool {
        self.id.starts_with("builtin:")
    }

    /// Our own compact export format: `key = #rrggbb` lines.
    pub fn to_text(&self) -> String {
        let mut s = String::from("# nekoterm theme v1\n");
        s += &format!("name = {}\n", self.name);
        if let Some(a) = &self.author {
            s += &format!("author = {a}\n");
        }
        if let Some(a) = &self.source {
            s += &format!("source = {a}\n");
        }
        s += &format!(
            "appearance = {}\n",
            if self.appearance == Appearance::Dark {
                "dark"
            } else {
                "light"
            }
        );
        s += &format!(
            "foreground = {}\nbackground = {}\ncursor = {}\n",
            self.foreground.to_hex(),
            self.background.to_hex(),
            self.cursor.to_hex()
        );
        if let Some(c) = self.cursor_text {
            s += &format!("cursor_text = {}\n", c.to_hex());
        }
        s += &format!("selection_bg = {}\n", self.selection_bg.to_hex());
        if let Some(c) = self.selection_fg {
            s += &format!("selection_fg = {}\n", c.to_hex());
        }
        for (i, c) in self.ansi.iter().enumerate() {
            s += &format!("color{i} = {}\n", c.to_hex());
        }
        if let Some(u) = self.ui {
            s += &format!(
                "ui_accent = {}\nui_tab_bar_bg = {}\nui_tab_active_bg = {}\nui_tab_text = {}\nui_tab_text_dim = {}\n",
                u.accent.to_hex(), u.tab_bar_bg.to_hex(), u.tab_active_bg.to_hex(), u.tab_text.to_hex(), u.tab_text_dim.to_hex()
            );
        }
        s
    }

    /// Parse [`Theme::to_text`] output. Unknown keys are ignored; the id is
    /// freshly generated (it is an export format, not an identity).
    pub fn from_text(text: &str) -> Result<Theme> {
        let mut kv = std::collections::HashMap::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| {
                Error::ThemeParse(format!("line {}: expected `key = value`", n + 1))
            })?;
            kv.insert(k.trim().to_string(), v.trim().to_string());
        }
        let col = |k: &str| -> Result<Color> {
            Color::parse(
                kv.get(k)
                    .ok_or_else(|| Error::ThemeParse(format!("missing `{k}`")))?,
            )
        };
        let opt =
            |k: &str| -> Result<Option<Color>> { kv.get(k).map(|v| Color::parse(v)).transpose() };
        let mut ansi = [Color::default(); 16];
        for (i, slot) in ansi.iter_mut().enumerate() {
            *slot = col(&format!("color{i}"))?;
        }
        let ui = if kv.contains_key("ui_accent") {
            Some(UiColors {
                accent: col("ui_accent")?,
                tab_bar_bg: col("ui_tab_bar_bg")?,
                tab_active_bg: col("ui_tab_active_bg")?,
                tab_text: col("ui_tab_text")?,
                tab_text_dim: col("ui_tab_text_dim")?,
            })
        } else {
            None
        };
        Ok(Theme {
            id: new_id(),
            name: kv
                .get("name")
                .cloned()
                .unwrap_or_else(|| "Imported theme".into()),
            author: kv.get("author").cloned(),
            source: kv.get("source").cloned(),
            appearance: if kv.get("appearance").map(String::as_str) == Some("light") {
                Appearance::Light
            } else {
                Appearance::Dark
            },
            foreground: col("foreground")?,
            background: col("background")?,
            cursor: col("cursor")?,
            cursor_text: opt("cursor_text")?,
            selection_bg: col("selection_bg")?,
            selection_fg: opt("selection_fg")?,
            ansi,
            ui,
            extra: Map::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Built-in themes
// ---------------------------------------------------------------------------

struct B {
    id: &'static str,
    name: &'static str,
    source: &'static str,
    light: bool,
    fg: u32,
    bg: u32,
    cursor: u32,
    cursor_text: Option<u32>,
    sel_bg: u32,
    sel_fg: Option<u32>,
    ansi: [u32; 16],
}

impl B {
    fn build(&self) -> Theme {
        Theme {
            id: self.id.to_string(),
            name: self.name.to_string(),
            author: None,
            source: Some(self.source.to_string()),
            appearance: if self.light {
                Appearance::Light
            } else {
                Appearance::Dark
            },
            foreground: Color::hex(self.fg),
            background: Color::hex(self.bg),
            cursor: Color::hex(self.cursor),
            cursor_text: self.cursor_text.map(Color::hex),
            selection_bg: Color::hex(self.sel_bg),
            selection_fg: self.sel_fg.map(Color::hex),
            ansi: self.ansi.map(Color::hex),
            ui: None,
            extra: Map::new(),
        }
    }
}

// Palettes below are taken from the mbadolato/iTerm2-Color-Schemes collection
// (MIT licence, https://github.com/mbadolato/iTerm2-Color-Schemes), which
// redistributes each upstream scheme under its own permissive licence:
//   Dracula        https://draculatheme.com           (MIT)
//   Nord           https://www.nordtheme.com          (MIT)
//   Gruvbox        https://github.com/morhetz/gruvbox (MIT / dual licensed)
//   Tokyo Night    https://github.com/enkia/tokyo-night-vscode-theme (MIT)
//   Solarized      https://ethanschoonover.com/solarized (MIT)
//   One Half Dark  https://github.com/sonph/onehalf   (MIT)
// "NekoTerm Dark" is the app's original VS Code-like palette; "NekoTerm Light"
// is our own light counterpart. The test suite checks the third-party entries
// against the real .itermcolors files.
const BUILTINS: &[B] = &[
    B {
        id: DEFAULT_DARK_ID,
        name: "NekoTerm Dark",
        source: "NekoTerm original",
        light: false,
        fg: 0xd4d4d4,
        bg: 0x1e1e1e,
        cursor: 0xe0e0e0,
        cursor_text: None,
        sel_bg: 0x264f78,
        sel_fg: None,
        ansi: [
            0x1e1e1e, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5,
            0x666666, 0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
        ],
    },
    B {
        id: DEFAULT_LIGHT_ID,
        name: "NekoTerm Light",
        source: "NekoTerm original",
        light: true,
        fg: 0x383a42,
        bg: 0xfafafa,
        cursor: 0x526fff,
        cursor_text: None,
        sel_bg: 0xbfceff,
        sel_fg: None,
        ansi: [
            0x383a42, 0xca1243, 0x50a14f, 0xc18401, 0x4078f2, 0xa626a4, 0x0184bc, 0xa0a1a7,
            0x4f525e, 0xe45649, 0x5fb15e, 0xd19a1a, 0x5a8bff, 0xc23fc0, 0x1a9dd6, 0xffffff,
        ],
    },
    B {
        id: "builtin:dracula",
        name: "Dracula",
        source: "Dracula, MIT, draculatheme.com",
        light: false,
        fg: 0xf8f8f2,
        bg: 0x282a36,
        cursor: 0xf8f8f2,
        cursor_text: Some(0x282a36),
        sel_bg: 0x44475a,
        sel_fg: Some(0xffffff),
        ansi: [
            0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
            0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
        ],
    },
    B {
        id: "builtin:nord",
        name: "Nord",
        source: "Nord, MIT, nordtheme.com",
        light: false,
        fg: 0xd8dee9,
        bg: 0x2e3440,
        cursor: 0xeceff4,
        cursor_text: Some(0x282828),
        sel_bg: 0xeceff4,
        sel_fg: Some(0x4c566a),
        ansi: [
            0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
            0x4c566a, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
        ],
    },
    B {
        id: "builtin:gruvbox-dark",
        name: "Gruvbox Dark",
        source: "Gruvbox, MIT, github.com/morhetz/gruvbox",
        light: false,
        fg: 0xebdbb2,
        bg: 0x282828,
        cursor: 0xebdbb2,
        cursor_text: Some(0x282828),
        sel_bg: 0x665c54,
        sel_fg: Some(0xebdbb2),
        ansi: [
            0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
            0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
        ],
    },
    B {
        id: "builtin:gruvbox-light",
        name: "Gruvbox Light",
        source: "Gruvbox, MIT, github.com/morhetz/gruvbox",
        light: true,
        fg: 0x3c3836,
        bg: 0xfbf1c7,
        cursor: 0x3c3836,
        cursor_text: Some(0xfbf1c7),
        sel_bg: 0x3c3836,
        sel_fg: Some(0xfbf1c7),
        ansi: [
            0xfbf1c7, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0x7c6f64,
            0x928374, 0x9d0006, 0x79740e, 0xb57614, 0x076678, 0x8f3f71, 0x427b58, 0x3c3836,
        ],
    },
    B {
        id: "builtin:tokyo-night",
        name: "Tokyo Night",
        source: "Tokyo Night, MIT, github.com/enkia/tokyo-night-vscode-theme",
        light: false,
        fg: 0xc0caf5,
        bg: 0x1a1b26,
        cursor: 0xc0caf5,
        cursor_text: Some(0x15161e),
        sel_bg: 0x33467c,
        sel_fg: Some(0xc0caf5),
        ansi: [
            0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
            0x414868, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xc0caf5,
        ],
    },
    B {
        id: "builtin:solarized-dark",
        name: "Solarized Dark",
        source: "Solarized, MIT, Ethan Schoonover (iTerm2 variant)",
        light: false,
        fg: 0x839496,
        bg: 0x002b36,
        cursor: 0x839496,
        cursor_text: Some(0x073642),
        sel_bg: 0x073642,
        sel_fg: Some(0x93a1a1),
        ansi: [
            0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
            0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
        ],
    },
    B {
        id: "builtin:solarized-light",
        name: "Solarized Light",
        source: "Solarized, MIT, Ethan Schoonover (iTerm2 variant)",
        light: true,
        fg: 0x657b83,
        bg: 0xfdf6e3,
        cursor: 0x657b83,
        cursor_text: Some(0xeee8d5),
        sel_bg: 0xeee8d5,
        sel_fg: Some(0x586e75),
        ansi: [
            0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
            0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
        ],
    },
    B {
        id: "builtin:one-half-dark",
        name: "One Half Dark",
        source: "One Half, MIT, github.com/sonph/onehalf",
        light: false,
        fg: 0xdcdfe4,
        bg: 0x282c34,
        cursor: 0xa3b3cc,
        cursor_text: Some(0xdcdfe4),
        sel_bg: 0x474e5d,
        sel_fg: Some(0xdcdfe4),
        ansi: [
            0x282c34, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4,
            0x5d677a, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4,
        ],
    },
    B {
        id: HIGH_CONTRAST_DARK_ID,
        name: "High Contrast Dark",
        source: "NekoTerm built-in WCAG AAA high-contrast dark theme",
        light: false,
        fg: 0xffffff,
        bg: 0x000000,
        cursor: 0xffffff,
        cursor_text: Some(0x000000),
        sel_bg: 0xffffff,
        sel_fg: Some(0x000000),
        ansi: [
            0x000000, 0xff8585, 0x3ee67c, 0xffeb3b, 0x7cc4ff, 0xf29bff, 0x4de8f4, 0xffffff,
            0xa8a8a8, 0xffa3a3, 0x7af2a2, 0xfff580, 0xa6d8ff, 0xf7bdff, 0x8ff3fa, 0xffffff,
        ],
    },
    B {
        id: HIGH_CONTRAST_LIGHT_ID,
        name: "High Contrast Light",
        source: "NekoTerm built-in WCAG AAA high-contrast light theme",
        light: true,
        fg: 0x000000,
        bg: 0xffffff,
        cursor: 0x000000,
        cursor_text: Some(0xffffff),
        sel_bg: 0x000000,
        sel_fg: Some(0xffffff),
        ansi: [
            0x000000, 0xa40000, 0x005f1f, 0x6b4400, 0x003c9e, 0x7a007a, 0x005566, 0x4a4a4a,
            0x525252, 0x8f0000, 0x004d18, 0x593800, 0x002e7a, 0x610061, 0x004452, 0xffffff,
        ],
    },
];

const DEFAULT_DARK_UI: UiColors = UiColors {
    accent: Color::hex(0x2472c8),
    tab_bar_bg: Color::hex(0x161616),
    tab_active_bg: Color::hex(0x1e1e1e),
    tab_text: Color::hex(0xe0e0e0),
    tab_text_dim: Color::hex(0x8a8a8a),
};

/// All built-in themes, in display order (dark default first).
pub fn builtin_themes() -> Vec<Theme> {
    let mut v: Vec<Theme> = BUILTINS.iter().map(B::build).collect();
    // The app's original dark chrome colours, so adopting the store changes nothing visually.
    if let Some(t) = v.first_mut() {
        t.ui = Some(DEFAULT_DARK_UI);
    }
    v
}

pub fn builtin_theme(id: &str) -> Option<Theme> {
    let idx = BUILTINS.iter().position(|b| b.id == id)?;
    let mut t = BUILTINS[idx].build();
    if idx == 0 {
        t.ui = Some(DEFAULT_DARK_UI);
    }
    Some(t)
}

pub(crate) fn list_user_themes_on(c: &rusqlite::Connection) -> Result<Vec<Theme>> {
    let mut stmt = c.prepare_cached("SELECT data FROM themes ORDER BY name COLLATE NOCASE, id")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(serde_json::from_str(&r?)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Store CRUD for user themes
// ---------------------------------------------------------------------------

impl Store {
    /// Built-ins followed by user themes (by name).
    pub fn list_themes(&self) -> Result<Vec<Theme>> {
        let mut all = builtin_themes();
        all.extend(self.list_user_themes()?);
        Ok(all)
    }

    pub fn list_user_themes(&self) -> Result<Vec<Theme>> {
        self.with_conn(list_user_themes_on)
    }

    pub fn get_theme(&self, id: &str) -> Result<Theme> {
        if let Some(t) = builtin_theme(id) {
            return Ok(t);
        }
        self.with_conn(|c| {
            let data: Option<String> = optional(
                c.prepare_cached("SELECT data FROM themes WHERE id = ?1")?
                    .query_row([id], |r| r.get(0)),
            )?;
            match data {
                Some(d) => Ok(serde_json::from_str(&d)?),
                None => Err(Error::not_found("theme", id)),
            }
        })
    }

    /// The theme named by the `theme_id` setting, falling back to the dark default.
    pub fn active_theme(&self) -> Result<Theme> {
        let id = self.settings()?.theme_id;
        match self.get_theme(&id) {
            Ok(t) => Ok(t),
            Err(Error::NotFound { .. }) => self.get_theme(DEFAULT_DARK_ID),
            Err(e) => Err(e),
        }
    }

    /// Insert a user theme. An empty id gets a fresh one; ids starting with
    /// `builtin:` are rejected.
    pub fn create_theme(&self, mut theme: Theme) -> Result<Theme> {
        if theme.id.is_empty() {
            theme.id = new_id();
        }
        if theme.is_builtin() {
            return Err(Error::ReadOnly(theme.id));
        }
        self.with_tx(|tx| insert_theme(tx, &theme, false))?;
        self.notify_event(&crate::store::StoreEvent::Themes);
        Ok(theme)
    }

    /// Insert one or more user themes atomically in a single transaction, emitting one
    /// [`crate::store::StoreEvent::Themes`] notification on success.
    pub fn create_themes(&self, mut themes: Vec<Theme>) -> Result<Vec<Theme>> {
        if themes.is_empty() {
            return Ok(themes);
        }
        for theme in &mut themes {
            if theme.id.is_empty() {
                theme.id = new_id();
            }
            if theme.is_builtin() {
                return Err(Error::ReadOnly(theme.id.clone()));
            }
        }
        self.with_tx(|tx| {
            for theme in &themes {
                insert_theme(tx, theme, false)?;
            }
            Ok(())
        })?;
        self.notify_event(&crate::store::StoreEvent::Themes);
        Ok(themes)
    }

    pub fn update_theme(&self, theme: &Theme) -> Result<()> {
        if theme.is_builtin() {
            return Err(Error::ReadOnly(theme.id.clone()));
        }
        let n = self.with_conn(|c| {
            Ok(c.prepare_cached(
                "UPDATE themes SET name = ?2, updated_at = ?3, data = ?4 WHERE id = ?1",
            )?
            .execute(rusqlite::params![
                theme.id,
                theme.name,
                now_ms(),
                serde_json::to_string(theme)?
            ])?)
        })?;
        if n == 0 {
            return Err(Error::not_found("theme", &theme.id));
        }
        self.notify_event(&crate::store::StoreEvent::Themes);
        Ok(())
    }

    pub fn delete_theme(&self, id: &str) -> Result<()> {
        if builtin_theme(id).is_some() {
            return Err(Error::ReadOnly(id.to_string()));
        }
        let n = self.with_conn(|c| {
            Ok(c.prepare_cached("DELETE FROM themes WHERE id = ?1")?
                .execute([id])?)
        })?;
        if n == 0 {
            return Err(Error::not_found("theme", id));
        }
        self.notify_event(&crate::store::StoreEvent::Themes);
        Ok(())
    }

    /// Copy any theme (including a built-in) into an editable user theme.
    pub fn duplicate_theme(&self, id: &str, new_name: &str) -> Result<Theme> {
        let mut t = self.get_theme(id)?;
        t.id = new_id();
        t.name = new_name.to_string();
        self.create_theme(t)
    }
}

pub(crate) fn insert_theme(tx: &rusqlite::Connection, t: &Theme, replace: bool) -> Result<()> {
    let sql = if replace {
        "INSERT OR REPLACE INTO themes(id, name, created_at, updated_at, data) VALUES (?1, ?2, ?3, ?3, ?4)"
    } else {
        "INSERT INTO themes(id, name, created_at, updated_at, data) VALUES (?1, ?2, ?3, ?3, ?4)"
    };
    let now = now_ms();
    tx.prepare_cached(sql)?
        .execute(rusqlite::params![
            t.id,
            t.name,
            now,
            serde_json::to_string(t)?
        ])
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(f, _)
                if f.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::AlreadyExists {
                    kind: "theme",
                    id: t.id.clone(),
                }
            }
            e => Error::Db(e),
        })?;
    Ok(())
}

pub(crate) fn optional<T>(r: rusqlite::Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_parse_and_hex() {
        assert_eq!(
            Color::parse("#1e1E1e").unwrap(),
            Color::new(0x1e, 0x1e, 0x1e)
        );
        assert_eq!(Color::parse("fff").unwrap(), Color::new(255, 255, 255));
        assert!(Color::parse("#12345").is_err());
        assert!(Color::parse("zzzzzz").is_err());
        assert_eq!(Color::new(1, 2, 255).to_hex(), "#0102ff");
    }

    #[test]
    fn builtins_are_unique_complete_and_default_matches_app() {
        let all = builtin_themes();
        let ids: std::collections::HashSet<_> = all.iter().map(|t| t.id.clone()).collect();
        assert_eq!(ids.len(), all.len());
        assert!(all.len() >= 8);
        let d = &all[0];
        assert_eq!(d.id, DEFAULT_DARK_ID);
        // Values of crates/nekoterm/src/theme.rs::Theme::dark().
        assert_eq!(d.background, Color::hex(0x1e1e1e));
        assert_eq!(d.ansi[1], Color::hex(0xcd3131));
        assert_eq!(d.ui_colors().tab_bar_bg, Color::hex(0x161616));
        assert!(all.iter().any(|t| t.appearance == Appearance::Light));
    }

    #[test]
    fn derived_ui_colors_are_sane() {
        let t = builtin_theme("builtin:dracula").unwrap();
        let u = t.ui_colors();
        assert_eq!(u.tab_active_bg, t.background);
        assert!(u.tab_bar_bg.luma() < t.background.luma());
    }

    #[test]
    fn text_format_round_trips() {
        for t in builtin_themes() {
            let back = Theme::from_text(&t.to_text()).unwrap();
            assert_eq!(back.name, t.name);
            assert_eq!(back.ansi, t.ansi);
            assert_eq!(back.foreground, t.foreground);
            assert_eq!(back.selection_fg, t.selection_fg);
            assert_eq!(back.cursor_text, t.cursor_text);
            assert_eq!(back.ui, t.ui);
            assert_eq!(back.appearance, t.appearance);
        }
        assert!(Theme::from_text("name = x\n").is_err());
        assert!(Theme::from_text("garbage").is_err());
    }

    #[test]
    fn json_round_trip_keeps_unknown_fields() {
        let mut v = serde_json::to_value(builtin_theme(DEFAULT_LIGHT_ID).unwrap()).unwrap();
        v["future_field"] = serde_json::json!({"x": 1});
        let t: Theme = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&t).unwrap()["future_field"],
            serde_json::json!({"x": 1})
        );
    }

    #[test]
    fn user_theme_crud() {
        let s = Store::open_in_memory().unwrap();
        let base = builtin_theme("builtin:nord").unwrap();
        let copy = s.duplicate_theme(&base.id, "My Nord").unwrap();
        assert!(!copy.is_builtin());
        assert_eq!(s.get_theme(&copy.id).unwrap().name, "My Nord");
        let mut edited = copy.clone();
        edited.name = "Renamed".into();
        edited.ansi[1] = Color::hex(0x123456);
        s.update_theme(&edited).unwrap();
        assert_eq!(s.get_theme(&copy.id).unwrap().ansi[1], Color::hex(0x123456));
        let listed = s.list_themes().unwrap();
        assert_eq!(listed.len(), builtin_themes().len() + 1);
        s.delete_theme(&copy.id).unwrap();
        assert!(matches!(s.get_theme(&copy.id), Err(Error::NotFound { .. })));
        assert!(matches!(
            s.delete_theme(&copy.id),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn builtins_are_read_only() {
        let s = Store::open_in_memory().unwrap();
        assert!(matches!(
            s.delete_theme(DEFAULT_DARK_ID),
            Err(Error::ReadOnly(_))
        ));
        let t = builtin_theme(DEFAULT_DARK_ID).unwrap();
        assert!(matches!(s.update_theme(&t), Err(Error::ReadOnly(_))));
        assert!(matches!(s.create_theme(t), Err(Error::ReadOnly(_))));
    }

    #[test]
    fn active_theme_follows_setting_and_falls_back() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.active_theme().unwrap().id, DEFAULT_DARK_ID);
        s.update_settings(|c| c.theme_id = "builtin:dracula".into())
            .unwrap();
        assert_eq!(s.active_theme().unwrap().name, "Dracula");
        s.update_settings(|c| c.theme_id = "gone".into()).unwrap();
        assert_eq!(s.active_theme().unwrap().id, DEFAULT_DARK_ID);
    }

    #[test]
    fn builtin_theme_matches_builtin_themes() {
        let all = builtin_themes();
        for t in &all {
            assert_eq!(builtin_theme(&t.id).as_ref(), Some(t));
        }
        assert!(builtin_theme("builtin:missing").is_none());
    }
}
