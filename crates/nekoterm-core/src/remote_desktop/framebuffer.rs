//! Bounded BGRA framebuffer, pixel format conversion, overlap-safe CopyRect, and bounded zlib
//! decompression for remote desktop protocols (VNC / RDP).

use super::RemoteDesktopError;
use flate2::{Decompress, FlushDecompress, Status};

/// Maximum framebuffer width accepted from any remote desktop server.
pub const MAX_FB_WIDTH: u16 = 4096;
/// Maximum framebuffer height accepted from any remote desktop server.
pub const MAX_FB_HEIGHT: u16 = 4096;
/// Maximum total pixels in a framebuffer (8,388,608 pixels = 32 MiB BGRA).
pub const MAX_FB_PIXELS: usize = 8_388_608;
/// Maximum byte length of a framebuffer (`MAX_FB_PIXELS * 4`).
pub const MAX_FB_BYTES: usize = MAX_FB_PIXELS * 4;
/// Maximum compressed payload accepted for a single zlib-encoded rectangle (16 MiB).
pub const MAX_ZLIB_COMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// A dirty rectangle in framebuffer pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl DirtyRect {
    pub fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Bounding rectangle covering both `self` and `other`.
    pub fn union(self, other: DirtyRect) -> DirtyRect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (u32::from(self.x) + u32::from(self.width))
            .max(u32::from(other.x) + u32::from(other.width));
        let y1 = (u32::from(self.y) + u32::from(self.height))
            .max(u32::from(other.y) + u32::from(other.height));
        DirtyRect {
            x: x0,
            y: y0,
            width: (x1 - u32::from(x0)).min(u32::from(u16::MAX)) as u16,
            height: (y1 - u32::from(y0)).min(u32::from(u16::MAX)) as u16,
        }
    }
}

/// RFB-compatible pixel format descriptor (RFC 6143 §7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub depth: u8,
    pub big_endian: bool,
    pub true_color: bool,
    pub red_max: u16,
    pub green_max: u16,
    pub blue_max: u16,
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
}

impl PixelFormat {
    /// Standard 32-bit little-endian BGRA (matches GPUI `RenderImage` native byte order).
    pub const fn bgra32() -> Self {
        Self {
            bits_per_pixel: 32,
            depth: 24,
            big_endian: false,
            true_color: true,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 16,
            green_shift: 8,
            blue_shift: 0,
        }
    }

    /// Standard 32-bit little-endian RGBA.
    pub const fn rgba32() -> Self {
        Self {
            bits_per_pixel: 32,
            depth: 24,
            big_endian: false,
            true_color: true,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 0,
            green_shift: 8,
            blue_shift: 16,
        }
    }

    pub fn bytes_per_pixel(&self) -> Result<usize, RemoteDesktopError> {
        match self.bits_per_pixel {
            8 => Ok(1),
            16 => Ok(2),
            32 => Ok(4),
            other => Err(RemoteDesktopError::Protocol(format!(
                "unsupported bits per pixel: {other}"
            ))),
        }
    }

    pub fn is_native_bgra32(&self) -> bool {
        self.true_color
            && self.bits_per_pixel == 32
            && !self.big_endian
            && self.red_max == 255
            && self.green_max == 255
            && self.blue_max == 255
            && self.red_shift == 16
            && self.green_shift == 8
            && self.blue_shift == 0
    }
}

/// Validates dimensions against `MAX_FB_WIDTH`, `MAX_FB_HEIGHT`, and `MAX_FB_PIXELS`.
pub fn validate_dimensions(width: u16, height: u16) -> Result<(), RemoteDesktopError> {
    if width == 0 || height == 0 || width > MAX_FB_WIDTH || height > MAX_FB_HEIGHT {
        return Err(RemoteDesktopError::InvalidDimensions { width, height });
    }
    let pixels = (width as usize) * (height as usize);
    if pixels > MAX_FB_PIXELS {
        return Err(RemoteDesktopError::InvalidDimensions { width, height });
    }
    Ok(())
}

