//! Isolated codec seam for `MS-RDPEGFX` wrapping `ironrdp-graphics`.
//!
//! All `ironrdp_graphics` calls live in this file and are wrapped in `std::panic::catch_unwind`
//! so a bug in a third-party decoder ends the session cleanly instead of taking down the app.
//!
//! Pixel format note:
//! - Our surfaces and `Framebuffer` store top-down BGRA (`[B, G, R, A]`).
//! - `ironrdp_graphics::clearcodec::ClearCodecDecoder` outputs BGRA directly.
//! - `ironrdp_graphics::rdp6::BitmapStreamDecoder::decode_bitmap_stream_to_rgba32` outputs RGBA;
//!   we swap R and B to BGRA here.
//! - `ironrdp_graphics::progressive::ProgressiveDecoder` outputs 64x64 RGBA tiles; the surface
//!   blitter converts RGBA -> BGRA when writing clipped update rectangles.

use super::GfxError;
use super::surface::GfxRect;
use super::wire::{PIXEL_FORMAT_ARGB_8888, PIXEL_FORMAT_XRGB_8888};
use ironrdp_graphics::alpha::{self, AlphaRun};
use ironrdp_graphics::clearcodec::ClearCodecDecoder;
use ironrdp_graphics::progressive::{DecodedTile, ProgressiveDecoder};
use ironrdp_graphics::rdp6::BitmapStreamDecoder;
use ironrdp_graphics::zgfx::Decompressor as ZgfxDecompressor;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Maximum payload size of a single ZGFX segment (MS-RDPEGFX §3.1.9.1.2).
pub const MAX_ZGFX_SEGMENT_BYTES: usize = 65_535;
/// Maximum total decompressed bytes accepted from one ZGFX segmented message (64 MiB).
pub const MAX_ZGFX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

const ZGFX_DESCRIPTOR_SINGLE: u8 = 0xE0;
const ZGFX_DESCRIPTOR_MULTIPART: u8 = 0xE1;

/// Persistent codec state for one `MS-RDPEGFX` channel.
pub struct GfxCodecs {
    zgfx: ZgfxDecompressor,
    planar: BitmapStreamDecoder,
    clearcodec: ClearCodecDecoder,
    progressive: ProgressiveDecoder,
}

impl std::fmt::Debug for GfxCodecs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GfxCodecs").finish_non_exhaustive()
    }
}

impl Default for GfxCodecs {
    fn default() -> Self {
        Self::new()
    }
}

impl GfxCodecs {
    pub fn new() -> Self {
        Self {
            zgfx: ZgfxDecompressor::new(),
            planar: BitmapStreamDecoder::default(),
            clearcodec: ClearCodecDecoder::new(),
            progressive: ProgressiveDecoder::new(),
        }
    }

    pub fn begin_frame(&mut self) {
        self.progressive.begin_frame();
    }

    pub fn end_frame(&mut self) {
        self.progressive.end_frame();
    }

    pub fn delete_context(&mut self, surface_id: u16, codec_context_id: u32) {
        self.progressive
            .delete_context(surface_id, codec_context_id);
    }

    pub fn delete_surface(&mut self, surface_id: u16) {
        self.progressive.delete_surface(surface_id);
    }

    /// Drop all RemoteFX Progressive tile contexts and sub-band references (called on
    /// `ResetGraphics`). Keeps ZGFX history intact per MS-RDPEGFX.
    pub fn reset_progressive(&mut self) {
        self.progressive.clear();
    }

    /// Validate ZGFX segmented descriptor and limits BEFORE delegating decompression to
    /// `ironrdp_graphics::zgfx::Decompressor`.
    pub fn decompress_segmented(&mut self, segmented: &[u8]) -> Result<Vec<u8>, GfxError> {
        validate_zgfx_header(segmented)?;

        let mut out = Vec::new();
        let res = catch_unwind(AssertUnwindSafe(|| {
            self.zgfx.decompress(segmented, &mut out)
        }))
        .map_err(|_| GfxError::Protocol("ZGFX decompressor panicked".into()))?;

        res.map_err(|e| GfxError::Protocol(format!("ZGFX decode error: {e}")))?;

        if out.len() > MAX_ZGFX_DECOMPRESSED_BYTES {
            return Err(GfxError::Limit(
                "ZGFX decompressed output exceeded 64 MiB limit",
            ));
        }
        Ok(out)
    }

