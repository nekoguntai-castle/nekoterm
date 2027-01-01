//! The pure parts of the Files pane: how a server's names are shown, sorting, the listing with its
//! generation counter, selection, type-to-find, number and time formatting. No UI types, no I/O.

use nekoterm_core::ssh::sftp::{DirEntry, FileType};
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

/// The most entries one listing keeps. A folder with more is cut here: the first `MAX_LISTED`
/// entries the server sent are shown and the pane says the rest are not. (The engine itself stops a
/// listing at 1,000,000.)
pub const MAX_LISTED: usize = 100_000;

/// Longest name drawn whole, in characters. A longer name is drawn with its middle left out
/// (see [`safe_name`]), so two long names that differ only at the end stay distinguishable.
pub const MAX_NAME_CHARS: usize = 255;
/// Characters kept at the start and at the end of a name that is drawn with its middle left out.
const ELIDE_HEAD: usize = 160;
const ELIDE_TAIL: usize = 80;

// ------------------------------------------------------------------ hostile names

/// A name from the server made safe to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeName {
    pub text: String,
    /// Something was replaced or the name was cut: the row says so, and renaming does not start
    /// from this text (it is not the real name).
    pub altered: bool,
}

const C0_NAMES: [&str; 32] = [
    "NUL", "SOH", "STX", "ETX", "EOT", "ENQ", "ACK", "BEL", "BS", "HT", "LF", "VT", "FF", "CR",
    "SO", "SI", "DLE", "DC1", "DC2", "DC3", "DC4", "NAK", "SYN", "ETB", "CAN", "EM", "SUB", "ESC",
    "FS", "GS", "RS", "US",
];

/// Characters that draw nothing or draw as a space, or reorder what is around them: bidi and
/// zero-width characters, the default-ignorable code points (fillers, variation selectors, tags,
/// musical formatting), Braille blank and every space other than the plain one. These never reach
/// the screen as themselves: a name of nothing but such characters would look empty, and an
/// override could reorder the neighbouring columns.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{2800}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
        | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
        // Spaces that are not the plain one (NBSP, figure space, ideographic space, line and
        // paragraph separators, ...): they look like a gap and hide where a name ends.
        || (c.is_whitespace() && c != ' ')
}

/// True when `s` is non-empty, not all plain spaces, has no control or invisible characters,
/// and has at most `MAX_NAME_CHARS` characters.
fn is_clean_name(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.is_ascii() {
        return s.len() <= MAX_NAME_CHARS
            && s.bytes().all(|b| (0x20..0x7f).contains(&b))
            && s.bytes().any(|b| b != b' ');
    }
    let mut all_space = true;
    let mut chars = 0usize;
    for c in s.chars() {
        chars += 1;
        if chars > MAX_NAME_CHARS {
            return false;
        }
        if c != ' ' {
            all_space = false;
        }
        if c.is_control() || is_invisible(c) {
            return false;
        }
    }
    !all_space
}

/// Write one drawn unit for `c` into `buf`, returning `(altered, char_count)`.
fn push_unit(buf: &mut String, c: char, all_space: bool) -> (bool, usize) {
    if all_space {
        buf.push_str("\u{27E6}U+0020\u{27E7}");
        return (true, 8);
    }
    if c.is_control() {
        let start = buf.len();
        match c as u32 {
            n @ 0..=0x1f => {
                let _ = write!(buf, "\u{27E6}{}\u{27E7}", C0_NAMES[n as usize]);
            }
            0x7f => buf.push_str("\u{27E6}DEL\u{27E7}"),
            n => {
                let _ = write!(buf, "\u{27E6}U+{n:04X}\u{27E7}");
            }
        }
        (true, buf[start..].chars().count())
    } else if is_invisible(c) {
        let start = buf.len();
        let _ = write!(buf, "\u{27E6}U+{:04X}\u{27E7}", c as u32);
        (true, buf[start..].chars().count())
    } else {
        buf.push(c);
        (false, 1)
    }
}

/// Make `raw` (the bytes of a name, which SFTP does not promise are text) fit to draw:
///
/// * a control character below U+0020 becomes its name in brackets (`⟦ESC⟧`, `⟦BEL⟧`, `⟦LF⟧`: plain
///   letters, so no font can fail to draw it), DEL `⟦DEL⟧`, a C1 control `⟦U+0085⟧`;
/// * a bidi control or other invisible character (see [`is_invisible`]) becomes `⟦U+202E⟧`: visible
///   and inert; a name that is only spaces is drawn as the escapes of its spaces;
/// * a byte that is not UTF-8 becomes `\xNN`;
/// * a name of more than [`MAX_NAME_CHARS`] drawn characters keeps its start and its end with
///   `…` between and the length after it, so names that agree in their first 255 characters
///   still read differently.
pub fn safe_name(raw: &[u8]) -> SafeName {
    if raw.is_empty() {
        return SafeName {
            text: String::new(),
            altered: false,
        };
    }
    if let Ok(s) = std::str::from_utf8(raw)
        && is_clean_name(s)
    {
        return SafeName {
            text: s.to_string(),
            altered: false,
        };
    }

    // Slow path: escape invalid UTF-8 / control / invisible chars or elide > MAX_NAME_CHARS into
    // a single pre-sized buffer. A small stack ring remembers the last ELIDE_TAIL unit lengths so
    // middle elision never splits an escape unit and needs zero per-character String allocations.
    const TAIL_RING: usize = ELIDE_TAIL + 1;
    let all_space = raw.iter().all(|&b| b == b' ');
    let mut buf = String::with_capacity(raw.len());
    let mut altered = false;
    let mut total_chars = 0usize;
    let mut head_chars = 0usize;
    let mut head_bytes = 0usize;
    let mut head_done = false;
    let mut tail_ring = [(0u8, 0u8); TAIL_RING];
    let mut ring_pos = 0usize;

    let mut record = |u_bytes: usize, u_chars: usize| {
        total_chars += u_chars;
        if !head_done {
            if head_chars + u_chars <= ELIDE_HEAD {
                head_chars += u_chars;
                head_bytes += u_bytes;
            } else {
                head_done = true;
            }
        }
        tail_ring[ring_pos % TAIL_RING] = (u_bytes as u8, u_chars as u8);
        ring_pos += 1;
    };

    let mut rest = raw;
    while !rest.is_empty() {
        let (good, bad_len) = match std::str::from_utf8(rest) {
            Ok(s) => (s, 0),
            Err(e) => {
                let (ok, tail) = rest.split_at(e.valid_up_to());
                let n = e.error_len().unwrap_or(tail.len());
                (std::str::from_utf8(ok).unwrap_or(""), n)
            }
        };
        for c in good.chars() {
            let before = buf.len();
            let (changed, u_chars) = push_unit(&mut buf, c, all_space);
            altered |= changed;
            record(buf.len() - before, u_chars);
        }
        if bad_len == 0 {
            break;
        }
        let consumed = good.len();
        for b in &rest[consumed..consumed + bad_len] {
            altered = true;
            let before = buf.len();
            let _ = write!(buf, "\\x{b:02X}");
            record(buf.len() - before, 4);
        }
        rest = &rest[consumed + bad_len..];
    }

    let text = if total_chars <= MAX_NAME_CHARS {
        buf
    } else {
        altered = true;
        let mut tail_chars = 0usize;
        let mut tail_bytes = 0usize;
        let recent = ring_pos.min(TAIL_RING);
        for k in 1..=recent {
            let (ub, uc) = tail_ring[(ring_pos - k) % TAIL_RING];
            if tail_chars + usize::from(uc) > ELIDE_TAIL {
                break;
            }
            tail_chars += usize::from(uc);
            tail_bytes += usize::from(ub);
        }
        let head = &buf[..head_bytes];
        let tail = &buf[buf.len() - tail_bytes..];
        format!("{head}\u{2026}{tail} ({total_chars} characters)")
    };
    SafeName { text, altered }
}

/// Text of a message built from a path or name for the status line, toasts and dialogs.
pub fn safe_text(raw: &[u8]) -> String {
    safe_name(raw).text
}

// ------------------------------------------------------------------ entries and sorting

