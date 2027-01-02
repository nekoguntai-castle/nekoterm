//! Pure-Rust RDP Graphics Pipeline Extension (`MS-RDPEGFX`) engine.
//!
//! Safety properties:
//! - Strictly bounded surfaces (max 64 surfaces, max 16,777,216 pixels = 64 MiB BGRA).
//! - Strictly bounded bitmap cache (`SMALL_CACHE`: max 4096 slots, max 16 MiB bytes).
//! - Strictly bounded ZGFX decompression (max 65,535 bytes/segment, max 64 MiB total, checked
//!   before calling the decompressor).
//! - Per-frame painted-pixel budget (`8 * output_pixels`).
//! - Nested `StartFrame` or mismatched `EndFrame` rejected as protocol errors.
//! - All `ironrdp-graphics` calls isolated in [`codec`] and wrapped in `catch_unwind`.
//! - Refuses unsupported codecs (CAVIDEO, AVC420/444/444v2, unknown) with
//!   [`GfxError::UnsupportedCodec`].

pub mod cache;
pub mod codec;
pub mod surface;
pub mod wire;

use cache::{BitmapCache, CacheEntry};
use codec::GfxCodecs;
use surface::{GfxRect, SurfaceStore};
use wire::{
    CODEC_ALPHA, CODEC_AVC420, CODEC_AVC444, CODEC_AVC444V2, CODEC_CAPROGRESSIVE, CODEC_CAVIDEO,
    CODEC_CLEARCODEC, CODEC_PLANAR, CODEC_UNCOMPRESSED, PIXEL_FORMAT_ARGB_8888, ServerPdu,
    decode_pdu_stream, encode_cache_import_reply_empty, encode_caps_advertise,
    encode_frame_acknowledge,
};

use crate::remote_desktop::framebuffer::{
    DirtyRect, Framebuffer, MAX_FB_PIXELS, validate_dimensions,
};
use std::fmt;
use std::sync::Mutex;

pub use wire::{GFX_DVC_NAME, MAX_GFX_DVC_MESSAGE};

/// Events produced by [`GfxPipeline::on_message`].
#[derive(Debug, PartialEq, Eq)]
pub enum GfxEvent {
    /// Immediate client-to-server `MS-RDPEGFX` PDU bytes (no ZGFX wrapper) to transmit on the
    /// Graphics DVC.
    Send(Vec<u8>),
    /// The server issued `RDPGFX_RESET_GRAPHICS_PDU`, resizing the output buffer.
    Resized { width: u16, height: u16 },
    /// A logical frame finished (`RDPGFX_END_FRAME_PDU`) and was composited into the framebuffer.
    Frame { id: u32, dirty: DirtyRect },
}

/// Errors returned by [`GfxPipeline::on_message`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GfxError {
    /// The server sent a codec this client does not decode (e.g. AVC420/444/CAVIDEO).
    UnsupportedCodec(u16),
    /// Wire framing or state-machine protocol error.
    Protocol(String),
    /// A resource or work budget was exceeded.
    Limit(&'static str),
}

impl fmt::Display for GfxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GfxError::UnsupportedCodec(id) => {
                write!(f, "unsupported RDPGFX codec 0x{id:04x}")
            }
            GfxError::Protocol(msg) => write!(f, "RDPGFX protocol error: {msg}"),
            GfxError::Limit(msg) => write!(f, "RDPGFX limit exceeded: {msg}"),
        }
    }
}

impl std::error::Error for GfxError {}

#[derive(Debug)]
struct ActiveFrame {
    id: u32,
    painted_pixels: usize,
}

/// Pure-Rust `MS-RDPEGFX` pipeline state machine.
#[derive(Debug)]
pub struct GfxPipeline {
    confirmed_version: Option<u32>,
    confirmed_flags: u32,
    output_width: u16,
    output_height: u16,
    surfaces: SurfaceStore,
    cache: BitmapCache,
    codecs: GfxCodecs,
    active_frame: Option<ActiveFrame>,
    out_of_frame_painted_pixels: usize,
    total_frames_decoded: u32,
}

impl GfxPipeline {
    pub fn new(initial_w: u16, initial_h: u16) -> Self {
        Self {
            confirmed_version: None,
            confirmed_flags: 0,
            output_width: initial_w,
            output_height: initial_h,
            surfaces: SurfaceStore::new(),
            cache: BitmapCache::new(),
            codecs: GfxCodecs::new(),
            active_frame: None,
            out_of_frame_painted_pixels: 0,
            total_frames_decoded: 0,
        }
    }

    /// Encode the initial `RDPGFX_CAPS_ADVERTISE_PDU` sent when the Graphics DVC opens.
    pub fn encode_caps_advertise() -> Vec<u8> {
        encode_caps_advertise()
    }

    /// Encode an `RDPGFX_FRAME_ACKNOWLEDGE_PDU` carrying the current queue depth and total
    /// decoded frame counter.
    pub fn encode_frame_ack(&self, queue_depth: u32, frame_id: u32) -> Vec<u8> {
        encode_frame_acknowledge(queue_depth, frame_id, self.total_frames_decoded)
    }

    pub fn confirmed_version(&self) -> Option<u32> {
        self.confirmed_version
    }

    pub fn confirmed_flags(&self) -> u32 {
        self.confirmed_flags
    }

    pub fn total_frames_decoded(&self) -> u32 {
        self.total_frames_decoded
    }

    /// Update the output dimensions used for the per-frame painted-pixel budget without clearing
    /// existing surfaces, output mappings, or codec contexts (used when desktop dimensions change
    /// via Deactivation-Reactivation without `RDPGFX_RESET_GRAPHICS_PDU`).
    pub fn set_output_dimensions(&mut self, width: u16, height: u16) {
        if validate_dimensions(width, height).is_ok() {
            self.output_width = width;
            self.output_height = height;
        }
    }

    fn per_frame_pixel_budget(&self) -> usize {
        let out_px = usize::from(self.output_width)
            .checked_mul(usize::from(self.output_height))
            .filter(|&p| p > 0)
            .unwrap_or(MAX_FB_PIXELS);
        out_px.saturating_mul(8)
    }

    fn charge_painted_pixels(&mut self, pixels: usize) -> Result<(), GfxError> {
        let budget = self.per_frame_pixel_budget();
        if let Some(frame) = &mut self.active_frame {
            frame.painted_pixels = frame
                .painted_pixels
                .checked_add(pixels)
                .filter(|&n| n <= budget)
                .ok_or(GfxError::Limit("per-frame painted pixel budget exceeded"))?;
        } else {
            self.out_of_frame_painted_pixels = self
                .out_of_frame_painted_pixels
                .checked_add(pixels)
                .filter(|&n| n <= budget)
                .ok_or(GfxError::Limit("painted pixel budget exceeded"))?;
        }
        Ok(())
    }

