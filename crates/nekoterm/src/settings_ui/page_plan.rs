//! How a Settings page is cut up: which sections of a page are folded, which rows are
//! "Advanced", and what a key row shows. Pure logic, no drawing: the pages in `settings_ui.rs`
//! ask this module, so what is folded can be tested without a window.
//!
//! Folds remember nothing: the open or closed state lives in the dialog only while it is open
//! and starts again when the page is left.

use super::sync_tag::{SyncTag, section_scope};
use crate::actions::{Action, Keymap};
use crate::app::SettingsSection;
use crate::discover::Group;

/// One fold of a Settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldId {
    /// An area of the Keybindings page.
    KeyGroup(Group),
    /// The quick commands at the end of the Keybindings page.
    KeyQuick,
    /// The "Advanced" fold at the end of a page.
    Advanced(SettingsSection),
}

/// The folds the user has opened or closed since the page was entered; a fold not listed is
/// in its default state.
#[derive(Clone, Debug, Default)]
pub struct Folds {
    set: Vec<(FoldId, bool)>,
}

impl Folds {
    pub fn is_open(&self, id: FoldId, default_open: bool) -> bool {
        self.set
            .iter()
            .find(|(f, _)| *f == id)
            .map_or(default_open, |(_, open)| *open)
    }

    pub fn set_open(&mut self, id: FoldId, open: bool) {
        match self.set.iter_mut().find(|(f, _)| *f == id) {
            Some(e) => e.1 = open,
            None => self.set.push((id, open)),
        }
    }

    pub fn toggle(&mut self, id: FoldId, default_open: bool) {
        let now = self.is_open(id, default_open);
        self.set_open(id, !now);
    }

    /// Forget everything: every fold is in its default state again.
    pub fn clear(&mut self) {
        self.set.clear();
    }

    /// Open the fold that holds the row `key`, if it is in one (a search hit on it).
    pub fn reveal_row(&mut self, key: &str) {
        if let Some(id) = fold_of_row(key) {
            self.set_open(id, true);
        }
    }
}

// ------------------------------------------------------------------------------ Advanced rows

/// A group of rows of a page that share a header (or, when `advanced`, the page's Advanced
/// fold). `keys` are registry keys (or the stored key of a row that has none). One table drives
/// the scope tag shown once in the header, which rows say their own scope, which rows are
/// folded, and what a search hit has to open.
pub struct SectionPlan {
    pub page: SettingsSection,
    /// Stable name used by the page code; not shown.
    pub id: &'static str,
    pub advanced: bool,
    pub keys: &'static [&'static str],
}

const fn sec(
    page: SettingsSection,
    id: &'static str,
    advanced: bool,
    keys: &'static [&'static str],
) -> SectionPlan {
    SectionPlan {
        page,
        id,
        advanced,
        keys,
    }
}

use SettingsSection as P;