#[inline]
fn scale_channel(val: u32, max: u16) -> u8 {
    if max == 0 {
        return 0;
    }
    if max == 255 {
        return (val & 0xff) as u8;
    }
    let m = u32::from(max);
    let v = val & m;
    ((v * 255 + (m / 2)) / m) as u8
}

/// Bounded BGRA framebuffer (`4` bytes per pixel: `[B, G, R, A]`).
#[derive(Clone, Debug)]
pub struct Framebuffer {
    width: u16,
    height: u16,
    /// BGRA pixels, row-major, `width * height * 4` bytes.
    data: Vec<u8>,
    /// Optional 256-entry RGB color map for 8-bpp indexed RFB streams.
    color_map: [[u8; 3]; 256],
}

impl Framebuffer {
    pub fn new(width: u16, height: u16) -> Result<Self, RemoteDesktopError> {
        validate_dimensions(width, height)?;
        let len = (width as usize) * (height as usize) * 4;
        let mut data = vec![0u8; len];
        // Initialize opaque black (`[0, 0, 0, 255]`).
        for px in data.as_chunks_mut::<4>().0 {
            px[3] = 0xff;
        }
        Ok(Self {
            width,
            height,
            data,
            color_map: [[0; 3]; 256],
        })
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// Clone of the BGRA buffer together with dimensions.
    pub fn snapshot_bgra(&self) -> (u16, u16, Vec<u8>) {
        (self.width, self.height, self.data.clone())
    }

    /// Read a single BGRA pixel `[B, G, R, A]` if in bounds.
    pub fn pixel_bgra(&self, x: u16, y: u16) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some([
            self.data[off],
            self.data[off + 1],
            self.data[off + 2],
            self.data[off + 3],
        ])
    }

