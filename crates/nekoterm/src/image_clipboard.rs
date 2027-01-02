//! OS image clipboard seam for RDP image clipboard (`CF_DIB` / `PNG`).
//!
//! GPUI 0.2.2 cannot write clipboard images on Linux (X11/Wayland) and writes only `PNG` on
//! Windows, so outbound writes to the OS clipboard go through `arboard` behind this module while
//! reads from the OS clipboard stay on GPUI's `ClipboardItem`.

use gpui::{ClipboardEntry, ClipboardItem, ImageFormat as GpuiImageFormat};
use image::ImageEncoder as _;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

/// Maximum width or height accepted for clipboard images (matches the remote desktop limit).
pub const MAX_IMAGE_SIDE: u32 = 4096;
/// Maximum pixel count accepted for clipboard images (8.4 Mpx).
pub const MAX_IMAGE_PIXELS: u64 = 8_388_608;
/// Maximum encoded image payload accepted for clipboard transfer (36 MiB, accommodating
/// incompressible 8.4 Mpx 32bpp RGBA images re-encoded as PNG with framing overhead).
pub const MAX_IMAGE_BYTES: usize = 36 * 1024 * 1024;
/// Decoder allocation budget (covers RGBA8 of 8.4 Mpx plus scratch).
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageClipboardError {
    /// On Linux Wayland, the compositor does not expose `wlr-data-control` / `ext-data-control`,
    /// so `arboard` cannot host an image on the clipboard. The UI offers "Save image as...".
    WaylandDataControlUnavailable,
    Failed(String),
}

impl std::fmt::Display for ImageClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WaylandDataControlUnavailable => {
                f.write_str("Wayland data-control protocol unavailable")
            }
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

fn bounded_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

fn validate_dimensions(w: u32, h: u32) -> Result<usize, String> {
    if w == 0 || h == 0 {
        return Err("image has zero dimensions".into());
    }
    if w > MAX_IMAGE_SIDE || h > MAX_IMAGE_SIDE {
        return Err(format!(
            "image dimensions {w}x{h} exceed maximum side {MAX_IMAGE_SIDE}"
        ));
    }
    let pixels = u64::from(w)
        .checked_mul(u64::from(h))
        .ok_or_else(|| "image pixel count overflow".to_string())?;
    if pixels > MAX_IMAGE_PIXELS {
        return Err(format!(
            "image has {pixels} pixels (maximum {MAX_IMAGE_PIXELS})"
        ));
    }
    let rgba_bytes = usize::try_from(pixels)
        .ok()
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| "image buffer size overflow".to_string())?;
    Ok(rgba_bytes)
}

/// Decode and validate a PNG image into `(width, height, rgba8_bytes)` under strict limits.
pub fn decode_png_to_rgba8(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if png_bytes.is_empty() {
        return Err("empty PNG payload".into());
    }
    if png_bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "PNG payload exceeds {} MiB limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    if !png_bytes.starts_with(PNG_SIGNATURE) {
        return Err("clipboard image is not a valid PNG".into());
    }

    let (w, h) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut header =
            image::ImageReader::with_format(Cursor::new(png_bytes), image::ImageFormat::Png);
        header.limits(bounded_limits());
        header.into_dimensions()
    }))
    .map_err(|_| "PNG header decoding panicked".to_string())?
    .map_err(|_| "PNG header is invalid or exceeds limits".to_string())?;
    let expected_bytes = validate_dimensions(w, h)?;

    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut decoder =
            image::ImageReader::with_format(Cursor::new(png_bytes), image::ImageFormat::Png);
        decoder.limits(bounded_limits());
        decoder.decode()
    }))
    .map_err(|_| "PNG image decoding panicked".to_string())?
    .map_err(|_| "PNG image could not be decoded".to_string())?;
    let rgba = decoded.into_rgba8();
    if rgba.width() != w || rgba.height() != h {
        return Err("decoded PNG dimensions did not match header".into());
    }
    let raw = rgba.into_raw();
    if raw.len() != expected_bytes {
        return Err("decoded PNG byte length mismatch".into());
    }
    Ok((w, h, raw))
}

/// Encode RGBA8 pixels to a clean PNG byte buffer (stripping all source metadata).
pub fn encode_rgba8_to_png(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = validate_dimensions(w, h)?;
    if rgba.len() != expected {
        return Err("RGBA8 buffer length does not match dimensions".into());
    }
    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    encoder
        .write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    if out.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "encoded PNG exceeds {} MiB limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    Ok(out)
}

