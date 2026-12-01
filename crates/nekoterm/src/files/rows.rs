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

/// Where a drag started, so the dragged selection is resolved lazily when a drag actually starts.
/// Carries the folder identity from the draw pass so a concurrent navigation cannot pair an old
/// anchor name with a new folder.
#[derive(Clone)]
pub enum DragSource {
    Remote {
        view: WeakEntity<FilesView>,
        epoch: u64,
    },
    Local {
        view: WeakEntity<super::local::LocalView>,
        from: Rc<std::path::PathBuf>,
    },
}

/// The resolved drag payload, constructed once when a drag begins.
#[derive(Clone)]
pub struct ResolvedDrag {
    pub from: Place,
    pub items: Vec<Item>,
    /// The remote browser the drag started in (a download is queued on its transfer queue).
    pub origin: Option<WeakEntity<FilesView>>,
    /// What the pointer shows, already drawn through the name escaping.
    pub label: String,
}

/// What a drag out of a list carries. The selection is resolved lazily when the drag starts
/// rather than cloned for every visible row on every render frame.
#[derive(Clone)]
pub struct DragData {
    source: DragSource,
    anchor_raw: Box<[u8]>,
    anchor_kind: FileType,
    resolved: Rc<std::cell::OnceCell<ResolvedDrag>>,
}

impl DragData {
    pub fn new(source: DragSource, anchor_raw: Box<[u8]>, anchor_kind: FileType) -> Self {
        DragData {
            source,
            anchor_raw,
            anchor_kind,
            resolved: Rc::new(std::cell::OnceCell::new()),
        }
    }

