//! Search across all open terminal panes in the current window (`Action::SearchAllTabs`).
//!
//! Privacy & safety rules:
//! * In-memory only: zero disk or settings persistence; query and results are dropped on close.
//! * Searches only open terminal panes of the current window.
//! * Private tabs are excluded by default; opting in via "Include Private tabs" marks hits with
//!   a "Private" pill and still persists nothing.
//! * Scans are chunked through [`crate::find::Scan`] so each `term.lock()` is held briefly and
//!   results stay bounded (`PER_PANE_CAP` per pane, `TOTAL_CAP` overall).

use crate::app::AppRequest;
use crate::find::{self, FindOptions};
use crate::terminal::Listener;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{dialog_footer, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::panes::PaneId;
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::Btn;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, Render, ScrollHandle, Styled,
    Subscription, Window, div, px,
};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Debounce delay before starting a cross-tab scan after typing.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// Maximum matches retained from a single pane.
pub const PER_PANE_CAP: usize = 200;

/// Maximum matching lines retained across all panes combined.
pub const TOTAL_CAP: usize = 2_000;

/// Snapshot of one open terminal pane eligible for cross-tab search.
#[derive(Clone)]
pub struct SearchPaneTarget {
    pub pane_id: PaneId,
    pub tab_title: String,
    pub pane_title: String,
    pub is_private: bool,
    pub term: Arc<FairMutex<Term<Listener>>>,
}

/// Action requested when the user picks a search result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchAllJump {
    pub pane_id: PaneId,
    pub query: String,
    pub opts: FindOptions,
    pub stable_row: i64,
}

/// Callback returning the open terminal panes of the current window.
pub type CollectTargetsFn = Rc<dyn Fn(&App) -> Vec<SearchPaneTarget>>;

/// Callback invoked when the user activates a search hit.
pub type SearchJumpFn = Rc<dyn Fn(SearchAllJump, &mut Window, &mut App)>;

/// Parameters for opening [`SearchAllTabsDialog`].
#[derive(Clone)]
pub struct SearchAllSpec {
    pub initial_query: String,
    pub initial_opts: FindOptions,
    pub collect_targets: CollectTargetsFn,
    pub on_jump: SearchJumpFn,
}

/// One matching line returned by cross-tab search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchAllHit {
    pub pane_id: PaneId,
    pub tab_title: String,
    pub pane_title: String,
    pub is_private: bool,
    pub stable_row: i64,
    pub line_text: String,
}

