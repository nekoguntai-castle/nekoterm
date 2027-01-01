//! Layout sweep: draw every Settings page in a test window and fail when a row is laid out
//! badly. It walks `SECTIONS` (every page the dialog has, which includes every page of the
//! settings registry), scrolls each page from top to bottom, and checks each row at the normal
//! window size, in a large window and at the smallest one we support.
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
use crate::ui::modal::backdrop;
use crate::ui::widgets::{
    probe_counts, probe_epoch, probe_text, reset_probe_numbers, segment, segmented,
};
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};
use nekoterm_store::settings_registry as registry;
use std::collections::BTreeSet;

/// The window Settings normally opens in.
const NORMAL: (f32, f32) = (1000.0, 640.0);
/// A large window: the dialog grows with it (most of the width, up to its cap), so the rows are
/// held to a wide layout too.
const WIDE: (f32, f32) = (1440.0, 900.0);
/// The smallest window we support. `window_hub` enforces this minimum size; the layout is held to
/// it (the dialog is 780 wide and shrinks to the window).
const SMALLEST: (f32, f32) = (
    crate::window_hub::MIN_WINDOW_WIDTH,
    crate::window_hub::MIN_WINDOW_HEIGHT,
);
/// Segmented controls that still wrap at the smallest size, by page and control id. None now: the
/// "Reset to default" link of a stacked row sits under the control, so these rows have the whole
/// width. The test fails when a control starts to wrap, and when one listed here stops.
const KNOWN_WRAPS_AT_SMALLEST: &[(SettingsSection, &str)] = &[];

/// Fewest form rows and segmented controls the sweep must have measured on a page: a probe whose
/// numbers stopped matching would otherwise make every check pass on nothing. (The Background page
/// draws the window effect and picture rows only for a look that uses them: the sweep draws that
/// look separately.)
/// (section, rows, segmented controls)
const MIN_MEASURED: &[(SettingsSection, usize, usize)] = &[
    (SettingsSection::Appearance, 3, 1),
    (SettingsSection::Background, 4, 1),
    (SettingsSection::Terminal, 8, 6),
    (SettingsSection::Shell, 3, 0),
    (SettingsSection::Window, 4, 3),
    (SettingsSection::Connections, 6, 0),
    (SettingsSection::Logging, 7, 1),
    (SettingsSection::Secrets, 3, 1),
    (SettingsSection::Profiles, 1, 0),
    (SettingsSection::Updates, 4, 1),
    (SettingsSection::Ai, 6, 2),
];
/// Fewest form rows and segmented controls the Window page must measure when `ui.startup_restore`
/// is `"layout"` (showing the Startup layout selector row): (rows, segmented controls).
const MIN_STARTUP_LAYOUT: (usize, usize) = (5, 3);
/// Fewest form rows and segmented controls the Background page must measure with every Look control
/// shown (the window effect and the picture rows included): (rows, segmented controls).
const MIN_CUSTOM_LOOK: (usize, usize) = (9, 3);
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
            .child(backdrop(self.dialog.clone(), 0))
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

/// What one page's sweep found.
#[derive(Default)]
struct PageResult {
    problems: Vec<String>,
    /// Registry keys whose `setting-row:<key>` was drawn.
    found: BTreeSet<&'static str>,
    /// Most form rows and segmented controls measured in one draw.
    rows: usize,
    segmented: usize,
    /// Ids of the segmented controls that wrapped.
    wrapped: BTreeSet<String>,
}

