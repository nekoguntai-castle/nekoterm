//! Saving an editor's changes onto what is stored now.
//!
//! An editor (a bookmark, the toolbar) holds a copy of the thing taken when it opened. By the time
//! Save is pressed the stored thing may have moved on: a bookmark dragged to another folder, a
//! sync that changed its title, another window that edited the toolbar. Writing the copy back
//! whole throws those changes away. These functions are the three-way merge instead: they take
//!
//! * `opened`: the stored value when the editor opened,
//! * `seen`: what the editor would have saved had the user touched nothing (the untouched form
//!   run through the same conversion as a save, so a normalisation the form always applies is not
//!   mistaken for an edit),
//! * `mine`: what the form holds now,
//! * `stored`: the stored value now,
//!
//! and give back `stored` with only the user's edits laid over it. A field the user did not touch
//! is `stored`'s, whatever it is. A field the user changed and nobody else did is `mine`. A field
//! changed on both sides to different values is a conflict: it is listed, and the caller either
//! asks (`Pick::Ask`, which leaves the stored value in the result) or applies the user's choice.
//!
//! Pure functions over values: no store, no window.

use nekoterm_store::model::Bookmark;
use nekoterm_store::toolbar::{ToolbarConfig, ToolbarItem, ToolbarItemKind};
use serde_json::{Map, Value};

/// What to do with a field changed on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Leave the stored value and report the conflict; the caller asks the user.
    Ask,
    /// The user's edit wins.
    Mine,
    /// The stored value wins.
    Stored,
}

/// A merged value and the fields that were changed on both sides (human labels, each once).
#[derive(Debug, Clone, PartialEq)]
pub struct Merge<T> {
    pub value: T,
    pub conflicts: Vec<String>,
}

fn note(conflicts: &mut Vec<String>, label: String) {
    if !conflicts.contains(&label) {
        conflicts.push(label);
    }
}