    /// Process one complete reassembled DVC message (ZGFX `RDP_SEGMENTED_DATA`) from the server.
    pub fn on_message(
        &mut self,
        segmented: &[u8],
        out: &Mutex<Framebuffer>,
    ) -> Result<Vec<GfxEvent>, GfxError> {
        let raw = self.codecs.decompress_segmented(segmented)?;
        let pdus = decode_pdu_stream(&raw)?;
        let mut events = Vec::new();

        for pdu in pdus {
            match pdu {
                ServerPdu::CapsConfirm { version, flags } => {
                    self.confirmed_version = Some(version);
                    self.confirmed_flags = flags;
                }
                ServerPdu::ResetGraphics { width, height, .. } => {
                    let w = u16::try_from(width)
                        .map_err(|_| GfxError::Limit("ResetGraphics width exceeds u16"))?;
                    let h = u16::try_from(height)
                        .map_err(|_| GfxError::Limit("ResetGraphics height exceeds u16"))?;
                    validate_dimensions(w, h)
                        .map_err(|_| GfxError::Limit("ResetGraphics dimensions exceed limit"))?;

                    // Drop all surfaces, output mappings, and Progressive contexts; retain ZGFX
                    // history and bitmap cache per MS-RDPEGFX.
                    self.surfaces.clear();
                    self.codecs.reset_progressive();
                    self.active_frame = None;
                    self.out_of_frame_painted_pixels = 0;
                    self.output_width = w;
                    self.output_height = h;

                    {
                        let mut guard = out
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard
                            .resize(w, h)
                            .map_err(|_| GfxError::Limit("framebuffer resize rejected"))?;
                    }
                    events.push(GfxEvent::Resized {
                        width: w,
                        height: h,
                    });
                }
                ServerPdu::CreateSurface {
                    surface_id,
                    width,
                    height,
                    pixel_format,
                } => {
                    self.surfaces
                        .create(surface_id, width, height, pixel_format)?;
                }
                ServerPdu::DeleteSurface { surface_id } => {
                    self.surfaces.delete(surface_id)?;
                    self.codecs.delete_surface(surface_id);
                }
                ServerPdu::MapSurfaceToOutput {
                    surface_id,
                    origin_x,
                    origin_y,
                } => {
                    self.surfaces
                        .map_to_output(surface_id, origin_x, origin_y)?;
                }
                ServerPdu::DeleteEncodingContext {
                    surface_id,
                    codec_context_id,
                } => {
                    self.codecs.delete_context(surface_id, codec_context_id);
                }
                ServerPdu::StartFrame { frame_id, .. } => {
                    if self.active_frame.is_some() {
                        return Err(GfxError::Protocol(
                            "nested StartFrame before previous EndFrame".into(),
                        ));
                    }
                    self.active_frame = Some(ActiveFrame {
                        id: frame_id,
                        painted_pixels: 0,
                    });
                    self.out_of_frame_painted_pixels = 0;
                    self.codecs.begin_frame();
                }
                ServerPdu::EndFrame { frame_id } => {
                    let Some(frame) = self.active_frame.take() else {
                        return Err(GfxError::Protocol(
                            "EndFrame without matching StartFrame".into(),
                        ));
                    };
                    if frame.id != frame_id {
                        return Err(GfxError::Protocol(format!(
                            "EndFrame id {frame_id} does not match StartFrame id {}",
                            frame.id
                        )));
                    }
                    self.codecs.end_frame();
                    self.total_frames_decoded = self.total_frames_decoded.wrapping_add(1);

                    // Lock output framebuffer ONCE per EndFrame.
                    let dirty = {
                        let mut guard = out
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        self.surfaces
                            .composite_dirty_to_framebuffer(&mut guard)
                            .unwrap_or(DirtyRect {
                                x: 0,
                                y: 0,
                                width: 0,
                                height: 0,
                            })
                    };
                    events.push(GfxEvent::Frame {
                        id: frame_id,
                        dirty,
                    });
                }
                ServerPdu::SolidFill {
                    surface_id,
                    color,
                    rects,
                } => {
                    let (sw, sh) = {
                        let s = self.surfaces.get(surface_id)?;
                        (s.width(), s.height())
                    };
                    let mut validated = Vec::with_capacity(rects.len());
                    let mut total_px = 0usize;
                    for raw in rects {
                        let r = GfxRect::from_exclusive(raw, sw, sh)?;
                        total_px = total_px
                            .checked_add(r.pixel_count())
                            .ok_or(GfxError::Limit("SolidFill pixel count overflow"))?;
                        validated.push(r);
                    }
                    self.charge_painted_pixels(total_px)?;
                    let surf = self.surfaces.get_mut(surface_id)?;
                    for r in validated {
                        surf.solid_fill(r, color)?;
                    }
                }
                ServerPdu::SurfaceToSurface {
                    src_surface_id,
                    dst_surface_id,
                    src_rect,
                    dest_pts,
                } => {
                    let (src_w, src_h) = {
                        let s = self.surfaces.get(src_surface_id)?;
                        (s.width(), s.height())
                    };
                    let checked_src = GfxRect::from_exclusive(src_rect, src_w, src_h)?;
                    let px_total = checked_src
                        .pixel_count()
                        .checked_mul(dest_pts.len())
                        .ok_or(GfxError::Limit("SurfaceToSurface pixel budget overflow"))?;
                    self.charge_painted_pixels(px_total)?;
                    let _ = self.surfaces.surface_to_surface(
                        src_surface_id,
                        dst_surface_id,
                        src_rect,
                        &dest_pts,
                    )?;
                }
                ServerPdu::SurfaceToCache {
                    surface_id,
                    cache_key,
                    cache_slot,
                    src_rect,
                } => {
                    let surf = self.surfaces.get(surface_id)?;
                    let checked = GfxRect::from_exclusive(src_rect, surf.width(), surf.height())?;
                    let pixels = surf.extract_rect(checked)?;
                    self.cache.insert(
                        cache_slot,
                        CacheEntry {
                            key: cache_key,
                            width: checked.width,
                            height: checked.height,
                            pixels,
                        },
                    )?;
                }
                ServerPdu::CacheToSurface {
                    cache_slot,
                    surface_id,
                    dest_pts,
                } => {
                    let (cw, ch, pixels_len) = {
                        let entry = self.cache.get(cache_slot)?;
                        (entry.width, entry.height, entry.pixels.len())
                    };
                    let _ = pixels_len;
                    let (sw, sh) = {
                        let s = self.surfaces.get(surface_id)?;
                        (s.width(), s.height())
                    };
                    let mut dst_rects = Vec::with_capacity(dest_pts.len());
                    let mut total_px = 0usize;
                    for (dx, dy) in dest_pts {
                        let r = GfxRect::from_origin_size(dx, dy, cw, ch, sw, sh)?;
                        total_px = total_px
                            .checked_add(r.pixel_count())
                            .ok_or(GfxError::Limit("CacheToSurface pixel count overflow"))?;
                        dst_rects.push(r);
                    }
                    self.charge_painted_pixels(total_px)?;
                    let entry = self.cache.get(cache_slot)?;
                    let src_pixels = &entry.pixels;
                    let surf = self.surfaces.get_mut(surface_id)?;
                    for r in dst_rects {
                        surf.write_bgra(r, src_pixels, true)?;
                    }
                }
                ServerPdu::EvictCacheEntry { cache_slot } => {
                    self.cache.evict(cache_slot);
                }
                ServerPdu::WireToSurface1 {
                    surface_id,
                    codec_id,
                    pixel_format,
                    dest_rect,
                    bitmap_data,
                } => {
                    self.handle_wire_to_surface_1(
                        surface_id,
                        codec_id,
                        pixel_format,
                        dest_rect,
                        bitmap_data,
                    )?;
                }
                ServerPdu::WireToSurface2 {
                    surface_id,
                    codec_id,
                    codec_context_id,
                    pixel_format,
                    bitmap_data,
                } => {
                    self.handle_wire_to_surface_2(
                        surface_id,
                        codec_id,
                        codec_context_id,
                        pixel_format,
                        bitmap_data,
                    )?;
                }
                ServerPdu::CacheImportOffer => {
                    events.push(GfxEvent::Send(encode_cache_import_reply_empty()));
                }
                ServerPdu::CacheImportReply | ServerPdu::QoeFrameAcknowledge => {}
            }
        }

        Ok(events)
    }

