//! The terminal's background image: the setting, safe bounded decoding, where the picture goes
//! (fill, fit, center, tile, nine positions) and painting it.
//!
//! The picture is user-chosen but still untrusted data, so it is read with limits before it is
//! decoded: a file size cap, a format allow-list, a pixel cap checked from the header, a memory
//! cap for the decoder, and a downscale to a texture size that bounds what stays in memory.
//! Every failure is a short sentence for the settings page; nothing panics on a bad file.

use gpui::{
    Bounds, ContentMask, Corners, Hsla, Pixels, RenderImage, Window, fill, point, px, size,
};
use nekoterm_store::settings::AppSettings;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

pub const KEY: &str = "ui.bg_image";
/// The path of a picture the person chose and then stopped showing (by picking Solid or
/// Translucent). Not drawn; the Image look brings it back.
pub const KEPT_KEY: &str = "ui.bg_image_kept";
pub const FIT_KEY: &str = "ui.bg_image_fit";
pub const POSITION_KEY: &str = "ui.bg_image_position";
pub const DIM_KEY: &str = "ui.bg_image_dim";

pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Longest side of a source picture.
pub const MAX_SIDE: u32 = 16_384;
/// Most pixels in a source picture (a 36 MP picture decodes to about 144 MB before it is scaled).
pub const MAX_PIXELS: u64 = 36_000_000;
/// The decoder may not allocate more than this.
pub const MAX_DECODE_BYTES: u64 = 400 * 1024 * 1024;
/// Floor for the per-display texture side cap so 1080p/1440p screens keep full sharpness
/// while avoiding 4K allocations.
pub const MIN_TEXTURE_SIDE: u32 = 1920;
/// The picture kept in memory is scaled down to fit this many pixels on its longest side.
pub const TEXTURE_SIDE: u32 = 3840;
pub const MAX_PATH_CHARS: usize = 1024;
pub const DEFAULT_DIM: u8 = 60;
pub const MAX_DIM: u8 = 90;
/// Most tiles drawn for "Tile"; a very small picture is enlarged to stay under it.
pub const MAX_TILES: u32 = 400;

const EXTENSIONS: [&str; 7] = ["png", "jpg", "jpeg", "webp", "gif", "bmp", "jfif"];

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Fit {
    /// Cover the whole area (crops what does not fit).
    #[default]
    Fill,
    /// Show all of the picture inside the area.
    Contain,
    /// Natural size, not scaled.
    Center,
    Tile,
}

impl Fit {
    pub const ALL: [Fit; 4] = [Fit::Fill, Fit::Contain, Fit::Center, Fit::Tile];
    pub fn stored(self) -> &'static str {
        match self {
            Fit::Fill => "fill",
            Fit::Contain => "fit",
            Fit::Center => "center",
            Fit::Tile => "tile",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Fit::Fill => "Fill",
            Fit::Contain => "Fit",
            Fit::Center => "Center",
            Fit::Tile => "Tile",
        }
    }
    pub fn parse(s: &str) -> Fit {
        Fit::ALL
            .into_iter()
            .find(|f| f.stored() == s)
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Position {
    #[default]
    Center,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Position {
    pub const ALL: [Position; 9] = [
        Position::TopLeft,
        Position::Top,
        Position::TopRight,
        Position::Left,
        Position::Center,
        Position::Right,
        Position::BottomLeft,
        Position::Bottom,
        Position::BottomRight,
    ];
    pub fn stored(self) -> &'static str {
        match self {
            Position::Center => "center",
            Position::Top => "top",
            Position::Bottom => "bottom",
            Position::Left => "left",
            Position::Right => "right",
            Position::TopLeft => "top_left",
            Position::TopRight => "top_right",
            Position::BottomLeft => "bottom_left",
            Position::BottomRight => "bottom_right",
        }
    }
    pub fn parse(s: &str) -> Position {
        Position::ALL
            .into_iter()
            .find(|p| p.stored() == s)
            .unwrap_or_default()
    }
    /// Where the picture's anchor sits: (0,0) top left, (1,1) bottom right.
    pub fn anchor(self) -> (f32, f32) {
        match self {
            Position::Center => (0.5, 0.5),
            Position::Top => (0.5, 0.0),
            Position::Bottom => (0.5, 1.0),
            Position::Left => (0.0, 0.5),
            Position::Right => (1.0, 0.5),
            Position::TopLeft => (0.0, 0.0),
            Position::TopRight => (1.0, 0.0),
            Position::BottomLeft => (0.0, 1.0),
            Position::BottomRight => (1.0, 1.0),
        }
    }
}

/// What the settings ask for.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub path: PathBuf,
    pub fit: Fit,
    pub position: Position,
    /// 0 to 90, percent of the terminal background colour laid over the picture.
    pub dim: u8,
}

/// The picture asked for by (resolved) settings: `None` when no path is set.
pub fn spec_of(s: &AppSettings) -> Option<Spec> {
    let path = s.extra.get(KEY).and_then(|v| v.as_str())?.trim();
    if path.is_empty() {
        return None;
    }
    let text = |k: &str| s.extra.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    let dim = s
        .extra
        .get(DIM_KEY)
        .and_then(|v| v.as_i64())
        .map_or(DEFAULT_DIM, |d| d.clamp(0, i64::from(MAX_DIM)) as u8);
    Some(Spec {
        // A background pack picture (`builtin:<id>`) is a file in the pack folder.
        path: crate::bg_pack::resolve(path).unwrap_or_else(|| PathBuf::from(path)),
        fit: Fit::parse(text(FIT_KEY)),
        position: Position::parse(text(POSITION_KEY)),
        dim,
    })
}

/// What the picture field shows for the stored picture: the path, or the name of a background
/// pack picture. Empty when none is set.
pub fn shown_text(s: &AppSettings) -> String {
    match s.extra.get(KEY).and_then(|v| v.as_str()).map(str::trim) {
        Some(t) if !t.is_empty() => crate::bg_pack::shown(t),
        _ => String::new(),
    }
}

/// Stop showing the picture but keep the person's choice: the path moves to `KEPT_KEY`.
pub fn hide_picture(s: &mut AppSettings) {
    if let Some(Value::String(p)) = s.extra.remove(KEY)
        && !p.trim().is_empty()
    {
        s.extra.insert(KEPT_KEY.to_string(), Value::String(p));
    }
}

/// Show the kept picture again (when none is shown). Returns whether there was one.
pub fn show_kept(s: &mut AppSettings) -> bool {
    if spec_of(s).is_some() {
        return false;
    }
    match s.extra.remove(KEPT_KEY) {
        Some(Value::String(p)) if !p.trim().is_empty() => {
            s.extra.insert(KEY.to_string(), Value::String(p));
            true
        }
        _ => false,
    }
}

/// The person asked to remove the picture: forget the shown and the kept path.
pub fn forget_picture(s: &mut AppSettings) {
    s.extra.remove(KEY);
    s.extra.remove(KEPT_KEY);
}

/// Numbers answers to checks that run in the background: only the newest may be used, so a slow
/// older answer cannot undo what the person chose after asking.
#[derive(Debug, Default)]
pub struct Latest(u64);

impl Latest {
    /// A new request starts (or the choice changed): older answers are stale from now on.
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        self.0
    }
    pub fn current(&self) -> u64 {
        self.0
    }
    pub fn is_current(&self, id: u64) -> bool {
        self.0 == id
    }
}

// ---------------------------------------------------------------------------
// Checking a path and a file
// ---------------------------------------------------------------------------

/// The typed path, before touching the disk: a short single line with a picture extension.
pub fn check_path_text(text: &str) -> Result<(), String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("Enter the path of a picture.".into());
    }
    if t.chars().count() > MAX_PATH_CHARS {
        return Err("The path is too long.".into());
    }
    if t.chars().any(char::is_control) {
        return Err("The path has a character that is not allowed.".into());
    }
    let ext = Path::new(t)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext {
        Some(e) if EXTENSIONS.contains(&e.as_str()) => Ok(()),
        _ => Err("Use a PNG, JPEG, WebP, GIF or BMP picture.".into()),
    }
}

