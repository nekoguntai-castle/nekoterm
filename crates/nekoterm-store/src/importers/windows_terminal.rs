//! Windows Terminal `settings.json` importer (JSONC, profiles, and colour schemes).

use std::collections::HashMap;

use serde_json::Value;

use crate::error::{Error, Result};
use crate::exchange::ExportDoc;
use crate::importers::common::{self, IdMint, MAX_BOOKMARKS, MAX_FIELD_LEN, MAX_THEMES};
use crate::importers::{CompetitorFormat, ParsedImport};
use crate::model::{Bookmark, Extra, Group, LocalSession, Session};
use crate::theme::{Color, Theme};

/// True when a parsed JSON value (already JSONC-stripped) looks like Windows Terminal `settings.json`.
pub fn looks_like_windows_terminal(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    if obj.get("format").and_then(Value::as_str).is_some() {
        return false;
    }
    if obj
        .get("$schema")
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("windows-terminal"))
    {
        return true;
    }
    if let Some(profiles) = obj.get("profiles") {
        if profiles.is_object()
            && (profiles.get("list").and_then(Value::as_array).is_some()
                || profiles
                    .get("defaults")
                    .and_then(Value::as_object)
                    .is_some())
        {
            return true;
        }
        if let Some(arr) = profiles.as_array() {
            if arr.iter().any(|p| {
                p.get("guid").is_some()
                    || p.get("commandline").is_some()
                    || p.get("source").is_some()
            }) {
                return true;
            }
        }
    }
    if let Some(schemes) = obj.get("schemes").and_then(Value::as_array) {
        if schemes
            .iter()
            .any(|s| s.get("purple").is_some() || s.get("brightPurple").is_some())
        {
            return true;
        }
    }
    obj.get("defaultProfile").is_some() && obj.get("schemes").is_some()
}

pub fn parse(text: &str) -> Result<ParsedImport> {
    let stripped = common::strip_jsonc(text);
    let root: Value = serde_json::from_str(&stripped)
        .map_err(|e| Error::BadExport(format!("not valid Windows Terminal JSON: {e}")))?;
    let Some(obj) = root.as_object() else {
        return Err(Error::BadExport(
            "Windows Terminal settings.json top level must be a JSON object".into(),
        ));
    };

    let mut doc = ExportDoc::empty();
    let mut warnings: Vec<String> = Vec::new();
    let mut id_mint = IdMint::new("wt");

    // 1. Parse `schemes[]` first so profiles can link `theme_id`.
    let mut scheme_exact: HashMap<String, String> = HashMap::new();
    let mut scheme_lower: HashMap<String, String> = HashMap::new();
    if let Some(schemes) = obj.get("schemes").and_then(Value::as_array) {
        for s in schemes.iter().take(MAX_THEMES) {
            if let Some(theme) = parse_wt_scheme(s, &mut id_mint) {
                scheme_exact
                    .entry(theme.name.clone())
                    .or_insert_with(|| theme.id.clone());
                scheme_lower
                    .entry(theme.name.to_ascii_lowercase())
                    .or_insert_with(|| theme.id.clone());
                doc.themes.push(theme);
            }
        }
    }

    // 2. Parse `profiles` (`{ defaults, list }` or legacy array `profiles`).
    let (defaults, list) = match obj.get("profiles") {
        Some(Value::Object(po)) => (
            po.get("defaults").and_then(Value::as_object),
            po.get("list").and_then(Value::as_array),
        ),
        Some(Value::Array(arr)) => (None, Some(arr)),
        _ => (None, None),
    };

    let default_dir = defaults
        .and_then(|d| d.get("startingDirectory"))
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN));
    let default_scheme = defaults
        .and_then(|d| d.get("colorScheme"))
        .and_then(extract_scheme_name);

    let group_id = common::deterministic_id("wt", "group", "Windows Terminal");
    let mut skipped_no_cmd = 0usize;

    if let Some(items) = list {
        for raw in items.iter().take(MAX_BOOKMARKS) {
            let Some(p) = raw.as_object() else {
                continue;
            };
            if p.get("hidden").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if p.get("source")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("Windows.Terminal.Azure"))
            {
                continue;
            }

            let raw_cmd = p
                .get("commandline")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(cmd_str) = raw_cmd else {
                skipped_no_cmd += 1;
                continue;
            };
            let Some((shell, args)) = common::split_commandline(cmd_str) else {
                skipped_no_cmd += 1;
                continue;
            };

            let title = p
                .get("name")
                .and_then(Value::as_str)
                .and_then(|s| common::sanitize_optional_line(s, 256))
                .unwrap_or_else(|| shell.clone());

            let start_directory = p
                .get("startingDirectory")
                .and_then(Value::as_str)
                .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
                .or_else(|| default_dir.clone());

            let mut bm = Bookmark::new(
                &title,
                Session::Local(LocalSession {
                    shell: Some(shell),
                    args,
                    start_directory,
                    ..Default::default()
                }),
            );
            let nat_key = p
                .get("guid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{title}\0{cmd_str}"));
            bm.id = id_mint.mint("bookmark", &nat_key);
            bm.group_id = Some(group_id.clone());
            bm.created_at = 0;
            bm.updated_at = 0;

            let scheme_name = p
                .get("colorScheme")
                .and_then(extract_scheme_name)
                .or_else(|| default_scheme.clone());
            if let Some(sname) = scheme_name {
                if let Some(tid) = scheme_exact
                    .get(&sname)
                    .or_else(|| scheme_lower.get(&sname.to_ascii_lowercase()))
                {
                    bm.overrides
                        .insert("theme_id".into(), Value::String(tid.clone()));
                }
            }

            doc.bookmarks.push(bm);
        }
    }

    if !doc.bookmarks.is_empty() {
        doc.groups.push(Group {
            id: group_id,
            name: "Windows Terminal".into(),
            parent_id: None,
            color: None,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            extra: Extra::new(),
        });
    }

    if skipped_no_cmd > 0 {
        warnings.push(format!(
            "skipped {skipped_no_cmd} Windows Terminal profile(s) without an explicit commandline (auto-generated shell profiles)"
        ));
    }

    Ok(ParsedImport {
        format: CompetitorFormat::WindowsTerminal,
        doc,
        warnings,
        dropped_secrets: 0,
    })
}