pub const PLAN: &[SectionPlan] = &[
    sec(P::Appearance, "theme", false, &["theme_id"]),
    sec(
        P::Appearance,
        "font",
        false,
        &[
            "font_family",
            "font_size",
            "ui.font_ligatures",
            "ui.chrome_scale",
            "cursor_style",
            "cursor_blink",
        ],
    ),
    sec(
        P::Appearance,
        "accessibility",
        false,
        &[
            "ui.reduced_motion",
            "ui.high_contrast",
            "ui.always_show_focus_ring",
        ],
    ),
    sec(
        P::Background,
        "look",
        false,
        &["ui.window_opacity", "ui.bg_image"],
    ),
    // What shapes the picture and the see-through look once they are chosen: one click behind the
    // Style, opacity and picture rows that make the choice (B1-16).
    sec(
        P::Background,
        "advanced",
        true,
        &[
            "ui.window_tint",
            "ui.window_backdrop",
            "ui.chrome_opacity",
            "ui.bg_image_fit",
            "ui.bg_image_position",
            "ui.bg_image_dim",
            "ui.min_contrast",
            "ui.unfocused_pane_dim",
        ],
    ),
    sec(
        P::Terminal,
        "mouse",
        false,
        &[
            "scrollback_lines",
            "copy_on_select",
            "ui.paste_confirm",
            "ui.right_click",
            "ui.bell",
        ],
    ),
    sec(
        P::Terminal,
        "advanced",
        true,
        &[
            "ui.notifications",
            "ui.inband_transfers",
            "ui.terminal_graphics",
            "ui.triggers",
            "ui.osc52",
            "ui.ssh_resource_bar",
            "ui.tmux_cc_mode",
        ],
    ),
    sec(
        P::Shell,
        "integration",
        false,
        &["ui.sticky_prompt", "ui.shell_new_in_cwd"],
    ),
    sec(
        P::Shell,
        "local",
        false,
        &["default_shell", "default_shell_args"],
    ),
    sec(
        P::Window,
        "window",
        false,
        &[
            "ui.locale",
            "confirm_on_close",
            "ui.status_bar",
            "ui.toolbar",
        ],
    ),
    // Small looks of the tab bar and the side toolbar, set once (B1-16).
    sec(
        P::Window,
        "advanced",
        true,
        &[
            "ui.tab_bar_position",
            "ui.tab_numbers",
            "ui.tab_activity",
            "ui.custom_titlebar",
            "ui.rail_labels",
            "ui.status_bar_cwd",
            "ui.status_bar_git",
            "ui.status_bar_command_status",
            "ui.status_bar_clock",
            "ui.visor_enabled",
            "ui.visor_height_pct",
            "ui.minimize_to_tray",
        ],
    ),
    sec(P::Window, "startup", false, &["ui.startup_restore"]),
    sec(P::Connections, "connections", false, &["ui.auto_reconnect"]),
    sec(P::Connections, "history", false, &["history_enabled"]),
    sec(
        P::Connections,
        "safety",
        false,
        &["ui.prod_shield_firewall", "ui.prod_shield_sftp_lock"],
    ),
    sec(
        P::Connections,
        "advanced",
        true,
        &[
            "ui.ssh_connect_timeout_secs",
            "ui.ssh_keepalive_secs",
            "ssh.connection_sharing",
            "history_max_connections",
            "history_max_quick_connect",
            "ui.discovery_tailscale",
            "ui.discovery_local_vms",
            "ui.discovery_aws_ec2",
            "ui.discovery_aws_ssm",
            "ui.discovery_aws_profile",
            "ui.discovery_aws_region",
            "ui.discovery_gcp",
            "ui.discovery_gcp_project",
            "ui.discovery_gcp_zone",
            "ui.discovery_azure",
            "ui.discovery_azure_subscription",
            "ui.discovery_azure_resource_group",
            "ui.discovery_ansible",
            "ui.discovery_ansible_paths",
            "ui.discovery_proxmox",
            "ui.discovery_proxmox_url",
            "ui.discovery_netbox",
            "ui.discovery_netbox_url",
            "ui.prod_shield_custom_rules",
            "ui.prod_shield_broadcast_guard",
        ],
    ),
    sec(
        P::Secrets,
        "passwords",
        false,
        &["secret_backend", "auto_lock_minutes"],
    ),
    sec(P::Updates, "updates", false, &["check_updates"]),
    sec(
        P::Updates,
        "sync",
        false,
        &["ui.sync_path", "ui.sync_auto_check", "ui.sync_auto_sync"],
    ),
    sec(
        P::Updates,
        "advanced",
        true,
        &["reopen_tabs_after_update", "update_channel"],
    ),
    // Lists, not settings: they have no row of the registry, but a message can send the user to one.
    sec(
        P::Secrets,
        "advanced",
        true,
        &[
            "ui.trusted_x11_hosts",
            "ui.trusted_agent_hosts",
            "ui.rdp_cert_pins",
        ],
    ),
    sec(
        P::Ai,
        "ai",
        false,
        &[
            "ui.ai_provider",
            "ui.ai_endpoint",
            "ui.ai_model",
            "ui.ai_key_source",
            "ui.mcp_servers",
        ],
    ),
    sec(
        P::Ai,
        "advanced",
        true,
        &[
            "ui.mcp_bridge_mode",
            "ui.mcp_bridge_sftp_read",
            "ui.mcp_bridge_ops_meta",
            "ui.mcp_bridge_resources",
            "ui.mcp_bridge_block_prod_act",
            "ui.mcp_bridge_send_to_pane",
            "ui.mcp_bridge_sftp_write",
            "ui.mcp_bridge_disabled_tools",
        ],
    ),
];

