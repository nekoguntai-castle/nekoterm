//! Importers for third-party terminal and SSH clients:
//! PuTTY (`.reg` exports and live Windows Registry), MobaXterm (`.mxtsessions`),
//! Tabby (`config.yaml`), Electerm (JSON), and Windows Terminal (`settings.json`).
//!
//! Every importer produces a standard [`ExportDoc`] with deterministic IDs (`imp-<fmt>-<hex32>`),
//! empty `settings`, and `secrets: None` (passwords, passphrases, and inline private keys are
//! never imported). Pass the resulting [`ParsedImport`] to [`crate::Store::import_parsed`] for
//! preview and apply.

pub mod common;
pub mod electerm;
pub mod mobaxterm;
pub mod putty;
pub mod putty_win;
pub mod tabby;
pub mod windows_terminal;
pub mod yaml;

use std::path::Path;

use crate::error::{Error, Result};
use crate::exchange::ExportDoc;
use crate::theme::Theme;

pub use common::MAX_FILE_BYTES;
pub use putty_win::{has_live_putty_sessions, load_live_putty_sessions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompetitorFormat {
    PuttyReg,
    PuttyRegistry,
    MobaXterm,
    Tabby,
    Electerm,
    WindowsTerminal,
}

impl CompetitorFormat {
    pub fn label(self) -> &'static str {
        match self {
            CompetitorFormat::PuttyReg => "PuTTY (.reg export)",
            CompetitorFormat::PuttyRegistry => "PuTTY (Windows Registry)",
            CompetitorFormat::MobaXterm => "MobaXterm (.mxtsessions)",
            CompetitorFormat::Tabby => "Tabby (config.yaml)",
            CompetitorFormat::Electerm => "Electerm (JSON export)",
            CompetitorFormat::WindowsTerminal => "Windows Terminal (settings.json)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedImport {
    NekoTerm { has_secrets: bool },
    Competitor(CompetitorFormat),
    Unknown(String),
}

impl DetectedImport {
    pub fn describe(&self) -> String {
        match self {
            DetectedImport::NekoTerm { has_secrets: true } => {
                "NekoTerm export, contains encrypted passwords".into()
            }
            DetectedImport::NekoTerm { has_secrets: false } => "NekoTerm export".into(),
            DetectedImport::Competitor(fmt) => fmt.label().to_string(),
            DetectedImport::Unknown(reason) => reason.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedImport {
    pub format: CompetitorFormat,
    pub doc: ExportDoc,
    pub warnings: Vec<String>,
    pub dropped_secrets: usize,
}

/// Detect whether `bytes` (from `path`) is a native NekoTerm export or a supported competitor export.
pub fn detect_import_bytes(path: &Path, bytes: &[u8]) -> DetectedImport {
    // Files larger than MAX_FILE_BYTES (16 MiB) are only checked as strict native NekoTerm JSON
    // to avoid running third-party decoders/parsers over huge payloads.
    if bytes.len() as u64 > MAX_FILE_BYTES {
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        if let Ok(s) = std::str::from_utf8(body) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(s.trim_start()) {
                if v.get("format").and_then(|f| f.as_str()) == Some(crate::exchange::FORMAT) {
                    return DetectedImport::NekoTerm {
                        has_secrets: v.get("secrets").is_some_and(|sec| !sec.is_null()),
                    };
                }
            }
        }
        return DetectedImport::Unknown(
            "file exceeds the 16 MiB limit for third-party imports and is not a NekoTerm export"
                .into(),
        );
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let text = common::decode_text(bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.is_empty() {
        return DetectedImport::Unknown("file is empty".into());
    }

    // 1. PuTTY .reg
    if putty::looks_like_putty_reg(&text) {
        return DetectedImport::Competitor(CompetitorFormat::PuttyReg);
    }
    if ext == "reg" {
        return DetectedImport::Unknown("registry file does not contain PuTTY sessions".into());
    }

    // 2. MobaXterm .mxtsessions
    if mobaxterm::looks_like_mobaxterm(&text) {
        return DetectedImport::Competitor(CompetitorFormat::MobaXterm);
    }
    if ext == "mxtsessions" {
        return DetectedImport::Unknown(
            "file does not look like a MobaXterm .mxtsessions export".into(),
        );
    }

    // 3. JSON / JSONC (NekoTerm, Windows Terminal, Electerm)
    if trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || ext == "json"
    {
        // Strict JSON check first for native NekoTerm exports.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if v.get("format").and_then(|f| f.as_str()) == Some(crate::exchange::FORMAT) {
                return DetectedImport::NekoTerm {
                    has_secrets: v.get("secrets").is_some_and(|s| !s.is_null()),
                };
            }
            if windows_terminal::looks_like_windows_terminal(&v) {
                return DetectedImport::Competitor(CompetitorFormat::WindowsTerminal);
            }
            if electerm::looks_like_electerm(&v) {
                return DetectedImport::Competitor(CompetitorFormat::Electerm);
            }
            return DetectedImport::Unknown(
                "not a NekoTerm, Electerm, or Windows Terminal export".into(),
            );
        }

        // Retry after stripping JSONC comments and trailing commas (Windows Terminal / hand-edited JSON).
        let stripped = common::strip_jsonc(trimmed);
        match serde_json::from_str::<serde_json::Value>(&stripped) {
            Ok(v) => {
                if windows_terminal::looks_like_windows_terminal(&v) {
                    return DetectedImport::Competitor(CompetitorFormat::WindowsTerminal);
                }
                if electerm::looks_like_electerm(&v) {
                    return DetectedImport::Competitor(CompetitorFormat::Electerm);
                }
                return DetectedImport::Unknown(
                    "not a NekoTerm, Electerm, or Windows Terminal export".into(),
                );
            }
            Err(e) => {
                if ext == "json" || trimmed.starts_with('{') || trimmed.starts_with('[') {
                    return DetectedImport::Unknown(format!("not a valid JSON file ({e})"));
                }
            }
        }
    }

    // 4. Tabby YAML (`config.yaml`)
    if ext == "yaml" || ext == "yml" || trimmed.contains(':') {
        if let Ok(root) = yaml::parse_yaml(&text) {
            if tabby::looks_like_tabby(&root) {
                return DetectedImport::Competitor(CompetitorFormat::Tabby);
            }
        } else if ext == "yaml" || ext == "yml" {
            return DetectedImport::Unknown("not a valid Tabby YAML file".into());
        }
    }

    DetectedImport::Unknown(
        "not a recognised NekoTerm, PuTTY, MobaXterm, Tabby, Electerm, or Windows Terminal export"
            .into(),
    )
}

/// Parse raw bytes as the specified competitor format into a [`ParsedImport`].
pub fn parse_competitor_bytes(format: CompetitorFormat, bytes: &[u8]) -> Result<ParsedImport> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Error::BadExport(format!(
            "file exceeds the {} MiB limit for third-party imports",
            MAX_FILE_BYTES / (1024 * 1024)
        )));
    }
    let text = common::decode_text(bytes);
    let mut parsed = match format {
        CompetitorFormat::PuttyReg => putty::parse_reg(&text)?,
        CompetitorFormat::PuttyRegistry => {
            return Err(Error::BadExport(
                "PuTTY Registry sessions must be loaded directly from the Windows Registry".into(),
            ));
        }
        CompetitorFormat::MobaXterm => mobaxterm::parse(&text)?,
        CompetitorFormat::Tabby => tabby::parse(&text)?,
        CompetitorFormat::Electerm => electerm::parse(&text)?,
        CompetitorFormat::WindowsTerminal => windows_terminal::parse(&text)?,
    };
    // Defense in depth: competitor imports never carry secrets or settings.
    parsed.doc.secrets = None;
    parsed.doc.settings.clear();
    Ok(parsed)
}

/// Load a competitor export file from disk (regular file, bounded at [`MAX_FILE_BYTES`]).
pub fn load_competitor_file(path: &Path, format: CompetitorFormat) -> Result<ParsedImport> {
    if format == CompetitorFormat::PuttyRegistry {
        return load_live_putty_sessions();
    }
    let bytes = common::read_bounded_file(path, MAX_FILE_BYTES)?;
    parse_competitor_bytes(format, &bytes)
}

/// Parse one or more themes from a competitor config or theme file
/// (Windows Terminal `settings.json` / single scheme, Tabby `config.yaml` / scheme YAML,
/// Electerm export / single theme JSON, or PuTTY `.reg` with custom colours).
pub fn parse_competitor_themes_bytes(path: &Path, bytes: &[u8]) -> Result<Vec<Theme>> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Error::ThemeParse(format!(
            "theme file exceeds {} bytes",
            MAX_FILE_BYTES
        )));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let text = common::decode_text(bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();

    if putty::looks_like_putty_reg(&text) || ext == "reg" {
        return putty::parse_reg_themes(&text);
    }

    if ext == "yaml" || ext == "yml" {
        return tabby::parse_themes(&text);
    }

    // Try JSON/JSONC formats (Windows Terminal first since WT uses `purple`/`brightPurple`,
    // then Electerm which accepts `magenta` or `purple` and `themeConfig` / `terminalThemes`).
    if trimmed.starts_with('{')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || ext == "json"
    {
        if let Ok(themes) = windows_terminal::parse_themes(&text) {
            return Ok(themes);
        }
        if let Ok(themes) = electerm::parse_themes(&text) {
            return Ok(themes);
        }
    }

    // Fallback to YAML (extensionless Tabby config or theme YAML).
    if let Ok(themes) = tabby::parse_themes(&text) {
        return Ok(themes);
    }

    Err(Error::ThemeParse(
        "not a recognised Windows Terminal, Tabby, Electerm, or PuTTY colour scheme".into(),
    ))
}