/// Draw `section` in a `win`-sized window, scrolling from top to bottom.
fn sweep_page(
    cx: &mut TestAppContext,
    section: SettingsSection,
    win: (f32, f32),
    line: Pixels,
    prep: Option<fn(&mut SettingsDialog)>,
) -> PageResult {
    let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
        let dialog = cx.new(|cx| SettingsDialog::new(section, window, cx));
        Host { dialog }
    });
    cx.simulate_resize(size(px(win.0), px(win.1)));
    let dialog = host.read_with(cx, |h, _| h.dialog.clone());
    if let Some(prep) = prep {
        cx.run_until_parked();
        dialog.update(cx, |d, _| prep(d));
    }
    let at = format!("{section:?} at {}x{}", win.0, win.1);
    // The first draw of a page may start work that ends in a redraw (the Background page looks at
    // its pack folder and decodes its previews). Let that settle, so the measured draw below is
    // the only one in its window of numbers.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    settle_lookups(cx, &dialog);
    let mut res = PageResult::default();
    let keys: Vec<&'static str> = registry::all().iter().map(|i| i.key).collect();
    let mut offset = 0.0f32;
    for _ in 0..200 {
        dialog.update(cx, |d, _| d.scroll.set_offset(point(px(0.0), px(-offset))));
        // Drain any pending draw from the scroll update or background notifications before
        // resetting the probe counters so the refresh below records exactly one draw.
        cx.run_until_parked();
        reset_probe_numbers();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let (rows, segs) = probe_counts();
        let epoch = probe_epoch();
        let Some(frame) = bounds(cx, "settings-frame".into()) else {
            res.problems
                .push(format!("{at}: the dialog frame was not drawn"));
            break;
        };
        let Some(pane) = bounds(cx, "settings-pane".into()) else {
            res.problems
                .push(format!("{at}: the settings pane was not drawn"));
            break;
        };
        let problems = &mut res.problems;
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
                res.found.insert(k);
            }
        }
        let mut drawn: Vec<(String, Bounds<Pixels>)> = Vec::new();
        for n in 0..rows {
            let Some(row) = bounds(cx, format!("form-row-{epoch}-{n}")) else {
                continue;
            };
            let part =
                |cx: &mut VisualTestContext, p: &str| bounds(cx, format!("form-{p}-{epoch}-{n}"));
            let title = probe_text("row", n).unwrap_or_else(|| format!("#{n}"));
            let tag = format!("{at}: row {title:?}");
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
            drawn.push((title, row));
        }
        // Every row built in this draw must have been measured: a missing one means the probe
        // names no longer match, and nothing else would be checked.
        if drawn.len() != rows {
            problems.push(format!(
                "{at}: {rows} form rows were built but {} measured (probe names out of step)",
                drawn.len()
            ));
        }
        for (i, (a, ra)) in drawn.iter().enumerate() {
            for (b, rb) in &drawn[i + 1..] {
                if overlaps(ra, rb) && !inside(ra, rb) && !inside(rb, ra) {
                    problems.push(format!(
                        "{at}: rows {a:?} and {b:?} overlap: {ra:?}, {rb:?}"
                    ));
                }
            }
        }
        let mut measured_segs = 0;
        for n in 0..segs {
            let Some(w) = bounds(cx, format!("segmented-wrap-{epoch}-{n}")) else {
                continue;
            };
            measured_segs += 1;
            let id = probe_text("segmented", n).unwrap_or_else(|| format!("#{n}"));
            if w.right() > pane.right() + px(SLACK) || w.left() < pane.left() - px(SLACK) {
                problems.push(format!(
                    "{at}: segmented control {id:?} {w:?} is cut off by the content width {pane:?}"
                ));
            }
            if w.size.height > line + px(SLACK) {
                res.wrapped.insert(id);
            }
        }
        if measured_segs != segs {
            problems.push(format!(
                "{at}: {segs} segmented controls were built but {measured_segs} measured (probe names out of step)"
            ));
        }
        res.rows = res.rows.max(drawn.len());
        res.segmented = res.segmented.max(measured_segs);
        let step = (f32::from(pane.size.height) * 0.75).max(240.0);
        let max = dialog.read_with(cx, |d, _| f32::from(d.scroll.max_offset().height));
        if offset >= max {
            break;
        }
        offset = (offset + step).min(max);
    }
    res
}