/// A source picture of these dimensions is acceptable.
pub fn check_dimensions(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("The picture is empty.".into());
    }
    if w > MAX_SIDE || h > MAX_SIDE {
        return Err(format!(
            "The picture is too large ({w} x {h}; most is {MAX_SIDE} on a side)."
        ));
    }
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(format!(
            "The picture has too many pixels ({w} x {h}; most is {} million).",
            MAX_PIXELS / 1_000_000
        ));
    }
    Ok(())
}

/// Size the picture is kept at: scaled down so the longest side is at most `max_side`
/// (clamped to `[MIN_TEXTURE_SIDE, TEXTURE_SIDE]`).
#[cfg(test)]
pub fn texture_size_for(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    scale_to_cap(w, h, max_side.clamp(MIN_TEXTURE_SIDE, TEXTURE_SIDE))
}

/// Size the picture is kept at: scaled down so the longest side is at most [`TEXTURE_SIDE`].
#[cfg(test)]
pub fn texture_size(w: u32, h: u32) -> (u32, u32) {
    texture_size_for(w, h, TEXTURE_SIDE)
}

fn format_ok(f: image::ImageFormat) -> bool {
    use image::ImageFormat as F;
    matches!(f, F::Png | F::Jpeg | F::WebP | F::Gif | F::Bmp)
}

fn header_limits_for(max_alloc: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = None;
    limits.max_image_height = None;
    limits.max_alloc = Some(max_alloc);
    limits
}

fn header_limits() -> image::Limits {
    header_limits_for(MAX_DECODE_BYTES)
}

fn decode_limits_for(max_alloc: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(max_alloc);
    limits
}

fn decode_limits() -> image::Limits {
    decode_limits_for(MAX_DECODE_BYTES)
}

/// Open `path` once and validate size, magic-byte format, and header dimensions without
/// decoding pixel data. Returns the rewound handle, detected format, and dimensions.
fn open_checked(path: &Path) -> Result<(std::fs::File, image::ImageFormat, (u32, u32)), String> {
    use std::io::{BufReader, Read, Seek};
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "That file does not exist.".to_string(),
        std::io::ErrorKind::PermissionDenied => "That file cannot be read.".to_string(),
        _ => "That file cannot be opened.".to_string(),
    })?;
    if !meta.is_file() {
        return Err("That is not a file.".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "The file is too large ({} MB; most is {} MB).",
            meta.len() / (1024 * 1024),
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    let mut file =
        std::fs::File::open(path).map_err(|_| "That file cannot be read.".to_string())?;
    let fmeta = file
        .metadata()
        .map_err(|_| "That file cannot be read.".to_string())?;
    if !fmeta.is_file() {
        return Err("That is not a file.".into());
    }
    if fmeta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "The file is too large ({} MB; most is {} MB).",
            fmeta.len() / (1024 * 1024),
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    // The format comes from the first bytes of the file, never from its name.
    let mut head = [0u8; 32];
    let n = file
        .read(&mut head)
        .map_err(|_| "That file cannot be read.".to_string())?;
    let format = match image::guess_format(&head[..n]) {
        Ok(f) if format_ok(f) => f,
        _ => return Err("That is not a PNG, JPEG, WebP, GIF or BMP picture.".into()),
    };
    file.rewind()
        .map_err(|_| "That file cannot be read.".to_string())?;
    let mut reader = image::ImageReader::with_format(BufReader::new(&mut file), format);
    // Leave dimension limits unset for header inspection so `check_dimensions` produces the
    // exact "too large" message instead of `ImageError::Limits(DimensionError)`.
    reader.limits(header_limits());
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| "The picture is damaged or not supported.".to_string())?;
    check_dimensions(w, h)?;
    file.rewind()
        .map_err(|_| "That file cannot be read.".to_string())?;
    Ok((file, format, (w, h)))
}