/// Return the lower-cased form of `s` only when it differs from `s`.
fn fold_if_different(s: &str) -> Option<Box<str>> {
    if s.is_ascii() {
        if s.bytes().any(|b| b.is_ascii_uppercase()) {
            Some(s.to_ascii_lowercase().into_boxed_str())
        } else {
            None
        }
    } else {
        let low = s.to_lowercase();
        if low == s {
            None
        } else {
            Some(low.into_boxed_str())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// The real name, bytes as the server sent them. Every operation uses these.
    pub raw: Box<[u8]>,
    shown: Option<Box<str>>,
    /// Lower-cased `shown`, when it differs from `shown`.
    fold: Option<Box<str>>,
    pub altered: bool,
    pub kind: FileType,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    pub mode: Option<u32>,
    pub hidden: bool,
}

impl FileEntry {
    pub fn from_dir_entry(e: &DirEntry) -> FileEntry {
        FileEntry::new(
            e.name.as_bytes(),
            e.file_type(),
            e.attrs.size,
            e.attrs.mtime,
            e.attrs.mode(),
        )
    }

    pub fn new(
        raw: impl Into<Box<[u8]>>,
        kind: FileType,
        size: Option<u64>,
        mtime: Option<u32>,
        mode: Option<u32>,
    ) -> FileEntry {
        let raw: Box<[u8]> = raw.into();
        let hidden = raw.first() == Some(&b'.');
        let (shown, altered, clean_utf8) = if raw.is_empty() {
            (None, false, Some(""))
        } else if let Ok(s) = std::str::from_utf8(&raw)
            && is_clean_name(s)
        {
            (None, false, Some(s))
        } else {
            let s = safe_name(&raw);
            if !s.altered {
                (None, false, None)
            } else {
                (Some(s.text.into_boxed_str()), true, None)
            }
        };
        let shown_str = shown
            .as_deref()
            .or(clean_utf8)
            .unwrap_or_else(|| std::str::from_utf8(&raw).unwrap_or(""));
        let fold = fold_if_different(shown_str);
        FileEntry {
            raw,
            shown,
            fold,
            altered,
            kind,
            size,
            mtime,
            mode,
            hidden,
        }
    }

    pub fn shown(&self) -> &str {
        self.shown
            .as_deref()
            .unwrap_or_else(|| std::str::from_utf8(&self.raw).unwrap_or(""))
    }

    pub fn fold(&self) -> &str {
        self.fold.as_deref().unwrap_or_else(|| self.shown())
    }

    pub fn is_dir(&self) -> bool {
        self.kind == FileType::Dir
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Time,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortSpec {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        SortSpec {
            key: SortKey::Name,
            descending: false,
        }
    }
}

impl SortSpec {
    /// A click on the header of `key`: the same key flips the direction, another starts ascending
    /// (a size or a time starts with the biggest and newest, which is what is looked for).
    pub fn toggled(self, key: SortKey) -> SortSpec {
        if self.key == key {
            SortSpec {
                key,
                descending: !self.descending,
            }
        } else {
            SortSpec {
                key,
                descending: key != SortKey::Name,
            }
        }
    }
}

/// Folders come first whatever the direction; then the chosen key; ties by name, then bytes, so
/// the order is total and stable between refreshes.
pub fn compare(a: &FileEntry, b: &FileEntry, spec: SortSpec) -> Ordering {
    match (a.is_dir(), b.is_dir()) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }
    let by_name = || a.fold().cmp(b.fold()).then_with(|| a.raw.cmp(&b.raw));
    let primary = match spec.key {
        SortKey::Name => by_name(),
        SortKey::Size => a.size.unwrap_or(0).cmp(&b.size.unwrap_or(0)),
        SortKey::Time => a.mtime.unwrap_or(0).cmp(&b.mtime.unwrap_or(0)),
    };
    let primary = if spec.descending {
        primary.reverse()
    } else {
        primary
    };
    primary.then_with(by_name)
}

// ------------------------------------------------------------------ listing

static NEXT_LISTING_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Idle,
    /// Streaming: entries so far are in `count`.
    Loading,
    Done,
    /// The listing failed (text is ours, plain words).
    Failed(String),
}

/// One directory listing and the generation that guards it. Every request to list starts a new
/// generation; a batch, a finish or a failure that carries an older one is dropped, so a slow
/// listing of a folder the user already left cannot overwrite the one they are looking at.
#[derive(Debug)]
pub struct Listing {
    id: u64,
    generation: u64,
    /// Monotonic counter bumped whenever `entries`, `order`, `show_hidden`, or `filter` changes.
    revision: u64,
    entries: Vec<FileEntry>,
    /// A refresh keeps showing `entries` and collects here until the listing is complete.
    incoming: Option<Vec<FileEntry>>,
    order: Vec<usize>,
    sort: SortSpec,
    show_hidden: bool,
    /// Only names containing this text (lower-cased) are shown; empty shows all.
    filter: String,
    /// How many hidden entries match the filter (counted at the last rebuild).
    hidden_total: usize,
    pub state: LoadState,
    pub rejected: usize,
    /// The listing hit [`MAX_LISTED`].
    pub capped: bool,
    /// The user stopped the listing: what had arrived is what is shown.
    pub stopped: bool,
    /// Entries received so far in the running listing (shown as the counter).
    pub received: usize,
}

impl Default for Listing {
    fn default() -> Self {
        Listing {
            id: NEXT_LISTING_ID.fetch_add(1, AtomicOrdering::Relaxed),
            generation: 0,
            revision: 0,
            entries: Vec::new(),
            incoming: None,
            order: Vec::new(),
            sort: SortSpec::default(),
            show_hidden: false,
            filter: String::new(),
            hidden_total: 0,
            state: LoadState::Idle,
            rejected: 0,
            capped: false,
            stopped: false,
            received: 0,
        }
    }
}

impl Listing {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Start a listing and return its generation. `keep` (a refresh of the same folder) keeps
    /// the old entries on screen until the new listing is complete; otherwise they go at once.
    pub fn begin(&mut self, keep: bool) -> u64 {
        self.generation += 1;
        self.state = LoadState::Loading;
        self.rejected = 0;
        self.capped = false;
        self.stopped = false;
        self.received = 0;
        if keep {
            self.incoming = Some(Vec::new());
        } else {
            self.incoming = None;
            self.entries.clear();
            self.order.clear();
            self.hidden_total = 0;
            self.revision += 1;
        }
        self.generation
    }

    /// Drop whatever is running without starting another (the connection went away).
    pub fn abandon(&mut self) {
        self.generation += 1;
        if self.state == LoadState::Loading {
            self.state = LoadState::Idle;
        }
        self.incoming = None;
    }

    /// Entries for generation `gn`. False when the batch is stale and was dropped.
    pub fn batch(&mut self, gn: u64, batch: Vec<FileEntry>) -> bool {
        if gn != self.generation || self.state != LoadState::Loading {
            return false;
        }
        self.received += batch.len();
        let live = self.incoming.is_none();
        let target = match self.incoming.as_mut() {
            Some(v) => v,
            None => &mut self.entries,
        };
        let old_len = target.len();
        let room = MAX_LISTED.saturating_sub(old_len);
        if batch.len() > room {
            self.capped = true;
        }
        target.extend(batch.into_iter().take(room));
        let new_len = target.len();
        if live && new_len > old_len {
            self.merge_range(old_len..new_len);
        }
        true
    }

    /// True while a refresh or navigation is still buffering incoming rows behind the previous
    /// folder's entries.
    pub fn is_buffered(&self) -> bool {
        self.incoming.is_some()
    }

    /// Show what a refresh or a navigation has collected so far in place of the old rows: the
    /// listing now streams into the view. False when stale, already live, or when nothing has
    /// arrived yet (cancelling before the first batch leaves the current folder intact).
    pub fn promote(&mut self, gn: u64) -> bool {
        if gn != self.generation || self.state != LoadState::Loading || self.received == 0 {
            return false;
        }
        match self.incoming.take() {
            Some(v) => {
                self.entries = v;
                self.rebuild();
                true
            }
            None => false,
        }
    }

    /// The user stopped the listing: keep what arrived. False when stale (mutates nothing).
    pub fn stop(&mut self, gn: u64) -> bool {
        if gn != self.generation || self.state != LoadState::Loading {
            return false;
        }
        self.stopped = true;
        self.finish(gn, self.rejected)
    }

    /// The listing of `gn` ended. False when stale.
    pub fn finish(&mut self, gn: u64, rejected: usize) -> bool {
        if gn != self.generation || self.state != LoadState::Loading {
            return false;
        }
        self.rejected = rejected;
        self.state = LoadState::Done;
        if let Some(v) = self.incoming.take() {
            self.entries = v;
            self.rebuild();
        }
        true
    }

    /// The listing of `gn` failed. A refresh keeps its old entries. False when stale.
    pub fn fail(&mut self, gn: u64, why: String) -> bool {
        if gn != self.generation || self.state != LoadState::Loading {
            return false;
        }
        self.incoming = None;
        self.state = LoadState::Failed(why);
        true
    }

    /// Clear streamed entries (e.g. if an initial unbuffered listing fails with empty `cwd`).
    pub fn clear_entries(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.hidden_total = 0;
        self.revision += 1;
    }

    /// The listing stops here because [`MAX_LISTED`] was reached; what was received stays.
    /// False when stale (mutates nothing).
    pub fn cut_off(&mut self, gn: u64) -> bool {
        if gn != self.generation || self.state != LoadState::Loading {
            return false;
        }
        self.capped = true;
        self.finish(gn, self.rejected)
    }

    pub fn set_sort(&mut self, sort: SortSpec) {
        self.sort = sort;
        self.rebuild();
    }

    pub fn sort(&self) -> SortSpec {
        self.sort
    }

    pub fn set_show_hidden(&mut self, show: bool) {
        self.show_hidden = show;
        self.rebuild();
    }
    /// Show only the names that contain `text` (case does not matter). Empty shows all.
    pub fn set_filter(&mut self, text: &str) {
        let f = text.trim().to_lowercase();
        if f != self.filter {
            self.filter = f;
            self.rebuild();
        }
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    fn merge_range(&mut self, range: std::ops::Range<usize>) {
        let hidden = self.show_hidden;
        let filter = self.filter.as_str();
        self.hidden_total += self.entries[range.clone()]
            .iter()
            .filter(|e| e.hidden && (filter.is_empty() || e.fold().contains(filter)))
            .count();
        let mut added: Vec<usize> = range
            .filter(|&i| hidden || !self.entries[i].hidden)
            .filter(|&i| filter.is_empty() || self.entries[i].fold().contains(filter))
            .collect();
        if !added.is_empty() {
            let (es, sort) = (&self.entries, self.sort);
            added.sort_by(|a, b| compare(&es[*a], &es[*b], sort));
            if self.order.is_empty() {
                self.order = added;
            } else {
                let mut merged = Vec::with_capacity(self.order.len() + added.len());
                let (mut i, mut j) = (0usize, 0usize);
                while i < self.order.len() && j < added.len() {
                    let a = self.order[i];
                    let b = added[j];
                    if compare(&es[a], &es[b], sort) != Ordering::Greater {
                        merged.push(a);
                        i += 1;
                    } else {
                        merged.push(b);
                        j += 1;
                    }
                }
                merged.extend_from_slice(&self.order[i..]);
                merged.extend_from_slice(&added[j..]);
                self.order = merged;
            }
        }
        self.revision += 1;
    }

    fn rebuild(&mut self) {
        let hidden = self.show_hidden;
        let filter = self.filter.as_str();
        self.hidden_total = self
            .entries
            .iter()
            .filter(|e| e.hidden && (filter.is_empty() || e.fold().contains(filter)))
            .count();
        let mut o: Vec<usize> = (0..self.entries.len())
            .filter(|i| hidden || !self.entries[*i].hidden)
            .filter(|i| filter.is_empty() || self.entries[*i].fold().contains(filter))
            .collect();
        let (es, sort) = (&self.entries, self.sort);
        o.sort_by(|a, b| compare(&es[*a], &es[*b], sort));
        self.order = o;
        self.revision += 1;
    }

    /// How many rows are drawn.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn hidden_count(&self) -> usize {
        if self.show_hidden {
            0
        } else {
            self.hidden_total
        }
    }

    /// The entry in drawn row `row`.
    pub fn at(&self, row: usize) -> Option<&FileEntry> {
        self.order.get(row).and_then(|i| self.entries.get(*i))
    }

    pub fn row_of(&self, name: &[u8]) -> Option<usize> {
        (0..self.order.len()).find(|r| self.at(*r).is_some_and(|e| e.raw.as_ref() == name))
    }

    /// Every name of the listing, hidden ones included, for one pass of look-ups.
    pub fn names(&self) -> HashSet<&[u8]> {
        self.entries.iter().map(|e| e.raw.as_ref()).collect()
    }

    /// The entry with exact raw bytes `raw`, whether or not a filter or the hidden-file setting
    /// shows it (unlike [`at`](Self::at), which indexes the drawn rows).
    pub fn entry_by_raw(&self, raw: &[u8]) -> Option<&FileEntry> {
        self.entries.iter().find(|e| e.raw.as_ref() == raw)
    }

    /// True when the unfiltered listing contains an entry with exact raw bytes `raw`.
    pub fn contains_raw(&self, raw: &[u8]) -> bool {
        self.entries.iter().any(|e| e.raw.as_ref() == raw)
    }
}

// ------------------------------------------------------------------ selection

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mods {
    None,
    Ctrl,
    Shift,
}

/// What is selected, by name (so a refresh, a re-sort or a hidden-files switch keeps it), the
/// anchor of a shift range and the keyboard cursor.
#[derive(Debug, Default, Clone)]
pub struct Selection {
    names: HashSet<Vec<u8>>,
    anchor: Option<Vec<u8>>,
    cursor: Option<Vec<u8>>,
    /// Cached `(listing_id, listing_revision, count)` for O(1) `visible_count`.
    visible_cache: Cell<Option<(u64, u64, usize)>>,
}

impl Selection {
    fn invalidate_cache(&self) {
        self.visible_cache.set(None);
    }

    pub fn clear(&mut self) {
        self.names.clear();
        self.anchor = None;
        self.cursor = None;
        self.invalidate_cache();
    }

    pub fn is_selected(&self, name: &[u8]) -> bool {
        self.names.contains(name)
    }

    /// Nothing selected and no cursor.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.anchor.is_none() && self.cursor.is_none()
    }

    /// A saved selection put back on a new listing of its folder: the names it no longer has are
    /// simply not selected (also the anchor and the cursor).
    pub fn restored_against(&self, list: &Listing) -> Selection {
        let mut s = self.clone();
        s.prune(list);
        s
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.names.len()
    }

    pub fn cursor_name(&self) -> Option<&[u8]> {
        self.cursor.as_deref()
    }

    pub fn cursor_row(&self, list: &Listing) -> Option<usize> {
        self.cursor.as_deref().and_then(|n| list.row_of(n))
    }

    pub fn set_cursor(&mut self, name: &[u8]) {
        self.cursor = Some(name.to_vec());
    }

    /// Resolve the single-item row to act on: explicit `target` (right-clicked row), else the
    /// selected cursor row, else the sole visible selected entry (e.g. `Ctrl+A` on 1 item).
    pub fn target_row(&self, list: &Listing, target: Option<&[u8]>) -> Option<usize> {
        if let Some(name) = target
            && let Some(row) = list.row_of(name)
        {
            return Some(row);
        }
        if let Some(row) = self.cursor_row(list)
            && list.at(row).is_some_and(|e| self.is_selected(&e.raw))
        {
            return Some(row);
        }
        let entries = self.entries_in_order(list);
        if let [sole] = entries.as_slice() {
            return list.row_of(&sole.raw);
        }
        None
    }

    /// A click on row `row`: plain selects only it, Ctrl toggles it, Shift selects from the
    /// anchor to it.
    pub fn click(&mut self, row: usize, m: Mods, list: &Listing) {
        let Some(e) = list.at(row) else { return };
        let name = e.raw.to_vec();
        match m {
            Mods::None => {
                self.names.clear();
                self.names.insert(name.clone());
                self.anchor = Some(name.clone());
            }
            Mods::Ctrl => {
                if !self.names.remove(&name) {
                    self.names.insert(name.clone());
                }
                self.anchor = Some(name.clone());
            }
            Mods::Shift => self.range_to(row, list),
        }
        self.cursor = Some(name);
        self.invalidate_cache();
    }

    fn range_to(&mut self, row: usize, list: &Listing) {
        let from = self
            .anchor
            .as_deref()
            .and_then(|n| list.row_of(n))
            .unwrap_or(row);
        let (a, b) = (from.min(row), from.max(row));
        self.names.clear();
        for r in a..=b {
            if let Some(e) = list.at(r) {
                self.names.insert(e.raw.to_vec());
            }
        }
        if self.anchor.is_none()
            && let Some(e) = list.at(from)
        {
            self.anchor = Some(e.raw.to_vec());
        }
        self.invalidate_cache();
    }

    /// The keyboard moved the cursor to `row`: plain selects only it, Shift extends the range.
    pub fn move_to(&mut self, row: usize, extend: bool, list: &Listing) {
        let Some(e) = list.at(row) else { return };
        let name = e.raw.to_vec();
        if extend {
            if self.anchor.is_none() {
                self.anchor = self.cursor.clone().or_else(|| Some(name.clone()));
            }
            self.range_to(row, list);
        } else {
            self.names.clear();
            self.names.insert(name.clone());
            self.anchor = Some(name.clone());
        }
        self.cursor = Some(name);
        self.invalidate_cache();
    }

    pub fn select_all(&mut self, list: &Listing) {
        self.names.clear();
        for r in 0..list.len() {
            if let Some(e) = list.at(r) {
                self.names.insert(e.raw.to_vec());
            }
        }
        self.invalidate_cache();
    }

    /// Forget what a new listing no longer has (called when a listing is complete).
    pub fn prune(&mut self, list: &Listing) {
        // One pass over the listing, then a set look-up per name: a select-all on 100,000 entries
        // must not search the listing 100,000 times.
        let have = list.names();
        self.names.retain(|n| have.contains(n.as_slice()));
        if self.anchor.as_deref().is_some_and(|n| !have.contains(n)) {
            self.anchor = None;
        }
        if self.cursor.as_deref().is_some_and(|n| !have.contains(n)) {
            self.cursor = None;
        }
        self.invalidate_cache();
    }

    /// How many selected items are drawn (a hidden item that stayed selected is not counted: it
    /// is not operated on either).
    pub fn visible_count(&self, list: &Listing) -> usize {
        if self.names.is_empty() {
            return 0;
        }
        if let Some((list_id, rev, count)) = self.visible_cache.get()
            && list_id == list.id
            && rev == list.revision
        {
            return count;
        }
        let count = list
            .order
            .iter()
            .filter_map(|&i| list.entries.get(i))
            .filter(|e| self.names.contains(e.raw.as_ref()))
            .count();
        self.visible_cache
            .set(Some((list.id, list.revision, count)));
        count
    }

    /// Selected entries in drawn order. Hidden entries that stayed selected are not drawn and are
    /// not operated on: an operation affects what the user can see.
    pub fn entries_in_order<'a>(&self, list: &'a Listing) -> Vec<&'a FileEntry> {
        if self.names.is_empty() {
            return Vec::new();
        }
        list.order
            .iter()
            .filter_map(|&i| list.entries.get(i))
            .filter(|e| self.names.contains(e.raw.as_ref()))
            .collect()
    }

    /// Selected names in drawn order. Hidden entries that stayed selected are not drawn and are
    /// not operated on: an operation affects what the user can see.
    #[cfg(test)]
    pub fn names_in_order(&self, list: &Listing) -> Vec<Vec<u8>> {
        self.entries_in_order(list)
            .into_iter()
            .map(|e| e.raw.to_vec())
            .collect()
    }
}