/// One value: untouched takes the stored one, a change nobody else made takes the edit, anything
/// else is a conflict settled by `pick`.
fn scalar<T: Clone + PartialEq>(
    label: &str,
    (opened, mine, stored): (&T, &T, &T),
    pick: Pick,
    conflicts: &mut Vec<String>,
) -> T {
    if mine == opened {
        return stored.clone();
    }
    if stored == opened || stored == mine {
        return mine.clone();
    }
    note(conflicts, label.to_string());
    match pick {
        Pick::Mine => mine.clone(),
        Pick::Ask | Pick::Stored => stored.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// Bookmarks
// ---------------------------------------------------------------------------------------------

/// The tags of the present values agree (or none is present): objects with different tags are
/// different things (an SSH session and a local one, a SOCKS proxy and an HTTP one), not two
/// versions of one. The session is tagged `type`, a proxy or a hop `kind`.
fn tags_agree(vals: &[Option<&Map<String, Value>>]) -> bool {
    ["type", "kind"].iter().all(|tag| {
        let mut seen: Option<&Value> = None;
        for m in vals.iter().flatten() {
            if let Some(t) = m.get(*tag) {
                match seen {
                    None => seen = Some(t),
                    Some(s) if s != t => return false,
                    _ => {}
                }
            }
        }
        true
    })
}

fn merge_value(
    path: &str,
    (opened, seen, mine, stored): (
        Option<&Value>,
        Option<&Value>,
        Option<&Value>,
        Option<&Value>,
    ),
    pick: Pick,
    conflicts: &mut Vec<String>,
) -> Option<Value> {
    if mine == seen {
        return stored.cloned();
    }
    if stored == opened || stored == mine {
        return mine.cloned();
    }
    if let (Some(Value::Object(m)), Some(Value::Object(s))) = (mine, stored) {
        let o = opened.and_then(Value::as_object);
        let n = seen.and_then(Value::as_object);
        if tags_agree(&[Some(m), Some(s), o, n]) {
            let mut keys: Vec<&String> = m.keys().chain(s.keys()).collect();
            if let Some(o) = o {
                keys.extend(o.keys());
            }
            if let Some(n) = n {
                keys.extend(n.keys());
            }
            keys.sort();
            keys.dedup();
            let mut out = Map::new();
            for k in keys {
                let child = format!("{path}.{k}");
                if let Some(v) = merge_value(
                    &child,
                    (
                        o.and_then(|o| o.get(k)),
                        n.and_then(|n| n.get(k)),
                        m.get(k),
                        s.get(k),
                    ),
                    pick,
                    conflicts,
                ) {
                    out.insert(k.clone(), v);
                }
            }
            return Some(Value::Object(out));
        }
    }
    note(conflicts, field_label(path));
    match pick {
        Pick::Mine => mine.cloned(),
        Pick::Ask | Pick::Stored => stored.cloned(),
    }
}

/// What a user calls a bookmark field, from its path in the stored form (`session.host`).
fn field_label(path: &str) -> String {
    let p = path.strip_prefix('.').unwrap_or(path);
    let known = match p {
        "title" => "Name",
        "group_id" => "Folder",
        "color" => "Colour",
        "tags" => "Tags",
        "description" => "Description",
        "profile_id" => "Profile",
        "log" => "Session logging",
        "session" => "Connection",
        "session.host" => "Host",
        "session.port" => "Port",
        "session.username" => "User name",
        "session.auth_order" => "Sign-in methods",
        "session.key_path" => "Key file",
        "session.jump_chain" => "Jump hosts",
        "session.proxy" => "Proxy",
        "session.env" => "Environment",
        "session.term" => "Terminal type",
        "session.start_directory" => "Start directory",
        "session.startup_input" => "Startup input",
        "session.forwards" => "Port forwards",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    if let Some(k) = p.strip_prefix("overrides.") {
        return match k {
            "theme_id" => "Theme".to_string(),
            "font_family" => "Font".to_string(),
            "font_size" => "Font size".to_string(),
            _ => format!("Setting {k}"),
        };
    }
    let last = p.rsplit('.').next().unwrap_or(p);
    let mut s = last.replace('_', " ");
    if let Some(c) = s.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    s
}

/// Lay the user's edits to a bookmark over the stored bookmark. See the module notes for the four
/// inputs. `Err` only when a bookmark cannot be turned to or from its stored form.
pub fn merge_bookmark(
    opened: &Bookmark,
    seen: &Bookmark,
    mine: &Bookmark,
    stored: &Bookmark,
    pick: Pick,
) -> Result<Merge<Bookmark>, String> {
    let v = |b: &Bookmark| serde_json::to_value(b).map_err(|e| e.to_string());
    let (o, n, m, s) = (v(opened)?, v(seen)?, v(mine)?, v(stored)?);
    let mut conflicts = Vec::new();
    let merged = merge_value(
        "",
        (Some(&o), Some(&n), Some(&m), Some(&s)),
        pick,
        &mut conflicts,
    )
    .ok_or_else(|| "the merged bookmark is empty".to_string())?;
    let value: Bookmark = serde_json::from_value(merged).map_err(|e| e.to_string())?;
    Ok(Merge { value, conflicts })
}

// ---------------------------------------------------------------------------------------------
// Toolbar
// ---------------------------------------------------------------------------------------------

fn item_name(i: &ToolbarItem) -> String {
    let named = match &i.kind {
        ToolbarItemKind::Button { label, .. } => label.clone(),
        ToolbarItemKind::Menu { label, .. } => Some(label.clone()),
        _ => None,
    };
    match named.filter(|l| !l.trim().is_empty()) {
        Some(l) => format!("Item \"{l}\""),
        None => format!("Item {}", i.id),
    }
}

fn find<'a>(items: &'a [ToolbarItem], id: &str) -> Option<&'a ToolbarItem> {
    items.iter().find(|i| i.id == id)
}

fn ids_in<'a>(items: &'a [ToolbarItem], keep: &[&str]) -> Vec<&'a str> {
    items
        .iter()
        .map(|i| i.id.as_str())
        .filter(|id| keep.contains(id))
        .collect()
}