/// The scope of the section `id` of `page`, said once in its header; `None` for a section the
/// plan does not list (its rows then say their own).
pub fn section_scope_of(page: SettingsSection, id: &str) -> Option<SyncTag> {
    PLAN.iter()
        .find(|s| s.page == page && s.id == id)
        .map(|s| section_scope(s.keys))
}

/// The scope of the section the row `key` is in: a row says its own tag only when it differs.
pub fn row_scope(key: &str) -> Option<SyncTag> {
    PLAN.iter()
        .find(|s| s.keys.contains(&key))
        .map(|s| section_scope(s.keys))
}

/// What the closed Advanced bar says it holds.
pub fn advanced_summary(section: SettingsSection, n: usize) -> String {
    match advanced_names(section) {
        Some(names) => format!("More: {names}"),
        None => format!("{n} rarely changed settings"),
    }
}

/// What a page's Advanced fold holds, in a few words, so a person knows whether to open it.
/// Every page that has the fold has an entry (a test checks it).
pub fn advanced_names(section: SettingsSection) -> Option<&'static str> {
    Some(match section {
        SettingsSection::Secrets => "X11 hosts, agent hosts, pinned certificates",
        SettingsSection::Terminal => {
            "notifications, file transfers, inline images, triggers, clipboard, tmux"
        }
        SettingsSection::Background => {
            "tint, behind the window, sidebar opacity, picture fit, contrast, pane dimming, background pack"
        }
        SettingsSection::Window => {
            "tab bar position, tab numbers, tab activity, title bar, toolbar names, status bar segments, visor, system tray"
        }
        SettingsSection::Connections => {
            "host discovery, timeouts, connection sharing, history size, more Prod Shield rules"
        }
        SettingsSection::Updates => "update channel, bring my tabs back",
        SettingsSection::Ai => {
            "live MCP bridge, pane input, SFTP read/write, live ops metadata, MCP resources"
        }
        _ => return None,
    })
}

/// A fold a search hit has to open besides the one of its own row: the Background pack sits in
/// the Background page's Advanced fold and has no row of its own, so a hit on the Picture row
/// (the pack's search words are in its text) opens that fold too.
pub fn extra_fold_for_hit(key: &str) -> Option<FoldId> {
    (key == "ui.bg_image").then_some(FoldId::Advanced(SettingsSection::Background))
}

/// The pages that end with an "Advanced" fold (tests only; the pages draw their own). Security has
/// one too, holding lists of trusted hosts.
#[cfg(test)]
pub fn has_advanced(section: SettingsSection) -> bool {
    section == SettingsSection::Secrets || PLAN.iter().any(|s| s.page == section && s.advanced)
}

/// The rows kept under "Advanced" on a page: the ones that are rarely changed. Every row stays
/// reachable: the fold opens when a search finds one of them.
#[cfg(test)]
pub fn advanced_keys(section: SettingsSection) -> &'static [&'static str] {
    PLAN.iter()
        .find(|s| s.page == section && s.advanced)
        .map_or(&[], |s| s.keys)
}

#[cfg(test)]
pub fn is_advanced(section: SettingsSection, key: &str) -> bool {
    advanced_keys(section).contains(&key)
}

/// The fold a row is in, `None` for a row that is always shown.
pub fn fold_of_row(key: &str) -> Option<FoldId> {
    PLAN.iter()
        .find(|s| s.advanced && s.keys.contains(&key))
        .map(|s| FoldId::Advanced(s.page))
}
// ------------------------------------------------------------------------------- when it applies

/// Which settings do not reach what is already open, and what to say about it on their row.
/// `(key, text)`: a changed default shell does not change open tabs, and the SSH connection
/// defaults are read when a connection starts.
pub const APPLIES_LATER: &[(&str, &str)] = &[
    ("default_shell", "New tabs only"),
    ("default_shell_args", "New tabs only"),
    ("ui.ssh_connect_timeout_secs", "New connections only"),
    ("ui.ssh_keepalive_secs", "New connections only"),
    ("ssh.connection_sharing", "New connections only"),
];

/// The one-line note for a row whose change does not reach open tabs or connections.
pub fn applies_note(key: &str) -> Option<&'static str> {
    APPLIES_LATER
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, text)| *text)
}
// --------------------------------------------------------------------------------- keybindings

