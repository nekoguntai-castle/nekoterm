//! RFB Tight encoding decoder (encoding 7).
//!
//! Supports:
//! - Stream reset bits 0..4 (applied before decoding even for Fill and JPEG)
//! - FillCompression (`0b1000`): 3-byte TPIXEL `[R, G, B]`
//! - JpegCompression (`0b1001`): compact length (`<= 4 MiB`), header dimensions verified before decode
//! - BasicCompression (`0b0xxx`): zlib streams 0..3 with Copy (0), Palette (1), and Gradient (2) filters
//!
//! Rejects widths `> 2048`, rectangles outside the framebuffer, Tight-without-zlib (`0b1010`/`0b1110`),
//! JPEG when not offered, out-of-range palette indices, and zip bombs.

use super::{DecodeBudget, VncDecoders, read_exact, read_u8};
use crate::remote_desktop::RemoteDesktopError;
use crate::remote_desktop::framebuffer::{
    DirtyRect, Framebuffer, MAX_ZLIB_COMPRESSED_BYTES, ZlibDecoder,
};
use std::io::Cursor;
use std::sync::Mutex;
use tokio::io::AsyncRead;

/// Maximum rectangle width allowed by the RFB Tight encoding specification.
pub const MAX_TIGHT_WIDTH: u16 = 2048;

/// Maximum JPEG payload accepted for a single Tight rectangle (4 MiB; compact length max is 4,194,303).
pub const MAX_TIGHT_JPEG_BYTES: usize = 4 * 1024 * 1024;

/// Filtered payloads shorter than 12 bytes are sent uncompressed in Tight BasicCompression.
const TIGHT_MIN_COMPRESS_BYTES: usize = 12;

/// Decode a 1..=3 byte Tight compact length (`0..=4_194_303`).
pub(crate) async fn read_compact_len<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<usize, RemoteDesktopError> {
    let b0 = read_u8(r).await?;
    let mut len = usize::from(b0 & 0x7f);
    if (b0 & 0x80) != 0 {
        let b1 = read_u8(r).await?;
        len |= usize::from(b1 & 0x7f) << 7;
        if (b1 & 0x80) != 0 {
            let b2 = read_u8(r).await?;
            len |= usize::from(b2) << 14;
        }
    }
    Ok(len)
}

fn jpeg_limits(w: u16, h: u16) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(u32::from(w));
    limits.max_image_height = Some(u32::from(h));
    let max_alloc = u64::from(w)
        .saturating_mul(u64::from(h))
        .saturating_mul(8)
        .saturating_add(4 * 1024 * 1024)
        .min(64 * 1024 * 1024);
    limits.max_alloc = Some(max_alloc);
    limits
}

async fn read_basic_payload<R: AsyncRead + Unpin>(
    r: &mut R,
    decoder: &mut ZlibDecoder,
    expected: usize,
) -> Result<Vec<u8>, RemoteDesktopError> {
    if expected < TIGHT_MIN_COMPRESS_BYTES {
        let mut raw = vec![0u8; expected];
        if expected > 0 {
            read_exact(r, &mut raw).await?;
        }
        Ok(raw)
    } else {
        let comp_len = read_compact_len(r).await?;
        if comp_len > MAX_ZLIB_COMPRESSED_BYTES {
            return Err(RemoteDesktopError::Protocol(format!(
                "Tight zlib payload length {comp_len} exceeds limit"
            )));
        }
        let mut comp = vec![0u8; comp_len];
        if comp_len > 0 {
            read_exact(r, &mut comp).await?;
        }
        decoder.decompress_exact(&comp, expected)
    }
}

