//! Inline Quick-Preview state, GPU texture lifecycle, off-thread preparation, and GPUI view
//! helpers for [`FilesView`](super::FilesView).

use super::model::{format_size, kind_label};
use super::preview_model::{
    BinaryPreview, ClassifiedPreview, FileStamp, PreviewLine, TextDocument, TextPreview, TokenKind,
    classify_fetch, fetch_stamp,
};
use crate::ui::flex::LayoutExt;
use crate::ui::icons;
use crate::ui::list::virtual_list;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::tooltip::tooltip;
use gpui::{
    AnyElement, App, ClickEvent, HighlightStyle, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, RenderImage, ScrollStrategy, StatefulInteractiveElement, Styled, StyledImage,
    StyledText, UniformListScrollHandle, Window, div, img, px,
};
use nekoterm_core::ssh::sftp::{
    FileType, MAX_TEXT_PREVIEW_BYTES, PreviewReadOptions, RasterImageFormat, RemotePath,
    SftpClient, SftpError, read_preview,
};
use std::rc::Rc;
use std::sync::Arc;

/// Standalone panes at least this wide split horizontally (list left, preview right).
/// Narrower standalone panes and docked panels use a vertical bottom drawer.
pub const SIDE_SPLIT_MIN_WIDTH: f32 = 700.0;
/// Minimum docked panel width to show the dedicated Quick-Preview toolbar icon button.
pub const DOCKED_PREVIEW_BUTTON_MIN_WIDTH: f32 = 248.0;
/// Maximum decoded image side for Quick-Preview textures.
pub const PREVIEW_IMAGE_MAX_SIDE: u32 = 1920;
/// Maximum image decoder memory allocation for Quick-Preview (256 MiB).
pub const PREVIEW_IMAGE_MAX_ALLOC: u64 = 256 * 1024 * 1024;
/// Fixed pixel height for virtualized text/hex rows.
const PREVIEW_ROW_HEIGHT: f32 = 18.0;

/// Whether the inline Quick-Preview should appear beside the listing rather than below it.
pub fn use_side_split(docked: bool, width: f32) -> bool {
    !docked && width.is_finite() && width >= SIDE_SPLIT_MIN_WIDTH
}

/// Whether the docked Files toolbar has room for the standalone Quick-Preview button.
pub fn show_docked_preview_button(remote: bool, panel_width: f32) -> bool {
    remote && panel_width.is_finite() && panel_width >= DOCKED_PREVIEW_BUTTON_MIN_WIDTH
}

/// True when a key press in `FilesView` should toggle Quick-Preview rather than entering
/// `TypeFind` (Space inside an active `TypeFind` query still searches filenames with spaces).
pub fn space_toggles_preview(
    key: &str,
    find_active: bool,
    control: bool,
    alt: bool,
    platform: bool,
    shift: bool,
) -> bool {
    key == "space" && !find_active && !control && !alt && !platform && !shift
}

/// Deterministic `Escape` precedence in [`FilesView`](super::FilesView).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscapeAction {
    StopListing,
    CancelDelete,
    ClosePreview,
    ClearSelectionOrFind,
    Leave,
}

/// Resolve `Escape` precedence: `Loading` -> `Delete` -> `Quick-Preview` -> selection/find -> `Leave`.
pub fn resolve_escape_action(
    loading: bool,
    deleting: bool,
    preview_open: bool,
    has_sel_or_find: bool,
) -> EscapeAction {
    if loading {
        EscapeAction::StopListing
    } else if deleting {
        EscapeAction::CancelDelete
    } else if preview_open {
        EscapeAction::ClosePreview
    } else if has_sel_or_find {
        EscapeAction::ClearSelectionOrFind
    } else {
        EscapeAction::Leave
    }
}

/// Format the truncation banner for a bounded text preview.
pub fn truncation_banner_text(bytes_shown: usize, total_size: Option<u64>) -> String {
    let shown = if bytes_shown == MAX_TEXT_PREVIEW_BYTES {
        "256 KiB".to_string()
    } else {
        format_size(bytes_shown as u64)
    };
    match total_size {
        Some(total) if total > bytes_shown as u64 => {
            format!("Showing first {shown} of {}", format_size(total))
        }
        _ => format!("Showing first {shown}"),
    }
}

/// Aborts an in-flight tokio preview task when dropped.
struct PreviewTask(tokio::task::JoinHandle<()>);
impl Drop for PreviewTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Render-ready preview payload produced off the UI thread.
pub enum PreviewContent {
    Loading,
    Text(TextPreview),
    Binary(BinaryPreview),
    Image {
        format: RasterImageFormat,
        image: Arc<RenderImage>,
        source_size: (u32, u32),
        total_size: u64,
        downscaled: bool,
        is_symlink: bool,
    },
    ImageTooLarge {
        format: RasterImageFormat,
        total_size: Option<u64>,
        limit: u64,
        is_symlink: bool,
    },
    NotRegular {
        file_type: FileType,
        is_symlink: bool,
    },
    Error(String),
}

impl PreviewContent {
    fn take_image(self) -> Option<Arc<RenderImage>> {
        match self {
            PreviewContent::Image { image, .. } => Some(image),
            _ => None,
        }
    }
}

/// Whether the shown content still matches the remote file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// No listing has reported a change since the content was fetched.
    Current,
    /// A completed listing reported this size/mtime, which differs from what was fetched.
    Stale(FileStamp),
}

/// The currently open preview item and its display toggles.
pub struct ActivePreview {
    pub seq: u64,
    pub attach_epoch: u64,
    pub nav_epoch: u64,
    pub dir: RemotePath,
    pub path: RemotePath,
    pub raw_name: Vec<u8>,
    pub entry_kind: FileType,
    pub display_name: String,
    pub pretty_json: bool,
    pub hex_mode: bool,
    pub content: PreviewContent,
    /// Size and mtime the fetch observed; `None` while loading, on errors and for symlinks.
    pub stamp: Option<FileStamp>,
    pub freshness: Freshness,
}

