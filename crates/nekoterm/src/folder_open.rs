//! Which bookmark folders are open (`ui.expanded_groups`): one app-wide value in the settings,
//! changed only by per-folder operations (finding J4 of the second implicit-state audit).
//!
//! Every terminal window has its own bookmark list, and each used to read the stored set once
//! and write its whole copy back: the last window to write undid what the others had opened or
//! closed. Now a window keeps the set as last read ([`FolderOpen::stored`]) and its own changes
//! that no read has carried yet ([`Op`]); what it shows is the read set with those changes on top.
//! A save writes only the changes, applied to the value the store holds at that moment
//! ([`apply_ops`], inside one settings update), so changes from other windows stay. Every settings
//! read replaces the read set, so the other windows follow.

use std::collections::{BTreeSet, HashSet};

/// Where one change of a window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpState {
    /// Not sent yet (or a write of it failed: sent again with the next save).
    Waiting,
    /// In the write numbered so.
    Writing(u64),
    /// Written; the settings generation current when the write landed. A read that started
    /// after it (a higher generation) carries it.
    Landed(u64),
}

/// One folder opened or closed in this window.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Op {
    key: String,
    open: bool,
    state: OpState,
}

/// One window's view of the open folders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderOpen {
    /// The set the settings held at the last read taken.
    stored: BTreeSet<String>,
    /// This window's changes that no read taken has carried yet, oldest first.
    ops: Vec<Op>,
}

/// The stored set after `ops` (each a folder and whether it is open), sorted as written.
pub fn apply_ops(stored: Vec<String>, ops: &[(String, bool)]) -> Vec<String> {
    let mut set: BTreeSet<String> = stored.into_iter().collect();
    for (key, open) in ops {
        if *open {
            set.insert(key.clone());
        } else {
            set.remove(key);
        }
    }
    set.into_iter().collect()
}

impl FolderOpen {
    /// The folders open in this window: the read set with this window's changes on top.
    pub fn shown(&self) -> HashSet<String> {
        let mut set: HashSet<String> = self.stored.iter().cloned().collect();
        for op in &self.ops {
            if op.open {
                set.insert(op.key.clone());
            } else {
                set.remove(&op.key);
            }
        }
        set
    }

    /// The user opened (`open`) or closed folder `key` here. A change of the same folder that
    /// was not sent yet is replaced (one change per folder waits).
    pub fn set(&mut self, key: &str, open: bool) {
        self.ops
            .retain(|o| !(o.key == key && o.state == OpState::Waiting));
        self.ops.push(Op {
            key: key.to_string(),
            open,
            state: OpState::Waiting,
        });
    }

    /// The changes to write now, marked as in write `batch` (empty: nothing waits).
    pub fn take_batch(&mut self, batch: u64) -> Vec<(String, bool)> {
        self.ops
            .iter_mut()
            .filter(|o| o.state == OpState::Waiting)
            .map(|o| {
                o.state = OpState::Writing(batch);
                (o.key.clone(), o.open)
            })
            .collect()
    }

    /// Write `batch` landed (`ok`) when the settings generation was `read_gen`, or failed: its
    /// changes then wait for the next save.
    pub fn landed(&mut self, batch: u64, ok: bool, read_gen: u64) {
        for o in &mut self.ops {
            if o.state == OpState::Writing(batch) {
                o.state = if ok {
                    OpState::Landed(read_gen)
                } else {
                    OpState::Waiting
                };
            }
        }
    }

    /// A settings read: `stored` is the set it holds (None: the key is absent, no folder open),
    /// `read_gen` the generation the read started at (None: the first read, which carries none
    /// of this window's changes). The read set is taken; this window's changes it carries are
    /// dropped (written ones whose write landed before the read started), the others stay on top.
    /// Returns whether what the window shows changed.
    pub fn on_read(&mut self, stored: Option<Vec<String>>, read_gen: Option<u64>) -> bool {
        let before = self.shown();
        self.stored = stored.unwrap_or_default().into_iter().collect();
        if let Some(g) = read_gen {
            self.ops
                .retain(|o| !matches!(o.state, OpState::Landed(at) if g > at));
        }
        self.shown() != before
    }

    /// Changes of this window not yet carried by a read (for tests and checks).
    #[cfg(test)]
    fn pending(&self) -> usize {
        self.ops.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn list(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    /// Two windows on one store: each writes its own change onto what the store holds, and
    /// each follows the other's change at its next read (no last writer wins).
    #[test]
    fn two_windows_toggling_different_folders_both_survive() {
        let mut disk: Vec<String> = Vec::new();
        let mut a = FolderOpen::default();
        let mut b = FolderOpen::default();
        a.on_read(None, None);
        b.on_read(None, None);
        a.set("x", true);
        b.set("y", true);
        // Both saves, one after the other, each applied to the value on disk.
        let ops = a.take_batch(1);
        disk = apply_ops(disk, &ops);
        a.landed(1, true, 1);
        let ops = b.take_batch(1);
        disk = apply_ops(disk, &ops);
        b.landed(1, true, 1);
        assert_eq!(disk, vec!["x", "y"]);
        // A read that started after both writes: both windows show both.
        assert!(a.on_read(Some(disk.clone()), Some(2)));
        assert!(b.on_read(Some(disk.clone()), Some(2)));
        assert_eq!(a.shown(), set(&["x", "y"]));
        assert_eq!(b.shown(), set(&["x", "y"]));
        assert_eq!((a.pending(), b.pending()), (0, 0));
        // B closes x: written as "x closed", A's y stays.
        b.set("x", false);
        let ops = b.take_batch(2);
        disk = apply_ops(disk, &ops);
        assert_eq!(disk, vec!["y"]);
    }

    /// A read that started before this window's write landed does not undo the change on
    /// screen; one that started after it carries it and the change is no longer kept apart.
    #[test]
    fn an_older_read_never_flips_a_folder_back() {
        let mut a = FolderOpen::default();
        a.on_read(list(&["x"]), None);
        a.set("x", false);
        assert_eq!(a.shown(), set(&[]));
        // The read in flight when the change was made (still holds x).
        assert!(!a.on_read(list(&["x"]), Some(1)));
        assert_eq!(a.shown(), set(&[]));
        let ops = a.take_batch(7);
        assert_eq!(ops, vec![("x".to_string(), false)]);
        assert!(!a.on_read(list(&["x"]), Some(2)), "write not landed yet");
        a.landed(7, true, 3);
        assert!(
            !a.on_read(list(&["x"]), Some(3)),
            "started before it landed"
        );
        assert_eq!(a.pending(), 1);
        assert!(!a.on_read(list(&[]), Some(4)));
        assert_eq!(a.pending(), 0);
        // Another window opens x again later: followed.
        assert!(a.on_read(list(&["x"]), Some(5)));
        assert_eq!(a.shown(), set(&["x"]));
    }

    /// A failed write keeps its changes; they go with the next save. A later change of the same
    /// folder replaces the one waiting, never one already in a write.
    #[test]
    fn failed_writes_wait_and_one_change_per_folder_waits() {
        let mut a = FolderOpen::default();
        a.set("x", true);
        a.set("x", false);
        assert_eq!(a.take_batch(1), vec![("x".to_string(), false)]);
        a.set("x", true);
        a.landed(1, false, 9);
        assert_eq!(
            a.take_batch(2),
            vec![("x".to_string(), false), ("x".to_string(), true)]
        );
        assert_eq!(
            apply_ops(Vec::new(), &[("x".into(), false), ("x".into(), true)]),
            vec!["x"]
        );
        assert_eq!(a.shown(), set(&["x"]));
    }
}
