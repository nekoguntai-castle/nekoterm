//! UI-free inline terminal graphics parser, decoder, and bounded per-pane image store.
//!
//! Supports:
//! * **Kitty Graphics Protocol** (`APC G <k=v,...>;<base64> ST`): direct inline transmission
//!   (`t=d`) ONLY (`t=f`, `t=t`, `t=s` are strictly refused so a remote host can never probe,
//!   exfiltrate, or delete local files), formats `f=32` (RGBA), `f=24` (RGB), `f=100` (PNG),
//!   chunked transfers (`m=1`/`m=0`), delete actions (`a=d`), and query/transmit/put
//!   (`a=q`/`a=t`/`a=T`/`a=p`).
//! * **iTerm2 Inline Images** (`OSC 1337 ; File=<args>:<base64> BEL/ST`): requires `inline=1`,
//!   respects `width`/`height` (`N` cells, `Npx`, `N%`, `auto`) and `preserveAspectRatio`.
//! * **Sixel Graphics** (`DCS P1;P2;P3 q <data> ST`): RLE (`!count char`), RGB (`#n;2;r;g;b`) and
//!   HLS (`#n;1;h;l;s`) color registers, raster attributes (`"Pan;Pad;Ph;Pv`), `$` CR, `-` LF.
//!
//! All untrusted dimensions, encoded payloads, pixel counts, per-pane cache bytes, and placement
//! counts are strictly bounded.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use std::collections::{HashMap, VecDeque};

/// Maximum encoded payload accepted for a single image (16 MiB).
pub const MAX_IMAGE_ENCODED_BYTES: usize = 16 * 1024 * 1024;
/// Maximum decoded image width or height in pixels.
pub const MAX_IMAGE_DIM: u32 = 4096;
/// Maximum decoded pixels per image (~16 MiB RGBA).
pub const MAX_IMAGE_PIXELS: u64 = 4_000_000;
/// Maximum decoded RGBA cache memory per terminal pane (64 MiB).
pub const MAX_PANE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum decoded images retained per terminal pane.
pub const MAX_IMAGES: usize = 128;
/// Fixed per-image overhead floor charged against [`MAX_PANE_IMAGE_BYTES`].
pub const IMAGE_OVERHEAD_BYTES: usize = 256;
/// Maximum active placements retained per terminal pane.
pub const MAX_PLACEMENTS: usize = 64;

const MAX_PENDING_TRANSFERS: usize = 4;
const MAX_GRID_COLS: u16 = 500;
const MAX_GRID_ROWS: u16 = 200;
const MAX_SIXEL_REGISTERS: usize = 1024;
const MAX_SIXEL_PARAMS: usize = 8;
const MAX_SIXEL_DRAWN_PIXELS: u64 = MAX_IMAGE_PIXELS * 4;

pub type ImageId = u64;

/// A decoded inline image stored in RGBA8 pixel order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub id: ImageId,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// A placement of an image anchored to an absolute scrollback line and column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub placement_id: u64,
    pub image_id: ImageId,
    pub kitty_image_id: Option<u32>,
    pub kitty_placement_id: Option<u32>,
    /// Absolute stable scrollback line (`Grid::scrolled_lines() + cursor_line`) of the top row.
    pub anchor_line: i64,
    pub anchor_col: u32,
    pub cols: u16,
    pub rows: u16,
    pub offset_x: u16,
    pub offset_y: u16,
    pub z_index: i32,
    pub alt_screen: bool,
}

impl Placement {
    /// Last scrollback line covered by this placement.
    pub fn bottom_line(&self) -> i64 {
        self.anchor_line
            .saturating_add(i64::from(self.rows.saturating_sub(1)))
    }
}

/// Cursor and grid information supplied when applying a graphics event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacementCursor {
    pub line_id: i64,
    pub screen_top_line: i64,
    pub col: u32,
    pub screen_cols: u16,
    pub screen_rows: u16,
    pub cell_w_px: u16,
    pub cell_h_px: u16,
    pub alt_screen: bool,
}

/// Result of applying a graphics event to [`GraphicsStore`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// How many lines downward the terminal cursor should advance (using `IND` `\x1bD`) so
    /// subsequent output lands below the image without overwriting it.
    pub move_cursor_down_rows: u16,
    /// Optional standard Kitty response (`OK` or `EINVAL`/`ENOENT`) when `q` permits.
    pub ack: Option<Vec<u8>>,
}

/// Parsed graphics command/image ready to be applied at the current emulator cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphicsEvent {
    Kitty(KittyCommand),
    ITerm2(ITerm2Image),
    Sixel(SixelGraphic),
}