/// Decode one Tight-encoded rectangle from `r` into `fb`.
///
/// Assumes the active pixel format is `PixelFormat::bgra32()` (32 bpp, depth 24, 8-bit R/G/B),
/// so `TPIXEL` is 3 bytes `[R, G, B]`.
pub async fn decode_tight<R: AsyncRead + Unpin>(
    r: &mut R,
    d: &mut VncDecoders,
    rect: DirtyRect,
    jpeg_offered: bool,
    fb: &Mutex<Framebuffer>,
    budget: &mut DecodeBudget,
) -> Result<(), RemoteDesktopError> {
    // Validate rectangle bounds and Tight width cap BEFORE reading or allocating anything.
    if rect.width > MAX_TIGHT_WIDTH {
        return Err(RemoteDesktopError::Protocol(format!(
            "Tight rectangle width {} exceeds maximum {MAX_TIGHT_WIDTH}",
            rect.width
        )));
    }
    {
        let guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.validate_rect(rect.x, rect.y, rect.width, rect.height)?;
    }

    let pixels = usize::from(rect.width)
        .checked_mul(usize::from(rect.height))
        .ok_or_else(|| {
            RemoteDesktopError::Protocol("Tight rectangle pixel count overflow".into())
        })?;
    let bgra_bytes = pixels
        .checked_mul(4)
        .ok_or_else(|| RemoteDesktopError::Protocol("Tight rectangle byte size overflow".into()))?;

    let control = read_u8(r).await?;
    // Low 4 bits reset zlib streams 0..4 BEFORE decoding, even for Fill and JPEG.
    for i in 0..4 {
        if (control & (1 << i)) != 0 {
            d.tight[i].reset();
        }
    }

    let high = control >> 4;
    match high {
        // FillCompression
        0b1000 => {
            let mut tpixel = [0u8; 3];
            read_exact(r, &mut tpixel).await?;
            budget.charge(bgra_bytes)?;
            if !rect.is_empty() {
                let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.fill_rect_bgra(rect, [tpixel[2], tpixel[1], tpixel[0], 0xff])?;
            }
            Ok(())
        }
        // JpegCompression
        0b1001 => {
            if !jpeg_offered {
                return Err(RemoteDesktopError::Protocol(
                    "server sent Tight JPEG when JPEG was not offered".into(),
                ));
            }
            if rect.is_empty() {
                return Err(RemoteDesktopError::Protocol(
                    "Tight JPEG rectangle has zero dimensions".into(),
                ));
            }
            let jpeg_len = read_compact_len(r).await?;
            if jpeg_len == 0 || jpeg_len > MAX_TIGHT_JPEG_BYTES {
                return Err(RemoteDesktopError::Protocol(format!(
                    "Tight JPEG payload length {jpeg_len} out of bounds"
                )));
            }
            budget.charge(bgra_bytes)?;
            let mut buf = vec![0u8; jpeg_len];
            read_exact(r, &mut buf).await?;

            // Verify JPEG header dimensions match the rectangle BEFORE decoding pixels, and
            // guard the third-party JPEG decoder against panics on hostile input.
            let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut dim_reader =
                    image::ImageReader::with_format(Cursor::new(&buf), image::ImageFormat::Jpeg);
                dim_reader.limits(jpeg_limits(rect.width, rect.height));
                let (jw, jh) = dim_reader.into_dimensions().map_err(|e| {
                    RemoteDesktopError::Protocol(format!("invalid Tight JPEG header: {e}"))
                })?;
                if jw != u32::from(rect.width) || jh != u32::from(rect.height) {
                    return Err(RemoteDesktopError::Protocol(format!(
                        "Tight JPEG dimensions {jw}x{jh} do not match rectangle {}x{}",
                        rect.width, rect.height
                    )));
                }

                let mut dec_reader =
                    image::ImageReader::with_format(Cursor::new(&buf), image::ImageFormat::Jpeg);
                dec_reader.limits(jpeg_limits(rect.width, rect.height));
                let img = dec_reader.decode().map_err(|e| {
                    RemoteDesktopError::Protocol(format!("Tight JPEG decode failed: {e}"))
                })?;
                let rgb = img.to_rgb8();
                if rgb.width() != u32::from(rect.width) || rgb.height() != u32::from(rect.height) {
                    return Err(RemoteDesktopError::Protocol(
                        "Tight JPEG decoded dimensions mismatch".into(),
                    ));
                }
                Ok(rgb)
            }))
            .map_err(|_| {
                RemoteDesktopError::Protocol(
                    "Tight JPEG decoder panicked on malformed input".into(),
                )
            })??;

            let mut bgra = Vec::with_capacity(bgra_bytes);
            for px in decoded.as_raw().as_chunks::<3>().0 {
                bgra.extend_from_slice(&[px[2], px[1], px[0], 0xff]);
            }
            let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.write_bgra_rect(rect, &bgra)
        }
        // BasicCompression (bit 7 == 0)
        0b0000..=0b0111 => {
            let stream_id = usize::from((control >> 4) & 0x03);
            let filter_id = if (control & 0x40) != 0 {
                read_u8(r).await?
            } else {
                0
            };
            budget.charge(bgra_bytes)?;

            match filter_id {
                // CopyFilter
                0 => {
                    let expected = pixels.checked_mul(3).ok_or_else(|| {
                        RemoteDesktopError::Protocol("Tight CopyFilter size overflow".into())
                    })?;
                    let data = read_basic_payload(r, &mut d.tight[stream_id], expected).await?;
                    if rect.is_empty() {
                        return Ok(());
                    }
                    let mut bgra = Vec::with_capacity(bgra_bytes);
                    for px in data.as_chunks::<3>().0 {
                        bgra.extend_from_slice(&[px[2], px[1], px[0], 0xff]);
                    }
                    let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.write_bgra_rect(rect, &bgra)
                }
                // PaletteFilter
                1 => {
                    let n_colors = usize::from(read_u8(r).await?) + 1;
                    if n_colors < 2 {
                        return Err(RemoteDesktopError::Protocol(
                            "Tight PaletteFilter requires at least 2 colors".into(),
                        ));
                    }
                    let mut pal_bytes = vec![0u8; n_colors * 3];
                    read_exact(r, &mut pal_bytes).await?;
                    let mut palette = Vec::with_capacity(n_colors);
                    for px in pal_bytes.as_chunks::<3>().0 {
                        palette.push([px[2], px[1], px[0], 0xff]);
                    }

                    let expected = if n_colors == 2 {
                        usize::from(rect.width)
                            .div_ceil(8)
                            .checked_mul(usize::from(rect.height))
                            .ok_or_else(|| {
                                RemoteDesktopError::Protocol(
                                    "Tight 1-bit PaletteFilter size overflow".into(),
                                )
                            })?
                    } else {
                        pixels
                    };
                    let data = read_basic_payload(r, &mut d.tight[stream_id], expected).await?;
                    if rect.is_empty() {
                        return Ok(());
                    }

                    let mut bgra = Vec::with_capacity(bgra_bytes);
                    if n_colors == 2 {
                        let w = usize::from(rect.width);
                        let h = usize::from(rect.height);
                        let row_bytes = w.div_ceil(8);
                        for row in 0..h {
                            let row_slice = &data[row * row_bytes..(row + 1) * row_bytes];
                            for col in 0..w {
                                let bit = (row_slice[col >> 3] >> (7 - (col & 7))) & 1;
                                bgra.extend_from_slice(&palette[usize::from(bit)]);
                            }
                        }
                    } else {
                        for &idx in &data {
                            let color = palette.get(usize::from(idx)).ok_or_else(|| {
                                RemoteDesktopError::Protocol(format!(
                                    "Tight palette index {idx} out of bounds (palette size {n_colors})"
                                ))
                            })?;
                            bgra.extend_from_slice(color);
                        }
                    }
                    let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.write_bgra_rect(rect, &bgra)
                }
                // GradientFilter
                2 => {
                    let expected = pixels.checked_mul(3).ok_or_else(|| {
                        RemoteDesktopError::Protocol("Tight GradientFilter size overflow".into())
                    })?;
                    let data = read_basic_payload(r, &mut d.tight[stream_id], expected).await?;
                    if rect.is_empty() {
                        return Ok(());
                    }
                    let w = usize::from(rect.width);
                    let h = usize::from(rect.height);
                    let mut prev_row = vec![[0i16; 3]; w];
                    let mut bgra = Vec::with_capacity(bgra_bytes);
                    for y in 0..h {
                        let mut left = [0i16; 3];
                        let mut up_left = [0i16; 3];
                        for (x, prev_px) in prev_row.iter_mut().enumerate() {
                            let up = *prev_px;
                            let off = (y * w + x) * 3;
                            let mut curr = [0u8; 3];
                            for c in 0..3 {
                                let pred = (left[c] + up[c] - up_left[c]).clamp(0, 255) as u8;
                                curr[c] = pred.wrapping_add(data[off + c]);
                            }
                            bgra.extend_from_slice(&[curr[2], curr[1], curr[0], 0xff]);
                            up_left = up;
                            left = [i16::from(curr[0]), i16::from(curr[1]), i16::from(curr[2])];
                            *prev_px = left;
                        }
                    }
                    let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.write_bgra_rect(rect, &bgra)
                }
                other => Err(RemoteDesktopError::Protocol(format!(
                    "unsupported Tight filter id {other}"
                ))),
            }
        }
        // Any other high nibble (including Tight-without-zlib 0b1010/0b1110) is rejected.
        other => Err(RemoteDesktopError::Protocol(format!(
            "unsupported Tight compression control high bits 0b{other:04b}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    pub(crate) fn encode_compact_len(mut len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut b = (len & 0x7f) as u8;
        len >>= 7;
        if len > 0 {
            b |= 0x80;
        }
        out.push(b);
        if len > 0 {
            let mut b1 = (len & 0x7f) as u8;
            len >>= 7;
            if len > 0 {
                b1 |= 0x80;
            }
            out.push(b1);
            if len > 0 {
                out.push((len & 0xff) as u8);
            }
        }
        out
    }

    fn zlib_sync(comp: &mut Compress, src: &[u8]) -> Vec<u8> {
        let before = comp.total_out() as usize;
        let mut out = vec![0u8; src.len() + 64];
        comp.compress(src, &mut out, FlushCompress::Sync).unwrap();
        out.truncate(comp.total_out() as usize - before);
        out
    }

    #[tokio::test]
    async fn compact_length_round_trips_spec_boundaries() {
        for &v in &[0usize, 1, 127, 128, 10_000, 16_383, 16_384, 4_194_303] {
            let enc = encode_compact_len(v);
            if v == 10_000 {
                assert_eq!(enc, vec![0x90, 0x4E]);
            }
            let mut cur = Cursor::new(enc);
            assert_eq!(read_compact_len(&mut cur).await.unwrap(), v);
        }
    }

    #[tokio::test]
    async fn tight_fill_and_stream_reset_bits() {
        let fb = Mutex::new(Framebuffer::new(8, 8).unwrap());
        let mut dec = VncDecoders::new();
        let mut budget = DecodeBudget::new();

        // Prime stream 0 with a CopyFilter compressed block first.
        let mut c0 = Compress::new(Compression::default(), true);
        let raw_rgb = vec![10u8, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let z0 = zlib_sync(&mut c0, &raw_rgb);
        let mut wire0 = vec![0x00u8]; // Basic, stream 0, CopyFilter
        wire0.extend_from_slice(&encode_compact_len(z0.len()));
        wire0.extend_from_slice(&z0);
        let rect0 = DirtyRect {
            x: 0,
            y: 0,
            width: 4,
            height: 1,
        };
        decode_tight(
            &mut Cursor::new(wire0),
            &mut dec,
            rect0,
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(fb.lock().unwrap().pixel_bgra(0, 0), Some([30, 20, 10, 255]));
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(3, 0),
            Some([120, 110, 100, 255])
        );

        // Now send Fill with bit 0 set (0x81): resets stream 0 AND fills (0,1 2x2) with RGB(0xAA,0xBB,0xCC).
        let wire_fill = vec![0x81, 0xAA, 0xBB, 0xCC];
        let rect_fill = DirtyRect {
            x: 0,
            y: 1,
            width: 2,
            height: 2,
        };
        decode_tight(
            &mut Cursor::new(wire_fill),
            &mut dec,
            rect_fill,
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(1, 2),
            Some([0xCC, 0xBB, 0xAA, 0xFF])
        );

        // Because Fill reset stream 0, a brand-new zlib stream (fresh header) on stream 0 succeeds!
        let mut c0_fresh = Compress::new(Compression::default(), true);
        let z0_fresh = zlib_sync(&mut c0_fresh, &raw_rgb);
        let mut wire_after = vec![0x00u8];
        wire_after.extend_from_slice(&encode_compact_len(z0_fresh.len()));
        wire_after.extend_from_slice(&z0_fresh);
        decode_tight(
            &mut Cursor::new(wire_after),
            &mut dec,
            DirtyRect {
                x: 4,
                y: 0,
                width: 4,
                height: 1,
            },
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(fb.lock().unwrap().pixel_bgra(4, 0), Some([30, 20, 10, 255]));
    }

    #[tokio::test]
    async fn tight_copy_uncompressed_under_12_bytes() {
        let fb = Mutex::new(Framebuffer::new(4, 4).unwrap());
        let mut dec = VncDecoders::new();
        let mut budget = DecodeBudget::new();
        // 3 pixels = 9 bytes < 12 -> sent raw without compact length or zlib
        let wire = vec![
            0x00, // Basic, stream 0, no filter byte
            1, 2, 3, 4, 5, 6, 7, 8, 9,
        ];
        decode_tight(
            &mut Cursor::new(wire),
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 3,
                height: 1,
            },
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(fb.lock().unwrap().pixel_bgra(0, 0), Some([3, 2, 1, 255]));
        assert_eq!(fb.lock().unwrap().pixel_bgra(2, 0), Some([9, 8, 7, 255]));
    }

    #[tokio::test]
    async fn tight_palette_1bit_and_8bit_and_oob_rejected() {
        let fb = Mutex::new(Framebuffer::new(10, 4).unwrap());
        let mut dec = VncDecoders::new();
        let mut budget = DecodeBudget::new();

        // 2-color (1-bit) palette, 9x2 rect => 2 bytes/row * 2 = 4 bytes (< 12 raw).
        let mut wire = vec![
            0x40, // Basic, stream 0, read-filter-id
            1,    // PaletteFilter
            1,    // n_colors - 1 => 2 colors
            255,
            0,
            0, // color 0: red
            0,
            0,
            255, // color 1: blue
            0b1010_1010,
            0b1000_0000, // row 0: pixels 0..9
            0b0101_0101,
            0b0000_0000, // row 1: pixels 0..9
        ];
        decode_tight(
            &mut Cursor::new(&wire),
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 9,
                height: 2,
            },
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();
        assert_eq!(fb.lock().unwrap().pixel_bgra(0, 0), Some([255, 0, 0, 255])); // bit 1 = blue
        assert_eq!(fb.lock().unwrap().pixel_bgra(1, 0), Some([0, 0, 255, 255])); // bit 0 = red
        assert_eq!(fb.lock().unwrap().pixel_bgra(8, 0), Some([255, 0, 0, 255])); // bit 1 = blue
        assert_eq!(fb.lock().unwrap().pixel_bgra(0, 1), Some([0, 0, 255, 255])); // bit 0 = red

        // 3-color (8-bit) palette with out-of-bounds index 3 -> Protocol error
        wire.clear();
        wire.extend_from_slice(&[
            0x40, 1, 2, // 3 colors
            1, 2, 3, 4, 5, 6, 7, 8, 9, // palette
            0, 1, 2, 3, // index 3 is invalid!
        ]);
        let err = decode_tight(
            &mut Cursor::new(&wire),
            &mut dec,
            DirtyRect {
                x: 0,
                y: 2,
                width: 4,
                height: 1,
            },
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("out of bounds"), "{err}");

        // 1-color palette (n_colors - 1 == 0) is rejected
        let wire_1 = vec![0x40, 1, 0, 1, 2, 3, 0];
        assert!(
            decode_tight(
                &mut Cursor::new(wire_1),
                &mut dec,
                DirtyRect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                false,
                &fb,
                &mut budget,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn tight_gradient_filter_reconstructs_exact_pixels() {
        // 3x2 image with known RGB values
        let src_rgb: [[[u8; 3]; 3]; 2] = [
            [[10, 20, 30], [30, 50, 70], [250, 10, 200]],
            [[40, 60, 80], [60, 100, 120], [5, 255, 10]],
        ];
        // Compute gradient diffs per RFB spec
        let mut diffs = Vec::new();
        for y in 0..2usize {
            for x in 0..3usize {
                for (c, &val) in src_rgb[y][x].iter().enumerate() {
                    let left = if x > 0 {
                        i16::from(src_rgb[y][x - 1][c])
                    } else {
                        0
                    };
                    let up = if y > 0 {
                        i16::from(src_rgb[y - 1][x][c])
                    } else {
                        0
                    };
                    let up_left = if x > 0 && y > 0 {
                        i16::from(src_rgb[y - 1][x - 1][c])
                    } else {
                        0
                    };
                    let pred = (left + up - up_left).clamp(0, 255) as u8;
                    diffs.push(val.wrapping_sub(pred));
                }
            }
        }
        let mut c2 = Compress::new(Compression::default(), true);
        let z = zlib_sync(&mut c2, &diffs);
        let mut wire = vec![0x60, 2]; // Basic, stream 2 (0b0110_0000), GradientFilter (2)
        wire.extend_from_slice(&encode_compact_len(z.len()));
        wire.extend_from_slice(&z);

        let fb = Mutex::new(Framebuffer::new(4, 4).unwrap());
        let mut dec = VncDecoders::new();
        let mut budget = DecodeBudget::new();
        decode_tight(
            &mut Cursor::new(wire),
            &mut dec,
            DirtyRect {
                x: 1,
                y: 1,
                width: 3,
                height: 2,
            },
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();

        let guard = fb.lock().unwrap();
        for y in 0..2u16 {
            for x in 0..3u16 {
                let [r, g, b] = src_rgb[y as usize][x as usize];
                assert_eq!(
                    guard.pixel_bgra(x + 1, y + 1),
                    Some([b, g, r, 255]),
                    "at ({x}, {y})"
                );
            }
        }
    }

    #[tokio::test]
    async fn tight_jpeg_valid_wrong_dims_not_offered_and_corrupt() {
        // Encode a 16x16 solid orange JPEG
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([240, 120, 30]));
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();

        let mut wire = vec![0x90]; // JpegCompression
        wire.extend_from_slice(&encode_compact_len(jpeg.len()));
        wire.extend_from_slice(&jpeg);

        let fb = Mutex::new(Framebuffer::new(32, 32).unwrap());
        let mut dec = VncDecoders::new();
        let mut budget = DecodeBudget::new();

        // 1. Rejected when jpeg_offered == false
        let err = decode_tight(
            &mut Cursor::new(&wire),
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            },
            false,
            &fb,
            &mut budget,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not offered"), "{err}");

        // 2. Rejected when JPEG dimensions (16x16) != rect (8x8)
        let err = decode_tight(
            &mut Cursor::new(&wire),
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            true,
            &fb,
            &mut budget,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("do not match") || err.to_string().contains("header"),
            "{err}"
        );

        // 3. Succeeds with matching dimensions
        decode_tight(
            &mut Cursor::new(&wire),
            &mut dec,
            DirtyRect {
                x: 4,
                y: 4,
                width: 16,
                height: 16,
            },
            true,
            &fb,
            &mut budget,
        )
        .await
        .unwrap();
        let px = fb.lock().unwrap().pixel_bgra(10, 10).unwrap();
        assert!((i16::from(px[2]) - 240).abs() <= 4, "R={}", px[2]);
        assert!((i16::from(px[1]) - 120).abs() <= 4, "G={}", px[1]);
        assert!((i16::from(px[0]) - 30).abs() <= 4, "B={}", px[0]);
        assert_eq!(px[3], 255);

        // 4. Corrupt JPEG bytes -> Protocol error
        let mut corrupt = vec![0x90];
        corrupt.extend_from_slice(&encode_compact_len(8));
        corrupt.extend_from_slice(b"notajpeg");
        assert!(
            decode_tight(
                &mut Cursor::new(corrupt),
                &mut dec,
                DirtyRect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                },
                true,
                &fb,
                &mut budget,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn tight_rejects_width_over_2048_and_no_zlib_control_bits() {
        let fb = Mutex::new(Framebuffer::new(2500, 16).unwrap());
        let mut dec = VncDecoders::new();
        let mut budget = DecodeBudget::new();

        // Width 2049 rejected before reading any bytes
        let err = decode_tight(
            &mut Cursor::new(&[][..]),
            &mut dec,
            DirtyRect {
                x: 0,
                y: 0,
                width: 2049,
                height: 1,
            },
            true,
            &fb,
            &mut budget,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("2048"), "{err}");

        // Tight-without-zlib (0xA0 / 0xE0) rejected
        for ctrl in [0xA0u8, 0xE0, 0xB0, 0xF0] {
            let err = decode_tight(
                &mut Cursor::new([ctrl]),
                &mut dec,
                DirtyRect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                },
                true,
                &fb,
                &mut budget,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("unsupported Tight"), "{err}");
        }
    }
}
