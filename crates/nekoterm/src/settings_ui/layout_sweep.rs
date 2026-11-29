//! Layout sweep: draw every Settings page in a test window and fail when a row is laid out
//! badly. It walks `SECTIONS` (every page the dialog has, which includes every page of the
//! settings registry), scrolls each page from top to bottom, and checks each row at the normal
//! window size and at the smallest one we support.
//!
//! What it checks, per form row (`ui::widgets::form_row`): the row is not zero-sized; the label,
//! hint and control stay inside their row and the row stays inside the dialog's content width; no
//! two rows overlap. Per segmented control: it stays inside the content width and does not wrap
//! onto a second line. Per registry setting: the page that owns it draws its row (so a new
//! setting without a row, or with a row nobody laid out, is noticed).
//!
//! The probes are `debug_selector`s, set inside the closure so release builds allocate nothing.
//! Linux and macOS only, like the tests of `ui/widgets.rs` (gpui test-support is not built on
//! Windows).

use super::*;
use crate::ui::modal::{backdrop, set_max_height};
use crate::ui::widgets::{probe_counts, probe_epoch, reset_probe_numbers, segment, segmented};
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};
use nekoterm_store::settings_registry as registry;
use std::collections::BTreeSet;

/// The window Settings normally opens in.
const NORMAL: (f32, f32) = (1000.0, 640.0);
/// The smallest window we support. The app does not enforce a minimum yet; this is the size the
/// layout is held to (the dialog is 780 wide and shrinks to the window).
const SMALLEST: (f32, f32) = (640.0, 480.0);
/// Segmented controls that still wrap at the smallest size, per page. At that width the row
/// is only about 330 px wide once the "Reset to default" column is taken out, and these three have
/// more option text than fits next to it. They are not cut off (the box wraps its segments); a fix needs the
/// reset link to move under the row at narrow widths. Listed in `docs/TRACKER.md`. When one is
/// fixed, lower its count here.
const KNOWN_WRAPS_AT_SMALLEST: &[(SettingsSection, usize)] = &[
    (SettingsSection::General, 1),
    (SettingsSection::Terminal, 1),
    (SettingsSection::Secrets, 1),
];
/// Layout rounding.
const SLACK: f32 = 0.6;

struct Host {
    dialog: Entity<SettingsDialog>,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .child(backdrop(self.dialog.clone()))
    }
}

/// A selector name as the `&'static str` `debug_bounds` wants (test only, a few thousand bytes).
fn name(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn bounds(cx: &mut VisualTestContext, s: String) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(name(s))
}

fn redraw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn inside(inner: &Bounds<Pixels>, outer: &Bounds<Pixels>) -> bool {
    let s = px(SLACK);
    inner.left() >= outer.left() - s
        && inner.right() <= outer.right() + s
        && inner.top() >= outer.top() - s
        && inner.bottom() <= outer.bottom() + s
}

fn overlaps(a: &Bounds<Pixels>, b: &Bounds<Pixels>) -> bool {
    let w = a.right().min(b.right()) - a.left().max(b.left());
    let h = a.bottom().min(b.bottom()) - a.top().max(b.top());
    w > px(1.0) && h > px(1.0)
}

/// Height of a segmented control that sits on one line: one segment plus the box's border.
fn one_line_segmented_height(cx: &mut TestAppContext) -> Pixels {
    struct One;
    impl Render for One {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            div().size_full().child(segmented(
                "one",
                &p,
                vec![segment("one-seg", "One", true, &p, |_, _, _| {})],
            ))
        }
    }
    let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| One);
    cx.simulate_resize(size(px(400.0), px(200.0)));
    redraw(cx);
    let seg = cx.debug_bounds("segment-One").expect("segment laid out");
    seg.size.height + px(2.0)
}