// ---------------------------------------------------------------------------
// Kitty protocol types & parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyAction {
    Transmit,
    TransmitAndDisplay,
    Put,
    Delete,
    Query,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyMedium {
    Direct,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyFormat {
    Rgba32,
    Rgb24,
    Png,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyDelete {
    All { free: bool },
    ById { free: bool },
    AtCursor { free: bool },
    AtCell { x: u32, y: u32, free: bool },
    AtRow { y: u32, free: bool },
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittyCommand {
    pub action: Option<KittyAction>,
    pub medium: Option<KittyMedium>,
    pub format: Option<KittyFormat>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub image_id: Option<u32>,
    pub placement_id: Option<u32>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub offset_x: u16,
    pub offset_y: u16,
    pub z_index: i32,
    pub cursor_stay: bool,
    pub more: bool,
    pub quiet: u8,
    pub delete: Option<KittyDelete>,
    pub unsupported_compression: bool,
    pub payload_b64: Vec<u8>,
}

/// Parse an `APC G ... ST` body (after the leading `G`).
pub fn parse_kitty(raw: &[u8]) -> Option<KittyCommand> {
    let (ctrl, payload) = match memchr::memchr(b';', raw) {
        Some(idx) => (&raw[..idx], &raw[idx + 1..]),
        None => (raw, &[][..]),
    };
    if payload.len() > MAX_IMAGE_ENCODED_BYTES {
        return None;
    }

    let mut cmd = KittyCommand {
        action: None,
        medium: None,
        format: None,
        width: None,
        height: None,
        image_id: None,
        placement_id: None,
        cols: None,
        rows: None,
        offset_x: 0,
        offset_y: 0,
        z_index: 0,
        cursor_stay: false,
        more: false,
        quiet: 0,
        delete: None,
        unsupported_compression: false,
        payload_b64: Vec::new(),
    };
    let mut del_char: Option<u8> = None;
    let mut del_x: u32 = 0;
    let mut del_y: u32 = 0;

    if !ctrl.is_empty() {
        for part in ctrl.split(|&b| b == b',') {
            let Some(eq) = memchr::memchr(b'=', part) else {
                continue;
            };
            let key = &part[..eq];
            let val = &part[eq + 1..];
            match key {
                b"a" => {
                    cmd.action = match val {
                        b"t" => Some(KittyAction::Transmit),
                        b"T" => Some(KittyAction::TransmitAndDisplay),
                        b"p" => Some(KittyAction::Put),
                        b"d" => Some(KittyAction::Delete),
                        b"q" => Some(KittyAction::Query),
                        _ => return None,
                    };
                }
                b"t" => {
                    // SECURITY CRITICAL: only `t=d` (direct inline base64) is permitted.
                    // `t=f` (file), `t=t` (temp file), `t=s` (shared memory) are strictly refused.
                    // Sticky: a later `t=d` must never override an earlier `Refused` medium.
                    if cmd.medium != Some(KittyMedium::Refused) {
                        cmd.medium = Some(if val == b"d" {
                            KittyMedium::Direct
                        } else {
                            KittyMedium::Refused
                        });
                    }
                }
                b"f" => {
                    cmd.format = Some(match val {
                        b"32" => KittyFormat::Rgba32,
                        b"24" => KittyFormat::Rgb24,
                        b"100" => KittyFormat::Png,
                        _ => KittyFormat::Unsupported,
                    });
                }
                b"s" => cmd.width = parse_u32(val),
                b"v" => cmd.height = parse_u32(val),
                b"i" => cmd.image_id = parse_u32(val),
                b"p" => cmd.placement_id = parse_u32(val),
                b"c" => {
                    cmd.cols = parse_u32(val).map(|n| n.clamp(1, u32::from(MAX_GRID_COLS)) as u16)
                }
                b"r" => {
                    cmd.rows = parse_u32(val).map(|n| n.clamp(1, u32::from(MAX_GRID_ROWS)) as u16)
                }
                b"X" => cmd.offset_x = parse_u32(val).unwrap_or(0).min(512) as u16,
                b"Y" => cmd.offset_y = parse_u32(val).unwrap_or(0).min(512) as u16,
                b"z" => cmd.z_index = parse_i32(val).unwrap_or(0),
                b"C" => cmd.cursor_stay = val == b"1",
                b"m" => cmd.more = val == b"1",
                b"q" => cmd.quiet = parse_u32(val).unwrap_or(0).min(2) as u8,
                b"d" => del_char = val.first().copied(),
                b"x" => del_x = parse_u32(val).unwrap_or(0),
                b"y" => del_y = parse_u32(val).unwrap_or(0),
                b"o" if !val.is_empty() => cmd.unsupported_compression = true,
                _ => {}
            }
        }
    }

    if cmd.action == Some(KittyAction::Delete) {
        cmd.delete = Some(match del_char.unwrap_or(b'a') {
            b'a' => KittyDelete::All { free: false },
            b'A' => KittyDelete::All { free: true },
            b'i' => KittyDelete::ById { free: false },
            b'I' => KittyDelete::ById { free: true },
            b'c' => KittyDelete::AtCursor { free: false },
            b'C' => KittyDelete::AtCursor { free: true },
            b'p' => KittyDelete::AtCell {
                x: del_x,
                y: del_y,
                free: false,
            },
            b'P' => KittyDelete::AtCell {
                x: del_x,
                y: del_y,
                free: true,
            },
            b'y' => KittyDelete::AtRow {
                y: del_y,
                free: false,
            },
            b'Y' => KittyDelete::AtRow {
                y: del_y,
                free: true,
            },
            _ => KittyDelete::Other,
        });
    }

    if cmd.medium != Some(KittyMedium::Refused) {
        cmd.payload_b64 = payload.to_vec();
    }
    Some(cmd)
}

// ---------------------------------------------------------------------------
// iTerm2 OSC 1337 parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ITerm2Dim {
    Auto,
    Cells(u16),
    Pixels(u32),
    Percent(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ITerm2Image {
    pub width: ITerm2Dim,
    pub height: ITerm2Dim,
    pub preserve_aspect_ratio: bool,
    pub payload_b64: Vec<u8>,
}

fn parse_iterm2_dim(val: &[u8]) -> ITerm2Dim {
    if val.eq_ignore_ascii_case(b"auto") || val.is_empty() {
        return ITerm2Dim::Auto;
    }
    if let Some(px_raw) = val.strip_suffix(b"px") {
        return parse_u32(px_raw)
            .filter(|&n| n > 0)
            .map_or(ITerm2Dim::Auto, |n| ITerm2Dim::Pixels(n.min(MAX_IMAGE_DIM)));
    }
    if let Some(pct_raw) = val.strip_suffix(b"%") {
        return parse_u32(pct_raw)
            .filter(|&n| n > 0)
            .map_or(ITerm2Dim::Auto, |n| ITerm2Dim::Percent(n.min(100) as u8));
    }
    parse_u32(val)
        .filter(|&n| n > 0)
        .map_or(ITerm2Dim::Auto, |n| {
            ITerm2Dim::Cells(n.min(u32::from(MAX_GRID_COLS)) as u16)
        })
}

/// Parse an `OSC 1337 ; File=<args>:<base64>` body (after `1337;File=`).
pub fn parse_iterm2(raw: &[u8]) -> Option<ITerm2Image> {
    let colon = memchr::memchr(b':', raw)?;
    let args = &raw[..colon];
    let payload = &raw[colon + 1..];
    if payload.is_empty() || payload.len() > MAX_IMAGE_ENCODED_BYTES {
        return None;
    }

    let mut inline = false;
    let mut width = ITerm2Dim::Auto;
    let mut height = ITerm2Dim::Auto;
    let mut preserve_aspect_ratio = true;

    for pair in args.split(|&b| b == b';') {
        let Some(eq) = memchr::memchr(b'=', pair) else {
            continue;
        };
        let key = &pair[..eq];
        let val = &pair[eq + 1..];
        match key {
            b"inline" => inline = val == b"1",
            b"width" => width = parse_iterm2_dim(val),
            b"height" => height = parse_iterm2_dim(val),
            b"preserveAspectRatio" => preserve_aspect_ratio = val != b"0",
            _ => {}
        }
    }

    // Ignore non-inline file downloads.
    if !inline {
        return None;
    }

    Some(ITerm2Image {
        width,
        height,
        preserve_aspect_ratio,
        payload_b64: payload.to_vec(),
    })
}

// ---------------------------------------------------------------------------
// Sixel parser & decoder
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SixelGraphic {
    pub bg_transparent: bool,
    pub data: Vec<u8>,
}

/// Parse a `DCS <params> q <data> ST` sequence.
pub fn parse_sixel(dcs_params: &[u8], data: &[u8]) -> Option<SixelGraphic> {
    if data.is_empty() || data.len() > MAX_IMAGE_ENCODED_BYTES {
        return None;
    }
    let mut p2 = 0u32;
    for (idx, part) in dcs_params.split(|&b| b == b';').enumerate() {
        if idx == 1 {
            p2 = parse_u32(part).unwrap_or(0);
            break;
        }
    }
    Some(SixelGraphic {
        bg_transparent: p2 == 1,
        data: data.to_vec(),
    })
}

fn default_sixel_palette() -> Vec<[u8; 4]> {
    let mut pal = vec![[0, 0, 0, 255]; 256];
    // Standard VT340 16-color defaults.
    let base: [[u8; 3]; 16] = [
        [0, 0, 0],
        [51, 51, 204],
        [204, 33, 33],
        [51, 204, 51],
        [204, 51, 204],
        [51, 204, 204],
        [204, 204, 51],
        [135, 135, 135],
        [66, 66, 66],
        [84, 84, 252],
        [252, 66, 66],
        [84, 252, 84],
        [252, 84, 252],
        [84, 252, 252],
        [252, 252, 84],
        [252, 252, 252],
    ];
    for (i, c) in base.iter().enumerate() {
        pal[i] = [c[0], c[1], c[2], 255];
    }
    // Fill 16..231 with 6x6x6 cube and 232..255 grayscale so unregistered indices stay sane.
    for r in 0..6u8 {
        for g in 0..6u8 {
            for b in 0..6u8 {
                let idx = 16 + (r as usize) * 36 + (g as usize) * 6 + (b as usize);
                pal[idx] = [r * 51, g * 51, b * 51, 255];
            }
        }
    }
    for i in 0..24u8 {
        let v = 8 + i * 10;
        pal[232 + i as usize] = [v, v, v, 255];
    }
    pal
}

/// Convert DEC Sixel HLS (`h`: 0..=360, `l`: 0..=100, `s`: 0..=100) to sRGB `(r, g, b)`.
fn sixel_hls_to_rgb(h: u32, l: u32, s: u32) -> [u8; 3] {
    let h = (h % 360) as f64;
    let l = (l.min(100) as f64) / 100.0;
    let s = (s.min(100) as f64) / 100.0;
    if s == 0.0 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return [v, v, v];
    }
    let m2 = if l <= 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let m1 = 2.0 * l - m2;
    let hue_to_c = |mut hue: f64| -> u8 {
        if hue < 0.0 {
            hue += 360.0;
        } else if hue >= 360.0 {
            hue -= 360.0;
        }
        let v = if hue < 60.0 {
            m1 + (m2 - m1) * hue / 60.0
        } else if hue < 180.0 {
            m2
        } else if hue < 240.0 {
            m1 + (m2 - m1) * (240.0 - hue) / 60.0
        } else {
            m1
        };
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    };
    // DEC Sixel HLS shifts hue by +120 degrees (0 = blue, 120 = red, 240 = green).
    [hue_to_c(h), hue_to_c(h - 120.0), hue_to_c(h + 120.0)]
}

fn read_sixel_params(data: &[u8], pos: &mut usize) -> Vec<u32> {
    let mut params = Vec::new();
    let mut cur: Option<u32> = None;
    let mut saw_semi = false;
    while *pos < data.len() {
        let b = data[*pos];
        if b.is_ascii_digit() {
            if params.len() < MAX_SIXEL_PARAMS {
                let d = u32::from(b - b'0');
                cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
            }
            *pos += 1;
        } else if b == b';' {
            if params.len() < MAX_SIXEL_PARAMS {
                params.push(cur.unwrap_or(0));
            }
            cur = None;
            saw_semi = true;
            *pos += 1;
        } else {
            break;
        }
    }
    if params.len() < MAX_SIXEL_PARAMS && (cur.is_some() || saw_semi) {
        params.push(cur.unwrap_or(0));
    }
    params
}

/// Decode Sixel bytes into `(width, height, rgba8)` strictly bounded by [`MAX_IMAGE_DIM`] and
/// [`MAX_IMAGE_PIXELS`].
pub fn decode_sixel(s: &SixelGraphic) -> Result<(u32, u32, Vec<u8>), &'static str> {
    let mut palette = default_sixel_palette();
    let mut color_idx: usize = 0;
    let mut x: u32 = 0;
    let mut y: u32 = 0;
    let mut max_x: u32 = 0;
    let mut max_y: u32 = 0;
    let mut raster_w: u32 = 0;
    let mut raster_h: u32 = 0;

    // Collect drawn spans `(x, y, count, sixel_bits, color)` in a first pass so we can validate
    // exact final dimensions against MAX_IMAGE_DIM and MAX_IMAGE_PIXELS before allocating RGBA!
    // Actually we can allocate dynamically or collect spans bounded by data.len().
    //Wait: a 1-pass sparse/bounded buffer vs 2-pass? Let's do a fast single pass into a dynamic
    // row-major buffer grown up to MAX_IMAGE_PIXELS, or 2-pass! Wait: Sixel data is <= 16 MiB and
    // color definitions can interleave with drawing, so a single pass storing `(x, y, bits, rgba)`
    // or a growable pixel buffer capped at MAX_IMAGE_PIXELS is super clean.
    // Even cleaner: 2-pass? In pass 1 we only scan `#` (palette mutations don't affect dims),
    // `"Pan;Pad;Ph;Pv` (raster dims), `!count char`, `$`, `-` to compute exact `(w, h)`!
    // Wait: why 2-pass? In pass 1 we know exact `(w, h)` in microseconds, reject > MAX_IMAGE_PIXELS
    // with ZERO pixel allocation, then allocate exact `w * h * 4` once and fill in pass 2!
    let data = &s.data;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        match b {
            b'"' => {
                let p = read_sixel_params(data, &mut i);
                if p.len() >= 4 {
                    raster_w = p[2].min(MAX_IMAGE_DIM);
                    raster_h = p[3].min(MAX_IMAGE_DIM);
                }
            }
            b'#' => {
                let _ = read_sixel_params(data, &mut i);
            }
            b'!' => {
                let p = read_sixel_params(data, &mut i);
                let count = p.first().copied().unwrap_or(1).max(1);
                if i < data.len() {
                    let ch = data[i];
                    i += 1;
                    if (0x3f..=0x7e).contains(&ch) {
                        let bits = ch - 0x3f;
                        if x < MAX_IMAGE_DIM && y < MAX_IMAGE_DIM {
                            let avail = MAX_IMAGE_DIM - x;
                            let step = count.min(avail);
                            if bits != 0 || !s.bg_transparent {
                                max_x = max_x.max(x + step);
                                max_y = max_y.max(band_bottom(y, bits));
                            }
                            x = x.saturating_add(step);
                        }
                    }
                }
            }
            b'$' => x = 0,
            b'-' => {
                x = 0;
                y = y.saturating_add(6);
            }
            0x3f..=0x7e => {
                let bits = b - 0x3f;
                if x < MAX_IMAGE_DIM && y < MAX_IMAGE_DIM {
                    if bits != 0 || !s.bg_transparent {
                        max_x = max_x.max(x + 1);
                        max_y = max_y.max(band_bottom(y, bits));
                    }
                    x += 1;
                }
            }
            _ => {}
        }
    }

    let w = max_x.max(raster_w).min(MAX_IMAGE_DIM);
    let h = max_y.max(raster_h).min(MAX_IMAGE_DIM);
    if w == 0 || h == 0 {
        return Err("empty sixel graphic");
    }
    if u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
        return Err("sixel dimensions exceed pixel limit");
    }

    let bg = if s.bg_transparent {
        [0, 0, 0, 0]
    } else {
        palette[0]
    };
    let total_px = (w as usize) * (h as usize);
    let mut rgba = vec![0u8; total_px * 4];
    if bg != [0, 0, 0, 0] {
        for px in rgba.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&bg);
        }
    }

    // Pass 2: rasterize into `rgba`, enforcing a strict pixel-write budget against `$` overdraw.
    let mut drawn_pixels: u64 = 0;
    x = 0;
    y = 0;
    i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        match b {
            b'"' => {
                let _ = read_sixel_params(data, &mut i);
            }
            b'#' => {
                let p = read_sixel_params(data, &mut i);
                if let Some(&reg) = p.first() {
                    let reg = (reg as usize) % MAX_SIXEL_REGISTERS;
                    if reg >= palette.len() {
                        palette.resize(reg + 1, [0, 0, 0, 255]);
                    }
                    color_idx = reg;
                    if p.len() >= 5 {
                        let rgb = match p[1] {
                            2 => [
                                ((p[2].min(100) * 255 + 50) / 100) as u8,
                                ((p[3].min(100) * 255 + 50) / 100) as u8,
                                ((p[4].min(100) * 255 + 50) / 100) as u8,
                            ],
                            1 => sixel_hls_to_rgb(p[2], p[3], p[4]),
                            _ => [palette[reg][0], palette[reg][1], palette[reg][2]],
                        };
                        palette[reg] = [rgb[0], rgb[1], rgb[2], 255];
                    }
                }
            }
            b'!' => {
                let p = read_sixel_params(data, &mut i);
                let count = p.first().copied().unwrap_or(1).max(1);
                if i < data.len() {
                    let ch = data[i];
                    i += 1;
                    if (0x3f..=0x7e).contains(&ch) {
                        let bits = ch - 0x3f;
                        let draw = count.min(w.saturating_sub(x));
                        if bits != 0 && y < h && draw > 0 {
                            let rows_in_band = sixel_band_rows(h, y, bits);
                            drawn_pixels =
                                drawn_pixels.saturating_add(u64::from(draw) * rows_in_band);
                            if drawn_pixels > MAX_SIXEL_DRAWN_PIXELS {
                                return Err("sixel overdraw exceeds pixel write budget");
                            }
                            let col_rgba = palette[color_idx];
                            paint_sixel_span(&mut rgba, w, h, x, y, draw, bits, col_rgba);
                        }
                        x = x.saturating_add(count).min(MAX_IMAGE_DIM);
                    }
                }
            }
            b'$' => x = 0,
            b'-' => {
                x = 0;
                y = y.saturating_add(6);
            }
            0x3f..=0x7e => {
                let bits = b - 0x3f;
                if bits != 0 && x < w && y < h {
                    let rows_in_band = sixel_band_rows(h, y, bits);
                    drawn_pixels = drawn_pixels.saturating_add(rows_in_band);
                    if drawn_pixels > MAX_SIXEL_DRAWN_PIXELS {
                        return Err("sixel overdraw exceeds pixel write budget");
                    }
                    let col_rgba = palette[color_idx];
                    paint_sixel_span(&mut rgba, w, h, x, y, 1, bits, col_rgba);
                }
                x = x.saturating_add(1).min(MAX_IMAGE_DIM);
            }
            _ => {}
        }
    }

    Ok((w, h, rgba))
}