#[cfg_attr(test, allow(dead_code))]
fn is_wayland_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn classify_arboard_error(err: &arboard::Error, wayland_session: bool) -> ImageClipboardError {
    if wayland_session {
        if matches!(err, arboard::Error::ClipboardNotSupported) {
            return ImageClipboardError::WaylandDataControlUnavailable;
        }
        let lower = err.to_string().to_ascii_lowercase();
        if lower.contains("data-control")
            || lower.contains("data_control")
            || lower.contains("zwlr_data_control")
            || lower.contains("ext_data_control")
            || lower.contains("missing protocol")
            || lower.contains("missing required")
            || lower.contains("wayland")
            || lower.contains("x11")
            || lower.contains("display")
        {
            return ImageClipboardError::WaylandDataControlUnavailable;
        }
    }
    ImageClipboardError::Failed(err.to_string())
}

#[cfg(all(unix, not(target_os = "macos")))]
#[cfg_attr(test, allow(dead_code))]
fn set_os_clipboard_image(image: arboard::ImageData<'_>) -> Result<(), arboard::Error> {
    use std::sync::Mutex;
    // Keep the Linux clipboard host alive so X11 continues serving `image/png` when no separate
    // clipboard manager is running (e.g. Xvfb or minimal WMs).
    static LINUX_CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
    let mut guard = LINUX_CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cb) = guard.as_mut() {
        let owned = arboard::ImageData {
            width: image.width,
            height: image.height,
            bytes: Cow::Borrowed(image.bytes.as_ref()),
        };
        if cb.set_image(owned).is_ok() {
            return Ok(());
        }
        *guard = None;
    }
    let mut cb = arboard::Clipboard::new()?;
    cb.set_image(image)?;
    *guard = Some(cb);
    Ok(())
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
#[cfg_attr(test, allow(dead_code))]
fn set_os_clipboard_image(image: arboard::ImageData<'_>) -> Result<(), arboard::Error> {
    let mut cb = arboard::Clipboard::new()?;
    cb.set_image(image)
}

/// Validate and decode `png_bytes` under strict bounds, then place the image on the OS clipboard.
#[cfg_attr(test, allow(dead_code))]
pub fn write_png_to_clipboard(png_bytes: &[u8]) -> Result<(), ImageClipboardError> {
    let (w, h, rgba) = decode_png_to_rgba8(png_bytes).map_err(ImageClipboardError::Failed)?;
    let img = arboard::ImageData {
        width: w as usize,
        height: h as usize,
        bytes: Cow::Owned(rgba),
    };
    let wayland = is_wayland_session();
    set_os_clipboard_image(img).map_err(|e| classify_arboard_error(&e, wayland))
}

fn gpui_format_to_image(fmt: GpuiImageFormat) -> Option<image::ImageFormat> {
    match fmt {
        GpuiImageFormat::Png => Some(image::ImageFormat::Png),
        GpuiImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
        GpuiImageFormat::Webp => Some(image::ImageFormat::WebP),
        GpuiImageFormat::Gif => Some(image::ImageFormat::Gif),
        GpuiImageFormat::Bmp => Some(image::ImageFormat::Bmp),
        GpuiImageFormat::Svg | GpuiImageFormat::Tiff => None,
    }
}

/// Hash the raw bytes and format of the first non-empty image entry in `item` (within
/// [`MAX_IMAGE_BYTES`]) using SHA-256 without decoding or re-encoding.
///
/// Used on the UI thread to deduplicate focus-in clipboard checks without blocking on decoding
/// large images.
pub fn gpui_clipboard_image_raw_hash(item: &ClipboardItem) -> Option<[u8; 32]> {
    for entry in item.entries() {
        let ClipboardEntry::Image(img) = entry else {
            continue;
        };
        if img.bytes.is_empty() || img.bytes.len() > MAX_IMAGE_BYTES {
            continue;
        }
        let mut hasher = Sha256::new();
        hasher.update(img.format.mime_type().as_bytes());
        hasher.update([0u8]);
        hasher.update(&img.bytes);
        return Some(hasher.finalize().into());
    }
    None
}