/// One fold of the Keybindings page: an area, the number of rows it shows, and whether it is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeySection {
    pub id: FoldId,
    pub title: &'static str,
    pub count: usize,
    pub open: bool,
}

/// The folds of the Keybindings page, in order: the areas (`groups`: area and row count, empty
/// ones left out), then the quick commands (`quick`: their row count). The first one is open
/// and the others closed until the user opens them; while the filter has text every section
/// that has a match is open, since a closed one would hide what was asked for.
pub fn key_sections(
    groups: &[(Group, usize)],
    quick: usize,
    filtering: bool,
    folds: &Folds,
) -> Vec<KeySection> {
    let mut out: Vec<KeySection> = groups
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(g, n)| KeySection {
            id: FoldId::KeyGroup(*g),
            title: g.title(),
            count: *n,
            open: false,
        })
        .collect();
    if quick > 0 {
        out.push(KeySection {
            id: FoldId::KeyQuick,
            title: "Quick command keys",
            count: quick,
            open: false,
        });
    }
    for (i, s) in out.iter_mut().enumerate() {
        s.open = filtering || folds.is_open(s.id, i == 0);
    }
    out
}

/// What the key column of a Keybindings row shows: the chord, and for a chord the action does
/// not have of its own, whose it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownKey {
    pub chord: Option<String>,
    /// "via Close pane": the chord belongs to another action that does this one's work.
    pub via: Option<&'static str>,
}

/// The chord to show for `a`. Close tab has none of its own by design: Ctrl+Shift+W is Close
/// pane, and in a tab with one pane that closes the tab (the pane menu shows the same key
/// under "Close tab"). The page shows that chord with its owner named, not "unbound", so it
/// agrees with the menu and a user looking for the key to close a tab finds it. A chord of its
/// own, when the user gave one, wins.
pub fn shown_key(keymap: &Keymap, a: &Action) -> ShownKey {
    if let Some(chord) = keymap.label(a) {
        return ShownKey {
            chord: Some(chord),
            via: None,
        };
    }
    if *a == Action::CloseTab
        && let Some(chord) = keymap.label(&Action::ClosePane)
    {
        return ShownKey {
            chord: Some(chord),
            via: Some("via Close pane"),
        };
    }
    ShownKey {
        chord: None,
        via: None,
    }
}