fn sixel_band_rows(h: u32, y: u32, bits: u8) -> u64 {
    let mut count = 0u64;
    for bit in 0..6u32 {
        if (bits & (1 << bit)) != 0 && y + bit < h {
            count += 1;
        }
    }
    count
}

fn band_bottom(y: u32, bits: u8) -> u32 {
    if bits == 0 {
        return y.saturating_add(6).min(MAX_IMAGE_DIM);
    }
    let highest_bit = 7 - bits.leading_zeros();
    y.saturating_add(highest_bit + 1).min(MAX_IMAGE_DIM)
}

#[allow(clippy::too_many_arguments)]
fn paint_sixel_span(
    rgba: &mut [u8],
    w: u32,
    h: u32,
    x: u32,
    y: u32,
    count: u32,
    bits: u8,
    color: [u8; 4],
) {
    for bit in 0..6u32 {
        if (bits & (1 << bit)) == 0 {
            continue;
        }
        let py = y + bit;
        if py >= h {
            break;
        }
        let row_start = (py as usize) * (w as usize) * 4;
        for dx in 0..count {
            let px = x + dx;
            if px >= w {
                break;
            }
            let off = row_start + (px as usize) * 4;
            rgba[off..off + 4].copy_from_slice(&color);
        }
    }
}

// ---------------------------------------------------------------------------
// Image decoding helpers
// ---------------------------------------------------------------------------

fn decode_base64_bounded(raw: &[u8]) -> Result<Vec<u8>, &'static str> {
    if raw.len() > MAX_IMAGE_ENCODED_BYTES {
        return Err("encoded payload exceeds limit");
    }
    let mut clean = Vec::with_capacity(raw.len());
    for &b in raw {
        if !b.is_ascii_whitespace() {
            clean.push(b);
        }
    }
    BASE64.decode(&clean).map_err(|_| "invalid base64 payload")
}

fn decode_encoded_image(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), &'static str> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_ENCODED_BYTES {
        return Err("image payload empty or too large");
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_PIXELS * 4 + 4 * 1024 * 1024);

    let mut dim_reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "unknown image format")?;
    dim_reader.limits(limits.clone());
    let (w, h) = dim_reader
        .into_dimensions()
        .map_err(|_| "invalid image header")?;
    if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
        return Err("image dimensions out of bounds");
    }
    if u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
        return Err("image exceeds maximum pixel count");
    }

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "unknown image format")?;
    reader.limits(limits);
    let img = reader.decode().map_err(|_| "image decode failed")?;
    let rgba = img.into_rgba8();
    let (rw, rh) = rgba.dimensions();
    if rw == 0
        || rh == 0
        || rw > MAX_IMAGE_DIM
        || rh > MAX_IMAGE_DIM
        || u64::from(rw) * u64::from(rh) > MAX_IMAGE_PIXELS
    {
        return Err("decoded image dimensions out of bounds");
    }
    Ok((rw, rh, rgba.into_raw()))
}

fn decode_kitty_pixels(
    format: KittyFormat,
    width: Option<u32>,
    height: Option<u32>,
    raw: &[u8],
) -> Result<(u32, u32, Vec<u8>), &'static str> {
    match format {
        KittyFormat::Png => decode_encoded_image(raw),
        KittyFormat::Rgba32 => {
            let (w, h) = validate_raw_dims(width, height)?;
            let expected = (w as usize) * (h as usize) * 4;
            if raw.len() != expected {
                return Err("RGBA payload length mismatch");
            }
            Ok((w, h, raw.to_vec()))
        }
        KittyFormat::Rgb24 => {
            let (w, h) = validate_raw_dims(width, height)?;
            let expected = (w as usize) * (h as usize) * 3;
            if raw.len() != expected {
                return Err("RGB payload length mismatch");
            }
            let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for rgb in raw.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            Ok((w, h, rgba))
        }
        KittyFormat::Unsupported => Err("unsupported pixel format"),
    }
}

fn validate_raw_dims(width: Option<u32>, height: Option<u32>) -> Result<(u32, u32), &'static str> {
    let w = width
        .filter(|&n| n > 0 && n <= MAX_IMAGE_DIM)
        .ok_or("invalid width")?;
    let h = height
        .filter(|&n| n > 0 && n <= MAX_IMAGE_DIM)
        .ok_or("invalid height")?;
    if u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
        return Err("pixel count exceeds limit");
    }
    Ok((w, h))
}

fn cells_for_image(
    px_w: u32,
    px_h: u32,
    req_cols: Option<u16>,
    req_rows: Option<u16>,
    cell_w_px: u16,
    cell_h_px: u16,
) -> (u16, u16) {
    let cw = f64::from(cell_w_px.max(1));
    let ch = f64::from(cell_h_px.max(1));
    match (req_cols, req_rows) {
        (Some(c), Some(r)) => (c.clamp(1, MAX_GRID_COLS), r.clamp(1, MAX_GRID_ROWS)),
        (Some(c), None) => {
            let c = c.clamp(1, MAX_GRID_COLS);
            let target_px_w = f64::from(c) * cw;
            let target_px_h = target_px_w * f64::from(px_h) / f64::from(px_w.max(1));
            let r = (target_px_h / ch)
                .ceil()
                .clamp(1.0, f64::from(MAX_GRID_ROWS)) as u16;
            (c, r)
        }
        (None, Some(r)) => {
            let r = r.clamp(1, MAX_GRID_ROWS);
            let target_px_h = f64::from(r) * ch;
            let target_px_w = target_px_h * f64::from(px_w) / f64::from(px_h.max(1));
            let c = (target_px_w / cw)
                .ceil()
                .clamp(1.0, f64::from(MAX_GRID_COLS)) as u16;
            (c, r)
        }
        (None, None) => {
            let c = (f64::from(px_w) / cw)
                .ceil()
                .clamp(1.0, f64::from(MAX_GRID_COLS)) as u16;
            let r = (f64::from(px_h) / ch)
                .ceil()
                .clamp(1.0, f64::from(MAX_GRID_ROWS)) as u16;
            (c, r)
        }
    }
}