    /// Decode `CODEC_UNCOMPRESSED (0x0000)` raw 32bpp XRGB/ARGB pixels into BGRA.
    pub fn decode_uncompressed(
        data: &[u8],
        rect: GfxRect,
        pixel_format: u8,
    ) -> Result<Vec<u8>, GfxError> {
        if pixel_format != PIXEL_FORMAT_XRGB_8888 && pixel_format != PIXEL_FORMAT_ARGB_8888 {
            return Err(GfxError::Protocol(format!(
                "unsupported uncompressed pixel format 0x{pixel_format:02x}"
            )));
        }
        let expected = rect
            .pixel_count()
            .checked_mul(4)
            .ok_or(GfxError::Limit("uncompressed bitmap size overflow"))?;
        if data.len() < expected {
            return Err(GfxError::Protocol(format!(
                "short uncompressed GFX bitmap: expected {expected} bytes, got {}",
                data.len()
            )));
        }
        let mut out = data[..expected].to_vec();
        if pixel_format == PIXEL_FORMAT_XRGB_8888 {
            for px in out.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
        }
        Ok(out)
    }

    /// Decode `CODEC_PLANAR (0x000A)` (`RDP6_BITMAP_STREAM`) into top-down BGRA.
    pub fn decode_planar(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Vec<u8>, GfxError> {
        decode_planar_with(&mut self.planar, data, width, height)
    }

    /// Decode `CODEC_CLEARCODEC (0x0008)` into top-down BGRA.
    pub fn decode_clearcodec(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Vec<u8>, GfxError> {
        let expected = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|p| p.checked_mul(4))
            .ok_or(GfxError::Limit("ClearCodec bitmap size overflow"))?;
        let res = catch_unwind(AssertUnwindSafe(|| {
            self.clearcodec.decode(data, width, height)
        }))
        .map_err(|_| GfxError::Protocol("ClearCodec decoder panicked".into()))?;
        let pixels =
            res.map_err(|e| GfxError::Protocol(format!("ClearCodec decode error: {e}")))?;
        if pixels.len() != expected {
            return Err(GfxError::Protocol(format!(
                "ClearCodec decoder produced {} bytes, expected {expected}",
                pixels.len()
            )));
        }
        Ok(pixels)
    }

    /// Decode `CODEC_CAPROGRESSIVE (0x0009)` (RemoteFX Progressive) returning decoded 64x64 RGBA
    /// tiles and their surface-coordinate update rectangles.
    pub fn decode_progressive(
        &mut self,
        surface_id: u16,
        codec_context_id: u32,
        surface_width: u16,
        surface_height: u16,
        data: &[u8],
    ) -> Result<Vec<DecodedTile>, GfxError> {
        let res = catch_unwind(AssertUnwindSafe(|| {
            self.progressive.decode_bitmap(
                surface_id,
                codec_context_id,
                surface_width,
                surface_height,
                data,
            )
        }))
        .map_err(|_| GfxError::Protocol("RemoteFX Progressive decoder panicked".into()))?;
        res.map_err(|e| GfxError::Protocol(format!("RemoteFX Progressive decode error: {e}")))
    }

    /// Decode `CODEC_ALPHA (0x000C)` into a row-major `width * height` alpha plane.
    pub fn decode_alpha(data: &[u8], width: u16, height: u16) -> Result<Vec<u8>, GfxError> {
        let expected = usize::from(width)
            .checked_mul(usize::from(height))
            .ok_or(GfxError::Limit("Alpha bitmap size overflow"))?;
        let mut alpha_plane = vec![0xFFu8; expected];
        let res = catch_unwind(AssertUnwindSafe(|| {
            alpha::decode(data, width, height, |first_pixel, run| match run {
                AlphaRun::Values(vals) => {
                    if let Some(end) = first_pixel.checked_add(vals.len())
                        && end <= alpha_plane.len()
                    {
                        alpha_plane[first_pixel..end].copy_from_slice(vals);
                    }
                }
                AlphaRun::Fill { value, len } => {
                    if let Some(end) = first_pixel.checked_add(len)
                        && end <= alpha_plane.len()
                    {
                        alpha_plane[first_pixel..end].fill(value);
                    }
                }
            })
        }))
        .map_err(|_| GfxError::Protocol("Alpha codec decoder panicked".into()))?;
        res.map_err(|e| GfxError::Protocol(format!("Alpha decode error: {e}")))?;
        Ok(alpha_plane)
    }
}

/// Decode a standalone `RDP6_BITMAP_STREAM` (e.g. classic compressed 32bpp RDP bitmap update)
/// into top-down BGRA pixels.
pub fn decode_planar_standalone(data: &[u8], width: u16, height: u16) -> Result<Vec<u8>, GfxError> {
    let mut decoder = BitmapStreamDecoder::default();
    decode_planar_with(&mut decoder, data, width, height)
}

fn decode_planar_with(
    decoder: &mut BitmapStreamDecoder,
    data: &[u8],
    width: u16,
    height: u16,
) -> Result<Vec<u8>, GfxError> {
    let expected = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|p| p.checked_mul(4))
        .ok_or(GfxError::Limit("planar bitmap size overflow"))?;
    let mut pixels = Vec::with_capacity(expected);
    let res = catch_unwind(AssertUnwindSafe(|| {
        decoder.decode_bitmap_stream_to_rgba32(
            data,
            &mut pixels,
            usize::from(width),
            usize::from(height),
        )
    }))
    .map_err(|_| GfxError::Protocol("Planar bitmap decoder panicked".into()))?;
    res.map_err(|e| GfxError::Protocol(format!("Planar decode error: {e}")))?;

