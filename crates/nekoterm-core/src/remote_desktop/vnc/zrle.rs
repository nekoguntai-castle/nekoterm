//! RFB ZRLE encoding decoder (encoding 16, RFC 6143 §7.7.6).
//!
//! Uses a single persistent zlib stream (`VncDecoders::zrle`) across the whole connection.
//! Tiles are 64x64 pixels left-to-right, top-to-bottom. For our `PixelFormat::bgra32()`
//! (32 bpp, depth 24, little-endian, B at shift 0, G at 8, R at 16), each `CPIXEL` is the
//! 3 least-significant bytes `[B, G, R]`.

use super::VncDecoders;
use crate::remote_desktop::RemoteDesktopError;
use crate::remote_desktop::framebuffer::{DirtyRect, MAX_FB_BYTES};

const TILE_SIZE: usize = 64;

/// Tight worst-case uncompressed byte bound for a ZRLE rectangle of `w x h` pixels.
fn max_uncompressed_zrle_bytes(w: usize, h: usize) -> usize {
    if w == 0 || h == 0 {
        return 0;
    }
    let mut total = 0usize;
    let mut ty = 0usize;
    while ty < h {
        let th = (h - ty).min(TILE_SIZE);
        let mut tx = 0usize;
        while tx < w {
            let tw = (w - tx).min(TILE_SIZE);
            let tile_pixels = tw * th;
            // Plain RLE worst case: 1 subencoding byte + 4 bytes/pixel (3 CPIXEL + 1 len byte).
            // Palette RLE worst case (small edge tiles): 1 + 127*3 palette bytes + 2 bytes/pixel.
            let plain_rle_max = 1 + tile_pixels * 4;
            let pal_rle_max = 1 + 127 * 3 + tile_pixels * 2;
            total = total.saturating_add(plain_rle_max.max(pal_rle_max));
            tx += TILE_SIZE;
        }
        ty += TILE_SIZE;
    }
    total.min(MAX_FB_BYTES)
}

#[inline]
fn take_u8(data: &[u8], pos: &mut usize) -> Result<u8, RemoteDesktopError> {
    let &b = data
        .get(*pos)
        .ok_or_else(|| RemoteDesktopError::Protocol("truncated ZRLE tile stream".into()))?;
    *pos += 1;
    Ok(b)
}

#[inline]
fn take_cpixel(data: &[u8], pos: &mut usize) -> Result<[u8; 4], RemoteDesktopError> {
    let end = pos
        .checked_add(3)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| RemoteDesktopError::Protocol("truncated ZRLE CPIXEL".into()))?;
    let p = &data[*pos..end];
    *pos = end;
    Ok([p[0], p[1], p[2], 0xff])
}

#[inline]
fn read_rle_len(
    data: &[u8],
    pos: &mut usize,
    remaining_in_tile: usize,
) -> Result<usize, RemoteDesktopError> {
    let mut len = 1usize;
    loop {
        let b = take_u8(data, pos)?;
        len = len
            .checked_add(usize::from(b))
            .ok_or_else(|| RemoteDesktopError::Protocol("ZRLE run length overflow".into()))?;
        if len > remaining_in_tile {
            return Err(RemoteDesktopError::Protocol(
                "ZRLE RLE run extends past end of tile".into(),
            ));
        }
        if b != 255 {
            break;
        }
    }
    Ok(len)
}

