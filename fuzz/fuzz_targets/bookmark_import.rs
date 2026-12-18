//! Bookmark import: the native export JSON (`Store::import_json`, dry run and real, into an
//! in-memory store), and the five competitor formats (PuTTY .reg, MobaXterm, Tabby YAML, Electerm
//! JSON, Windows Terminal settings) through the detector and their parsers, then
//! `Store::import_parsed`. Checked: no panic or hang, bounded memory.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_store::Store;
use nekoterm_store::exchange::ImportOptions;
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

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let Ok(store) = Store::open_in_memory() else {
        return;
    };
    match mode % 4 {
        0 => {
            if let Ok(text) = std::str::from_utf8(rest) {
                let dry = ImportOptions {
                    dry_run: true,
                    ..ImportOptions::default()
                };
                let _ = store.import_json(text, &dry);
                let _ = store.import_json(text, &ImportOptions::default());
            }
        }
        1 => {
            let _ = detect_import_bytes(Path::new("import.json"), rest);
            let _ = detect_import_bytes(Path::new("sessions.mxtsessions"), rest);
        }
        _ => {
            let fmt = FORMATS[usize::from(mode >> 2) % FORMATS.len()];
            if let Ok(parsed) = parse_competitor_bytes(fmt, rest) {
                let dry = ImportOptions {
                    dry_run: true,
                    ..ImportOptions::default()
                };
                let _ = store.import_parsed(&parsed, &dry);
                let _ = store.import_parsed(&parsed, &ImportOptions::default());
            }
            let _ = parse_competitor_themes_bytes(Path::new("x.yaml"), rest);
            let _ = parse_competitor_themes_bytes(Path::new("x.json"), rest);
            let _ = parse_competitor_themes_bytes(Path::new("x.reg"), rest);
        }
    }
});