// ------------------------------------------------------------------ what an operation is for

/// The folder an operation was started in: the path and the number of times the pane has entered
/// a folder. A result that comes back later may act on the pane (refresh it, select a name, clear
/// the selection) only when this is still the folder shown; every operation carries one, so the
/// check cannot be forgotten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpFolder {
    pub dir: nekoterm_core::ssh::sftp::RemotePath,
    pub epoch: u64,
}

impl OpFolder {
    /// Is the pane still showing the folder this operation was for?
    pub fn is_shown(&self, shown_dir: &nekoterm_core::ssh::sftp::RemotePath, epoch: u64) -> bool {
        self.epoch == epoch && self.dir == *shown_dir
    }
}

/// What a delete dialog calls an item: the kind that will be removed, in words.
pub fn kind_label(kind: FileType) -> &'static str {
    match kind {
        FileType::Dir => "Folder (with everything in it)",
        FileType::File => "File",
        FileType::Symlink => "Link (the link is removed, not what it points to)",
        FileType::Other => "Special file (device, socket or pipe)",
        FileType::Unknown => "Item of unknown type",
    }
}

// ------------------------------------------------------------------ type-to-find

/// How long a pause ends a typed prefix.
pub const TYPE_FIND_WINDOW: Duration = Duration::from_millis(1000);

#[derive(Debug, Default, Clone)]
pub struct TypeFind {
    buf: String,
    last: Option<Instant>,
}

