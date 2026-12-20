//! UI guard tests: rules about the menus, buttons and palette that CI enforces, on the rows the
//! ways-in dump (`../ui_map.rs`) builds. Pure: no gpui, no window.
//!
//! The rules come from the owner's UI rules (scrub 2, decision D3):
//!
//! - `no-way-in` (R2): every action has a visible way in on the default main screen, not only the
//!   palette, a key or the toolbar editor's catalog. A control that does the same job (a `like`
//!   twin) counts. Settings pages, the opt-in top toolbar and the Welcome tab do not.
//! - `long-menu` (none; the "menus under 13 rows" rule): no menu built by a pure builder has more
//!   than [`MAX_MENU_ROWS`] rows.
//! - `label-two-actions` (R1): one label names one action. The check is on the visible places
//!   (buttons and menus), after the label is lower-cased and loses a trailing "..." and a key prefix.
//! - `action-two-names` (R1): one action has one name across its visible places; the palette title
//!   may be longer (the words of the shorter name must appear in it in order).
//! - `dialog-dots` (R1): a label that opens a window, prompt or picker that asks for more ends in
//!   "...". Most such labels already do (32 of 52 outside the palette), so that is the rule; it
//!   holds for the palette titles too.
//!
//! Every break that exists today is in `ui_guards_allow.txt` with a reason; a line there that no
//! longer matches a break fails the test, so the file shrinks as the findings are fixed.
//!
//! Not covered: the Settings page height budget (needs a layout probe, which needs gpui test
//! support; Linux only) and typed fields in Settings (the Settings dump has its own guard).

use std::collections::{BTreeMap, BTreeSet};

/// The longest a menu may be before it needs a submenu.
pub(super) const MAX_MENU_ROWS: usize = 12;

/// `vis` values that count as visible on the default main screen.
const VISIBLE: &[&str] = &["always", "menu", "state"];
/// `vis` values of controls a user sees on a page or in a menu (not the palette, key or catalog).
const SHOWN: &[&str] = &["always", "menu", "state", "optin", "settings", "welcome"];

/// The rules, as written in the allow-list file.
pub(super) const RULES: &[&str] = &[
    "no-way-in",
    "long-menu",
    "label-two-actions",
    "action-two-names",
    "dialog-dots",
];

/// One place an action or control is reached from.
#[derive(Clone, Debug)]
pub(super) struct Way {
    /// `Action` text, or `~name` for a control that is not an `Action`.
    pub action: String,
    /// For a `~name` row, the action it is the twin of.
    pub like: String,
    pub place: String,
    pub vis: String,
    pub label: String,
    /// `dialog` when choosing it opens something that asks for more.
    pub opens: String,
    /// For a control inside a dialog or panel: the action that opens it. Such a row is a way in
    /// only when that action has a way in itself. Empty on the main screen.
    pub via: String,
}

/// All rows plus the places that are menus built by a pure builder.
#[derive(Clone, Debug, Default)]
pub(super) struct Ways {
    pub rows: Vec<Way>,
    pub menus: Vec<String>,
    /// Actions that are pure keyboard moves (`discover::keyboard_only`): no button needed.
    pub keyboard_only: BTreeSet<String>,
}

/// A rule break: `item` is what the allow-list names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Break {
    pub rule: &'static str,
    pub item: String,
    pub message: String,
}

/// One line of the allow-list file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Allow {
    pub rule: String,
    pub item: String,
    pub reason: String,
}

const ALLOW_FILE: &str = "crates/nekoterm/src/ui_guards_allow.txt";

fn how_to_allow(rule: &str, item: &str) -> String {
    format!(
        "Fix it, or allow it with a line `{rule} | {item} | <reason>` in {ALLOW_FILE} \
         (reason: \"scrub 2 finding <ID>, fixed by stream 8\" or \"by design: <why>\")."
    )
}