impl ActivePreview {
    pub fn is_stale(&self) -> bool {
        matches!(self.freshness, Freshness::Stale(_))
    }

    /// Active sanitized text document (Pretty JSON when toggled on, otherwise raw text).
    pub fn active_text_doc(&self) -> Option<&TextDocument> {
        let PreviewContent::Text(tp) = &self.content else {
            return None;
        };
        if self.pretty_json {
            tp.pretty_json.as_ref().or(Some(&tp.doc))
        } else {
            Some(&tp.doc)
        }
    }

    /// Bounded text that the `"Copy"` button copies (`None` for binary, image, or non-ready states).
    pub fn copy_text(&self) -> Option<String> {
        match &self.content {
            PreviewContent::Text(tp) => {
                if self.hex_mode {
                    Some(tp.hex_lines.join("\n"))
                } else {
                    self.active_text_doc().map(TextDocument::copy_text)
                }
            }
            PreviewContent::Binary(_)
            | PreviewContent::Image { .. }
            | PreviewContent::ImageTooLarge { .. }
            | PreviewContent::NotRegular { .. }
            | PreviewContent::Loading
            | PreviewContent::Error(_) => None,
        }
    }
}

/// Owned by [`FilesView`](super::FilesView). Manages the monotonic request sequence, abort handle,
/// active preview payload, scroll handle, and GPU texture retirement queue.
pub struct PreviewState {
    seq: u64,
    active: Option<ActivePreview>,
    task: Option<PreviewTask>,
    retired_images: Vec<Arc<RenderImage>>,
    scroll: UniformListScrollHandle,
}

impl Default for PreviewState {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewState {
    pub fn new() -> Self {
        Self {
            seq: 0,
            active: None,
            task: None,
            retired_images: Vec::new(),
            scroll: UniformListScrollHandle::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    pub fn active(&self) -> Option<&ActivePreview> {
        self.active.as_ref()
    }

    pub fn scroll(&self) -> &UniformListScrollHandle {
        &self.scroll
    }

    #[cfg(test)]
    pub fn retired_count(&self) -> usize {
        self.retired_images.len()
    }

    fn retire_image(&mut self, img: Arc<RenderImage>) {
        self.retired_images.push(img);
    }

    fn retire_active(&mut self) {
        if let Some(prev) = self.active.take()
            && let Some(img) = prev.content.take_image()
        {
            self.retire_image(img);
        }
    }

    /// Start loading a new preview. Aborts any prior in-flight task, bumps `seq`, retires any
    /// displayed GPU image, and returns the new sequence number.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_load(
        &mut self,
        dir: RemotePath,
        path: RemotePath,
        raw_name: Vec<u8>,
        entry_kind: FileType,
        display_name: String,
        attach_epoch: u64,
        nav_epoch: u64,
    ) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.task = None;
        self.retire_active();
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.active = Some(ActivePreview {
            seq: self.seq,
            attach_epoch,
            nav_epoch,
            dir,
            path,
            raw_name,
            entry_kind,
            display_name,
            pretty_json: false,
            hex_mode: false,
            content: PreviewContent::Loading,
            stamp: None,
            freshness: Freshness::Current,
        });
        self.seq
    }

    /// Attach the background tokio task handle for the currently loading preview.
    pub fn set_task(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.task = Some(PreviewTask(handle));
    }

    /// Deliver a completed background preview result. Rejects stale results whose `seq`,
    /// `attach_epoch`, or `nav_epoch` no longer match, retiring any stale image safely.
    pub fn accept_result(
        &mut self,
        seq: u64,
        attach_epoch: u64,
        nav_epoch: u64,
        cur_attach_epoch: u64,
        cur_nav_epoch: u64,
        content: PreviewContent,
    ) -> bool {
        self.accept_result_stamped(
            seq,
            attach_epoch,
            nav_epoch,
            cur_attach_epoch,
            cur_nav_epoch,
            content,
            None,
        )
    }

    /// [`accept_result`](Self::accept_result) that also records the size/mtime the fetch saw,
    /// so later listings can mark the preview stale.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_result_stamped(
        &mut self,
        seq: u64,
        attach_epoch: u64,
        nav_epoch: u64,
        cur_attach_epoch: u64,
        cur_nav_epoch: u64,
        content: PreviewContent,
        stamp: Option<FileStamp>,
    ) -> bool {
        let matches = self.seq == seq
            && attach_epoch == cur_attach_epoch
            && nav_epoch == cur_nav_epoch
            && self.active.as_ref().is_some_and(|a| {
                a.seq == seq && a.attach_epoch == attach_epoch && a.nav_epoch == nav_epoch
            });
        if !matches {
            if let Some(img) = content.take_image() {
                self.retire_image(img);
            }
            return false;
        }
        self.task = None;
        if let Some(active) = self.active.as_mut() {
            active.stamp = stamp;
            active.freshness = Freshness::Current;
            let old = std::mem::replace(&mut active.content, content);
            if let Some(img) = old.take_image() {
                self.retired_images.push(img);
            }
        }
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        true
    }

    /// Close Quick-Preview, abort any running fetch, invalidate stale responses, and retire
    /// any active GPU image texture. Returns `true` if a preview was open.
    pub fn close(&mut self) -> bool {
        self.seq = self.seq.wrapping_add(1);
        self.task = None;
        let was_open = self.active.is_some();
        self.retire_active();
        was_open
    }

