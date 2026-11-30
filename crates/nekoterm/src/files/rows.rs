//! The rows of a file list, shared by the remote browser (`FilesView`) and the local one
//! (`LocalView`): the same widget, selection colours, columns, click rules and drag source.

use super::FilesView;
use super::drag::Item;
use super::drag::Place;
use super::model::{Layout, Listing, Mods, Selection, format_size};
use crate::ui::palette::{Palette, hsla};
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, FocusHandle, InteractiveElement,
    IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled, WeakEntity, Window,
    div, px,
};
use nekoterm_core::ssh::sftp::FileType;
use std::rc::Rc;

pub const ROW_H: f32 = 24.0;

/// What a drag out of a list carries. A plain value: the window side asks [`super::drag::plan`]
/// what a drop of it means.
#[derive(Clone)]
pub struct DragData {
    pub from: Place,
    pub items: Vec<Item>,
    /// The remote browser the drag started in (a download is queued on its transfer queue).
    pub origin: Option<WeakEntity<FilesView>>,
    /// What the pointer shows, already drawn through the name escaping.
    pub label: String,
}

/// The little box that follows the pointer.
pub struct DragLabel(pub String);

impl Render for DragLabel {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = crate::ui::palette::current(cx);
        div()
            .px(px(8.0))
            .py(px(3.0))
            .rounded(px(3.0))
            .border_1()
            .border_color(hsla(p.accent))
            .bg(hsla(p.raised))
            .text_color(hsla(p.text))
            .text_size(px(12.0))
            .child(self.0.clone())
    }
}

type ClickFn = Rc<dyn Fn(&[u8], Mods, usize, &mut Window, &mut App)>;
type DragFn = Rc<dyn Fn(&super::model::FileEntry) -> DragData>;
type MenuFn = Rc<dyn Fn(&[u8], gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;
type DropFn = Rc<dyn Fn(&super::model::FileEntry, &DragData, &mut Window, &mut App)>;

/// What a list's owner supplies.
#[derive(Clone)]
pub struct Hooks {
    /// Unique per list in one window (it prefixes the row ids).
    pub key: &'static str,
    pub focus: FocusHandle,
    pub click: ClickFn,
    pub drag: Option<DragFn>,
    /// A drop onto a folder row.
    pub drop_on_folder: Option<DropFn>,
    /// A right click on a row (the entry's name and where the pointer is).
    pub menu: Option<MenuFn>,
}

pub fn kind_glyph(kind: FileType) -> &'static str {
    match kind {
        FileType::Dir => "\u{25B8}",
        FileType::Symlink => "\u{21AA}",
        FileType::File => "\u{00B7}",
        FileType::Other => "\u{25C7}",
        FileType::Unknown => "?",
    }
}