/// Look at the file without decoding it: size, format from its first bytes (not from its name)
/// and the dimensions from its header. Returns the dimensions.
pub fn check_file(path: &Path) -> Result<(u32, u32), String> {
    open_checked(path).map(|(_, _, dims)| dims)
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// A decoded raster image converted to BGRA for GPUI rendering.
pub(crate) struct DecodedImage {
    pub image: Arc<RenderImage>,
    /// Source dimensions reported by the decoded frame before any downscale.
    pub source_size: (u32, u32),
    /// Dimensions kept in memory after optional downscale.
    #[cfg_attr(not(test), allow(dead_code))]
    pub size: (u32, u32),
    /// Whether the source picture exceeded `max_side` and had to be downscaled.
    pub downscaled: bool,
}

fn scale_to_cap(w: u32, h: u32, cap: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= cap {
        return (w, h);
    }
    let s = f64::from(cap) / f64::from(longest);
    (
        ((f64::from(w) * s).round() as u32).max(1),
        ((f64::from(h) * s).round() as u32).max(1),
    )
}

fn decode_with_reader<R: std::io::BufRead + std::io::Seek>(
    reader: R,
    format: image::ImageFormat,
    cap: u32,
    limits: image::Limits,
) -> Result<DecodedImage, String> {
    let mut decoder = image::ImageReader::with_format(reader, format);
    decoder.limits(limits);
    let img = decoder
        .decode()
        .map_err(|_| "The picture is damaged, too large or not supported.".to_string())?;
    let mut rgba = img.into_rgba8();
    let (ow, oh) = (rgba.width(), rgba.height());
    let (tw, th) = scale_to_cap(ow, oh, cap);
    let downscaled = (tw, th) != (ow, oh);
    if downscaled {
        rgba = image::imageops::resize(&rgba, tw, th, image::imageops::FilterType::Triangle);
    }
    for px in rgba.pixels_mut() {
        px.0.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Ok(DecodedImage {
        image: Arc::new(RenderImage::new(vec![frame])),
        source_size: (ow, oh),
        size: (tw, th),
        downscaled,
    })
}

/// Validate magic bytes and header dimensions, decode within `max_alloc`, downscale to fit
/// `max_side` (clamped to `[1, TEXTURE_SIDE]`), and convert to BGRA for GPUI. Runs off the UI
/// thread; an animated GIF decodes its first frame.
pub(crate) fn decode_bytes(
    bytes: &[u8],
    max_side: u32,
    max_alloc: u64,
) -> Result<DecodedImage, String> {
    let format = match image::guess_format(bytes) {
        Ok(f) if format_ok(f) => f,
        _ => return Err("That is not a PNG, JPEG, WebP, GIF or BMP picture.".into()),
    };
    let mut header = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    header.limits(header_limits_for(max_alloc));
    let (w, h) = header
        .into_dimensions()
        .map_err(|_| "The picture is damaged or not supported.".to_string())?;
    check_dimensions(w, h)?;
    let cap = max_side.clamp(1, TEXTURE_SIDE);
    decode_with_reader(
        std::io::Cursor::new(bytes),
        format,
        cap,
        decode_limits_for(max_alloc),
    )
}

pub struct Loaded {
    pub image: Arc<RenderImage>,
    /// The size kept in memory (after scaling down).
    #[cfg_attr(not(test), allow(dead_code))]
    pub size: (u32, u32),
    /// The `max_side` cap used when decoding this picture.
    pub max_side: u32,
    /// Whether the source picture exceeded `max_side` and had to be downscaled.
    pub downscaled: bool,
}

/// A file of the background pack that is not there says so (and where to get it); any other
/// failure keeps its own sentence.
fn explain_missing(path: &Path, err: String) -> String {
    if !path.exists()
        && let Some(m) = crate::bg_pack::missing_message(path)
    {
        return m;
    }
    err
}

/// Check, decode within the limits, scale down and convert to what the renderer takes (BGRA).
/// Runs off the main thread; a GIF shows its first frame.
pub fn load(path: &Path, max_side: Option<u32>) -> Result<Loaded, String> {
    let (file, format, _) = open_checked(path).map_err(|e| explain_missing(path, e))?;
    let cap = max_side
        .unwrap_or(TEXTURE_SIDE)
        .clamp(MIN_TEXTURE_SIDE, TEXTURE_SIDE);
    let decoded = decode_with_reader(std::io::BufReader::new(file), format, cap, decode_limits())?;
    Ok(Loaded {
        image: decoded.image,
        size: decoded.size,
        max_side: cap,
        downscaled: decoded.downscaled,
    })
}

/// Like [`load`], but allows caps smaller than [`MIN_TEXTURE_SIDE`] (down to `1`) for compact UI
/// preview cards such as Settings -> Appearance / Background.
pub fn load_preview(path: &Path, max_side: u32) -> Result<Loaded, String> {
    let (file, format, _) = open_checked(path).map_err(|e| explain_missing(path, e))?;
    let cap = max_side.clamp(1, TEXTURE_SIDE);
    let decoded = decode_with_reader(std::io::BufReader::new(file), format, cap, decode_limits())?;
    Ok(Loaded {
        image: decoded.image,
        size: decoded.size,
        max_side: cap,
        downscaled: decoded.downscaled,
    })
}

// ---------------------------------------------------------------------------
// Loading on demand
// ---------------------------------------------------------------------------

/// A file as it was when read: a changed file is read again.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<SystemTime>,
    #[cfg(unix)]
    pub ctime: Option<(i64, i64)>,
    #[cfg(unix)]
    pub mode: u32,
}

/// Reads the file's metadata. This touches the disk: only ever call it off the UI thread (the
/// loading task and the re-check task do; `Cache::lookup` and `Cache::ready` never do).
pub fn stamp_of(path: &Path) -> Stamp {
    let m = std::fs::metadata(path).ok();
    #[cfg(unix)]
    let (ctime, mode) = {
        use std::os::unix::fs::MetadataExt;
        match &m {
            Some(m) => (Some((m.ctime(), m.ctime_nsec())), m.mode()),
            None => (None, 0),
        }
    };
    Stamp {
        path: path.to_path_buf(),
        len: m.as_ref().map_or(0, |m| m.len()),
        modified: m.and_then(|m| m.modified().ok()),
        #[cfg(unix)]
        ctime,
        #[cfg(unix)]
        mode,
    }
}

/// How the cache reads a file's stamp (replaced in tests to count disk access).
pub type StatFn = Arc<dyn Fn(&Path) -> Stamp + Send + Sync>;

#[derive(Clone, Debug)]
pub enum EntryState {
    /// Invalidated (file changed or retry requested): no load is running yet; the next lookup
    /// transitions to `Loading` and starts one.
    PendingReload,
    /// A background load with this monotonic generation token is in flight; `previous` keeps the
    /// prior texture on screen while a higher-resolution reload decodes.
    Loading {
        generation: u64,
        previous: Option<Arc<RenderImage>>,
    },
    Ready {
        image: Arc<RenderImage>,
        max_side: u32,
        downscaled: bool,
    },
    Failed(String),
}

struct Entry {
    /// The stamp the picture was read at (none before a load completes).
    stamp: Option<Stamp>,
    state: EntryState,
    /// Last time a pane asked for it (a counter, not a clock).
    used: u64,
}

/// What the root keeps: one decoded picture per path. Nothing here reads the disk; a file that
/// changed is noticed by `note_stamp`, fed from a background re-check.
pub struct Cache {
    map: HashMap<PathBuf, Entry>,
    tick: u64,
    next_gen: u64,
    stat: StatFn,
}

impl Entry {
    /// A background load is actively running (a `PendingReload` entry is not loading and may be
    /// evicted if unused).
    fn loading(&self) -> bool {
        matches!(self.state, EntryState::Loading { .. })
    }
}

impl Default for Cache {
    fn default() -> Self {
        Cache::with_stat(Arc::new(stamp_of))
    }
}

/// What a lookup found; `Start(gen)` means the caller must begin the load and pass `gen` to
/// [`Cache::finish_loaded`].
pub enum Lookup {
    Start(u64),
    Loading,
    Ready,
    Failed(String),
}

/// Most entries kept once none of the extra ones is in use or loading.
pub const KEEP: usize = 2;

impl Cache {
    pub fn with_stat(stat: StatFn) -> Cache {
        Cache {
            map: HashMap::new(),
            tick: 0,
            next_gen: 0,
            stat,
        }
    }

    fn alloc_gen(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1);
        self.next_gen
    }

    /// The function the background tasks use to read a stamp.
    pub fn stat_fn(&self) -> StatFn {
        self.stat.clone()
    }

    /// Mark the path as wanted now and say what to do about it. No disk access.
    #[cfg(test)]
    pub fn lookup(&mut self, path: &Path) -> Lookup {
        self.lookup_for(path, TEXTURE_SIDE)
    }

    /// Mark the path as wanted for `target_max_side` (clamped to `[MIN_TEXTURE_SIDE, TEXTURE_SIDE]`).
    /// If the cached image was downscaled at a smaller cap than `target_max_side`, starts a
    /// background reload while keeping the existing texture visible until the new load finishes.
    pub fn lookup_for(&mut self, path: &Path, target_max_side: u32) -> Lookup {
        let target = target_max_side.clamp(MIN_TEXTURE_SIDE, TEXTURE_SIDE);
        self.tick += 1;
        let tick = self.tick;
        let previous = match self.map.get_mut(path) {
            Some(e) => {
                e.used = tick;
                match &e.state {
                    EntryState::PendingReload => Some(None),
                    EntryState::Ready {
                        image,
                        max_side,
                        downscaled,
                    } => {
                        if *downscaled && target > *max_side {
                            Some(Some(image.clone()))
                        } else {
                            return Lookup::Ready;
                        }
                    }
                    EntryState::Failed(m) => return Lookup::Failed(m.clone()),
                    EntryState::Loading { .. } => return Lookup::Loading,
                }
            }
            None => None,
        };
        let generation = self.alloc_gen();
        if let Some(previous) = previous {
            if let Some(e) = self.map.get_mut(path) {
                e.state = EntryState::Loading {
                    generation,
                    previous,
                };
            }
        } else {
            self.map.insert(
                path.to_path_buf(),
                Entry {
                    stamp: None,
                    state: EntryState::Loading {
                        generation,
                        previous: None,
                    },
                    used: tick,
                },
            );
        }
        Lookup::Start(generation)
    }

    /// A load ended. Returns `(stored, replaced_image)`: `stored` is `true` if `generation`
    /// matched the active load, and `replaced_image` is any prior downscaled texture that should
    /// now be dropped from the window.
    pub fn finish_loaded(
        &mut self,
        path: &Path,
        generation: u64,
        stamp: Stamp,
        result: Result<Loaded, String>,
    ) -> (bool, Option<Arc<RenderImage>>) {
        let Some(e) = self.map.get_mut(path) else {
            return (false, None);
        };
        if !matches!(e.state, EntryState::Loading { generation: cur, .. } if cur == generation) {
            return (false, None);
        }
        e.stamp = Some(stamp);
        let next = match result {
            Ok(l) => EntryState::Ready {
                image: l.image,
                max_side: l.max_side,
                downscaled: l.downscaled,
            },
            Err(msg) => EntryState::Failed(msg),
        };
        let old = match std::mem::replace(&mut e.state, next) {
            EntryState::Loading { previous, .. } => previous,
            _ => None,
        };
        let old = old.filter(|i| !self.contains_image(i));
        (true, old)
    }

    #[cfg(test)]
    pub fn finish(
        &mut self,
        path: &Path,
        generation: u64,
        stamp: Stamp,
        result: Result<Arc<RenderImage>, String>,
    ) -> bool {
        self.finish_loaded(
            path,
            generation,
            stamp,
            result.map(|image| Loaded {
                image,
                size: (1, 1),
                max_side: TEXTURE_SIDE,
                downscaled: false,
            }),
        )
        .0
    }

    /// The decoded picture for this file, if it is loaded (or a prior downscaled version while a
    /// higher-resolution reload is in flight). No disk access.
    pub fn ready(&self, path: &Path) -> Option<Arc<RenderImage>> {
        match self.map.get(path) {
            Some(Entry {
                state:
                    EntryState::Ready { image, .. }
                    | EntryState::Loading {
                        previous: Some(image),
                        ..
                    },
                ..
            }) => Some(image.clone()),
            _ => None,
        }
    }

    /// Mark every picture that failed to load for another try at the next lookup (a failure can be
    /// temporary: a share that was offline, a file still being written). Returns whether there was
    /// any.
    pub fn retry_failed(&mut self) -> bool {
        let mut any = false;
        for e in self.map.values_mut() {
            if matches!(e.state, EntryState::Failed(_)) {
                e.state = EntryState::PendingReload;
                any = true;
            }
        }
        any
    }

    /// Forget what is cached for the paths `pred` accepts (their files were written or deleted by
    /// the app itself), so the next lookup loads them again at once. A load that is running is
    /// left alone. Returns whether any entry was reset and the pictures to drop from the window.
    pub fn invalidate_where(
        &mut self,
        pred: impl Fn(&Path) -> bool,
    ) -> (bool, Vec<Arc<RenderImage>>) {
        let mut any = false;
        let mut old: Vec<Arc<RenderImage>> = Vec::new();
        for (p, e) in self.map.iter_mut() {
            if e.loading() || matches!(e.state, EntryState::PendingReload) || !pred(p) {
                continue;
            }
            any = true;
            if let EntryState::Ready { image, .. } =
                std::mem::replace(&mut e.state, EntryState::PendingReload)
            {
                old.push(image);
            }
        }
        let mut dropped: Vec<Arc<RenderImage>> = Vec::new();
        for i in old {
            if !self.contains_image(&i) && !dropped.iter().any(|d| Arc::ptr_eq(d, &i)) {
                dropped.push(i);
            }
        }
        (any, dropped)
    }

    /// Paths worth re-checking on disk (those not being loaded or awaiting reload right now).
    pub fn to_check(&self) -> Vec<PathBuf> {
        self.map
            .iter()
            .filter(|(_, e)| {
                !matches!(
                    e.state,
                    EntryState::Loading { .. } | EntryState::PendingReload
                )
            })
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn contains_image(&self, img: &Arc<RenderImage>) -> bool {
        self.map.values().any(|e| {
            matches!(
                &e.state,
                EntryState::Ready { image: other, .. }
                | EntryState::Loading { previous: Some(other), .. }
                if Arc::ptr_eq(other, img)
            )
        })
    }

    /// A fresh stamp from the background re-check. When it differs from the one the picture was
    /// read at, the picture is forgotten and the next lookup starts a load. Returns whether it
    /// changed and the picture to drop from the window (only if no other cache slot references it).
    pub fn note_stamp(&mut self, path: &Path, stamp: Stamp) -> (bool, Option<Arc<RenderImage>>) {
        let Some(e) = self.map.get_mut(path) else {
            return (false, None);
        };
        if matches!(
            e.state,
            EntryState::Loading { .. } | EntryState::PendingReload
        ) || e.stamp.as_ref() == Some(&stamp)
        {
            return (false, None);
        }
        let old = match std::mem::replace(&mut e.state, EntryState::PendingReload) {
            EntryState::Ready { image, .. } => Some(image),
            _ => None,
        };
        let old = old.filter(|i| !self.contains_image(i));
        (true, old)
    }

    /// Forget the least recently used entries beyond `KEEP` that no pane uses and that are not
    /// loading (one waiting for a restart is not). Returns the pictures to drop from the window
    /// (excluding any still referenced by another cache slot).
    pub fn evict(&mut self, in_use: &[PathBuf]) -> Vec<Arc<RenderImage>> {
        let mut dropped = Vec::new();
        while self.map.len() > KEEP {
            let victim = self
                .map
                .iter()
                .filter(|(p, e)| !e.loading() && !in_use.contains(p))
                .min_by_key(|(_, e)| e.used)
                .map(|(p, _)| p.clone());
            let Some(p) = victim else { break };
            if let Some(Entry {
                state: EntryState::Ready { image, .. },
                ..
            }) = self.map.remove(&p)
                && !self.contains_image(&image)
                && !dropped.iter().any(|d| Arc::ptr_eq(d, &image))
            {
                dropped.push(image);
            }
        }
        dropped
    }

    /// Drop every cached entry, returning all unique decoded pictures to remove from the window.
    #[cfg(test)]
    pub fn clear(&mut self) -> Vec<Arc<RenderImage>> {
        let mut dropped: Vec<Arc<RenderImage>> = Vec::new();
        for (_, entry) in self.map.drain() {
            match entry.state {
                EntryState::Ready { image, .. }
                | EntryState::Loading {
                    previous: Some(image),
                    ..
                } if !dropped.iter().any(|d| Arc::ptr_eq(d, &image)) => {
                    dropped.push(image);
                }
                _ => {}
            }
        }
        dropped
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

/// Why the picture is not shown, set by the root for the settings page: the failure of the tab in
/// front, with the layer that picture comes from (see `bg_effect::Layer`).
#[derive(Default)]
pub struct Failure {
    pub why: Option<String>,
    pub layer: crate::bg_effect::Layer,
    /// The picture the failure is about, so a reader whose settings moved on to another picture
    /// (the page changes `self.s` before the windows apply it) does not take it for its own.
    pub path: Option<PathBuf>,
}
impl gpui::Global for Failure {}

impl Failure {
    /// The sentence for the picture row of the global settings: only a failure of the global
    /// picture belongs there.
    pub fn under_global(&self) -> Option<&str> {
        self.why.as_deref().filter(|_| self.layer.is_global())
    }

    /// Whether this is the failure of the picture `path` (and there is one).
    pub fn is_for(&self, path: Option<&Path>) -> bool {
        self.why.is_some() && path.is_some() && self.path.as_deref() == path
    }

    /// The sentence for a failure of the picture of the tab in front when that is not the global
    /// one ("In this tab (profile P): The picture is not shown: ...").
    pub fn in_tab(&self) -> Option<String> {
        if self.layer.is_global() {
            return None;
        }
        self.why
            .as_deref()
            .map(|w| self.layer.worded(&format!("The picture is not shown: {w}")))
    }
}

// ---------------------------------------------------------------------------
// Where the picture goes
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The rectangles to draw, relative to the top left of an `area` (width, height), for a picture
/// of `img` (width, height) in the same units. The caller clips to the area.
pub fn placements(fit: Fit, pos: Position, img: (f32, f32), area: (f32, f32)) -> Vec<Rect> {
    let (iw, ih) = img;
    let (aw, ah) = area;
    if !(iw > 0.0 && ih > 0.0 && aw > 0.0 && ah > 0.0) {
        return Vec::new();
    }
    let (ax, ay) = pos.anchor();
    let one = |scale: f32| {
        let (w, h) = (iw * scale, ih * scale);
        vec![Rect {
            x: (aw - w) * ax,
            y: (ah - h) * ay,
            w,
            h,
        }]
    };
    match fit {
        Fit::Fill => one((aw / iw).max(ah / ih)),
        Fit::Contain => one((aw / iw).min(ah / ih)),
        Fit::Center => one(1.0),
        Fit::Tile => {
            let mut scale = 1.0f32;
            let count = |s: f32| ((aw / (iw * s)).ceil() + 1.0) * ((ah / (ih * s)).ceil() + 1.0);
            while count(scale) > MAX_TILES as f32 {
                scale *= 1.5;
            }
            let (tw, th) = (iw * scale, ih * scale);
            // The tile grid is anchored like a single picture would be, then extended to cover.
            let mut x0 = (aw - tw) * ax;
            let mut y0 = (ah - th) * ay;
            x0 -= (x0 / tw).ceil() * tw;
            y0 -= (y0 / th).ceil() * th;
            let mut out = Vec::new();
            let mut y = y0;
            while y < ah {
                let mut x = x0;
                while x < aw {
                    out.push(Rect { x, y, w: tw, h: th });
                    x += tw;
                }
                y += th;
            }
            out
        }
    }
}

/// What a terminal view paints: the decoded picture and how.
#[derive(Clone, Debug)]
pub struct Paint {
    pub image: Arc<RenderImage>,
    pub fit: Fit,
    pub position: Position,
    /// 0.0 to 0.9.
    pub dim: f32,
}

impl PartialEq for Paint {
    fn eq(&self, o: &Self) -> bool {
        self.image == o.image
            && self.fit == o.fit
            && self.position == o.position
            && self.dim == o.dim
    }
}

/// Paint the picture over `bounds`, then the dimming layer in `background`.
pub fn paint(window: &mut Window, bounds: Bounds<Pixels>, p: &Paint, background: Hsla) {
    let sf = window.scale_factor().max(0.1);
    let dev = p.image.size(0);
    let img = (dev.width.0 as f32 / sf, dev.height.0 as f32 / sf);
    let area = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let rects = placements(p.fit, p.position, img, area);
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for r in rects {
            let b = Bounds::new(
                point(bounds.origin.x + px(r.x), bounds.origin.y + px(r.y)),
                size(px(r.w), px(r.h)),
            );
            let _ = window.paint_image(b, Corners::default(), p.image.clone(), 0, false);
        }
    });
    if p.dim > 0.0 {
        let mut c = background;
        c.a = p.dim;
        window.paint_quad(fill(bounds, c));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn profile_failure_is_not_drawn_under_the_global_picture_row() {
        use crate::bg_effect::Layer;
        let profile = Failure {
            why: Some("The file is gone.".into()),
            layer: Layer::Tab("profile Work".into()),
            path: None,
        };
        assert_eq!(profile.under_global(), None);
        assert_eq!(
            profile.in_tab().as_deref(),
            Some("In this tab (profile Work): The picture is not shown: The file is gone.")
        );
        let global = Failure {
            why: Some("The file is gone.".into()),
            layer: Layer::Global,
            path: Some(PathBuf::from("/pics/a.png")),
        };
        assert!(global.is_for(Some(Path::new("/pics/a.png"))));
        assert!(!global.is_for(Some(Path::new("/pics/b.png"))));
        assert!(!global.is_for(None));
        assert_eq!(global.under_global(), Some("The file is gone."));
        assert_eq!(global.in_tab(), None);
        assert_eq!(Failure::default().under_global(), None);
    }

    fn with(pairs: &[(&str, serde_json::Value)]) -> AppSettings {
        let mut s = AppSettings::default();
        for (k, v) in pairs {
            s.extra.insert((*k).into(), v.clone());
        }
        s
    }

    #[test]
    fn solid_keeps_the_chosen_picture_and_image_brings_it_back() {
        let mut s = with(&[(KEY, json!("C:/pics/a.png"))]);
        hide_picture(&mut s);
        assert_eq!(spec_of(&s), None, "not shown");
        assert_eq!(s.extra[KEPT_KEY], json!("C:/pics/a.png"), "not deleted");
        assert!(show_kept(&mut s));
        assert_eq!(spec_of(&s).map(|x| x.path), Some("C:/pics/a.png".into()));
        assert!(!s.extra.contains_key(KEPT_KEY));
        assert!(!show_kept(&mut s), "nothing kept now");
        // Hiding with nothing shown keeps what was kept earlier.
        let mut s = with(&[(KEPT_KEY, json!("b.png"))]);
        hide_picture(&mut s);
        assert_eq!(s.extra[KEPT_KEY], json!("b.png"));
        // A picture that is shown is not replaced by the kept one.
        let mut s = with(&[(KEY, json!("a.png")), (KEPT_KEY, json!("b.png"))]);
        assert!(!show_kept(&mut s));
        assert_eq!(s.extra[KEY], json!("a.png"));
        // Remove forgets both.
        forget_picture(&mut s);
        assert!(!s.extra.contains_key(KEY) && !s.extra.contains_key(KEPT_KEY));
    }

    #[test]
    fn only_the_newest_background_check_counts() {
        let mut l = Latest::default();
        let first = l.next();
        let second = l.next();
        assert!(!l.is_current(first), "the older submit must not win");
        assert!(l.is_current(second));
        // Choosing Solid while a check runs (the settings page bumps the counter) drops it.
        let in_flight = l.next();
        let _solid_chosen = l.next();
        assert!(!l.is_current(in_flight));
    }

    #[test]
    fn no_path_means_no_image() {
        assert_eq!(spec_of(&AppSettings::default()), None);
        assert_eq!(spec_of(&with(&[(KEY, json!(""))])), None);
        assert_eq!(spec_of(&with(&[(KEY, json!("   "))])), None);
        assert_eq!(spec_of(&with(&[(KEY, json!(5))])), None);
    }

    #[test]
    fn the_spec_reads_fit_position_and_dim_with_defaults() {
        let s = spec_of(&with(&[(KEY, json!("/p/a.png"))])).unwrap();
        assert_eq!(
            (s.fit, s.position, s.dim),
            (Fit::Fill, Position::Center, DEFAULT_DIM)
        );
        let s = spec_of(&with(&[
            (KEY, json!(" /p/a.png ")),
            (FIT_KEY, json!("tile")),
            (POSITION_KEY, json!("bottom_right")),
            (DIM_KEY, json!(30)),
        ]))
        .unwrap();
        assert_eq!(s.path, PathBuf::from("/p/a.png"));
        assert_eq!(
            (s.fit, s.position, s.dim),
            (Fit::Tile, Position::BottomRight, 30)
        );
        // Out of range or unknown values fall back / clamp.
        let s = spec_of(&with(&[
            (KEY, json!("/p/a.png")),
            (FIT_KEY, json!("zoom")),
            (DIM_KEY, json!(500)),
        ]))
        .unwrap();
        assert_eq!((s.fit, s.dim), (Fit::Fill, MAX_DIM));
    }

    #[test]
    fn stored_names_round_trip_and_match_the_registry() {
        use nekoterm_store::settings_registry::{Kind, find};
        for f in Fit::ALL {
            assert_eq!(Fit::parse(f.stored()), f);
        }
        for p in Position::ALL {
            assert_eq!(Position::parse(p.stored()), p);
        }
        let Kind::Choice(c) = find(FIT_KEY).unwrap().kind else {
            panic!()
        };
        assert_eq!(
            c.iter().map(|c| c.value).collect::<Vec<_>>(),
            Fit::ALL.map(Fit::stored)
        );
        let Kind::Choice(c) = find(POSITION_KEY).unwrap().kind else {
            panic!()
        };
        let mut have: Vec<_> = c.iter().map(|c| c.value).collect();
        let mut want: Vec<_> = Position::ALL.map(Position::stored).to_vec();
        have.sort_unstable();
        want.sort_unstable();
        assert_eq!(have, want);
        let Kind::Int { min, max } = find(DIM_KEY).unwrap().kind else {
            panic!()
        };
        assert_eq!((min, max), (0, i64::from(MAX_DIM)));
        assert_eq!(
            find(DIM_KEY).unwrap().default.effective_json(),
            json!(DEFAULT_DIM)
        );
        assert!(find(KEY).unwrap().local_path);
    }

    #[test]
    fn typed_paths_are_checked_before_the_disk() {
        assert!(check_path_text("C:/Pictures/a.PNG").is_ok());
        assert!(check_path_text("  /x/y.jpeg ").is_ok());
        assert!(check_path_text("/x/y.webp").is_ok());
        assert!(check_path_text("").is_err());
        assert!(check_path_text("   ").is_err());
        assert!(check_path_text("/x/y.svg").unwrap_err().contains("PNG"));
        assert!(check_path_text("/x/y").is_err());
        assert!(check_path_text("/x/\ny.png").is_err());
        assert!(check_path_text(&format!("/{}.png", "a".repeat(2000))).is_err());
    }

    #[test]
    fn dimensions_are_bounded() {
        assert!(check_dimensions(1920, 1080).is_ok());
        assert!(check_dimensions(0, 10).is_err());
        assert!(
            check_dimensions(MAX_SIDE + 1, 10)
                .unwrap_err()
                .contains("too large")
        );
        assert!(
            check_dimensions(8000, 8000)
                .unwrap_err()
                .contains("too many pixels")
        );
        assert!(check_dimensions(6000, 6000).is_ok());
    }

    #[test]
    fn oversized_png_header_reports_too_large_for_check_file_and_load() {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        fn chunk(tag: [u8; 4], data: &[u8], out: &mut Vec<u8>) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(&tag);
            out.extend_from_slice(data);
            let mut body = Vec::with_capacity(4 + data.len());
            body.extend_from_slice(&tag);
            body.extend_from_slice(data);
            out.extend_from_slice(&crc32(&body).to_be_bytes());
        }

        let mut png = Vec::from([0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&(MAX_SIDE + 1).to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(*b"IHDR", &ihdr, &mut png);
        chunk(
            *b"IDAT",
            &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
            &mut png,
        );
        chunk(*b"IEND", &[], &mut png);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        std::fs::write(&path, &png).unwrap();

        let err_check = check_file(&path).unwrap_err();
        assert!(err_check.contains("too large"), "{err_check}");
        let err_load = match load(&path, None) {
            Ok(_) => panic!("expected oversized PNG to fail"),
            Err(e) => e,
        };
        assert!(err_load.contains("too large"), "{err_load}");
    }

    #[test]
    fn big_pictures_are_kept_smaller() {
        assert_eq!(texture_size(1920, 1080), (1920, 1080));
        assert_eq!(texture_size(7680, 4320), (3840, 2160));
        assert_eq!(texture_size(1000, 8000), (480, 3840));
        assert_eq!(texture_size(16000, 1), (3840, 1));
    }

    #[test]
    fn files_are_judged_by_their_content_and_say_why() {
        let dir = tempfile::tempdir().unwrap();
        // A real picture passes.
        let ok = dir.path().join("a.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 20, 30, 255]))
            .save(&ok)
            .unwrap();
        assert_eq!(check_file(&ok), Ok((40, 20)));
        let loaded = load(&ok, None).unwrap();
        assert_eq!(loaded.size, (40, 20));
        // BGRA: the blue and red bytes are swapped.
        assert_eq!(loaded.image.as_bytes(0).unwrap()[..4], [30, 20, 10, 255]);
        // A text file with a picture name is not a picture.
        let fake = dir.path().join("b.png");
        std::fs::write(&fake, "hello, not a picture").unwrap();
        assert!(check_file(&fake).unwrap_err().contains("not a PNG"));
        assert!(load(&fake, None).is_err());
        // A file that is not there, and a folder.
        assert!(
            check_file(&dir.path().join("nope.png"))
                .unwrap_err()
                .contains("does not exist")
        );
        assert!(check_file(dir.path()).unwrap_err().contains("not a file"));
        // A truncated picture is reported, not a crash.
        let bytes = std::fs::read(&ok).unwrap();
        let cut = dir.path().join("c.png");
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        assert!(load(&cut, None).is_err());
    }

    #[test]
    fn a_file_over_the_size_cap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.png");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        let e = check_file(&big).unwrap_err();
        assert!(e.contains("too large"), "{e}");
        assert!(load(&big, None).is_err());
    }

    #[test]
    fn max_side_clamps_between_1920_and_texture_side_and_scales_loaded_image() {
        // Below MIN_TEXTURE_SIDE clamps up to 1920; above TEXTURE_SIDE clamps down to 3840.
        assert_eq!(texture_size_for(1920, 1080, 800), (1920, 1080));
        assert_eq!(texture_size_for(2560, 1440, 800), (1920, 1080));
        assert_eq!(texture_size_for(3840, 2160, 800), (1920, 1080));
        assert_eq!(texture_size_for(3840, 2160, 2560), (2560, 1440));
        assert_eq!(texture_size_for(7680, 4320, 9999), (3840, 2160));

        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("wide.png");
        image::RgbaImage::from_pixel(2400, 1200, image::Rgba([1, 2, 3, 255]))
            .save(&big)
            .unwrap();
        let loaded = load(&big, Some(1920)).unwrap();
        assert_eq!(loaded.size, (1920, 960));
    }

    #[test]
    fn fill_covers_fit_contains_center_keeps_size() {
        let area = (200.0, 100.0);
        let img = (100.0, 100.0);
        let r = placements(Fit::Fill, Position::Center, img, area);
        assert_eq!(
            r,
            vec![Rect {
                x: 0.0,
                y: -50.0,
                w: 200.0,
                h: 200.0
            }]
        );
        let r = placements(Fit::Contain, Position::Center, img, area);
        assert_eq!(
            r,
            vec![Rect {
                x: 50.0,
                y: 0.0,
                w: 100.0,
                h: 100.0
            }]
        );
        let r = placements(Fit::Center, Position::Center, (400.0, 50.0), area);
        assert_eq!(
            r,
            vec![Rect {
                x: -100.0,
                y: 25.0,
                w: 400.0,
                h: 50.0
            }]
        );
    }

    #[test]
    fn position_moves_the_picture_within_the_free_space() {
        let area = (200.0, 100.0);
        let img = (100.0, 50.0);
        let at = |p| placements(Fit::Center, p, img, area)[0];
        assert_eq!(
            (at(Position::TopLeft).x, at(Position::TopLeft).y),
            (0.0, 0.0)
        );
        assert_eq!(
            (at(Position::BottomRight).x, at(Position::BottomRight).y),
            (100.0, 50.0)
        );
        assert_eq!((at(Position::Top).x, at(Position::Top).y), (50.0, 0.0));
        assert_eq!((at(Position::Left).x, at(Position::Left).y), (0.0, 25.0));
    }

    #[test]
    fn tiles_cover_the_area_from_the_anchor() {
        let area = (250.0, 120.0);
        let t = placements(Fit::Tile, Position::TopLeft, (100.0, 50.0), area);
        assert_eq!(
            t[0],
            Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 50.0
            }
        );
        assert_eq!(t.len(), 3 * 3);
        // Every point of the area is inside some tile.
        for (px, py) in [(0.0, 0.0), (249.0, 119.0), (130.0, 60.0)] {
            assert!(
                t.iter()
                    .any(|r| px >= r.x && px < r.x + r.w && py >= r.y && py < r.y + r.h),
                "{px},{py}"
            );
        }
        // Centered: a tile sits in the middle, others cover the rest.
        let t = placements(Fit::Tile, Position::Center, (100.0, 50.0), area);
        assert!(t.iter().any(|r| r.x == 75.0 && r.y == 35.0));
        for (px, py) in [(0.0, 0.0), (249.0, 119.0)] {
            assert!(
                t.iter()
                    .any(|r| px >= r.x && px < r.x + r.w && py >= r.y && py < r.y + r.h)
            );
        }
    }

    #[test]
    fn a_tiny_tile_is_enlarged_instead_of_drawing_thousands() {
        let t = placements(Fit::Tile, Position::TopLeft, (2.0, 2.0), (1600.0, 900.0));
        assert!(t.len() as u32 <= MAX_TILES, "{}", t.len());
        assert!(!t.is_empty());
    }

    #[test]
    fn empty_sizes_draw_nothing() {
        assert!(placements(Fit::Fill, Position::Center, (0.0, 10.0), (10.0, 10.0)).is_empty());
        assert!(placements(Fit::Tile, Position::Center, (10.0, 10.0), (0.0, 10.0)).is_empty());
    }

    fn img() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]))
    }

    fn stamp(p: &Path, len: u64) -> Stamp {
        Stamp {
            path: p.to_path_buf(),
            len,
            modified: None,
            #[cfg(unix)]
            ctime: None,
            #[cfg(unix)]
            mode: 0,
        }
    }

    fn pics(n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| PathBuf::from(format!("/pics/{i}.png")))
            .collect()
    }

    /// Asks for each path, finishing the load of those in `ready` (with this picture).
    fn load_into(c: &mut Cache, p: &Path, ok: Option<Arc<RenderImage>>) {
        let Lookup::Start(generation) = c.lookup(p) else {
            panic!("expected Start");
        };
        if let Some(i) = ok {
            assert!(c.finish(p, generation, stamp(p, 1), Ok(i)));
        }
    }

    #[test]
    fn invalidating_resets_only_the_matching_idle_entries() {
        let all = pics(3);
        let mut c = Cache::default();
        load_into(&mut c, &all[0], Some(img()));
        // A failed one (a picture whose file was missing when it was asked for).
        let Lookup::Start(g) = c.lookup(&all[1]) else {
            panic!("expected Start");
        };
        c.finish(&all[1], g, stamp(&all[1], 0), Err("gone".into()));
        load_into(&mut c, &all[2], Some(img()));
        let (any, dropped) = c.invalidate_where(|p| p != all[2].as_path());
        assert!(any);
        // Only the Ready picture has a texture to drop.
        assert_eq!(dropped.len(), 1);
        // Both reloaded at the next lookup, with no wait for the 30 s re-check.
        assert!(matches!(c.lookup(&all[0]), Lookup::Start(_)));
        assert!(matches!(c.lookup(&all[1]), Lookup::Start(_)));
        assert!(matches!(c.lookup(&all[2]), Lookup::Ready));
        // Nothing idle left to match: no change.
        let (any, _) = c.invalidate_where(|p| p == all[2].as_path());
        assert!(any);
        let (any, dropped) = c.invalidate_where(|_| false);
        assert!(!any && dropped.is_empty());
    }

    #[test]
    fn a_failed_picture_is_tried_again_when_asked_even_if_the_file_is_unchanged() {
        let p = PathBuf::from("/pics/a.png");
        let mut c = Cache::default();
        let Lookup::Start(g1) = c.lookup(&p) else {
            panic!("expected Start");
        };
        c.finish(&p, g1, stamp(&p, 1), Err("share offline".into()));
        assert!(matches!(c.lookup(&p), Lookup::Failed(_)));
        assert!(
            !c.note_stamp(&p, stamp(&p, 1)).0,
            "same stamp: no retry by stamp"
        );
        assert!(c.retry_failed());
        assert!(
            matches!(c.lookup(&p), Lookup::Start(_)),
            "starts a new load"
        );
        assert!(matches!(c.lookup(&p), Lookup::Loading));
        assert!(!c.retry_failed(), "nothing failed now");
        let q = PathBuf::from("/pics/b.png");
        let Lookup::Start(g2) = c.lookup(&q) else {
            panic!("expected Start");
        };
        c.finish(&q, g2, stamp(&q, 1), Ok(img()));
        assert!(!c.retry_failed(), "a good picture is not reloaded");
        assert!(matches!(c.lookup(&q), Lookup::Ready));
    }

    #[test]
    fn the_cache_loads_once_and_notices_a_changed_file() {
        let p = PathBuf::from("/pics/a.png");
        let mut c = Cache::default();
        let Lookup::Start(g1) = c.lookup(&p) else {
            panic!("expected Start");
        };
        assert!(matches!(c.lookup(&p), Lookup::Loading));
        c.finish(&p, g1, stamp(&p, 1), Err("bad".into()));
        assert!(matches!(c.lookup(&p), Lookup::Failed(e) if e == "bad"));
        // The same stamp again: nothing to do.
        assert!(!c.note_stamp(&p, stamp(&p, 1)).0);
        assert!(matches!(c.lookup(&p), Lookup::Failed(_)));
        // The file changed: the next lookup starts a load, once.
        assert!(c.note_stamp(&p, stamp(&p, 2)).0);
        assert!(matches!(c.lookup(&p), Lookup::Start(_)));
        assert!(matches!(c.lookup(&p), Lookup::Loading));
        assert_eq!(c.len(), 1);
        // While loading a stamp is not looked at.
        assert!(!c.note_stamp(&p, stamp(&p, 3)).0);
    }

    #[test]
    fn many_pictures_in_use_are_never_evicted_or_reloaded() {
        let all = pics(KEEP + 3);
        let mut c = Cache::default();
        for p in &all {
            load_into(&mut c, p, Some(img()));
        }
        assert!(c.evict(&all).is_empty());
        for p in &all {
            assert!(matches!(c.lookup(p), Lookup::Ready), "{p:?}");
            assert!(c.ready(p).is_some());
        }
        assert_eq!(c.len(), KEEP + 3);
    }

    #[test]
    fn cache_keep_cap_is_two() {
        assert_eq!(KEEP, 2);
        let all = pics(4);
        let imgs: Vec<_> = (0..4).map(|_| img()).collect();
        let mut c = Cache::default();
        for (p, i) in all.iter().zip(&imgs) {
            load_into(&mut c, p, Some(i.clone()));
        }
        let dropped = c.evict(&[]);
        assert_eq!(c.len(), 2);
        assert_eq!(dropped.len(), 2);
        assert!(Arc::ptr_eq(&dropped[0], &imgs[0]));
        assert!(Arc::ptr_eq(&dropped[1], &imgs[1]));
    }

    #[test]
    fn evict_skips_image_still_referenced_by_another_slot() {
        let shared = img();
        let all = pics(3);
        let mut c = Cache::default();
        load_into(&mut c, &all[0], Some(shared.clone()));
        load_into(&mut c, &all[1], Some(shared.clone()));
        load_into(&mut c, &all[2], Some(img()));
        // all[0] is evicted, but all[1] still holds `shared`: do not return it for GPU drop.
        let dropped = c.evict(&all[1..]);
        assert!(dropped.is_empty());
        assert_eq!(c.len(), 2);
        // Clearing drops each unique image once.
        let cleared = c.clear();
        assert_eq!(cleared.len(), 2);
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn eviction_takes_the_oldest_unused_ready_ones_and_reports_them() {
        let all = pics(6);
        let imgs: Vec<_> = (0..6).map(|_| img()).collect();
        let mut c = Cache::default();
        for (i, p) in all.iter().enumerate() {
            match i {
                3 => {
                    // Still loading.
                    assert!(matches!(c.lookup(p), Lookup::Start(_)));
                }
                2 => {
                    let Lookup::Start(g) = c.lookup(p) else {
                        panic!("expected Start");
                    };
                    c.finish(p, g, stamp(p, 1), Err("bad".into()));
                }
                _ => load_into(&mut c, p, Some(imgs[i].clone())),
            }
        }
        // Only the second picture is in use.
        let dropped = c.evict(&all[1..2]);
        // Six entries, two kept: the oldest four that are neither in use nor loading go
        // (0, the failed 2, 4, and 5); only the Ready pictures among them are reported.
        assert_eq!(dropped.len(), 3);
        assert!(Arc::ptr_eq(&dropped[0], &imgs[0]));
        assert!(Arc::ptr_eq(&dropped[1], &imgs[4]));
        assert!(Arc::ptr_eq(&dropped[2], &imgs[5]));
        assert_eq!(c.len(), KEEP);
        assert!(
            matches!(c.lookup(&all[3]), Lookup::Loading),
            "loading survives"
        );
        assert!(c.ready(&all[1]).is_some(), "in use survives");
        assert!(c.ready(&all[0]).is_none());
        // Using a picture again keeps it within the KEEP limit.
        assert!(matches!(c.lookup(&all[1]), Lookup::Ready));
        assert!(c.evict(&all[1..2]).is_empty(), "two is within the limit");
    }

    #[test]
    fn an_unused_entry_waiting_for_a_restart_is_evicted() {
        let all = pics(KEEP + 1);
        let mut c = Cache::default();
        for p in &all {
            load_into(&mut c, p, Some(img()));
        }
        // The first file changed (it now waits for a restart) and no pane asks for it again.
        let (changed, _) = c.note_stamp(&all[0], stamp(&all[0], 99));
        assert!(changed);
        // Every other entry is in use, so only the waiting one can go.
        c.evict(&all[1..]);
        assert_eq!(c.len(), KEEP, "the cache is back within the limit");
    }

    #[test]
    fn a_changed_file_reports_the_old_picture_for_dropping() {
        let p = PathBuf::from("/pics/a.png");
        let mut c = Cache::default();
        let first = img();
        load_into(&mut c, &p, Some(first.clone()));
        let (changed, old) = c.note_stamp(&p, stamp(&p, 9));
        assert!(changed);
        assert!(Arc::ptr_eq(&old.unwrap(), &first));
        assert!(c.ready(&p).is_none());
        let Lookup::Start(g2) = c.lookup(&p) else {
            panic!("expected Start");
        };
        // The result of the new load is accepted.
        assert!(c.finish(&p, g2, stamp(&p, 9), Ok(img())));
        // A result for an entry that is gone brings nothing back.
        assert!(!c.finish(Path::new("/gone.png"), 999, stamp(&p, 1), Ok(img())));
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn stale_load_completion_cannot_overwrite_newer_load_or_ready_entry() {
        let p = PathBuf::from("/pics/a.png");
        let mut c = Cache::default();
        let Lookup::Start(g1) = c.lookup(&p) else {
            panic!("expected Start");
        };
        let first = img();
        assert!(c.finish(&p, g1, stamp(&p, 1), Ok(first.clone())));
        // File changed, starting a second load with a newer generation.
        assert!(c.note_stamp(&p, stamp(&p, 2)).0);
        let Lookup::Start(g2) = c.lookup(&p) else {
            panic!("expected Start");
        };
        assert_ne!(g1, g2);
        // A stale completion from g1 must be ignored while g2 is loading.
        assert!(!c.finish(&p, g1, stamp(&p, 1), Err("stale".into())));
        assert!(matches!(c.lookup(&p), Lookup::Loading));
        // Completing g2 installs the newer image.
        let second = img();
        assert!(c.finish(&p, g2, stamp(&p, 2), Ok(second.clone())));
        assert!(Arc::ptr_eq(&c.ready(&p).unwrap(), &second));
        // Even after g2 completes, a late g1 completion cannot overwrite Ready.
        assert!(!c.finish(&p, g1, stamp(&p, 1), Ok(first)));
        assert!(Arc::ptr_eq(&c.ready(&p).unwrap(), &second));
    }

    #[test]
    fn asking_for_a_picture_never_touches_the_disk() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let mut c = Cache::with_stat(Arc::new(move |p: &Path| {
            n2.fetch_add(1, Ordering::SeqCst);
            stamp(p, 1)
        }));
        let p = PathBuf::from("/pics/a.png");
        let Lookup::Start(g) = c.lookup(&p) else {
            panic!("expected Start");
        };
        for _ in 0..3 {
            let _ = c.lookup(&p);
            let _ = c.ready(&p);
        }
        c.finish(&p, g, stamp(&p, 1), Ok(img()));
        for _ in 0..3 {
            let _ = c.lookup(&p);
            let _ = c.ready(&p);
            let _ = c.to_check();
        }
        assert_eq!(n.load(Ordering::SeqCst), 0, "no stat on the UI thread");
        // The background tasks get the function and use it.
        (c.stat_fn())(&p);
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn chmod_changes_the_stamp_so_permission_recovery_reloads_a_failed_image() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        std::fs::write(&p, b"not-an-image").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = stamp_of(&p);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let readable = stamp_of(&p);
        assert_ne!(unreadable, readable);
    }

    #[test]
    fn downscaled_cache_entry_reloads_when_max_side_increases_but_native_does_not() {
        let mut c = Cache::default();
        let p = PathBuf::from("/pics/4k.png");
        let Lookup::Start(g1) = c.lookup_for(&p, 1920) else {
            panic!("expected Start");
        };
        let img_1080 = img();
        let (stored, old) = c.finish_loaded(
            &p,
            g1,
            stamp(&p, 1),
            Ok(Loaded {
                image: img_1080.clone(),
                size: (1920, 1080),
                max_side: 1920,
                downscaled: true,
            }),
        );
        assert!(stored);
        assert!(old.is_none());
        assert!(matches!(c.lookup_for(&p, 1920), Lookup::Ready));

        // Moving to a 4K display triggers a reload while keeping the 1080p texture visible.
        let Lookup::Start(g2) = c.lookup_for(&p, 3840) else {
            panic!("expected reload Start when max_side increases for downscaled image");
        };
        assert!(matches!(c.lookup_for(&p, 3840), Lookup::Loading));
        assert!(Arc::ptr_eq(&c.ready(&p).unwrap(), &img_1080));

        let img_4k = img();
        let (stored, old) = c.finish_loaded(
            &p,
            g2,
            stamp(&p, 1),
            Ok(Loaded {
                image: img_4k.clone(),
                size: (3840, 2160),
                max_side: 3840,
                downscaled: false,
            }),
        );
        assert!(stored);
        assert!(Arc::ptr_eq(&old.unwrap(), &img_1080));
        assert!(Arc::ptr_eq(&c.ready(&p).unwrap(), &img_4k));

        // A native-resolution picture decoded under 1920 does NOT reload at 3840.
        let q = PathBuf::from("/pics/native.png");
        let Lookup::Start(g3) = c.lookup_for(&q, 1920) else {
            panic!("expected Start");
        };
        let (stored, _) = c.finish_loaded(
            &q,
            g3,
            stamp(&q, 1),
            Ok(Loaded {
                image: img(),
                size: (1280, 720),
                max_side: 1920,
                downscaled: false,
            }),
        );
        assert!(stored);
        assert!(matches!(c.lookup_for(&q, 3840), Lookup::Ready));
    }

    #[test]
    fn decode_bytes_decodes_png_downscales_and_refuses_non_raster() {
        let mut png = Vec::new();
        let img = image::RgbaImage::from_pixel(16, 8, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let decoded = decode_bytes(&png, 1920, 16 * 1024 * 1024).unwrap();
        assert_eq!(decoded.source_size, (16, 8));
        assert_eq!(decoded.size, (16, 8));
        assert!(!decoded.downscaled);

        let scaled = decode_bytes(&png, 8, 16 * 1024 * 1024).unwrap();
        assert_eq!(scaled.source_size, (16, 8));
        assert_eq!(scaled.size, (8, 4));
        assert!(scaled.downscaled);

        assert!(
            decode_bytes(
                b"<svg xmlns='http://www.w3.org/2000/svg'/>",
                1920,
                16 * 1024 * 1024
            )
            .is_err()
        );
        assert!(decode_bytes(b"not an image", 1920, 16 * 1024 * 1024).is_err());
    }

    fn pack_pictures() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("backgrounds")
    }

    #[test]
    fn a_pack_value_asks_for_the_file_in_the_pack_folder() {
        let s = with(&[(KEY, serde_json::json!("builtin:aurora"))]);
        let spec = spec_of(&s).unwrap();
        assert_eq!(spec.path.file_name().unwrap(), "aurora.jpg");
        assert_eq!(
            spec.path.parent().and_then(|p| p.file_name()).unwrap(),
            crate::bg_pack::FOLDER
        );
        // A path stays a path; a value that only looks like a pack picture is not turned into one.
        let s = with(&[(KEY, serde_json::json!("/pics/a.png"))]);
        assert_eq!(spec_of(&s).unwrap().path, Path::new("/pics/a.png"));
        let s = with(&[(KEY, serde_json::json!("builtin:../x"))]);
        assert_eq!(spec_of(&s).unwrap().path, Path::new("builtin:../x"));
    }

    #[test]
    fn a_pack_picture_that_is_not_downloaded_fails_with_a_plain_sentence() {
        let s = with(&[(KEY, serde_json::json!("builtin:dawn"))]);
        let path = spec_of(&s).unwrap().path;
        if path.exists() {
            return; // a developer machine that has the pack: nothing to show
        }
        let e = load(&path, None).err().expect("not there");
        assert!(e.contains("not downloaded"), "{e}");
        let s = with(&[(KEY, serde_json::json!("builtin:nope"))]);
        let e = load(&spec_of(&s).unwrap().path, None)
            .err()
            .expect("unknown");
        assert!(e.contains("not in the background pack"), "{e}");
        // A file elsewhere keeps the usual sentence.
        let e = load(Path::new("no-such-dir-xyz/a.jpg"), None)
            .err()
            .expect("missing");
        assert_eq!(e, "That file does not exist.");
    }

    /// Every picture of the catalog: within the download cap and a 5120 x 2880 JPEG by its header
    /// (cheap). Only one of each kind is decoded in full, since a full decode of a 5K picture takes
    /// seconds and the loader is the same for all of them.
    #[test]
    fn every_pack_picture_loads_within_the_limits_and_is_kept_smaller() {
        for (id, _, _) in crate::bg_pack::PICTURES {
            let p = pack_pictures().join(format!("{id}.jpg"));
            let meta = std::fs::metadata(&p).expect("picture in the repository");
            assert!(
                meta.len() <= nekoterm_core::update::MAX_BACKGROUND_BYTES,
                "{id} is over the download cap"
            );
            let dims = check_file(&p).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(dims, (5120, 2880), "{id} is not a 5K picture");
        }
        // One from each generator (smooth gradients, a drawn set, photographic noise).
        for id in ["aurora", "sakura", "bokeh"] {
            let p = pack_pictures().join(format!("{id}.jpg"));
            let l = load(&p, None).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert!(l.size.0.max(l.size.1) <= TEXTURE_SIDE, "{id}");
            assert!(l.downscaled, "{id} is a 5K picture");
        }
    }
}