    pub fn toggle_pretty_json(&mut self) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let PreviewContent::Text(tp) = &active.content else {
            return false;
        };
        if tp.pretty_json.is_none() {
            return false;
        }
        active.hex_mode = false;
        active.pretty_json = !active.pretty_json;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        true
    }

    pub fn toggle_hex_mode(&mut self) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if !matches!(active.content, PreviewContent::Text(_)) {
            return false;
        }
        active.hex_mode = !active.hex_mode;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        true
    }

    /// Close Quick-Preview if its active path matches `path` (e.g. after rename or delete).
    pub fn close_if_path_matches(&mut self, path: &RemotePath) -> bool {
        if self.active.as_ref().is_some_and(|a| a.path == *path) {
            self.close()
        } else {
            false
        }
    }

    /// Close Quick-Preview if its active path matches any path in `paths` (e.g. batch delete).
    pub fn close_if_any_path_matches(&mut self, paths: &[RemotePath]) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|a| paths.contains(&a.path))
        {
            self.close()
        } else {
            false
        }
    }

    /// Close Quick-Preview if it belongs to `cwd` and is absent from a complete (non-capped,
    /// non-stopped) directory refresh.
    pub fn close_if_missing_in_dir(
        &mut self,
        cwd: &RemotePath,
        capped: bool,
        stopped: bool,
        contains: impl FnOnce(&[u8]) -> bool,
    ) -> bool {
        if capped || stopped {
            return false;
        }
        let missing = self
            .active
            .as_ref()
            .is_some_and(|a| a.dir == *cwd && !contains(&a.raw_name));
        if missing { self.close() } else { false }
    }

    /// True when a completed listing showed the previewed file changed after it was fetched.
    pub fn is_stale(&self) -> bool {
        self.active.as_ref().is_some_and(ActivePreview::is_stale)
    }

    /// After a completed listing of `cwd`: compare the previewed file's row (`lookup` by raw
    /// name) with the stamp the fetch saw and mark the preview stale on a difference. Returns
    /// true when the freshness changed. Only a new load clears the mark.
    pub fn note_listing_row(
        &mut self,
        cwd: &RemotePath,
        lookup: impl FnOnce(&[u8]) -> Option<FileStamp>,
    ) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.dir != *cwd {
            return false;
        }
        let (Some(fetched), Some(row)) = (active.stamp, lookup(&active.raw_name)) else {
            return false;
        };
        if !fetched.changed_by(&row) || active.freshness == Freshness::Stale(row) {
            return false;
        }
        active.freshness = Freshness::Stale(row);
        true
    }

    /// Drain retired GPU textures on the UI thread during `render`.
    pub fn drain_retired_images(&mut self, window: &mut Window) {
        for img in self.retired_images.drain(..) {
            let _ = window.drop_image(img);
        }
    }

    /// Take all retired GPU textures so a parent view can drop them on its next render when no
    /// `Window` is available at teardown time.
    pub fn take_retired_images(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.retired_images)
    }
}

/// User-facing preview error message, preserving explicit preview timeout wording.
pub(crate) fn preview_error_message(err: &SftpError) -> String {
    match err {
        SftpError::Timeout { op: "preview" } => "Preview timed out after 10 seconds.".to_string(),
        other => super::board::plain_error(other),
    }
}

/// Fetch a bounded preview over SFTP and perform classification, syntax highlighting, and
/// raster image decoding off the main thread.
pub async fn fetch_and_prepare(
    client: SftpClient,
    path: RemotePath,
    display_name: String,
) -> (PreviewContent, Option<FileStamp>) {
    let fetch = match read_preview(&client, &path, PreviewReadOptions::default()).await {
        Ok(f) => f,
        Err(e) => return (PreviewContent::Error(preview_error_message(&e)), None),
    };
    let stamp = fetch_stamp(&fetch);
    match tokio::task::spawn_blocking(move || prepare_classified(&display_name, fetch)).await {
        Ok(content) => (content, stamp),
        Err(_) => (
            PreviewContent::Error("Preview preparation was cancelled.".to_string()),
            None,
        ),
    }
}

fn prepare_classified(
    display_name: &str,
    fetch: nekoterm_core::ssh::sftp::PreviewFetch,
) -> PreviewContent {
    match classify_fetch(display_name, fetch) {
        ClassifiedPreview::Text(tp) => PreviewContent::Text(tp),
        ClassifiedPreview::Binary(bp) => PreviewContent::Binary(bp),
        ClassifiedPreview::Image {
            format,
            bytes,
            total_size,
            is_symlink,
        } => match crate::bg_image::decode_bytes(
            &bytes,
            PREVIEW_IMAGE_MAX_SIDE,
            PREVIEW_IMAGE_MAX_ALLOC,
        ) {
            Ok(decoded) => PreviewContent::Image {
                format,
                image: decoded.image,
                source_size: decoded.source_size,
                total_size,
                downscaled: decoded.downscaled,
                is_symlink,
            },
            Err(why) => PreviewContent::Error(why),
        },
        ClassifiedPreview::ImageTooLarge {
            format,
            total_size,
            limit,
            is_symlink,
        } => PreviewContent::ImageTooLarge {
            format,
            total_size,
            limit,
            is_symlink,
        },
        ClassifiedPreview::NotRegular {
            file_type,
            is_symlink,
        } => PreviewContent::NotRegular {
            file_type,
            is_symlink,
        },
    }
}

// ---------------------------------------------------------------------------
// Rendering helpers
// ---------------------------------------------------------------------------

pub type PreviewClickCb = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

pub struct PreviewCallbacks {
    pub on_toggle_pretty: PreviewClickCb,
    pub on_toggle_hex: PreviewClickCb,
    pub on_copy: PreviewClickCb,
    pub on_quick_edit: PreviewClickCb,
    pub on_download: PreviewClickCb,
    pub on_reload: PreviewClickCb,
    pub on_close: PreviewClickCb,
}

fn token_style(kind: TokenKind, p: &Palette) -> HighlightStyle {
    let color = match kind {
        TokenKind::Keyword => p.accent_fg,
        TokenKind::String => p.ok,
        TokenKind::Number => p.warn,
        TokenKind::Comment => p.text_dim,
        TokenKind::Key => p.side_local,
        TokenKind::Type => p.side_remote,
        TokenKind::Warn => p.warn,
        TokenKind::Error => p.danger,
        TokenKind::Sanitized => p.server_text,
    };
    HighlightStyle {
        color: Some(hsla(color)),
        ..Default::default()
    }
}