/// Parse the allow-list: one `rule | item | reason` per line; `#` starts a comment line.
pub(super) fn parse_allow(text: &str) -> Result<Vec<Allow>, String> {
    let mut out: Vec<Allow> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(3, '|').map(str::trim).collect();
        let [rule, item, reason] = parts[..] else {
            return Err(format!(
                "{ALLOW_FILE} line {}: want `rule | item | reason`, got `{line}`",
                n + 1
            ));
        };
        if !RULES.contains(&rule) {
            return Err(format!(
                "{ALLOW_FILE} line {}: unknown rule `{rule}` (rules: {})",
                n + 1,
                RULES.join(", ")
            ));
        }
        if item.is_empty() || reason.is_empty() {
            return Err(format!(
                "{ALLOW_FILE} line {}: item and reason must not be empty",
                n + 1
            ));
        }
        if !(reason.starts_with("scrub 2 finding ") || reason.starts_with("by design: ")) {
            return Err(format!(
                "{ALLOW_FILE} line {}: the reason must start with \"scrub 2 finding \" (then the ID) or \"by design: \" (then why), got `{reason}`",
                n + 1
            ));
        }
        if out.iter().any(|a| a.rule == rule && a.item == item) {
            return Err(format!(
                "{ALLOW_FILE} line {}: `{rule} | {item}` is listed twice",
                n + 1
            ));
        }
        out.push(Allow {
            rule: rule.into(),
            item: item.into(),
            reason: reason.into(),
        });
    }
    Ok(out)
}

/// Lower case, no trailing "...", no key prefix ("R  Reconnect").
pub(super) fn norm(label: &str) -> String {
    let mut s = label.trim();
    let mut chars = s.chars();
    if let (Some(c), Some(' '), Some(' ')) = (chars.next(), chars.next(), chars.next())
        && c.is_ascii_uppercase()
    {
        s = s[3..].trim_start();
    }
    s.trim_end_matches("...")
        .trim_end_matches('\u{2026}')
        .trim()
        .to_lowercase()
}

/// A label that names something: not a note in parentheses and not a lone glyph.
fn is_name(label: &str) -> bool {
    !label.starts_with('(') && label.chars().filter(|c| c.is_alphabetic()).count() >= 2
}

fn is_real(action: &str) -> bool {
    !action.starts_with('~')
}

/// Who a row stands for: its action, or the action its twin belongs to.
fn identity(w: &Way) -> &str {
    if w.like.is_empty() {
        &w.action
    } else {
        &w.like
    }
}

/// R2: every listed action has a visible way in on the main screen. A row inside a dialog or
/// panel counts only when its parent action (`via`) has a way in (checked until nothing changes).
pub(super) fn no_way_in(ways: &Ways) -> Vec<Break> {
    let actions: BTreeSet<&str> = ways
        .rows
        .iter()
        .filter(|w| w.place == "palette" && is_real(&w.action))
        .map(|w| w.action.as_str())
        .collect();
    let mut reached: BTreeSet<&str> = BTreeSet::new();
    loop {
        let before = reached.len();
        for w in &ways.rows {
            if VISIBLE.contains(&w.vis.as_str())
                && (w.via.is_empty() || reached.contains(w.via.as_str()))
            {
                reached.insert(identity(w));
            }
        }
        if reached.len() == before {
            break;
        }
    }
    actions
        .into_iter()
        .filter(|a| !reached.contains(a) && !ways.keyboard_only.contains(*a))
        .map(|a| {
            let inside: Vec<String> = ways
                .rows
                .iter()
                .filter(|w| {
                    identity(w) == a && !w.via.is_empty() && VISIBLE.contains(&w.vis.as_str())
                })
                .map(|w| {
                    format!(
                        "`{}` in {} (inside `{}`, which has no way in itself)",
                        w.label, w.place, w.via
                    )
                })
                .collect();
            let note = if inside.is_empty() {
                String::new()
            } else {
                format!(" Its only controls are {}.", inside.join("; "))
            };
            Break {
                rule: "no-way-in",
                item: a.to_string(),
                message: format!(
                    "action `{a}` has no visible way in: it is only in the palette, a key, the \
                     toolbar editor, a Settings page, the Welcome tab or the opt-in top toolbar \
                     (rule R2).{note} Add a button or menu entry for it. {}",
                    how_to_allow("no-way-in", a)
                ),
            }
        })
        .collect()
}
/// No menu longer than [`MAX_MENU_ROWS`].
pub(super) fn long_menus(ways: &Ways) -> Vec<Break> {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for m in &ways.menus {
        count.entry(m).or_insert(0);
    }
    for w in &ways.rows {
        if let Some(n) = count.get_mut(w.place.as_str()) {
            *n += 1;
        }
    }
    count
        .into_iter()
        .filter(|(_, n)| *n > MAX_MENU_ROWS)
        .map(|(m, n)| Break {
            rule: "long-menu",
            item: m.to_string(),
            message: format!(
                "menu `{m}` has {n} rows (the most is {MAX_MENU_ROWS}). Move the rarely used \
                 rows into a submenu. {}",
                how_to_allow("long-menu", m)
            ),
        })
        .collect()
}