/// Lay the user's edits to the toolbar over the stored toolbar. Items are matched by id: one the
/// user removed goes, one they changed is replaced, one they added is inserted after the item
/// that precedes it in their list, and a reorder is applied to the items both sides still have.
/// Items added, removed or changed elsewhere stay. A menu is one item (its children go with it).
pub fn merge_toolbar(
    opened: &ToolbarConfig,
    mine: &ToolbarConfig,
    stored: &ToolbarConfig,
    pick: Pick,
) -> Merge<ToolbarConfig> {
    let mut conflicts = Vec::new();
    let position = scalar(
        "Toolbar position",
        (&opened.position, &mine.position, &stored.position),
        pick,
        &mut conflicts,
    );
    let label_mode = scalar(
        "Label mode",
        (&opened.label_mode, &mine.label_mode, &stored.label_mode),
        pick,
        &mut conflicts,
    );
    let mut items: Vec<ToolbarItem> = stored.items.clone();

    // Removed and changed items.
    for o in &opened.items {
        let theirs_now = find(&stored.items, &o.id);
        match find(&mine.items, &o.id) {
            None => {
                // The user removed it.
                if let Some(s) = theirs_now
                    && s != o
                {
                    note(
                        &mut conflicts,
                        format!("{} (removed here, changed elsewhere)", item_name(s)),
                    );
                    if pick == Pick::Mine {
                        items.retain(|i| i.id != o.id);
                    }
                } else {
                    items.retain(|i| i.id != o.id);
                }
            }
            Some(m) if m != o => match theirs_now {
                None => {
                    // Changed here, removed elsewhere.
                    note(
                        &mut conflicts,
                        format!("{} (changed here, removed elsewhere)", item_name(m)),
                    );
                    if pick == Pick::Mine {
                        items.push(m.clone());
                    }
                }
                Some(s) if s == o => {
                    if let Some(slot) = items.iter_mut().find(|i| i.id == o.id) {
                        *slot = m.clone();
                    }
                }
                Some(s) if s == m => {}
                Some(s) => {
                    note(&mut conflicts, item_name(s));
                    if pick == Pick::Mine
                        && let Some(slot) = items.iter_mut().find(|i| i.id == o.id)
                    {
                        *slot = m.clone();
                    }
                }
            },
            Some(_) => {}
        }
    }

    // A reorder: only among the items all three lists still have.
    let common: Vec<&str> = opened
        .items
        .iter()
        .map(|i| i.id.as_str())
        .filter(|id| find(&mine.items, id).is_some() && find(&stored.items, id).is_some())
        .collect();
    let opened_order = ids_in(&opened.items, &common);
    let mine_order = ids_in(&mine.items, &common);
    let stored_order = ids_in(&stored.items, &common);
    if mine_order != opened_order {
        let apply = if stored_order == opened_order || stored_order == mine_order {
            stored_order != mine_order
        } else {
            note(&mut conflicts, "Item order".to_string());
            pick == Pick::Mine
        };
        if apply {
            // The slots the common items fill now, refilled in the user's order.
            let slots: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, i)| common.contains(&i.id.as_str()))
                .map(|(n, _)| n)
                .collect();
            let by_id: Vec<ToolbarItem> = mine_order
                .iter()
                .filter_map(|id| find(&items, id).cloned())
                .collect();
            for (slot, it) in slots.into_iter().zip(by_id) {
                items[slot] = it;
            }
        }
    }

    // Added items, in the user's order, each after what precedes it in their list.
    for (n, m) in mine.items.iter().enumerate() {
        if find(&opened.items, &m.id).is_some() {
            continue;
        }
        if let Some(existing) = items.iter().position(|i| i.id == m.id) {
            if items[existing] != *m {
                note(&mut conflicts, item_name(&items[existing]));
                if pick == Pick::Mine {
                    items[existing] = m.clone();
                }
            }
            continue;
        }
        let at = mine.items[..n]
            .iter()
            .rev()
            .find_map(|p| items.iter().position(|i| i.id == p.id))
            .map_or(0, |p| p + 1);
        items.insert(at, m.clone());
    }

    Merge {
        value: ToolbarConfig {
            version: stored.version.max(mine.version),
            position,
            label_mode,
            items,
        },
        conflicts,
    }
}

// ---------------------------------------------------------------------------------------------
// Secrets and destinations
// ---------------------------------------------------------------------------------------------