    /// Resolve the dragged items from the source view once when the drag starts (or on drop if not
    /// yet resolved).
    pub fn resolve(&self, cx: &App) -> &ResolvedDrag {
        self.resolved.get_or_init(|| match &self.source {
            DragSource::Remote { view, epoch } => view.upgrade().map_or_else(
                || ResolvedDrag {
                    from: Place::Remote(nekoterm_core::ssh::sftp::RemotePath::new(Vec::new())),
                    items: Vec::new(),
                    origin: None,
                    label: String::new(),
                },
                |entity| {
                    entity.read(cx).resolve_drag(
                        &self.anchor_raw,
                        self.anchor_kind,
                        view.clone(),
                        *epoch,
                    )
                },
            ),
            DragSource::Local { view, from } => view.upgrade().map_or_else(
                || ResolvedDrag {
                    from: Place::Local(std::path::PathBuf::new()),
                    items: Vec::new(),
                    origin: None,
                    label: String::new(),
                },
                |entity| {
                    entity
                        .read(cx)
                        .resolve_drag(&self.anchor_raw, self.anchor_kind, from)
                },
            ),
        })
    }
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
type MenuFn = Rc<dyn Fn(&[u8], gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;
type DropFn = Rc<dyn Fn(&[u8], FileType, &DragData, &mut Window, &mut App)>;

/// What a list's owner supplies.
#[derive(Clone)]
pub struct Hooks {
    /// Unique per list in one window (it prefixes the row ids).
    pub key: &'static str,
    pub focus: FocusHandle,
    pub click: ClickFn,
    pub drag: Option<DragSource>,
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
    layout: Layout,
    focused: bool,
    p: Palette,
    hooks: &Hooks,
) -> Vec<AnyElement> {
    let cursor = sel.cursor_name().map(<[u8]>::to_vec);
    let row_h = if layout.has_details() {
        ROW_H
    } else {
        crate::left_panel::metrics::ROW
    };
    // The name gets a definite width, so a long one ends with an ellipsis (a flexible width is
    // measured before it is known, and the text was then cut without one).
    let name_w = layout.name_w(width);
    let key = hooks.key;
    range
        .filter_map(|ix| {
            let e = listing.at(ix)?;
            let selected = sel.is_selected(&e.raw);
            let is_cursor = cursor.as_deref() == Some(e.raw.as_ref());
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
            // The docked view has no date column: the date is in the tooltip.
            let tip = if layout.has_details() {
                e.shown().to_string()
            } else {
                format!(
                    "{}\nModified: {} (UTC)",
                    e.shown(),
                    super::model::format_mtime(e.mtime)
                )
            };
            let mut name = div()
                .id(("fname", ix))
                .flex_none()
                .w(px(if e.altered {
                    (name_w - 18.0).max(40.0)
                } else {
                    name_w
                }))
                .truncate()
                .tooltip(crate::ui::tooltip::tooltip(tip, p))
                .child(e.shown().to_string());
            if e.is_dir() {
                name = name.font_weight(gpui::FontWeight::SEMIBOLD);
            }
            let mut row = div()
                .id((hooks.key, ix))
                .debug_selector(move || format!("{key}-{ix}"))
                .h(px(row_h))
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
            row = row.child(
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
            );
            if layout.has_details() {
                row = row
                    .child(
                        div()
                            .w(px(layout.time_w()))
                            .flex_none()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_size(px(12.0))
                            .text_color(hsla(dim))
                            .child(layout.time_text(e.mtime)),
                    )
                    .child(
                        div()
                            .w(px(layout.mode_w()))
                            .flex_none()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_size(px(11.0))
                            .text_color(hsla(dim))
                            .child(layout.mode_text(e.kind, e.mode)),
                    );
            }
            if is_cursor && focused {
                row = row.border_1().border_color(hsla(p.focus_ring));
            }
            if let Some(source) = &hooks.drag {
                let data = DragData::new(source.clone(), e.raw.clone(), e.kind);
                row = row.on_drag(data, |d, _off, _w, cx| {
                    let t = d.resolve(cx).label.clone();
                    cx.new(|_| DragLabel(t))
                });
            }
            if e.is_dir()
                && let Some(drop) = hooks.drop_on_folder.clone()
            {
                let raw = e.raw.clone();
                let kind = e.kind;
                let hover = p.hover;
                row = row
                    .drag_over::<DragData>(move |s, _, _, _| s.bg(hsla(hover)))
                    .on_drop::<DragData>(move |d, w, cx| {
                        cx.stop_propagation();
                        drop(&raw, kind, d, w, cx)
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

/// One part of a docked browser's path line: its text and where a click on it goes.
pub struct Crumb<T> {
    pub text: String,
    pub to: T,
}

/// Keep a long path on one line: the first part (the root), "..." for the middle (a click goes
/// to the last folder it hides) and the last `tail` parts. A short path is kept whole.
pub fn elide<T: Clone>(parts: Vec<Crumb<T>>, tail: usize) -> Vec<Crumb<T>> {
    let tail = tail.max(1);
    if parts.len() <= tail + 2 {
        return parts;
    }
    let n = parts.len();
    let mut out = Vec::with_capacity(tail + 2);
    let mut it = parts.into_iter();
    if let Some(first) = it.next() {
        out.push(first);
    }
    let rest: Vec<Crumb<T>> = it.collect();
    let hidden_last = n - 1 - tail - 1;
    if let Some(h) = rest.get(hidden_last) {
        out.push(Crumb {
            text: "\u{2026}".into(),
            to: h.to.clone(),
        });
    }
    out.extend(rest.into_iter().skip(n - 1 - tail));
    out
}

pub type CrumbFn = Rc<dyn Fn(&mut Window, &mut App)>;

/// The widest the side's label on a path line gets (padding included).
pub const CRUMB_LABEL_MAX: f32 = 120.0;
const CRUMB_LABEL_PAD: f32 = 4.0;
/// Room for the measured width differing a little from the painted one (the font is measured
/// at render time from the window's style).
const CRUMB_LABEL_SLACK: f32 = 2.0;

/// The width of a path line's label box for a label `natural` px wide.
fn crumb_label_width(natural: f32) -> f32 {
    let n = if natural.is_finite() {
        natural.max(0.0)
    } else {
        CRUMB_LABEL_MAX
    };
    (n + CRUMB_LABEL_PAD + CRUMB_LABEL_SLACK).min(CRUMB_LABEL_MAX)
}

/// The one-line head of a docked browser: a stripe and a label in the side's colour ("Local" or
/// the server's name: never the colour alone), then the path as clickable parts. A click on the
/// empty end of the line (or Ctrl+L) turns it into the path field (`editing`). The side the
/// toolbar acts on is marked by a heavier label and a coloured underline.
#[allow(clippy::too_many_arguments)]
pub fn crumb_line(
    id: &'static str,
    label: String,
    colour: nekoterm_store::Color,
    active: bool,
    crumbs: Vec<Crumb<CrumbFn>>,
    editing: Option<AnyElement>,
    on_edit: impl Fn(&mut Window, &mut App) + 'static,
    close: Option<CrumbFn>,
    p: &Palette,
    window: &mut Window,
) -> AnyElement {
    use crate::left_panel::metrics;
    let hover = p.hover;
    let mut line = div()
        .id(id)
        .debug_selector(move || format!("{id}-line"))
        .h(px(metrics::CRUMB))
        .flex_none()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .pr(px(4.0))
        .overflow_hidden()
        .text_size(px(12.0))
        .border_l(px(3.0))
        .border_color(hsla(colour));
    line = if active {
        line.border_b(px(2.0))
    } else {
        line.border_b_1()
    };
    // As wide as the label, at most CRUMB_LABEL_MAX; a longer one ends in "…" (cut at paint
    // time) with the whole name in the tooltip (rc.4 second on-screen check, item 4: the host
    // "nekotest@10.14.23.9" was cut with no mark).
    let natural = crate::ui::ellipsis::text_width(&label, px(12.0), active, window);
    let mut label_el = crate::ui::ellipsis::fitted((id, usize::MAX - 1), label.clone(), label, *p)
        .flex_none()
        .w(px(crumb_label_width(natural)))
        .pl(px(CRUMB_LABEL_PAD))
        .text_color(hsla(colour));
    if active {
        label_el = label_el.font_weight(gpui::FontWeight::BOLD);
    }
    line = line.child(label_el);
    match editing {
        Some(field) => line
            .child(div().flex_1().min_w(px(0.0)).child(field))
            .into_any_element(),
        None => {
            let mut path = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .items_center()
                .overflow_hidden()
                .whitespace_nowrap();
            for (i, c) in crumbs.into_iter().enumerate() {
                let go = c.to.clone();
                path = path.child(
                    div()
                        .id((id, i))
                        .flex_none()
                        .px(px(1.0))
                        .rounded(px(2.0))
                        .cursor_pointer()
                        .text_color(hsla(p.text))
                        .hover(move |s| s.bg(hsla(hover)))
                        .child(c.text)
                        .on_click(move |_e: &ClickEvent, w, cx| {
                            cx.stop_propagation();
                            go(w, cx)
                        }),
                );
            }
            let line = line.child(path);
            let line = match close {
                Some(close) => line.child(
                    div()
                        .id((id, usize::MAX))
                        .flex_none()
                        .px(px(4.0))
                        .rounded(px(2.0))
                        .cursor_pointer()
                        .text_color(hsla(p.text_dim))
                        .hover(move |s| s.bg(hsla(hover)))
                        .child("\u{d7}")
                        .tooltip(crate::ui::tooltip::tooltip("Close this server's files", *p))
                        .on_click(move |_e: &ClickEvent, w, cx| {
                            cx.stop_propagation();
                            close(w, cx)
                        }),
                ),
                None => line,
            };
            line.cursor_text()
                .on_click(move |_e: &ClickEvent, w, cx| on_edit(w, cx))
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(n: usize) -> Vec<Crumb<usize>> {
        (0..n)
            .map(|i| Crumb {
                text: format!("p{i}"),
                to: i,
            })
            .collect()
    }

    #[test]
    fn a_path_lines_label_box_fits_its_label_up_to_the_limit() {
        // rc.4 second on-screen check, item 4: a long host was clipped by a 120 px box with no
        // ellipsis. The box is now as wide as the label (padding and a little slack included),
        // at most CRUMB_LABEL_MAX, and the label is cut with "…" inside it at paint time.
        assert_eq!(crumb_label_width(30.0), 30.0 + 4.0 + 2.0);
        assert_eq!(crumb_label_width(400.0), CRUMB_LABEL_MAX);
        assert_eq!(crumb_label_width(f32::NAN), CRUMB_LABEL_MAX);
        assert_eq!(crumb_label_width(-3.0), 6.0);
    }

    #[test]
    fn a_short_path_is_kept_whole() {
        for n in 0..=4 {
            assert_eq!(elide(parts(n), 2).len(), n);
        }
    }

    #[test]
    fn a_long_path_keeps_the_root_and_the_last_folders_and_the_dots_go_to_the_middle() {
        let e = elide(parts(7), 2);
        let texts: Vec<&str> = e.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["p0", "\u{2026}", "p5", "p6"]);
        // The dots lead to the last folder they hide.
        assert_eq!(e[1].to, 4);
        assert_eq!(e[2].to, 5);
    }
}