    fn handle_wire_to_surface_1(
        &mut self,
        surface_id: u16,
        codec_id: u16,
        pixel_format: u8,
        dest_rect: wire::RawRect,
        bitmap_data: &[u8],
    ) -> Result<(), GfxError> {
        match codec_id {
            CODEC_UNCOMPRESSED | CODEC_CLEARCODEC | CODEC_CAPROGRESSIVE | CODEC_PLANAR
            | CODEC_ALPHA => {}
            CODEC_CAVIDEO | CODEC_AVC420 | CODEC_AVC444 | CODEC_AVC444V2 => {
                return Err(GfxError::UnsupportedCodec(codec_id));
            }
            _ => {
                return Err(GfxError::UnsupportedCodec(codec_id));
            }
        }

        let (sw, sh) = {
            let s = self.surfaces.get(surface_id)?;
            (s.width(), s.height())
        };
        let rect = GfxRect::from_exclusive(dest_rect, sw, sh)?;

        match codec_id {
            CODEC_UNCOMPRESSED => {
                self.charge_painted_pixels(rect.pixel_count())?;
                let bgra = GfxCodecs::decode_uncompressed(bitmap_data, rect, pixel_format)?;
                let write_alpha = pixel_format == PIXEL_FORMAT_ARGB_8888;
                self.surfaces
                    .get_mut(surface_id)?
                    .write_bgra(rect, &bgra, write_alpha)?;
            }
            CODEC_PLANAR => {
                self.charge_painted_pixels(rect.pixel_count())?;
                let bgra = self
                    .codecs
                    .decode_planar(bitmap_data, rect.width, rect.height)?;
                self.surfaces
                    .get_mut(surface_id)?
                    .write_bgra(rect, &bgra, false)?;
            }
            CODEC_CLEARCODEC => {
                self.charge_painted_pixels(rect.pixel_count())?;
                let bgra = self
                    .codecs
                    .decode_clearcodec(bitmap_data, rect.width, rect.height)?;
                self.surfaces
                    .get_mut(surface_id)?
                    .write_bgra(rect, &bgra, false)?;
            }
            CODEC_ALPHA => {
                self.charge_painted_pixels(rect.pixel_count())?;
                let alpha_plane = GfxCodecs::decode_alpha(bitmap_data, rect.width, rect.height)?;
                self.surfaces
                    .get_mut(surface_id)?
                    .write_alpha_rect(rect, &alpha_plane)?;
            }
            CODEC_CAPROGRESSIVE => {
                let tiles = self.codecs.decode_progressive(
                    surface_id,
                    0,
                    rect.width,
                    rect.height,
                    bitmap_data,
                )?;
                self.blit_progressive_tiles(
                    surface_id,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    &tiles,
                )?;
            }
            other => return Err(GfxError::UnsupportedCodec(other)),
        }
        Ok(())
    }

    fn handle_wire_to_surface_2(
        &mut self,
        surface_id: u16,
        codec_id: u16,
        codec_context_id: u32,
        _pixel_format: u8,
        bitmap_data: &[u8],
    ) -> Result<(), GfxError> {
        if codec_id != CODEC_CAPROGRESSIVE {
            return Err(GfxError::UnsupportedCodec(codec_id));
        }
        let (sw, sh) = {
            let s = self.surfaces.get(surface_id)?;
            (s.width(), s.height())
        };
        let tiles =
            self.codecs
                .decode_progressive(surface_id, codec_context_id, sw, sh, bitmap_data)?;
        self.blit_progressive_tiles(surface_id, 0, 0, sw, sh, &tiles)
    }

    fn blit_progressive_tiles(
        &mut self,
        surface_id: u16,
        origin_x: u16,
        origin_y: u16,
        bounds_w: u16,
        bounds_h: u16,
        tiles: &[ironrdp_graphics::progressive::DecodedTile],
    ) -> Result<(), GfxError> {
        let (sw, sh) = {
            let s = self.surfaces.get(surface_id)?;
            (s.width(), s.height())
        };
        let mut blits = Vec::new();
        let mut total_px = 0usize;

        for (tile_idx, tile) in tiles.iter().enumerate() {
            let tile_x = tile
                .x_idx
                .checked_mul(64)
                .ok_or_else(|| GfxError::Protocol("progressive tile x_idx overflow".into()))?;
            let tile_y = tile
                .y_idx
                .checked_mul(64)
                .ok_or_else(|| GfxError::Protocol("progressive tile y_idx overflow".into()))?;
            for r in &tile.update_rectangles {
                let local = GfxRect::from_exclusive(
                    wire::RawRect {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                    },
                    bounds_w,
                    bounds_h,
                )?;
                let tile_src_x = local.x.checked_sub(tile_x).ok_or_else(|| {
                    GfxError::Protocol("progressive update rect precedes tile x".into())
                })?;
                let tile_src_y = local.y.checked_sub(tile_y).ok_or_else(|| {
                    GfxError::Protocol("progressive update rect precedes tile y".into())
                })?;
                let dst_x = origin_x.checked_add(local.x).ok_or_else(|| {
                    GfxError::Protocol("progressive destination x overflow".into())
                })?;
                let dst_y = origin_y.checked_add(local.y).ok_or_else(|| {
                    GfxError::Protocol("progressive destination y overflow".into())
                })?;
                let dst = GfxRect::from_exclusive(
                    wire::RawRect {
                        left: dst_x,
                        top: dst_y,
                        right: dst_x.checked_add(local.width).ok_or_else(|| {
                            GfxError::Protocol("progressive destination right overflow".into())
                        })?,
                        bottom: dst_y.checked_add(local.height).ok_or_else(|| {
                            GfxError::Protocol("progressive destination bottom overflow".into())
                        })?,
                    },
                    sw,
                    sh,
                )?;
                total_px = total_px
                    .checked_add(dst.pixel_count())
                    .ok_or(GfxError::Limit("progressive pixel count overflow"))?;
                blits.push((tile_idx, tile_src_x, tile_src_y, dst));
            }
        }

        self.charge_painted_pixels(total_px)?;
        let surf = self.surfaces.get_mut(surface_id)?;
        for (tile_idx, tile_src_x, tile_src_y, dst) in blits {
            surf.write_rgba_tile_subrect(dst, tile_src_x, tile_src_y, &tiles[tile_idx].pixels)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec::test_helpers::{
        encode_alpha, encode_clearcodec_bgra, wrap_zgfx_compressed, wrap_zgfx_uncompressed,
    };
    use wire::{
        CAPS_FLAG_AVC_DISABLED, CAPS_FLAG_AVC420_ENABLED, CAPS_FLAG_SMALL_CACHE, CAPVERSION_8,
        CAPVERSION_10, CAPVERSION_81, CAPVERSION_104, CMDID_CACHETOSURFACE, CMDID_CAPSADVERTISE,
        CMDID_CAPSCONFIRM, CMDID_CREATESURFACE, CMDID_DELETESURFACE, CMDID_ENDFRAME,
        CMDID_EVICTCACHEENTRY, CMDID_FRAMEACKNOWLEDGE, CMDID_MAPSURFACETOOUTPUT,
        CMDID_RESETGRAPHICS, CMDID_SOLIDFILL, CMDID_STARTFRAME, CMDID_SURFACETOCACHE,
        CMDID_SURFACETOSURFACE, CMDID_WIRETOSURFACE_1, CMDID_WIRETOSURFACE_2,
        PIXEL_FORMAT_XRGB_8888,
    };

    fn pdu(cmd_id: u16, body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&cmd_id.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    fn pdu_reset_graphics(w: u32, h: u32) -> Vec<u8> {
        let mut body = Vec::with_capacity(332);
        body.extend_from_slice(&w.to_le_bytes());
        body.extend_from_slice(&h.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes()); // monitorCount = 1
        // 20-byte TS_MONITOR_DEF
        body.extend_from_slice(&0i32.to_le_bytes());
        body.extend_from_slice(&0i32.to_le_bytes());
        body.extend_from_slice(&((w as i32) - 1).to_le_bytes());
        body.extend_from_slice(&((h as i32) - 1).to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.resize(332, 0);
        pdu(CMDID_RESETGRAPHICS, &body)
    }

    fn pdu_create_surface(id: u16, w: u16, h: u16, fmt: u8) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&w.to_le_bytes());
        body.extend_from_slice(&h.to_le_bytes());
        body.push(fmt);
        pdu(CMDID_CREATESURFACE, &body)
    }

    fn pdu_map_output(id: u16, ox: u32, oy: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&ox.to_le_bytes());
        body.extend_from_slice(&oy.to_le_bytes());
        pdu(CMDID_MAPSURFACETOOUTPUT, &body)
    }

    fn pdu_start_frame(frame_id: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&frame_id.to_le_bytes());
        pdu(CMDID_STARTFRAME, &body)
    }