/// Would a secret the user typed or removed in the form end up bound to somewhere other than
/// where the form pointed? `mine` is the bookmark the form describes, `merged` what would be
/// saved, `touched` the secrets the user writes or removes. A secret is bound to the destination
/// (host, port, user, jump chain, proxy) it was typed for; when the merge took one of those from
/// the stored bookmark (sync or another window changed it meanwhile) a password typed for the old
/// place would be saved for the new one.
pub fn secrets_bound_elsewhere(
    mine: &Bookmark,
    merged: &Bookmark,
    touched: &[nekoterm_store::SecretKey],
) -> bool {
    // Both directions: a key the form has (host changed) and a key only the stored side has (a
    // proxy added elsewhere, whose password the user removes without ever having seen it).
    let moved = nekoterm_store::secrets::unbound_secret_keys(mine, merged);
    let appeared = nekoterm_store::secrets::unbound_secret_keys(merged, mine);
    touched
        .iter()
        .any(|k| moved.contains(k) || appeared.contains(k))
}

// ---------------------------------------------------------------------------------------------
// One at a time
// ---------------------------------------------------------------------------------------------

/// Jobs that must run one after another, in the order they were asked: two parallel writers
/// could finish in either order and leave the older value stored.
#[derive(Debug)]
pub struct Serial<T> {
    running: bool,
    waiting: std::collections::VecDeque<T>,
}

impl<T> Default for Serial<T> {
    fn default() -> Self {
        Serial {
            running: false,
            waiting: std::collections::VecDeque::new(),
        }
    }
}

impl<T> Serial<T> {
    /// Ask for `job`. Returns it when it may start now; otherwise it waits its turn.
    pub fn push(&mut self, job: T) -> Option<T> {
        if self.running {
            self.waiting.push_back(job);
            None
        } else {
            self.running = true;
            Some(job)
        }
    }

    /// The running job is done. Returns the next one to start, if any.
    pub fn finish(&mut self) -> Option<T> {
        let next = self.waiting.pop_front();
        self.running = next.is_some();
        next
    }

