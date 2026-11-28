//! The `.res` builder and the decision about when to use it. Included by `build.rs`
//! (`#[path]`) and, under `cfg(test)`, by `main.rs`, so the unit tests below run with
//! `cargo test -p nekoterm` on any host. It has no dependencies and uses nothing from the crate.

#![allow(dead_code)]

pub const RT_MANIFEST: u16 = 24;
pub const CREATEPROCESS_MANIFEST_RESOURCE_ID: u16 = 1;

pub const RT_ICON: u16 = 3;
pub const RT_GROUP_ICON: u16 = 14;
/// gpui loads the window-class icon as resource id 1 (`MAKEINTRESOURCE(1)`), so the group id is 1.
pub const APP_ICON_GROUP_ID: u16 = 1;

/// The mandatory empty first record: DataSize 0, HeaderSize 32, type 0xFFFF 0, name 0xFFFF 0.
pub fn push_null_record(out: &mut Vec<u8>) {
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
    out.extend_from_slice(&[0u8; 16]);
}

/// One resource record with ordinal type and name, language en-US, data padded to 4 bytes.
pub fn push_record(out: &mut Vec<u8>, rtype: u16, id: u16, memory_flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&rtype.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // LanguageId: en-US
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// A `.res` file holding one RT_MANIFEST resource (id 1, language en-US).
pub fn manifest_res(manifest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_null_record(&mut out);
    push_record(
        &mut out,
        RT_MANIFEST,
        CREATEPROCESS_MANIFEST_RESOURCE_ID,
        0x0030, // MOVEABLE | PURE
        manifest,
    );
    out
}

/// The same `.res` as [`manifest_res`] plus the icon from an `.ico` file: one RT_ICON record per
/// image (ids 1..n, the image data copied verbatim: DIB or PNG) and RT_GROUP_ICON id 1 whose
/// GRPICONDIRENTRYs (the .ico entries with the file offset replaced by the RT_ICON id) point at them.
pub fn app_res(manifest: &[u8], ico: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = manifest_res(manifest);
    let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([ico[i], ico[i + 1], ico[i + 2], ico[i + 3]]);
    if ico.len() < 6 || u16_at(0) != 0 || u16_at(2) != 1 {
        return Err("not an .ico file (ICONDIR reserved 0, type 1 expected)".into());
    }
    let count = u16_at(4) as usize;
    if count == 0 || ico.len() < 6 + 16 * count {
        return Err("the .ico has no images or a truncated directory".into());
    }
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(count as u16).to_le_bytes());
    for n in 0..count {
        let e = 6 + 16 * n;
        let (size, offset) = (u32_at(e + 8) as usize, u32_at(e + 12) as usize);
        if size == 0 {
            return Err(format!("image {n} of the .ico is empty"));
        }
        if offset < 6 + 16 * count {
            return Err(format!("image {n} of the .ico starts inside its directory"));
        }
        let end = offset.checked_add(size).filter(|end| *end <= ico.len());
        let Some(end) = end else {
            return Err(format!("image {n} of the .ico points outside the file"));
        };
        let id = (n + 1) as u16;
        push_record(&mut out, RT_ICON, id, 0x1030, &ico[offset..end]);
        group.extend_from_slice(&ico[e..e + 12]); // width, height, colors, reserved, planes, bits, size
        group.extend_from_slice(&id.to_le_bytes());
    }
    push_record(&mut out, RT_GROUP_ICON, APP_ICON_GROUP_ID, 0x1030, &group);
    Ok(out)
}

/// What the build script does for a target.
#[derive(Debug, PartialEq, Eq)]
pub enum Embed {
    /// Not a Windows target: nothing to do.
    NotWindows,
    /// An MSVC-flavoured linker (`link.exe`, `lld-link`): the `.res` is an input file.
    Res,
    /// A GNU (MinGW) Windows target: `ld` does not accept a `.res` as an input. Nothing is embedded;
    /// the build says so with a cargo warning.
    UnsupportedLinker(String),
}