    fn pdu_end_frame(frame_id: u32) -> Vec<u8> {
        pdu(CMDID_ENDFRAME, &frame_id.to_le_bytes())
    }

    fn pdu_solid_fill(surface_id: u16, bgra: [u8; 4], rects: &[(u16, u16, u16, u16)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&surface_id.to_le_bytes());
        body.extend_from_slice(&bgra);
        body.extend_from_slice(&(rects.len() as u16).to_le_bytes());
        for &(l, t, r, b) in rects {
            body.extend_from_slice(&l.to_le_bytes());
            body.extend_from_slice(&t.to_le_bytes());
            body.extend_from_slice(&r.to_le_bytes());
            body.extend_from_slice(&b.to_le_bytes());
        }
        pdu(CMDID_SOLIDFILL, &body)
    }

    fn pdu_wire1(
        surface_id: u16,
        codec_id: u16,
        pixel_format: u8,
        rect: (u16, u16, u16, u16),
        data: &[u8],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&surface_id.to_le_bytes());
        body.extend_from_slice(&codec_id.to_le_bytes());
        body.push(pixel_format);
        body.extend_from_slice(&rect.0.to_le_bytes());
        body.extend_from_slice(&rect.1.to_le_bytes());
        body.extend_from_slice(&rect.2.to_le_bytes());
        body.extend_from_slice(&rect.3.to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        pdu(CMDID_WIRETOSURFACE_1, &body)
    }

