//! Names the app has been asked to connect to since it started, kept in memory only.
//!
//! The diagnostic log is older than the saved bookmark list: a bookmark may have been renamed,
//! moved to another host or deleted since a line was logged, and a quick connect never was a
//! bookmark. The redactor therefore also learns every host, user name and title the app was
//! given to connect to (bookmark, quick connect and Private alike). The set lives in this
//! process only: it is never written to disk, never logged, and has no Debug output. It is
//! bounded, so a script that opens thousands of connections cannot grow it without limit.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

/// Entries kept per kind. Past this, the oldest name makes room for the new one: a name seen
/// late must still be redacted, one not seen for 512 newer names is the one to forget.
pub const MAX_ENTRIES: usize = 512;
/// Characters kept of one name.
pub const MAX_NAME_CHARS: usize = 255;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Seen {
    hosts: VecDeque<String>,
    users: VecDeque<String>,
    titles: VecDeque<String>,
}

// Never print the names.
impl std::fmt::Debug for Seen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Seen")
            .field("hosts", &self.hosts.len())
            .field("users", &self.users.len())
            .field("titles", &self.titles.len())
            .finish()
    }
}

fn add(set: &mut VecDeque<String>, name: &str) {
    let n: String = name.trim().chars().take(MAX_NAME_CHARS).collect();
    if n.is_empty() {
        return;
    }
    // A name seen again is the newest again (the set is small: a scan is cheap).
    if let Some(i) = set.iter().position(|x| *x == n) {
        set.remove(i);
    }
    if set.len() >= MAX_ENTRIES {
        set.pop_front();
    }
    set.push_back(n);
}

impl Seen {
    /// Remember one connection attempt's host, user name and tab title.
    pub fn note(&mut self, host: &str, user: &str, title: &str) {
        add(&mut self.hosts, host);
        add(&mut self.users, user);
        add(&mut self.titles, title);
    }

    pub fn hosts(&self) -> impl Iterator<Item = &String> {
        self.hosts.iter()
    }

    pub fn users(&self) -> impl Iterator<Item = &String> {
        self.users.iter()
    }

    pub fn titles(&self) -> impl Iterator<Item = &String> {
        self.titles.iter()
    }
}

fn global() -> &'static Mutex<Seen> {
    static SEEN: OnceLock<Mutex<Seen>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(Seen::default()))
}

/// Called wherever the app opens a connection (any protocol, Private or not).
pub fn note_connection(host: &str, user: &str, title: &str) {
    global()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .note(host, user, title);
}

/// A copy of everything seen so far.
pub fn snapshot() -> Seen {
    global().lock().unwrap_or_else(|e| e.into_inner()).clone()
}
