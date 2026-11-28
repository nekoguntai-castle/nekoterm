//! The Windows VERSIONINFO resource (RT_VERSION id 1), written as a `.res` record like the manifest
//! and icon in `manifest_res.rs`. Included by `build.rs` of `nekoterm` and of `nekoterm-setup`
//! (`#[path]`, after `manifest_res`) and, under `cfg(test)`, by `nekoterm`'s `main.rs`.
//!
//! The exe shows these fields in Explorer's Properties > Details. `Comments` carries the licence
//! name, its URL and the `Required Notice:` line from `LICENSE`, so the portable exe, which ships
//! alone, still hands the terms and the notice to whoever gets a copy.

#![allow(dead_code)]

use super::manifest_res::{push_null_record, push_record};

pub const RT_VERSION: u16 = 16;
pub const LICENSE_NAME: &str = "PolyForm Noncommercial License 1.0.0";
pub const LICENSE_URL: &str = "https://polyformproject.org/licenses/noncommercial/1.0.0";
pub const COMPANY: &str = "NekoTerm";
pub const PRODUCT: &str = "NekoTerm";

/// What goes into the resource. `version` is the Cargo version (`1.2.3`, `1.2.3-rc.1`).
pub struct Info<'a> {
    pub file_description: &'a str,
    pub version: &'a str,
    pub original_filename: &'a str,
    pub legal_copyright: &'a str,
    pub comments: &'a str,
}

/// From the text of `LICENSE`: (`LegalCopyright`, the `Required Notice:` text after its prefix).
/// `Copyright 2026 nekoguntai (https://...)` gives `Copyright 2026 nekoguntai` and the whole text.
pub fn notice_from_license(license: &str) -> Result<(String, String), String> {
    const PREFIX: &str = "Required Notice:";
    let line = license
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(PREFIX))
        .ok_or("LICENSE has no line starting with \"Required Notice:\"")?;
    let notice = line[PREFIX.len()..].trim();
    let copyright = notice.split(" (").next().unwrap_or(notice).trim();
    if !copyright.starts_with("Copyright ") {
        return Err("the Required Notice in LICENSE does not start with \"Copyright \"".into());
    }
    Ok((copyright.to_string(), notice.to_string()))
}

/// The `Comments` text for a Required Notice text.
pub fn comments(notice: &str) -> String {
    format!("Licensed under the {LICENSE_NAME} ({LICENSE_URL}). Required Notice: {notice}")
}

/// `1.2.3-rc.1+x` -> [1, 2, 3, 0]. Missing or non-numeric parts are 0.
///
/// The numeric FILEVERSION/PRODUCTVERSION of `X.Y.Z-rc.N` is `X.Y.Z.0`, the same as the final release: the fourth
/// field cannot carry `N` (`X.Y.Z.N` would sort an rc after the final `X.Y.Z.0`). The full string (`1.2.3-rc.1`)
/// is in the FileVersion and ProductVersion string fields. Explorer's Details tab shows "File version" from the
/// numeric value (`1.2.3.0` for the rc) and "Product version" from the string (`1.2.3-rc.1`).
pub fn numeric_version(v: &str) -> [u16; 4] {
    let core = v.split(['-', '+']).next().unwrap_or("");
    let mut out = [0u16; 4];
    for (slot, part) in out.iter_mut().zip(core.split('.')) {
        *slot = part.parse().unwrap_or(0);
    }
    out
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn pad4(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(4) {
        v.push(0);
    }
}

/// One VS_VERSIONINFO-style node: wLength, wValueLength, wType, key, pad, value, then children
/// (each padded to 4 first). wLength excludes the padding after the node itself.
fn node(key: &str, value_len: u16, text: bool, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0u8, 0];
    b.extend_from_slice(&value_len.to_le_bytes());
    b.extend_from_slice(&u16::from(text).to_le_bytes());
    b.extend_from_slice(&utf16z(key));
    pad4(&mut b);
    b.extend_from_slice(value);
    for c in children {
        pad4(&mut b);
        b.extend_from_slice(c);
    }
    let len = u16::try_from(b.len()).expect("version node under 64 KiB");
    b[..2].copy_from_slice(&len.to_le_bytes());
    b
}

/// The data of the RT_VERSION resource.
pub fn version_info(i: &Info) -> Vec<u8> {
    let v = numeric_version(i.version);
    let ms = (u32::from(v[0]) << 16) | u32::from(v[1]);
    let ls = (u32::from(v[2]) << 16) | u32::from(v[3]);
    let mut fixed = Vec::new();
    // signature, structure version, file version, product version, flags mask, flags,
    // VOS_NT_WINDOWS32, VFT_APP, subtype, date (2 words)
    for w in [
        0xFEEF04BDu32,
        0x0001_0000,
        ms,
        ls,
        ms,
        ls,
        0x3F,
        0,
        0x0004_0004,
        1,
        0,
        0,
        0,
    ] {
        fixed.extend_from_slice(&w.to_le_bytes());
    }
    let strings = [
        ("CompanyName", COMPANY),
        ("FileDescription", i.file_description),
        ("FileVersion", i.version),
        ("OriginalFilename", i.original_filename),
        ("ProductName", PRODUCT),
        ("ProductVersion", i.version),
        ("LegalCopyright", i.legal_copyright),
        ("Comments", i.comments),
    ];
    let entries: Vec<Vec<u8>> = strings
        .iter()
        .map(|(k, val)| {
            let value = utf16z(val);
            node(k, (value.len() / 2) as u16, true, &value, &[])
        })
        .collect();
    // Language 0409 (en-US), code page 04B0 (Unicode).
    let table = node("040904B0", 0, true, &[], &entries);
    let string_file_info = node("StringFileInfo", 0, true, &[], &[table]);
    let translation = node("Translation", 4, false, &0x04B0_0409u32.to_le_bytes(), &[]);
    let var_file_info = node("VarFileInfo", 0, true, &[], &[translation]);
    node(
        "VS_VERSION_INFO",
        fixed.len() as u16,
        false,
        &fixed,
        &[string_file_info, var_file_info],
    )
}