/// Inspect a GPUI [`ClipboardItem`] for an image entry, decode it within strict bounds
/// (`<= 4096x4096`, `<= 8,388,608` pixels, `<= 36 MiB`), and re-encode it to clean PNG bytes
/// (which also strips metadata).
pub fn read_gpui_clipboard_image_as_png(item: &ClipboardItem) -> Option<Arc<[u8]>> {
    for entry in item.entries() {
        let ClipboardEntry::Image(img) = entry else {
            continue;
        };
        if img.bytes.is_empty() || img.bytes.len() > MAX_IMAGE_BYTES {
            continue;
        }
        let Some(format) =
            gpui_format_to_image(img.format).or_else(|| image::guess_format(&img.bytes).ok())
        else {
            continue;
        };
        let Ok(Ok((w, h))) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut header = image::ImageReader::with_format(Cursor::new(&img.bytes), format);
            header.limits(bounded_limits());
            header.into_dimensions()
        })) else {
            continue;
        };
        if validate_dimensions(w, h).is_err() {
            continue;
        }
        let Ok(Ok(decoded)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut decoder = image::ImageReader::with_format(Cursor::new(&img.bytes), format);
            decoder.limits(bounded_limits());
            decoder.decode()
        })) else {
            continue;
        };
        let rgba = decoded.into_rgba8();
        if let Ok(png) = encode_rgba8_to_png(rgba.width(), rgba.height(), rgba.as_raw()) {
            return Some(Arc::from(png));
        }
    }
    None
}

