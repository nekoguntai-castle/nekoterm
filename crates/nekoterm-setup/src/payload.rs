//! The payload appended to the setup exe, and the zip inside it. Portable code (tested on every OS).
//!
//! File layout: `[stub exe][zip][MAGIC 16][zip length u64 LE][SHA-256 of the zip, 32]`.
//! The SHA-256 detects a damaged or truncated download; it is not a signature (anyone who can edit the
//! exe can edit the hash as well).

#![cfg_attr(not(windows), allow(dead_code))]

use sha2::{Digest, Sha256};

pub const MAGIC: &[u8; 16] = b"NEKOTERMSETUPv1\0";
pub const TRAILER_LEN: usize = 16 + 8 + 32;

const MAX_ENTRIES: usize = 2000;
const MAX_TOTAL: u64 = 1 << 30;

pub struct Payload<'a> {
    /// Length of the stub (the part before the zip).
    pub stub_len: usize,
    pub zip: &'a [u8],
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    let d = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_slice());
    out
}

#[cfg(test)]
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Builds the trailer for `zip` (tests, and the layout the PowerShell script writes).
#[cfg(test)]
pub fn make_trailer(zip: &[u8]) -> Vec<u8> {
    let mut t = Vec::with_capacity(TRAILER_LEN);
    t.extend_from_slice(MAGIC);
    t.extend_from_slice(&(zip.len() as u64).to_le_bytes());
    t.extend_from_slice(&sha256(zip));
    t
}

/// `Ok(None)`: the file has no trailer (a bare stub, such as the installed uninstall.exe).
/// `Err`: a trailer is there but the file is damaged. The hash is checked before anything is returned.
pub fn open(file: &[u8]) -> Result<Option<Payload<'_>>, String> {
    if file.len() < TRAILER_LEN {
        return Ok(None);
    }
    let tstart = file.len() - TRAILER_LEN;
    let t = &file[tstart..];
    if &t[..16] != MAGIC {
        return Ok(None);
    }
    let mut lenb = [0u8; 8];
    lenb.copy_from_slice(&t[16..24]);
    let zip_len = u64::from_le_bytes(lenb);
    if zip_len > tstart as u64 {
        return Err(
            "the installer is damaged (payload length is larger than the file); download it again"
                .into(),
        );
    }
    let zip_len = zip_len as usize;
    let stub_len = tstart - zip_len;
    let zip = &file[stub_len..tstart];
    if sha256(zip)[..] != t[24..56] {
        return Err(
            "the installer is damaged (payload checksum does not match); download it again".into(),
        );
    }
    Ok(Some(Payload { stub_len, zip }))
}

#[derive(Debug)]
pub struct Entry {
    /// Name inside the zip, with the single top-level folder removed ("nekoterm.exe", "licenses/x.txt").
    pub rel: String,
    pub data: Vec<u8>,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}