impl TypeFind {
    /// A prefix typed within the last window is still being looked for.
    pub fn is_active(&self, now: Instant) -> bool {
        !self.buf.is_empty()
            && self
                .last
                .is_some_and(|t| now.saturating_duration_since(t) <= TYPE_FIND_WINDOW)
    }

    /// A printable character was typed at `now`. Returns the prefix now being looked for.
    pub fn push(&mut self, c: char, now: Instant) -> &str {
        if self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) > TYPE_FIND_WINDOW)
        {
            self.buf.clear();
        }
        self.last = Some(now);
        self.buf.extend(c.to_lowercase());
        &self.buf
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.last = None;
    }

    /// The row to move to: the first row at or after `from` (wrapping) whose folded name starts
    /// with the typed prefix. The same letter typed again and again steps to the next name that
    /// starts with it (so `a a a` cycles through the "a" names).
    pub fn find<'a>(
        &self,
        from: Option<usize>,
        len: usize,
        fold_at: impl Fn(usize) -> Option<&'a str>,
    ) -> Option<usize> {
        if len == 0 || self.buf.is_empty() {
            return None;
        }
        let mut chars = self.buf.chars();
        let first = chars.next()?;
        let cycling = self.buf.chars().count() > 1 && chars.all(|c| c == first);
        let (prefix, start) = if cycling {
            // "aa" means the next "a" name, not a name starting "aa".
            (first.to_string(), from.map_or(0, |f| f + 1))
        } else if self.buf.chars().count() == 1 {
            (self.buf.clone(), from.map_or(0, |f| f + 1))
        } else {
            (self.buf.clone(), from.unwrap_or(0))
        };
        (0..len)
            .map(|k| (start + k) % len)
            .find(|r| fold_at(*r).is_some_and(|n| n.starts_with(&prefix)))
    }
}

// ------------------------------------------------------------------ formatting

/// `1.5 MB`, powers of 1000 shown with one decimal below 10 units.
pub fn format_size(n: u64) -> String {
    const U: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if n < 1000 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", U[i])
    } else {
        format!("{v:.0} {}", U[i])
    }
}

pub fn format_rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 1.0 {
        return "-".into();
    }
    format!("{}/s", format_size(bytes_per_sec as u64))
}

pub fn format_eta(d: Option<Duration>) -> String {
    let Some(d) = d else { return "-".into() };
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// `YYYY-MM-DD HH:MM` in UTC (no time zone data is read; the column header says UTC).
pub fn format_mtime(t: Option<u32>) -> String {
    let Some(t) = t else { return "-".into() };
    let secs = i64::from(t);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil-from-days (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// `YYYY-MM-DD` in UTC.
pub fn format_date(t: Option<u32>) -> String {
    let full = format_mtime(t);
    full.split(' ').next().unwrap_or("-").to_string()
}

/// `0644` (the permission bits, setuid and friends in the first digit).
pub fn format_mode_octal(mode: Option<u32>) -> String {
    mode.map_or("----".to_string(), |m| format!("{:04o}", m & 0o7777))
}

/// How much of a row is drawn at a pane width: the name always gets what is left, so a narrow
/// pane drops detail from the right instead of squeezing the name to nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Size, date and time, `drwxr-xr-x`.
    Wide,
    /// Size, date and time, `0644`.
    Medium,
    /// Size, date only, `0644`.
    Narrow,
    /// The docked Files view: name and size only (the date is in the row's tooltip).
    Compact,
}

impl Layout {
    /// Does a row have the date and mode columns?
    pub fn has_details(self) -> bool {
        self != Layout::Compact
    }

    /// The header of the date column (the same words in both browsers).
    pub fn time_header(self) -> &'static str {
        if self == Layout::Narrow {
            "Date (UTC)"
        } else {
            "Modified (UTC)"
        }
    }

    /// The width a row of `width` px leaves for the name: padding, the kind mark, the gaps and
    /// the columns of this layout taken off. Never below 40 px.
    pub fn name_w(self, width: f32) -> f32 {
        let gaps = if self.has_details() { 4.0 } else { 2.0 } * 6.0;
        let cols = if self.has_details() {
            self.size_w() + self.time_w() + self.mode_w()
        } else {
            self.size_w()
        };
        let w = width - 12.0 - 12.0 - gaps - cols;
        if w.is_finite() { w.max(40.0) } else { 40.0 }
    }

    pub fn for_width(w: f32) -> Layout {
        if w >= 560.0 {
            Layout::Wide
        } else if w >= 430.0 {
            Layout::Medium
        } else {
            Layout::Narrow
        }
    }
    pub fn size_w(self) -> f32 {
        if self == Layout::Wide { 64.0 } else { 56.0 }
    }
    pub fn time_w(self) -> f32 {
        if self == Layout::Narrow { 68.0 } else { 108.0 }
    }
    pub fn mode_w(self) -> f32 {
        if self == Layout::Wide { 76.0 } else { 34.0 }
    }
    pub fn time_text(self, t: Option<u32>) -> String {
        if self == Layout::Narrow {
            format_date(t)
        } else {
            format_mtime(t)
        }
    }
    pub fn mode_text(self, kind: FileType, mode: Option<u32>) -> String {
        if self == Layout::Wide {
            format_mode(kind, mode)
        } else {
            format_mode_octal(mode)
        }
    }
}

/// `drwxr-xr-x`.
pub fn format_mode(kind: FileType, mode: Option<u32>) -> String {
    let t = match kind {
        FileType::Dir => 'd',
        FileType::Symlink => 'l',
        FileType::File => '-',
        FileType::Other => 'c',
        FileType::Unknown => '?',
    };
    let Some(m) = mode else {
        return format!("{t}?????????");
    };
    let bit = |mask: u32, c: char| if m & mask != 0 { c } else { '-' };
    let x =
        |mask: u32, special: u32, lower: char, upper: char| match (m & mask != 0, m & special != 0)
        {
            (true, true) => lower,
            (false, true) => upper,
            (true, false) => 'x',
            (false, false) => '-',
        };
    format!(
        "{t}{}{}{}{}{}{}{}{}{}",
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        x(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        x(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        x(0o001, 0o1000, 't', 'T'),
    )
}

/// A name typed by the user for a new folder or a rename: one plain component.
pub fn check_new_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("A name is required.");
    }
    if name == "." || name == ".." {
        return Err("That is not a usable name.");
    }
    if name.contains('/') {
        return Err("A name cannot contain a slash.");
    }
    if name.contains('\0') || name.chars().any(char::is_control) {
        return Err("A name cannot contain control characters.");
    }
    if name.len() > 255 {
        return Err("That name is too long.");
    }
    Ok(())
}

/// Validate a symlink target path entered by the user.
/// Unlike [`check_new_name`], symlink targets may contain `/` and `..` (relative or absolute
/// paths, including intentionally dangling targets). Rejects empty/whitespace-only, NUL, control
/// characters, and targets exceeding 4096 bytes.
pub fn check_symlink_target(target: &str) -> Result<(), &'static str> {
    if target.trim().is_empty() {
        return Err("A target path is required.");
    }
    if target.len() > 4096 {
        return Err("That target path is too long.");
    }
    if target.contains('\0') || target.chars().any(char::is_control) {
        return Err("A target path cannot contain control characters.");
    }
    Ok(())
}

// ------------------------------------------------------------------ paths

/// The text to put on the clipboard for a path, and whether it is the real path. A path with
/// control characters or bytes that are not text is copied in its visible, harmless spelling,
/// never as the real bytes: pasted into a terminal they could run something.
pub fn copyable_path(raw: &[u8]) -> (String, bool) {
    let s = safe_name(raw);
    (s.text, !s.altered)
}

/// The path shown in the bar: the safe text of the raw path.
pub fn path_text(path: &[u8]) -> String {
    safe_name(path).text
}

