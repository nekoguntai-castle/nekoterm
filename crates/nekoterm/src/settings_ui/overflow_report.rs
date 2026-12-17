//! How tall each Settings page is, against the room the dialog gives it. Run by hand
//! (`cargo test -p nekoterm overflow_report -- --ignored --nocapture`); it prints a table and
//! checks nothing. Linux and macOS only, like `layout_sweep`.

use super::*;
use crate::ui::modal::backdrop;
use gpui::{TestAppContext, VisualTestContext, size};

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

const HEADINGS: &[&str] = &[
    "Theme",
    "Connections",
    "Startup",
    "Updates",
    "History",
    "AI Assistant & MCP",
    "Sync",
    "Environment labels",
    "Font",
    "Appearance",
    "Look",
    "Behaviour",
    "Mouse and clipboard",
    "Alerts",
    "Host discovery",
    "Production safety",
    "Shell integration",
    "Local shell",
    "Session logs",
    "Files",
    "Typed input",
    "Import",
    "Export the selected theme",
    "Colours",
    "Quick commands",
    "Trusted X11 hosts",
    "Trusted SSH agent hosts",
    "Saved passwords",
    "SSH keys",
    "Known SSH hosts",
    "Profiles",
];

fn measure(
    cx: &mut TestAppContext,
    section: SettingsSection,
    win: (f32, f32),
    prep: Option<fn(&mut SettingsDialog)>,
    label: &str,
) {
    let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
        let dialog = cx.new(|cx| SettingsDialog::new(section, window, cx));
        Host { dialog }
    });
    cx.simulate_resize(size(px(win.0), px(win.1)));
    let dialog = host.read_with(cx, |h, _| h.dialog.clone());
    if let Some(prep) = prep {
        dialog.update(cx, |d, _| prep(d));
    }
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    let (view, max) = dialog.read_with(cx, |d, _| {
        (
            f32::from(d.scroll.bounds().size.height),
            f32::from(d.scroll.max_offset().height),
        )
    });
    let frame = cx.debug_bounds("settings-frame");
    let pane = cx.debug_bounds("settings-pane");
    let top = pane.map(|b| f32::from(b.top())).unwrap_or(0.0);
    let mut heads = Vec::new();
    for h in HEADINGS {
        let sel: &'static str = Box::leak(format!("section-title:{h}").into_boxed_str());
        if let Some(b) = cx.debug_bounds(sel) {
            heads.push((f32::from(b.top()) - top, *h));
        }
    }
    heads.sort_by(|a, b| a.0.total_cmp(&b.0));
    let content = view + max;
    eprintln!(
        "overflow: {label} at {}x{}: frame {:?}, pane {:.0} tall, content {:.0}, overflow {:.0} ({:.2} screens)",
        win.0,
        win.1,
        frame.map(|f| (f32::from(f.size.width), f32::from(f.size.height))),
        view,
        content,
        max,
        content / view.max(1.0)
    );
    for (y, h) in heads {
        eprintln!("overflow:     {y:>6.0}  {h}");
    }
}

fn show_every_look_control(d: &mut SettingsDialog) {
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

#[gpui::test]
#[ignore = "prints a report; run by hand"]
fn overflow_report(cx: &mut TestAppContext) {
    for win in [(1000.0, 640.0), (1226.0, 817.0), (1440.0, 900.0)] {
        for (section, name) in SECTIONS {
            measure(cx, *section, win, None, name);
        }
        measure(
            cx,
            SettingsSection::Terminal,
            win,
            Some(show_every_look_control),
            "Terminal (see-through, picture)",
        );
    }
}