pub fn crc32(data: &[u8]) -> u32 {
    const fn table() -> [u32; 256] {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    }
    static T: [u32; 256] = table();
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = T[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// A relative path that stays inside the install folder: no empty, `.`, `..` parts, drive letters,
/// backslashes, control characters or trailing dots and spaces (which Windows drops silently).
pub fn safe_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > 240 {
        return false;
    }
    rel.split('/').all(|p| {
        !is_reserved_device(p)
            && !p.is_empty()
            && p != "."
            && p != ".."
            && !p.ends_with('.')
            && !p.ends_with(' ')
            && !p.chars().any(|c| {
                c.is_control() || matches!(c, ':' | '\\' | '*' | '?' | '"' | '<' | '>' | '|')
            })
    })
}

/// CON, PRN, AUX, NUL, COM1-9, LPT1-9, with or without an extension (Windows treats them as devices).
fn is_reserved_device(part: &str) -> bool {
    let base = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((base.starts_with("COM") || base.starts_with("LPT"))
        && base.len() == 4
        && base.as_bytes()[3].is_ascii_digit()
        && base.as_bytes()[3] != b'0')
}

/// Numeric dotted prefix of a version ("0.1.1-smoke" is [0, 1, 1]).
pub fn version_numbers(v: &str) -> Vec<u64> {
    let head: String = v
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    head.split('.').filter_map(|p| p.parse().ok()).collect()
}

/// The release-candidate number of `X.Y.Z-rc.N`, by the same rule as the update client (`Version::parse`): `N` is
/// one to five digits, no leading zero, not 0, nothing after it (no `+build`, no further suffix). `None` for any
/// other text after the numbers.
fn rc_number(v: &str) -> Option<u64> {
    let rest = v.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    let n = rest.strip_prefix("-rc.")?;
    if n.is_empty() || n.len() > 5 || !n.bytes().all(|b| b.is_ascii_digit()) || n.starts_with('0') {
        return None;
    }
    n.parse().ok()
}

/// True when `new` is strictly older than `old` by their numeric prefixes (missing parts count as 0). For the same
/// numbers a release candidate (`-rc.N`) is older than the final release and `rc.N` older than `rc.N+1`; any other
/// suffix counts as the final release.
pub fn is_downgrade(new: &str, old: &str) -> bool {
    let (mut a, mut b) = (version_numbers(new), version_numbers(old));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    let (ra, rb) = (
        rc_number(new).unwrap_or(u64::MAX),
        rc_number(old).unwrap_or(u64::MAX),
    );
    !b.is_empty() && (a, ra) < (b, rb)
}

/// Reads every file of the zip into memory, checking sizes and CRC-32, and strips the one top-level folder
/// all entries share (package.ps1 puts everything under `NekoTerm-<version>-windows-<arch>/`).
pub fn read_zip(zip: &[u8]) -> Result<Vec<Entry>, String> {
    let bad = |m: &str| format!("the installer payload is not a valid zip ({m})");
    // End of central directory: last 22..65557 bytes.
    let min = zip.len().saturating_sub(22 + 65535);
    let mut eocd = None;
    if zip.len() >= 22 {
        let mut i = zip.len() - 22;
        loop {
            if u32_at(zip, i) == Some(0x0605_4b50) {
                eocd = Some(i);
                break;
            }
            if i == min {
                break;
            }
            i -= 1;
        }
    }
    let eocd = eocd.ok_or_else(|| bad("no end record"))?;
    let count = u16_at(zip, eocd + 10).ok_or_else(|| bad("truncated"))? as usize;
    let cd_size = u32_at(zip, eocd + 12).ok_or_else(|| bad("truncated"))? as usize;
    let cd_off = u32_at(zip, eocd + 16).ok_or_else(|| bad("truncated"))? as usize;
    if count == 0xFFFF || cd_off == 0xFFFF_FFFF || count > MAX_ENTRIES {
        return Err(bad("zip64 or too many entries"));
    }
    if cd_off.checked_add(cd_size).is_none_or(|e| e > eocd) {
        return Err(bad("central directory out of range"));
    }
    let mut pos = cd_off;
    let mut raw: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total: u64 = 0;
    for _ in 0..count {
        if u32_at(zip, pos) != Some(0x0201_4b50) {
            return Err(bad("bad central directory entry"));
        }
        let flags = u16_at(zip, pos + 8).ok_or_else(|| bad("truncated"))?;
        let method = u16_at(zip, pos + 10).ok_or_else(|| bad("truncated"))?;
        let crc = u32_at(zip, pos + 16).ok_or_else(|| bad("truncated"))?;
        let csize = u32_at(zip, pos + 20).ok_or_else(|| bad("truncated"))? as usize;
        let usize_ = u32_at(zip, pos + 24).ok_or_else(|| bad("truncated"))? as usize;
        let nlen = u16_at(zip, pos + 28).ok_or_else(|| bad("truncated"))? as usize;
        let xlen = u16_at(zip, pos + 30).ok_or_else(|| bad("truncated"))? as usize;
        let clen = u16_at(zip, pos + 32).ok_or_else(|| bad("truncated"))? as usize;
        let lho = u32_at(zip, pos + 42).ok_or_else(|| bad("truncated"))? as usize;
        let name_b = zip
            .get(pos + 46..pos + 46 + nlen)
            .ok_or_else(|| bad("truncated name"))?;
        let name = std::str::from_utf8(name_b)
            .map_err(|_| bad("a name is not UTF-8"))?
            .to_string();
        pos = pos + 46 + nlen + xlen + clen;
        if flags & 1 != 0 {
            return Err(bad("encrypted entry"));
        }
        if name.ends_with('/') {
            continue; // folder entry
        }
        if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF {
            return Err(bad("zip64 entry"));
        }
        total += usize_ as u64;
        if total > MAX_TOTAL {
            return Err(bad("unpacked size too large"));
        }
        if u32_at(zip, lho) != Some(0x0403_4b50) {
            return Err(bad("bad local header"));
        }
        let lnlen = u16_at(zip, lho + 26).ok_or_else(|| bad("truncated"))? as usize;
        let lxlen = u16_at(zip, lho + 28).ok_or_else(|| bad("truncated"))? as usize;
        let start = lho + 30 + lnlen + lxlen;
        let comp = zip
            .get(start..start.checked_add(csize).ok_or_else(|| bad("overflow"))?)
            .ok_or_else(|| bad("entry data out of range"))?;
        let data = match method {
            0 => comp.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(comp, usize_.max(1))
                .map_err(|e| bad(&format!("{name}: inflate failed: {:?}", e.status)))?,
            _ => return Err(bad("unsupported compression method")),
        };
        if data.len() != usize_ {
            return Err(bad(&format!("{name}: size differs from the directory")));
        }
        if crc32(&data) != crc {
            return Err(bad(&format!("{name}: CRC-32 mismatch")));
        }
        raw.push((name, data));
    }
    if raw.is_empty() {
        return Err(bad("no files"));
    }
    {
        let mut seen = std::collections::HashSet::new();
        for (name, _) in &raw {
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(bad(&format!(
                    "{name}: listed twice (names differ only by case)"
                )));
            }
        }
    }
    let root = raw[0].0.split('/').next().unwrap_or("").to_string();
    let prefix = format!("{root}/");
    let mut out = Vec::new();
    for (name, data) in raw {
        let rel = name
            .strip_prefix(&prefix)
            .ok_or_else(|| bad("files are not under one top-level folder"))?;
        if !safe_rel(rel) {
            return Err(bad(&format!("unsafe file name {rel:?}")));
        }
        out.push(Entry {
            rel: rel.to_string(),
            data,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A zip made with stored entries, built by hand so the test needs no zip writer.
    fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in files {
            let off = out.len() as u32;
            let crc = crc32(data);
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // version, flags, method 0, time, date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 12]);
            cd.extend_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn zip_roundtrip_and_root_strip() {
        let z = stored_zip(&[("P-1/nekoterm.exe", b"MZ"), ("P-1/licenses/a.txt", b"mit")]);
        let e = read_zip(&z).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].rel, "nekoterm.exe");
        assert_eq!(e[1].rel, "licenses/a.txt");
        assert_eq!(e[1].data, b"mit");
    }

    #[test]
    fn zip_rejects_bad_crc_and_traversal() {
        let mut z = stored_zip(&[("P/a.txt", b"hello")]);
        let i = z.iter().position(|&b| b == b'h').unwrap();
        z[i] = b'j';
        assert!(read_zip(&z).unwrap_err().contains("CRC"));
        assert!(read_zip(&stored_zip(&[("P/../x", b"1")])).is_err());
        assert!(read_zip(&stored_zip(&[("P/a:b", b"1")])).is_err());
        assert!(read_zip(&stored_zip(&[("P/a.txt", b"1"), ("Q/b.txt", b"2")])).is_err());
        assert!(read_zip(b"not a zip").is_err());
    }

    #[test]
    fn trailer_roundtrip_and_damage() {
        let zip = stored_zip(&[("P/a", b"x")]);
        let mut f = b"STUBSTUB".to_vec();
        f.extend_from_slice(&zip);
        f.extend_from_slice(&make_trailer(&zip));
        let p = open(&f).unwrap().unwrap();
        assert_eq!(p.stub_len, 8);
        assert_eq!(p.zip, &zip[..]);
        // a flipped payload byte
        let mut g = f.clone();
        g[10] ^= 1;
        assert!(open(&g).is_err());
        // truncated file loses the trailer: no payload, not a crash
        assert!(open(&f[..f.len() - 1]).unwrap().is_none());
        // a length larger than the file
        let mut h = f.clone();
        let n = h.len();
        h[n - 40..n - 32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(open(&h).is_err());
        assert!(open(b"tiny").unwrap().is_none());
    }

    #[test]
    fn safe_names() {
        for ok in ["nekoterm.exe", "licenses/ConPTY-MIT-LICENSE.txt"] {
            assert!(safe_rel(ok), "{ok}");
        }
        for bad in [
            "", "/a", "a//b", "../a", "a/..", "C:/a", "a\\b", "a.", "a /b", "a\u{1}",
        ] {
            assert!(!safe_rel(bad), "{bad:?}");
        }
    }

    #[test]
    fn versions_duplicates_devices() {
        assert!(is_downgrade("0.1.0", "0.1.1-smoke"));
        assert!(is_downgrade("0.9", "0.10.0"));
        assert!(!is_downgrade("0.1.1", "0.1.1-smoke"));
        assert!(!is_downgrade("1.0", "0.9.9"));
        assert!(!is_downgrade("0.1.0", ""));
        // Release candidates: rc.1 < rc.2 < final.
        assert!(is_downgrade("0.1.0-rc.1", "0.1.0"));
        assert!(is_downgrade("0.1.0-rc.1", "0.1.0-rc.2"));
        assert!(!is_downgrade("0.1.0-rc.2", "0.1.0-rc.1"));
        assert!(!is_downgrade("0.1.0", "0.1.0-rc.9"));
        assert!(!is_downgrade("0.1.0-rc.1", "0.1.0-rc.1"));
        assert!(is_downgrade("0.1.0-rc.5", "0.1.1"));
        assert!(!is_downgrade("0.1.1-rc.1", "0.1.0"));
        // Not an rc by the strict rule (leading zero, build metadata, other suffix): counts as the final release.
        assert!(!is_downgrade("0.1.0", "0.1.0-rc.01"));
        assert!(!is_downgrade("0.1.0", "0.1.0-rc.1+b"));
        assert!(!is_downgrade("0.1.0-rc.0", "0.1.0"));
        assert!(!is_downgrade("0.1.0-rc.2+b", "0.1.0-rc.1"));
        let z = stored_zip(&[("P/a.txt", b"1"), ("P/A.txt", b"2")]);
        assert!(read_zip(&z).unwrap_err().contains("twice"));
        for bad in ["nul", "licenses/Com1.txt", "AUX.x.y", "lpt9"] {
            assert!(!safe_rel(bad), "{bad}");
        }
        assert!(safe_rel("licenses/COM0.txt") && safe_rel("console.txt"));
    }

    #[test]
    fn known_hashes() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