fn iterm2_cells(img: &ITerm2Image, px_w: u32, px_h: u32, cur: PlacementCursor) -> (u16, u16) {
    let cw = f64::from(cur.cell_w_px.max(1));
    let ch = f64::from(cur.cell_h_px.max(1));
    let resolve_dim = |d: ITerm2Dim, screen: u16, cell_px: f64| -> Option<u16> {
        match d {
            ITerm2Dim::Auto => None,
            ITerm2Dim::Cells(c) => Some(c.clamp(1, MAX_GRID_COLS)),
            ITerm2Dim::Pixels(p) => Some(
                (f64::from(p) / cell_px)
                    .ceil()
                    .clamp(1.0, f64::from(MAX_GRID_COLS)) as u16,
            ),
            ITerm2Dim::Percent(pct) => {
                let cells = (f64::from(screen.max(1)) * f64::from(pct) / 100.0).round();
                Some(cells.clamp(1.0, f64::from(MAX_GRID_COLS)) as u16)
            }
        }
    };
    let c_opt = resolve_dim(img.width, cur.screen_cols, cw);
    let r_opt = resolve_dim(img.height, cur.screen_rows, ch);
    if !img.preserve_aspect_ratio
        && let (Some(c), Some(r)) = (c_opt, r_opt)
    {
        return (c, r.min(MAX_GRID_ROWS));
    }
    if let (Some(c), Some(r)) = (c_opt, r_opt) {
        // Fit inside c x r while preserving aspect ratio.
        let box_w = f64::from(c) * cw;
        let box_h = f64::from(r) * ch;
        let scale = (box_w / f64::from(px_w.max(1))).min(box_h / f64::from(px_h.max(1)));
        let fit_c = ((f64::from(px_w) * scale) / cw)
            .ceil()
            .clamp(1.0, f64::from(c)) as u16;
        let fit_r = ((f64::from(px_h) * scale) / ch)
            .ceil()
            .clamp(1.0, f64::from(r)) as u16;
        return (fit_c, fit_r.min(MAX_GRID_ROWS));
    }
    cells_for_image(px_w, px_h, c_opt, r_opt, cur.cell_w_px, cur.cell_h_px)
}

// ---------------------------------------------------------------------------
// GraphicsStore
// ---------------------------------------------------------------------------

/// Result of assembling a Kitty graphics command (single-chunk or multi-chunk continuation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KittyAssembly {
    /// Intermediate chunk (`m=1`) buffered; nothing to apply yet.
    Buffered,
    /// Chunked transfer failed; emit this outcome without touching `Term`.
    Failed(ApplyOutcome),
    /// Complete Kitty command ready for lock-free decoding.
    Complete(KittyCommand),
}

/// A graphics event whose heavy base64/pixel decoding has already completed without locks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedGraphics {
    Outcome(ApplyOutcome),
    KittyPut(KittyCommand),
    KittyDelete {
        delete: Option<KittyDelete>,
        image_id: Option<u32>,
        placement_id: Option<u32>,
    },
    KittyStore {
        action: KittyAction,
        cmd: KittyCommand,
        decoded: (u32, u32, Vec<u8>),
    },
    ITerm2 {
        img: ITerm2Image,
        decoded: (u32, u32, Vec<u8>),
    },
    Sixel {
        decoded: (u32, u32, Vec<u8>),
    },
}

/// Decode a complete Kitty command (base64 + PNG/RGB/RGBA) without holding any locks.
pub fn decode_prepared_kitty(mut cmd: KittyCommand) -> Option<PreparedGraphics> {
    let action = cmd.action.unwrap_or(KittyAction::TransmitAndDisplay);
    if action == KittyAction::Delete {
        return Some(PreparedGraphics::KittyDelete {
            delete: cmd.delete,
            image_id: cmd.image_id,
            placement_id: cmd.placement_id,
        });
    }

    let is_query = action == KittyAction::Query;
    if cmd.medium == Some(KittyMedium::Refused) {
        return Some(PreparedGraphics::Outcome(ApplyOutcome {
            move_cursor_down_rows: 0,
            ack: kitty_ack(
                cmd.image_id,
                cmd.quiet,
                is_query,
                Err("EINVAL:unsupported medium"),
            ),
        }));
    }
    if cmd.unsupported_compression {
        return Some(PreparedGraphics::Outcome(ApplyOutcome {
            move_cursor_down_rows: 0,
            ack: kitty_ack(
                cmd.image_id,
                cmd.quiet,
                is_query,
                Err("EINVAL:unsupported compression"),
            ),
        }));
    }

    if is_query {
        let format = cmd.format.unwrap_or(KittyFormat::Rgba32);
        let res = decode_base64_bounded(&cmd.payload_b64)
            .and_then(|raw| decode_kitty_pixels(format, cmd.width, cmd.height, &raw).map(|_| ()));
        return Some(PreparedGraphics::Outcome(ApplyOutcome {
            move_cursor_down_rows: 0,
            ack: kitty_ack(cmd.image_id, cmd.quiet, true, res),
        }));
    }

    if action == KittyAction::Put {
        return Some(PreparedGraphics::KittyPut(cmd));
    }

    // Transmit-only without an image_id can never be placed via `a=p`; drop before decoding.
    if action == KittyAction::Transmit && cmd.image_id.is_none() {
        return Some(PreparedGraphics::Outcome(ApplyOutcome {
            move_cursor_down_rows: 0,
            ack: kitty_ack(None, cmd.quiet, false, Err("EINVAL:missing id")),
        }));
    }

    let format = cmd.format.unwrap_or(KittyFormat::Rgba32);
    let payload_b64 = std::mem::take(&mut cmd.payload_b64);
    let decoded = decode_base64_bounded(&payload_b64)
        .and_then(|raw| decode_kitty_pixels(format, cmd.width, cmd.height, &raw));
    match decoded {
        Ok(decoded) => Some(PreparedGraphics::KittyStore {
            action,
            cmd,
            decoded,
        }),
        Err(reason) => Some(PreparedGraphics::Outcome(ApplyOutcome {
            move_cursor_down_rows: 0,
            ack: kitty_ack(cmd.image_id, cmd.quiet, false, Err(reason)),
        })),
    }
}

/// Decode a non-chunked graphics event (iTerm2, Sixel, or single-chunk Kitty) without holding locks.
pub fn decode_prepared_graphics(ev: GraphicsEvent) -> Option<PreparedGraphics> {
    match ev {
        GraphicsEvent::Kitty(cmd) => decode_prepared_kitty(cmd),
        GraphicsEvent::ITerm2(mut img) => {
            let payload_b64 = std::mem::take(&mut img.payload_b64);
            let raw = decode_base64_bounded(&payload_b64).ok()?;
            let decoded = decode_encoded_image(&raw).ok()?;
            Some(PreparedGraphics::ITerm2 { img, decoded })
        }
        GraphicsEvent::Sixel(sixel) => {
            let decoded = decode_sixel(&sixel).ok()?;
            Some(PreparedGraphics::Sixel { decoded })
        }
    }
}

struct StoredImage {
    image: DecodedImage,
    kitty_id: Option<u32>,
    last_used: u64,
}

struct PendingKitty {
    transfer_key: u32,
    header: KittyCommand,
    payload_b64: Vec<u8>,
    rejected: bool,
}

/// Per-pane store of decoded inline images and scrollback-anchored placements.
pub struct GraphicsStore {
    next_image_id: ImageId,
    next_placement_id: u64,
    use_tick: u64,
    generation: u64,
    epoch: u64,
    alt_screen_epoch: u64,
    last_alt_screen: bool,
    total_bytes: usize,
    images: HashMap<ImageId, StoredImage>,
    kitty_index: HashMap<u32, ImageId>,
    placements: Vec<Placement>,
    pending_kitty: VecDeque<PendingKitty>,
    active_kitty_transfer: Option<u32>,
}

impl Default for GraphicsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphicsStore {
    pub fn new() -> Self {
        Self {
            next_image_id: 1,
            next_placement_id: 1,
            use_tick: 0,
            generation: 1,
            epoch: 0,
            alt_screen_epoch: 0,
            last_alt_screen: false,
            total_bytes: 0,
            images: HashMap::new(),
            kitty_index: HashMap::new(),
            placements: Vec::new(),
            pending_kitty: VecDeque::new(),
            active_kitty_transfer: None,
        }
    }