/// The mouse modifiers of a click as the selection logic wants them.
pub fn mods_of(ev: &ClickEvent) -> Mods {
    let m = ev.modifiers();
    if m.shift {
        Mods::Shift
    } else if m.control || m.platform {
        Mods::Ctrl
    } else {
        Mods::None
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_rows(
    range: std::ops::Range<usize>,
    listing: &Listing,
    sel: &Selection,
    width: f32,
    focused: bool,
    p: Palette,
    hooks: &Hooks,
) -> Vec<AnyElement> {
    let cursor = sel.cursor_name().map(<[u8]>::to_vec);
    let layout = Layout::for_width(width);
    range
        .filter_map(|ix| {
            let e = listing.at(ix)?;
            let selected = sel.is_selected(&e.raw);
            let is_cursor = cursor.as_deref() == Some(e.raw.as_slice());
            let bg = if selected {
                if focused {
                    hsla(p.selected)
                } else {
                    hsla(p.hover)
                }
            } else {
                gpui::transparent_black()
            };
            let fg = if selected && focused {
                p.selected_text
            } else {
                p.text
            };
            let dim = if selected && focused {
                p.selected_text
            } else {
                p.text_dim
            };
            let mut name = div()
                .id(("fname", ix))
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .tooltip(crate::ui::tooltip::tooltip(e.shown.clone(), p))
                .child(e.shown.clone());
            if e.is_dir() {
                name = name.font_weight(gpui::FontWeight::SEMIBOLD);
            }
            let mut row = div()
                .id((hooks.key, ix))
                .h(px(ROW_H))
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px(px(6.0))
                .bg(bg)
                .text_size(px(13.0))
                .text_color(hsla(fg))
                .cursor_pointer()
                .child(
                    div()
                        .w(px(12.0))
                        .flex_none()
                        .text_color(hsla(if e.is_dir() { p.accent_fg } else { dim }))
                        .child(kind_glyph(e.kind)),
                )
                .child(name);
            if e.altered {
                // The drawn text is not the name: say so (the marks in it are the evidence).
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(px(12.0))
                        .text_color(hsla(p.warn))
                        .child("\u{26A0}"),
                );
            }
            row = row
                .child(
                    div()
                        .w(px(layout.size_w()))
                        .flex_none()
                        .text_size(px(12.0))
                        .text_color(hsla(dim))
                        .flex()
                        .justify_end()
                        .child(if e.is_dir() {
                            String::new()
                        } else {
                            e.size.map_or("-".into(), format_size)
                        }),
                )
                .child(
                    div()
                        .w(px(layout.time_w()))
                        .flex_none()
                        .text_size(px(12.0))
                        .text_color(hsla(dim))
                        .child(layout.time_text(e.mtime)),
                )
                .child(
                    div()
                        .w(px(layout.mode_w()))
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(hsla(dim))
                        .child(layout.mode_text(e.kind, e.mode)),
                );
            if is_cursor && focused {
                row = row.border_1().border_color(hsla(p.focus_ring));
            }
            if let Some(make) = &hooks.drag {
                let data = make(e);
                row = row.on_drag(data, |d, _off, _w, cx| {
                    let t = d.label.clone();
                    cx.new(|_| DragLabel(t))
                });
            }
            if e.is_dir()
                && let Some(drop) = hooks.drop_on_folder.clone()
            {
                let entry = e.clone();
                let hover = p.hover;
                row = row
                    .drag_over::<DragData>(move |s, _, _, _| s.bg(hsla(hover)))
                    .on_drop::<DragData>(move |d, w, cx| {
                        cx.stop_propagation();
                        drop(&entry, d, w, cx)
                    });
            }
            if let Some(menu) = hooks.menu.clone() {
                let entry = e.raw.clone();
                row = row.on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                    cx.stop_propagation();
                    menu(&entry, ev.position, w, cx)
                });
            }
            let focus = hooks.focus.clone();
            let click = hooks.click.clone();
            // The entry that is drawn here, not its place in the list: a re-sort between the
            // draw and the click must not turn the click into another entry's.
            let entry = e.raw.clone();
            Some(
                row.on_click(move |ev: &ClickEvent, window, cx| {
                    window.focus(&focus);
                    click(&entry, mods_of(ev), ev.click_count(), window, cx);
                })
                .into_any_element(),
            )
        })
        .collect()
}

/// The "Show hidden files" check box of both browsers: a fixed-size box and a label that never
/// changes (the state is the box, so the control keeps its width and cannot push its neighbours).
pub fn hidden_toggle(
    id: &'static str,
    on: bool,
    p: &Palette,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let hover = p.hover;
    div()
        .id(id)
        .flex_none()
        .h(px(22.0))
        .px(px(4.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .rounded(px(3.0))
        .text_size(px(12.0))
        .text_color(hsla(p.text))
        .cursor_pointer()
        .hover(move |s| s.bg(hsla(hover)))
        .child(
            div()
                .w(px(14.0))
                .flex_none()
                .text_size(px(14.0))
                .child(if on { "\u{2611}" } else { "\u{2610}" }),
        )
        .child("Show hidden files")
        .on_click(click)
}