/// Draw `section` in a `win`-sized window and return every problem found, plus the registry keys
/// whose row was drawn.
fn sweep_page(
    cx: &mut TestAppContext,
    section: SettingsSection,
    win: (f32, f32),
    line: Pixels,
) -> (Vec<String>, BTreeSet<&'static str>) {
    let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
        let dialog = cx.new(|cx| SettingsDialog::new(section, window, cx));
        Host { dialog }
    });
    set_max_height(win.1 * 0.92);
    cx.simulate_resize(size(px(win.0), px(win.1)));
    redraw(cx);
    let dialog = host.read_with(cx, |h, _| h.dialog.clone());
    let at = format!("{section:?} at {}x{}", win.0, win.1);
    let mut problems: Vec<String> = Vec::new();
    let mut found: BTreeSet<&'static str> = BTreeSet::new();
    let keys: Vec<&'static str> = registry::all().iter().map(|i| i.key).collect();
    let mut rows_seen = 0usize;
    let mut offset = 0.0f32;
    for _ in 0..200 {
        dialog.update(cx, |d, _| d.scroll.set_offset(point(px(0.0), px(-offset))));
        // One draw per count: the numbers start from 0 for it.
        reset_probe_numbers();
        redraw(cx);
        let (rows, segs) = probe_counts();
        let epoch = probe_epoch();
        let Some(frame) = bounds(cx, "settings-frame".into()) else {
            problems.push(format!("{at}: the dialog frame was not drawn"));
            break;
        };
        let Some(pane) = bounds(cx, "settings-pane".into()) else {
            problems.push(format!("{at}: the settings pane was not drawn"));
            break;
        };
        let window = Bounds::new(point(px(0.0), px(0.0)), size(px(win.0), px(win.1)));
        if !inside(&frame, &window) {
            problems.push(format!(
                "{at}: the dialog {frame:?} does not fit the window {window:?}"
            ));
        }
        if !inside(&pane, &frame) {
            problems.push(format!(
                "{at}: the pane {pane:?} leaves the dialog {frame:?}"
            ));
        }
        for k in &keys {
            if bounds(cx, format!("setting-row:{k}")).is_some() {
                found.insert(k);
            }
        }
        let mut drawn: Vec<(usize, Bounds<Pixels>)> = Vec::new();
        for n in 0..rows {
            let Some(row) = bounds(cx, format!("form-row-{epoch}-{n}")) else {
                continue; // from an earlier draw, no longer in the frame
            };
            rows_seen += 1;
            let part =
                |cx: &mut VisualTestContext, p: &str| bounds(cx, format!("form-{p}-{epoch}-{n}"));
            let label = part(cx, "label");
            let tag = format!(
                "{at}: row {n} (label {:?})",
                label.map(|l| (l.origin.x, l.origin.y))
            );
            if row.size.width <= px(0.0) || row.size.height <= px(0.0) {
                problems.push(format!("{tag} is zero-sized: {row:?}"));
            }
            if row.left() < pane.left() - px(SLACK) || row.right() > pane.right() + px(SLACK) {
                problems.push(format!(
                    "{tag} leaves the dialog's content width: row {row:?}, pane {pane:?}"
                ));
            }
            for p in ["left", "label", "hint", "control"] {
                let Some(b) = part(cx, p) else { continue };
                if b.size.width <= px(0.0) || b.size.height <= px(0.0) {
                    problems.push(format!("{tag}: {p} is zero-sized: {b:?}"));
                }
                if !inside(&b, &row) {
                    problems.push(format!("{tag}: {p} {b:?} overflows its row {row:?}"));
                }
            }
            let left = part(cx, "left");
            for p in ["label", "hint"] {
                if let (Some(b), Some(l)) = (part(cx, p), left)
                    && !inside(&b, &l)
                {
                    problems.push(format!("{tag}: {p} {b:?} is cut off by its column {l:?}"));
                }
            }
            drawn.push((n, row));
        }
        for (i, (a, ra)) in drawn.iter().enumerate() {
            for (b, rb) in &drawn[i + 1..] {
                if overlaps(ra, rb) && !inside(ra, rb) && !inside(rb, ra) {
                    problems.push(format!("{at}: rows {a} {ra:?} and {b} {rb:?} overlap"));
                }
            }
        }
        for n in 0..segs {
            let Some(w) = bounds(cx, format!("segmented-wrap-{epoch}-{n}")) else {
                continue;
            };
            if w.right() > pane.right() + px(SLACK) || w.left() < pane.left() - px(SLACK) {
                problems.push(format!(
                    "{at}: segmented control {n} {w:?} is cut off by the content width {pane:?}"
                ));
            }
            if w.size.height > line + px(SLACK) {
                problems.push(format!(
                    "{at}: segmented control {n} wraps ({:?} high, one line is {line:?})",
                    w.size.height
                ));
            }
        }
        let max = dialog.read_with(cx, |d, _| f32::from(d.scroll.max_offset().height));
        if offset >= max {
            break;
        }
        offset = (offset + 240.0).min(max);
    }
    let _ = rows_seen;
    (problems, found)
}

fn sweep(cx: &mut TestAppContext, win: (f32, f32), problems: &mut Vec<String>) {
    let line = one_line_segmented_height(cx);
    let mut found: BTreeSet<&'static str> = BTreeSet::new();
    for (section, _) in SECTIONS {
        let (mut p, f) = sweep_page(cx, *section, win, line);
        if win == SMALLEST {
            // Known gap, see `KNOWN_WRAPS_AT_SMALLEST`: exactly these may wrap, no more, no fewer.
            let (wraps, mut rest): (Vec<String>, Vec<String>) =
                p.drain(..).partition(|m| m.contains(" wraps ("));
            let mut wraps = wraps;
            wraps.sort();
            wraps.dedup();
            let known = KNOWN_WRAPS_AT_SMALLEST
                .iter()
                .find(|(s, _)| s == section)
                .map_or(0, |(_, n)| *n);
            if wraps.len() != known {
                rest.push(format!(
                    "{section:?} at {}x{}: {} segmented control(s) wrap, {known} expected (KNOWN_WRAPS_AT_SMALLEST): {wraps:?}",
                    win.0,
                    win.1,
                    wraps.len()
                ));
            }
            p = rest;
        }
        problems.extend(p);
        found.extend(f);
    }
    // Every setting of the registry that has a page is drawn as a row on it.
    for info in registry::all() {
        // The key bindings map is edited as one row per action on its own page, not as a row.
        let own_page = matches!(info.kind, registry::Kind::ChordMap);
        if info.page.is_some() && !own_page && !found.contains(info.key) {
            problems.push(format!(
                "setting {:?} (page {:?}) has no row on its page",
                info.key, info.page
            ));
        }
    }
}

/// One test for both sizes: the dialog's height limit is a process-wide value (`set_max_height`),
/// so two tests running side by side would change each other's window.
#[gpui::test]
fn every_settings_page_is_laid_out_at_the_normal_and_the_smallest_size(cx: &mut TestAppContext) {
    let mut problems = Vec::new();
    sweep(cx, NORMAL, &mut problems);
    sweep(cx, SMALLEST, &mut problems);
    problems.sort();
    problems.dedup();
    assert!(
        problems.is_empty(),
        "{} layout problem(s) in Settings:\n{}",
        problems.len(),
        problems.join("\n")
    );
}