/// `os` is `CARGO_CFG_TARGET_OS`, `env` is `CARGO_CFG_TARGET_ENV` of the **target**.
pub fn embed_for(os: &str, env: &str) -> Embed {
    if os != "windows" {
        Embed::NotWindows
    } else if env == "msvc" {
        Embed::Res
    } else {
        Embed::UnsupportedLinker(env.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(b: &[u8], i: usize) -> u16 {
        u16::from_le_bytes([b[i], b[i + 1]])
    }
    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
    }

    #[test]
    fn res_layout_is_an_empty_record_then_the_manifest_record() {
        for len in [0usize, 1, 3, 4, 5, 37, 1000] {
            let manifest: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
            let r = manifest_res(&manifest);
            // Record 1: the 32-byte null record every .res file starts with.
            assert_eq!(u32_at(&r, 0), 0, "DataSize");
            assert_eq!(u32_at(&r, 4), 32, "HeaderSize");
            assert_eq!(
                &r[8..16],
                &[0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0],
                "type and name are ordinal 0"
            );
            assert!(r[16..32].iter().all(|b| *b == 0));
            // Record 2 starts at offset 32.
            assert_eq!(u32_at(&r, 32) as usize, len, "DataSize");
            assert_eq!(u32_at(&r, 36), 32, "HeaderSize");
            assert_eq!(
                (u16_at(&r, 40), u16_at(&r, 42)),
                (0xFFFF, RT_MANIFEST),
                "type is the ordinal RT_MANIFEST (24)"
            );
            assert_eq!(
                (u16_at(&r, 44), u16_at(&r, 46)),
                (0xFFFF, CREATEPROCESS_MANIFEST_RESOURCE_ID),
                "name is ordinal 1"
            );
            assert_eq!(u32_at(&r, 48), 0, "DataVersion");
            assert_eq!(u16_at(&r, 52), 0x0030, "MemoryFlags");
            assert_eq!(u16_at(&r, 54), 0x0409, "LanguageId");
            assert_eq!(u32_at(&r, 56), 0, "Version");
            assert_eq!(u32_at(&r, 60), 0, "Characteristics");
            // The data follows the 32-byte header and is padded with zeros to a multiple of 4.
            assert_eq!(&r[64..64 + len], &manifest[..]);
            assert_eq!(r.len(), 64 + len.next_multiple_of(4));
            assert_eq!(r.len() % 4, 0);
            assert!(r[64 + len..].iter().all(|b| *b == 0));
        }
    }

    /// Walks a .res and returns (type, id, memory flags, data) for each record after the null one.
    fn records(r: &[u8]) -> Vec<(u16, u16, u16, Vec<u8>)> {
        let mut v = Vec::new();
        let mut i = 32;
        while i < r.len() {
            let (size, hdr) = (u32_at(r, i) as usize, u32_at(r, i + 4) as usize);
            assert_eq!(hdr, 32);
            assert_eq!((u16_at(r, i + 8), u16_at(r, i + 12)), (0xFFFF, 0xFFFF));
            let data = r[i + hdr..i + hdr + size].to_vec();
            v.push((
                u16_at(r, i + 10),
                u16_at(r, i + 14),
                u16_at(r, i + 20),
                data,
            ));
            i += (hdr + size).next_multiple_of(4);
            assert_eq!(i % 4, 0);
        }
        assert_eq!(i, r.len());
        v
    }

    /// A small .ico: a 16x16 DIB-ish entry (odd length, to exercise padding) and a 256x256 "PNG".
    fn fake_ico() -> Vec<u8> {
        let imgs: [(u8, Vec<u8>); 2] = [(16, vec![7u8; 5]), (0, vec![9u8; 12])];
        let mut f = vec![0, 0, 1, 0, 2, 0];
        let mut off = 6 + 16 * imgs.len();
        for (d, data) in &imgs {
            f.extend_from_slice(&[*d, *d, 0, 0, 1, 0, 32, 0]);
            f.extend_from_slice(&(data.len() as u32).to_le_bytes());
            f.extend_from_slice(&(off as u32).to_le_bytes());
            off += data.len();
        }
        for (_, data) in &imgs {
            f.extend_from_slice(data);
        }
        f
    }

    #[test]
    fn icon_resources_follow_the_manifest_and_the_group_points_at_the_icons() {
        let manifest = b"<?xml?>";
        let ico = fake_ico();
        let r = app_res(manifest, &ico).unwrap();
        // The manifest part is byte-for-byte the manifest-only .res.
        let m = manifest_res(manifest);
        assert_eq!(&r[..m.len()], &m[..]);
        let recs = records(&r);
        assert_eq!(recs.len(), 4);
        assert_eq!((recs[0].0, recs[0].1), (RT_MANIFEST, 1));
        assert_eq!((recs[1].0, recs[1].1, recs[1].2), (RT_ICON, 1, 0x1030));
        assert_eq!(recs[1].3, vec![7u8; 5]);
        assert_eq!((recs[2].0, recs[2].1), (RT_ICON, 2));
        assert_eq!(recs[2].3, vec![9u8; 12]);
        let (t, id, flags, g) = &recs[3];
        assert_eq!(
            (*t, *id, *flags),
            (RT_GROUP_ICON, APP_ICON_GROUP_ID, 0x1030)
        );
        assert_eq!(*id, 1, "gpui loads MAKEINTRESOURCE(1)");
        // GRPICONDIR: reserved 0, type 1, count 2; two 14-byte entries.
        assert_eq!(g.len(), 6 + 14 * 2);
        assert_eq!((u16_at(g, 0), u16_at(g, 2), u16_at(g, 4)), (0, 1, 2));
        assert_eq!(
            &g[6..10],
            &[16, 16, 0, 0],
            "width, height, colors, reserved"
        );
        assert_eq!((u16_at(g, 10), u16_at(g, 12)), (1, 32), "planes, bit count");
        assert_eq!(u32_at(g, 14), 5, "BytesInRes");
        assert_eq!(u16_at(g, 18), 1, "RT_ICON id");
        assert_eq!(&g[20..22], &[0, 0], "256 is stored as 0");
        assert_eq!(u32_at(g, 28), 12);
        assert_eq!(u16_at(g, 32), 2);
    }

    #[test]
    fn bad_ico_files_are_rejected() {
        assert!(app_res(b"m", b"").is_err());
        assert!(
            app_res(b"m", &[0, 0, 2, 0, 1, 0]).is_err(),
            "cursor, not icon"
        );
        assert!(app_res(b"m", &[0, 0, 1, 0, 0, 0]).is_err(), "no images");
        let mut ico = fake_ico();
        ico[6 + 12] = 0xFF; // first image offset beyond the file
        assert!(app_res(b"m", &ico).is_err());
        let mut ico = fake_ico();
        ico[6 + 8..6 + 12].copy_from_slice(&0u32.to_le_bytes()); // empty image
        assert!(app_res(b"m", &ico).unwrap_err().contains("empty"));
        let mut ico = fake_ico();
        ico[6 + 12..6 + 16].copy_from_slice(&4u32.to_le_bytes()); // offset inside the directory
        assert!(app_res(b"m", &ico).unwrap_err().contains("directory"));
    }

    #[test]
    fn the_real_icon_is_a_valid_multi_size_ico() {
        let ico = include_bytes!("icon/nekoterm.ico");
        let r = app_res(b"m", ico).unwrap();
        let recs = records(&r);
        let icons = recs.iter().filter(|r| r.0 == RT_ICON).count();
        assert!(icons >= 8, "16..256 px images");
        let group = recs.iter().find(|r| r.0 == RT_GROUP_ICON).unwrap();
        let g = &group.3;
        assert_eq!(g.len(), 6 + 14 * icons);
        assert_eq!(u16_at(g, 4) as usize, icons);
        for n in 0..icons {
            let (ge, ie) = (6 + 14 * n, 6 + 16 * n);
            let id = u16_at(g, ge + 12);
            let icon = recs
                .iter()
                .find(|r| r.0 == RT_ICON && r.1 == id)
                .unwrap_or_else(|| panic!("no RT_ICON {id} for group entry {n}"));
            assert_eq!(
                &g[ge..ge + 8],
                &ico[ie..ie + 8],
                "size, colors, planes, bits"
            );
            assert_eq!(u32_at(g, ge + 8) as usize, icon.3.len(), "BytesInRes");
            assert_eq!(
                u32_at(ico, ie + 8) as usize,
                icon.3.len(),
                "matches the .ico directory"
            );
        }
        let sizes: Vec<u8> = (0..icons).map(|n| g[6 + 14 * n]).collect();
        for want in [16u8, 32, 48, 0] {
            assert!(sizes.contains(&want), "missing size {want} (0 = 256)");
        }
    }

    #[test]
    fn the_real_manifest_goes_in_unchanged() {
        let manifest = include_bytes!("nekoterm.manifest");
        let r = manifest_res(manifest);
        assert_eq!(&r[64..64 + manifest.len()], manifest);
        assert!(manifest.starts_with(b"<?xml"), "the manifest is XML");
    }

    #[test]
    fn only_msvc_targets_get_a_res_file() {
        assert_eq!(embed_for("windows", "msvc"), Embed::Res);
        assert_eq!(
            embed_for("windows", "gnu"),
            Embed::UnsupportedLinker("gnu".into())
        );
        assert_eq!(
            embed_for("windows", ""),
            Embed::UnsupportedLinker(String::new())
        );
        assert_eq!(embed_for("linux", "gnu"), Embed::NotWindows);
        assert_eq!(embed_for("macos", ""), Embed::NotWindows);
    }
}
