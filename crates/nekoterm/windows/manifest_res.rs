//! The `.res` builder and the decision about when to use it. Included by `build.rs`
//! (`#[path]`) and, under `cfg(test)`, by `main.rs`, so the unit tests below run with
//! `cargo test -p nekoterm` on any host. It has no dependencies and uses nothing from the crate.

#![allow(dead_code)]

pub const RT_MANIFEST: u16 = 24;
pub const CREATEPROCESS_MANIFEST_RESOURCE_ID: u16 = 1;

/// A `.res` file holding one RT_MANIFEST resource (id 1, language en-US).
pub fn manifest_res(manifest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // The mandatory empty first record: DataSize 0, HeaderSize 32, type 0xFFFF 0, name 0xFFFF 0.
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
    out.extend_from_slice(&[0u8; 16]);
    // The manifest record.
    out.extend_from_slice(&(manifest.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&RT_MANIFEST.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&CREATEPROCESS_MANIFEST_RESOURCE_ID.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x0030u16.to_le_bytes()); // MemoryFlags: MOVEABLE | PURE
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // LanguageId: en-US
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(manifest);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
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
