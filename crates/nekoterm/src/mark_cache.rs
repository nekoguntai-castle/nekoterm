//! What a tab's mark is worked out from changes rarely, but the tab strip asks for it at every
//! draw. This keeps the last answer for each pane together with what it was worked out from (its
//! key: generations of the settings, the profiles, the theme and the sidebar's tree, and the
//! pane's own layers); the same key gives the same answer without working it out again. It also
//! remembers the last environment read from the live tree, so a bookmark or folder that is deleted
//! while its tab is open keeps the mark it had instead of losing it.

use crate::sidebar::BookmarkEnv;
use std::collections::HashMap;
use std::hash::Hash;

/// The last answer per pane.
pub struct MarkCache<P, K, V> {
    entries: HashMap<P, (K, V)>,
    /// How many times an answer was worked out (what the tests watch).
    pub computed: u64,
}

impl<P, K, V> Default for MarkCache<P, K, V> {
    fn default() -> Self {
        MarkCache {
            entries: HashMap::new(),
            computed: 0,
        }
    }
}

impl<P: Hash + Eq + Copy, K, V: Clone> MarkCache<P, K, V> {
    /// The kept answer for `pane` when `same` says its key is still the current one. The caller
    /// compares by reference, so a hit builds nothing.
    pub fn lookup(&self, pane: P, same: impl Fn(&K) -> bool) -> Option<V> {
        let (k, v) = self.entries.get(&pane)?;
        same(k).then(|| v.clone())
    }

    /// Keep a freshly worked-out answer.
    pub fn fill(&mut self, pane: P, key: K, v: V) -> V {
        self.computed += 1;
        self.entries.insert(pane, (key, v.clone()));
        v
    }

    /// Forget the panes `keep` says are gone.
    pub fn retain(&mut self, mut keep: impl FnMut(&P) -> bool) {
        self.entries.retain(|p, _| keep(p));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}
impl<P: Hash + Eq + Copy, K: PartialEq, V: Clone> MarkCache<P, K, V> {
    /// The answer for `pane` under `key`: the kept one when the key is the same, else `work` runs
    /// and its answer is kept.
    #[cfg(test)]
    pub fn get_or_compute(&mut self, pane: P, key: K, work: impl FnOnce() -> V) -> V {
        if let Some(v) = self.lookup(pane, |k| *k == key) {
            return v;
        }
        let v = work();
        self.fill(pane, key, v)
    }
}

/// The environment a pane's mark is worked out from: what the live tree says now; when the
/// bookmark is not in the tree (deleted, or the tree is not loaded yet), what the tree said the
/// last time it was read; when it never was, what the tab opened with (`opened`).
pub fn env_for(
    live: Option<BookmarkEnv>,
    last_live: Option<&BookmarkEnv>,
    opened: BookmarkEnv,
) -> BookmarkEnv {
    live.or_else(|| last_live.cloned()).unwrap_or(opened)
}

/// The profiles list as the root keeps it: assigned together with the generation that the kept
/// tab marks are keyed on, so a profile edit (a label or a colour) cannot leave a stale mark.
pub fn assign_profiles<T>(slot: &mut T, generation: &mut u64, new: T) {
    *slot = new;
    *generation += 1;
}

/// The last live environment read for a pane, with the bookmark it was read for.
pub type LastEnvMap<P> = HashMap<P, (Option<String>, BookmarkEnv)>;

/// The remembered environment for `pane`, only while the pane still shows the bookmark it was
/// read for (a pane can be given another bookmark, for example on reconnect).
pub fn last_for<'a, P: Hash + Eq>(
    map: &'a LastEnvMap<P>,
    pane: &P,
    bookmark: Option<&str>,
) -> Option<&'a BookmarkEnv> {
    map.get(pane)
        .filter(|(b, _)| b.as_deref() == bookmark)
        .map(|(_, e)| e)
}

/// Remember a live environment read for `pane` showing `bookmark`.
pub fn remember_last<P: Hash + Eq>(
    map: &mut LastEnvMap<P>,
    pane: P,
    bookmark: Option<&str>,
    env: &BookmarkEnv,
) {
    map.insert(pane, (bookmark.map(str::to_string), env.clone()));
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_key_is_not_worked_out_again_and_a_new_one_is() {
        let mut c: MarkCache<u32, (u64, u64), String> = MarkCache::default();
        let mut runs = 0;
        let mut ask = |c: &mut MarkCache<u32, (u64, u64), String>, pane, key| {
            c.get_or_compute(pane, key, || {
                runs += 1;
                format!("v{runs}")
            })
        };
        assert_eq!(ask(&mut c, 1, (1, 1)), "v1");
        assert_eq!(ask(&mut c, 1, (1, 1)), "v1", "same key: kept");
        assert_eq!(ask(&mut c, 1, (2, 1)), "v2", "settings generation moved");
        assert_eq!(ask(&mut c, 1, (2, 2)), "v3", "tree generation moved");
        assert_eq!(
            ask(&mut c, 2, (2, 2)),
            "v4",
            "another pane has its own entry"
        );
        assert_eq!(ask(&mut c, 1, (2, 2)), "v3");
        assert_eq!(c.computed, 4);
    }

    #[test]
    fn panes_that_are_gone_are_forgotten() {
        let mut c: MarkCache<u32, u8, u8> = MarkCache::default();
        for p in 0..5 {
            c.get_or_compute(p, 0, || 0);
        }
        c.retain(|p| *p < 2);
        assert_eq!(c.len(), 2);
    }

    fn env(label: &str) -> BookmarkEnv {
        BookmarkEnv {
            label: Some(label.into()),
            ..BookmarkEnv::default()
        }
    }

    #[test]
    fn assigning_profiles_moves_the_generation() {
        let mut list = vec![1];
        let mut generation = 5;
        assign_profiles(&mut list, &mut generation, vec![2]);
        assert_eq!(list, [2]);
        assert_ne!(generation, 5, "a profile edit must invalidate kept marks");
        let g = generation;
        assign_profiles(&mut list, &mut generation, vec![3]);
        assert_ne!(generation, g);
    }

    #[test]
    fn a_remembered_environment_belongs_to_its_bookmark() {
        let mut m: LastEnvMap<u32> = HashMap::new();
        remember_last(&mut m, 1, Some("b1"), &env("production"));
        assert_eq!(
            last_for(&m, &1, Some("b1")).and_then(|e| e.label.as_deref()),
            Some("production")
        );
        assert!(last_for(&m, &1, Some("b2")).is_none(), "another bookmark");
        assert!(last_for(&m, &1, None).is_none(), "no bookmark any more");
        assert!(last_for(&m, &2, Some("b1")).is_none());
    }
    #[test]
    fn a_deleted_bookmark_keeps_the_mark_it_had() {
        let opened = env("development");
        let last = env("production");
        // In the tree: the tree decides.
        assert_eq!(
            env_for(Some(env("staging")), Some(&last), opened.clone())
                .label
                .as_deref(),
            Some("staging")
        );
        // Gone from the tree: the last thing read from it, not the (older) opening value.
        assert_eq!(
            env_for(None, Some(&last), opened.clone()).label.as_deref(),
            Some("production")
        );
        // Never read (the tree was not loaded yet): what the tab opened with.
        assert_eq!(
            env_for(None, None, opened).label.as_deref(),
            Some("development")
        );
    }
}