fn header_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    active: bool,
    tip: &'static str,
    p: &Palette,
    on_click: PreviewClickCb,
) -> AnyElement {
    let mut btn = div()
        .id(id)
        .h(px(20.0))
        .px(px(6.0))
        .flex_items_center()
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(hsla(if active { p.accent } else { p.border }))
        .bg(hsla(if !enabled {
            p.disabled_bg
        } else if active {
            p.selected
        } else {
            p.raised
        }))
        .text_size(px(T_CAPTION))
        .text_color(hsla(if !enabled {
            p.disabled_fg
        } else if active {
            p.selected_text
        } else {
            p.text
        }))
        .whitespace_nowrap()
        .child(label)
        .tooltip(tooltip(tip, *p));
    if enabled {
        let hover = p.hover;
        btn = btn
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(hover)))
            .on_click(move |ev, w, cx| on_click(ev, w, cx));
    }
    btn.into_any_element()
}

/// Render the inline Quick-Preview panel (header, banners, and virtualized/image body).
#[allow(clippy::too_many_arguments)]
pub fn render_preview_pane(
    preview: &PreviewState,
    connected: bool,
    prod_locked: bool,
    side_split: bool,
    compact: bool,
    p: &Palette,
    cb: PreviewCallbacks,
    render_text_rows: impl Fn(std::ops::Range<usize>, &mut Window, &mut App) -> Vec<AnyElement>
    + 'static,
    render_hex_rows: impl Fn(std::ops::Range<usize>, &mut Window, &mut App) -> Vec<AnyElement> + 'static,
) -> Option<AnyElement> {
    let active = preview.active()?;
    let (meta_summary, is_symlink, has_pretty, is_text, copyable, banner_notes) =
        describe_active(active);

    let mut title_row = div()
        .hbox_center()
        .gap(px(6.0))
        .min_w(px(0.0))
        .flex_1()
        .child(
            div()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(T_SMALL))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(hsla(p.text))
                .child(active.display_name.clone()),
        );
    if is_symlink {
        title_row = title_row.child(crate::ui::widgets::badge("Symlink", p.raised, p.text_dim));
    }
    if prod_locked {
        title_row = title_row.child(
            div()
                .id("files-preview-readonly")
                .tooltip(tooltip(
                    "Prod Shield is active — Quick Preview is strictly read-only",
                    *p,
                ))
                .child(crate::ui::widgets::badge("Read-only", p.panel, p.warn)),
        );
    }

    if active.is_stale() {
        title_row = title_row.child(
            div()
                .id("files-preview-changed")
                .tooltip(tooltip(
                    "The file changed on the server after this preview was loaded",
                    *p,
                ))
                .child(crate::ui::widgets::badge(
                    "Changed since opened",
                    p.panel,
                    p.warn,
                )),
        );
    }

    let mut controls = div().hbox_center().gap(px(4.0)).flex_none();
    if active.is_stale() {
        controls = controls.child(header_button(
            "files-preview-reload",
            "Reload",
            connected,
            false,
            "Load the current version of this file",
            p,
            cb.on_reload,
        ));
    }
    if has_pretty {
        controls = controls.child(header_button(
            "files-preview-pretty",
            "Pretty JSON",
            true,
            active.pretty_json && !active.hex_mode,
            "Format JSON with indentation",
            p,
            cb.on_toggle_pretty,
        ));
    }
    if is_text {
        let hex_label = if active.hex_mode { "Text" } else { "Hex" };
        let hex_tip = if active.hex_mode {
            "Switch back to text view"
        } else {
            "Inspect raw bytes as hex dump"
        };
        controls = controls.child(header_button(
            "files-preview-hex",
            hex_label,
            true,
            active.hex_mode,
            hex_tip,
            p,
            cb.on_toggle_hex,
        ));
    }
    let copy_tip = if copyable && active.is_stale() {
        "Copy the text shown, which is older than the file on the server"
    } else if copyable {
        "Copy bounded preview text to clipboard"
    } else {
        "Copy is only available for text previews"
    };
    controls = controls.child(header_button(
        "files-preview-copy",
        "Copy",
        copyable,
        false,
        copy_tip,
        p,
        cb.on_copy,
    ));
    if !is_symlink && is_text {
        controls = controls.child(header_button(
            "files-preview-quick-edit",
            "Edit in NekoTerm",
            connected,
            false,
            "Open this file in NekoTerm's built-in editor",
            p,
            cb.on_quick_edit,
        ));
    }
    controls = controls.child(header_button(
        "files-preview-download",
        "Download",
        connected,
        false,
        if active.is_stale() {
            "Download the current version of this file (not the older text shown)..."
        } else {
            "Download this file..."
        },
        p,
        cb.on_download,
    ));

    let hover = p.hover;
    let close_cb = cb.on_close;
    let close_btn = div()
        .id("files-preview-close")
        .w(px(20.0))
        .h(px(20.0))
        .flex_center()
        .rounded(px(R_CONTROL))
        .cursor_pointer()
        .hover(move |s| s.bg(hsla(hover)))
        .tooltip(tooltip("Close Quick Preview (Esc)", *p))
        .on_click(move |ev, w, cx| close_cb(ev, w, cx))
        .child(icons::icon_sized(icons::CLOSE, hsla(p.text_dim), 12.0));
    controls = controls.child(close_btn);

    let header = div()
        .flex_none()
        .vbox()
        .gap(px(3.0))
        .px(px(8.0))
        .py(px(5.0))
        .bg(hsla(p.panel))
        .border_b_1()
        .border_color(hsla(p.border))
        .child(
            div()
                .hbox_center()
                .justify_between()
                .gap(px(6.0))
                .child(title_row)
                .child(controls),
        )
        .child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(meta_summary),
        );

    let banner = (!banner_notes.is_empty()).then(|| {
        div()
            .flex_none()
            .px(px(8.0))
            .py(px(3.0))
            .bg(hsla(p.raised))
            .border_b_1()
            .border_color(hsla(p.border))
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.warn))
            .child(banner_notes.join(" · "))
    });

    let body: AnyElement = match &active.content {
        PreviewContent::Loading => message_body("Loading preview...", p.text_dim),
        PreviewContent::Error(why) => message_body(why, p.danger),
        PreviewContent::NotRegular {
            file_type,
            is_symlink,
        } => {
            let what = kind_label(*file_type);
            let msg = if *is_symlink {
                format!(
                    "Cannot preview symlink target ({what}): only regular files can be previewed."
                )
            } else {
                format!("Cannot preview this {what}: only regular files can be previewed.")
            };
            message_body(&msg, p.text_dim)
        }
        PreviewContent::ImageTooLarge {
            format,
            total_size,
            limit,
            ..
        } => {
            let size_note = total_size
                .map(|s| format!(" ({})", format_size(s)))
                .unwrap_or_default();
            let msg = format!(
                "{} image{size_note} exceeds the {} inline preview limit. Use Download to inspect it locally.",
                format.label(),
                format_size(*limit),
            );
            message_body(&msg, p.text_dim)
        }
        PreviewContent::Image { image, .. } => div()
            .flex_1()
            .min_h(px(0.0))
            .p(px(8.0))
            .flex_center()
            .overflow_hidden()
            .child(
                img(image.clone())
                    .object_fit(ObjectFit::Contain)
                    .max_w_full()
                    .max_h_full(),
            )
            .into_any_element(),
        PreviewContent::Text(tp) => {
            if active.hex_mode {
                if tp.hex_lines.is_empty() {
                    message_body("This file is empty.", p.text_dim)
                } else {
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .child(virtual_list(
                            "files-preview-hex-list",
                            tp.hex_lines.len(),
                            preview.scroll(),
                            p,
                            render_hex_rows,
                        ))
                        .into_any_element()
                }
            } else {
                let count = active.active_text_doc().map_or(0, |d| d.lines.len());
                if count == 0 {
                    message_body("This file is empty.", p.text_dim)
                } else {
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .child(virtual_list(
                            "files-preview-lines",
                            count,
                            preview.scroll(),
                            p,
                            render_text_rows,
                        ))
                        .into_any_element()
                }
            }
        }
        PreviewContent::Binary(bp) => {
            if bp.hex_lines.is_empty() {
                message_body("This file is empty.", p.text_dim)
            } else {
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(virtual_list(
                        "files-preview-hex-list",
                        bp.hex_lines.len(),
                        preview.scroll(),
                        p,
                        render_hex_rows,
                    ))
                    .into_any_element()
            }
        }
    };

    let mut pane = div()
        .id("files-preview-pane")
        .vbox()
        .min_h(px(0.0))
        .min_w(px(0.0))
        .bg(hsla(p.bg))
        .overflow_hidden();

    if side_split {
        pane = pane
            .flex_1()
            .min_w(px(280.0))
            .border_l_1()
            .border_color(hsla(p.border));
    } else if compact {
        pane = pane
            .flex_1()
            .min_h(px(120.0))
            .max_h(px(260.0))
            .border_t_1()
            .border_color(hsla(p.border));
    } else {
        pane = pane
            .flex_1()
            .min_h(px(160.0))
            .border_t_1()
            .border_color(hsla(p.border));
    }

    pane = pane.child(header);
    if let Some(b) = banner {
        pane = pane.child(b);
    }
    pane = pane.child(body);
    Some(pane.into_any_element())
}

