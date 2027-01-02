//! Checked rectangles and bounded offscreen surface storage for `MS-RDPEGFX`.
//!
//! Safety properties:
//! - Every coordinate and copy passes through [`GfxRect`] with checked bounds arithmetic; there is
//!   no raw unchecked indexing.
//! - At most [`MAX_SURFACES`] (64) surfaces and [`MAX_TOTAL_SURFACE_PIXELS`] (16,777,216 pixels =
//!   64 MiB BGRA) exist simultaneously.
//! - Same-surface copies use overlap-safe row ordering and `copy_within`.

use super::GfxError;
use super::wire::{PIXEL_FORMAT_ARGB_8888, PIXEL_FORMAT_XRGB_8888, RawRect};
use crate::remote_desktop::framebuffer::{DirtyRect, Framebuffer, MAX_FB_HEIGHT, MAX_FB_WIDTH};
use std::collections::HashMap;

/// Maximum number of offscreen surfaces allocated at once.
pub const MAX_SURFACES: usize = 64;
/// Maximum total pixels across all offscreen surfaces (16,777,216 px = 64 MiB BGRA).
pub const MAX_TOTAL_SURFACE_PIXELS: usize = 16_777_216;

/// A validated, non-empty rectangle guaranteed to fit within its target surface bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GfxRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl GfxRect {
    /// Validate an exclusive `(left, top, right, bottom)` rectangle against `(bounds_w, bounds_h)`.
    pub fn from_exclusive(r: RawRect, bounds_w: u16, bounds_h: u16) -> Result<Self, GfxError> {
        if r.left >= r.right || r.top >= r.bottom || r.right > bounds_w || r.bottom > bounds_h {
            return Err(GfxError::Protocol(format!(
                "RDPGFX rectangle ({},{}..{},{}) out of bounds ({}x{})",
                r.left, r.top, r.right, r.bottom, bounds_w, bounds_h
            )));
        }
        Ok(Self {
            x: r.left,
            y: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
        })
    }

    /// Validate a signed origin `(x, y)` and `(width, height)` against `(bounds_w, bounds_h)`.
    pub fn from_origin_size(
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        bounds_w: u16,
        bounds_h: u16,
    ) -> Result<Self, GfxError> {
        if x < 0 || y < 0 || width == 0 || height == 0 {
            return Err(GfxError::Protocol(format!(
                "invalid RDPGFX destination ({x},{y} {width}x{height})"
            )));
        }
        let ux = x as u16;
        let uy = y as u16;
        let right = ux
            .checked_add(width)
            .filter(|&r| r <= bounds_w)
            .ok_or_else(|| {
                GfxError::Protocol(format!(
                    "RDPGFX rectangle ({ux},{uy} {width}x{height}) exceeds width {bounds_w}"
                ))
            })?;
        let bottom = uy
            .checked_add(height)
            .filter(|&b| b <= bounds_h)
            .ok_or_else(|| {
                GfxError::Protocol(format!(
                    "RDPGFX rectangle ({ux},{uy} {width}x{height}) exceeds height {bounds_h}"
                ))
            })?;
        let _ = (right, bottom);
        Ok(Self {
            x: ux,
            y: uy,
            width,
            height,
        })
    }

    pub fn pixel_count(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }

    pub fn to_dirty_rect(self) -> DirtyRect {
        DirtyRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// One offscreen `MS-RDPEGFX` surface storing top-down BGRA pixels (`[B, G, R, A]`).
#[derive(Debug)]
pub struct Surface {
    width: u16,
    height: u16,
    pixel_format: u8,
    pixels: Vec<u8>,
    dirty: Option<DirtyRect>,
}

impl Surface {
    fn new(width: u16, height: u16, pixel_format: u8) -> Result<Self, GfxError> {
        let byte_len = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|p| p.checked_mul(4))
            .ok_or(GfxError::Limit("surface allocation size overflow"))?;
        let mut pixels = vec![0u8; byte_len];
        for px in pixels.as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
        Ok(Self {
            width,
            height,
            pixel_format,
            pixels,
            dirty: None,
        })
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn pixel_count(&self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }

    pub fn pixel_bgra(&self, x: u16, y: u16) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let off = (usize::from(y) * usize::from(self.width) + usize::from(x)) * 4;
        let s = self.pixels.get(off..off + 4)?;
        Some([s[0], s[1], s[2], s[3]])
    }

    fn mark_dirty(&mut self, rect: DirtyRect) {
        if rect.is_empty() {
            return;
        }
        self.dirty = Some(match self.dirty {
            Some(d) => d.union(rect),
            None => rect,
        });
    }

    fn row_range(&self, x: u16, y: u16, width: u16) -> Result<std::ops::Range<usize>, GfxError> {
        let stride = usize::from(self.width) * 4;
        let start = usize::from(y)
            .checked_mul(stride)
            .and_then(|r| r.checked_add(usize::from(x) * 4))
            .ok_or_else(|| GfxError::Protocol("surface row offset overflow".into()))?;
        let end = start
            .checked_add(usize::from(width) * 4)
            .filter(|&e| e <= self.pixels.len())
            .ok_or_else(|| GfxError::Protocol("surface row out of bounds".into()))?;
        Ok(start..end)
    }

    pub fn solid_fill(&mut self, rect: GfxRect, color: [u8; 4]) -> Result<(), GfxError> {
        let pixel = if self.pixel_format == PIXEL_FORMAT_ARGB_8888 {
            color
        } else {
            [color[0], color[1], color[2], 0xFF]
        };
        for row in 0..rect.height {
            let range = self.row_range(rect.x, rect.y + row, rect.width)?;
            for px in self.pixels[range].as_chunks_mut::<4>().0 {
                *px = pixel;
            }
        }
        self.mark_dirty(rect.to_dirty_rect());
        Ok(())
    }

    /// Write top-down BGRA pixels into `rect`. When `write_alpha` is `false`, the existing alpha
    /// channel on the surface is preserved (per MS-RDPEGFX §3.3.5.1 for color-only codecs).
    pub fn write_bgra(
        &mut self,
        rect: GfxRect,
        src_bgra: &[u8],
        write_alpha: bool,
    ) -> Result<(), GfxError> {
        let row_bytes = usize::from(rect.width) * 4;
        let expected = row_bytes
            .checked_mul(usize::from(rect.height))
            .ok_or(GfxError::Limit("bitmap copy size overflow"))?;
        if src_bgra.len() < expected {
            return Err(GfxError::Protocol(format!(
                "short BGRA bitmap: expected {expected} bytes, got {}",
                src_bgra.len()
            )));
        }
        let preserve_existing_alpha = !write_alpha && self.pixel_format == PIXEL_FORMAT_ARGB_8888;
        let force_opaque = self.pixel_format != PIXEL_FORMAT_ARGB_8888;

        for row in 0..rect.height {
            let s_off = usize::from(row) * row_bytes;
            let src_row = &src_bgra[s_off..s_off + row_bytes];
            let range = self.row_range(rect.x, rect.y + row, rect.width)?;
            let dst_row = &mut self.pixels[range];
            if preserve_existing_alpha {
                for (d, s) in dst_row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src_row.as_chunks::<4>().0)
                {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                }
            } else {
                dst_row.copy_from_slice(src_row);
                if force_opaque {
                    for px in dst_row.as_chunks_mut::<4>().0 {
                        px[3] = 0xFF;
                    }
                }
            }
        }
        self.mark_dirty(rect.to_dirty_rect());
        Ok(())
    }

    /// Write a sub-rectangle of a 64x64 RGBA tile (`tile_pixels`, 64*64*4 bytes) into `dst_rect`
    /// on this surface, converting RGBA -> BGRA on the fly.
    pub fn write_rgba_tile_subrect(
        &mut self,
        dst_rect: GfxRect,
        tile_src_x: u16,
        tile_src_y: u16,
        tile_pixels: &[u8],
    ) -> Result<(), GfxError> {
        const TILE_STRIDE: usize = 64 * 4;
        if tile_pixels.len() < 64 * TILE_STRIDE {
            return Err(GfxError::Protocol("short progressive tile buffer".into()));
        }
        if usize::from(tile_src_x) + usize::from(dst_rect.width) > 64
            || usize::from(tile_src_y) + usize::from(dst_rect.height) > 64
        {
            return Err(GfxError::Protocol(
                "progressive tile sub-rectangle exceeds 64x64 tile".into(),
            ));
        }
        let preserve_existing_alpha = self.pixel_format == PIXEL_FORMAT_ARGB_8888;
        for row in 0..dst_rect.height {
            let s_start = (usize::from(tile_src_y) + usize::from(row)) * TILE_STRIDE
                + usize::from(tile_src_x) * 4;
            let s_end = s_start + usize::from(dst_rect.width) * 4;
            let src_row = &tile_pixels[s_start..s_end];
            let range = self.row_range(dst_rect.x, dst_rect.y + row, dst_rect.width)?;
            let dst_row = &mut self.pixels[range];
            for (d, s) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src_row.as_chunks::<4>().0)
            {
                d[0] = s[2]; // B <- R/G/B[2]
                d[1] = s[1]; // G
                d[2] = s[0]; // R
                if !preserve_existing_alpha {
                    d[3] = 0xFF;
                }
            }
        }
        self.mark_dirty(dst_rect.to_dirty_rect());
        Ok(())
    }

    /// Update ONLY the alpha channel of `rect` from `alpha_bytes` (`rect.width * rect.height`
    /// bytes, row-major), leaving RGB untouched per MS-RDPEGFX §3.3.5.1.
    pub fn write_alpha_rect(&mut self, rect: GfxRect, alpha_bytes: &[u8]) -> Result<(), GfxError> {
        let w = usize::from(rect.width);
        let h = usize::from(rect.height);
        if alpha_bytes.len() < w * h {
            return Err(GfxError::Protocol("short alpha plane".into()));
        }
        for row in 0..rect.height {
            let a_row = &alpha_bytes[usize::from(row) * w..(usize::from(row) + 1) * w];
            let range = self.row_range(rect.x, rect.y + row, rect.width)?;
            for (px, &alpha) in self.pixels[range]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(a_row)
            {
                px[3] = alpha;
            }
        }
        self.mark_dirty(rect.to_dirty_rect());
        Ok(())
    }

    /// Overlap-safe copy within the same surface from `src` to `(dst.x, dst.y)`.
    pub fn copy_within_checked(&mut self, src: GfxRect, dst: GfxRect) -> Result<(), GfxError> {
        if src.width != dst.width || src.height != dst.height {
            return Err(GfxError::Protocol(
                "SurfaceToSurface dimension mismatch".into(),
            ));
        }
        if src.x == dst.x && src.y == dst.y {
            return Ok(());
        }
        if dst.y <= src.y {
            for row in 0..src.height {
                let s = self.row_range(src.x, src.y + row, src.width)?;
                let d = self.row_range(dst.x, dst.y + row, dst.width)?;
                self.pixels.copy_within(s, d.start);
            }
        } else {
            for row in (0..src.height).rev() {
                let s = self.row_range(src.x, src.y + row, src.width)?;
                let d = self.row_range(dst.x, dst.y + row, dst.width)?;
                self.pixels.copy_within(s, d.start);
            }
        }
        self.mark_dirty(dst.to_dirty_rect());
        Ok(())
    }

    /// Copy `src` from another surface into `dst` on `self`.
    pub fn copy_from_surface(
        &mut self,
        other: &Surface,
        src: GfxRect,
        dst: GfxRect,
    ) -> Result<(), GfxError> {
        if src.width != dst.width || src.height != dst.height {
            return Err(GfxError::Protocol(
                "SurfaceToSurface dimension mismatch".into(),
            ));
        }
        for row in 0..src.height {
            let s = other.row_range(src.x, src.y + row, src.width)?;
            let d = self.row_range(dst.x, dst.y + row, dst.width)?;
            self.pixels[d].copy_from_slice(&other.pixels[s]);
        }
        self.mark_dirty(dst.to_dirty_rect());
        Ok(())
    }

    /// Extract a tight top-down BGRA copy of `rect` (for `SurfaceToCache`).
    pub fn extract_rect(&self, rect: GfxRect) -> Result<Vec<u8>, GfxError> {
        let row_bytes = usize::from(rect.width) * 4;
        let mut out = Vec::with_capacity(row_bytes * usize::from(rect.height));
        for row in 0..rect.height {
            let s = self.row_range(rect.x, rect.y + row, rect.width)?;
            out.extend_from_slice(&self.pixels[s]);
        }
        Ok(out)
    }
}