/// Pure helper: scan a slice of targets synchronously (used in unit tests and as the reference
/// behaviour of the chunked async scanner).
#[cfg(test)]
pub(crate) fn scan_targets_sync(
    targets: &[SearchPaneTarget],
    query: &str,
    opts: FindOptions,
    include_private: bool,
    per_pane_cap: usize,
    total_cap: usize,
) -> Result<(Vec<SearchAllHit>, bool), String> {
    if query.is_empty() {
        return Ok((Vec::new(), false));
    }
    // Validate regex upfront.
    let _ = find::Scan::with_max_matches(query, opts, per_pane_cap)?;
    let mut hits = Vec::new();
    let mut truncated = false;
    for target in targets {
        if target.is_private && !include_private {
            continue;
        }
        let remaining = total_cap.saturating_sub(hits.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let mut scan = find::Scan::with_max_matches(query, opts, per_pane_cap)?;
        let term = target.term.lock();
        while !scan.step(&term, Duration::MAX) {}
        if scan.is_empty_match() {
            return Err("The pattern matches empty text".to_string());
        }
        if scan.is_truncated() {
            truncated = true;
        }
        let cap = remaining.min(per_pane_cap);
        let (lines, lines_trunc) = find::extract_matching_lines(&term, scan.spans(), cap);
        if lines_trunc {
            truncated = true;
        }
        for (stable_row, line_text) in lines {
            hits.push(SearchAllHit {
                pane_id: target.pane_id,
                tab_title: target.tab_title.clone(),
                pane_title: target.pane_title.clone(),
                is_private: target.is_private,
                stable_row,
                line_text,
            });
        }
    }
    Ok((hits, truncated))
}

pub struct SearchAllTabsDialog {
    field: Entity<TextField>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    opts: FindOptions,
    /// Query and options that produced `self.hits` (so activating a hit never mixes a newly typed
    /// debounced query with stale results from the previous scan).
    last_query: String,
    last_opts: FindOptions,
    include_private: bool,
    hits: Vec<SearchAllHit>,
    selected: usize,
    scanning: bool,
    truncated: bool,
    error: Option<String>,
    scan_gen: u64,
    debounce_task: Option<gpui::Task<()>>,
    scan_task: Option<gpui::Task<()>>,
    collect_targets: CollectTargetsFn,
    on_jump: SearchJumpFn,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for SearchAllTabsDialog {}

impl Focusable for SearchAllTabsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for SearchAllTabsDialog {
    fn drop(&mut self) {
        self.hits.clear();
    }
}

impl SearchAllTabsDialog {
    pub fn new(spec: SearchAllSpec, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_query = spec.initial_query;
        let field = cx.new(|cx| {
            TextField::new("search-all-field", cx)
                .placeholder("Search across all open tabs")
                .with_max_chars(find::MAX_QUERY_CHARS)
        });
        if !initial_query.is_empty() {
            field.update(cx, |f, cx| {
                f.set_text(&initial_query, cx);
                f.select_all(cx);
            });
        }
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => this.schedule_debounced_scan(cx),
                FieldEvent::Submit => this.activate_selected(window, cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            },
        );
        field.update(cx, |f, _| f.focus(window));
        let mut dialog = Self {
            field,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            opts: spec.initial_opts,
            last_query: String::new(),
            last_opts: spec.initial_opts,
            include_private: false,
            hits: Vec::new(),
            selected: 0,
            scanning: false,
            truncated: false,
            error: None,
            scan_gen: 0,
            debounce_task: None,
            scan_task: None,
            collect_targets: spec.collect_targets,
            on_jump: spec.on_jump,
            _sub: sub,
        };
        if !initial_query.is_empty() {
            dialog.start_scan(cx);
        }
        dialog
    }

    fn schedule_debounced_scan(&mut self, cx: &mut Context<Self>) {
        self.scan_gen = self.scan_gen.wrapping_add(1);
        self.scan_task = None;
        let query = self.field.read(cx).text().to_string();
        if query.is_empty() {
            self.debounce_task = None;
            self.hits.clear();
            self.last_query.clear();
            self.selected = 0;
            self.scanning = false;
            self.truncated = false;
            self.error = None;
            cx.notify();
            return;
        }
        self.scanning = true;
        self.error = None;
        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |d, cx| {
                d.debounce_task = None;
                d.start_scan(cx);
            });
        }));
        cx.notify();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.debounce_task = None;
        self.scan_gen = self.scan_gen.wrapping_add(1);
        let generation = self.scan_gen;
        let query = self.field.read(cx).text().to_string();
        if query.is_empty() {
            self.scan_task = None;
            self.hits.clear();
            self.selected = 0;
            self.scanning = false;
            self.truncated = false;
            self.error = None;
            cx.notify();
            return;
        }
        let opts = self.opts;
        // Validate pattern upfront before spawning async slices.
        if let Err(why) = find::Scan::with_max_matches(&query, opts, PER_PANE_CAP) {
            self.scan_task = None;
            self.hits.clear();
            self.selected = 0;
            self.scanning = false;
            self.truncated = false;
            self.error = Some(why);
            cx.notify();
            return;
        }
        let include_private = self.include_private;
        let targets: Vec<SearchPaneTarget> = (self.collect_targets)(cx)
            .into_iter()
            .filter(|t| include_private || !t.is_private)
            .collect();
        self.scanning = true;
        self.error = None;
        self.truncated = false;
        self.hits.clear();
        self.selected = 0;

        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let mut collected: Vec<SearchAllHit> = Vec::new();
            let mut truncated = false;
            let mut empty_err = false;

            for target in targets {
                let remaining = TOTAL_CAP.saturating_sub(collected.len());
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                let Ok(mut scan) = find::Scan::with_max_matches(&query, opts, PER_PANE_CAP) else {
                    break;
                };
                loop {
                    let still_current = this
                        .read_with(cx, |d, _| d.scan_gen == generation)
                        .unwrap_or(false);
                    if !still_current {
                        return;
                    }
                    let done = {
                        let term = target.term.lock();
                        scan.step(&term, find::SLICE)
                    };
                    if done {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(2))
                        .await;
                }
                if scan.is_empty_match() {
                    empty_err = true;
                    break;
                }
                if scan.is_truncated() {
                    truncated = true;
                }
                let cap = remaining.min(PER_PANE_CAP);
                let (lines, lines_trunc) = {
                    let term = target.term.lock();
                    find::extract_matching_lines(&term, scan.spans(), cap)
                };
                if lines_trunc {
                    truncated = true;
                }
                for (stable_row, line_text) in lines {
                    collected.push(SearchAllHit {
                        pane_id: target.pane_id,
                        tab_title: target.tab_title.clone(),
                        pane_title: target.pane_title.clone(),
                        is_private: target.is_private,
                        stable_row,
                        line_text,
                    });
                }
            }

            let _ = this.update(cx, |d, cx| {
                if d.scan_gen != generation {
                    return;
                }
                d.scan_task = None;
                d.scanning = false;
                if empty_err {
                    d.hits.clear();
                    d.last_query.clear();
                    d.selected = 0;
                    d.truncated = false;
                    d.error = Some("The pattern matches empty text".to_string());
                } else {
                    d.hits = collected;
                    d.last_query = query;
                    d.last_opts = opts;
                    d.selected = 0;
                    d.truncated = truncated;
                    d.error = None;
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toggle_case(&mut self, cx: &mut Context<Self>) {
        self.opts.case_sensitive = !self.opts.case_sensitive;
        self.start_scan(cx);
    }

    fn toggle_whole_word(&mut self, cx: &mut Context<Self>) {
        self.opts.whole_word = !self.opts.whole_word;
        self.start_scan(cx);
    }

    fn toggle_regex(&mut self, cx: &mut Context<Self>) {
        self.opts.regex = !self.opts.regex;
        self.start_scan(cx);
    }

    fn toggle_include_private(&mut self, cx: &mut Context<Self>) {
        self.include_private = !self.include_private;
        self.start_scan(cx);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        let n = self.hits.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        cx.notify();
    }

    fn activate_hit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.scanning {
            return;
        }
        let Some(hit) = self.hits.get(index).cloned() else {
            return;
        };
        let jump = SearchAllJump {
            pane_id: hit.pane_id,
            query: self.last_query.clone(),
            opts: self.last_opts,
            stable_row: hit.stable_row,
        };
        let on_jump = self.on_jump.clone();
        self.hits.clear();
        self.last_query.clear();
        cx.emit(AppRequest::CloseDialog);
        on_jump(jump, window, cx);
    }

    fn activate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scanning || self.hits.is_empty() {
            return;
        }
        self.activate_hit(self.selected, window, cx);
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if !m.control && !m.platform {
            match (ks.key.as_str(), m.alt, m.shift) {
                ("up", false, false) => {
                    self.move_selection(-1, cx);
                    cx.stop_propagation();
                    return;
                }
                ("down", false, false) => {
                    self.move_selection(1, cx);
                    cx.stop_propagation();
                    return;
                }
                ("c", true, false) => {
                    self.toggle_case(cx);
                    cx.stop_propagation();
                    return;
                }
                ("w", true, false) => {
                    self.toggle_whole_word(cx);
                    cx.stop_propagation();
                    return;
                }
                ("r", true, false) => {
                    self.toggle_regex(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if crate::ui::modal::dialog_key(ev, window, cx) == Some(crate::ui::modal::ModalKey::Cancel)
        {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for SearchAllTabsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));

        let toggle_btn =
            |id: &'static str,
             label: &'static str,
             tip: &'static str,
             active: bool,
             run: fn(&mut SearchAllTabsDialog, &mut Context<SearchAllTabsDialog>)| {
                let el = div()
                    .id(id)
                    .px(px(7.0))
                    .h(px(26.0))
                    .flex_items_center()
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(if active { p.accent } else { p.border }))
                    .bg(hsla(if active { p.selected } else { p.raised }))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(if active { p.selected_text } else { p.text }))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(p.hover)))
                    .child(label)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            run(this, cx);
                        }),
                    );
                crate::ui::tooltip::with_tooltip(el, tip, p)
            };

        let controls = div()
            .hbox()
            .items_center()
            .gap(px(6.0))
            .child(div().flex_1().min_w_0().child(self.field.clone()))
            .child(toggle_btn(
                "search-all-case",
                "Aa",
                "Match case (Alt+C)",
                self.opts.case_sensitive,
                Self::toggle_case,
            ))
            .child(toggle_btn(
                "search-all-word",
                "Ab",
                "Match whole word (Alt+W)",
                self.opts.whole_word,
                Self::toggle_whole_word,
            ))
            .child(toggle_btn(
                "search-all-regex",
                ".*",
                "Regular expression (Alt+R)",
                self.opts.regex,
                Self::toggle_regex,
            ));

        let include_private = self.include_private;
        let private_row = div()
            .id("search-all-include-private")
            .hbox()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text_dim))
            .child(
                div()
                    .w(px(14.0))
                    .h(px(14.0))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(hsla(if include_private { p.accent } else { p.border }))
                    .bg(hsla(if include_private { p.accent } else { p.panel }))
                    .flex_center()
                    .text_size(px(10.0))
                    .text_color(hsla(crate::ui::palette::text_on(p.accent)))
                    .child(if include_private { "\u{2713}" } else { "" }),
            )
            .child("Include Private tabs")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_include_private(cx);
                }),
            );

        let query_empty = self.field.read(cx).text().is_empty();
        let status = if let Some(err) = &self.error {
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.danger))
                .child(format!("Not a valid pattern: {err}"))
        } else if query_empty {
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child("Searches open terminal tabs in this window only (never saved to disk).")
        } else if self.scanning {
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child("Searching open tabs...")
        } else if self.hits.is_empty() {
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child("No matches in open tabs.")
        } else {
            let plus = if self.truncated { "+" } else { "" };
            let noun = if self.hits.len() == 1 {
                "match"
            } else {
                "matches"
            };
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(format!("{}{plus} matching lines ({noun})", self.hits.len()))
        };

        let mut list = div()
            .vbox()
            .gap(px(2.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER));
        for (i, hit) in self.hits.iter().enumerate() {
            let is_sel = i == self.selected;
            let tab_label = crate::ui::display::display_text(&hit.tab_title, 40);
            let line_preview = crate::ui::display::display_text(&hit.line_text, 200);
            let mut row = div()
                .id(("search-all-hit", i))
                .vbox()
                .gap(px(2.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(R_CONTROL))
                .bg(hsla(if is_sel { p.selected } else { p.panel }))
                .text_color(hsla(if is_sel { p.selected_text } else { p.text }))
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(p.hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.activate_hit(i, window, cx);
                    }),
                );

            let mut meta = div()
                .hbox()
                .items_center()
                .gap(px(6.0))
                .text_size(px(T_CAPTION))
                .text_color(hsla(if is_sel { p.selected_text } else { p.text_dim }))
                .child(tab_label);
            if hit.pane_title != hit.tab_title && !hit.pane_title.is_empty() {
                meta = meta.child(format!(
                    "\u{00b7} {}",
                    crate::ui::display::display_text(&hit.pane_title, 32)
                ));
            }
            if hit.is_private {
                meta = meta.child(
                    div()
                        .px(px(4.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.text_dim))
                        .text_size(px(T_CAPTION))
                        .child("Private"),
                );
            }
            row = row
                .child(meta)
                .child(div().text_size(px(T_SMALL)).truncate().child(line_preview));
            list = list.child(row);
        }

        let body = div()
            .vbox()
            .gap(px(8.0))
            .min_h_0()
            .child(controls)
            .child(
                div()
                    .hbox()
                    .items_center()
                    .justify_between()
                    .child(private_row)
                    .child(status),
            )
            .child(
                scroll_container("search-all-results", &self.scroll, &p)
                    .h(px(340.0))
                    .child(list),
            );

        let footer = dialog_footer().child(Btn::primary("search-all-close", "Close", &p).on(
            cx.listener(|_, _e: &gpui::ClickEvent, _w, cx| {
                cx.emit(AppRequest::CloseDialog);
            }),
        ));

        crate::ui::modal::dialog_root(
            "search-all-dialog",
            &self.focus,
            cx.listener(Self::on_key_down),
        )
        .child(modal_frame(
            &p,
            window,
            "Search all tabs",
            640.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    struct Dims(usize, usize);
    impl Dimensions for Dims {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn make_target(tab: &str, text: &str, is_private: bool) -> SearchPaneTarget {
        let mut term = Term::new(
            Config {
                scrolling_history: 200,
                ..Config::default()
            },
            &Dims(60, 10),
            Listener::dummy_for_test(60, 10),
        );
        Processor::<StdSyncHandler>::new().advance(&mut term, text.as_bytes());
        SearchPaneTarget {
            pane_id: PaneId::alloc(),
            tab_title: tab.into(),
            pane_title: tab.into(),
            is_private,
            term: Arc::new(FairMutex::new(term)),
        }
    }

    #[test]
    fn excludes_private_tabs_by_default_and_includes_on_opt_in() {
        let pub_t = make_target("work", "deploy needle ok\r\n", false);
        let priv_t = make_target("secret", "private needle line\r\n", true);
        let targets = vec![pub_t.clone(), priv_t.clone()];

        let (hits, trunc) = scan_targets_sync(
            &targets,
            "needle",
            FindOptions::default(),
            false,
            PER_PANE_CAP,
            TOTAL_CAP,
        )
        .expect("scan");
        assert!(!trunc);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].pane_id, pub_t.pane_id);
        assert!(!hits[0].is_private);

        let (hits_all, trunc2) = scan_targets_sync(
            &targets,
            "needle",
            FindOptions::default(),
            true,
            PER_PANE_CAP,
            TOTAL_CAP,
        )
        .expect("scan with private");
        assert!(!trunc2);
        assert_eq!(hits_all.len(), 2);
        assert!(hits_all[1].is_private);
        assert_eq!(hits_all[1].pane_id, priv_t.pane_id);
    }

    #[test]
    fn enforces_per_pane_and_total_caps_and_whole_word_option() {
        let mut many = String::new();
        for i in 0..30 {
            many.push_str(&format!("foo row {i}\r\nfoobar row {i}\r\n"));
        }
        let t1 = make_target("tab1", &many, false);
        let t2 = make_target("tab2", &many, false);
        let targets = vec![t1, t2];

        // Whole word matches only "foo row ...", not "foobar row ...".
        let opts = FindOptions {
            case_sensitive: false,
            whole_word: true,
            regex: false,
        };
        let (hits, trunc) = scan_targets_sync(&targets, "foo", opts, false, 10, 15).expect("scan");
        assert!(trunc);
        assert_eq!(
            hits.len(),
            15,
            "capped by total_cap=15 (10 from t1 + 5 from t2)"
        );
        assert!(hits.iter().all(|h| !h.line_text.contains("foobar")));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn search_all_dialog_scans_and_activates_selected_hit(cx: &mut gpui::TestAppContext) {
        let t1 = make_target("alpha", "hello world\r\n", false);
        let t2 = make_target("beta", "secret world\r\n", true);
        let expected_pane = t1.pane_id;
        let targets = vec![t1, t2];
        let jumped: Rc<std::cell::RefCell<Option<SearchAllJump>>> = Default::default();
        let jumped_cb = jumped.clone();

        let spec = SearchAllSpec {
            initial_query: "world".into(),
            initial_opts: FindOptions::default(),
            collect_targets: Rc::new(move |_| targets.clone()),
            on_jump: Rc::new(move |j, _, _| {
                *jumped_cb.borrow_mut() = Some(j);
            }),
        };
        let (dialog, vcx) =
            cx.add_window_view(|window, cx| SearchAllTabsDialog::new(spec, window, cx));
        vcx.run_until_parked();

        vcx.update(|window, app| {
            let d = dialog.read(app);
            assert_eq!(d.hits.len(), 1, "private tab excluded by default");
            assert_eq!(d.hits[0].pane_id, expected_pane);
            assert_eq!(d.last_query, "world");

            // While a debounced edit is in flight (`scanning == true`), pressing Submit must NOT
            // fire a jump with a mismatched (new_query, old_hit) pair.
            dialog.update(app, |d, cx| {
                d.field.update(cx, |f, cx| f.set_text("changed-query", cx));
                d.schedule_debounced_scan(cx);
                assert!(d.scanning);
                d.activate_selected(window, cx);
            });
            assert!(
                jumped.borrow().is_none(),
                "Submit during debounced scan must not jump with mismatched query"
            );

            // Clearing scanning and restoring scan completion lets activation use stamped last_query.
            dialog.update(app, |d, cx| {
                d.debounce_task = None;
                d.scanning = false;
                d.activate_selected(window, cx);
            });
        });

        let j = jumped.borrow().clone().expect("jump callback fired");
        assert_eq!(j.pane_id, expected_pane);
        assert_eq!(
            j.query, "world",
            "jump must carry the query that produced the hits, not an unscanned field edit"
        );
    }
}