/// The text a filter on the Keybindings page matches for the key of `a`, as shown.
pub fn key_search_text(keymap: &Keymap, a: &Action) -> String {
    shown_key(keymap, a).chord.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn default_map() -> Keymap {
        Keymap::from_overrides(&BTreeMap::new())
    }

    fn groups() -> Vec<(Group, usize)> {
        vec![
            (Group::Tabs, 13),
            (Group::Panes, 9),
            (Group::Terminal, 7),
            (Group::Application, 4),
        ]
    }

    #[test]
    fn keybinding_areas_are_folded_except_the_first_with_a_count_each() {
        let s = key_sections(&groups(), 0, false, &Folds::default());
        assert_eq!(s.len(), 4);
        assert_eq!(
            s.iter().map(|s| (s.title, s.count)).collect::<Vec<_>>(),
            [
                ("Tabs", 13),
                ("Panes", 9),
                ("Terminal", 7),
                ("Application", 4)
            ]
        );
        assert_eq!(
            s.iter().map(|s| s.open).collect::<Vec<_>>(),
            [true, false, false, false]
        );
    }

    #[test]
    fn an_empty_area_has_no_fold_and_the_next_one_is_the_first() {
        let g = [(Group::Tabs, 0), (Group::Panes, 3)];
        let s = key_sections(&g, 0, false, &Folds::default());
        assert_eq!(s.len(), 1);
        assert!(s[0].open, "the first shown section is the open one");
    }

    #[test]
    fn quick_commands_come_last_and_closed() {
        let s = key_sections(&groups(), 5, false, &Folds::default());
        let last = s.last().unwrap();
        assert_eq!(
            (last.id, last.count, last.open),
            (FoldId::KeyQuick, 5, false)
        );
        assert!(
            key_sections(&groups(), 0, false, &Folds::default())
                .iter()
                .all(|s| s.id != FoldId::KeyQuick)
        );
    }

    #[test]
    fn the_user_can_open_and_close_any_fold_including_the_first() {
        let mut f = Folds::default();
        f.toggle(FoldId::KeyGroup(Group::Panes), false);
        f.toggle(FoldId::KeyGroup(Group::Tabs), true);
        let s = key_sections(&groups(), 0, false, &f);
        assert_eq!(
            s.iter().map(|s| s.open).collect::<Vec<_>>(),
            [false, true, false, false]
        );
        f.clear();
        let s = key_sections(&groups(), 0, false, &f);
        assert_eq!(
            s.iter().map(|s| s.open).collect::<Vec<_>>(),
            [true, false, false, false],
            "a cleared page starts again"
        );
    }

    #[test]
    fn typing_in_the_filter_opens_every_section_that_matches() {
        let mut f = Folds::default();
        f.set_open(FoldId::KeyGroup(Group::Tabs), false);
        let s = key_sections(&groups()[1..], 2, true, &f);
        assert!(s.iter().all(|s| s.open), "{s:?}");
        // Without a filter the same call keeps them closed again.
        let s = key_sections(&groups()[1..], 2, false, &f);
        assert!(s[0].open && s[1..].iter().all(|s| !s.open));
    }

    #[test]
    fn close_tab_shows_the_chord_of_close_pane_instead_of_unbound() {
        let km = default_map();
        assert_eq!(km.label(&Action::CloseTab), None, "by design");
        let shown = shown_key(&km, &Action::CloseTab);
        assert_eq!(shown.chord, km.label(&Action::ClosePane));
        assert_eq!(shown.chord.as_deref(), Some("Ctrl+Shift+W"));
        assert_eq!(shown.via, Some("via Close pane"));
        // Close pane itself shows its own key, with nothing said about whose it is.
        let own = shown_key(&km, &Action::ClosePane);
        assert_eq!(
            (own.chord.as_deref(), own.via),
            (Some("Ctrl+Shift+W"), None)
        );
    }

    #[test]
    fn a_chord_of_its_own_wins_and_nothing_is_invented_when_close_pane_is_unbound() {
        let mut o = BTreeMap::new();
        o.insert("close_tab".to_string(), "ctrl-alt-w".to_string());
        let km = Keymap::from_overrides(&o);
        let shown = shown_key(&km, &Action::CloseTab);
        assert_eq!(
            (shown.chord.as_deref(), shown.via),
            (Some("Ctrl+Alt+W"), None)
        );

        let mut o = BTreeMap::new();
        o.insert("close_pane".to_string(), String::new());
        let km = Keymap::from_overrides(&o);
        let shown = shown_key(&km, &Action::CloseTab);
        assert_eq!((shown.chord, shown.via), (None, None), "unbound is unbound");
        // An action with no key and no stand-in stays unbound.
        let rename = shown_key(&default_map(), &Action::RenameTab);
        assert_eq!((rename.chord, rename.via), (None, None));
    }

    #[test]
    fn the_filter_finds_close_tab_by_the_key_the_page_shows() {
        let km = default_map();
        assert!(key_search_text(&km, &Action::CloseTab).contains("Ctrl+Shift+W"));
        assert_eq!(key_search_text(&km, &Action::RenameTab), "");
    }

    #[test]
    fn a_planned_row_belongs_to_the_page_it_is_planned_on() {
        for s in PLAN {
            for key in s.keys {
                if let Some(info) = nekoterm_store::settings_registry::find(key)
                    && let Some(page) = info.page
                {
                    assert_eq!(super::super::search::section_of(page), s.page, "{key}");
                }
            }
        }
    }

    #[test]
    fn every_settings_row_of_a_planned_page_is_in_exactly_one_section() {
        let planned: Vec<SettingsSection> = PLAN.iter().map(|s| s.page).collect();
        for info in nekoterm_store::settings_registry::all() {
            let Some(page) = info.page else { continue };
            let sec = super::super::search::section_of(page);
            if !planned.contains(&sec) {
                continue;
            }
            let n = PLAN.iter().filter(|s| s.keys.contains(&info.key)).count();
            assert_eq!(n, 1, "{} (page {:?}) is in {n} sections", info.key, sec);
        }
    }

    #[test]
    fn section_ids_are_unique_on_a_page() {
        for (i, a) in PLAN.iter().enumerate() {
            for b in &PLAN[i + 1..] {
                assert!(!(a.page == b.page && a.id == b.id), "{:?} {}", a.page, a.id);
            }
        }
    }

    #[test]
    fn a_row_says_its_scope_only_when_it_differs_from_its_section() {
        use super::super::sync_tag::{row_tag_shown, sync_tag};
        // Theme: one row, the header says it, the row says nothing (no stray tag).
        let s = row_scope("theme_id");
        assert_eq!(s, Some(SyncTag::Synced));
        assert!(!row_tag_shown(sync_tag("theme_id"), s));
        // Font page: size is Synced like most, ligatures are not and say so.
        let s = row_scope("font_size");
        assert!(!row_tag_shown(sync_tag("font_size"), s));
        assert!(row_tag_shown(
            sync_tag("ui.font_ligatures"),
            row_scope("ui.font_ligatures")
        ));
        // Across every planned section, a row's tag is shown iff it is the odd one out.
        for p in PLAN {
            let scope = section_scope(p.keys);
            for k in p.keys {
                assert_eq!(
                    row_tag_shown(sync_tag(k), row_scope(k)),
                    sync_tag(k) != scope,
                    "{k}"
                );
            }
        }
        // A row no section lists says its own.
        assert_eq!(row_scope("no.such.row"), None);
        assert!(row_tag_shown(
            sync_tag("no.such.row"),
            row_scope("no.such.row")
        ));
        assert_eq!(
            section_scope_of(SettingsSection::Window, "startup"),
            Some(SyncTag::ThisComputerOnly)
        );
        assert_eq!(section_scope_of(SettingsSection::Terminal, "nope"), None);
    }
    #[test]
    fn no_row_is_advanced_twice_and_the_long_pages_have_the_fold() {
        let mut seen = std::collections::HashSet::new();
        for s in PLAN.iter().filter(|s| s.advanced) {
            for k in s.keys {
                assert!(seen.insert(*k), "{k} is listed twice");
            }
        }
        for s in [
            SettingsSection::Terminal,
            SettingsSection::Connections,
            SettingsSection::Secrets,
            SettingsSection::Updates,
            SettingsSection::Window,
            SettingsSection::Background,
            SettingsSection::Ai,
        ] {
            assert!(has_advanced(s), "{s:?}");
        }
        assert!(!has_advanced(SettingsSection::Keybindings));
        assert!(!has_advanced(SettingsSection::Shell));
    }

    #[test]
    fn rarely_changed_rows_are_advanced_and_everyday_ones_are_not() {
        let t = SettingsSection::Terminal;
        for k in [
            "ui.osc52",
            "ui.tmux_cc_mode",
            "ui.inband_transfers",
            "ui.notifications",
        ] {
            assert!(is_advanced(t, k), "{k}");
        }
        for k in [
            "scrollback_lines",
            "copy_on_select",
            "ui.right_click",
            "ui.bell",
        ] {
            assert!(!is_advanced(t, k), "{k}");
        }
        // The Prod Shield switches stay in view next to the labels; the rules fold away.
        let c = SettingsSection::Connections;
        assert!(!is_advanced(c, "ui.prod_shield_firewall"));
        assert!(!is_advanced(c, "ui.prod_shield_sftp_lock"));
        assert!(is_advanced(c, "ui.prod_shield_custom_rules"));
        // A row is advanced on its own page only.
        assert!(!is_advanced(SettingsSection::Window, "ui.osc52"));
    }

    #[test]
    fn every_advanced_fold_says_what_is_inside() {
        for (s, _) in crate::settings_ui::SECTIONS {
            if has_advanced(*s) {
                let t = advanced_summary(*s, 3);
                assert!(t.starts_with("More: "), "{s:?}: {t}");
            }
        }
        // A page that names nothing falls back to a count.
        assert_eq!(
            advanced_summary(SettingsSection::Appearance, 3),
            "3 rarely changed settings"
        );
    }

    #[test]
    fn a_picture_hit_opens_the_fold_that_holds_the_background_pack() {
        assert_eq!(
            extra_fold_for_hit("ui.bg_image"),
            Some(FoldId::Advanced(SettingsSection::Background))
        );
        assert_eq!(extra_fold_for_hit("ui.window_tint"), None);
        // The dimming row has a registry row of its own: its fold opens by `reveal_row`.
        assert_eq!(
            fold_of_row(crate::ui::tiles::UNFOCUSED_DIM_KEY),
            Some(FoldId::Advanced(SettingsSection::Background))
        );
    }

    #[test]
    fn what_the_long_pages_fold_leaves_the_main_choice_in_view() {
        // Window: the language, closing, status bar, toolbar and start-up stay; the small looks fold.
        let w = SettingsSection::Window;
        for k in [
            "ui.locale",
            "confirm_on_close",
            "ui.status_bar",
            "ui.toolbar",
            "ui.startup_restore",
        ] {
            assert!(!is_advanced(w, k), "{k}");
        }
        for k in [
            "ui.tab_bar_position",
            "ui.tab_numbers",
            "ui.tab_activity",
            "ui.custom_titlebar",
            "ui.rail_labels",
        ] {
            assert!(is_advanced(w, k), "{k}");
        }
        // Background: the opacity and the picture stay; how the picture sits folds.
        let b = SettingsSection::Background;
        for k in ["ui.window_opacity", "ui.bg_image"] {
            assert!(!is_advanced(b, k), "{k}");
        }
        for k in [
            "ui.window_tint",
            "ui.bg_image_fit",
            "ui.bg_image_position",
            "ui.bg_image_dim",
            "ui.min_contrast",
        ] {
            assert!(is_advanced(b, k), "{k}");
        }
        // Connections: host discovery (opt-in sources) folds; reconnect, history and the
        // Production switches stay.
        let c = SettingsSection::Connections;
        assert!(is_advanced(c, "ui.discovery_tailscale"));
        assert!(!is_advanced(c, "ui.auto_reconnect"));
        assert!(!is_advanced(c, "history_enabled"));
    }

    #[test]
    fn a_search_hit_on_an_advanced_row_opens_its_fold() {
        let mut f = Folds::default();
        let id = FoldId::Advanced(SettingsSection::Terminal);
        assert!(!f.is_open(id, false));
        f.reveal_row("scrollback_lines");
        assert!(!f.is_open(id, false), "an everyday row opens nothing");
        f.reveal_row("ui.osc52");
        assert!(f.is_open(id, false));
        assert_eq!(
            fold_of_row("update_channel"),
            Some(FoldId::Advanced(SettingsSection::Updates))
        );
        f.clear();
        assert!(!f.is_open(id, false), "folds remember nothing");
    }

    #[test]
    fn the_trusted_host_lists_are_in_the_security_fold_and_a_message_can_open_it() {
        for k in [
            "ui.trusted_x11_hosts",
            "ui.trusted_agent_hosts",
            "ui.rdp_cert_pins",
        ] {
            assert_eq!(
                fold_of_row(k),
                Some(FoldId::Advanced(SettingsSection::Secrets)),
                "{k}"
            );
        }
        assert_eq!(crate::rdp_pins::SETTING_KEY, "ui.rdp_cert_pins");
        let mut f = Folds::default();
        f.reveal_row(crate::rdp_pins::SETTING_KEY);
        assert!(f.is_open(FoldId::Advanced(SettingsSection::Secrets), false));
        assert!(advanced_summary(SettingsSection::Secrets, 3).starts_with("More: X11 hosts"));
        assert!(advanced_summary(SettingsSection::Terminal, 6).starts_with("More: notifications"));
    }

    #[test]
    fn rows_that_do_not_reach_open_tabs_say_so() {
        assert_eq!(applies_note("default_shell"), Some("New tabs only"));
        assert_eq!(applies_note("default_shell_args"), Some("New tabs only"));
        assert_eq!(
            applies_note("ui.ssh_keepalive_secs"),
            Some("New connections only")
        );
        // Live settings say nothing.
        assert_eq!(applies_note("font_size"), None);
        assert_eq!(applies_note("scrollback_lines"), None);
        // Every row that has a note is a row of a section of its page.
        for (key, text) in APPLIES_LATER {
            assert!(PLAN.iter().any(|s| s.keys.contains(key)), "{key}");
            assert!(!text.is_empty() && text.len() < 30, "{key}");
        }
    }
}