/// Save validated PNG bytes to `path` (used by the Wayland "Save image as..." fallback).
pub fn save_png_to_file(path: &Path, png_bytes: &[u8]) -> Result<(), String> {
    if png_bytes.is_empty() {
        return Err("image is empty".into());
    }
    if png_bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image exceeds {} MiB limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    if !png_bytes.starts_with(PNG_SIGNATURE) {
        return Err("image is not a valid PNG".into());
    }
    std::fs::write(path, png_bytes).map_err(|e| format!("could not write image: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 255]);
            }
        }
        encode_rgba8_to_png(w, h, &rgba).expect("encode sample png")
    }

    #[test]
    fn png_round_trip_and_validation() {
        let png = sample_png(8, 6);
        let (w, h, rgba) = decode_png_to_rgba8(&png).expect("decode valid png");
        assert_eq!((w, h), (8, 6));
        assert_eq!(rgba.len(), 8 * 6 * 4);
        assert_eq!(&rgba[..4], &[0, 0, 128, 255]);

        // Rejects empty and non-PNG payloads.
        assert!(decode_png_to_rgba8(&[]).is_err());
        assert!(decode_png_to_rgba8(b"not a png").is_err());
        assert!(validate_dimensions(0, 10).is_err());
        assert!(validate_dimensions(4097, 10).is_err());
        // 4096 * 2049 = 8,392,704 > MAX_IMAGE_PIXELS (8,388,608).
        assert!(validate_dimensions(4096, 2049).is_err());
        // 4096 * 2048 = 8,388,608 == MAX_IMAGE_PIXELS.
        assert!(validate_dimensions(4096, 2048).is_ok());
    }

    #[test]
    fn read_gpui_clipboard_image_extracts_and_reencodes_clean_png() {
        // Build a small BMP in memory and wrap it in a GPUI ClipboardItem::Image.
        let mut bmp = Vec::new();
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
        img.write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .expect("encode bmp");
        let item = ClipboardItem::new_image(&gpui::Image::from_bytes(GpuiImageFormat::Bmp, bmp));

        let png = read_gpui_clipboard_image_as_png(&item).expect("converted to png");
        assert!(png.starts_with(PNG_SIGNATURE));
        let (w, h, rgba) = decode_png_to_rgba8(&png).expect("valid re-encoded png");
        assert_eq!((w, h), (4, 3));
        assert_eq!(&rgba[..4], &[10, 20, 30, 255]);

        // String-only clipboard item returns None.
        let text_item = ClipboardItem::new_string("hello".into());
        assert!(read_gpui_clipboard_image_as_png(&text_item).is_none());
    }

    #[test]
    fn wayland_data_control_error_classification() {
        let missing = arboard::Error::Unknown {
            description: "Missing required Wayland protocol: zwlr_data_control_manager_v1".into(),
        };
        assert_eq!(
            classify_arboard_error(&missing, true),
            ImageClipboardError::WaylandDataControlUnavailable
        );
        assert!(matches!(
            classify_arboard_error(&missing, false),
            ImageClipboardError::Failed(_)
        ));
        assert_eq!(
            classify_arboard_error(&arboard::Error::ClipboardNotSupported, true),
            ImageClipboardError::WaylandDataControlUnavailable
        );
    }

    #[test]
    fn save_png_to_file_writes_valid_png_and_rejects_bad_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("remote-image.png");
        let png = sample_png(4, 4);
        save_png_to_file(&path, &png).expect("save png");
        assert_eq!(std::fs::read(&path).expect("read back"), png);

        let bad_path = dir.path().join("bad.png");
        assert!(save_png_to_file(&bad_path, b"not png").is_err());
        assert!(!bad_path.exists());
    }

    #[test]
    fn raw_hash_matches_identical_and_differs_on_changed_without_decoding() {
        // Non-decodable raw bytes prove gpui_clipboard_image_raw_hash never decodes.
        let raw_a = b"not-a-valid-png-payload-A".to_vec();
        let raw_b = b"not-a-valid-png-payload-B".to_vec();
        let item_a1 = ClipboardItem::new_image(&gpui::Image::from_bytes(
            GpuiImageFormat::Png,
            raw_a.clone(),
        ));
        let item_a2 = ClipboardItem::new_image(&gpui::Image::from_bytes(
            GpuiImageFormat::Png,
            raw_a.clone(),
        ));
        let item_b =
            ClipboardItem::new_image(&gpui::Image::from_bytes(GpuiImageFormat::Png, raw_b));
        let item_bmp =
            ClipboardItem::new_image(&gpui::Image::from_bytes(GpuiImageFormat::Bmp, raw_a));

        let hash_a1 = gpui_clipboard_image_raw_hash(&item_a1).expect("raw hash present");
        let hash_a2 = gpui_clipboard_image_raw_hash(&item_a2).expect("raw hash present");
        let hash_b = gpui_clipboard_image_raw_hash(&item_b).expect("raw hash present");
        let hash_bmp = gpui_clipboard_image_raw_hash(&item_bmp).expect("raw hash present");

        assert_eq!(hash_a1, hash_a2);
        assert_ne!(hash_a1, hash_b);
        assert_ne!(hash_a1, hash_bmp, "format must be included in raw hash");

        // Text-only or empty image items yield None.
        assert!(gpui_clipboard_image_raw_hash(&ClipboardItem::new_string("hi".into())).is_none());
        let empty =
            ClipboardItem::new_image(&gpui::Image::from_bytes(GpuiImageFormat::Png, Vec::new()));
        assert!(gpui_clipboard_image_raw_hash(&empty).is_none());
    }

    #[test]
    fn corrupt_image_bytes_fail_cleanly_without_panicking() {
        let mut bad_png = PNG_SIGNATURE.to_vec();
        bad_png.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', 0xFF, 0xFF]);

        let payloads: &[(GpuiImageFormat, &[u8])] = &[
            (GpuiImageFormat::Png, &bad_png),
            (GpuiImageFormat::Png, b"\x89PNG\r\n\x1a\n"),
            (GpuiImageFormat::Bmp, b"BM\x00\x00\xFF\xFF\xFF\xFF"),
            (GpuiImageFormat::Jpeg, b"\xFF\xD8\xFF\xE0\x00\x01corrupt"),
            (GpuiImageFormat::Webp, b"RIFF\x10\x00\x00\x00WEBPcorrupt"),
            (GpuiImageFormat::Gif, b"GIF89a\x00\x00\x00\x00\xFF"),
        ];

        assert!(decode_png_to_rgba8(&bad_png).is_err());
        assert!(decode_png_to_rgba8(b"\x89PNG\r\n\x1a\n").is_err());

        for &(fmt, bytes) in payloads {
            let item = ClipboardItem::new_image(&gpui::Image::from_bytes(fmt, bytes.to_vec()));
            assert!(
                read_gpui_clipboard_image_as_png(&item).is_none(),
                "corrupt {fmt:?} payload must return None cleanly"
            );
        }
    }

    #[test]
    fn max_image_bytes_accommodates_worst_case_8_4_mpx_png() {
        assert_eq!(MAX_IMAGE_SIDE, 4096);
        assert_eq!(MAX_IMAGE_PIXELS, 8_388_608);
        assert_eq!(MAX_IMAGE_BYTES, 36 * 1024 * 1024);
        // Worst-case 4096x2048 32bpp RGBA8 (~33.55 MiB) plus PNG filter/zlib framing overhead.
        let raw_rgba = (MAX_IMAGE_PIXELS as usize) * 4;
        assert!(MAX_IMAGE_BYTES > raw_rgba + 1024 * 1024);
    }
}