/// Breadcrumb segments of an absolute path: (shown text, raw path up to and including it).
pub fn breadcrumbs(path: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![("/".to_string(), b"/".to_vec())];
    let mut acc: Vec<u8> = Vec::new();
    for part in path.split(|b| *b == b'/').filter(|p| !p.is_empty()) {
        acc.push(b'/');
        acc.extend_from_slice(part);
        out.push((safe_text(part), acc.clone()));
    }
    out
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    fn entry(name: &str) -> FileEntry {
        FileEntry::new(
            name.as_bytes().to_vec(),
            FileType::File,
            Some(1),
            None,
            None,
        )
    }

    fn listing_of(names: &[&str]) -> Listing {
        let mut l = Listing::default();
        let gn = l.begin(false);
        l.batch(gn, names.iter().map(|n| entry(n)).collect());
        l.finish(gn, 0);
        l
    }

    #[test]
    fn entry_by_raw_finds_rows_a_filter_or_hidden_setting_leaves_out() {
        let mut l = listing_of(&["a.txt", ".hidden", "b.log"]);
        l.set_filter("b.");
        assert!(l.at(0).is_some_and(|e| e.raw.as_ref() == b"b.log"));
        assert_eq!(l.row_of(b"a.txt"), None, "filtered out of the drawn rows");
        assert!(l.entry_by_raw(b"a.txt").is_some());
        assert!(l.entry_by_raw(b".hidden").is_some());
        assert!(l.entry_by_raw(b"missing").is_none());
    }

    #[test]
    fn a_restored_selection_keeps_only_names_the_new_listing_has() {
        let old = listing_of(&["a", "b", "c", "d"]);
        let mut s = Selection::default();
        s.click(1, Mods::None, &old); // b
        s.click(3, Mods::Ctrl, &old); // d, the cursor
        assert_eq!(s.count(), 2);
        // The folder changed meanwhile: d is gone, b is still there.
        let new = listing_of(&["a", "b", "c", "e"]);
        let r = s.restored_against(&new);
        assert!(r.is_selected(b"b"));
        assert!(!r.is_selected(b"d"));
        assert_eq!(r.count(), 1);
        assert_eq!(
            r.cursor_name(),
            None,
            "a cursor on a vanished name is dropped"
        );
        assert!(!r.is_empty());
        // Nothing left: an empty selection.
        let gone = listing_of(&["x"]);
        assert!(s.restored_against(&gone).is_empty());
        // The saved one is not changed (it may be restored again later).
        assert_eq!(s.count(), 2);
        assert!(Selection::default().is_empty());
    }

    #[test]
    fn a_filter_shows_only_names_containing_the_text_ignoring_case() {
        let mut l = listing_of(&["Report.txt", "notes.md", "REPORT-2.csv", "a.rs"]);
        assert_eq!(l.len(), 4);
        l.set_filter("report");
        assert_eq!(l.len(), 2);
        let shown: Vec<&str> = (0..l.len())
            .filter_map(|i| l.at(i))
            .map(|e| e.shown())
            .collect();
        assert!(
            shown.contains(&"Report.txt") && shown.contains(&"REPORT-2.csv"),
            "{shown:?}"
        );
        l.set_filter("  Re  ");
        assert_eq!(l.len(), 2, "surrounding spaces are not part of the filter");
        l.set_filter("zzz");
        assert_eq!(l.len(), 0);
        l.set_filter("");
        assert_eq!(l.len(), 4);
    }

    #[test]
    fn the_hidden_count_follows_the_filter() {
        let mut l = listing_of(&[".dot", "a", "b"]);
        assert_eq!(l.hidden_count(), 1);
        // The filter hides ".dot" too: "(1 hidden)" next to "1 item matching" would promise a
        // hidden match that is not there.
        l.set_filter("a");
        assert_eq!(l.hidden_count(), 0, "no hidden entry matches the filter");
        l.set_filter("dot");
        assert_eq!(
            l.hidden_count(),
            1,
            "a hidden entry that matches is still counted"
        );
        l.set_show_hidden(true);
        assert_eq!(l.hidden_count(), 0);
    }

    #[test]
    fn the_filter_applies_to_entries_that_arrive_later() {
        let mut l = Listing::default();
        l.set_filter("x");
        let gn = l.begin(false);
        l.batch(gn, vec![entry("ax"), entry("b")]);
        assert_eq!(l.len(), 1);
        l.finish(gn, 0);
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn a_typed_prefix_counts_as_active_only_inside_its_window() {
        let mut tf = TypeFind::default();
        let t0 = Instant::now();
        assert!(!tf.is_active(t0));
        tf.push('a', t0);
        assert!(tf.is_active(t0 + Duration::from_millis(500)));
        assert!(!tf.is_active(t0 + TYPE_FIND_WINDOW + Duration::from_millis(1)));
        tf.reset();
        assert!(!tf.is_active(t0));
    }

    use super::*;

    fn e(name: &str, kind: FileType, size: u64, mtime: u32) -> FileEntry {
        FileEntry::new(
            name.as_bytes().to_vec(),
            kind,
            Some(size),
            Some(mtime),
            Some(0o644),
        )
    }

    fn names(l: &Listing) -> Vec<String> {
        (0..l.len())
            .map(|r| l.at(r).map(|e| e.shown().to_string()).unwrap_or_default())
            .collect()
    }

    #[test]
    fn an_escape_sequence_and_a_right_to_left_override_are_drawn_as_inert_text() {
        let s = safe_name(b"a\x1b[31mred\xe2\x80\xaefdp.exe\x07");
        assert!(s.altered);
        assert!(
            !s.text.chars().any(|c| c.is_control()),
            "no control character survives: {:?}",
            s.text
        );
        assert!(
            !s.text.contains('\u{202E}'),
            "the override is shown, not obeyed"
        );
        assert!(s.text.contains("U+202E"));
        assert!(
            s.text.contains("\u{27E6}ESC\u{27E7}"),
            "ESC is named: {:?}",
            s.text
        );
        assert!(s.text.contains("\u{27E6}BEL\u{27E7}"), "BEL too");
    }

    #[test]
    fn bytes_that_are_not_text_and_c1_controls_are_visible() {
        let s = safe_name(b"caf\xe9-\xc2\x85-x");
        assert_eq!(s.text, "caf\\xE9-\u{27E6}U+0085\u{27E7}-x");
        assert!(s.altered);
        // A truncated multi-byte sequence at the end.
        assert_eq!(safe_name(b"ab\xe2\x82").text, "ab\\xE2\\x82");
    }

    #[test]
    fn plain_names_are_untouched_and_long_ones_are_cut() {
        let s = safe_name("caf\u{e9} \u{65e5}\u{672c}.txt".as_bytes());
        assert_eq!(s.text, "caf\u{e9} \u{65e5}\u{672c}.txt");
        assert!(!s.altered);
        let long = "x".repeat(1000);
        let s = safe_name(long.as_bytes());
        assert!(s.altered);
        assert!(s.text.contains('\u{2026}'));
        assert!(s.text.ends_with("(1000 characters)"), "{}", s.text);
        assert!(s.text.chars().count() < MAX_NAME_CHARS + 30);
    }

    #[test]
    fn names_equal_in_their_first_255_characters_stay_distinguishable() {
        let base = "y".repeat(600);
        let a = safe_name(format!("{base}A.txt").as_bytes());
        let b = safe_name(format!("{base}B.txt").as_bytes());
        assert_ne!(a.text, b.text, "the ends are drawn");
        assert!(a.text.ends_with("A.txt (605 characters)"), "{}", a.text);
        // Same start, same end, different length: the length note tells them apart.
        let c = safe_name("z".repeat(700).as_bytes());
        let d = safe_name("z".repeat(701).as_bytes());
        assert_ne!(c.text, d.text);
        // A name at the limit is drawn whole.
        let ok = "q".repeat(MAX_NAME_CHARS);
        assert_eq!(safe_name(ok.as_bytes()).text, ok);
    }

    #[test]
    fn fillers_look_alike_spaces_and_blank_names_are_drawn_as_escapes() {
        for c in [
            '\u{3164}',
            '\u{115F}',
            '\u{1160}',
            '\u{FFA0}',
            '\u{034F}',
            '\u{2800}',
            '\u{00A0}',
            '\u{2007}',
            '\u{3000}',
            '\u{1D173}',
            '\u{1D17A}',
            '\u{17B4}',
            '\u{17B5}',
            '\u{180B}',
            '\u{FFF0}',
            '\u{2002}',
        ] {
            let s = safe_name(c.to_string().as_bytes());
            assert!(s.altered, "{c:?}");
            assert_eq!(
                s.text,
                format!("\u{27E6}U+{:04X}\u{27E7}", c as u32),
                "{c:?}"
            );
            let mixed = safe_name(format!("a{c}b").as_bytes());
            assert!(!mixed.text.contains(c), "{c:?}");
        }
        // Only plain spaces: nothing would show, so the spaces are drawn.
        assert_eq!(
            safe_name(b"  ").text,
            "\u{27E6}U+0020\u{27E7}\u{27E6}U+0020\u{27E7}"
        );
        // A space inside a name stays a space.
        assert_eq!(safe_name(b"my file").text, "my file");
        assert!(!safe_name(b"my file").altered);
    }

    /// The same linear work `prune` does (one hash set of the listing's names, one look-up per
    /// selected name), written out independently: what pruning should cost on this machine, now.
    fn linear_reference(list: &Listing, selected: &HashSet<Vec<u8>>) -> usize {
        let have: HashSet<&[u8]> = list.entries.iter().map(|e| e.raw.as_ref()).collect();
        selected
            .iter()
            .filter(|n| have.contains(n.as_slice()))
            .count()
    }

    fn numbered_listing(n: usize) -> Listing {
        let mut l = Listing::default();
        let g = l.begin(false);
        let v: Vec<FileEntry> = (0..n)
            .map(|i| e(&format!("file-{i:06}"), FileType::File, 1, 1))
            .collect();
        l.batch(g, v);
        l.finish(g, 0);
        l
    }

    #[test]
    fn pruning_100000_names_is_not_quadratic() {
        // A select-all on the largest listing (`MAX_LISTED`), pruned against that listing. The
        // time is compared with `linear_reference` (the same hash pass, written out here) timed
        // in the same conditions, not with a smaller listing. Measured on the CI runner, the cost
        // per name of both grows from about 70 ns at 3,000 names to 770-910 ns at 30,000 and
        // 100,000 (most likely the hash sets no longer fitting in the caches; flat from 30,000 on,
        // so not a search per name), which put a linear prune at 90-135 times the 10,000-name run;
        // the old 40-times bound failed on it. Prune over the reference was 0.9-1.4 there and
        // 0.8-1.1 on a laptop; a search of the listing per name was 1,470 times the reference.
        let n = MAX_LISTED;
        let l = numbered_listing(n);
        let mut prune_best = Duration::MAX;
        let mut reference_best = Duration::MAX;
        // Interleaved, best of five each: a descheduled thread or a cold cache hits one run, not
        // both measurements.
        for _ in 0..5 {
            let mut s = Selection::default();
            s.select_all(&l);
            let selected = s.names.clone();
            let t = Instant::now();
            let kept = linear_reference(&l, &selected);
            reference_best = reference_best.min(t.elapsed());
            assert_eq!(kept, n);
            let t = Instant::now();
            s.prune(&l);
            prune_best = prune_best.min(t.elapsed());
            assert_eq!(s.count(), n);
        }
        assert!(
            prune_best < reference_best * 10,
            "prune {prune_best:?}, linear reference {reference_best:?} for {n} names"
        );
    }

    #[test]
    fn hidden_selected_items_are_not_counted() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![e(".h", FileType::File, 1, 1), e("v", FileType::File, 1, 1)],
        );
        l.finish(g, 0);
        l.set_show_hidden(true);
        let mut s = Selection::default();
        s.select_all(&l);
        assert_eq!((s.count(), s.visible_count(&l)), (2, 2));
        l.set_show_hidden(false);
        assert_eq!((s.count(), s.visible_count(&l)), (2, 1));
    }

    #[test]
    fn a_result_acts_on_the_pane_only_in_the_folder_it_was_for() {
        use nekoterm_core::ssh::sftp::RemotePath;
        let op = OpFolder {
            dir: RemotePath::from("/a"),
            epoch: 3,
        };
        assert!(op.is_shown(&RemotePath::from("/a"), 3));
        assert!(!op.is_shown(&RemotePath::from("/b"), 3), "another folder");
        assert!(
            !op.is_shown(&RemotePath::from("/a"), 4),
            "left and came back: not the same visit"
        );
    }

    #[test]
    fn the_delete_dialog_names_what_links_and_odd_items_are() {
        assert!(kind_label(FileType::Symlink).starts_with("Link"));
        assert!(kind_label(FileType::Unknown).contains("unknown"));
        assert!(kind_label(FileType::Other).starts_with("Special"));
        assert_eq!(kind_label(FileType::File), "File");
        assert!(kind_label(FileType::Dir).starts_with("Folder"));
    }

    #[test]
    fn zero_width_and_tag_characters_do_not_pass() {
        for c in [
            '\u{200B}',
            '\u{2066}',
            '\u{FEFF}',
            '\u{E0041}',
            '\u{00AD}',
            '\u{2028}',
        ] {
            let raw = format!("a{c}b");
            let s = safe_name(raw.as_bytes());
            assert!(s.altered, "{c:?}");
            assert!(!s.text.contains(c), "{c:?}");
        }
    }

    #[test]
    fn a_hostile_name_stays_selectable_by_its_real_bytes() {
        let raw = b"x\x1b]0;pwn\x07".to_vec();
        let mut l = Listing::default();
        let g = l.begin(false);
        assert!(l.batch(
            g,
            vec![FileEntry::new(
                raw.clone(),
                FileType::File,
                Some(1),
                Some(1),
                Some(0o644)
            )]
        ));
        l.finish(g, 0);
        let mut sel = Selection::default();
        sel.click(0, Mods::None, &l);
        assert_eq!(sel.names_in_order(&l), vec![raw]);
    }

    #[test]
    fn sorting_puts_folders_first_and_flips_with_the_direction() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![
                e("b.txt", FileType::File, 5, 10),
                e("A.txt", FileType::File, 50, 5),
                e("zdir", FileType::Dir, 0, 1),
                e("c.txt", FileType::File, 500, 20),
            ],
        );
        l.finish(g, 0);
        assert_eq!(
            names(&l),
            ["zdir", "A.txt", "b.txt", "c.txt"],
            "case-folded name order"
        );
        l.set_sort(SortSpec {
            key: SortKey::Name,
            descending: true,
        });
        assert_eq!(
            names(&l),
            ["zdir", "c.txt", "b.txt", "A.txt"],
            "folders stay first"
        );
        l.set_sort(SortSpec {
            key: SortKey::Size,
            descending: true,
        });
        assert_eq!(names(&l), ["zdir", "c.txt", "A.txt", "b.txt"]);
        l.set_sort(SortSpec {
            key: SortKey::Time,
            descending: false,
        });
        assert_eq!(names(&l), ["zdir", "A.txt", "b.txt", "c.txt"]);
    }

    #[test]
    fn a_header_click_flips_or_switches() {
        let s = SortSpec::default();
        assert!(s.toggled(SortKey::Name).descending);
        let t = s.toggled(SortKey::Size);
        assert_eq!((t.key, t.descending), (SortKey::Size, true));
        assert!(!t.toggled(SortKey::Size).descending);
    }

    #[test]
    fn hidden_files_are_filtered_and_counted() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![e(".a", FileType::File, 1, 1), e("b", FileType::File, 1, 1)],
        );
        l.finish(g, 0);
        assert_eq!(names(&l), ["b"]);
        assert_eq!(l.hidden_count(), 1);
        l.set_show_hidden(true);
        assert_eq!(names(&l), [".a", "b"]);
        assert_eq!(l.hidden_count(), 0);
    }

    #[test]
    fn a_listing_that_comes_back_after_the_user_moved_on_is_dropped() {
        let mut l = Listing::default();
        let slow = l.begin(false);
        let fast = l.begin(false);
        assert_ne!(slow, fast);
        assert!(l.batch(fast, vec![e("new", FileType::File, 1, 1)]));
        // The slow one answers late: nothing of it is used.
        assert!(!l.batch(slow, vec![e("old", FileType::File, 1, 1)]));
        assert!(!l.finish(slow, 0), "its end is stale too");
        assert!(!l.fail(slow, "late".into()));
        assert_eq!(names(&l), ["new"]);
        assert_eq!(
            l.state,
            LoadState::Loading,
            "the current listing is still running"
        );
        assert!(l.finish(fast, 0));
        assert_eq!(l.state, LoadState::Done);
        // After it is done nothing more is accepted for it either.
        assert!(!l.batch(fast, vec![e("extra", FileType::File, 1, 1)]));
    }

    #[test]
    fn a_refresh_keeps_the_old_rows_until_the_new_listing_is_complete() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![
                e("one", FileType::File, 1, 1),
                e("two", FileType::File, 1, 1),
            ],
        );
        l.finish(g, 0);
        let g2 = l.begin(true);
        assert_eq!(names(&l), ["one", "two"], "still shown while loading");
        l.batch(
            g2,
            vec![
                e("two", FileType::File, 1, 1),
                e("three", FileType::File, 1, 1),
            ],
        );
        assert_eq!(names(&l), ["one", "two"], "not mixed half way");
        l.finish(g2, 0);
        assert_eq!(names(&l), ["three", "two"]);
        // A failed refresh keeps what was there.
        let g3 = l.begin(true);
        l.fail(g3, "gone".into());
        assert_eq!(names(&l), ["three", "two"]);
        assert!(matches!(l.state, LoadState::Failed(_)));
    }

    #[test]
    fn a_listing_is_cut_at_the_bound_and_says_so() {
        let mut l = Listing::default();
        let g = l.begin(false);
        let big: Vec<FileEntry> = (0..MAX_LISTED + 10)
            .map(|i| e(&format!("f{i}"), FileType::File, 1, 1))
            .collect();
        assert!(l.batch(g, big));
        assert!(l.capped);
        assert!(l.cut_off(g));
        assert_eq!(l.len(), MAX_LISTED);
        assert_eq!(l.state, LoadState::Done);
    }

    #[test]
    fn selection_follows_names_through_a_refresh_and_prunes_what_vanished() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![
                e("a", FileType::File, 1, 1),
                e("b", FileType::File, 1, 1),
                e("c", FileType::File, 1, 1),
            ],
        );
        l.finish(g, 0);
        let mut s = Selection::default();
        s.click(0, Mods::None, &l);
        s.click(2, Mods::Ctrl, &l);
        assert_eq!(s.names_in_order(&l), vec![b"a".to_vec(), b"c".to_vec()]);
        // Refresh: "a" is gone, "d" arrived.
        let g2 = l.begin(true);
        l.batch(
            g2,
            vec![
                e("b", FileType::File, 1, 1),
                e("c", FileType::File, 1, 1),
                e("d", FileType::File, 1, 1),
            ],
        );
        l.finish(g2, 0);
        s.prune(&l);
        assert_eq!(
            s.names_in_order(&l),
            vec![b"c".to_vec()],
            "the vanished entry is not operated on"
        );
        assert_eq!(s.count(), 1);
    }

    #[test]
    fn shift_selects_a_range_and_ctrl_a_everything_drawn() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            (0..6)
                .map(|i| e(&format!("f{i}"), FileType::File, 1, 1))
                .collect(),
        );
        l.finish(g, 0);
        let mut s = Selection::default();
        s.click(1, Mods::None, &l);
        s.click(4, Mods::Shift, &l);
        assert_eq!(s.count(), 4);
        s.click(0, Mods::Shift, &l);
        assert_eq!(s.count(), 2, "the range is from the anchor, not additive");
        s.select_all(&l);
        assert_eq!(s.count(), 6);
        s.move_to(2, false, &l);
        assert_eq!(s.count(), 1);
        s.move_to(4, true, &l);
        assert_eq!(s.count(), 3);
        assert_eq!(s.cursor_row(&l), Some(4));
    }

    #[test]
    fn select_all_skips_hidden_rows_and_operations_only_see_what_is_drawn() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![e(".h", FileType::File, 1, 1), e("v", FileType::File, 1, 1)],
        );
        l.finish(g, 0);
        let mut s = Selection::default();
        s.select_all(&l);
        assert_eq!(s.names_in_order(&l), vec![b"v".to_vec()]);
    }

    #[test]
    fn target_row_handles_explicit_target_ctrl_a_and_deselected_cursor() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![e("a", FileType::File, 1, 1), e("b", FileType::File, 1, 1)],
        );
        l.finish(g, 0);

        let mut s = Selection::default();
        // Select a, then Ctrl-click b (so {a, b} selected, cursor=b). Right-click on a targets a.
        s.click(0, Mods::None, &l);
        s.click(1, Mods::Ctrl, &l);
        assert_eq!(s.target_row(&l, Some(b"a")), Some(0));

        // Ctrl-click b again to deselect b: cursor is on b (deselected), sole selected is a.
        s.click(1, Mods::Ctrl, &l);
        assert_eq!(s.cursor_row(&l), Some(1));
        assert!(!s.is_selected(b"b"));
        assert_eq!(s.target_row(&l, None), Some(0));

        // Ctrl+A on a 1-entry listing (cursor is None) still targets the sole selected entry.
        let mut l1 = Listing::default();
        let g1 = l1.begin(false);
        l1.batch(g1, vec![e("only", FileType::File, 1, 1)]);
        l1.finish(g1, 0);
        let mut s1 = Selection::default();
        s1.select_all(&l1);
        assert_eq!(s1.cursor_row(&l1), None);
        assert_eq!(s1.target_row(&l1, None), Some(0));
    }

    #[test]
    fn type_to_find_matches_prefixes_cycles_and_forgets() {
        let l = {
            let mut l = Listing::default();
            let g = l.begin(false);
            l.batch(
                g,
                ["alpha", "apple", "banana", "Berry", "cherry"]
                    .iter()
                    .map(|n| e(n, FileType::File, 1, 1))
                    .collect(),
            );
            l.finish(g, 0);
            l
        };
        let at = |r: usize| l.at(r).map(FileEntry::fold);
        let t0 = Instant::now();
        let mut tf = TypeFind::default();
        tf.push('b', t0);
        assert_eq!(tf.find(None, l.len(), at), Some(2));
        tf.push('e', t0 + Duration::from_millis(300));
        assert_eq!(
            tf.find(Some(2), l.len(), at),
            Some(3),
            "'be' matches Berry, case-folded"
        );
        // After a pause the buffer starts again.
        tf.push('a', t0 + Duration::from_millis(3000));
        assert_eq!(tf.find(Some(3), l.len(), at), Some(0), "wraps around");
        // The same letter again steps to the next name starting with it.
        tf.push('a', t0 + Duration::from_millis(3200));
        assert_eq!(tf.find(Some(0), l.len(), at), Some(1));
        tf.push('a', t0 + Duration::from_millis(3400));
        assert_eq!(tf.find(Some(1), l.len(), at), Some(0), "cycles");
        tf.push('z', t0 + Duration::from_millis(9000));
        assert_eq!(tf.find(Some(0), l.len(), at), None);
    }

    #[test]
    fn a_navigation_streams_live_after_the_first_batch_and_a_stop_keeps_what_came() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(g, vec![e("old", FileType::File, 1, 1)]);
        l.finish(g, 0);
        let g2 = l.begin(true);
        assert_eq!(names(&l), ["old"]);
        l.batch(g2, vec![e("n1", FileType::File, 1, 1)]);
        assert!(l.promote(g2));
        assert_eq!(names(&l), ["n1"], "the new folder replaces the old rows");
        assert!(!l.promote(g2), "only once");
        l.batch(g2, vec![e("n2", FileType::File, 1, 1)]);
        assert_eq!(names(&l), ["n1", "n2"], "now live");
        assert!(l.stop(g2));
        assert!(l.stopped);
        assert_eq!(l.state, LoadState::Done);
        assert!(!l.promote(g), "a stale generation promotes nothing");
    }

    #[test]
    fn promote_before_first_batch_keeps_old_entries_and_stale_stop_cut_off_do_not_mutate() {
        let mut l = Listing::default();
        let g1 = l.begin(false);
        l.batch(g1, vec![e("old", FileType::File, 1, 1)]);
        l.finish(g1, 0);

        let g2 = l.begin(true);
        assert!(l.is_buffered());
        assert!(
            !l.promote(g2),
            "no rows received yet: promote must not wipe existing entries"
        );
        assert_eq!(names(&l), ["old"]);

        // Stale stop/cut_off for g1 must not flip stopped or capped while g2 is loading.
        assert!(!l.stop(g1));
        assert!(!l.stopped);
        assert!(!l.cut_off(g1));
        assert!(!l.capped);

        l.abandon();
        assert_eq!(names(&l), ["old"]);
        // Calling stop/cut_off when no longer loading must not flip flags either.
        assert!(!l.stop(g2));
        assert!(!l.stopped);
        assert!(!l.cut_off(g2));
        assert!(!l.capped);
    }

    #[test]
    fn a_path_with_control_bytes_is_never_copied_as_it_is() {
        assert_eq!(copyable_path(b"/srv/a b"), ("/srv/a b".to_string(), true));
        let (t, exact) = copyable_path(b"/srv/x\x1b[2Jy\n");
        assert!(!exact);
        assert!(!t.chars().any(char::is_control));
    }

    #[test]
    fn formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1_500), "1.5 KB");
        assert_eq!(format_size(30_000_000), "30 MB");
        assert_eq!(format_mtime(Some(0)), "1970-01-01 00:00");
        assert_eq!(format_mtime(Some(1_700_000_000)), "2023-11-14 22:13");
        assert_eq!(format_mtime(None), "-");
        assert_eq!(format_mode(FileType::Dir, Some(0o755)), "drwxr-xr-x");
        assert_eq!(format_mode(FileType::File, Some(0o4755)), "-rwsr-xr-x");
        assert_eq!(format_mode(FileType::File, Some(0o1666)), "-rw-rw-rwT");
        assert_eq!(format_mode(FileType::Unknown, None), "??????????");
        assert_eq!(format_eta(Some(Duration::from_secs(75))), "1m 15s");
        assert_eq!(format_eta(None), "-");
    }

    #[test]
    fn a_narrow_pane_drops_detail_and_the_name_keeps_room() {
        assert_eq!(Layout::for_width(0.0), Layout::Narrow);
        assert_eq!(Layout::for_width(365.0), Layout::Narrow);
        assert_eq!(Layout::for_width(480.0), Layout::Medium);
        assert_eq!(Layout::for_width(900.0), Layout::Wide);
        for (w, l) in [
            (365.0_f32, Layout::for_width(365.0)),
            (480.0, Layout::for_width(480.0)),
            (700.0, Layout::for_width(700.0)),
        ] {
            // icon, three columns, five gaps, padding: what is left is the name's.
            let fixed = 12.0 + l.size_w() + l.time_w() + l.mode_w() + 30.0 + 12.0;
            assert!(
                w - fixed >= 150.0,
                "{l:?} at {w}: the name has {}",
                w - fixed
            );
        }
        assert_eq!(Layout::Narrow.time_text(Some(1_700_000_000)), "2023-11-14");
        assert_eq!(
            Layout::Medium.mode_text(FileType::File, Some(0o100_644)),
            "0644"
        );
        assert_eq!(
            Layout::Wide.mode_text(FileType::Dir, Some(0o755)),
            "drwxr-xr-x"
        );
    }

    #[test]
    fn new_names_are_one_plain_component() {
        assert!(check_new_name("ok name.txt").is_ok());
        for bad in ["", ".", "..", "a/b", "a\0b", "a\nb"] {
            assert!(check_new_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_new_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn breadcrumbs_keep_the_raw_path_and_show_it_safely() {
        let c = breadcrumbs(b"/srv/a\x1bb/c");
        assert_eq!(c.len(), 4);
        assert_eq!(c[0].1, b"/");
        assert_eq!(c[2].1, b"/srv/a\x1bb");
        assert!(!c[2].0.contains('\x1b'));
        assert_eq!(breadcrumbs(b"/").len(), 1);
    }

    /// Reference model of `safe_name` (one unit per character/byte) to verify fast and slow paths.
    fn reference_safe_name(raw: &[u8]) -> SafeName {
        let unit_of = |c: char| -> (String, bool) {
            if c.is_control() {
                match c as u32 {
                    n @ 0..=0x1f => (format!("\u{27E6}{}\u{27E7}", C0_NAMES[n as usize]), true),
                    0x7f => ("\u{27E6}DEL\u{27E7}".to_string(), true),
                    n => (format!("\u{27E6}U+{n:04X}\u{27E7}"), true),
                }
            } else if is_invisible(c) {
                (format!("\u{27E6}U+{:04X}\u{27E7}", c as u32), true)
            } else {
                (c.to_string(), false)
            }
        };
        let mut units: Vec<String> = Vec::new();
        let mut altered = false;
        let mut all_space = !raw.is_empty();
        let mut rest = raw;
        while !rest.is_empty() {
            let (good, bad_len) = match std::str::from_utf8(rest) {
                Ok(s) => (s, 0),
                Err(e) => {
                    let (ok, tail) = rest.split_at(e.valid_up_to());
                    let n = e.error_len().unwrap_or(tail.len());
                    (std::str::from_utf8(ok).unwrap_or(""), n)
                }
            };
            for c in good.chars() {
                if c != ' ' {
                    all_space = false;
                }
                let (u, changed) = unit_of(c);
                altered |= changed;
                units.push(u);
            }
            if bad_len == 0 {
                break;
            }
            let consumed = good.len();
            for b in &rest[consumed..consumed + bad_len] {
                all_space = false;
                altered = true;
                units.push(format!("\\x{b:02X}"));
            }
            rest = &rest[consumed + bad_len..];
        }
        if all_space {
            altered = true;
            for u in &mut units {
                *u = "\u{27E6}U+0020\u{27E7}".to_string();
            }
        }
        let chars: usize = units.iter().map(|u| u.chars().count()).sum();
        let text = if chars <= MAX_NAME_CHARS {
            units.concat()
        } else {
            altered = true;
            let take = |it: &mut dyn Iterator<Item = &String>, budget: usize| -> Vec<String> {
                let mut got = Vec::new();
                let mut used = 0;
                for u in it {
                    let l = u.chars().count();
                    if used + l > budget {
                        break;
                    }
                    used += l;
                    got.push(u.clone());
                }
                got
            };
            let head = take(&mut units.iter(), ELIDE_HEAD).concat();
            let mut tail = take(&mut units.iter().rev(), ELIDE_TAIL);
            tail.reverse();
            format!("{head}\u{2026}{} ({chars} characters)", tail.concat())
        };
        SafeName { text, altered }
    }

    #[test]
    fn safe_name_fast_path_matches_slow_path_across_edge_cases() {
        let mut cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"a".to_vec(),
            b"plain-file.txt".to_vec(),
            b"UPPER_case 123.tar.gz".to_vec(),
            b" ".to_vec(),
            b"   ".to_vec(),
            b" ".repeat(40),
            b" ".repeat(MAX_NAME_CHARS),
            b" ".repeat(MAX_NAME_CHARS + 1),
            b"a\x00b\x1bc\x7fd\xc2\x85e".to_vec(),
            b"\xff\xfe\xfd".to_vec(),
            b"caf\xe9-\x80-\xe2\x82".to_vec(),
            "caf\u{e9}-\u{65e5}\u{672c}-\u{1F600}.txt"
                .as_bytes()
                .to_vec(),
            "a\u{202E}b\u{200B}c\u{00A0}d\u{E0041}e".as_bytes().to_vec(),
            "x".repeat(MAX_NAME_CHARS).into_bytes(),
            "x".repeat(MAX_NAME_CHARS + 1).into_bytes(),
            "\u{00E9}".repeat(MAX_NAME_CHARS).into_bytes(),
            "\u{00E9}".repeat(MAX_NAME_CHARS + 1).into_bytes(),
        ];
        // Escape units landing right across ELIDE_HEAD (160) and ELIDE_TAIL (80) boundaries.
        let mut head_boundary = "a".repeat(158);
        head_boundary.push('\x1b'); // 5 chars: 158 + 5 > 160, stops before escape
        head_boundary.push_str(&"b".repeat(120));
        cases.push(head_boundary.into_bytes());

        let mut tail_boundary = "a".repeat(200);
        tail_boundary.push('\x1b'); // 5 chars
        tail_boundary.push_str(&"b".repeat(78)); // 78 + 5 > 80, stops after b's
        cases.push(tail_boundary.into_bytes());

        let mut tail_exact = "a".repeat(200);
        tail_exact.push('\x1b'); // 5 chars
        tail_exact.push_str(&"b".repeat(75)); // 75 + 5 == 80
        cases.push(tail_exact.into_bytes());

        let mut non_utf8_long = vec![b'z'; 159];
        non_utf8_long.push(0xFF); // 4 chars: 159 + 4 > 160
        non_utf8_long.extend(vec![b'm'; 100]);
        non_utf8_long.push(0xFE);
        non_utf8_long.extend(vec![b'q'; 76]); // 76 + 4 == 80
        cases.push(non_utf8_long);

        for raw in cases {
            assert_eq!(safe_name(&raw), reference_safe_name(&raw), "{raw:?}");
        }
    }

    #[test]
    fn safe_name_handles_large_all_control_character_name() {
        let raw = vec![0x1b; 4096];
        let got = safe_name(&raw);
        assert!(got.altered);
        let unit = "\u{27E6}ESC\u{27E7}";
        let expected_head = unit.repeat(ELIDE_HEAD / 5);
        let expected_tail = unit.repeat(ELIDE_TAIL / 5);
        assert_eq!(
            got.text,
            format!("{expected_head}\u{2026}{expected_tail} (20480 characters)")
        );
    }

    #[test]
    fn file_entry_compact_shown_and_fold_preserve_semantics() {
        let lower = FileEntry::new(b"readme.md".to_vec(), FileType::File, Some(1), None, None);
        assert_eq!(lower.shown(), "readme.md");
        assert_eq!(lower.fold(), "readme.md");
        assert!(!lower.altered);

        let upper = FileEntry::new(b"Report.TXT".to_vec(), FileType::File, Some(1), None, None);
        assert_eq!(upper.shown(), "Report.TXT");
        assert_eq!(upper.fold(), "report.txt");
        assert!(!upper.altered);

        let unicode_lower = FileEntry::new(
            "caf\u{e9}-\u{65e5}.txt".as_bytes(),
            FileType::File,
            None,
            None,
            None,
        );
        assert_eq!(unicode_lower.shown(), "caf\u{e9}-\u{65e5}.txt");
        assert_eq!(unicode_lower.fold(), "caf\u{e9}-\u{65e5}.txt");
        assert!(!unicode_lower.altered);

        let unicode_title = FileEntry::new(
            "CAF\u{c9}-\u{01C5}.txt".as_bytes(),
            FileType::File,
            None,
            None,
            None,
        );
        assert_eq!(unicode_title.shown(), "CAF\u{c9}-\u{01C5}.txt");
        assert_eq!(unicode_title.fold(), "caf\u{e9}-\u{01C6}.txt");
        assert!(!unicode_title.altered);

        let escaped = FileEntry::new(
            b"a\x1b[31mB\xfe".as_slice(),
            FileType::File,
            None,
            None,
            None,
        );
        assert!(escaped.altered);
        assert_eq!(escaped.shown(), "a\u{27E6}ESC\u{27E7}[31mB\\xFE");
        assert_eq!(escaped.fold(), "a\u{27E6}esc\u{27E7}[31mb\\xfe");

        let empty = FileEntry::new(b"".as_slice(), FileType::File, None, None, None);
        assert_eq!(empty.shown(), "");
        assert_eq!(empty.fold(), "");
        assert!(!empty.altered);
    }

    #[test]
    fn selection_visible_count_cache_invalidates_across_mutations_and_listings() {
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![
                e(".dot", FileType::File, 1, 1),
                e("alpha", FileType::File, 1, 1),
                e("beta", FileType::File, 1, 1),
                e("gamma", FileType::File, 1, 1),
            ],
        );
        l.finish(g, 0);

        let mut s = Selection::default();
        assert_eq!(s.visible_count(&l), 0);

        s.click(0, Mods::None, &l); // alpha
        assert_eq!(s.visible_count(&l), 1);
        assert_eq!(s.visible_count(&l), 1); // cached hit

        s.click(2, Mods::Ctrl, &l); // alpha, gamma
        assert_eq!(s.visible_count(&l), 2);
        let ordered: Vec<&[u8]> = s
            .entries_in_order(&l)
            .into_iter()
            .map(|x| x.raw.as_ref())
            .collect();
        assert_eq!(ordered, vec![b"alpha".as_slice(), b"gamma".as_slice()]);

        // Filter hides gamma -> visible_count drops via Listing revision bump.
        l.set_filter("al");
        assert_eq!(s.visible_count(&l), 1);
        l.set_filter("");
        assert_eq!(s.visible_count(&l), 2);

        // Select all with hidden shown, then hide dot files.
        l.set_show_hidden(true);
        s.select_all(&l);
        assert_eq!(s.visible_count(&l), 4);
        l.set_show_hidden(false);
        assert_eq!(s.visible_count(&l), 3);

        // Streaming batch into live listing updates visible_count when a selected name arrives.
        let g2 = l.begin(false);
        assert_eq!(s.visible_count(&l), 0);
        l.batch(g2, vec![e("alpha", FileType::File, 1, 1)]);
        assert_eq!(s.visible_count(&l), 1);
        l.finish(g2, 0);

        // Distinct Listing instance must never hit stale cache from `l`.
        let mut other = Listing::default();
        let g3 = other.begin(false);
        other.batch(
            g3,
            vec![
                e("alpha", FileType::File, 1, 1),
                e("beta", FileType::File, 1, 1),
            ],
        );
        other.finish(g3, 0);
        assert_eq!(s.visible_count(&other), 2);

        s.prune(&l);
        assert_eq!(s.visible_count(&l), 1);
        s.clear();
        assert_eq!(s.visible_count(&l), 0);
    }

    #[test]
    fn incremental_batch_merge_matches_full_rebuild_order() {
        let sample = vec![
            e("z.txt", FileType::File, 10, 50),
            e(".hidden", FileType::File, 5, 100),
            e("dir_b", FileType::Dir, 0, 20),
            e("Alpha.txt", FileType::File, 100, 10),
            e("dir_a", FileType::Dir, 0, 30),
            e("beta.txt", FileType::File, 10, 50),
            e("dup.txt", FileType::File, 1, 1),
            e(".dir_h", FileType::Dir, 0, 5),
            e("dup.txt", FileType::File, 1, 1),
            e("gamma.log", FileType::File, 500, 5),
            e("delta.txt", FileType::File, 50, 99),
        ];

        let sorts = [
            SortSpec {
                key: SortKey::Name,
                descending: false,
            },
            SortSpec {
                key: SortKey::Name,
                descending: true,
            },
            SortSpec {
                key: SortKey::Size,
                descending: false,
            },
            SortSpec {
                key: SortKey::Size,
                descending: true,
            },
            SortSpec {
                key: SortKey::Time,
                descending: false,
            },
            SortSpec {
                key: SortKey::Time,
                descending: true,
            },
        ];

        for sort in sorts {
            for show_hidden in [false, true] {
                for filter in ["", "a", "txt"] {
                    let mut streamed = Listing::default();
                    streamed.set_sort(sort);
                    streamed.set_show_hidden(show_hidden);
                    streamed.set_filter(filter);
                    let g = streamed.begin(false);
                    for chunk in sample.chunks(2) {
                        assert!(streamed.batch(g, chunk.to_vec()));
                    }

                    let mut full = Listing::default();
                    full.set_sort(sort);
                    full.set_show_hidden(show_hidden);
                    full.set_filter(filter);
                    let g2 = full.begin(true);
                    assert!(full.batch(g2, sample.clone()));
                    assert!(full.finish(g2, 0));

                    assert_eq!(
                        names(&streamed),
                        names(&full),
                        "sort={sort:?} hidden={show_hidden} filter={filter:?}"
                    );
                    assert_eq!(streamed.hidden_count(), full.hidden_count());
                }
            }
        }
    }

    #[test]
    fn check_symlink_target_accepts_relative_and_absolute_and_rejects_bad_inputs() {
        assert!(check_symlink_target("file.txt").is_ok());
        assert!(check_symlink_target("../releases/v2").is_ok());
        assert!(check_symlink_target("/var/log/app.log").is_ok());
        assert!(check_symlink_target("./sub/dir/../file").is_ok());
        assert!(check_symlink_target(&"a".repeat(4096)).is_ok());

        assert!(check_symlink_target("").is_err());
        assert!(check_symlink_target("   \t ").is_err());
        assert!(check_symlink_target("a\0b").is_err());
        assert!(check_symlink_target("a\nb").is_err());
        assert!(check_symlink_target("a\x1bb").is_err());
        assert!(check_symlink_target(&"a".repeat(4097)).is_err());
    }
}
