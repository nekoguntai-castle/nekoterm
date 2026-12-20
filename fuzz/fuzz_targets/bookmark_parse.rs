//! Bookmark import, parsers only: no store is opened, so this runs thousands of inputs a second
//! where `bookmark_import` (a fresh store per input) runs under a hundred. Covers the native export
//! JSON (`ExportDoc`), the detector, the five competitor parsers (PuTTY .reg, MobaXterm, Tabby
//! YAML, Electerm JSON, Windows Terminal settings) and the theme importers. Checked: no panic or
//! hang, bounded memory.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_store::exchange::ExportDoc;
use nekoterm_store::importers::{
    CompetitorFormat, detect_import_bytes, parse_competitor_bytes, parse_competitor_themes_bytes,
};
use std::path::Path;

const FORMATS: [CompetitorFormat; 5] = [
    CompetitorFormat::PuttyReg,
    CompetitorFormat::MobaXterm,
    CompetitorFormat::Tabby,
    CompetitorFormat::Electerm,
    CompetitorFormat::WindowsTerminal,
];

const NAMES: [&str; 6] = [
    "import.json",
    "sessions.mxtsessions",
    "export.reg",
    "config.yaml",
    "settings.jsonc",
    "x",
];

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 4 {
        0 => {
            if let Ok(text) = std::str::from_utf8(rest) {
                let _ = serde_json::from_str::<ExportDoc>(text);
            }
        }
        1 => {
            let name = NAMES[usize::from(mode >> 2) % NAMES.len()];
            let _ = detect_import_bytes(Path::new(name), rest);
        }
        2 => {
            for fmt in FORMATS {
                let _ = parse_competitor_bytes(fmt, rest);
            }
        }
        _ => {
            for name in ["x.yaml", "x.json", "x.reg", "x.itermcolors"] {
                let _ = parse_competitor_themes_bytes(Path::new(name), rest);
            }
        }
    }
});
