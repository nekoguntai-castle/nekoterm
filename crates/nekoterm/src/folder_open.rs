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
    /// Written; the generation of the settings reload asked for after the write landed: a read
    /// of that generation or later carries it.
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
    /// Writes that failed in a row (0: none failed): the changes wait and are sent again
    /// ([`FolderOpen::retry_delay`]), and at quit.
    failures: u8,
}

/// Writes that fail in a row before the user is told (the changes are still tried, slower).
pub const WRITE_TRIES: u8 = 3;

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

    /// The changes to write now, marked as in write `batch` (empty: nothing waits, or a write is
    /// in flight: one at a time, the changes made meanwhile wait for it to land).
    pub fn take_batch(&mut self, batch: u64) -> Vec<(String, bool)> {
        if self
            .ops
            .iter()
            .any(|o| matches!(o.state, OpState::Writing(_)))
        {
            return Vec::new();
        }
        self.ops
            .iter_mut()
            .filter(|o| o.state == OpState::Waiting)
            .map(|o| {
                o.state = OpState::Writing(batch);
                (o.key.clone(), o.open)
            })
            .collect()
    }

    /// At quit: every change not on disk yet, the ones in a write in flight included (the quit
    /// may end the app before that write commits), marked as in write `batch` (numbered after
    /// every other: the writer keeps an older write from landing over it). A change replaced by a
    /// later one of the same folder is not sent.
    pub fn take_for_quit(&mut self, batch: u64) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        for i in 0..self.ops.len() {
            if matches!(self.ops[i].state, OpState::Landed(_)) {
                continue;
            }
            let key = &self.ops[i].key;
            let replaced = self.ops[i + 1..]
                .iter()
                .any(|o| &o.key == key && !matches!(o.state, OpState::Landed(_)));
            self.ops[i].state = OpState::Writing(batch);
            if !replaced {
                out.push((self.ops[i].key.clone(), self.ops[i].open));
            }
        }
        out
    }

    /// Write `batch` landed (`ok`; `fresh_from`: the generation of the reload asked for after
    /// it), or failed: its changes then wait and are sent again, except one a later change of
    /// the same folder replaced (dropped: it is never sent over the newer one). A batch that is
    /// no longer in flight (an older one, after the quit's) changes nothing. Returns the writes
    /// failed in a row.
    pub fn landed(&mut self, batch: u64, ok: bool, fresh_from: u64) -> u8 {
        if !self.ops.iter().any(|o| o.state == OpState::Writing(batch)) {
            return self.failures;
        }
        self.failures = if ok {
            0
        } else {
            self.failures.saturating_add(1)
        };
        if ok {
            for o in &mut self.ops {
                if o.state == OpState::Writing(batch) {
                    o.state = OpState::Landed(fresh_from);
                }
            }
            return self.failures;
        }
        let mut i = 0;
        while i < self.ops.len() {
            if self.ops[i].state == OpState::Writing(batch) {
                let key = self.ops[i].key.clone();
                if self.ops[i + 1..]
                    .iter()
                    .any(|o| o.key == key && o.state == OpState::Waiting)
                {
                    self.ops.remove(i);
                    continue;
                }
                self.ops[i].state = OpState::Waiting;
            }
            i += 1;
        }
        self.failures
    }

    /// Changes wait to be written.
    pub fn waiting(&self) -> bool {
        self.ops.iter().any(|o| o.state == OpState::Waiting)
    }

    /// After a failed write: when to send the waiting changes again (2 s, then every 30 s once
    /// the user was told). None when no write failed or nothing waits.
    pub fn retry_delay(&self) -> Option<std::time::Duration> {
        let waiting = self.ops.iter().any(|o| o.state == OpState::Waiting);
        (self.failures > 0 && waiting).then(|| {
            std::time::Duration::from_secs(if self.failures < WRITE_TRIES { 2 } else { 30 })
        })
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
                .retain(|o| !matches!(o.state, OpState::Landed(at) if g >= at));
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
        a.landed(1, true, 2);
        let ops = b.take_batch(1);
        disk = apply_ops(disk, &ops);
        b.landed(1, true, 2);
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
        a.landed(7, true, 4);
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

    /// Review finding 4: the read the window asked for after its write landed (generation 5
    /// here) carries the write, so the change is no longer kept apart.
    #[test]
    fn the_read_asked_for_after_the_write_carries_it() {
        let mut a = FolderOpen::default();
        a.on_read(None, None);
        a.set("x", true);
        let _ = a.take_batch(1);
        a.landed(1, true, 5);
        a.on_read(list(&[]), Some(4));
        assert_eq!(a.pending(), 1, "older than the write: kept on top");
        a.on_read(list(&["x"]), Some(5));
        assert_eq!(a.pending(), 0);
        // Another window closes x later: followed.
        assert!(a.on_read(list(&[]), Some(6)));
        assert_eq!(a.shown(), set(&[]));
    }

    /// Review finding 7: a failed write is sent again by itself (2 s, then every 30 s after
    /// the user was told), not only with the next toggle.
    #[test]
    fn a_failed_write_is_tried_again() {
        let mut a = FolderOpen::default();
        a.on_read(None, None);
        a.set("x", true);
        assert_eq!(a.retry_delay(), None, "nothing failed");
        for n in 1..=WRITE_TRIES {
            let _ = a.take_batch(u64::from(n));
            assert_eq!(a.landed(u64::from(n), false, 0), n);
            let want = if n < WRITE_TRIES { 2 } else { 30 };
            assert_eq!(a.retry_delay(), Some(std::time::Duration::from_secs(want)));
        }
        assert_eq!(a.shown(), set(&["x"]), "still shown");
        let ops = a.take_batch(9);
        assert_eq!(ops, vec![("x".to_string(), true)]);
        assert_eq!(a.landed(9, true, 3), 0);
        assert_eq!(a.retry_delay(), None);
    }

    /// Second review, finding 4: one write at a time; a change made meanwhile waits, and a
    /// failed write's change that a later one of the same folder replaced is dropped, never
    /// sent again over it.
    #[test]
    fn one_write_at_a_time_and_a_replaced_change_is_never_resent() {
        let mut a = FolderOpen::default();
        a.on_read(None, None);
        a.set("x", true);
        assert_eq!(a.take_batch(1), vec![("x".to_string(), true)]);
        a.set("x", false);
        assert!(
            a.take_batch(2).is_empty(),
            "the first write is still in flight"
        );
        a.landed(1, false, 0);
        assert_eq!(a.take_batch(3), vec![("x".to_string(), false)]);
        a.landed(3, true, 4);
        assert!(a.take_batch(4).is_empty(), "nothing waits");
        assert_eq!(a.shown(), set(&[]));
    }

    /// A failed write keeps its changes; they go with the next save. A later change of the same
    /// folder replaces the one waiting, and a failed one it supersedes.
    #[test]
    fn failed_writes_wait_and_one_change_per_folder_waits() {
        let mut a = FolderOpen::default();
        a.set("x", true);
        a.set("x", false);
        a.set("y", true);
        assert_eq!(
            a.take_batch(1),
            vec![("x".to_string(), false), ("y".to_string(), true)]
        );
        a.set("x", true);
        a.landed(1, false, 9);
        assert_eq!(
            a.take_batch(2),
            vec![("y".to_string(), true), ("x".to_string(), true)]
        );
        assert_eq!(a.shown(), set(&["x", "y"]));
    }

    /// Second review, finding 5: at quit the changes in a write still in flight are written
    /// too (with the ones waiting, the latest per folder), and that older write landing after
    /// the quit's changes nothing.
    #[test]
    fn the_quit_writes_changes_in_flight_too() {
        let mut a = FolderOpen::default();
        a.on_read(None, None);
        a.set("x", true);
        a.set("z", true);
        assert_eq!(a.take_batch(1).len(), 2);
        a.set("y", true);
        a.set("z", false);
        assert_eq!(
            a.take_for_quit(2),
            vec![
                ("x".to_string(), true),
                ("y".to_string(), true),
                ("z".to_string(), false)
            ]
        );
        assert_eq!(a.landed(1, false, 0), 0, "batch 1 is no longer in flight");
        assert!(a.take_batch(3).is_empty(), "the quit's write is in flight");
        assert_eq!(a.shown(), set(&["x", "y"]));
    }
}