    /// Resize framebuffer, clearing contents to opaque black. Rejects oversized dimensions.
    pub fn resize(&mut self, width: u16, height: u16) -> Result<(), RemoteDesktopError> {
        validate_dimensions(width, height)?;
        let len = (width as usize) * (height as usize) * 4;
        self.width = width;
        self.height = height;
        self.data.resize(len, 0);
        for px in self.data.as_chunks_mut::<4>().0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 0xff;
        }
        Ok(())
    }

    /// Update entries in the 8-bit indexed color map (16-bit RGB channels scaled to 8-bit).
    pub fn set_color_map_entries(&mut self, first: u16, rgb16: &[(u16, u16, u16)]) {
        for (i, &(r, g, b)) in rgb16.iter().enumerate() {
            let idx = usize::from(first) + i;
            if idx < 256 {
                self.color_map[idx] = [(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8];
            }
        }
    }

    /// Check that `(x, y, width, height)` lies strictly inside the framebuffer without overflow.
    pub fn validate_rect(
        &self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> Result<DirtyRect, RemoteDesktopError> {
        let right = x
            .checked_add(width)
            .ok_or(RemoteDesktopError::RectOutOfBounds {
                x,
                y,
                width,
                height,
                fb_width: self.width,
                fb_height: self.height,
            })?;
        let bottom = y
            .checked_add(height)
            .ok_or(RemoteDesktopError::RectOutOfBounds {
                x,
                y,
                width,
                height,
                fb_width: self.width,
                fb_height: self.height,
            })?;
        if right > self.width || bottom > self.height {
            return Err(RemoteDesktopError::RectOutOfBounds {
                x,
                y,
                width,
                height,
                fb_width: self.width,
                fb_height: self.height,
            });
        }
        Ok(DirtyRect {
            x,
            y,
            width,
            height,
        })
    }

    /// Write raw pixel bytes encoded in `fmt` into `rect`.
    pub fn write_raw_pixels(
        &mut self,
        rect: DirtyRect,
        src: &[u8],
        fmt: &PixelFormat,
    ) -> Result<(), RemoteDesktopError> {
        let rect = self.validate_rect(rect.x, rect.y, rect.width, rect.height)?;
        if rect.is_empty() {
            return Ok(());
        }
        let bpp = fmt.bytes_per_pixel()?;
        let row_pixels = rect.width as usize;
        let expected = row_pixels * (rect.height as usize) * bpp;
        if src.len() < expected {
            return Err(RemoteDesktopError::Protocol(format!(
                "short pixel buffer: expected {expected} bytes, got {}",
                src.len()
            )));
        }

        let fb_stride = (self.width as usize) * 4;
        if fmt.is_native_bgra32() {
            let src_stride = row_pixels * 4;
            for row in 0..rect.height as usize {
                let s_off = row * src_stride;
                let d_off = ((rect.y as usize + row) * (self.width as usize) + rect.x as usize) * 4;
                let dst_slice = &mut self.data[d_off..d_off + src_stride];
                dst_slice.copy_from_slice(&src[s_off..s_off + src_stride]);
                for px in dst_slice.as_chunks_mut::<4>().0 {
                    px[3] = 0xff;
                }
            }
            return Ok(());
        }

        let src_stride = row_pixels * bpp;
        for row in 0..rect.height as usize {
            let s_row = &src[row * src_stride..(row + 1) * src_stride];
            let d_off = (rect.y as usize + row) * fb_stride + (rect.x as usize) * 4;
            let d_row = &mut self.data[d_off..d_off + row_pixels * 4];
            if !fmt.true_color && bpp == 1 {
                for (col, &idx) in s_row.iter().enumerate() {
                    let [r, g, b] = self.color_map[idx as usize];
                    let out = &mut d_row[col * 4..col * 4 + 4];
                    out[0] = b;
                    out[1] = g;
                    out[2] = r;
                    out[3] = 0xff;
                }
                continue;
            }
            for col in 0..row_pixels {
                let p = &s_row[col * bpp..(col + 1) * bpp];
                let raw: u32 = match (bpp, fmt.big_endian) {
                    (1, _) => u32::from(p[0]),
                    (2, true) => u32::from(u16::from_be_bytes([p[0], p[1]])),
                    (2, false) => u32::from(u16::from_le_bytes([p[0], p[1]])),
                    (4, true) => u32::from_be_bytes([p[0], p[1], p[2], p[3]]),
                    (4, false) => u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
                    _ => unreachable!(),
                };
                let r = scale_channel(raw >> fmt.red_shift.min(31), fmt.red_max);
                let g = scale_channel(raw >> fmt.green_shift.min(31), fmt.green_max);
                let b = scale_channel(raw >> fmt.blue_shift.min(31), fmt.blue_max);
                let out = &mut d_row[col * 4..col * 4 + 4];
                out[0] = b;
                out[1] = g;
                out[2] = r;
                out[3] = 0xff;
            }
        }
        Ok(())
    }

    /// Write top-down BGRA pixels directly into `rect` (used after RDP bitmap decoding).
    pub fn write_bgra_rect(
        &mut self,
        rect: DirtyRect,
        src_bgra: &[u8],
    ) -> Result<(), RemoteDesktopError> {
        self.write_raw_pixels(rect, src_bgra, &PixelFormat::bgra32())
    }

    /// Fill `rect` with a solid opaque BGRA color (`[b, g, r, 0xff]`).
    pub fn fill_rect_bgra(
        &mut self,
        rect: DirtyRect,
        bgra: [u8; 4],
    ) -> Result<(), RemoteDesktopError> {
        let rect = self.validate_rect(rect.x, rect.y, rect.width, rect.height)?;
        if rect.is_empty() {
            return Ok(());
        }
        let pixel = [bgra[0], bgra[1], bgra[2], 0xff];
        let fb_stride = (self.width as usize) * 4;
        let row_bytes = (rect.width as usize) * 4;
        for row in 0..rect.height as usize {
            let d_off = (rect.y as usize + row) * fb_stride + (rect.x as usize) * 4;
            for px in self.data[d_off..d_off + row_bytes].as_chunks_mut::<4>().0 {
                *px = pixel;
            }
        }
        Ok(())
    }

    /// Overlap-safe copy of `(src_x, src_y, width, height)` to `(dst_x, dst_y, width, height)`.
    pub fn copy_rect(
        &mut self,
        dst_x: u16,
        dst_y: u16,
        width: u16,
        height: u16,
        src_x: u16,
        src_y: u16,
    ) -> Result<(), RemoteDesktopError> {
        let _ = self.validate_rect(src_x, src_y, width, height)?;
        let _ = self.validate_rect(dst_x, dst_y, width, height)?;
        if width == 0 || height == 0 || (src_x == dst_x && src_y == dst_y) {
            return Ok(());
        }
        let fb_stride = (self.width as usize) * 4;
        let row_bytes = (width as usize) * 4;
        let copy_row = |data: &mut [u8], row: usize| {
            let src_start = (src_y as usize + row) * fb_stride + (src_x as usize) * 4;
            let dst_start = (dst_y as usize + row) * fb_stride + (dst_x as usize) * 4;
            data.copy_within(src_start..src_start + row_bytes, dst_start);
        };
        if dst_y <= src_y {
            for row in 0..height as usize {
                copy_row(&mut self.data, row);
            }
        } else {
            for row in (0..height as usize).rev() {
                copy_row(&mut self.data, row);
            }
        }
        Ok(())
    }
}

/// Persistent zlib stream decoder with strict output bounds to defeat zip bombs.
pub struct ZlibDecoder {
    inner: Decompress,
}

impl std::fmt::Debug for ZlibDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZlibDecoder").finish_non_exhaustive()
    }
}

