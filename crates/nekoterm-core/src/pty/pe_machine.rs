//! Reads the `Machine` field of a PE file (DLL / EXE) from its headers, nothing else.
//!
//! Compiled on every OS so the parser is unit-tested on Linux too; only the Windows
//! backend uses it at run time (to refuse a sideloaded `conpty.dll` / `OpenConsole.exe`
//! pair whose architecture differs from the running process).
//!
//! Layout read: DOS header `e_magic` "MZ" at 0, `e_lfanew` (u32 LE) at 0x3C, then at
//! `e_lfanew` the signature "PE\0\0" followed by the u16 LE `Machine`. Any deviation is an
//! error: a file that does not parse is not usable.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// `IMAGE_FILE_MACHINE_AMD64`.
pub(crate) const MACHINE_X64: u16 = 0x8664;
/// `IMAGE_FILE_MACHINE_ARM64`. ARM64X files also carry this value in the file header;
/// ARM64EC (0xA641) is deliberately not equal to it.
pub(crate) const MACHINE_ARM64: u16 = 0xAA64;

/// Upper bound for `e_lfanew`. Real files put the PE header within the first few hundred
/// bytes; a larger value is treated as corrupt rather than followed.
const MAX_LFANEW: u32 = 64 * 1024;
const DOS_HEADER_LEN: usize = 0x40;

/// The machine type the running process was built for, when it is one we sideload for.
pub(crate) const fn native_machine() -> Option<u16> {
    if cfg!(target_arch = "aarch64") {
        Some(MACHINE_ARM64)
    } else if cfg!(target_arch = "x86_64") {
        Some(MACHINE_X64)
    } else {
        None
    }
}

/// The `Machine` of a PE image given at least its first `e_lfanew + 6` bytes.
pub(crate) fn machine_from_bytes(b: &[u8]) -> Result<u16, String> {
    if b.len() < DOS_HEADER_LEN || &b[..2] != b"MZ" {
        return Err("not a PE file (no MZ header)".into());
    }
    let lfanew = u32::from_le_bytes([b[0x3C], b[0x3D], b[0x3E], b[0x3F]]);
    if (lfanew as usize) < DOS_HEADER_LEN || lfanew > MAX_LFANEW {
        return Err(format!("PE header offset {lfanew:#x} out of range"));
    }
    let at = lfanew as usize;
    let Some(h) = b.get(at..at + 6) else {
        return Err("file ends before the PE header".into());
    };
    if &h[..4] != b"PE\0\0" {
        return Err("bad PE signature".into());
    }
    Ok(u16::from_le_bytes([h[4], h[5]]))
}

/// Read the `Machine` of the PE file at `path`, reading only the headers.
pub(crate) fn read_machine(path: &Path) -> Result<u16, String> {
    let mut f =
        std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut dos = [0u8; DOS_HEADER_LEN];
    f.read_exact(&mut dos)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    // Validate the DOS header and e_lfanew first; this also bounds the second read.
    let lfanew = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]);
    if &dos[..2] != b"MZ" || (lfanew as usize) < DOS_HEADER_LEN || lfanew > MAX_LFANEW {
        return machine_from_bytes(&dos).map_err(|e| format!("{}: {e}", path.display()));
    }
    f.seek(SeekFrom::Start(u64::from(lfanew)))
        .map_err(|e| format!("cannot seek in {}: {e}", path.display()))?;
    let mut buf = vec![0u8; lfanew as usize + 6];
    buf[..DOS_HEADER_LEN].copy_from_slice(&dos);
    let mut got = 0;
    let mut tail = [0u8; 6];
    while got < tail.len() {
        match f.read(&mut tail[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
    }
    buf[lfanew as usize..lfanew as usize + got].copy_from_slice(&tail[..got]);
    buf.truncate(lfanew as usize + got);
    machine_from_bytes(&buf).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pe(lfanew: u32, machine: u16) -> Vec<u8> {
        let mut b = vec![0u8; lfanew as usize + 24];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&lfanew.to_le_bytes());
        b[lfanew as usize..lfanew as usize + 4].copy_from_slice(b"PE\0\0");
        b[lfanew as usize + 4..lfanew as usize + 6].copy_from_slice(&machine.to_le_bytes());
        b
    }

    #[test]
    fn valid_arm64_and_x64() {
        assert_eq!(machine_from_bytes(&pe(0x80, MACHINE_ARM64)), Ok(0xAA64));
        assert_eq!(machine_from_bytes(&pe(0x100, MACHINE_X64)), Ok(0x8664));
        assert_eq!(machine_from_bytes(&pe(0x40, 0xA641)), Ok(0xA641));
    }

    #[test]
    fn truncated() {
        let full = pe(0x80, MACHINE_ARM64);
        assert!(machine_from_bytes(&full[..0x20]).is_err());
        assert!(machine_from_bytes(&full[..0x80 + 5]).is_err());
        assert!(machine_from_bytes(&[]).is_err());
        assert_eq!(machine_from_bytes(&full[..0x80 + 6]), Ok(0xAA64));
    }

    #[test]
    fn bad_magic() {
        let mut b = pe(0x80, MACHINE_ARM64);
        b[0] = b'Z';
        assert!(machine_from_bytes(&b).is_err());
        let mut b = pe(0x80, MACHINE_ARM64);
        b[0x80] = b'X';
        assert!(machine_from_bytes(&b).is_err());
    }

    #[test]
    fn lfanew_out_of_range() {
        for l in [0u32, 0x3F, 0x10001, u32::MAX] {
            let mut b = pe(0x80, MACHINE_ARM64);
            b[0x3C..0x40].copy_from_slice(&l.to_le_bytes());
            assert!(machine_from_bytes(&b).is_err(), "lfanew {l:#x}");
        }
        // Points past the end of the data.
        let mut b = pe(0x80, MACHINE_ARM64);
        b[0x3C..0x40].copy_from_slice(&0x1000u32.to_le_bytes());
        assert!(machine_from_bytes(&b).is_err());
    }

    #[test]
    fn read_machine_from_files() {
        let d = tempfile::tempdir().unwrap();
        let ok = d.path().join("a.dll");
        std::fs::write(&ok, pe(0xF8, MACHINE_X64)).unwrap();
        assert_eq!(read_machine(&ok), Ok(MACHINE_X64));
        let short = d.path().join("b.dll");
        std::fs::write(&short, &pe(0xF8, MACHINE_X64)[..0xFA]).unwrap();
        assert!(read_machine(&short).is_err());
        assert!(read_machine(&d.path().join("missing.dll")).is_err());
    }
}
