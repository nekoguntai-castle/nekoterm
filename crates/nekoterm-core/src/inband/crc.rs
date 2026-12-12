//! CRC-16/XMODEM (polynomial 0x1021, initial value 0, no reflection: XMODEM-CRC, YMODEM and the
//! ZMODEM 16-bit frames) and CRC-32 (IEEE 802.3, reflected polynomial 0xEDB88320, initial value
//! all ones, final complement: ZMODEM's 32-bit frames). Tables are built at compile time.

const fn table16() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 {
                (c << 1) ^ 0x1021
            } else {
                c << 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn table32() -> [[u32; 256]; 4] {
    let mut t = [[0u32; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    // Slicing-by-4 tables.
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 4 {
            let p = t[s - 1][i];
            t[s][i] = (p >> 8) ^ t[0][(p & 0xff) as usize];
            s += 1;
        }
        i += 1;
    }
    t
}

static T16: [u16; 256] = table16();
static T32: [[u32; 256]; 4] = table32();

/// Continue a CRC-16/XMODEM over more bytes (start with 0).
pub fn crc16_update(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc = (crc << 8) ^ T16[((crc >> 8) as u8 ^ b) as usize];
    }
    crc
}

/// CRC-16/XMODEM of `data` (check value for "123456789": 0x31C3).
pub fn crc16_xmodem(data: &[u8]) -> u16 {
    crc16_update(0, data)
}

/// Continue a raw CRC-32 register over more bytes. Start with `0xFFFF_FFFF`; the final value is the
/// register complemented ([`crc32_zmodem`] does both).
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<4>();
    for c in chunks {
        crc ^= u32::from_le_bytes(*c);
        crc = T32[3][(crc & 0xff) as usize]
            ^ T32[2][((crc >> 8) & 0xff) as usize]
            ^ T32[1][((crc >> 16) & 0xff) as usize]
            ^ T32[0][(crc >> 24) as usize];
    }
    for &b in rem {
        crc = (crc >> 8) ^ T32[0][((crc ^ b as u32) & 0xff) as usize];
    }
    crc
}

/// CRC-32 of `data` as ZMODEM sends it (check value for "123456789": 0xCBF43926).
pub fn crc32_zmodem(data: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFF, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_check_values() {
        assert_eq!(crc16_xmodem(b"123456789"), 0x31C3);
        assert_eq!(crc32_zmodem(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc16_xmodem(b""), 0);
        assert_eq!(crc32_zmodem(b""), 0);
        // CRC-32 of a single zero byte and of "a" (common published values).
        assert_eq!(crc32_zmodem(&[0]), 0xD202_EF8D);
        assert_eq!(crc32_zmodem(b"a"), 0xE8B7_BE43);
        assert_eq!(crc16_xmodem(&[0x00]), 0x0000);
        assert_eq!(crc16_xmodem(b"A"), 0x58E5);
    }

    #[test]
    fn incremental_equals_whole_and_slicing_matches_bytewise() {
        let data: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let mut c = 0xFFFF_FFFF;
        let mut c16 = 0;
        for ch in data.chunks(7) {
            c = crc32_update(c, ch);
            c16 = crc16_update(c16, ch);
        }
        assert_eq!(!c, crc32_zmodem(&data));
        assert_eq!(c16, crc16_xmodem(&data));
        // Bytewise reference.
        let mut r = 0xFFFF_FFFFu32;
        for &b in &data {
            r ^= b as u32;
            for _ in 0..8 {
                r = if r & 1 != 0 {
                    (r >> 1) ^ 0xEDB8_8320
                } else {
                    r >> 1
                };
            }
        }
        assert_eq!(!r, crc32_zmodem(&data));
    }
}

/// Kani proofs (`cargo kani -p nekoterm-core --features inband`, nightly CI job `kani`).
#[cfg(kani)]
mod proofs {
    use super::*;

    fn crc16_bitwise(mut crc: u16, data: &[u8]) -> u16 {
        for &b in data {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x1021
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn crc32_bitwise(mut crc: u32, data: &[u8]) -> u32 {
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc
    }

    /// The table-driven CRC-16 equals the bitwise definition for any start value and up to 3 bytes.
    #[kani::proof]
    #[kani::unwind(11)]
    fn crc16_table_equals_bitwise() {
        let start: u16 = kani::any();
        let raw: [u8; 3] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 3);
        assert_eq!(
            crc16_update(start, &raw[..n]),
            crc16_bitwise(start, &raw[..n])
        );
    }

    /// The remainder path (bytes after the last full chunk) equals the bitwise definition for 2 bytes (a chunk-path proof timed out; see specs/README.md).
    #[kani::proof]
    #[kani::unwind(10)]
    fn crc32_remainder_equals_bitwise() {
        let start: u32 = kani::any();
        let raw: [u8; 2] = kani::any();
        assert_eq!(crc32_update(start, &raw), crc32_bitwise(start, &raw));
    }
}