/// Decode one ZRLE-encoded rectangle from `compressed` into `out` (`rect.width * rect.height * 4`
/// BGRA bytes).
pub fn decode_zrle(
    compressed: &[u8],
    d: &mut VncDecoders,
    rect: DirtyRect,
    out: &mut [u8],
) -> Result<(), RemoteDesktopError> {
    let w = usize::from(rect.width);
    let h = usize::from(rect.height);
    let expected_out = w
        .checked_mul(h)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| RemoteDesktopError::Protocol("ZRLE output buffer size overflow".into()))?;
    if out.len() != expected_out {
        return Err(RemoteDesktopError::Protocol(format!(
            "ZRLE output buffer length {} does not match expected {expected_out}",
            out.len()
        )));
    }

    let max_out = max_uncompressed_zrle_bytes(w, h);
    let data = d.zrle.decompress_bounded(compressed, max_out)?;
    if rect.is_empty() {
        if !data.is_empty() {
            return Err(RemoteDesktopError::Protocol(
                "ZRLE empty rectangle contained unexpected data".into(),
            ));
        }
        return Ok(());
    }

    let mut pos = 0usize;
    let mut ty = 0usize;
    while ty < h {
        let th = (h - ty).min(TILE_SIZE);
        let mut tx = 0usize;
        while tx < w {
            let tw = (w - tx).min(TILE_SIZE);
            let tile_pixels = tw * th;
            let sub = take_u8(&data, &mut pos)?;

            match sub {
                // Raw tile
                0 => {
                    for py in 0..th {
                        let row_off = ((ty + py) * w + tx) * 4;
                        for px in 0..tw {
                            let c = take_cpixel(&data, &mut pos)?;
                            let dst = row_off + px * 4;
                            out[dst..dst + 4].copy_from_slice(&c);
                        }
                    }
                }
                // Solid tile
                1 => {
                    let c = take_cpixel(&data, &mut pos)?;
                    for py in 0..th {
                        let row_off = ((ty + py) * w + tx) * 4;
                        for px in 0..tw {
                            let dst = row_off + px * 4;
                            out[dst..dst + 4].copy_from_slice(&c);
                        }
                    }
                }
                // Packed palette (2..=16 colors)
                2..=16 => {
                    let pal_size = usize::from(sub);
                    let mut palette = [[0u8; 4]; 16];
                    for slot in palette.iter_mut().take(pal_size) {
                        *slot = take_cpixel(&data, &mut pos)?;
                    }
                    let (bits, per_byte, mask) = if pal_size == 2 {
                        (1usize, 8usize, 0x01u8)
                    } else if pal_size <= 4 {
                        (2usize, 4usize, 0x03u8)
                    } else {
                        (4usize, 2usize, 0x0fu8)
                    };
                    let row_bytes = tw.div_ceil(per_byte);
                    for py in 0..th {
                        let row_end = pos
                            .checked_add(row_bytes)
                            .filter(|&e| e <= data.len())
                            .ok_or_else(|| {
                                RemoteDesktopError::Protocol(
                                    "truncated ZRLE packed palette row".into(),
                                )
                            })?;
                        let row_slice = &data[pos..row_end];
                        pos = row_end;
                        let row_off = ((ty + py) * w + tx) * 4;
                        for px in 0..tw {
                            let byte = row_slice[px / per_byte];
                            let shift = 8 - bits - (px % per_byte) * bits;
                            let idx = usize::from((byte >> shift) & mask);
                            if idx >= pal_size {
                                return Err(RemoteDesktopError::Protocol(format!(
                                    "ZRLE packed palette index {idx} out of bounds (palette size {pal_size})"
                                )));
                            }
                            let dst = row_off + px * 4;
                            out[dst..dst + 4].copy_from_slice(&palette[idx]);
                        }
                    }
                }
                // Unused / forbidden subencodings
                17..=127 | 129 => {
                    return Err(RemoteDesktopError::Protocol(format!(
                        "unsupported ZRLE subencoding {sub}"
                    )));
                }
                // Plain RLE
                128 => {
                    let mut filled = 0usize;
                    while filled < tile_pixels {
                        let c = take_cpixel(&data, &mut pos)?;
                        let run = read_rle_len(&data, &mut pos, tile_pixels - filled)?;
                        for _ in 0..run {
                            let py = filled / tw;
                            let px = filled % tw;
                            let dst = ((ty + py) * w + (tx + px)) * 4;
                            out[dst..dst + 4].copy_from_slice(&c);
                            filled += 1;
                        }
                    }
                }
                // Palette RLE (130..=255 => palette size 2..=127)
                130..=255 => {
                    let pal_size = usize::from(sub - 128);
                    let mut palette = [[0u8; 4]; 127];
                    for slot in palette.iter_mut().take(pal_size) {
                        *slot = take_cpixel(&data, &mut pos)?;
                    }
                    let mut filled = 0usize;
                    while filled < tile_pixels {
                        let b = take_u8(&data, &mut pos)?;
                        let idx = usize::from(b & 0x7f);
                        if idx >= pal_size {
                            return Err(RemoteDesktopError::Protocol(format!(
                                "ZRLE palette RLE index {idx} out of bounds (palette size {pal_size})"
                            )));
                        }
                        let run = if (b & 0x80) != 0 {
                            read_rle_len(&data, &mut pos, tile_pixels - filled)?
                        } else {
                            1
                        };
                        let c = palette[idx];
                        for _ in 0..run {
                            let py = filled / tw;
                            let px = filled % tw;
                            let dst = ((ty + py) * w + (tx + px)) * 4;
                            out[dst..dst + 4].copy_from_slice(&c);
                            filled += 1;
                        }
                    }
                }
            }

            tx += TILE_SIZE;
        }
        ty += TILE_SIZE;
    }

    if pos != data.len() {
        return Err(RemoteDesktopError::Protocol(format!(
            "ZRLE stream has {} trailing bytes after all tiles",
            data.len() - pos
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn compress_zrle(comp: &mut Compress, raw: &[u8]) -> Vec<u8> {
        let before = comp.total_out() as usize;
        let mut out = vec![0u8; raw.len() + 128];
        comp.compress(raw, &mut out, FlushCompress::Sync).unwrap();
        out.truncate(comp.total_out() as usize - before);
        out
    }

    #[test]
    fn zrle_decodes_all_valid_subencodings_and_multi_tile_edges() {
        // 66x65 rect => 4 tiles:
        // (0,0) 64x64: Solid
        // (64,0) 2x64: Plain RLE (including run > 255 -> not needed, 128 pixels total, do 128 run)
        // (0,64) 64x1: Packed palette 4-color (2-bit)
        // (64,64) 2x1: Palette RLE (3 colors, single + run)
        let mut stream = Vec::new();

        // Tile 0 (64x64): Solid BGR(10, 20, 30)
        stream.push(1);
        stream.extend_from_slice(&[10, 20, 30]);

        // Tile 1 (2x64 = 128 px): Plain RLE: 100 px of BGR(1,2,3) + 28 px of BGR(4,5,6)
        stream.push(128);
        stream.extend_from_slice(&[1, 2, 3, 99]); // len = 100
        stream.extend_from_slice(&[4, 5, 6, 27]); // len = 28

        // Tile 2 (64x1): Packed palette 3 colors (2-bit: 4 px/byte => 16 bytes)
        stream.push(3);
        stream.extend_from_slice(&[11, 12, 13]); // idx 0
        stream.extend_from_slice(&[21, 22, 23]); // idx 1
        stream.extend_from_slice(&[31, 32, 33]); // idx 2
        // First 4 pixels: 0, 1, 2, 0 -> 0b00_01_10_00 = 0x18; rest 0
        stream.push(0x18);
        stream.extend_from_slice(&[0u8; 15]);

        // Tile 3 (2x1): Palette RLE (2 colors -> sub = 130): 1 px of idx 1, 1 px of idx 0
        stream.push(130);
        stream.extend_from_slice(&[50, 60, 70]); // idx 0
        stream.extend_from_slice(&[80, 90, 100]); // idx 1
        stream.push(1); // single pixel idx 1
        stream.push(0); // single pixel idx 0

        let mut comp = Compress::new(Compression::default(), true);
        let z = compress_zrle(&mut comp, &stream);

        let rect = DirtyRect {
            x: 0,
            y: 0,
            width: 66,
            height: 65,
        };
        let mut out = vec![0u8; 66 * 65 * 4];
        let mut dec = VncDecoders::new();
        decode_zrle(&z, &mut dec, rect, &mut out).unwrap();

        let px = |x: usize, y: usize| -> [u8; 4] {
            let off = (y * 66 + x) * 4;
            [out[off], out[off + 1], out[off + 2], out[off + 3]]
        };
        assert_eq!(px(0, 0), [10, 20, 30, 255]);
        assert_eq!(px(63, 63), [10, 20, 30, 255]);
        assert_eq!(px(64, 0), [1, 2, 3, 255]);
        assert_eq!(px(65, 49), [1, 2, 3, 255]); // 50th row * 2 = px 99
        assert_eq!(px(64, 50), [4, 5, 6, 255]); // px 100
        assert_eq!(px(0, 64), [11, 12, 13, 255]);
        assert_eq!(px(1, 64), [21, 22, 23, 255]);
        assert_eq!(px(2, 64), [31, 32, 33, 255]);
        assert_eq!(px(3, 64), [11, 12, 13, 255]);
        assert_eq!(px(64, 64), [80, 90, 100, 255]);
        assert_eq!(px(65, 64), [50, 60, 70, 255]);

        // Second rectangle on the SAME persistent zlib stream: Raw 2x2 + 1-bit & 4-bit palette
        let mut stream2 = vec![0]; // Raw 2x2
        stream2.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let z2 = compress_zrle(&mut comp, &stream2);
        let mut out2 = vec![0u8; 2 * 2 * 4];
        decode_zrle(
            &z2,
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            &mut out2,
        )
        .unwrap();
        assert_eq!(&out2[0..4], &[1, 2, 3, 255]);
        assert_eq!(&out2[12..16], &[10, 11, 12, 255]);
    }

    #[test]
    fn zrle_plain_rle_multi_byte_length_and_packed_1bit_4bit() {
        let mut comp = Compress::new(Compression::default(), true);
        let mut dec = VncDecoders::new();

        // 20x20 = 400 px Plain RLE with run length 400 = 1 + 255 + 144 -> [255, 144]
        let mut raw = vec![128, 7, 8, 9, 255, 144];
        let z = compress_zrle(&mut comp, &raw);
        let mut out = vec![0u8; 20 * 20 * 4];
        decode_zrle(
            &z,
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 20,
                height: 20,
            },
            &mut out,
        )
        .unwrap();
        assert!(out.as_chunks::<4>().0.iter().all(|c| *c == [7, 8, 9, 255]));

        // 3x2 1-bit palette (2 colors, row-aligned to 1 byte/row)
        raw.clear();
        raw.extend_from_slice(&[2, 1, 2, 3, 4, 5, 6, 0b1010_0000, 0b0100_0000]);
        let z2 = compress_zrle(&mut comp, &raw);
        let mut out2 = vec![0u8; 3 * 2 * 4];
        decode_zrle(
            &z2,
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 3,
                height: 2,
            },
            &mut out2,
        )
        .unwrap();
        assert_eq!(&out2[0..4], &[4, 5, 6, 255]);
        assert_eq!(&out2[4..8], &[1, 2, 3, 255]);
        assert_eq!(&out2[8..12], &[4, 5, 6, 255]);
        assert_eq!(&out2[12..16], &[1, 2, 3, 255]);
        assert_eq!(&out2[16..20], &[4, 5, 6, 255]);

        // 3x1 4-bit palette (5 colors, 2 bytes)
        raw.clear();
        raw.push(5);
        for i in 0..5u8 {
            raw.extend_from_slice(&[i * 10, i * 20, i * 30]);
        }
        raw.extend_from_slice(&[0x42, 0x30]); // pixels: 4, 2, 3
        let z3 = compress_zrle(&mut comp, &raw);
        let mut out3 = vec![0u8; 3 * 4];
        decode_zrle(
            &z3,
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 3,
                height: 1,
            },
            &mut out3,
        )
        .unwrap();
        assert_eq!(&out3[0..4], &[40, 80, 120, 255]);
        assert_eq!(&out3[4..8], &[20, 40, 60, 255]);
        assert_eq!(&out3[8..12], &[30, 60, 90, 255]);
    }

    #[test]
    fn zrle_rejects_invalid_subencodings_oob_runs_oob_palette_and_trailing_bytes() {
        let rect = DirtyRect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let run_case = |raw: &[u8]| {
            let mut comp = Compress::new(Compression::default(), true);
            let z = compress_zrle(&mut comp, raw);
            let mut dec = VncDecoders::new();
            let mut out = vec![0u8; 4 * 4 * 4];
            decode_zrle(&z, &mut dec, rect, &mut out)
        };

        // Forbidden subencodings 17..=127 and 129
        for bad in [17u8, 50, 127, 129] {
            assert!(run_case(&[bad]).is_err(), "subencoding {bad} must fail");
        }

        // Plain RLE run past tile end (17 pixels in 4x4 tile)
        assert!(run_case(&[128, 1, 2, 3, 16]).is_err());

        // Palette RLE run past tile end
        assert!(run_case(&[130, 1, 2, 3, 4, 5, 6, 0x80, 16]).is_err());

        // Packed palette index out of bounds (3-color palette, index 3)
        assert!(run_case(&[3, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0xFF, 0, 0, 0]).is_err());

        // Palette RLE index out of bounds (2-color palette, index 2)
        assert!(run_case(&[130, 1, 2, 3, 4, 5, 6, 2]).is_err());

        // Trailing byte after solid tile
        assert!(run_case(&[1, 1, 2, 3, 0x99]).is_err());
    }
}