    /// Monotonic counter bumped whenever images or placements change.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn alt_screen_epoch(&self) -> u64 {
        self.alt_screen_epoch
    }

    pub fn last_alt_screen(&self) -> bool {
        self.last_alt_screen
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    pub fn image(&self, id: ImageId) -> Option<&DecodedImage> {
        self.images.get(&id).map(|s| &s.image)
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn contains_image(&self, id: ImageId) -> bool {
        self.images.contains_key(&id)
    }

    pub fn clear(&mut self) {
        if !self.images.is_empty()
            || !self.placements.is_empty()
            || !self.pending_kitty.is_empty()
            || self.active_kitty_transfer.is_some()
        {
            self.images.clear();
            self.kitty_index.clear();
            self.placements.clear();
            self.pending_kitty.clear();
            self.active_kitty_transfer = None;
            self.total_bytes = 0;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn has_pending_kitty(&self) -> bool {
        !self.pending_kitty.is_empty()
    }

    /// Synchronize with the terminal grid's epoch, alternate-screen state, and oldest scrollback
    /// line. Evicts placements scrolled past history, clears alt-screen placements on exit or
    /// `alt_screen_epoch` advance, and clears everything on terminal reset (`epoch` advance).
    /// Monotonic: stale snapshots with `epoch < self.epoch` are ignored.
    pub fn sync(
        &mut self,
        epoch: u64,
        alt_screen: bool,
        alt_screen_epoch: u64,
        oldest_line_id: i64,
    ) {
        if epoch < self.epoch {
            return;
        }
        if epoch > self.epoch {
            self.epoch = epoch;
            self.last_alt_screen = alt_screen;
            self.alt_screen_epoch = self.alt_screen_epoch.max(alt_screen_epoch);
            self.clear();
            return;
        }
        let alt_swapped = alt_screen_epoch > self.alt_screen_epoch;
        if alt_swapped {
            self.alt_screen_epoch = alt_screen_epoch;
        }
        if alt_swapped || (self.last_alt_screen && !alt_screen) {
            self.clear_alt_placements();
        }
        self.last_alt_screen = alt_screen;
        if !alt_screen {
            self.trim_before(oldest_line_id);
        }
    }

    /// Clear all alternate-screen placements and prune images that only those placements referenced.
    pub fn clear_alt_placements(&mut self) {
        let candidates: Vec<ImageId> = self
            .placements
            .iter()
            .filter(|p| p.alt_screen)
            .map(|p| p.image_id)
            .collect();
        if candidates.is_empty() {
            return;
        }
        self.placements.retain(|p| !p.alt_screen);
        self.prune_candidates(&candidates, true);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Distinct `anchor_line` values currently used by primary-screen placements.
    pub fn primary_anchor_lines(&self) -> Vec<i64> {
        let mut lines: Vec<i64> = self
            .placements
            .iter()
            .filter(|p| !p.alt_screen)
            .map(|p| p.anchor_line)
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    /// Remap primary-screen placement `anchor_line` values after a resize. Returning `None` drops
    /// the placement and prunes its image if no longer referenced.
    pub fn remap_primary_anchors(&mut self, mut map: impl FnMut(i64) -> Option<i64>) {
        if !self.placements.iter().any(|p| !p.alt_screen) {
            return;
        }
        let mut changed = false;
        let mut candidates = Vec::new();
        let mut kept = Vec::with_capacity(self.placements.len());
        for mut p in self.placements.drain(..) {
            if p.alt_screen {
                kept.push(p);
                continue;
            }
            match map(p.anchor_line) {
                Some(new_line) => {
                    if new_line != p.anchor_line {
                        p.anchor_line = new_line;
                        changed = true;
                    }
                    kept.push(p);
                }
                None => {
                    candidates.push(p.image_id);
                    changed = true;
                }
            }
        }
        self.placements = kept;
        if !candidates.is_empty() {
            self.prune_candidates(&candidates, true);
        }
        if changed {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Evict primary-screen placements whose bottom row scrolled above `oldest_line_id`.
    pub fn trim_before(&mut self, oldest_line_id: i64) {
        let candidates: Vec<ImageId> = self
            .placements
            .iter()
            .filter(|p| !p.alt_screen && p.bottom_line() < oldest_line_id)
            .map(|p| p.image_id)
            .collect();
        if candidates.is_empty() {
            return;
        }
        self.placements
            .retain(|p| p.alt_screen || p.bottom_line() >= oldest_line_id);
        self.prune_candidates(&candidates, true);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Visible placements intersecting `[first_line_id, first_line_id + screen_rows - 1]` for the
    /// active screen (`alt_screen`), sorted by `(z_index, placement_id)`.
    pub fn visible_placements(
        &self,
        first_line_id: i64,
        screen_rows: usize,
        alt_screen: bool,
    ) -> Vec<(Placement, u32, u32)> {
        if screen_rows == 0 {
            return Vec::new();
        }
        let last_line_id = first_line_id.saturating_add(screen_rows as i64 - 1);
        let mut out: Vec<(Placement, u32, u32)> = self
            .placements
            .iter()
            .filter(|p| {
                p.alt_screen == alt_screen
                    && p.bottom_line() >= first_line_id
                    && p.anchor_line <= last_line_id
            })
            .filter_map(|p| {
                let img = self.images.get(&p.image_id)?;
                Some((*p, img.image.width, img.image.height))
            })
            .collect();
        out.sort_by_key(|(p, _, _)| (p.z_index, p.placement_id));
        out
    }

    /// Process a parsed graphics event at the current cursor position.
    pub fn apply(&mut self, ev: GraphicsEvent, cur: PlacementCursor) -> ApplyOutcome {
        match ev {
            GraphicsEvent::Kitty(cmd) => match self.assemble_kitty_chunk(cmd) {
                KittyAssembly::Buffered => ApplyOutcome::default(),
                KittyAssembly::Failed(out) => out,
                KittyAssembly::Complete(full) => match decode_prepared_kitty(full) {
                    Some(prep) => self.apply_prepared(prep, cur),
                    None => ApplyOutcome::default(),
                },
            },
            other => match decode_prepared_graphics(other) {
                Some(prep) => self.apply_prepared(prep, cur),
                None => ApplyOutcome::default(),
            },
        }
    }

    /// Assemble a Kitty chunked transfer (`m=1` / `m=0`), matching continuations that omit `i=`.
    pub fn assemble_kitty_chunk(&mut self, mut cmd: KittyCommand) -> KittyAssembly {
        let transfer_key = if cmd.image_id.is_none() && cmd.action.is_none() {
            self.active_kitty_transfer.unwrap_or(0)
        } else {
            cmd.image_id.unwrap_or(0)
        };
        if cmd.more {
            self.push_kitty_chunk(transfer_key, cmd);
            return KittyAssembly::Buffered;
        }

        // Final chunk (or single-chunk command): merge with any pending chunked transfer.
        if let Some(idx) = self
            .pending_kitty
            .iter()
            .position(|p| p.transfer_key == transfer_key)
            && let Some(mut pending) = self.pending_kitty.remove(idx)
        {
            if self.active_kitty_transfer == Some(transfer_key) {
                self.active_kitty_transfer = None;
            }
            let quiet = cmd.quiet.max(pending.header.quiet);
            let kitty_id = pending.header.image_id.or(cmd.image_id);
            if pending.rejected
                || cmd.medium == Some(KittyMedium::Refused)
                || pending
                    .payload_b64
                    .len()
                    .saturating_add(cmd.payload_b64.len())
                    > MAX_IMAGE_ENCODED_BYTES
            {
                return KittyAssembly::Failed(ApplyOutcome {
                    move_cursor_down_rows: 0,
                    ack: kitty_ack(
                        kitty_id,
                        quiet,
                        false,
                        Err("EINVAL:invalid chunked transfer"),
                    ),
                });
            }
            pending.payload_b64.extend_from_slice(&cmd.payload_b64);
            pending.header.payload_b64 = pending.payload_b64;
            pending.header.more = false;
            pending.header.quiet = quiet;
            cmd = pending.header;
        }

        KittyAssembly::Complete(cmd)
    }

    /// Commit an already-decoded [`PreparedGraphics`] event into the store at `cur`.
    pub fn apply_prepared(&mut self, ev: PreparedGraphics, cur: PlacementCursor) -> ApplyOutcome {
        match ev {
            PreparedGraphics::Outcome(out) => out,
            PreparedGraphics::KittyDelete {
                delete,
                image_id,
                placement_id,
            } => {
                self.apply_kitty_delete(delete, image_id, placement_id, cur);
                ApplyOutcome::default()
            }
            PreparedGraphics::KittyPut(cmd) => {
                let Some(kid) = cmd.image_id else {
                    return ApplyOutcome {
                        move_cursor_down_rows: 0,
                        ack: kitty_ack(None, cmd.quiet, false, Err("EINVAL:missing id")),
                    };
                };
                let Some(&internal_id) = self.kitty_index.get(&kid) else {
                    return ApplyOutcome {
                        move_cursor_down_rows: 0,
                        ack: kitty_ack(Some(kid), cmd.quiet, false, Err("ENOENT:image not found")),
                    };
                };
                let Some(img) = self.images.get_mut(&internal_id) else {
                    return ApplyOutcome {
                        move_cursor_down_rows: 0,
                        ack: kitty_ack(Some(kid), cmd.quiet, false, Err("ENOENT:image not found")),
                    };
                };
                self.use_tick += 1;
                img.last_used = self.use_tick;
                let (px_w, px_h) = (img.image.width, img.image.height);
                let (cols, rows) =
                    cells_for_image(px_w, px_h, cmd.cols, cmd.rows, cur.cell_w_px, cur.cell_h_px);
                self.insert_placement(Placement {
                    placement_id: 0,
                    image_id: internal_id,
                    kitty_image_id: Some(kid),
                    kitty_placement_id: cmd.placement_id,
                    anchor_line: cur.line_id,
                    anchor_col: cur.col,
                    cols,
                    rows,
                    offset_x: cmd.offset_x,
                    offset_y: cmd.offset_y,
                    z_index: cmd.z_index,
                    alt_screen: cur.alt_screen,
                });
                ApplyOutcome {
                    move_cursor_down_rows: if cmd.cursor_stay {
                        0
                    } else {
                        rows.saturating_sub(1)
                    },
                    ack: kitty_ack(Some(kid), cmd.quiet, false, Ok(())),
                }
            }
            PreparedGraphics::KittyStore {
                action,
                cmd,
                decoded: (px_w, px_h, rgba),
            } => {
                if action == KittyAction::Transmit && cmd.image_id.is_none() {
                    return ApplyOutcome {
                        move_cursor_down_rows: 0,
                        ack: kitty_ack(None, cmd.quiet, false, Err("EINVAL:missing id")),
                    };
                }
                let internal_id = self.store_image(px_w, px_h, rgba, cmd.image_id);
                let mut move_down = 0;
                if action == KittyAction::TransmitAndDisplay {
                    let (cols, rows) = cells_for_image(
                        px_w,
                        px_h,
                        cmd.cols,
                        cmd.rows,
                        cur.cell_w_px,
                        cur.cell_h_px,
                    );
                    self.insert_placement(Placement {
                        placement_id: 0,
                        image_id: internal_id,
                        kitty_image_id: cmd.image_id,
                        kitty_placement_id: cmd.placement_id,
                        anchor_line: cur.line_id,
                        anchor_col: cur.col,
                        cols,
                        rows,
                        offset_x: cmd.offset_x,
                        offset_y: cmd.offset_y,
                        z_index: cmd.z_index,
                        alt_screen: cur.alt_screen,
                    });
                    if !cmd.cursor_stay {
                        move_down = rows.saturating_sub(1);
                    }
                }
                ApplyOutcome {
                    move_cursor_down_rows: move_down,
                    ack: kitty_ack(cmd.image_id, cmd.quiet, false, Ok(())),
                }
            }
            PreparedGraphics::ITerm2 {
                img,
                decoded: (px_w, px_h, rgba),
            } => {
                let (cols, rows) = iterm2_cells(&img, px_w, px_h, cur);
                let id = self.store_image(px_w, px_h, rgba, None);
                self.insert_placement(Placement {
                    placement_id: 0,
                    image_id: id,
                    kitty_image_id: None,
                    kitty_placement_id: None,
                    anchor_line: cur.line_id,
                    anchor_col: cur.col,
                    cols,
                    rows,
                    offset_x: 0,
                    offset_y: 0,
                    z_index: 0,
                    alt_screen: cur.alt_screen,
                });
                ApplyOutcome {
                    move_cursor_down_rows: rows.saturating_sub(1),
                    ack: None,
                }
            }
            PreparedGraphics::Sixel {
                decoded: (px_w, px_h, rgba),
            } => {
                let (cols, rows) =
                    cells_for_image(px_w, px_h, None, None, cur.cell_w_px, cur.cell_h_px);
                let id = self.store_image(px_w, px_h, rgba, None);
                self.insert_placement(Placement {
                    placement_id: 0,
                    image_id: id,
                    kitty_image_id: None,
                    kitty_placement_id: None,
                    anchor_line: cur.line_id,
                    anchor_col: cur.col,
                    cols,
                    rows,
                    offset_x: 0,
                    offset_y: 0,
                    z_index: 0,
                    alt_screen: cur.alt_screen,
                });
                ApplyOutcome {
                    move_cursor_down_rows: rows.saturating_sub(1),
                    ack: None,
                }
            }
        }
    }

    fn push_kitty_chunk(&mut self, transfer_key: u32, mut cmd: KittyCommand) {
        if let Some(pos) = self
            .pending_kitty
            .iter()
            .position(|p| p.transfer_key == transfer_key)
        {
            self.active_kitty_transfer = Some(transfer_key);
            let entry = &mut self.pending_kitty[pos];
            if entry.rejected
                || cmd.medium == Some(KittyMedium::Refused)
                || entry
                    .payload_b64
                    .len()
                    .saturating_add(cmd.payload_b64.len())
                    > MAX_IMAGE_ENCODED_BYTES
            {
                entry.rejected = true;
                entry.payload_b64.clear();
            } else {
                entry.payload_b64.extend_from_slice(&cmd.payload_b64);
            }
            return;
        }
        if self.pending_kitty.len() >= MAX_PENDING_TRANSFERS
            && let Some(evicted) = self.pending_kitty.pop_front()
            && self.active_kitty_transfer == Some(evicted.transfer_key)
        {
            self.active_kitty_transfer = None;
        }
        let rejected = cmd.medium == Some(KittyMedium::Refused)
            || cmd.unsupported_compression
            || cmd.format == Some(KittyFormat::Unsupported)
            || (cmd.action == Some(KittyAction::Transmit) && cmd.image_id.is_none())
            || cmd.payload_b64.len() > MAX_IMAGE_ENCODED_BYTES;
        let payload_b64 = if rejected {
            cmd.payload_b64 = Vec::new();
            Vec::new()
        } else {
            std::mem::take(&mut cmd.payload_b64)
        };
        self.pending_kitty.push_back(PendingKitty {
            transfer_key,
            header: cmd,
            payload_b64,
            rejected,
        });
        self.active_kitty_transfer = Some(transfer_key);
    }

    fn apply_kitty_delete(
        &mut self,
        delete: Option<KittyDelete>,
        image_id: Option<u32>,
        placement_id: Option<u32>,
        cur: PlacementCursor,
    ) {
        let Some(del) = delete else { return };
        let before = self.placements.len();
        let mut free_images = false;
        let mut candidates = Vec::new();
        let mut retain_collecting = |store: &mut Self, keep: &mut dyn FnMut(&Placement) -> bool| {
            store.placements.retain(|p| {
                let k = keep(p);
                if !k {
                    candidates.push(p.image_id);
                }
                k
            });
        };
        match del {
            KittyDelete::All { free } => {
                free_images = free;
                retain_collecting(self, &mut |p| p.alt_screen != cur.alt_screen);
                if free {
                    candidates.extend(self.images.keys().copied());
                }
            }
            KittyDelete::ById { free } => {
                free_images = free;
                if let Some(kid) = image_id {
                    retain_collecting(self, &mut |p| {
                        !(p.kitty_image_id == Some(kid)
                            && placement_id.is_none_or(|pid| p.kitty_placement_id == Some(pid)))
                    });
                    if free
                        && placement_id.is_none()
                        && let Some(id) = self.kitty_index.remove(&kid)
                    {
                        self.remove_image_by_id(id);
                    }
                }
            }
            KittyDelete::AtCursor { free } => {
                free_images = free;
                retain_collecting(self, &mut |p| {
                    !(p.alt_screen == cur.alt_screen
                        && cur.line_id >= p.anchor_line
                        && cur.line_id <= p.bottom_line()
                        && cur.col >= p.anchor_col
                        && cur.col < p.anchor_col.saturating_add(u32::from(p.cols)))
                });
            }
            KittyDelete::AtCell { x, y, free } => {
                free_images = free;
                let row_offset = i64::from(y.saturating_sub(1));
                let col = x.saturating_sub(1);
                let target_line = if y == 0 {
                    cur.line_id
                } else {
                    cur.screen_top_line.saturating_add(row_offset)
                };
                let target_col = if x == 0 { cur.col } else { col };
                retain_collecting(self, &mut |p| {
                    !(p.alt_screen == cur.alt_screen
                        && target_line >= p.anchor_line
                        && target_line <= p.bottom_line()
                        && target_col >= p.anchor_col
                        && target_col < p.anchor_col.saturating_add(u32::from(p.cols)))
                });
            }
            KittyDelete::AtRow { y, free } => {
                free_images = free;
                let target_line = if y == 0 {
                    cur.line_id
                } else {
                    cur.screen_top_line.saturating_add(i64::from(y - 1))
                };
                retain_collecting(self, &mut |p| {
                    !(p.alt_screen == cur.alt_screen
                        && target_line >= p.anchor_line
                        && target_line <= p.bottom_line())
                });
            }
            KittyDelete::Other => {}
        }
        if free_images {
            self.prune_candidates(&candidates, true);
        }
        if self.placements.len() != before || free_images {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn store_image(
        &mut self,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        kitty_id: Option<u32>,
    ) -> ImageId {
        if let Some(kid) = kitty_id
            && let Some(old_id) = self.kitty_index.remove(&kid)
        {
            self.placements.retain(|p| p.image_id != old_id);
            self.remove_image_by_id(old_id);
        }
        let id = self.next_image_id;
        self.next_image_id = self.next_image_id.wrapping_add(1).max(1);
        self.use_tick += 1;
        let bytes = rgba.len().saturating_add(IMAGE_OVERHEAD_BYTES);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.images.insert(
            id,
            StoredImage {
                image: DecodedImage {
                    id,
                    width,
                    height,
                    rgba,
                },
                kitty_id,
                last_used: self.use_tick,
            },
        );
        if let Some(kid) = kitty_id {
            self.kitty_index.insert(kid, id);
        }
        self.evict_memory_budget(id);
        self.generation = self.generation.wrapping_add(1);
        id
    }

    fn insert_placement(&mut self, mut p: Placement) {
        let mut candidates = Vec::new();
        if let (Some(kid), Some(pid)) = (p.kitty_image_id, p.kitty_placement_id) {
            self.placements.retain(|existing| {
                let drop = existing.kitty_image_id == Some(kid)
                    && existing.kitty_placement_id == Some(pid);
                if drop {
                    candidates.push(existing.image_id);
                }
                !drop
            });
        }
        p.placement_id = self.next_placement_id;
        self.next_placement_id = self.next_placement_id.wrapping_add(1).max(1);
        self.placements.push(p);
        while self.placements.len() > MAX_PLACEMENTS {
            // Evict oldest-row (or earliest) placement.
            let victim = self
                .placements
                .iter()
                .enumerate()
                .min_by_key(|(_, pl)| (pl.anchor_line, pl.placement_id))
                .map(|(i, _)| i)
                .unwrap_or(0);
            let removed = self.placements.remove(victim);
            candidates.push(removed.image_id);
        }
        self.prune_candidates(&candidates, false);
        self.generation = self.generation.wrapping_add(1);
    }

    fn evict_memory_budget(&mut self, keep_id: ImageId) {
        while self.total_bytes > MAX_PANE_IMAGE_BYTES || self.images.len() > MAX_IMAGES {
            let victim = self
                .images
                .iter()
                .filter(|(id, _)| **id != keep_id)
                .min_by_key(|(_, img)| img.last_used)
                .map(|(&id, _)| id);
            let Some(vid) = victim else { break };
            self.placements.retain(|p| p.image_id != vid);
            self.remove_image_by_id(vid);
        }
    }

    fn remove_image_by_id(&mut self, id: ImageId) {
        if let Some(old) = self.images.remove(&id) {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old.image.byte_len().saturating_add(IMAGE_OVERHEAD_BYTES));
            if let Some(kid) = old.kitty_id
                && self.kitty_index.get(&kid) == Some(&id)
            {
                self.kitty_index.remove(&kid);
            }
        }
    }

    fn prune_candidates(&mut self, candidates: &[ImageId], free_kitty: bool) {
        if candidates.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::with_capacity(candidates.len());
        for &id in candidates {
            if !seen.insert(id) {
                continue;
            }
            if self.placements.iter().any(|p| p.image_id == id) {
                continue;
            }
            let can_free = free_kitty
                || self
                    .images
                    .get(&id)
                    .is_some_and(|img| img.kitty_id.is_none());
            if can_free {
                self.remove_image_by_id(id);
            }
        }
    }
}

fn kitty_ack(
    image_id: Option<u32>,
    quiet: u8,
    is_query: bool,
    res: Result<(), &'static str>,
) -> Option<Vec<u8>> {
    if quiet >= 2 {
        return None;
    }
    let id = match image_id {
        Some(id) if id > 0 => id,
        _ if is_query => 0,
        _ => return None,
    };
    match res {
        Ok(()) => {
            if quiet == 1 {
                None
            } else if id > 0 {
                Some(format!("\x1b_Gi={id};OK\x1b\\").into_bytes())
            } else {
                Some(b"\x1b_G;OK\x1b\\".to_vec())
            }
        }
        Err(reason) => {
            if id > 0 {
                Some(format!("\x1b_Gi={id};{reason}\x1b\\").into_bytes())
            } else {
                Some(format!("\x1b_G;{reason}\x1b\\").into_bytes())
            }
        }
    }
}

fn parse_u32(raw: &[u8]) -> Option<u32> {
    if raw.is_empty() || raw.len() > 10 {
        return None;
    }
    std::str::from_utf8(raw).ok()?.parse::<u32>().ok()
}

fn parse_i32(raw: &[u8]) -> Option<i32> {
    if raw.is_empty() || raw.len() > 11 {
        return None;
    }
    std::str::from_utf8(raw).ok()?.parse::<i32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, codecs::png::PngEncoder};

    fn cur(line_id: i64, col: u32) -> PlacementCursor {
        PlacementCursor {
            line_id,
            screen_top_line: 0,
            col,
            screen_cols: 80,
            screen_rows: 24,
            cell_w_px: 8,
            cell_h_px: 16,
            alt_screen: false,
        }
    }

    fn make_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn kitty_direct_rgba_rgb_and_png_decode_and_place() {
        let mut store = GraphicsStore::new();

        // 1x1 RGBA (red)
        let b64_rgba = BASE64.encode([255, 0, 0, 255]);
        let cmd = parse_kitty(format!("a=T,f=32,s=1,v=1,i=7,t=d;{b64_rgba}").as_bytes()).unwrap();
        let out = store.apply(GraphicsEvent::Kitty(cmd), cur(5, 2));
        assert_eq!(out.ack.as_deref(), Some(b"\x1b_Gi=7;OK\x1b\\".as_slice()));
        assert_eq!(store.placements().len(), 1);
        let img = store.image(store.placements()[0].image_id).unwrap();
        assert_eq!(
            (img.width, img.height, &img.rgba[..]),
            (1, 1, &[255, 0, 0, 255][..])
        );
        assert_eq!(store.placements()[0].anchor_line, 5);
        assert_eq!(store.placements()[0].anchor_col, 2);

        // 1x1 RGB (green)
        let b64_rgb = BASE64.encode([0, 255, 0]);
        let cmd2 = parse_kitty(format!("a=T,f=24,s=1,v=1,i=8;{b64_rgb}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(cmd2), cur(10, 0));
        assert_eq!(store.placements().len(), 2);
        let img2 = store.image(store.placements()[1].image_id).unwrap();
        assert_eq!(img2.rgba, vec![0, 255, 0, 255]);

        // 2x2 PNG
        let png = make_png(2, 2, &[10, 20, 30, 255].repeat(4));
        let b64_png = BASE64.encode(&png);
        let cmd3 = parse_kitty(format!("a=T,f=100,i=9;{b64_png}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(cmd3), cur(12, 1));
        assert_eq!(store.placements().len(), 3);
        let img3 = store.image(store.placements()[2].image_id).unwrap();
        assert_eq!((img3.width, img3.height), (2, 2));
        assert_eq!(&img3.rgba[0..4], &[10, 20, 30, 255]);
    }

    #[test]
    fn kitty_refuses_file_temp_and_shm_transmissions_strictly() {
        let mut store = GraphicsStore::new();
        for medium in ["f", "t", "s"] {
            let path_b64 = BASE64.encode("/etc/passwd");
            let raw = format!("a=T,f=100,i=42,t={medium};{path_b64}");
            let cmd = parse_kitty(raw.as_bytes()).unwrap();
            assert_eq!(cmd.medium, Some(KittyMedium::Refused));
            assert!(
                cmd.payload_b64.is_empty(),
                "refused payload must not even be retained"
            );
            let out = store.apply(GraphicsEvent::Kitty(cmd), cur(0, 0));
            assert!(store.placements().is_empty(), "t={medium} must never place");
            assert_eq!(store.image_count(), 0, "t={medium} must never store");
            let ack = String::from_utf8(out.ack.unwrap()).unwrap();
            assert!(
                ack.contains("EINVAL"),
                "expected EINVAL ack for t={medium}, got {ack}"
            );
        }
    }

    #[test]
    fn kitty_chunked_transfer_and_refused_chunked_transfer() {
        let mut store = GraphicsStore::new();
        let png = make_png(4, 4, &[40, 80, 120, 255].repeat(16));
        let b64 = BASE64.encode(&png);
        let mid = b64.len() / 2;

        // First chunk (m=1)
        let c1 = parse_kitty(format!("a=t,f=100,i=55,t=d,m=1;{}", &b64[..mid]).as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(c1), cur(0, 0));
        assert_eq!(store.image_count(), 0, "waiting for final chunk");

        // Final chunk (m=0)
        let c2 = parse_kitty(format!("i=55,m=0;{}", &b64[mid..]).as_bytes()).unwrap();
        let out = store.apply(GraphicsEvent::Kitty(c2), cur(0, 0));
        assert_eq!(out.ack.as_deref(), Some(b"\x1b_Gi=55;OK\x1b\\".as_slice()));
        assert_eq!(store.image_count(), 1);
        assert!(store.placements().is_empty(), "a=t only transmits");

        // Now put (a=p)
        let put = parse_kitty(b"a=p,i=55,c=3,r=2,q=1").unwrap();
        let out_put = store.apply(GraphicsEvent::Kitty(put), cur(20, 4));
        assert!(out_put.ack.is_none(), "q=1 suppresses OK");
        assert_eq!(out_put.move_cursor_down_rows, 1);
        assert_eq!(store.placements().len(), 1);
        assert_eq!(store.placements()[0].cols, 3);
        assert_eq!(store.placements()[0].rows, 2);

        // Chunked t=f must be rejected across all chunks.
        let r1 = parse_kitty(b"a=T,f=100,i=99,t=f,m=1;L2V0Yw==").unwrap();
        store.apply(GraphicsEvent::Kitty(r1), cur(0, 0));
        let r2 = parse_kitty(b"i=99,m=0;L3Bhc3N3ZA==").unwrap();
        let r_out = store.apply(GraphicsEvent::Kitty(r2), cur(0, 0));
        assert_eq!(store.placements().len(), 1);
        assert!(
            String::from_utf8(r_out.ack.unwrap())
                .unwrap()
                .contains("EINVAL")
        );
    }

    #[test]
    fn kitty_delete_by_id_at_cursor_and_all() {
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([1, 2, 3, 4]);
        for (kid, line, col) in [(1, 2, 0), (2, 10, 5), (3, 20, 0)] {
            let cmd =
                parse_kitty(format!("a=T,f=32,s=1,v=1,i={kid},c=4,r=2;{b64}").as_bytes()).unwrap();
            store.apply(GraphicsEvent::Kitty(cmd), cur(line, col));
        }
        assert_eq!(store.placements().len(), 3);

        // Delete at cursor (line 11, col 6 hits kid=2 which spans lines 10..=11, cols 5..9)
        let del_cur = parse_kitty(b"a=d,d=c").unwrap();
        store.apply(GraphicsEvent::Kitty(del_cur), cur(11, 6));
        assert_eq!(store.placements().len(), 2);
        assert!(
            store
                .placements()
                .iter()
                .all(|p| p.kitty_image_id != Some(2))
        );

        // Delete by id=1 with free (d=I)
        let del_id = parse_kitty(b"a=d,d=I,i=1").unwrap();
        store.apply(GraphicsEvent::Kitty(del_id), cur(0, 0));
        assert_eq!(store.placements().len(), 1);
        assert_eq!(store.placements()[0].kitty_image_id, Some(3));

        // Delete all (d=A)
        let del_all = parse_kitty(b"a=d,d=A").unwrap();
        store.apply(GraphicsEvent::Kitty(del_all), cur(0, 0));
        assert!(store.placements().is_empty());
        assert_eq!(store.image_count(), 0);
    }

    #[test]
    fn iterm2_inline_and_non_inline_filtering() {
        let mut store = GraphicsStore::new();
        let png = make_png(16, 32, &[9, 8, 7, 255].repeat(16 * 32));
        let b64 = BASE64.encode(&png);

        // Non-inline must be ignored.
        assert!(parse_iterm2(format!("name=foo:{b64}").as_bytes()).is_none());
        assert!(parse_iterm2(format!("inline=0:{b64}").as_bytes()).is_none());

        let img = parse_iterm2(format!("inline=1;width=4;height=auto:{b64}").as_bytes()).unwrap();
        let out = store.apply(GraphicsEvent::ITerm2(img), cur(3, 1));
        assert_eq!(store.placements().len(), 1);
        let p = store.placements()[0];
        // width=4 cells = 32px -> preserves 16:32 ratio -> height=64px = 4 rows (16px/row)
        assert_eq!((p.cols, p.rows), (4, 4));
        assert_eq!(out.move_cursor_down_rows, 3);
    }

    #[test]
    fn sixel_rle_rgb_and_hls_colors_decode_cleanly() {
        let sixel = parse_sixel(b"0;1;0", b"#1;2;100;0;0#2;1;120;50;100!4~-$#2!4?").unwrap();
        let (w, h, rgba) = decode_sixel(&sixel).unwrap();
        assert_eq!((w, h), (4, 6));
        // Row 0..5 col 0..3 should be red from register 1 (#1;2;100;0;0)
        assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&rgba[3 * 4..3 * 4 + 4], &[255, 0, 0, 255]);

        // Test bounds: huge RLE count is clamped to MAX_IMAGE_DIM and huge raster dims rejected.
        let huge = parse_sixel(b"0;0;0", b"\"1;1;4096;4096~").unwrap();
        assert!(
            decode_sixel(&huge).is_err(),
            "4096x4096 exceeds MAX_IMAGE_PIXELS=4M"
        );

        let huge_rle = parse_sixel(b"0;1;0", b"#0;2;0;100;0!999999999~").unwrap();
        let (rw, rh, _) = decode_sixel(&huge_rle).unwrap();
        assert_eq!((rw, rh), (MAX_IMAGE_DIM, 6));
    }

    #[test]
    fn bounds_evict_oldest_placements_memory_budget_and_scrolled_history() {
        let mut store = GraphicsStore::new();
        // Exceed MAX_PLACEMENTS (64)
        let b64 = BASE64.encode([10, 20, 30, 255]);
        for i in 0..(MAX_PLACEMENTS + 10) {
            let cmd = parse_kitty(format!("a=T,f=32,s=1,v=1;{b64}").as_bytes()).unwrap();
            store.apply(GraphicsEvent::Kitty(cmd), cur(i as i64, 0));
        }
        assert_eq!(store.placements().len(), MAX_PLACEMENTS);
        assert_eq!(
            store.placements().iter().map(|p| p.anchor_line).min(),
            Some(10)
        );

        // Scrollback trimming
        store.trim_before(50);
        assert!(store.placements().iter().all(|p| p.bottom_line() >= 50));

        // Memory budget eviction (MAX_PANE_IMAGE_BYTES = 64 MiB):
        // 1700x1700 RGBA = 11,560,000 bytes (~15.4 MiB base64 < 16 MiB).
        // 6 images = 69,360,000 bytes > 64 MiB, so LRU evicts down to 5 images (57,800,000 bytes).
        let mut mem_store = GraphicsStore::new();
        let big_raw = vec![0xAAu8; 1700 * 1700 * 4];
        let big_b64 = BASE64.encode(&big_raw);
        for i in 0..6 {
            let cmd = parse_kitty(format!("a=T,f=32,s=1700,v=1700;{big_b64}").as_bytes()).unwrap();
            mem_store.apply(GraphicsEvent::Kitty(cmd), cur(i, 0));
        }
        assert!(mem_store.total_bytes() <= MAX_PANE_IMAGE_BYTES);
        assert_eq!(mem_store.image_count(), 5);

        // Alt-screen exit clears alt-screen placements only, epoch change clears all.
        mem_store.sync(1, true, 1, 0);
        assert_eq!(mem_store.image_count(), 0, "epoch bump clears all");
    }

    #[test]
    fn sixel_overdraw_budget_and_param_cap_prevent_dos() {
        // Finding 1a: repeated `$!4096~` overdraw loop aborts cleanly with Err well under budget.
        let mut payload = b"#0;2;100;0;0".to_vec();
        payload.extend_from_slice(&b"$!4096~".repeat(800));
        let sixel = parse_sixel(b"0;1;0", &payload).unwrap();
        assert!(
            decode_sixel(&sixel).is_err(),
            "repeated CR overdraw must abort with pixel-write budget Err"
        );

        // Finding 1b: `#` + 100,000 `;` parses with bounded parameter vector while advancing pos.
        let mut data = b"#1;2;100;0;0".to_vec();
        data.resize(data.len() + 100_000, b';');
        data.extend_from_slice(b"~");
        let mut pos = 1; // right after '#'
        let params = read_sixel_params(&data, &mut pos);
        assert!(params.len() <= MAX_SIXEL_PARAMS);
        assert_eq!(params[..5], [1, 2, 100, 0, 0]);
        assert_eq!(data[pos], b'~');

        let bounded = parse_sixel(b"0;1;0", &data).unwrap();
        let (w, h, _) = decode_sixel(&bounded).unwrap();
        assert_eq!((w, h), (1, 6));
    }

    #[test]
    fn store_caps_image_count_and_rejects_transmit_without_id() {
        // Finding 2: 300 distinct 1x1 `a=t` images must cap at MAX_IMAGES, and `a=t` without `i=` is dropped.
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([10, 20, 30, 255]);

        let no_id = parse_kitty(format!("a=t,f=32,s=1,v=1;{b64}").as_bytes()).unwrap();
        let out_no_id = store.apply(GraphicsEvent::Kitty(no_id), cur(0, 0));
        assert_eq!(store.image_count(), 0);
        assert!(out_no_id.ack.is_none());

        for kid in 1..=300u32 {
            let cmd = parse_kitty(format!("a=t,f=32,s=1,v=1,i={kid};{b64}").as_bytes()).unwrap();
            store.apply(GraphicsEvent::Kitty(cmd), cur(0, 0));
            assert!(store.image_count() <= MAX_IMAGES);
        }
        assert_eq!(store.image_count(), MAX_IMAGES);
        assert!(store.total_bytes() >= MAX_IMAGES * (4 + IMAGE_OVERHEAD_BYTES));
    }

    #[test]
    fn kitty_chunked_continuation_without_id_and_sticky_refused_medium() {
        // Finding 8: chunked continuation omitting `i=` matches active pending transfer.
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([200, 100, 50, 255]);
        let mid = b64.len() / 2;

        let c1 =
            parse_kitty(format!("a=T,f=32,s=1,v=1,i=42,m=1;{}", &b64[..mid]).as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(c1), cur(4, 1));
        assert_eq!(store.placements().len(), 0);

        let c2 = parse_kitty(format!("m=0;{}", &b64[mid..]).as_bytes()).unwrap();
        assert!(c2.image_id.is_none());
        assert!(c2.action.is_none());
        let out = store.apply(GraphicsEvent::Kitty(c2), cur(4, 1));
        assert_eq!(out.ack.as_deref(), Some(b"\x1b_Gi=42;OK\x1b\\".as_slice()));
        assert_eq!(store.placements().len(), 1);
        assert_eq!(store.placements()[0].kitty_image_id, Some(42));

        // Finding 16: `t=f` followed by `t=d` stays Refused.
        let mut sec_store = GraphicsStore::new();
        let cmd = parse_kitty(b"a=T,t=f,t=d,i=7;AAAA").unwrap();
        assert_eq!(cmd.medium, Some(KittyMedium::Refused));
        assert!(cmd.payload_b64.is_empty());
        let sec_out = sec_store.apply(GraphicsEvent::Kitty(cmd), cur(0, 0));
        assert!(sec_store.placements().is_empty());
        assert_eq!(sec_store.image_count(), 0);
        assert!(
            String::from_utf8(sec_out.ack.unwrap())
                .unwrap()
                .contains("EINVAL")
        );
    }

    #[test]
    fn kitty_delete_at_row_and_cell_use_screen_top_with_scrollback() {
        // Finding 10: with cursor at row 0 and scrollback > 0 (screen_top_line == 100),
        // `a=d,d=y,y=1` deletes the image on viewport row 1 (line 100), NOT in scrollback (line 77).
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([1, 2, 3, 4]);

        let c_scroll = parse_kitty(format!("a=T,f=32,s=1,v=1,i=10;{b64}").as_bytes()).unwrap();
        store.apply(
            GraphicsEvent::Kitty(c_scroll),
            PlacementCursor {
                line_id: 77,
                screen_top_line: 77,
                ..cur(77, 0)
            },
        );

        let c_top = parse_kitty(format!("a=T,f=32,s=1,v=1,i=20;{b64}").as_bytes()).unwrap();
        let view_cur = PlacementCursor {
            line_id: 100,
            screen_top_line: 100,
            ..cur(100, 0)
        };
        store.apply(GraphicsEvent::Kitty(c_top), view_cur);
        assert_eq!(store.placements().len(), 2);

        let del_row = parse_kitty(b"a=d,d=y,y=1").unwrap();
        store.apply(GraphicsEvent::Kitty(del_row), view_cur);
        assert_eq!(store.placements().len(), 1);
        assert_eq!(store.placements()[0].kitty_image_id, Some(10));
    }

    #[test]
    fn sync_epoch_is_monotonic_and_ignores_stale_rewind() {
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([10, 20, 30, 255]);

        store.sync(2, false, 0, 0);
        let cmd = parse_kitty(format!("a=T,f=32,s=1,v=1,i=1;{b64}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(cmd), cur(5, 0));
        assert_eq!(store.epoch(), 2);
        assert_eq!(store.image_count(), 1);
        assert_eq!(store.placements().len(), 1);

        // A stale GridMeta with epoch=1 must NEVER rewind self.epoch or clear live images/placements.
        store.sync(1, false, 0, 0);
        assert_eq!(store.epoch(), 2);
        assert_eq!(store.image_count(), 1);
        assert_eq!(store.placements().len(), 1);
    }

    #[test]
    fn prune_candidates_preserves_unrelated_pretransmitted_kitty_images() {
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([10, 20, 30, 255]);

        // Pre-transmit a=t Kitty image with 0 placements.
        let pre = parse_kitty(format!("a=t,f=32,s=1,v=1,i=99;{b64}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(pre), cur(0, 0));
        assert_eq!(store.image_count(), 1);

        // Place another image on primary screen that scrolls off, one on alt-screen, and one deleted.
        let scrolled = parse_kitty(format!("a=T,f=32,s=1,v=1,i=10;{b64}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(scrolled), cur(2, 0));

        let deleted = parse_kitty(format!("a=T,f=32,s=1,v=1,i=11;{b64}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(deleted), cur(10, 0));

        let del_cmd = parse_kitty(b"a=d,d=C").unwrap();
        store.apply(GraphicsEvent::Kitty(del_cmd), cur(10, 0));
        assert_eq!(store.placements().len(), 1);

        store.trim_before(5);
        assert_eq!(store.placements().len(), 0);

        store.sync(0, true, 1, 5);
        let alt_img = parse_kitty(format!("a=T,f=32,s=1,v=1,i=12;{b64}").as_bytes()).unwrap();
        store.apply(
            GraphicsEvent::Kitty(alt_img),
            PlacementCursor {
                alt_screen: true,
                ..cur(0, 0)
            },
        );
        // Exit alt screen.
        store.sync(0, false, 2, 5);

        // Unrelated pre-transmitted image i=99 must still exist and be placeable via a=p.
        assert_eq!(store.image_count(), 1);
        let place_pre = parse_kitty(b"a=p,i=99").unwrap();
        let out = store.apply(GraphicsEvent::Kitty(place_pre), cur(6, 0));
        assert_eq!(out.ack.as_deref(), Some(b"\x1b_Gi=99;OK\x1b\\".as_slice()));
        assert_eq!(store.placements().len(), 1);
        assert_eq!(store.placements()[0].kitty_image_id, Some(99));
    }

    #[test]
    fn alt_screen_epoch_advance_clears_ghost_placements_even_when_still_in_alt_screen() {
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([10, 20, 30, 255]);

        store.sync(0, true, 1, 0);
        let alt_img = parse_kitty(format!("a=T,f=32,s=1,v=1,i=7;{b64}").as_bytes()).unwrap();
        store.apply(
            GraphicsEvent::Kitty(alt_img),
            PlacementCursor {
                alt_screen: true,
                ..cur(0, 0)
            },
        );
        assert_eq!(store.placements().len(), 1);

        // Fast exit + re-entry within one batch: alt_screen is still true, but alt_screen_epoch jumped 1 -> 3.
        store.sync(0, true, 3, 0);
        assert!(store.placements().is_empty());
        assert_eq!(store.image_count(), 0);
    }

    #[test]
    fn remap_primary_anchors_updates_primary_and_clear_alt_drops_alt() {
        let mut store = GraphicsStore::new();
        let b64 = BASE64.encode([10, 20, 30, 255]);

        let p_img = parse_kitty(format!("a=T,f=32,s=1,v=1,i=1;{b64}").as_bytes()).unwrap();
        store.apply(GraphicsEvent::Kitty(p_img), cur(4, 0));
        let a_img = parse_kitty(format!("a=T,f=32,s=1,v=1,i=2;{b64}").as_bytes()).unwrap();
        store.apply(
            GraphicsEvent::Kitty(a_img),
            PlacementCursor {
                alt_screen: true,
                ..cur(1, 0)
            },
        );

        store.clear_alt_placements();
        assert_eq!(store.placements().len(), 1);
        assert!(!store.placements()[0].alt_screen);

        store.remap_primary_anchors(|line| Some(line + 3));
        assert_eq!(store.placements()[0].anchor_line, 7);
    }
}