/// Extract Windows Terminal colour schemes from `settings.json` (`schemes[]`) or a single scheme JSON/JSONC object.
pub fn parse_themes(text: &str) -> Result<Vec<Theme>> {
    let stripped = common::strip_jsonc(text);
    let root: Value = serde_json::from_str(&stripped)
        .map_err(|e| Error::ThemeParse(format!("not valid Windows Terminal JSON: {e}")))?;
    let mut id_mint = IdMint::new("wt");
    let mut out = Vec::new();
    if let Some(schemes) = root.get("schemes").and_then(Value::as_array) {
        for s in schemes.iter().take(MAX_THEMES) {
            if let Some(t) = parse_wt_scheme(s, &mut id_mint) {
                out.push(t);
            }
        }
    }
    if out.is_empty() {
        if let Some(t) = parse_wt_scheme(&root, &mut id_mint) {
            out.push(t);
        }
    }
    if out.is_empty() {
        return Err(Error::ThemeParse(
            "no Windows Terminal colour schemes found in this JSON file".into(),
        ));
    }
    Ok(out)
}

fn extract_scheme_name(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return common::sanitize_optional_line(s, 128);
    }
    if let Some(obj) = v.as_object() {
        return obj
            .get("dark")
            .or_else(|| obj.get("light"))
            .and_then(Value::as_str)
            .and_then(|s| common::sanitize_optional_line(s, 128));
    }
    None
}

fn parse_wt_scheme(v: &Value, id_mint: &mut IdMint) -> Option<Theme> {
    let obj = v.as_object()?;
    let col = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .and_then(common::parse_color_flexible)
    };
    let fg = col("foreground")?;
    let bg = col("background")?;

    // Windows Terminal names ANSI 5 / 13 `purple` and `brightPurple`.
    let keys = [
        "black",
        "red",
        "green",
        "yellow",
        "blue",
        "purple",
        "cyan",
        "white",
        "brightBlack",
        "brightRed",
        "brightGreen",
        "brightYellow",
        "brightBlue",
        "brightPurple",
        "brightCyan",
        "brightWhite",
    ];
    let mut ansi = [Color::default(); 16];
    for (i, k) in keys.iter().enumerate() {
        ansi[i] = col(k)?;
    }
    let cursor = col("cursorColor");
    let selection_bg = col("selectionBackground");
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, 128))
        .unwrap_or_else(|| "Windows Terminal Scheme".to_string());
    let id = id_mint.mint("theme", &name);
    Some(common::build_theme(
        id,
        name,
        "Imported from Windows Terminal".into(),
        fg,
        bg,
        cursor,
        None,
        selection_bg,
        None,
        ansi,
    ))
}