impl Default for ZlibDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ZlibDecoder {
    pub fn new() -> Self {
        Self {
            inner: Decompress::new(true),
        }
    }

    /// Reset the persistent zlib stream so the next block starts from a fresh zlib header.
    pub fn reset(&mut self) {
        self.inner.reset(true);
    }

    /// Decompress `compressed` into a buffer bounded by `max_out.min(MAX_FB_BYTES)`, rejecting any
    /// stream that expands past that bound (zip bomb) or leaves trailing unconsumed bytes.
    pub fn decompress_bounded(
        &mut self,
        compressed: &[u8],
        max_out: usize,
    ) -> Result<Vec<u8>, RemoteDesktopError> {
        if compressed.len() > MAX_ZLIB_COMPRESSED_BYTES {
            return Err(RemoteDesktopError::Protocol(format!(
                "compressed zlib rectangle exceeds {} bytes",
                MAX_ZLIB_COMPRESSED_BYTES
            )));
        }
        let cap = max_out.min(MAX_FB_BYTES);
        let mut out = Vec::new();
        let mut in_pos = 0usize;
        let mut chunk = [0u8; 16 * 1024];

        loop {
            let rem = cap.saturating_sub(out.len());
            let before_in = self.inner.total_in();
            let before_out = self.inner.total_out();
            let (status, probing) = if rem == 0 {
                let mut probe = [0u8; 1];
                let st = self
                    .inner
                    .decompress(&compressed[in_pos..], &mut probe, FlushDecompress::Sync)
                    .map_err(|e| RemoteDesktopError::Protocol(format!("zlib decode error: {e}")))?;
                (st, true)
            } else {
                let take = rem.min(chunk.len());
                let st = self
                    .inner
                    .decompress(
                        &compressed[in_pos..],
                        &mut chunk[..take],
                        FlushDecompress::Sync,
                    )
                    .map_err(|e| RemoteDesktopError::Protocol(format!("zlib decode error: {e}")))?;
                (st, false)
            };
            let read = (self.inner.total_in() - before_in) as usize;
            let wrote = (self.inner.total_out() - before_out) as usize;
            in_pos += read;

            if probing {
                if wrote > 0 {
                    return Err(RemoteDesktopError::Protocol(
                        "zlib rectangle expanded past declared bounds (rejected)".into(),
                    ));
                }
            } else if wrote > 0 {
                out.extend_from_slice(&chunk[..wrote]);
            }

            if status == Status::StreamEnd || (read == 0 && wrote == 0) {
                break;
            }
        }

        if in_pos < compressed.len() {
            return Err(RemoteDesktopError::Protocol(
                "zlib rectangle contained trailing unconsumed bytes".into(),
            ));
        }

        Ok(out)
    }