/// Wait for the two look-ups the dialog starts on its own thread when it opens (the installed
/// shells, the AWS profile names): each ends in a redraw, and one that landed between the probe
/// reset and the measuring would be counted twice ("built but measured" at half). Under load
/// (the whole test binary at once) that happened by chance.
fn settle_lookups(cx: &mut VisualTestContext, dialog: &Entity<SettingsDialog>) {
    for _ in 0..500 {
        cx.run_until_parked();
        if dialog.read_with(cx, |d, _| d.shells_found && d.aws_found) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    cx.run_until_parked();
}

fn sweep(cx: &mut TestAppContext, win: (f32, f32), problems: &mut Vec<String>) {
    let line = one_line_segmented_height(cx);
    let mut found: Vec<(SettingsSection, &'static str)> = Vec::new();
    for (section, _) in SECTIONS {
        let at = format!("{section:?} at {}x{}", win.0, win.1);
        // Every Advanced fold open: the rows in a closed fold are not drawn, and each is a
        // setting the sweep has to find on its page.
        let r = sweep_page(cx, *section, win, line, Some(open_every_fold));
        eprintln!(
            "layout sweep: {at}: {} form rows, {} segmented controls measured",
            r.rows, r.segmented
        );
        problems.extend(r.problems);
        found.extend(r.found.iter().map(|k| (*section, *k)));
        // A page that has rows must have had them measured.
        if let Some((_, rows, segs)) = MIN_MEASURED.iter().find(|(s, _, _)| s == section)
            && (r.rows < *rows || r.segmented < *segs)
        {
            problems.push(format!(
                "{at}: measured {} form rows and {} segmented controls, at least {rows} and {segs} expected (MIN_MEASURED)",
                r.rows, r.segmented
            ));
        }
        // Wrapping: nothing may wrap at the normal size; at the smallest size exactly the
        // known ones do.
        let known: BTreeSet<String> = if win == SMALLEST {
            KNOWN_WRAPS_AT_SMALLEST
                .iter()
                .filter(|(s, _)| s == section)
                .map(|(_, id)| id.to_string())
                .collect()
        } else {
            BTreeSet::new()
        };
        for id in r.wrapped.difference(&known) {
            problems.push(format!("{at}: segmented control {id:?} wraps"));
        }
        for id in known.difference(&r.wrapped) {
            problems.push(format!(
                "{at}: segmented control {id:?} no longer wraps: remove it from KNOWN_WRAPS_AT_SMALLEST"
            ));
        }
    }
    // The Look section draws "Behind the window" and the picture rows only for a look that needs
    // them. A see-through window with a picture (Image) needs all of them: draw that too.
    {
        let at = format!("Background (Look with a picture) at {}x{}", win.0, win.1);
        let r = sweep_page(
            cx,
            SettingsSection::Background,
            win,
            line,
            Some(show_every_look_control),
        );
        problems.extend(r.problems);
        if r.rows < MIN_CUSTOM_LOOK.0 || r.segmented < MIN_CUSTOM_LOOK.1 {
            problems.push(format!(
                "{at}: measured {} form rows and {} segmented controls, at least {} and {} expected (MIN_CUSTOM_LOOK)",
                r.rows, r.segmented, MIN_CUSTOM_LOOK.0, MIN_CUSTOM_LOOK.1
            ));
        }
        for id in &r.wrapped {
            problems.push(format!("{at}: segmented control {id:?} wraps"));
        }
        found.extend(r.found.iter().map(|k| (SettingsSection::Background, *k)));
    }
    // Quick commands editor (Name, Text, Enter, Description, Folder, Scope) must also fit cleanly
    // at both normal and smallest window sizes.
    {
        let at = format!("QuickCommands (Editor) at {}x{}", win.0, win.1);
        let r = sweep_page(
            cx,
            SettingsSection::QuickCommands,
            win,
            line,
            Some(show_quick_editor),
        );
        problems.extend(r.problems);
        if r.rows < 6 {
            problems.push(format!(
                "{at}: measured {} form rows, at least 6 expected",
                r.rows
            ));
        }
        for id in &r.wrapped {
            problems.push(format!("{at}: segmented control {id:?} wraps"));
        }
    }
    // The Startup layout picker is only shown when ui.startup_restore == "layout": sweep that too.
    {
        let at = format!("Window (Startup layout) at {}x{}", win.0, win.1);
        let r = sweep_page(
            cx,
            SettingsSection::Window,
            win,
            line,
            Some(show_startup_layout_control),
        );
        problems.extend(r.problems);
        if r.rows < MIN_STARTUP_LAYOUT.0 || r.segmented < MIN_STARTUP_LAYOUT.1 {
            problems.push(format!(
                "{at}: measured {} form rows and {} segmented controls, at least {} and {} expected (MIN_STARTUP_LAYOUT)",
                r.rows, r.segmented, MIN_STARTUP_LAYOUT.0, MIN_STARTUP_LAYOUT.1
            ));
        }
        for id in &r.wrapped {
            problems.push(format!("{at}: segmented control {id:?} wraps"));
        }
        found.extend(r.found.iter().map(|k| (SettingsSection::Window, *k)));
    }
    // Every setting of the registry that has a page is drawn as a row on that page (search,
    // "reset this page" and revert go by the registry's page), and on no other.
    for info in registry::all() {
        // The key bindings map is edited as one row per action on its own page, not as a row.
        let own_page = matches!(info.kind, registry::Kind::ChordMap);
        let Some(page) = info.page else { continue };
        if own_page {
            continue;
        }
        let home = super::search::section_of(page);
        if !found.contains(&(home, info.key)) {
            problems.push(format!(
                "setting {:?} (page {page:?}) has no row on its page",
                info.key
            ));
        }
        for (s, _) in found.iter().filter(|(s, k)| *k == info.key && *s != home) {
            problems.push(format!(
                "setting {:?} (page {page:?}) also has a row on {s:?}",
                info.key
            ));
        }
    }
}

/// Open the Advanced fold of every page.
fn open_every_fold(d: &mut SettingsDialog) {
    for (section, _) in SECTIONS {
        d.folds
            .set_open(page_plan::FoldId::Advanced(*section), true);
    }
}

/// Settings for which the Window page shows the Startup layout selector.
fn show_startup_layout_control(d: &mut SettingsDialog) {
    // The Window page keeps some rows in its Advanced fold: they count here too.
    open_every_fold(d);
    d.s.extra.insert(
        crate::layouts_ui::STARTUP_RESTORE_KEY.into(),
        serde_json::json!("layout"),
    );
}

/// Settings for which the Look section shows every control: see-through, with a picture.
fn show_every_look_control(d: &mut SettingsDialog) {
    // The picture's fit, position and dimming, the tint and the effect sit in the Advanced fold.
    open_every_fold(d);
    d.s.extra.insert(
        crate::bg_image::KEY.into(),
        serde_json::json!("/picture.png"),
    );
    d.s.extra
        .insert(crate::bg_effect::OPACITY_KEY.into(), serde_json::json!(70));
    // The row is drawn only where a material exists; a search hit draws it everywhere.
    d.bg.wanted.effect = true;
    // The window tint row too, with its picker open.
    d.bg.wanted.tint = true;
    d.bg.tint_open = true;
}

fn show_quick_editor(d: &mut SettingsDialog) {
    d.quick.editing = Some(quick_commands::Editing {
        id: None,
        enter: false,
        err: None,
        base: None,
        stored_changed: false,
    });
}

#[gpui::test]
fn every_settings_page_is_laid_out_at_the_normal_wide_and_smallest_size(cx: &mut TestAppContext) {
    let mut problems = Vec::new();
    sweep(cx, NORMAL, &mut problems);
    sweep(cx, WIDE, &mut problems);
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

fn show_secrets_move_buttons(d: &mut SettingsDialog) {
    d.s.secret_backend = SecretBackendChoice::Keychain;
    d.secrets_where = Some(SecretsWhere {
        locations: Ok(nekoterm_store::secrets::SecretLocations {
            only_keychain: 0,
            only_vault: 2,
            both: 0,
            ..Default::default()
        }),
        vault_exists: Some(true),
        keychain_checked: false,
    });
}

fn measure_buttons(
    cx: &mut TestAppContext,
    section: SettingsSection,
    win: (f32, f32),
    prep: Option<fn(&mut SettingsDialog)>,
    probes: &[&'static str],
) -> (Bounds<Pixels>, BTreeMap<&'static str, Bounds<Pixels>>) {
    let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
        let dialog = cx.new(|cx| SettingsDialog::new(section, window, cx));
        Host { dialog }
    });
    cx.simulate_resize(size(px(win.0), px(win.1)));
    let dialog = host.read_with(cx, |h, _| h.dialog.clone());
    if let Some(prep) = prep {
        cx.run_until_parked();
        dialog.update(cx, |d, _| prep(d));
    }
    // The first draw of a page may start work that ends in a redraw (the Background page looks at
    // its pack folder and decodes its previews). Let that settle, so the measured draw below is
    // the only one in its window of numbers.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let mut found: BTreeMap<&'static str, Bounds<Pixels>> = BTreeMap::new();
    let mut pane_bounds = None;
    let mut offset = 0.0f32;
    for _ in 0..200 {
        dialog.update(cx, |d, _| d.scroll.set_offset(point(px(0.0), px(-offset))));
        cx.run_until_parked();
        reset_probe_numbers();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let epoch = probe_epoch();
        let pane = bounds(cx, "settings-pane".into()).unwrap_or_else(|| {
            panic!(
                "{section:?} at {}x{}: the settings pane was not drawn",
                win.0, win.1
            )
        });
        pane_bounds = Some(pane);
        for &probe in probes {
            if let Some(b) = bounds(cx, format!("settings-btn-{epoch}-{probe}")) {
                found.insert(probe, b);
            }
        }
        if found.len() == probes.len() {
            break;
        }
        let step = (f32::from(pane.size.height) * 0.75).max(240.0);
        let max = dialog.read_with(cx, |d, _| f32::from(d.scroll.max_offset().height));
        if offset >= max {
            break;
        }
        offset = (offset + step).min(max);
    }
    let pane = pane_bounds.expect("at least one draw");
    (pane, found)
}

#[gpui::test]
fn action_buttons_stay_compact(cx: &mut TestAppContext) {
    type ButtonCase = (
        SettingsSection,
        Option<fn(&mut SettingsDialog)>,
        &'static [&'static str],
    );
    const CASES: &[ButtonCase] = &[
        (
            SettingsSection::Updates,
            None,
            &["about-open", "report-problem-open"],
        ),
        (SettingsSection::Shell, None, &["shell-setup-open"]),
        (SettingsSection::Ai, None, &["manage-mcp-open"]),
        (
            SettingsSection::Secrets,
            None,
            &[
                "open-secrets",
                "open-password-managers",
                "open-keygen",
                "open-keys",
                "open-known-hosts",
            ],
        ),
        (
            SettingsSection::Secrets,
            Some(show_secrets_move_buttons),
            &["check-keychain", "move-secrets"],
        ),
    ];
    for &(section, prep, probes) in CASES {
        let (_, normal_bounds) = measure_buttons(cx, section, NORMAL, prep, probes);
        let (wide_pane, wide_bounds) = measure_buttons(cx, section, WIDE, prep, probes);
        let (smallest_pane, smallest_bounds) = measure_buttons(cx, section, SMALLEST, prep, probes);
        let max_width = wide_pane.size.width - px(crate::ui::widgets::LABEL_COLUMN) - px(40.0);
        for &probe in probes {
            let normal = normal_bounds.get(probe).unwrap_or_else(|| {
                panic!("{section:?} at NORMAL: button {probe:?} was not laid out")
            });
            let wide = wide_bounds.get(probe).unwrap_or_else(|| {
                panic!("{section:?} at WIDE: button {probe:?} was not laid out")
            });
            let smallest = smallest_bounds.get(probe).unwrap_or_else(|| {
                panic!("{section:?} at SMALLEST: button {probe:?} was not laid out")
            });
            assert!(
                normal.size.width > px(0.0) && normal.size.height > px(0.0),
                "{section:?} at NORMAL: button {probe:?} has zero size: {normal:?}"
            );
            assert!(
                wide.size.width > px(0.0) && wide.size.height > px(0.0),
                "{section:?} at WIDE: button {probe:?} has zero size: {wide:?}"
            );
            assert!(
                (wide.size.width - normal.size.width).abs() <= px(SLACK),
                "{section:?}: button {probe:?} grew from {:?} to {:?} when widening dialog",
                normal.size.width,
                wide.size.width
            );
            assert!(
                wide.size.width < max_width,
                "{section:?}: button {probe:?} stretched to {:?} (limit {max_width:?})",
                wide.size.width
            );
            assert!(
                smallest.size.width > px(0.0) && smallest.size.height > px(0.0),
                "{section:?} at SMALLEST: button {probe:?} has zero size: {smallest:?}"
            );
            assert!(
                smallest.left() >= smallest_pane.left() - px(SLACK)
                    && smallest.right() <= smallest_pane.right() + px(SLACK),
                "{section:?} at SMALLEST: button {probe:?} {smallest:?} overflows pane {smallest_pane:?}"
            );
        }
    }
}
