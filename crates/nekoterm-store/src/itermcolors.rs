//! Parser for iTerm2 `.itermcolors` files (XML or binary property lists).
//!
//! A scheme is a dictionary of `Ansi N Color`, `Foreground Color`,
//! `Background Color`, `Cursor Color`, `Cursor Text Color`, `Selection Color`,
//! `Selected Text Color` ... entries; each colour is a dictionary with
//! `Red/Green/Blue/Alpha Component` reals in 0..1 and an optional
//! `Color Space` string. `sRGB` (and `Device`/`Calibrated`, which we treat as
//! sRGB, as most converters do) are used as is; `P3` (Display P3) is converted
//! to sRGB with gamut clipping.

use std::io::Cursor;

use plist::{Dictionary, Value};
use serde_json::Map;

use crate::error::{Error, Result};
use crate::theme::{Appearance, Color, Theme};
use crate::util::new_id;

fn comp(d: &Dictionary, key: &str) -> Result<f64> {
    match d.get(key) {
        Some(Value::Real(r)) => Ok(*r),
        Some(Value::Integer(i)) => i
            .as_signed()
            .map(|v| v as f64)
            .or_else(|| i.as_unsigned().map(|v| v as f64))
            .ok_or_else(|| Error::ThemeParse(format!("component {key} out of range"))),
        // iTerm sometimes writes numbers as strings in hand-edited files.
        Some(Value::String(s)) => s
            .trim()
            .parse()
            .map_err(|_| Error::ThemeParse(format!("component {key} is not a number"))),
        _ => Err(Error::ThemeParse(format!("colour is missing {key}"))),
    }
}

fn srgb_decode(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}
fn srgb_encode(v: f64) -> f64 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// Display P3 (gamma-encoded, 0..1) to sRGB (gamma-encoded, clipped, 0..1).
pub fn p3_to_srgb(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let (r, g, b) = (srgb_decode(r), srgb_decode(g), srgb_decode(b));
    let lr = 1.224_940_2 * r - 0.224_940_4 * g;
    let lg = -0.042_056_9 * r + 1.042_057_1 * g;
    let lb = -0.019_637_6 * r - 0.078_636_1 * g + 1.098_273_5 * b;
    (srgb_encode(lr), srgb_encode(lg), srgb_encode(lb))
}

fn to_u8(v: f64) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn color_of(d: &Dictionary) -> Result<Color> {
    let (r, g, b) = (
        comp(d, "Red Component")?,
        comp(d, "Green Component")?,
        comp(d, "Blue Component")?,
    );
    let space = d
        .get("Color Space")
        .and_then(Value::as_string)
        .unwrap_or("sRGB");
    let (r, g, b) = if space.eq_ignore_ascii_case("p3") || space.eq_ignore_ascii_case("display p3")
    {
        p3_to_srgb(r, g, b)
    } else {
        (r, g, b)
    };
    Ok(Color::new(to_u8(r), to_u8(g), to_u8(b)))
}

/// Parse an `.itermcolors` document. `name` becomes the theme name (usually
/// the file stem). The new theme gets a fresh id; it is not saved.
pub fn parse_itermcolors(data: &[u8], name: &str) -> Result<Theme> {
    let value = Value::from_reader(Cursor::new(data))
        .map_err(|e| Error::ThemeParse(format!("not a property list: {e}")))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| Error::ThemeParse("top level is not a dictionary".into()))?;
    let get = |key: &str| -> Result<Option<Color>> {
        match dict.get(key) {
            None => Ok(None),
            Some(Value::Dictionary(d)) => color_of(d)
                .map(Some)
                .map_err(|e| Error::ThemeParse(format!("{key}: {e}"))),
            Some(_) => Err(Error::ThemeParse(format!(
                "{key} is not a colour dictionary"
            ))),
        }
    };
    let need = |key: &str| get(key)?.ok_or_else(|| Error::ThemeParse(format!("missing {key}")));

    let mut ansi = [Color::default(); 16];
    for (i, slot) in ansi.iter_mut().enumerate() {
        *slot = need(&format!("Ansi {i} Color"))?;
    }
    let foreground = need("Foreground Color")?;
    let background = need("Background Color")?;
    let cursor = get("Cursor Color")?.unwrap_or(foreground);
    let selection_bg = get("Selection Color")?.unwrap_or_else(|| background.mix(foreground, 0.25));
    Ok(Theme {
        id: new_id(),
        name: name.to_string(),
        author: None,
        source: Some(format!("imported from {name}.itermcolors")),
        appearance: if background.luma() < 0.5 {
            Appearance::Dark
        } else {
            Appearance::Light
        },
        foreground,
        background,
        cursor,
        cursor_text: get("Cursor Text Color")?,
        selection_bg,
        selection_fg: get("Selected Text Color")?,
        ansi,
        ui: None,
        extra: Map::new(),
    })
}