/// Bounded collection of offscreen surfaces and their output-buffer mappings.
#[derive(Debug, Default)]
pub struct SurfaceStore {
    surfaces: HashMap<u16, Surface>,
    total_pixels: usize,
    output_map: HashMap<u16, (u32, u32)>,
}

impl SurfaceStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn count(&self) -> usize {
        self.surfaces.len()
    }

    pub fn total_pixels(&self) -> usize {
        self.total_pixels
    }

    pub fn get(&self, id: u16) -> Result<&Surface, GfxError> {
        self.surfaces
            .get(&id)
            .ok_or_else(|| GfxError::Protocol(format!("unknown RDPGFX surface ID {id}")))
    }

    pub fn get_mut(&mut self, id: u16) -> Result<&mut Surface, GfxError> {
        self.surfaces
            .get_mut(&id)
            .ok_or_else(|| GfxError::Protocol(format!("unknown RDPGFX surface ID {id}")))
    }

    pub fn create(
        &mut self,
        id: u16,
        width: u16,
        height: u16,
        pixel_format: u8,
    ) -> Result<(), GfxError> {
        if pixel_format != PIXEL_FORMAT_XRGB_8888 && pixel_format != PIXEL_FORMAT_ARGB_8888 {
            return Err(GfxError::Protocol(format!(
                "unsupported RDPGFX pixel format 0x{pixel_format:02x}"
            )));
        }
        if width == 0 || height == 0 || width > MAX_FB_WIDTH || height > MAX_FB_HEIGHT {
            return Err(GfxError::Limit("surface dimensions out of bounds"));
        }
        if self.surfaces.contains_key(&id) {
            return Err(GfxError::Protocol(format!(
                "duplicate RDPGFX surface ID {id}"
            )));
        }
        if self.surfaces.len() >= MAX_SURFACES {
            return Err(GfxError::Limit("maximum surface count (64) exceeded"));
        }
        let pixels = usize::from(width)
            .checked_mul(usize::from(height))
            .ok_or(GfxError::Limit("surface pixel count overflow"))?;
        let new_total = self
            .total_pixels
            .checked_add(pixels)
            .filter(|&t| t <= MAX_TOTAL_SURFACE_PIXELS)
            .ok_or(GfxError::Limit(
                "total surface pixel limit (16,777,216 px) exceeded",
            ))?;

        let surface = Surface::new(width, height, pixel_format)?;
        self.surfaces.insert(id, surface);
        self.total_pixels = new_total;
        Ok(())
    }

    pub fn delete(&mut self, id: u16) -> Result<(), GfxError> {
        let Some(surf) = self.surfaces.remove(&id) else {
            return Err(GfxError::Protocol(format!(
                "DeleteSurface for unknown surface ID {id}"
            )));
        };
        self.total_pixels = self.total_pixels.saturating_sub(surf.pixel_count());
        self.output_map.remove(&id);
        Ok(())
    }

    pub fn map_to_output(&mut self, id: u16, origin_x: u32, origin_y: u32) -> Result<(), GfxError> {
        let surf = self.get_mut(id)?;
        let full = DirtyRect {
            x: 0,
            y: 0,
            width: surf.width,
            height: surf.height,
        };
        surf.mark_dirty(full);
        self.output_map.insert(id, (origin_x, origin_y));
        Ok(())
    }

    /// Copy `src_rect` on `src_id` to `dest_pts` on `dst_id` (overlap-safe when `src_id == dst_id`).
    /// Returns the total number of destination pixels painted.
    pub fn surface_to_surface(
        &mut self,
        src_id: u16,
        dst_id: u16,
        raw_src: RawRect,
        dest_pts: &[(i16, i16)],
    ) -> Result<usize, GfxError> {
        let (src_w, src_h) = {
            let s = self.get(src_id)?;
            (s.width(), s.height())
        };
        let src_rect = GfxRect::from_exclusive(raw_src, src_w, src_h)?;
        let (dst_w, dst_h) = {
            let d = self.get(dst_id)?;
            (d.width(), d.height())
        };

        let mut dst_rects = Vec::with_capacity(dest_pts.len());
        let mut total_pixels = 0usize;
        for &(dx, dy) in dest_pts {
            let dst_rect =
                GfxRect::from_origin_size(dx, dy, src_rect.width, src_rect.height, dst_w, dst_h)?;
            total_pixels = total_pixels
                .checked_add(dst_rect.pixel_count())
                .ok_or(GfxError::Limit("SurfaceToSurface pixel count overflow"))?;
            dst_rects.push(dst_rect);
        }

        if src_id == dst_id {
            let surf = self.get_mut(src_id)?;
            for dst_rect in dst_rects {
                surf.copy_within_checked(src_rect, dst_rect)?;
            }
        } else {
            // Remove dst temporarily to hold immutable ref to src and mutable ref to dst safely.
            let mut dst = self
                .surfaces
                .remove(&dst_id)
                .ok_or_else(|| GfxError::Protocol(format!("unknown RDPGFX surface ID {dst_id}")))?;
            let copy_res = (|| {
                let src = self.get(src_id)?;
                for dst_rect in dst_rects {
                    dst.copy_from_surface(src, src_rect, dst_rect)?;
                }
                Ok(())
            })();
            self.surfaces.insert(dst_id, dst);
            copy_res?;
        }
        Ok(total_pixels)
    }

    pub fn clear(&mut self) {
        self.surfaces.clear();
        self.total_pixels = 0;
        self.output_map.clear();
    }

    /// Composite all dirty regions of output-mapped surfaces into `fb`, returning the union dirty
    /// rectangle in framebuffer coordinates. Surfaces mapped outside `fb` (e.g. a second monitor)
    /// are clipped safely.
    pub fn composite_dirty_to_framebuffer(&mut self, fb: &mut Framebuffer) -> Option<DirtyRect> {
        let fb_w = u32::from(fb.width());
        let fb_h = u32::from(fb.height());
        let mut total_dirty: Option<DirtyRect> = None;

        for (&surf_id, &(ox, oy)) in &self.output_map {
            let Some(surf) = self.surfaces.get_mut(&surf_id) else {
                continue;
            };
            let Some(d) = surf.dirty.take() else {
                continue;
            };
            if d.is_empty() {
                continue;
            }
            let out_x0 = ox.saturating_add(u32::from(d.x));
            let out_y0 = oy.saturating_add(u32::from(d.y));
            if out_x0 >= fb_w || out_y0 >= fb_h {
                continue;
            }
            let out_x1 = out_x0.saturating_add(u32::from(d.width)).min(fb_w);
            let out_y1 = out_y0.saturating_add(u32::from(d.height)).min(fb_h);
            let clip_w = (out_x1 - out_x0) as u16;
            let clip_h = (out_y1 - out_y0) as u16;
            if clip_w == 0 || clip_h == 0 {
                continue;
            }
            let src_rect = GfxRect {
                x: d.x,
                y: d.y,
                width: clip_w,
                height: clip_h,
            };
            let Ok(tight) = surf.extract_rect(src_rect) else {
                continue;
            };
            let fb_rect = DirtyRect {
                x: out_x0 as u16,
                y: out_y0 as u16,
                width: clip_w,
                height: clip_h,
            };
            if fb.write_bgra_rect(fb_rect, &tight).is_ok() {
                total_dirty = Some(match total_dirty {
                    Some(prev) => prev.union(fb_rect),
                    None => fb_rect,
                });
            }
        }

        total_dirty
    }
}