/// Build virtualized monospace text rows with fixed line-number gutter and `StyledText` spans.
pub fn render_text_line_rows(
    lines: &[PreviewLine],
    range: std::ops::Range<usize>,
    p: &Palette,
) -> Vec<AnyElement> {
    let digits = lines.len().max(1).to_string().len().max(3);
    let gutter_w = (digits as f32) * 7.5 + 14.0;
    range
        .filter_map(|ix| {
            let line = lines.get(ix)?;
            let text = if line.text.is_empty() {
                " ".to_string()
            } else {
                line.text.clone()
            };
            let content: AnyElement = if line.spans.is_empty() {
                div().child(text).into_any_element()
            } else {
                let highlights = line
                    .spans
                    .iter()
                    .map(|sp| (sp.range.clone(), token_style(sp.kind, p)));
                StyledText::new(text)
                    .with_highlights(highlights)
                    .into_any_element()
            };
            Some(
                div()
                    .id(("files-preview-line", ix))
                    .h(px(PREVIEW_ROW_HEIGHT))
                    .hbox_center()
                    .font_family("monospace")
                    .text_size(px(T_SMALL))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(
                        div()
                            .w(px(gutter_w))
                            .flex_none()
                            .pr(px(8.0))
                            .text_right()
                            .text_color(hsla(p.text_dim))
                            .child(format!("{}", ix + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .text_color(hsla(p.text))
                            .child(content),
                    )
                    .into_any_element(),
            )
        })
        .collect()
}

/// Build virtualized monospace hex dump rows.
pub fn render_hex_line_rows(
    hex_lines: &[String],
    range: std::ops::Range<usize>,
    p: &Palette,
) -> Vec<AnyElement> {
    range
        .filter_map(|ix| {
            let row = hex_lines.get(ix)?;
            Some(
                div()
                    .id(("files-preview-hex-row", ix))
                    .h(px(PREVIEW_ROW_HEIGHT))
                    .px(px(8.0))
                    .flex_items_center()
                    .font_family("monospace")
                    .text_size(px(T_SMALL))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_color(hsla(p.text))
                    .child(row.clone())
                    .into_any_element(),
            )
        })
        .collect()
}

fn message_body(text: &str, color: nekoterm_store::Color) -> AnyElement {
    div()
        .flex_1()
        .min_h(px(0.0))
        .p(px(12.0))
        .text_size(px(T_SMALL))
        .text_color(hsla(color))
        .child(text.to_string())
        .into_any_element()
}

fn describe_active(active: &ActivePreview) -> (String, bool, bool, bool, bool, Vec<String>) {
    let mut notes = Vec::new();
    match &active.content {
        PreviewContent::Loading => (
            "Fetching bounded preview...".to_string(),
            active.entry_kind == FileType::Symlink,
            false,
            false,
            false,
            notes,
        ),
        PreviewContent::Error(_) => (
            "Preview unavailable".to_string(),
            active.entry_kind == FileType::Symlink,
            false,
            false,
            false,
            notes,
        ),
        PreviewContent::NotRegular {
            file_type,
            is_symlink,
        } => (
            format!("Not a regular file ({})", kind_label(*file_type)),
            *is_symlink,
            false,
            false,
            false,
            notes,
        ),
        PreviewContent::ImageTooLarge {
            format,
            total_size,
            is_symlink,
            ..
        } => {
            let size = total_size.map_or_else(|| "size unknown".into(), format_size);
            (
                format!("{} image · {size}", format.label()),
                *is_symlink,
                false,
                false,
                false,
                notes,
            )
        }
        PreviewContent::Image {
            format,
            source_size: (w, h),
            total_size,
            downscaled,
            is_symlink,
            ..
        } => {
            if *downscaled {
                notes.push(format!("Scaled down to fit {PREVIEW_IMAGE_MAX_SIDE} px"));
            }
            (
                format!(
                    "{} · {w}×{h} · {}",
                    format.label(),
                    format_size(*total_size)
                ),
                *is_symlink,
                false,
                false,
                false,
                notes,
            )
        }
        PreviewContent::Binary(bp) => {
            let kind = match bp.format_hint {
                Some(h) => format!("Binary ({h})"),
                None => "Binary".to_string(),
            };
            let size = bp
                .total_size
                .map_or_else(|| format_size(bp.bytes_shown as u64), format_size);
            if bp.hex_truncated {
                notes.push("Showing first 8 KiB as hex".to_string());
            }
            (
                format!("{kind} · {size}"),
                bp.is_symlink,
                false,
                false,
                false,
                notes,
            )
        }
        PreviewContent::Text(tp) => {
            let size = tp
                .total_size
                .map_or_else(|| format_size(tp.bytes_shown as u64), format_size);
            if active.hex_mode {
                if tp.hex_truncated {
                    notes.push("Showing first 8 KiB as hex".to_string());
                }
            } else {
                if tp.truncated {
                    notes.push(truncation_banner_text(tp.bytes_shown, tp.total_size));
                }
                if let Some(doc) = active.active_text_doc() {
                    if doc.lines_truncated {
                        notes.push("Showing first 8,000 lines".to_string());
                    }
                    if doc.sanitized_chars > 0 {
                        notes.push(format!(
                            "{} control/invisible char{} escaped",
                            doc.sanitized_chars,
                            super::plural(doc.sanitized_chars as u64)
                        ));
                    }
                }
            }
            let mode_label = if active.hex_mode {
                "Hex"
            } else if active.pretty_json && tp.pretty_json.is_some() {
                "Pretty JSON"
            } else {
                tp.lang.label()
            };
            (
                format!("{mode_label} · {size}"),
                tp.is_symlink,
                tp.pretty_json.is_some(),
                true,
                true,
                notes,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::preview_model::{SyntaxLang, build_text_document};
    use nekoterm_core::ssh::sftp::PreviewFetch;

    fn dummy_image() -> Arc<RenderImage> {
        let rgba = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 0, 255]));
        Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]))
    }

    #[test]
    fn space_only_toggles_preview_when_typefind_inactive_and_no_modifiers() {
        assert!(space_toggles_preview(
            "space", false, false, false, false, false
        ));
        assert!(!space_toggles_preview(
            "space", true, false, false, false, false
        ));
        assert!(!space_toggles_preview(
            "space", false, true, false, false, false
        ));
        assert!(!space_toggles_preview(
            "space", false, false, true, false, false
        ));
        assert!(!space_toggles_preview(
            "space", false, false, false, true, false
        ));
        assert!(!space_toggles_preview(
            "space", false, false, false, false, true
        ));
        assert!(!space_toggles_preview(
            "enter", false, false, false, false, false
        ));
    }

    #[test]
    fn escape_precedence_is_loading_delete_preview_selection_leave() {
        assert_eq!(
            resolve_escape_action(true, true, true, true),
            EscapeAction::StopListing
        );
        assert_eq!(
            resolve_escape_action(false, true, true, true),
            EscapeAction::CancelDelete
        );
        assert_eq!(
            resolve_escape_action(false, false, true, true),
            EscapeAction::ClosePreview
        );
        assert_eq!(
            resolve_escape_action(false, false, false, true),
            EscapeAction::ClearSelectionOrFind
        );
        assert_eq!(
            resolve_escape_action(false, false, false, false),
            EscapeAction::Leave
        );
    }

    #[test]
    fn responsive_split_uses_horizontal_only_for_wide_standalone_panes() {
        assert!(use_side_split(false, 700.0));
        assert!(use_side_split(false, 1200.0));
        assert!(!use_side_split(false, 699.9));
        assert!(!use_side_split(true, 1000.0));
        assert!(show_docked_preview_button(
            true,
            DOCKED_PREVIEW_BUTTON_MIN_WIDTH
        ));
        assert!(!show_docked_preview_button(
            true,
            DOCKED_PREVIEW_BUTTON_MIN_WIDTH - 1.0
        ));
        assert!(!show_docked_preview_button(false, 500.0));
    }

    #[test]
    fn stale_seq_and_epoch_results_are_rejected_and_retired_images_tracked() {
        let mut st = PreviewState::new();
        let seq1 = st.begin_load(
            RemotePath::from("/srv"),
            RemotePath::from("/srv/a.png"),
            b"a.png".to_vec(),
            FileType::File,
            "a.png".into(),
            1,
            2,
        );
        let img1 = dummy_image();
        assert!(st.accept_result(
            seq1,
            1,
            2,
            1,
            2,
            PreviewContent::Image {
                format: RasterImageFormat::Png,
                image: img1.clone(),
                source_size: (2, 2),
                total_size: 40,
                downscaled: false,
                is_symlink: false,
            },
        ));
        assert_eq!(st.retired_count(), 0);

        // Opening a second preview retires img1 into `retired_images`.
        let seq2 = st.begin_load(
            RemotePath::from("/srv"),
            RemotePath::from("/srv/b.png"),
            b"b.png".to_vec(),
            FileType::File,
            "b.png".into(),
            1,
            2,
        );
        assert_eq!(st.retired_count(), 1);

        // Late result for seq1 is rejected and its image is retired too.
        let stale_img = dummy_image();
        assert!(!st.accept_result(
            seq1,
            1,
            2,
            1,
            2,
            PreviewContent::Image {
                format: RasterImageFormat::Png,
                image: stale_img,
                source_size: (2, 2),
                total_size: 40,
                downscaled: false,
                is_symlink: false,
            },
        ));
        assert_eq!(st.retired_count(), 2);

        // Result with mismatched attach_epoch or nav_epoch is rejected.
        assert!(!st.accept_result(
            seq2,
            1,
            2,
            2,
            2,
            PreviewContent::Error("stale attach".into()),
        ));
        assert!(!st.accept_result(seq2, 1, 2, 1, 3, PreviewContent::Error("stale nav".into()),));

        // Accepting seq2 with a valid image and then closing retires img2.
        let img2 = dummy_image();
        assert!(st.accept_result(
            seq2,
            1,
            2,
            1,
            2,
            PreviewContent::Image {
                format: RasterImageFormat::Png,
                image: img2,
                source_size: (2, 2),
                total_size: 40,
                downscaled: false,
                is_symlink: false,
            },
        ));
        assert!(st.close());
        assert!(!st.is_open());
        assert_eq!(st.retired_count(), 3);
    }

    #[test]
    fn copy_text_disabled_for_binary_and_image_and_enabled_for_text() {
        let mut st = PreviewState::new();
        let seq = st.begin_load(
            RemotePath::from("/"),
            RemotePath::from("/a.bin"),
            b"a.bin".to_vec(),
            FileType::File,
            "a.bin".into(),
            1,
            1,
        );
        st.accept_result(
            seq,
            1,
            1,
            1,
            1,
            PreviewContent::Binary(BinaryPreview {
                format_hint: Some("ELF"),
                hex_lines: vec!["00000000  7f 45 4c 46".into()],
                hex_truncated: false,
                bytes_shown: 4,
                total_size: Some(4),
                is_symlink: false,
            }),
        );
        assert!(st.active().unwrap().copy_text().is_none());

        let seq2 = st.begin_load(
            RemotePath::from("/"),
            RemotePath::from("/a.png"),
            b"a.png".to_vec(),
            FileType::File,
            "a.png".into(),
            1,
            1,
        );
        st.accept_result(
            seq2,
            1,
            1,
            1,
            1,
            PreviewContent::Image {
                format: RasterImageFormat::Png,
                image: dummy_image(),
                source_size: (2, 2),
                total_size: 16,
                downscaled: false,
                is_symlink: false,
            },
        );
        assert!(st.active().unwrap().copy_text().is_none());

        let seq3 = st.begin_load(
            RemotePath::from("/"),
            RemotePath::from("/a.txt"),
            b"a.txt".to_vec(),
            FileType::File,
            "a.txt".into(),
            1,
            1,
        );
        st.accept_result(
            seq3,
            1,
            1,
            1,
            1,
            PreviewContent::Text(TextPreview {
                lang: SyntaxLang::Plain,
                doc: build_text_document("hello\nworld", SyntaxLang::Plain),
                pretty_json: None,
                hex_lines: vec!["00000000 ...".into()],
                hex_truncated: false,
                truncated: true,
                bytes_shown: MAX_TEXT_PREVIEW_BYTES,
                total_size: Some(1_048_576),
                is_symlink: false,
            }),
        );
        assert_eq!(
            st.active().unwrap().copy_text().as_deref(),
            Some("hello\nworld")
        );
        assert!(
            truncation_banner_text(MAX_TEXT_PREVIEW_BYTES, Some(1_048_576))
                .starts_with("Showing first 256 KiB of ")
        );
    }

    #[test]
    fn preview_closes_on_matching_delete_rename_or_missing_after_refresh() {
        let mut st = PreviewState::new();
        let dir = RemotePath::from("/srv");
        let path = RemotePath::from("/srv/secret.txt");
        st.begin_load(
            dir.clone(),
            path.clone(),
            b"secret.txt".to_vec(),
            FileType::File,
            "secret.txt".into(),
            1,
            1,
        );

        // Unrelated rename/delete leaves preview open.
        assert!(!st.close_if_path_matches(&RemotePath::from("/srv/other.txt")));
        assert!(!st.close_if_any_path_matches(&[RemotePath::from("/srv/other.txt")]));
        assert!(st.is_open());

        // Matching rename closes preview immediately.
        assert!(st.close_if_path_matches(&path));
        assert!(!st.is_open());

        // Matching batch delete closes preview immediately and retires any GPU image.
        let seq = st.begin_load(
            dir.clone(),
            path.clone(),
            b"secret.txt".to_vec(),
            FileType::File,
            "secret.txt".into(),
            1,
            1,
        );
        st.accept_result(
            seq,
            1,
            1,
            1,
            1,
            PreviewContent::Image {
                format: RasterImageFormat::Png,
                image: dummy_image(),
                source_size: (2, 2),
                total_size: 16,
                downscaled: false,
                is_symlink: false,
            },
        );
        assert!(st.close_if_any_path_matches(&[RemotePath::from("/srv/a.txt"), path.clone(),]));
        assert!(!st.is_open());
        assert_eq!(st.take_retired_images().len(), 1);

        // Refresh reconciliation: capped or stopped listings never evict an open preview,
        // while a complete refresh where the file vanished closes it.
        st.begin_load(
            dir.clone(),
            path,
            b"secret.txt".to_vec(),
            FileType::File,
            "secret.txt".into(),
            1,
            1,
        );
        assert!(!st.close_if_missing_in_dir(&dir, true, false, |_| false));
        assert!(!st.close_if_missing_in_dir(&dir, false, true, |_| false));
        assert!(!st.close_if_missing_in_dir(&dir, false, false, |n| n == b"secret.txt"));
        assert!(st.is_open());
        assert!(st.close_if_missing_in_dir(&dir, false, false, |_| false));
        assert!(!st.is_open());
    }

    #[test]
    fn preview_timeout_error_message_names_ten_second_timeout() {
        assert_eq!(
            preview_error_message(&SftpError::Timeout { op: "preview" }),
            "Preview timed out after 10 seconds."
        );
        let other = preview_error_message(&SftpError::Timeout { op: "read" });
        assert_ne!(other, "Preview timed out after 10 seconds.");
    }

    fn stamped_state(size: u64, mtime: u32) -> (PreviewState, RemotePath) {
        let dir = RemotePath::from("/srv");
        let mut st = PreviewState::new();
        let seq = st.begin_load(
            dir.clone(),
            RemotePath::from("/srv/a.txt"),
            b"a.txt".to_vec(),
            FileType::File,
            "a.txt".into(),
            1,
            1,
        );
        assert!(st.accept_result_stamped(
            seq,
            1,
            1,
            1,
            1,
            PreviewContent::Error("x".into()),
            Some(FileStamp {
                size: Some(size),
                mtime: Some(mtime),
            }),
        ));
        (st, dir)
    }

    fn row(size: u64, mtime: u32) -> Option<FileStamp> {
        Some(FileStamp {
            size: Some(size),
            mtime: Some(mtime),
        })
    }

    #[test]
    fn listing_row_with_new_mtime_marks_preview_stale() {
        let (mut st, dir) = stamped_state(10, 1);
        assert!(!st.is_stale());
        assert!(st.note_listing_row(&dir, |n| (n == b"a.txt").then(|| row(10, 2)).flatten()));
        assert!(st.is_stale());
        // The same observation again is not a change.
        assert!(!st.note_listing_row(&dir, |_| row(10, 2)));
        assert!(st.is_stale());
    }

    #[test]
    fn listing_row_with_new_size_marks_preview_stale() {
        let (mut st, dir) = stamped_state(10, 1);
        assert!(st.note_listing_row(&dir, |_| row(11, 1)));
        assert!(st.is_stale());
    }

    #[test]
    fn unchanged_or_unrelated_listing_rows_leave_preview_current() {
        let (mut st, dir) = stamped_state(10, 1);
        assert!(!st.note_listing_row(&dir, |_| row(10, 1)));
        assert!(!st.note_listing_row(&dir, |_| None));
        // Missing attributes on the row are not a change.
        assert!(!st.note_listing_row(&dir, |_| Some(FileStamp {
            size: None,
            mtime: None,
        })));
        // Another directory is not this file.
        assert!(!st.note_listing_row(&RemotePath::from("/other"), |_| row(99, 99)));
        assert!(!st.is_stale());
    }

    #[test]
    fn reload_clears_stale_and_loading_never_marks() {
        let (mut st, dir) = stamped_state(10, 1);
        assert!(st.note_listing_row(&dir, |_| row(10, 2)));
        let seq = st.begin_load(
            dir.clone(),
            RemotePath::from("/srv/a.txt"),
            b"a.txt".to_vec(),
            FileType::File,
            "a.txt".into(),
            1,
            1,
        );
        assert!(!st.is_stale());
        // No stamp while loading: nothing to compare.
        assert!(!st.note_listing_row(&dir, |_| row(10, 2)));
        assert!(st.accept_result_stamped(
            seq,
            1,
            1,
            1,
            1,
            PreviewContent::Error("x".into()),
            row(10, 2),
        ));
        assert!(!st.is_stale());
        assert!(!st.note_listing_row(&dir, |_| row(10, 2)));
    }

    #[test]
    fn procfs_style_zero_stat_size_with_content_stays_current() {
        let (mut st, dir) = (PreviewState::new(), RemotePath::from("/proc"));
        let seq = st.begin_load(
            dir.clone(),
            RemotePath::from("/proc/v"),
            b"v".to_vec(),
            FileType::File,
            "v".into(),
            1,
            1,
        );
        let fetch = PreviewFetch::Bytes {
            bytes: b"hello".to_vec(),
            truncated: false,
            total_size: Some(5),
            stat_size: Some(0),
            mtime: Some(9),
            is_symlink: false,
        };
        assert!(st.accept_result_stamped(
            seq,
            1,
            1,
            1,
            1,
            PreviewContent::Error("x".into()),
            fetch_stamp(&fetch),
        ));
        assert!(!st.note_listing_row(&dir, |_| row(0, 9)));
        assert!(!st.is_stale());
    }

    #[test]
    fn an_older_listing_finishing_after_a_reload_does_not_mark_stale() {
        // Reloaded content is at mtime 5 / size 20; a listing started earlier still shows 3 / 10.
        let (mut st, dir) = stamped_state(20, 5);
        assert!(!st.note_listing_row(&dir, |_| row(10, 3)));
        assert!(!st.is_stale());
        // A genuinely newer row, or the same mtime with another size, still counts.
        assert!(st.note_listing_row(&dir, |_| row(20, 6)));
        let (mut st, dir) = stamped_state(20, 5);
        assert!(st.note_listing_row(&dir, |_| row(21, 5)));
    }

    #[test]
    fn fetch_stamp_skips_symlinks() {
        let f = |is_symlink| PreviewFetch::Bytes {
            bytes: vec![],
            truncated: false,
            total_size: Some(3),
            stat_size: Some(3),
            mtime: Some(7),
            is_symlink,
        };
        assert_eq!(
            fetch_stamp(&f(false)),
            Some(FileStamp {
                size: Some(3),
                mtime: Some(7)
            })
        );
        assert_eq!(fetch_stamp(&f(true)), None);
    }
}