/// Maximum size of a `.itermcolors` plist we will read from disk (2 MiB).
const MAX_ITERMCOLORS_BYTES: u64 = 2 * 1024 * 1024;

/// Read a `.itermcolors` file; the theme name is the file stem.
pub fn load_itermcolors_file(path: &std::path::Path) -> Result<Theme> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
    let meta = file.metadata().map_err(|e| Error::io(path, e))?;
    if !meta.is_file() {
        return Err(Error::Invalid(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_ITERMCOLORS_BYTES {
        return Err(Error::Invalid(format!(
            "{}: theme file exceeds {} bytes",
            path.display(),
            MAX_ITERMCOLORS_BYTES
        )));
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(MAX_ITERMCOLORS_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::io(path, e))?;
    if data.len() as u64 > MAX_ITERMCOLORS_BYTES {
        return Err(Error::Invalid(format!(
            "{}: theme file exceeds {} bytes",
            path.display(),
            MAX_ITERMCOLORS_BYTES
        )));
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported theme");
    parse_itermcolors(&data, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::builtin_theme;

    fn fixture(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    #[test]
    fn real_schemes_match_builtins() {
        // Each pair: real file from iTerm2-Color-Schemes <-> built-in id.
        let pairs = [
            ("Dracula.itermcolors", "builtin:dracula"),
            ("Nord.itermcolors", "builtin:nord"),
            ("Gruvbox Dark.itermcolors", "builtin:gruvbox-dark"),
            ("Gruvbox Light.itermcolors", "builtin:gruvbox-light"),
            ("TokyoNight.itermcolors", "builtin:tokyo-night"),
            (
                "iTerm2 Solarized Dark.itermcolors",
                "builtin:solarized-dark",
            ),
            (
                "iTerm2 Solarized Light.itermcolors",
                "builtin:solarized-light",
            ),
            ("One Half Dark.itermcolors", "builtin:one-half-dark"),
        ];
        for (file, id) in pairs {
            let parsed = parse_itermcolors(&fixture(file), "x").unwrap();
            let b = builtin_theme(id).unwrap();
            assert_eq!(parsed.ansi, b.ansi, "{file} ansi");
            assert_eq!(parsed.foreground, b.foreground, "{file} fg");
            assert_eq!(parsed.background, b.background, "{file} bg");
            assert_eq!(parsed.cursor, b.cursor, "{file} cursor");
            assert_eq!(parsed.cursor_text, b.cursor_text, "{file} cursor text");
            assert_eq!(parsed.selection_bg, b.selection_bg, "{file} sel bg");
            assert_eq!(parsed.selection_fg, b.selection_fg, "{file} sel fg");
            assert_eq!(parsed.appearance, b.appearance, "{file} appearance");
        }
    }

    #[test]
    fn dracula_spot_values() {
        let t = parse_itermcolors(&fixture("Dracula.itermcolors"), "Dracula").unwrap();
        assert_eq!(t.name, "Dracula");
        assert_eq!(t.ansi[1].to_hex(), "#ff5555");
        assert_eq!(t.background.to_hex(), "#282a36");
        assert_eq!(t.appearance, Appearance::Dark);
    }

    #[test]
    fn missing_required_key_is_an_error() {
        let xml = r#"<?xml version="1.0"?><plist version="1.0"><dict><key>Foreground Color</key><dict/></dict></plist>"#;
        assert!(parse_itermcolors(xml.as_bytes(), "x").is_err());
        assert!(parse_itermcolors(b"not a plist", "x").is_err());
    }

    fn synthetic(space: &str, rgb: (f64, f64, f64), minimal: bool) -> String {
        let color = |(r, g, b): (f64, f64, f64)| {
            format!(
                "<dict><key>Alpha Component</key><real>1</real><key>Blue Component</key><real>{b}</real>\
                 <key>Color Space</key><string>{space}</string><key>Green Component</key><real>{g}</real>\
                 <key>Red Component</key><real>{r}</real></dict>"
            )
        };
        let mut s = String::from("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>");
        for i in 0..16 {
            s += &format!("<key>Ansi {i} Color</key>{}", color(rgb));
        }
        s += &format!("<key>Foreground Color</key>{}", color((1.0, 1.0, 1.0)));
        s += &format!("<key>Background Color</key>{}", color((0.0, 0.0, 0.0)));
        if !minimal {
            s += &format!("<key>Cursor Color</key>{}", color((1.0, 0.0, 0.0)));
        }
        s + "</dict></plist>"
    }

    #[test]
    fn p3_is_converted_and_clipped() {
        // Pure P3 red is outside sRGB: clips to (255, 0, 0)-ish; P3 white/black are unchanged.
        let t =
            parse_itermcolors(synthetic("P3", (1.0, 0.0, 0.0), false).as_bytes(), "p3").unwrap();
        assert_eq!(t.ansi[0], Color::new(255, 0, 0));
        assert_eq!(t.foreground, Color::new(255, 255, 255));
        assert_eq!(t.background, Color::new(0, 0, 0));
        // A mid grey is the same in both spaces (matrix rows sum to 1).
        let g =
            parse_itermcolors(synthetic("P3", (0.6, 0.6, 0.6), false).as_bytes(), "p3").unwrap();
        assert_eq!(g.ansi[0], Color::new(153, 153, 153));
        // P3 (0.2, 0.6, 0.4) has a negative sRGB red: clipped to 0; green/blue shift
        // (reference values from an independent derivation of the matrices).
        let c =
            parse_itermcolors(synthetic("P3", (0.2, 0.6, 0.4), false).as_bytes(), "p3").unwrap();
        let s =
            parse_itermcolors(synthetic("sRGB", (0.2, 0.6, 0.4), false).as_bytes(), "s").unwrap();
        assert_eq!(c.ansi[0], Color::new(0, 156, 97));
        assert_eq!(s.ansi[0], Color::new(51, 153, 102));
    }

    #[test]
    fn p3_known_conversion() {
        // Display P3 (0.5, 0.25, 0.75) -> sRGB. Reference computed independently
        // by deriving both RGB->XYZ matrices from the standard chromaticities
        // (P3 and Rec.709 primaries, D65) and applying the sRGB transfer curve.
        let (r, g, b) = p3_to_srgb(0.5, 0.25, 0.75);
        assert!((r - 0.5378).abs() < 0.0005, "{r}");
        assert!((g - 0.2321).abs() < 0.0005, "{g}");
        assert!((b - 0.7771).abs() < 0.0005, "{b}");
    }

    #[test]
    fn optional_keys_get_defaults() {
        let t =
            parse_itermcolors(synthetic("sRGB", (0.1, 0.2, 0.3), true).as_bytes(), "min").unwrap();
        assert_eq!(t.cursor, t.foreground);
        assert_eq!(t.cursor_text, None);
        assert!(t.selection_bg != t.background);
    }

    #[test]
    fn integer_components_are_accepted() {
        let xml = synthetic("sRGB", (1.0, 0.0, 0.0), true)
            .replace("<real>1</real>", "<integer>1</integer>");
        assert!(parse_itermcolors(xml.as_bytes(), "i").is_ok());
    }
}