    /// Nothing waits behind the running job: its result is the latest word.
    pub fn is_latest(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Drop the jobs that have not started and match `drop`.
    pub fn forget_waiting(&mut self, drop: impl Fn(&T) -> bool) {
        self.waiting.retain(|j| !drop(j));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::{Session, SshSession};
    use nekoterm_store::toolbar::{ToolbarLabelMode, ToolbarPosition};

    fn bm() -> Bookmark {
        let mut b = Bookmark::new(
            "web",
            Session::Ssh(SshSession {
                host: "web.example".into(),
                ..SshSession::default()
            }),
        );
        b.id = "b1".into();
        b.group_id = Some("g-old".into());
        b.sort_order = 3;
        b
    }

    fn ssh(b: &mut Bookmark) -> &mut SshSession {
        match &mut b.session {
            Session::Ssh(s) => s,
            _ => panic!("ssh"),
        }
    }

    fn merged(
        opened: &Bookmark,
        mine: &Bookmark,
        stored: &Bookmark,
        pick: Pick,
    ) -> Merge<Bookmark> {
        merge_bookmark(opened, opened, mine, stored, pick).unwrap()
    }

    #[test]
    fn bookmark_round_trips_through_the_stored_form() {
        let b = bm();
        let v = serde_json::to_value(&b).unwrap();
        assert_eq!(serde_json::from_value::<Bookmark>(v).unwrap(), b);
    }

    #[test]
    fn group_moved_underneath_survives_a_save_of_another_field() {
        let opened = bm();
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let mut stored = opened.clone();
        stored.group_id = Some("g-new".into());
        stored.sort_order = 9;
        let m = merged(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(m.value.title, "web (edited)");
        assert_eq!(m.value.group_id.as_deref(), Some("g-new"));
        assert_eq!(m.value.sort_order, 9);
    }

    #[test]
    fn a_field_only_sync_changed_is_not_overwritten() {
        let opened = bm();
        let mut mine = opened.clone();
        ssh(&mut mine).port = 2200;
        let mut stored = opened.clone();
        stored.title = "web (renamed by sync)".into();
        stored.tags = vec!["prod".into()];
        ssh(&mut stored).host = "web2.example".into();
        let m = merged(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(m.value.title, "web (renamed by sync)");
        assert_eq!(m.value.tags, vec!["prod".to_string()]);
        let Session::Ssh(s) = &m.value.session else {
            panic!("ssh")
        };
        assert_eq!((s.host.as_str(), s.port), ("web2.example", 2200));
    }

    #[test]
    fn the_same_change_on_both_sides_is_no_conflict() {
        let opened = bm();
        let mut mine = opened.clone();
        mine.title = "same".into();
        let mut stored = opened.clone();
        stored.title = "same".into();
        let m = merged(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(m.value.title, "same");
    }

    #[test]
    fn a_field_changed_on_both_sides_asks_and_keeps_the_stored_one_meanwhile() {
        let opened = bm();
        let mut mine = opened.clone();
        mine.title = "mine".into();
        let mut stored = opened.clone();
        stored.title = "theirs".into();
        stored.group_id = Some("g-new".into());
        let m = merged(&opened, &mine, &stored, Pick::Ask);
        assert_eq!(m.conflicts, vec!["Name".to_string()]);
        assert_eq!(m.value.title, "theirs");
        assert_eq!(m.value.group_id.as_deref(), Some("g-new"));
    }

    #[test]
    fn a_conflict_is_settled_by_the_choice_and_the_rest_still_merges() {
        let opened = bm();
        let mut mine = opened.clone();
        mine.title = "mine".into();
        ssh(&mut mine).host = "mine.example".into();
        let mut stored = opened.clone();
        stored.title = "theirs".into();
        stored.group_id = Some("g-new".into());
        let keep = merged(&opened, &mine, &stored, Pick::Mine);
        assert_eq!(keep.value.title, "mine");
        assert_eq!(keep.value.group_id.as_deref(), Some("g-new"));
        let take = merged(&opened, &mine, &stored, Pick::Stored);
        assert_eq!(take.value.title, "theirs");
        // The user's other, unconflicted edit stays whichever way the conflict goes.
        let Session::Ssh(s) = &take.value.session else {
            panic!("ssh")
        };
        assert_eq!(s.host, "mine.example");
    }

    #[test]
    fn a_form_normalisation_is_not_an_edit() {
        // The form always trims the title: `seen` has it trimmed, the stored one is untrimmed
        // and was renamed meanwhile. Untouched, so the stored title stands with no conflict.
        let mut opened = bm();
        opened.title = " web ".into();
        let mut seen = opened.clone();
        seen.title = "web".into();
        let mine = seen.clone();
        let mut stored = opened.clone();
        stored.title = "renamed".into();
        let m = merge_bookmark(&opened, &seen, &mine, &stored, Pick::Ask).unwrap();
        assert!(m.conflicts.is_empty());
        assert_eq!(m.value.title, "renamed");
    }

    #[test]
    fn a_changed_session_type_is_one_value_not_a_mix_of_two_sessions() {
        use nekoterm_store::model::LocalSession;
        let opened = bm();
        let mut mine = opened.clone();
        mine.session = Session::Local(LocalSession::default());
        let mut stored = opened.clone();
        ssh(&mut stored).host = "web2.example".into();
        let ask = merged(&opened, &mine, &stored, Pick::Ask);
        assert_eq!(ask.conflicts, vec!["Connection".to_string()]);
        assert!(
            matches!(ask.value.session, Session::Ssh(_)),
            "stored one meanwhile"
        );
        let keep = merged(&opened, &mine, &stored, Pick::Mine);
        assert!(matches!(keep.value.session, Session::Local(_)));
        let take = merged(&opened, &mine, &stored, Pick::Stored);
        let Session::Ssh(s) = &take.value.session else {
            panic!("ssh")
        };
        assert_eq!(s.host, "web2.example");
    }

    #[test]
    fn a_secret_stays_with_the_destination_the_form_showed() {
        use nekoterm_store::SecretKey;
        let mine = bm();
        let pw = [SecretKey::password(&mine.id)];
        // The stored bookmark moved to another host meanwhile and the merge kept that.
        let mut other_host = mine.clone();
        ssh(&mut other_host).host = "web2.example".into();
        assert!(secrets_bound_elsewhere(&mine, &other_host, &pw));
        let mut other_user = mine.clone();
        ssh(&mut other_user).username = "root".into();
        assert!(secrets_bound_elsewhere(&mine, &other_user, &pw));
        // A rename or a folder move leaves the destination alone.
        let mut renamed = mine.clone();
        renamed.title = "x".into();
        renamed.group_id = Some("g".into());
        assert!(!secrets_bound_elsewhere(&mine, &renamed, &pw));
        // Nothing typed or removed: nothing to bind.
        assert!(!secrets_bound_elsewhere(&mine, &other_host, &[]));
    }

    #[test]
    fn serial_runs_one_job_at_a_time_in_order() {
        let mut s: Serial<u32> = Serial::default();
        assert_eq!(s.push(1), Some(1));
        assert_eq!(s.push(2), None);
        assert_eq!(s.push(3), None);
        assert!(
            !s.is_latest(),
            "1 is not the latest word while 2 and 3 wait"
        );
        assert_eq!(s.finish(), Some(2));
        assert!(!s.is_latest());
        assert_eq!(s.finish(), Some(3));
        assert!(s.is_latest(), "3 is the last: its result may be shown");
        assert_eq!(s.finish(), None);
        // Idle again: the next one starts at once.
        assert_eq!(s.push(4), Some(4));
    }

    #[test]
    fn serial_can_forget_jobs_that_have_not_started() {
        let mut s: Serial<(u32, bool)> = Serial::default();
        assert!(s.push((1, true)).is_some());
        s.push((2, true));
        s.push((3, false));
        s.forget_waiting(|j| j.1);
        assert_eq!(s.finish(), Some((3, false)));
    }
    #[test]
    fn overrides_merge_key_by_key() {
        let mut opened = bm();
        opened.set_override("font_size", Some(13.into()));
        let mut mine = opened.clone();
        mine.set_override("theme_id", Some("dark".into()));
        let mut stored = opened.clone();
        stored.set_override("font_size", Some(15.into()));
        let m = merged(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(m.value.overrides.get("theme_id"), Some(&"dark".into()));
        assert_eq!(m.value.overrides.get("font_size"), Some(&15.into()));
    }

    fn btn(id: &str, label: &str) -> ToolbarItem {
        ToolbarItem {
            id: id.into(),
            kind: ToolbarItemKind::Button {
                action: "new_tab".into(),
                icon: None,
                label: Some(label.into()),
                tooltip: None,
            },
        }
    }

    fn cfg(ids: &[(&str, &str)]) -> ToolbarConfig {
        ToolbarConfig {
            position: ToolbarPosition::Top,
            label_mode: ToolbarLabelMode::IconsAndLabels,
            items: ids.iter().map(|(i, l)| btn(i, l)).collect(),
            ..ToolbarConfig::default()
        }
    }

    fn names(c: &ToolbarConfig) -> Vec<&str> {
        c.items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn toolbar_edit_keeps_items_added_elsewhere() {
        let opened = cfg(&[("a", "A"), ("b", "B")]);
        let mut mine = opened.clone();
        mine.label_mode = ToolbarLabelMode::Icons;
        let stored = cfg(&[("a", "A"), ("b", "B"), ("x", "X")]);
        let m = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(names(&m.value), ["a", "b", "x"]);
        assert_eq!(m.value.label_mode, ToolbarLabelMode::Icons);
    }

    #[test]
    fn toolbar_untouched_setting_is_not_reverted() {
        let opened = cfg(&[("a", "A")]);
        let mine = cfg(&[("a", "A"), ("n", "N")]);
        let mut stored = opened.clone();
        stored.label_mode = ToolbarLabelMode::Labels;
        let m = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(m.value.label_mode, ToolbarLabelMode::Labels);
        assert_eq!(names(&m.value), ["a", "n"]);
    }

    #[test]
    fn toolbar_added_item_goes_after_its_neighbour() {
        let opened = cfg(&[("a", "A"), ("b", "B")]);
        let mine = cfg(&[("a", "A"), ("n", "N"), ("b", "B")]);
        let stored = cfg(&[("x", "X"), ("a", "A"), ("b", "B")]);
        let m = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert_eq!(names(&m.value), ["x", "a", "n", "b"]);
    }

    #[test]
    fn toolbar_removed_item_stays_removed_but_others_added_elsewhere_stay() {
        let opened = cfg(&[("a", "A"), ("b", "B")]);
        let mine = cfg(&[("a", "A")]);
        let stored = cfg(&[("a", "A"), ("b", "B"), ("x", "X")]);
        let m = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        assert_eq!(names(&m.value), ["a", "x"]);
    }

    #[test]
    fn toolbar_item_changed_on_both_sides_asks() {
        let opened = cfg(&[("a", "A"), ("b", "B")]);
        let mine = cfg(&[("a", "A mine"), ("b", "B")]);
        let stored = cfg(&[("a", "A theirs"), ("b", "B")]);
        let ask = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert_eq!(ask.conflicts, vec!["Item \"A theirs\"".to_string()]);
        assert_eq!(ask.value.items[0], btn("a", "A theirs"));
        let mine_wins = merge_toolbar(&opened, &mine, &stored, Pick::Mine);
        assert_eq!(mine_wins.value.items[0], btn("a", "A mine"));
    }

    #[test]
    fn toolbar_removed_here_but_changed_elsewhere_asks() {
        let opened = cfg(&[("a", "A"), ("b", "B")]);
        let mine = cfg(&[("a", "A")]);
        let stored = cfg(&[("a", "A"), ("b", "B2")]);
        let ask = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert_eq!(ask.conflicts.len(), 1);
        assert_eq!(names(&ask.value), ["a", "b"]);
        assert_eq!(
            names(&merge_toolbar(&opened, &mine, &stored, Pick::Mine).value),
            ["a"]
        );
    }

    #[test]
    fn toolbar_reorder_is_applied_to_what_both_have() {
        let opened = cfg(&[("a", "A"), ("b", "B"), ("c", "C")]);
        let mine = cfg(&[("c", "C"), ("a", "A"), ("b", "B")]);
        let stored = cfg(&[("a", "A"), ("x", "X"), ("b", "B"), ("c", "C")]);
        let m = merge_toolbar(&opened, &mine, &stored, Pick::Ask);
        assert!(m.conflicts.is_empty());
        let order = names(&m.value);
        let pos = |id: &str| order.iter().position(|i| *i == id).unwrap();
        assert!(pos("c") < pos("a") && pos("a") < pos("b"));
        assert!(order.contains(&"x"));
    }

    #[test]
    fn toolbar_reorder_on_both_sides_asks() {
        let opened = cfg(&[("a", "A"), ("b", "B")]);
        let mine = cfg(&[("b", "B"), ("a", "A")]);
        let stored = cfg(&[("a", "A"), ("b", "B"), ("c", "C")]);
        // Stored kept the order: the reorder applies.
        assert_eq!(
            names(&merge_toolbar(&opened, &mine, &stored, Pick::Ask).value),
            ["b", "a", "c"]
        );
        let opened3 = cfg(&[("a", "A"), ("b", "B"), ("c", "C")]);
        let mine3 = cfg(&[("b", "B"), ("a", "A"), ("c", "C")]);
        let stored3 = cfg(&[("c", "C"), ("b", "B"), ("a", "A")]);
        let ask = merge_toolbar(&opened3, &mine3, &stored3, Pick::Ask);
        assert_eq!(ask.conflicts, vec!["Item order".to_string()]);
        assert_eq!(names(&ask.value), ["c", "b", "a"]);
    }

    #[test]
    fn toolbar_position_changed_on_both_sides_asks() {
        let mut opened = cfg(&[("a", "A")]);
        opened.position = ToolbarPosition::Top;
        let mut mine = opened.clone();
        mine.position = ToolbarPosition::Hidden;
        let stored = opened.clone();
        // Only one side changed: no conflict.
        assert!(
            merge_toolbar(&opened, &mine, &stored, Pick::Ask)
                .conflicts
                .is_empty()
        );
        let mut opened_h = opened.clone();
        opened_h.position = ToolbarPosition::Hidden;
        let mut mine_t = opened_h.clone();
        mine_t.position = ToolbarPosition::Top;
        // Both moved from Hidden to different values is impossible with two positions, so the
        // label mode stands in for a scalar changed on both sides.
        let mut mine_l = opened.clone();
        mine_l.label_mode = ToolbarLabelMode::Icons;
        let mut stored_l = opened.clone();
        stored_l.label_mode = ToolbarLabelMode::Labels;
        let m = merge_toolbar(&opened, &mine_l, &stored_l, Pick::Ask);
        assert_eq!(m.conflicts, vec!["Label mode".to_string()]);
        assert_eq!(m.value.label_mode, ToolbarLabelMode::Labels);
        assert_eq!(
            merge_toolbar(&opened, &mine_l, &stored_l, Pick::Mine)
                .value
                .label_mode,
            ToolbarLabelMode::Icons
        );
    }
}