/// Appends the RT_VERSION record (id 1, en-US) to a `.res` that already has its null record.
pub fn push_version(res: &mut Vec<u8>, i: &Info) {
    push_record(res, RT_VERSION, 1, 0x0030, &version_info(i));
}

/// A `.res` with only the version resource.
pub fn version_only_res(i: &Info) -> Vec<u8> {
    let mut out = Vec::new();
    push_null_record(&mut out);
    push_version(&mut out, i);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> Info<'static> {
        Info {
            file_description: "NekoTerm terminal",
            version: "1.22.3-rc.1",
            original_filename: "nekoterm.exe",
            legal_copyright: "Copyright 2026 nekoguntai",
            comments: "c",
        }
    }
    fn u16_at(b: &[u8], i: usize) -> usize {
        u16::from_le_bytes([b[i], b[i + 1]]) as usize
    }
    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
    }

    #[test]
    fn numeric_version_ignores_the_suffix() {
        assert_eq!(numeric_version("0.1.0"), [0, 1, 0, 0]);
        assert_eq!(numeric_version("1.22.3-rc.1"), [1, 22, 3, 0]);
        assert_eq!(numeric_version("2.0.0+b"), [2, 0, 0, 0]);
        assert_eq!(numeric_version("x"), [0, 0, 0, 0]);
        assert_eq!(numeric_version("0.1.0-rc.12"), [0, 1, 0, 0]);
    }

    #[test]
    fn root_node_is_well_formed() {
        let d = version_info(&info());
        assert_eq!(u16_at(&d, 0), d.len(), "wLength covers everything");
        assert_eq!(u16_at(&d, 2), 52, "VS_FIXEDFILEINFO size");
        let key = utf16z("VS_VERSION_INFO");
        assert_eq!(&d[6..6 + key.len()], &key[..]);
        let fixed = (6 + key.len()).next_multiple_of(4);
        assert_eq!(u32_at(&d, fixed), 0xFEEF04BD);
        assert_eq!(u32_at(&d, fixed + 8), (1 << 16) | 22, "FileVersionMS");
        assert_eq!(u32_at(&d, fixed + 12), 3 << 16, "FileVersionLS");
        assert_eq!(u32_at(&d, fixed + 16), (1 << 16) | 22, "ProductVersionMS");
        let sfi = (fixed + 52).next_multiple_of(4);
        let k = utf16z("StringFileInfo");
        assert_eq!(&d[sfi + 6..sfi + 6 + k.len()], &k[..]);
        let vfi = (sfi + u16_at(&d, sfi)).next_multiple_of(4);
        let k = utf16z("VarFileInfo");
        assert_eq!(&d[vfi + 6..vfi + 6 + k.len()], &k[..]);
        assert_eq!(vfi + u16_at(&d, vfi), d.len(), "VarFileInfo ends the data");
    }

    #[test]
    fn every_field_is_in_the_data() {
        let d = version_info(&info());
        for s in [
            "CompanyName",
            "NekoTerm terminal",
            "1.22.3-rc.1",
            "nekoterm.exe",
            "ProductName",
            "LegalCopyright",
            "Copyright 2026 nekoguntai",
            "040904B0",
            "Translation",
        ] {
            let w = utf16z(s);
            let w = &w[..w.len() - 2];
            assert!(d.windows(w.len()).any(|x| x == w), "{s} missing");
        }
    }

    #[test]
    fn res_record_is_aligned_and_typed() {
        let r = version_only_res(&info());
        assert_eq!(r.len() % 4, 0);
        assert_eq!(u16_at(&r, 40), 0xFFFF);
        assert_eq!(u16_at(&r, 42), RT_VERSION as usize);
        assert_eq!(u16_at(&r, 46), 1);
        assert_eq!(u32_at(&r, 32) as usize, version_info(&info()).len());
    }

    #[test]
    fn the_real_license_gives_the_notice() {
        let text = include_str!("../../../LICENSE");
        let (c, n) = notice_from_license(text).unwrap();
        assert_eq!(c, "Copyright 2026 nekoguntai");
        assert!(n.starts_with(&c) && n.contains("https://"));
        let cm = comments(&n);
        assert!(cm.contains(LICENSE_URL) && cm.ends_with(&n));
        assert!(text.contains(LICENSE_URL), "LICENSE names the same URL");
        assert!(text.starts_with("# PolyForm Noncommercial License 1.0.0"));
    }

    #[test]
    fn a_license_without_a_notice_is_refused() {
        assert!(notice_from_license("nothing").is_err());
        assert!(notice_from_license("Required Notice: Yoyodyne").is_err());
    }
}
