//! The app's own diagnostic lines, kept in memory for the problem report.
//!
//! One seam: this module defines a crate-wide `eprintln!` (declared first in `main.rs` with
//! `#[macro_use]`, so it shadows the standard one in every module after it). It prints to stderr
//! exactly as before and also pushes the same line into a small bounded ring buffer. Nothing is
//! written to disk and nothing leaves the process; the problem report reads the last lines,
//! redacts them (`report::redact`) and shows them before anything is copied.
//!
//! Rule (CLAUDE.md): secrets never reach logs. This buffer adds no new place for them, and the
//! report redacts again anyway. Session logs and terminal contents never pass through here.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, OnceLock};

/// Lines kept. The report shows the last 200.
pub const CAPACITY: usize = 500;
/// Characters kept of one line (the rest is dropped and marked).
pub const MAX_LINE_CHARS: usize = 400;

/// A bounded list of recent lines: the oldest line goes when it is full.
pub struct Ring {
    lines: VecDeque<String>,
    cap: usize,
}

impl Ring {
    pub fn new(cap: usize) -> Ring {
        Ring {
            lines: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// Add `text` (one entry per line it holds; control characters become spaces; a line over
    /// [`MAX_LINE_CHARS`] is cut and marked).
    pub fn push(&mut self, text: &str) {
        for line in text.lines() {
            let mut clean: String = line
                .chars()
                .take(MAX_LINE_CHARS)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            if line.chars().count() > MAX_LINE_CHARS {
                clean.push('…');
            }
            if self.lines.len() == self.cap {
                self.lines.pop_front();
            }
            self.lines.push_back(clean);
        }
    }

    /// The last `n` lines, oldest first.
    pub fn last(&self, n: usize) -> Vec<String> {
        let skip = self.lines.len().saturating_sub(n);
        self.lines.iter().skip(skip).cloned().collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lines.len()
    }
}

fn global() -> &'static Mutex<Ring> {
    static RING: OnceLock<Mutex<Ring>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(Ring::new(CAPACITY)))
}

/// What the shadowing `eprintln!` calls: stderr as before, then the ring.
pub fn emit(args: fmt::Arguments<'_>) {
    let text = args.to_string();
    std::eprintln!("{text}");
    let mut r = global().lock().unwrap_or_else(|e| e.into_inner());
    r.push(&text);
}

/// The last `n` recorded lines, oldest first.
pub fn recent(n: usize) -> Vec<String> {
    global().lock().unwrap_or_else(|e| e.into_inner()).last(n)
}

macro_rules! eprintln {
    () => {
        $crate::diag_log::emit(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::diag_log::emit(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_only_the_newest_lines() {
        let mut r = Ring::new(3);
        for i in 0..10 {
            r.push(&format!("line {i}"));
        }
        assert_eq!(r.len(), 3);
        assert_eq!(r.last(10), vec!["line 7", "line 8", "line 9"]);
        assert_eq!(r.last(2), vec!["line 8", "line 9"]);
        assert!(r.last(0).is_empty());
    }

    #[test]
    fn multi_line_text_is_split_and_counted_per_line() {
        let mut r = Ring::new(2);
        r.push("a\nb\nc");
        assert_eq!(r.last(5), vec!["b", "c"]);
    }

    #[test]
    fn long_lines_are_cut_and_controls_removed() {
        let mut r = Ring::new(2);
        r.push(&format!("x\u{1b}[31m{}", "y".repeat(MAX_LINE_CHARS * 3)));
        let l = &r.last(1)[0];
        assert!(l.chars().count() <= MAX_LINE_CHARS + 1);
        assert!(l.ends_with('…'));
        assert!(!l.contains('\u{1b}'));
    }

    #[test]
    fn emit_records_into_the_global_ring() {
        emit(format_args!("nekoterm: ring test {}", 42));
        assert!(
            recent(CAPACITY)
                .iter()
                .any(|l| l == "nekoterm: ring test 42")
        );
        // The macro shadows the standard one in this crate.
        eprintln!("nekoterm: macro test {}", 7);
        assert!(
            recent(CAPACITY)
                .iter()
                .any(|l| l == "nekoterm: macro test 7")
        );
    }
}