    fn pdu_wire2(
        surface_id: u16,
        codec_id: u16,
        ctx_id: u32,
        pixel_format: u8,
        data: &[u8],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&surface_id.to_le_bytes());
        body.extend_from_slice(&codec_id.to_le_bytes());
        body.extend_from_slice(&ctx_id.to_le_bytes());
        body.push(pixel_format);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        pdu(CMDID_WIRETOSURFACE_2, &body)
    }

    /// Build a minimal valid MS-RDPEGFX §2.2.4.2 RemoteFX Progressive single-tile stream for a
    /// solid 64x64 color `(r, g, b)` using `ironrdp_graphics::progressive::encode_first_pass`.
    fn build_progressive_solid_64x64(r: u8, g: u8, b: u8) -> Vec<u8> {
        use ironrdp_graphics::progressive::{
            COEFFICIENTS_PER_COMPONENT, encode_first_pass, rgba_to_ycbcr,
        };
        let rgba: Vec<u8> = (0..64 * 64).flat_map(|_| [r, g, b, 0xFF]).collect();
        let mut y = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut cb = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut cr = [0i16; COEFFICIENTS_PER_COMPONENT];
        rgba_to_ycbcr(&rgba, &mut y, &mut cb, &mut cr);

        // Construct lossless ComponentCodecQuant via ironrdp_graphics::progressive::progressive_quantize
        // Actually we can construct the raw wire block directly using RLGR1!
        // Let's encode with LOSSLESS (all quant nibbles = 6, bit_pos = 0).
        // Since we don't depend directly on ironrdp-pdu, encode using DWT + RLGR1 directly!
        let mut dwt_tmp = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut encode_comp = |comp: &mut [i16; COEFFICIENTS_PER_COMPONENT]| -> Vec<u8> {
            ironrdp_graphics::dwt::encode(comp, &mut dwt_tmp);
            // Lossless quantization (all band factors = 6 => shift by 0).
            // LL3 delta encoding on last 64 elements (offset 4032..4096).
            ironrdp_graphics::subband_reconstruction::encode(&mut comp[4032..]);
            // Encode with RLGR1 (0x01) — use ironrdp_graphics's own rlgr encoder? No direct
            // EntropyAlgorithm import without ironrdp-pdu; instead use encode_first_pass?
            // Wait: encode_first_pass takes &ComponentCodecQuant which is from ironrdp-pdu.
            // Let's check: we can encode LL3 = constant + all other bands = 0 cleanly in raw RLGR1!
            let _ = encode_first_pass;
            // For a solid tile, DWT produces non-zero ONLY in LL3[0..64], and delta encoding makes
            // LL3[0] = dc and LL3[1..64] = 0!
            let dc = comp[4032];
            encode_rlgr1_single_dc(dc)
        };
        let y_bytes = encode_comp(&mut y);
        let cb_bytes = encode_comp(&mut cb);
        let cr_bytes = encode_comp(&mut cr);

        let mut stream = Vec::new();
        // 1. WBT_SYNC (0xCCC0), len = 12, magic = 0xCACC_ACCA, version = 0x0100
        stream.extend_from_slice(&0xCCC0u16.to_le_bytes());
        stream.extend_from_slice(&12u32.to_le_bytes());
        stream.extend_from_slice(&0xCACC_ACCAu32.to_le_bytes());
        stream.extend_from_slice(&0x0100u16.to_le_bytes());

        // 2. WBT_CONTEXT (0xCCC3), len = 10, ctxId = 0, tileSize = 64, flags = 0
        stream.extend_from_slice(&0xCCC3u16.to_le_bytes());
        stream.extend_from_slice(&10u32.to_le_bytes());
        stream.push(0);
        stream.extend_from_slice(&0x0040u16.to_le_bytes());
        stream.push(0);

        // 3. WBT_FRAME_BEGIN (0xCCC1), len = 12, frameIndex = 0, regionCount = 1
        stream.extend_from_slice(&0xCCC1u16.to_le_bytes());
        stream.extend_from_slice(&12u32.to_le_bytes());
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&1u16.to_le_bytes());

        // 4. WBT_TILE_SIMPLE (0xCCC5)
        let tile_len = (6
            + 1
            + 1
            + 1
            + 2
            + 2
            + 1
            + 2
            + 2
            + 2
            + 2
            + y_bytes.len()
            + cb_bytes.len()
            + cr_bytes.len()) as u32;
        let mut tile = Vec::with_capacity(tile_len as usize);
        tile.extend_from_slice(&0xCCC5u16.to_le_bytes());
        tile.extend_from_slice(&tile_len.to_le_bytes());
        tile.push(0); // quantIdxY
        tile.push(0); // quantIdxCb
        tile.push(0); // quantIdxCr
        tile.extend_from_slice(&0u16.to_le_bytes()); // xIdx
        tile.extend_from_slice(&0u16.to_le_bytes()); // yIdx
        tile.push(0); // flags
        tile.extend_from_slice(&(y_bytes.len() as u16).to_le_bytes());
        tile.extend_from_slice(&(cb_bytes.len() as u16).to_le_bytes());
        tile.extend_from_slice(&(cr_bytes.len() as u16).to_le_bytes());
        tile.extend_from_slice(&0u16.to_le_bytes()); // tailLen
        tile.extend_from_slice(&y_bytes);
        tile.extend_from_slice(&cb_bytes);
        tile.extend_from_slice(&cr_bytes);

        // 5. WBT_REGION (0xCCC4)
        // Header (6) + tileSize(1) + numRects(2) + numQuant(1) + numProgQuant(1) + flags(1) + numTiles(2) + tileDataSize(4)
        // + 1 rect (8 bytes) + 1 quant (5 bytes: lossless all-6s = 0x66 repeated 5 times) + tile
        let region_len = (18 + 8 + 5 + tile.len()) as u32;
        stream.extend_from_slice(&0xCCC4u16.to_le_bytes());
        stream.extend_from_slice(&region_len.to_le_bytes());
        stream.push(0x40); // tileSize
        stream.extend_from_slice(&1u16.to_le_bytes()); // numRects
        stream.push(1); // numQuant
        stream.push(0); // numProgQuant
        stream.push(0); // flags (Original DWT)
        stream.extend_from_slice(&1u16.to_le_bytes()); // numTiles
        stream.extend_from_slice(&(tile.len() as u32).to_le_bytes()); // tileDataSize
        // RFX_RECT (0, 0, 64, 64)
        stream.extend_from_slice(&0u16.to_le_bytes());
        stream.extend_from_slice(&0u16.to_le_bytes());
        stream.extend_from_slice(&64u16.to_le_bytes());
        stream.extend_from_slice(&64u16.to_le_bytes());
        // ComponentCodecQuant LOSSLESS: all 10 4-bit nibbles = 6 -> [0x66; 5]
        stream.extend_from_slice(&[0x66u8; 5]);
        stream.extend_from_slice(&tile);

        // 6. WBT_FRAME_END (0xCCC2), len = 6
        stream.extend_from_slice(&0xCCC2u16.to_le_bytes());
        stream.extend_from_slice(&6u32.to_le_bytes());

        stream
    }

    /// Minimal MSB-first RLGR1 encoder for a 4096-element slice that is all zeros except a single
    /// coefficient `dc` at index 4032 (exact for solid-color 64x64 tiles after DWT + LL3 delta).
    fn encode_rlgr1_single_dc(dc: i16) -> Vec<u8> {
        // RLGR1 initial state: k=1, kp=8, kr=1, krp=8.
        // In RL mode (k > 0):
        //   zero run of 2^k zeros -> '0', kp += 4 (UP_GR=4), k = kp >> 3
        //   partial zero run `rem` (< 2^k) followed by non-zero `val`:
        //     '1', k bits of `rem`, sign bit (val < 0), then Golomb-Rice(|val|-1, kr)
        // After writing index 4032, remaining 63 zeros are trailing zeros (RLGR decoder fills rest with 0).
        struct BitWriter {
            bytes: Vec<u8>,
            cur: u8,
            used: u8,
        }
        impl BitWriter {
            fn push_bit(&mut self, b: u8) {
                self.cur = (self.cur << 1) | (b & 1);
                self.used += 1;
                if self.used == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.used = 0;
                }
            }
            fn push_bits(&mut self, val: u32, count: u32) {
                for shift in (0..count).rev() {
                    self.push_bit(((val >> shift) & 1) as u8);
                }
            }
            fn finish(mut self) -> Vec<u8> {
                if self.used > 0 {
                    self.cur <<= 8 - self.used;
                    self.bytes.push(self.cur);
                }
                self.bytes
            }
        }

        let mut bw = BitWriter {
            bytes: Vec::new(),
            cur: 0,
            used: 0,
        };
        let mut zeros = 4032u32;
        let mut kp: u32 = 8;
        let mut k: u32 = 1;
        let kr: u32 = 1;

        while zeros >= (1u32 << k) {
            bw.push_bit(0);
            zeros -= 1u32 << k;
            kp = (kp + 4).min(80);
            k = kp >> 3;
        }
        if dc != 0 {
            bw.push_bit(1);
            bw.push_bits(zeros, k);
            let neg = dc < 0;
            bw.push_bit(u8::from(neg));
            let mag = i32::from(dc).unsigned_abs() - 1;
            let q = mag >> kr;
            let r = mag & ((1 << kr) - 1);
            for _ in 0..q {
                bw.push_bit(1);
            }
            bw.push_bit(0);
            bw.push_bits(r, kr);
        }
        bw.finish()
    }

    #[test]
    fn caps_advertise_offers_v8_v81_v10_v104_with_small_cache_and_no_avc() {
        let adv = GfxPipeline::encode_caps_advertise();
        assert_eq!(u16::from_le_bytes([adv[0], adv[1]]), CMDID_CAPSADVERTISE);
        assert_eq!(
            u32::from_le_bytes([adv[4], adv[5], adv[6], adv[7]]) as usize,
            adv.len()
        );
        let count = u16::from_le_bytes([adv[8], adv[9]]);
        assert_eq!(count, 4);

        let mut caps = Vec::new();
        for i in 0..4 {
            let off = 10 + i * 12;
            let ver = u32::from_le_bytes(adv[off..off + 4].try_into().unwrap());
            let len = u32::from_le_bytes(adv[off + 4..off + 8].try_into().unwrap());
            let flags = u32::from_le_bytes(adv[off + 8..off + 12].try_into().unwrap());
            assert_eq!(len, 4);
            caps.push((ver, flags));
        }

        assert_eq!(
            caps,
            vec![
                (CAPVERSION_8, CAPS_FLAG_SMALL_CACHE),
                (CAPVERSION_81, CAPS_FLAG_SMALL_CACHE),
                (
                    CAPVERSION_10,
                    CAPS_FLAG_SMALL_CACHE | CAPS_FLAG_AVC_DISABLED
                ),
                (
                    CAPVERSION_104,
                    CAPS_FLAG_SMALL_CACHE | CAPS_FLAG_AVC_DISABLED
                ),
            ]
        );
        // Never advertise AVC420_ENABLED on any capset.
        for &(_, flags) in &caps {
            assert_eq!(flags & CAPS_FLAG_AVC420_ENABLED, 0);
        }
    }

    #[test]
    fn frame_acknowledge_round_trip_and_suspend_clamp() {
        let mut p = GfxPipeline::new(64, 64);
        let ack = p.encode_frame_ack(4096, 7);
        assert_eq!(u16::from_le_bytes([ack[0], ack[1]]), CMDID_FRAMEACKNOWLEDGE);
        assert_eq!(u32::from_le_bytes([ack[4], ack[5], ack[6], ack[7]]), 20);
        assert_eq!(u32::from_le_bytes([ack[8], ack[9], ack[10], ack[11]]), 4096);
        assert_eq!(u32::from_le_bytes([ack[12], ack[13], ack[14], ack[15]]), 7);
        assert_eq!(u32::from_le_bytes([ack[16], ack[17], ack[18], ack[19]]), 0);

        // u32::MAX must be clamped so we never accidentally send SUSPEND_FRAME_ACKNOWLEDGEMENT.
        let ack_max = p.encode_frame_ack(u32::MAX, 8);
        assert_eq!(
            u32::from_le_bytes([ack_max[8], ack_max[9], ack_max[10], ack_max[11]]),
            0xFFFF_FFFE
        );
        p.total_frames_decoded = 12;
        let ack2 = p.encode_frame_ack(0, 9);
        assert_eq!(
            u32::from_le_bytes([ack2[16], ack2[17], ack2[18], ack2[19]]),
            12
        );
    }

    #[test]
    fn zgfx_single_multipart_and_64mib_bomb_rejection() {
        let fb = Mutex::new(Framebuffer::new(64, 64).unwrap());
        let mut pipe = GfxPipeline::new(64, 64);

        // 1. Compressed ZGFX single segment carrying CapsConfirm
        let mut caps_body = Vec::new();
        caps_body.extend_from_slice(&CAPVERSION_104.to_le_bytes());
        caps_body.extend_from_slice(&4u32.to_le_bytes());
        caps_body
            .extend_from_slice(&(CAPS_FLAG_SMALL_CACHE | CAPS_FLAG_AVC_DISABLED).to_le_bytes());
        let raw = pdu(CMDID_CAPSCONFIRM, &caps_body);
        let compressed = wrap_zgfx_compressed(&raw);
        let evs = pipe.on_message(&compressed, &fb).unwrap();
        assert!(evs.is_empty());
        assert_eq!(pipe.confirmed_version(), Some(CAPVERSION_104));

        // 2. Multipart ZGFX carrying ResetGraphics + CreateSurface + MapSurfaceToOutput
        let mut msg = Vec::new();
        msg.extend_from_slice(&pdu_reset_graphics(80, 60));
        msg.extend_from_slice(&pdu_create_surface(1, 80, 60, PIXEL_FORMAT_XRGB_8888));
        msg.extend_from_slice(&pdu_map_output(1, 0, 0));
        let half = msg.len() / 2;
        let mut mp = Vec::new();
        mp.push(0xE1); // MULTIPART
        mp.extend_from_slice(&2u16.to_le_bytes());
        mp.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        for part in [&msg[..half], &msg[half..]] {
            mp.extend_from_slice(&((1 + part.len()) as u32).to_le_bytes());
            mp.push(0x04); // RDP8 uncompressed
            mp.extend_from_slice(part);
        }
        let evs = pipe.on_message(&mp, &fb).unwrap();
        assert_eq!(
            evs,
            vec![GfxEvent::Resized {
                width: 80,
                height: 60
            }]
        );
        let dims = {
            let g = fb.lock().unwrap();
            (g.width(), g.height())
        };
        assert_eq!(dims, (80, 60));

        // 3. ZGFX bomb declaring > 64 MiB uncompressed size must be rejected BEFORE decoding.
        let mut bomb = vec![0xE1u8];
        bomb.extend_from_slice(&1u16.to_le_bytes());
        bomb.extend_from_slice(&(64 * 1024 * 1024u32 + 1).to_le_bytes());
        bomb.extend_from_slice(&2u32.to_le_bytes());
        bomb.push(0x04);
        bomb.push(0x00);
        assert!(matches!(
            pipe.on_message(&bomb, &fb),
            Err(GfxError::Limit(_))
        ));

        // 4. Single segment > 65,535 bytes must be rejected as Limit.
        let mut oversized_single = vec![0xE0, 0x04];
        oversized_single.resize(2 + 65_536, 0);
        assert!(matches!(
            pipe.on_message(&oversized_single, &fb),
            Err(GfxError::Limit(_))
        ));
    }

    #[test]
    fn decodes_uncompressed_planar_clearcodec_progressive_and_alpha_into_bgra() {
        let fb = Mutex::new(Framebuffer::new(64, 64).unwrap());
        let mut pipe = GfxPipeline::new(64, 64);

        let mut setup = Vec::new();
        setup.extend_from_slice(&pdu_create_surface(1, 64, 64, PIXEL_FORMAT_ARGB_8888));
        setup.extend_from_slice(&pdu_map_output(1, 0, 0));
        pipe.on_message(&wrap_zgfx_uncompressed(&setup), &fb)
            .unwrap();

        // 1. Uncompressed (0x0000): 2x1 at (0,0) -> blue (B=0xFF,G=0,R=0) and green (B=0,G=0xFF,R=0)
        let uncomp = [0xFFu8, 0x00, 0x00, 0xAA, 0x00, 0xFF, 0x00, 0xBB];
        let mut f1 = Vec::new();
        f1.extend_from_slice(&pdu_start_frame(1));
        f1.extend_from_slice(&pdu_wire1(
            1,
            CODEC_UNCOMPRESSED,
            PIXEL_FORMAT_ARGB_8888,
            (0, 0, 2, 1),
            &uncomp,
        ));
        f1.extend_from_slice(&pdu_end_frame(1));
        let evs = pipe.on_message(&wrap_zgfx_uncompressed(&f1), &fb).unwrap();
        assert_eq!(
            evs,
            vec![GfxEvent::Frame {
                id: 1,
                dirty: DirtyRect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64
                }
            }]
        );
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(0, 0),
            Some([0xFF, 0x00, 0x00, 0xFF])
        );
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(1, 0),
            Some([0x00, 0xFF, 0x00, 0xFF])
        );

        // 2. Planar (0x000A): 2x2 solid red (R=0xEE, G=0x22, B=0x11)
        let mut planar_enc = ironrdp_graphics::rdp6::BitmapStreamEncoder::new(2, 2);
        let src_rgb: Vec<u8> = (0..4).flat_map(|_| [0xEEu8, 0x22, 0x11]).collect();
        let mut planar_buf = vec![0u8; 256];
        let planar_len = planar_enc
            .encode_bitmap::<ironrdp_graphics::rdp6::RgbChannels>(&src_rgb, &mut planar_buf, true)
            .unwrap();
        planar_buf.truncate(planar_len);
        let mut f2 = Vec::new();
        f2.extend_from_slice(&pdu_start_frame(2));
        f2.extend_from_slice(&pdu_wire1(
            1,
            CODEC_PLANAR,
            PIXEL_FORMAT_XRGB_8888,
            (4, 4, 6, 6),
            &planar_buf,
        ));
        f2.extend_from_slice(&pdu_end_frame(2));
        pipe.on_message(&wrap_zgfx_uncompressed(&f2), &fb).unwrap();
        // Verify RGBA -> BGRA swap happened properly: [B=0x11, G=0x22, R=0xEE, A=0xFF]
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(4, 4),
            Some([0x11, 0x22, 0xEE, 0xFF])
        );

        // 3. ClearCodec (0x0008): 4x4 solid orange in BGRA [B=0x10, G=0x80, R=0xF0, A=0xFF]
        let cc_bgra: Vec<u8> = (0..16).flat_map(|_| [0x10u8, 0x80, 0xF0, 0xFF]).collect();
        let cc_wire = encode_clearcodec_bgra(&cc_bgra, 4, 4);
        let mut f3 = Vec::new();
        f3.extend_from_slice(&pdu_start_frame(3));
        f3.extend_from_slice(&pdu_wire1(
            1,
            CODEC_CLEARCODEC,
            PIXEL_FORMAT_XRGB_8888,
            (10, 10, 14, 14),
            &cc_wire,
        ));
        f3.extend_from_slice(&pdu_end_frame(3));
        pipe.on_message(&wrap_zgfx_uncompressed(&f3), &fb).unwrap();
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(12, 12),
            Some([0x10, 0x80, 0xF0, 0xFF])
        );

        // 4. Alpha (0x000C): update alpha on (10,10..14,14) on surface 1 without changing RGB.
        let alpha_wire = encode_alpha(&[0x42u8; 16]);
        let mut f4 = Vec::new();
        f4.extend_from_slice(&pdu_start_frame(4));
        f4.extend_from_slice(&pdu_wire1(
            1,
            CODEC_ALPHA,
            PIXEL_FORMAT_ARGB_8888,
            (10, 10, 14, 14),
            &alpha_wire,
        ));
        f4.extend_from_slice(&pdu_end_frame(4));
        pipe.on_message(&wrap_zgfx_uncompressed(&f4), &fb).unwrap();
        assert_eq!(
            pipe.surfaces.get(1).unwrap().pixel_bgra(12, 12),
            Some([0x10, 0x80, 0xF0, 0x42])
        );

        // 5. RemoteFX Progressive (0x0009) via WireToSurface2: solid blue (R=0, G=40, B=220)
        let prog_wire = build_progressive_solid_64x64(0, 40, 220);
        let mut f5 = Vec::new();
        f5.extend_from_slice(&pdu_start_frame(5));
        f5.extend_from_slice(&pdu_wire2(
            1,
            CODEC_CAPROGRESSIVE,
            1,
            PIXEL_FORMAT_XRGB_8888,
            &prog_wire,
        ));
        f5.extend_from_slice(&pdu_end_frame(5));
        pipe.on_message(&wrap_zgfx_uncompressed(&f5), &fb).unwrap();
        let px = fb.lock().unwrap().pixel_bgra(32, 32).unwrap();
        // Allow ±4 YCbCr rounding tolerance; B must be dominant (~220), R near 0!
        assert!(
            px[0] > 210 && (i16::from(px[1]) - 40).abs() <= 4 && px[2] < 10 && px[3] == 0xFF,
            "unexpected progressive BGRA pixel: {px:?}"
        );
    }

    #[test]
    fn solid_fill_overlap_safe_surface_to_surface_and_cache_ops() {
        let fb = Mutex::new(Framebuffer::new(16, 16).unwrap());
        let mut pipe = GfxPipeline::new(16, 16);

        let mut frame = Vec::new();
        frame.extend_from_slice(&pdu_create_surface(1, 16, 16, PIXEL_FORMAT_XRGB_8888));
        frame.extend_from_slice(&pdu_map_output(1, 0, 0));
        frame.extend_from_slice(&pdu_start_frame(1));
        // SolidFill (0,0..4,4) red and (0,0..2,2) green
        frame.extend_from_slice(&pdu_solid_fill(1, [0, 0, 255, 255], &[(0, 0, 4, 4)]));
        frame.extend_from_slice(&pdu_solid_fill(1, [0, 255, 0, 255], &[(0, 0, 2, 2)]));
        // Overlapping SurfaceToSurface: copy (0,0..4,4) -> (1,1) on same surface
        let mut s2s = Vec::new();
        s2s.extend_from_slice(&1u16.to_le_bytes());
        s2s.extend_from_slice(&1u16.to_le_bytes());
        for v in [0u16, 0, 4, 4] {
            s2s.extend_from_slice(&v.to_le_bytes());
        }
        s2s.extend_from_slice(&1u16.to_le_bytes()); // destPtsCount
        s2s.extend_from_slice(&1i16.to_le_bytes());
        s2s.extend_from_slice(&1i16.to_le_bytes());
        frame.extend_from_slice(&pdu(CMDID_SURFACETOSURFACE, &s2s));

        // SurfaceToCache: store (1,1..3,3) (green) into slot 1
        let mut s2c = Vec::new();
        s2c.extend_from_slice(&1u16.to_le_bytes());
        s2c.extend_from_slice(&0x1234_5678u64.to_le_bytes());
        s2c.extend_from_slice(&1u16.to_le_bytes());
        for v in [1u16, 1, 3, 3] {
            s2c.extend_from_slice(&v.to_le_bytes());
        }
        frame.extend_from_slice(&pdu(CMDID_SURFACETOCACHE, &s2c));

        // CacheToSurface: blit slot 1 to (10, 10)
        let mut c2s = Vec::new();
        c2s.extend_from_slice(&1u16.to_le_bytes());
        c2s.extend_from_slice(&1u16.to_le_bytes());
        c2s.extend_from_slice(&1u16.to_le_bytes());
        c2s.extend_from_slice(&10i16.to_le_bytes());
        c2s.extend_from_slice(&10i16.to_le_bytes());
        frame.extend_from_slice(&pdu(CMDID_CACHETOSURFACE, &c2s));

        frame.extend_from_slice(&pdu_end_frame(1));
        pipe.on_message(&wrap_zgfx_uncompressed(&frame), &fb)
            .unwrap();

        let g = fb.lock().unwrap();
        assert_eq!(g.pixel_bgra(1, 1), Some([0, 255, 0, 255]));
        assert_eq!(g.pixel_bgra(2, 2), Some([0, 255, 0, 255]));
        assert_eq!(g.pixel_bgra(4, 4), Some([0, 0, 255, 255]));
        assert_eq!(g.pixel_bgra(10, 10), Some([0, 255, 0, 255]));
        assert_eq!(g.pixel_bgra(11, 11), Some([0, 255, 0, 255]));
        drop(g);

        // Evict slot 1 -> subsequent CacheToSurface fails cleanly.
        let evict = pdu(CMDID_EVICTCACHEENTRY, &1u16.to_le_bytes());
        pipe.on_message(&wrap_zgfx_uncompressed(&evict), &fb)
            .unwrap();
        assert_eq!(pipe.cache.total_bytes(), 0);
        assert!(matches!(
            pipe.on_message(
                &wrap_zgfx_uncompressed(&pdu(CMDID_CACHETOSURFACE, &c2s)),
                &fb
            ),
            Err(GfxError::Protocol(_))
        ));
    }

    #[test]
    fn enforces_surface_cache_frame_budget_nested_frame_and_unsupported_codec_limits() {
        let fb = Mutex::new(Framebuffer::new(16, 16).unwrap());
        let mut pipe = GfxPipeline::new(16, 16);

        // 1. 64-surface cap
        for id in 0..64u16 {
            pipe.on_message(
                &wrap_zgfx_uncompressed(&pdu_create_surface(id, 4, 4, PIXEL_FORMAT_XRGB_8888)),
                &fb,
            )
            .unwrap();
        }
        assert!(matches!(
            pipe.on_message(
                &wrap_zgfx_uncompressed(&pdu_create_surface(64, 4, 4, PIXEL_FORMAT_XRGB_8888)),
                &fb
            ),
            Err(GfxError::Limit(_))
        ));

        // 2. Delete all, then enforce 16,777,216 pixel cap (4 * 2048x2048 = 16,777,216; 5th fails)
        for id in 0..64u16 {
            pipe.on_message(
                &wrap_zgfx_uncompressed(&pdu(CMDID_DELETESURFACE, &id.to_le_bytes())),
                &fb,
            )
            .unwrap();
        }
        for id in 0..4u16 {
            pipe.on_message(
                &wrap_zgfx_uncompressed(&pdu_create_surface(
                    id,
                    2048,
                    2048,
                    PIXEL_FORMAT_XRGB_8888,
                )),
                &fb,
            )
            .unwrap();
        }
        assert!(matches!(
            pipe.on_message(
                &wrap_zgfx_uncompressed(&pdu_create_surface(4, 1, 1, PIXEL_FORMAT_XRGB_8888)),
                &fb
            ),
            Err(GfxError::Limit(_))
        ));

        // 3. Nested StartFrame is a Protocol error
        let nested = [pdu_start_frame(1), pdu_start_frame(2)].concat();
        assert!(matches!(
            pipe.on_message(&wrap_zgfx_uncompressed(&nested), &fb),
            Err(GfxError::Protocol(_))
        ));

        // 4. Per-frame painted-pixel budget (8 * 16 * 16 = 2048 px)
        let mut pipe2 = GfxPipeline::new(16, 16);
        pipe2
            .on_message(
                &wrap_zgfx_uncompressed(&pdu_create_surface(1, 16, 16, PIXEL_FORMAT_XRGB_8888)),
                &fb,
            )
            .unwrap();
        let mut over_budget = Vec::new();
        over_budget.extend_from_slice(&pdu_start_frame(1));
        // 9 full fills of 16x16 = 2304 px > 2048 px
        let rects = vec![(0, 0, 16, 16); 9];
        over_budget.extend_from_slice(&pdu_solid_fill(1, [1, 2, 3, 255], &rects));
        assert!(matches!(
            pipe2.on_message(&wrap_zgfx_uncompressed(&over_budget), &fb),
            Err(GfxError::Limit(_))
        ));

        // 5. Unsupported codecs (AVC420, CAVIDEO, AVC444) return UnsupportedCodec(id)
        for bad_codec in [CODEC_AVC420, CODEC_CAVIDEO, CODEC_AVC444, CODEC_AVC444V2] {
            let mut pipe3 = GfxPipeline::new(16, 16);
            pipe3
                .on_message(
                    &wrap_zgfx_uncompressed(&pdu_create_surface(1, 16, 16, PIXEL_FORMAT_XRGB_8888)),
                    &fb,
                )
                .unwrap();
            let p = pdu_wire1(1, bad_codec, PIXEL_FORMAT_XRGB_8888, (0, 0, 4, 4), &[0; 8]);
            assert_eq!(
                pipe3.on_message(&wrap_zgfx_uncompressed(&p), &fb),
                Err(GfxError::UnsupportedCodec(bad_codec))
            );
        }

        // 6. BitmapCache 16 MiB and 4096-slot limits
        let mut cache = BitmapCache::new();
        for slot in 1..=4096u16 {
            cache
                .insert(
                    slot,
                    CacheEntry {
                        key: u64::from(slot),
                        width: 1,
                        height: 1,
                        pixels: vec![0u8; 4],
                    },
                )
                .unwrap();
        }
        assert!(matches!(
            cache.insert(
                0,
                CacheEntry {
                    key: 9999,
                    width: 1,
                    height: 1,
                    pixels: vec![0u8; 4],
                }
            ),
            Err(GfxError::Limit(_))
        ));
        let mut cache2 = BitmapCache::new();
        cache2
            .insert(
                1,
                CacheEntry {
                    key: 1,
                    width: 2048,
                    height: 2048,
                    pixels: vec![0u8; 16 * 1024 * 1024],
                },
            )
            .unwrap();
        assert!(matches!(
            cache2.insert(
                2,
                CacheEntry {
                    key: 2,
                    width: 1,
                    height: 1,
                    pixels: vec![0u8; 4],
                }
            ),
            Err(GfxError::Limit(_))
        ));
    }

    #[test]
    fn set_output_dimensions_updates_pixel_budget_without_clearing_surfaces() {
        let fb = Mutex::new(Framebuffer::new(64, 64).unwrap());
        let mut pipe = GfxPipeline::new(16, 16);
        assert_eq!(pipe.per_frame_pixel_budget(), 16 * 16 * 8);

        let mut setup = Vec::new();
        setup.extend_from_slice(&pdu_create_surface(1, 64, 64, PIXEL_FORMAT_XRGB_8888));
        setup.extend_from_slice(&pdu_map_output(1, 0, 0));
        pipe.on_message(&wrap_zgfx_uncompressed(&setup), &fb)
            .unwrap();

        // Update output dimensions (as on Deactivate-Reactivate without ResetGraphics).
        pipe.set_output_dimensions(64, 64);
        assert_eq!(pipe.per_frame_pixel_budget(), 64 * 64 * 8);

        // Surface 1 must still exist and accept a frame exceeding the old 16x16*8 (=2048 px) budget.
        assert!(pipe.surfaces.get(1).is_ok());
        let mut frame = Vec::new();
        frame.extend_from_slice(&pdu_start_frame(1));
        frame.extend_from_slice(&pdu_solid_fill(
            1,
            [0x12, 0x34, 0x56, 0xFF],
            &[(0, 0, 64, 64)],
        ));
        frame.extend_from_slice(&pdu_end_frame(1));
        pipe.on_message(&wrap_zgfx_uncompressed(&frame), &fb)
            .unwrap();
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(32, 32),
            Some([0x12, 0x34, 0x56, 0xFF])
        );
    }
}