    if pixels.len() != expected {
        return Err(GfxError::Protocol(format!(
            "Planar decoder produced {} bytes, expected {expected}",
            pixels.len()
        )));
    }
    // BitmapStreamDecoder outputs RGBA; swap R and B into BGRA.
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Ok(pixels)
}

/// Inspect `RDP_SEGMENTED_DATA` header before calling into `ironrdp_graphics::zgfx` to enforce
/// our strict 65,535-byte per-segment and 64 MiB total limits.
fn validate_zgfx_header(segmented: &[u8]) -> Result<(), GfxError> {
    let Some(&descriptor) = segmented.first() else {
        return Err(GfxError::Protocol("empty ZGFX segmented message".into()));
    };
    match descriptor {
        ZGFX_DESCRIPTOR_SINGLE => {
            if segmented.len() < 2 {
                return Err(GfxError::Protocol("truncated ZGFX SINGLE segment".into()));
            }
            let payload_len = segmented.len() - 2;
            if payload_len > MAX_ZGFX_SEGMENT_BYTES {
                return Err(GfxError::Limit(
                    "ZGFX single segment exceeds 65535-byte limit",
                ));
            }
            Ok(())
        }
        ZGFX_DESCRIPTOR_MULTIPART => {
            if segmented.len() < 7 {
                return Err(GfxError::Protocol("truncated ZGFX MULTIPART header".into()));
            }
            let seg_count = usize::from(u16::from_le_bytes([segmented[1], segmented[2]]));
            let uncompressed_size =
                u32::from_le_bytes([segmented[3], segmented[4], segmented[5], segmented[6]])
                    as usize;
            if uncompressed_size > MAX_ZGFX_DECOMPRESSED_BYTES {
                return Err(GfxError::Limit(
                    "ZGFX multipart uncompressed size exceeds 64 MiB limit",
                ));
            }
            let mut pos = 7usize;
            for _ in 0..seg_count {
                let len_end = pos
                    .checked_add(4)
                    .filter(|&e| e <= segmented.len())
                    .ok_or_else(|| {
                        GfxError::Protocol("truncated ZGFX multipart segment size".into())
                    })?;
                let seg_size = u32::from_le_bytes([
                    segmented[pos],
                    segmented[pos + 1],
                    segmented[pos + 2],
                    segmented[pos + 3],
                ]) as usize;
                pos = len_end;
                if seg_size == 0 {
                    return Err(GfxError::Protocol("empty ZGFX multipart segment".into()));
                }
                if seg_size - 1 > MAX_ZGFX_SEGMENT_BYTES {
                    return Err(GfxError::Limit(
                        "ZGFX multipart segment exceeds 65535-byte limit",
                    ));
                }
                pos = pos
                    .checked_add(seg_size)
                    .filter(|&e| e <= segmented.len())
                    .ok_or_else(|| {
                        GfxError::Protocol("truncated ZGFX multipart segment payload".into())
                    })?;
            }
            Ok(())
        }
        other => Err(GfxError::Protocol(format!(
            "invalid ZGFX segmented descriptor 0x{other:02x}"
        ))),
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use ironrdp_graphics::alpha;
    use ironrdp_graphics::clearcodec::ClearCodecEncoder;
    use ironrdp_graphics::zgfx;

    pub fn wrap_zgfx_uncompressed(raw: &[u8]) -> Vec<u8> {
        zgfx::wrap_uncompressed(raw)
    }

    pub fn wrap_zgfx_compressed(raw: &[u8]) -> Vec<u8> {
        let mut comp = zgfx::Compressor::new();
        zgfx::compress_and_wrap_egfx(raw, &mut comp, zgfx::CompressionMode::Always).unwrap()
    }

    pub fn encode_clearcodec_bgra(bgra: &[u8], w: u16, h: u16) -> Vec<u8> {
        let mut enc = ClearCodecEncoder::new();
        enc.encode(bgra, w, h)
    }

    pub fn encode_alpha(alpha_vals: &[u8]) -> Vec<u8> {
        alpha::encode(alpha_vals)
    }
}