/// R1: one visible label names one thing.
pub(super) fn label_two_actions(ways: &Ways) -> Vec<Break> {
    let mut by_label: BTreeMap<String, BTreeSet<(&str, &str)>> = BTreeMap::new();
    for w in &ways.rows {
        if !SHOWN.contains(&w.vis.as_str()) || !is_name(&w.label) {
            continue;
        }
        by_label
            .entry(norm(&w.label))
            .or_default()
            .insert((identity(w), w.place.as_str()));
    }
    by_label
        .into_iter()
        .filter_map(|(label, set)| {
            let ids: BTreeSet<&str> = set.iter().map(|(a, _)| *a).collect();
            if ids.len() < 2 {
                return None;
            }
            let at: Vec<String> = set.iter().map(|(a, p)| format!("{a} in {p}")).collect();
            Some(Break {
                rule: "label-two-actions",
                message: format!(
                    "the label `{label}` names different things: {}. Rename one of them so a \
                     label means one thing (rule R1). {}",
                    at.join("; "),
                    how_to_allow("label-two-actions", &label)
                ),
                item: label,
            })
        })
        .collect()
}

/// R1: one action has one name in its visible places; the palette title may be longer.
pub(super) fn action_two_names(ways: &Ways) -> Vec<Break> {
    let mut out = Vec::new();
    let actions: BTreeSet<&str> = ways
        .rows
        .iter()
        .filter(|w| w.place == "palette" && is_real(&w.action))
        .map(|w| w.action.as_str())
        .collect();
    for a in actions {
        let shown: Vec<&Way> = ways
            .rows
            .iter()
            .filter(|w| {
                w.action == a
                    && w.place != "palette"
                    && SHOWN.contains(&w.vis.as_str())
                    && is_name(&w.label)
            })
            .collect();
        let names: BTreeSet<String> = shown.iter().map(|w| norm(&w.label)).collect();
        let palette = ways
            .rows
            .iter()
            .find(|w| w.action == a && w.place == "palette")
            .map(|w| norm(&w.label))
            .unwrap_or_default();
        let odd: Vec<&String> = names
            .iter()
            .filter(|n| !(words_in_order(n, &palette) || words_in_order(&palette, n)))
            .collect();
        if names.len() > 1 || !odd.is_empty() {
            let at: Vec<String> = shown
                .iter()
                .map(|w| format!("`{}` in {}", w.label, w.place))
                .collect();
            out.push(Break {
                rule: "action-two-names",
                item: a.to_string(),
                message: format!(
                    "action `{a}` is named differently in different places: palette `{palette}`; \
                     {}. Use one wording (the palette title may add words but keep the menu words in order \
                     in it) (rule R1). {}",
                    at.join("; "),
                    how_to_allow("action-two-names", a)
                ),
            });
        }
    }
    out
}