    /// Decompress `compressed` into an exact `expected_len` buffer, rejecting any stream that
    /// attempts to expand beyond `expected_len` (zip bomb) or ends short of `expected_len`.
    pub fn decompress_exact(
        &mut self,
        compressed: &[u8],
        expected_len: usize,
    ) -> Result<Vec<u8>, RemoteDesktopError> {
        if compressed.len() > MAX_ZLIB_COMPRESSED_BYTES {
            return Err(RemoteDesktopError::Protocol(format!(
                "compressed zlib rectangle exceeds {} bytes",
                MAX_ZLIB_COMPRESSED_BYTES
            )));
        }
        if expected_len > MAX_FB_BYTES {
            return Err(RemoteDesktopError::Protocol(
                "uncompressed zlib rectangle exceeds framebuffer limit".into(),
            ));
        }

        let mut out = vec![0u8; expected_len];
        let mut in_pos = 0usize;
        let mut out_pos = 0usize;

        while out_pos < expected_len && in_pos < compressed.len() {
            let before_in = self.inner.total_in();
            let before_out = self.inner.total_out();
            let status = self
                .inner
                .decompress(
                    &compressed[in_pos..],
                    &mut out[out_pos..],
                    FlushDecompress::Sync,
                )
                .map_err(|e| RemoteDesktopError::Protocol(format!("zlib decode error: {e}")))?;
            let read = (self.inner.total_in() - before_in) as usize;
            let wrote = (self.inner.total_out() - before_out) as usize;
            in_pos += read;
            out_pos += wrote;

            if status == Status::StreamEnd {
                break;
            }
            if read == 0 && wrote == 0 {
                break;
            }
        }

        if out_pos != expected_len {
            return Err(RemoteDesktopError::Protocol(format!(
                "zlib rectangle decoded {out_pos} bytes, expected {expected_len}"
            )));
        }

        // Feed any remaining input into the persistent zlib stream (also handles `expected_len == 0`
        // to keep the RFB zlib stream synchronized) and reject any extra output (zip bomb) or
        // unconsumed trailing bytes without ever spinning in an infinite loop.
        loop {
            let mut probe = [0u8; 1];
            let before_in = self.inner.total_in();
            let before_out = self.inner.total_out();
            let status = self
                .inner
                .decompress(&compressed[in_pos..], &mut probe, FlushDecompress::Sync)
                .map_err(|e| RemoteDesktopError::Protocol(format!("zlib decode error: {e}")))?;
            let read = (self.inner.total_in() - before_in) as usize;
            let wrote = (self.inner.total_out() - before_out) as usize;
            in_pos += read;
            if wrote > 0 {
                return Err(RemoteDesktopError::Protocol(
                    "zlib rectangle expanded past declared bounds (rejected)".into(),
                ));
            }
            if status == Status::StreamEnd || (read == 0 && wrote == 0) {
                break;
            }
        }
        if in_pos < compressed.len() {
            return Err(RemoteDesktopError::Protocol(
                "zlib rectangle contained trailing unconsumed bytes".into(),
            ));
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    #[test]
    fn dimensions_bounds_are_enforced() {
        assert!(Framebuffer::new(0, 100).is_err());
        assert!(Framebuffer::new(100, 0).is_err());
        assert!(Framebuffer::new(4096, 4096).is_err(), "exceeds 8M pixels");
        assert!(Framebuffer::new(4096, 2048).is_ok(), "exactly 8M pixels");
        let mut fb = Framebuffer::new(100, 100).unwrap();
        assert!(fb.resize(4097, 10).is_err());
        assert_eq!((fb.width(), fb.height()), (100, 100));
    }

    #[test]
    fn raw_pixel_conversions_8_16_32_bpp() {
        let mut fb = Framebuffer::new(4, 2).unwrap();

        // 32-bit RGBA -> BGRA
        let rgba = [0x11, 0x22, 0x33, 0x00, 0xaa, 0xbb, 0xcc, 0x80];
        fb.write_raw_pixels(
            DirtyRect {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
            },
            &rgba,
            &PixelFormat::rgba32(),
        )
        .unwrap();
        assert_eq!(fb.pixel_bgra(0, 0), Some([0x33, 0x22, 0x11, 0xff]));
        assert_eq!(fb.pixel_bgra(1, 0), Some([0xcc, 0xbb, 0xaa, 0xff]));

        // 16-bit RGB565 LE (pure red = 0xF800, pure green = 0x07E0)
        let fmt16 = PixelFormat {
            bits_per_pixel: 16,
            depth: 16,
            big_endian: false,
            true_color: true,
            red_max: 31,
            green_max: 63,
            blue_max: 31,
            red_shift: 11,
            green_shift: 5,
            blue_shift: 0,
        };
        let mut rgb565 = Vec::new();
        rgb565.extend_from_slice(&0xF800u16.to_le_bytes());
        rgb565.extend_from_slice(&0x07E0u16.to_le_bytes());
        fb.write_raw_pixels(
            DirtyRect {
                x: 2,
                y: 1,
                width: 2,
                height: 1,
            },
            &rgb565,
            &fmt16,
        )
        .unwrap();
        assert_eq!(fb.pixel_bgra(2, 1), Some([0, 0, 255, 255]));
        assert_eq!(fb.pixel_bgra(3, 1), Some([0, 255, 0, 255]));

        // 8-bit indexed color map
        fb.set_color_map_entries(7, &[(0x1200, 0x3400, 0x5600)]);
        let fmt8 = PixelFormat {
            bits_per_pixel: 8,
            depth: 8,
            big_endian: false,
            true_color: false,
            red_max: 0,
            green_max: 0,
            blue_max: 0,
            red_shift: 0,
            green_shift: 0,
            blue_shift: 0,
        };
        fb.write_raw_pixels(
            DirtyRect {
                x: 0,
                y: 1,
                width: 1,
                height: 1,
            },
            &[7],
            &fmt8,
        )
        .unwrap();
        assert_eq!(fb.pixel_bgra(0, 1), Some([0x56, 0x34, 0x12, 0xff]));
    }

    #[test]
    fn copy_rect_handles_all_overlap_directions() {
        let mut fb = Framebuffer::new(6, 6).unwrap();
        for y in 0..4u16 {
            for x in 0..4u16 {
                let c = [(x * 10) as u8, (y * 10) as u8, 0xaa, 0xff];
                fb.write_bgra_rect(
                    DirtyRect {
                        x,
                        y,
                        width: 1,
                        height: 1,
                    },
                    &c,
                )
                .unwrap();
            }
        }
        // Overlapping downward + rightward move: (0,0, 3x3) -> (1,1)
        fb.copy_rect(1, 1, 3, 3, 0, 0).unwrap();
        for y in 0..3u16 {
            for x in 0..3u16 {
                assert_eq!(
                    fb.pixel_bgra(x + 1, y + 1),
                    Some([(x * 10) as u8, (y * 10) as u8, 0xaa, 0xff]),
                    "at ({}, {})",
                    x + 1,
                    y + 1
                );
            }
        }
        // Overlapping upward + leftward move: (1,1, 3x3) -> (0,0)
        fb.copy_rect(0, 0, 3, 3, 1, 1).unwrap();
        for y in 0..3u16 {
            for x in 0..3u16 {
                assert_eq!(
                    fb.pixel_bgra(x, y),
                    Some([(x * 10) as u8, (y * 10) as u8, 0xaa, 0xff]),
                );
            }
        }
        // Out-of-bounds copy is rejected.
        assert!(fb.copy_rect(4, 4, 3, 3, 0, 0).is_err());
        assert!(fb.copy_rect(0, 0, 3, 3, 5, 5).is_err());
    }

    #[test]
    fn zlib_decoder_rejects_zip_bombs_and_truncation() {
        let mut comp = Compress::new(Compression::best(), true);
        let payload = vec![0x42u8; 4096];
        let mut compressed = vec![0u8; 4096];
        comp.compress(&payload, &mut compressed, FlushCompress::Sync)
            .unwrap();
        compressed.truncate(comp.total_out() as usize);

        let mut dec = ZlibDecoder::new();
        // Asking for fewer bytes than the stream actually expands to must fail as a zip bomb.
        assert!(dec.decompress_exact(&compressed, 1024).is_err());

        // Fresh decoder with exact size succeeds.
        let mut dec2 = ZlibDecoder::new();
        let out = dec2.decompress_exact(&compressed, 4096).unwrap();
        assert_eq!(out, payload);

        // Asking for more bytes than produced fails as truncated.
        let mut dec3 = ZlibDecoder::new();
        assert!(dec3.decompress_exact(&compressed, 8192).is_err());
    }

    #[test]
    fn zlib_decoder_handles_zero_len_sync_and_rejects_trailing_bytes_without_hanging() {
        let mut comp = Compress::new(Compression::default(), true);

        // 1. Compress an empty chunk with FlushCompress::Sync (0-size rect) followed by a real chunk.
        let mut z0 = vec![0u8; 64];
        let before0 = comp.total_out() as usize;
        comp.compress(&[], &mut z0, FlushCompress::Sync).unwrap();
        z0.truncate(comp.total_out() as usize - before0);

        let payload1 = b"hello world 1234";
        let mut z1 = vec![0u8; 128];
        let before1 = comp.total_out() as usize;
        comp.compress(payload1, &mut z1, FlushCompress::Sync)
            .unwrap();
        z1.truncate(comp.total_out() as usize - before1);

        let mut dec = ZlibDecoder::new();
        let out0 = dec.decompress_exact(&z0, 0).unwrap();
        assert!(out0.is_empty());
        let out1 = dec.decompress_exact(&z1, payload1.len()).unwrap();
        assert_eq!(out1, payload1);

        // 2. A zip bomb disguised as a 0-length rectangle must be rejected.
        let mut dec_bomb = ZlibDecoder::new();
        let mut comp2 = Compress::new(Compression::default(), true);
        let mut zbomb = vec![0u8; 128];
        comp2
            .compress(b"nonempty", &mut zbomb, FlushCompress::Sync)
            .unwrap();
        zbomb.truncate(comp2.total_out() as usize);
        assert!(dec_bomb.decompress_exact(&zbomb, 0).is_err());

        // 3. Trailing non-consuming bytes after FlushCompress::Finish (or partial deflate) must
        // return Err immediately without hanging.
        let mut comp3 = Compress::new(Compression::default(), true);
        let mut zfinish = vec![0u8; 128];
        comp3
            .compress(b"abcd", &mut zfinish, FlushCompress::Finish)
            .unwrap();
        zfinish.truncate(comp3.total_out() as usize);
        zfinish.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        let mut dec_trail = ZlibDecoder::new();
        assert!(dec_trail.decompress_exact(&zfinish, 4).is_err());

        // 4. Invalid deflate data with 0-len expected must return Err immediately without hanging.
        let mut dec_invalid = ZlibDecoder::new();
        assert!(
            dec_invalid
                .decompress_exact(&[0x78, 0x9c, 0xff, 0xff], 0)
                .is_err()
        );
    }

    #[test]
    fn zlib_decoder_reset_restarts_stream() {
        let mut dec = ZlibDecoder::new();

        // First stream
        let mut c1 = Compress::new(Compression::default(), true);
        let mut z1 = vec![0u8; 128];
        c1.compress(b"first stream payload", &mut z1, FlushCompress::Sync)
            .unwrap();
        z1.truncate(c1.total_out() as usize);
        assert_eq!(
            dec.decompress_exact(&z1, b"first stream payload".len())
                .unwrap(),
            b"first stream payload"
        );

        // Reset and decode a completely fresh zlib stream (with its own zlib header)
        dec.reset();
        let mut c2 = Compress::new(Compression::default(), true);
        let mut z2 = vec![0u8; 128];
        c2.compress(b"second fresh stream", &mut z2, FlushCompress::Sync)
            .unwrap();
        z2.truncate(c2.total_out() as usize);
        assert_eq!(
            dec.decompress_exact(&z2, b"second fresh stream".len())
                .unwrap(),
            b"second fresh stream"
        );
    }

    #[test]
    fn zlib_decoder_decompress_bounded_enforces_cap_and_persists_stream() {
        let mut comp = Compress::new(Compression::best(), true);
        let mut dec = ZlibDecoder::new();

        // Persistent multi-chunk decompression
        let p1 = vec![0x11u8; 300];
        let mut z1 = vec![0u8; 512];
        let b1 = comp.total_out() as usize;
        comp.compress(&p1, &mut z1, FlushCompress::Sync).unwrap();
        z1.truncate(comp.total_out() as usize - b1);

        let p2 = vec![0x22u8; 25_000]; // larger than 16 KiB internal chunk
        let mut z2 = vec![0u8; 1024];
        let b2 = comp.total_out() as usize;
        comp.compress(&p2, &mut z2, FlushCompress::Sync).unwrap();
        z2.truncate(comp.total_out() as usize - b2);

        assert_eq!(dec.decompress_bounded(&z1, 1000).unwrap(), p1);
        assert_eq!(dec.decompress_bounded(&z2, 25_000).unwrap(), p2);

        // Zip bomb: expands past max_out by 1 byte -> rejected
        let mut comp_bomb = Compress::new(Compression::best(), true);
        let bomb_src = vec![0xAAu8; 5000];
        let mut zbomb = vec![0u8; 512];
        comp_bomb
            .compress(&bomb_src, &mut zbomb, FlushCompress::Sync)
            .unwrap();
        zbomb.truncate(comp_bomb.total_out() as usize);
        let mut dec_bomb = ZlibDecoder::new();
        assert!(dec_bomb.decompress_bounded(&zbomb, 4999).is_err());

        // Exact cap succeeds
        let mut dec_exact = ZlibDecoder::new();
        assert_eq!(
            dec_exact.decompress_bounded(&zbomb, 5000).unwrap(),
            bomb_src
        );

        // Trailing bytes after Finish are rejected
        let mut comp_fin = Compress::new(Compression::default(), true);
        let mut zfin = vec![0u8; 128];
        comp_fin
            .compress(b"hello", &mut zfin, FlushCompress::Finish)
            .unwrap();
        zfin.truncate(comp_fin.total_out() as usize);
        zfin.extend_from_slice(&[0xde, 0xad]);
        let mut dec_fin = ZlibDecoder::new();
        assert!(dec_fin.decompress_bounded(&zfin, 64).is_err());

        // Empty sync block with max_out = 0 succeeds; non-empty with max_out = 0 fails
        let mut comp_empty = Compress::new(Compression::default(), true);
        let mut zempty = vec![0u8; 64];
        comp_empty
            .compress(&[], &mut zempty, FlushCompress::Sync)
            .unwrap();
        zempty.truncate(comp_empty.total_out() as usize);
        let mut dec_empty = ZlibDecoder::new();
        assert!(dec_empty.decompress_bounded(&zempty, 0).unwrap().is_empty());
        let mut dec_zero_bomb = ZlibDecoder::new();
        assert!(dec_zero_bomb.decompress_bounded(&zbomb, 0).is_err());
    }

    #[test]
    fn fill_rect_bgra_fills_in_bounds_and_rejects_out_of_bounds() {
        let mut fb = Framebuffer::new(6, 5).unwrap();
        fb.fill_rect_bgra(
            DirtyRect {
                x: 1,
                y: 2,
                width: 3,
                height: 2,
            },
            [0x10, 0x20, 0x30, 0x00],
        )
        .unwrap();

        for y in 0..5u16 {
            for x in 0..6u16 {
                let inside = (1..4).contains(&x) && (2..4).contains(&y);
                let expected = if inside {
                    [0x10, 0x20, 0x30, 0xff]
                } else {
                    [0, 0, 0, 0xff]
                };
                assert_eq!(fb.pixel_bgra(x, y), Some(expected), "at ({x}, {y})");
            }
        }

        // Empty rect is a no-op
        fb.fill_rect_bgra(
            DirtyRect {
                x: 6,
                y: 5,
                width: 0,
                height: 0,
            },
            [1, 2, 3, 4],
        )
        .unwrap();

        // Out-of-bounds rect is rejected without mutating framebuffer
        assert!(
            fb.fill_rect_bgra(
                DirtyRect {
                    x: 4,
                    y: 4,
                    width: 3,
                    height: 1,
                },
                [9, 9, 9, 255],
            )
            .is_err()
        );
        assert_eq!(fb.pixel_bgra(4, 4), Some([0, 0, 0, 0xff]));
    }
}