/// Whether every word of `short` appears in `long`, in the same order ("split right" is in
/// "split pane right"; "left half" is in "snap pane to left half").
fn words_in_order(short: &str, long: &str) -> bool {
    let mut rest = long.split_whitespace();
    short.split_whitespace().all(|w| rest.any(|l| l == w))
}
/// A label without the reason a disabled row adds after its name ("Save tab as layout... (not for
/// tmux windows)"): the dots belong to the name, before the reason.
pub(super) fn without_hint(label: &str) -> &str {
    let l = label.trim_end();
    match l
        .strip_suffix(')')
        .and_then(|r| r.rfind(" (").map(|i| &r[..i]))
    {
        Some(name) => name.trim_end(),
        None => l,
    }
}

/// R1: a label that opens a dialog ends in "...".
pub(super) fn dialog_dots(ways: &Ways) -> Vec<Break> {
    ways.rows
        .iter()
        .filter(|w| {
            w.opens == "dialog"
                && (SHOWN.contains(&w.vis.as_str()) || w.place == "palette")
                && is_name(&w.label)
                && !without_hint(&w.label).ends_with("...")
        })
        .map(|w| {
            let item = format!("{}@{}", w.action, w.place);
            Break {
                rule: "dialog-dots",
                message: format!(
                    "`{}` ({}) opens a window or prompt but its label does not end in \"...\". \
                     Add the dots. {}",
                    w.label,
                    item,
                    how_to_allow("dialog-dots", &item)
                ),
                item,
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// All guards.
pub(super) fn all_breaks(ways: &Ways) -> Vec<Break> {
    let mut v = no_way_in(ways);
    v.extend(long_menus(ways));
    v.extend(label_two_actions(ways));
    v.extend(action_two_names(ways));
    v.extend(dialog_dots(ways));
    v
}

/// Breaks the allow-list does not cover, and allow-list lines that no longer match a break.
pub(super) fn apply_allow(breaks: Vec<Break>, allow: &[Allow]) -> (Vec<Break>, Vec<String>) {
    let open: Vec<Break> = breaks
        .iter()
        .filter(|b| !allow.iter().any(|a| a.rule == b.rule && a.item == b.item))
        .cloned()
        .collect();
    let stale: Vec<String> = allow
        .iter()
        .filter(|a| !breaks.iter().any(|b| b.rule == a.rule && b.item == a.item))
        .map(|a| {
            format!(
                "{ALLOW_FILE}: `{} | {}` allows something that is no longer broken (good: the \
                 finding is fixed). Delete the line.",
                a.rule, a.item
            )
        })
        .collect();
    (open, stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(action: &str, place: &str, vis: &str, label: &str) -> Way {
        Way {
            action: action.into(),
            like: String::new(),
            place: place.into(),
            vis: vis.into(),
            label: label.into(),
            opens: String::new(),
            via: String::new(),
        }
    }

    fn ways(rows: Vec<Way>) -> Ways {
        Ways {
            rows,
            menus: vec!["tabmenu".into()],
            keyboard_only: BTreeSet::new(),
        }
    }

    #[test]
    fn the_reason_a_disabled_row_adds_does_not_hide_its_dots() {
        assert_eq!(
            without_hint("Save tab as layout... (not for tmux windows)"),
            "Save tab as layout..."
        );
        assert_eq!(
            without_hint("Save tab as layout..."),
            "Save tab as layout..."
        );
        assert_eq!(without_hint("Rename (x"), "Rename (x");
    }

    #[test]
    fn labels_are_normalised() {
        assert_eq!(norm("Save tab as layout..."), "save tab as layout");
        assert_eq!(norm("R  Reconnect"), "reconnect");
        assert_eq!(norm("  Split Right "), "split right");
        assert_eq!(norm("OK"), "ok");
        assert!(words_in_order("split right", "split pane right"));
        assert!(!words_in_order("split pane right", "split right"));
        assert!(!words_in_order("right split", "split pane right"));
    }

    #[test]
    fn a_palette_only_action_fails_the_way_in_guard_and_a_menu_entry_fixes_it() {
        let broken = ways(vec![
            w("next_tab", "palette", "palette", "Next tab"),
            w("next_tab", "key", "key", "Ctrl+Tab"),
            w("next_tab", "toolbar-catalog", "catalog", "Next tab"),
            w("show_about", "palette", "palette", "Show About"),
            w("show_about", "settings/updates", "settings", "Show About"),
        ]);
        let b = no_way_in(&broken);
        let items: Vec<&str> = b.iter().map(|b| b.item.as_str()).collect();
        assert_eq!(items, ["next_tab", "show_about"]);
        assert!(b[0].message.contains("`next_tab`") && b[0].message.contains("no-way-in |"));

        let mut fixed = broken;
        fixed
            .rows
            .push(w("next_tab", "tabmenu", "menu", "Next tab"));
        let mut twin = w("~about_button", "rail", "always", "About");
        twin.like = "show_about".into();
        fixed.rows.push(twin);
        assert!(
            no_way_in(&fixed).is_empty(),
            "a menu row or a twin is a way in"
        );
    }

    #[test]
    fn a_control_inside_a_dialog_counts_only_when_the_dialog_has_a_way_in() {
        let mut inside = w("lock_vault", "dialog/secrets", "always", "Lock now");
        inside.via = "secrets".into();
        let mut v = ways(vec![
            w("secrets", "palette", "palette", "Saved passwords"),
            w("lock_vault", "palette", "palette", "Lock the vault"),
            inside,
        ]);
        let b = no_way_in(&v);
        let items: Vec<&str> = b.iter().map(|b| b.item.as_str()).collect();
        assert_eq!(items, ["lock_vault", "secrets"]);
        let lock = &b[0].message;
        assert!(
            lock.contains(
                "`Lock now` in dialog/secrets (inside `secrets`, which has no way in itself)"
            ),
            "{lock}"
        );
        v.rows
            .push(w("secrets", "tabbar", "always", "Saved passwords"));
        assert!(
            no_way_in(&v).is_empty(),
            "the parent now has a way in, so the dialog's control counts"
        );
    }

    #[test]
    fn a_keyboard_only_action_needs_no_way_in() {
        let mut v = ways(vec![w("next_tab", "palette", "palette", "Next tab")]);
        assert_eq!(no_way_in(&v).len(), 1);
        v.keyboard_only.insert("next_tab".into());
        assert!(no_way_in(&v).is_empty());
    }
    #[test]
    fn a_menu_over_the_cap_fails_the_menu_guard() {
        let mut rows = Vec::new();
        for i in 0..=MAX_MENU_ROWS {
            rows.push(w(&format!("a{i}"), "tabmenu", "menu", &format!("Item {i}")));
        }
        let mut v = ways(rows);
        let b = long_menus(&v);
        assert_eq!(b.len(), 1);
        assert!(
            b[0].message.contains("`tabmenu` has 13 rows"),
            "{}",
            b[0].message
        );
        v.rows.pop();
        assert!(long_menus(&v).is_empty(), "exactly the cap is fine");
        // A place that is not a menu (a button row) is not counted.
        v.menus.clear();
        v.rows
            .extend((0..30).map(|i| w("x", "tabmenu", "menu", &format!("n{i}"))));
        assert!(long_menus(&v).is_empty());
    }

    #[test]
    fn one_label_for_two_actions_fails_and_two_places_of_one_action_do_not() {
        let broken = ways(vec![
            w(
                "import_ssh_config",
                "sidebar/sshconfig",
                "always",
                "Import...",
            ),
            w("import_bookmarks", "sidebar/empty", "always", "Import"),
        ]);
        let b = label_two_actions(&broken);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].item, "import");
        assert!(b[0].message.contains("import_bookmarks in sidebar/empty"));

        let fine = ways(vec![
            w("split_right", "termmenu", "menu", "Split right"),
            w("split_right", "toptoolbar", "optin", "Split right"),
            w("split_down", "termmenu", "menu", "Split down"),
            w("a", "p", "key", "Split down"),
        ]);
        assert!(label_two_actions(&fine).is_empty());
    }

    #[test]
    fn an_action_named_two_ways_fails_but_a_longer_palette_title_does_not() {
        let broken = ways(vec![
            w("save_layout", "palette", "palette", "Save tab as layout"),
            w("save_layout", "tabmenu", "menu", "Save tab as layout..."),
            w("save_layout", "sidebar/layouts", "always", "+ Save"),
        ]);
        let b = action_two_names(&broken);
        assert_eq!(b.len(), 1);
        assert!(
            b[0].message.contains("`+ Save` in sidebar/layouts"),
            "{}",
            b[0].message
        );

        let fine = ways(vec![
            w(
                "snap_left_half",
                "palette",
                "palette",
                "Snap pane to left half",
            ),
            w("snap_left_half", "paneheader/snapmenu", "menu", "Left half"),
        ]);
        assert!(action_two_names(&fine).is_empty());
        let unrelated = ways(vec![
            w(
                "toggle_zoom",
                "palette",
                "palette",
                "Zoom pane / show all panes",
            ),
            w("toggle_zoom", "paneheader", "always", "Maximise"),
        ]);
        assert_eq!(action_two_names(&unrelated).len(), 1);
    }

    #[test]
    fn a_dialog_label_without_dots_fails_and_with_dots_passes() {
        let mut bad = w("rename_tab", "tabmenu", "menu", "Rename tab");
        bad.opens = "dialog".into();
        let mut good = w("port_forwards", "termmenu", "menu", "Port forwards...");
        good.opens = "dialog".into();
        let mut pal = w("quick_connect", "palette", "palette", "Quick connect");
        pal.opens = "dialog".into();
        let mut key = w("quick_connect", "key", "key", "Ctrl+K");
        key.opens = "dialog".into();
        let b = dialog_dots(&ways(vec![bad, good, pal, key]));
        let items: Vec<&str> = b.iter().map(|b| b.item.as_str()).collect();
        assert_eq!(items, ["quick_connect@palette", "rename_tab@tabmenu"]);
        assert!(b[1].message.contains("`Rename tab`") && b[1].message.contains("\"...\""));
    }

    #[test]
    fn the_allow_list_parses_and_rejects_bad_lines() {
        let ok = parse_allow("# c\n\nno-way-in | quit | by design: keyboard only\n").unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].reason, "by design: keyboard only");
        for bad in [
            "no-way-in | quit",
            "no-way-in | quit |  ",
            "no-way-in | quit | because",
            "no-way-in | quit | by design:",
            "bogus | quit | why",
            "no-way-in | quit | a\nno-way-in | quit | b",
        ] {
            assert!(parse_allow(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_allow_list_covers_a_break_and_a_stale_line_fails() {
        let breaks = vec![Break {
            rule: "no-way-in",
            item: "quit".into(),
            message: String::new(),
        }];
        let allow =
            parse_allow("no-way-in | quit | by design: key\nlong-menu | gone | scrub 2 finding X")
                .unwrap();
        let (open, stale) = apply_allow(breaks.clone(), &allow);
        assert!(open.is_empty());
        assert_eq!(stale.len(), 1);
        assert!(stale[0].contains("long-menu | gone") && stale[0].contains("Delete the line"));
        let (open, _) = apply_allow(breaks, &[]);
        assert_eq!(open.len(), 1);
    }
}
