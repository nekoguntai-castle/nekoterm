//! Bounded, zero-per-row-allocation wire byte ring buffer for serial Hex / ASCII inspection.
//!
//! Captured bytes stay strictly in RAM (never persisted to disk or SQLite) and are rendered with
//! strictly printable ASCII (`0x20..=0x7E`) or `.` so untrusted device bytes can never spoof
//! layout, control characters, or bidirectional text.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Maximum number of 16-byte rows retained in RAM (512 KiB of wire payload, ~1.3 MiB total).
pub const MAX_HEX_ROWS: usize = 32_768;

/// Maximum bytes copied to clipboard by [`HexTap::copy_hex`] when caller passes a large limit.
pub const DEFAULT_COPY_HEX_CAP: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireDir {
    Rx,
    Tx,
}

impl WireDir {
    pub fn label(self) -> &'static str {
        match self {
            WireDir::Rx => "RX",
            WireDir::Tx => "TX",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HexFilter {
    #[default]
    All,
    Rx,
    Tx,
}

impl HexFilter {
    pub fn matches(self, dir: WireDir) -> bool {
        match self {
            HexFilter::All => true,
            HexFilter::Rx => dir == WireDir::Rx,
            HexFilter::Tx => dir == WireDir::Tx,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HexFilter::All => "All",
            HexFilter::Rx => "RX",
            HexFilter::Tx => "TX",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HexRow {
    /// Cumulative wire byte offset when this row began (never resets on eviction).
    pub offset: u64,
    pub dir: WireDir,
    /// Number of valid bytes in `bytes` (`1..=16`).
    pub len: u8,
    /// Inline fixed-size storage: zero per-row heap allocations.
    pub bytes: [u8; 16],
    /// Milliseconds elapsed since session start when this row started.
    pub at_ms: u64,
}

struct TapInner {
    rows: VecDeque<HexRow>,
    rx_rows: usize,
    tx_rows: usize,
    next_offset: u64,
}

/// Thread-safe bounded ring buffer capturing raw wire TX and RX bytes for a serial session.
pub struct HexTap {
    started: Instant,
    generation: AtomicU64,
    max_rows: usize,
    inner: Mutex<TapInner>,
}

impl Default for HexTap {
    fn default() -> Self {
        Self::new()
    }
}

impl HexTap {
    pub fn new() -> Self {
        Self::with_cap(MAX_HEX_ROWS)
    }

    pub(crate) fn with_cap(max_rows: usize) -> Self {
        let cap = max_rows.max(1);
        HexTap {
            started: Instant::now(),
            generation: AtomicU64::new(0),
            max_rows: cap,
            inner: Mutex::new(TapInner {
                rows: VecDeque::new(),
                rx_rows: 0,
                tx_rows: 0,
                next_offset: 0,
            }),
        }
    }

    /// Monotonic counter incremented on every push or clear.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Total number of rows currently buffered (unfiltered).
    pub fn len(&self) -> usize {
        self.lock().rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of rows matching `filter` (O(1)).
    pub fn filtered_len(&self, filter: HexFilter) -> usize {
        let g = self.lock();
        match filter {
            HexFilter::All => g.rows.len(),
            HexFilter::Rx => g.rx_rows,
            HexFilter::Tx => g.tx_rows,
        }
    }

    /// Append raw wire bytes. Coalesces into the tail row when `tail.dir == dir && tail.len < 16`;
    /// direction switches always start a fresh row so request/response frames stay visually clear.
    pub fn push(&self, dir: WireDir, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let at_ms = self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        self.push_at(dir, data, at_ms);
    }

    pub(crate) fn push_at(&self, dir: WireDir, mut data: &[u8], at_ms: u64) {
        if data.is_empty() {
            return;
        }
        let mut g = self.lock();
        while !data.is_empty() {
            if let Some(tail) = g.rows.back_mut()
                && tail.dir == dir
                && usize::from(tail.len) < 16
            {
                let cur = usize::from(tail.len);
                let take = (16 - cur).min(data.len());
                tail.bytes[cur..cur + take].copy_from_slice(&data[..take]);
                tail.len = (cur + take) as u8;
                g.next_offset = g.next_offset.saturating_add(take as u64);
                data = &data[take..];
                continue;
            }
            let take = data.len().min(16);
            let mut bytes = [0u8; 16];
            bytes[..take].copy_from_slice(&data[..take]);
            let row = HexRow {
                offset: g.next_offset,
                dir,
                len: take as u8,
                bytes,
                at_ms,
            };
            g.next_offset = g.next_offset.saturating_add(take as u64);
            if g.rows.len() >= self.max_rows
                && let Some(evicted) = g.rows.pop_front()
            {
                match evicted.dir {
                    WireDir::Rx => g.rx_rows = g.rx_rows.saturating_sub(1),
                    WireDir::Tx => g.tx_rows = g.tx_rows.saturating_sub(1),
                }
            }
            match row.dir {
                WireDir::Rx => g.rx_rows = g.rx_rows.saturating_add(1),
                WireDir::Tx => g.tx_rows = g.tx_rows.saturating_add(1),
            }
            g.rows.push_back(row);
            data = &data[take..];
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Snapshot `range` of rows matching `filter` for virtualized rendering.
    pub fn snapshot_range(&self, range: Range<usize>, filter: HexFilter) -> Vec<HexRow> {
        if range.is_empty() {
            return Vec::new();
        }
        let g = self.lock();
        match filter {
            HexFilter::All => {
                let start = range.start.min(g.rows.len());
                let end = range.end.min(g.rows.len());
                g.rows.range(start..end).copied().collect()
            }
            _ => g
                .rows
                .iter()
                .filter(|r| filter.matches(r.dir))
                .skip(range.start)
                .take(range.end.saturating_sub(range.start))
                .copied()
                .collect(),
        }
    }

    /// Drop all buffered rows. Offsets keep advancing monotonically so cleared views stay clear.
    pub fn clear(&self) {
        let mut g = self.lock();
        if !g.rows.is_empty() {
            g.rows.clear();
            g.rx_rows = 0;
            g.tx_rows = 0;
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    /// Format buffered rows (matching `filter`, up to `max_bytes` of output text) for clipboard copy.
    pub fn copy_hex(&self, filter: HexFilter, max_bytes: usize) -> String {
        let g = self.lock();
        let cap = max_bytes.min(DEFAULT_COPY_HEX_CAP);
        let mut out = String::new();
        for row in g.rows.iter().filter(|r| filter.matches(r.dir)) {
            let line = format_hex_row(row);
            let extra = line.len() + usize::from(!out.is_empty());
            if out.len() + extra > cap {
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&line);
        }
        out
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TapInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Format a single `HexRow` into a fixed-width monospace dump line:
/// `RX 00000010  48 65 6C 6C 6F 20 57 6F  72 6C 64 21              |Hello World!    |`
///
/// The ASCII column strictly emits `0x20..=0x7E` or `.`, preventing any control, ANSI, zero-width,
/// or BiDi spoofing from untrusted serial bytes.
pub fn format_hex_row(row: &HexRow) -> String {
    let len = usize::from(row.len).min(16);
    let mut out = String::with_capacity(82);
    use std::fmt::Write as _;
    let _ = write!(out, "{} {:08X}  ", row.dir.label(), row.offset);
    for i in 0..16 {
        if i == 8 {
            out.push(' ');
        }
        if i < len {
            let _ = write!(out, "{:02X} ", row.bytes[i]);
        } else {
            out.push_str("   ");
        }
    }
    out.push(' ');
    out.push('|');
    for i in 0..16 {
        if i < len {
            let b = row.bytes[i];
            if (0x20..=0x7E).contains(&b) {
                out.push(b as char);
            } else {
                out.push('.');
            }
        } else {
            out.push(' ');
        }
    }
    out.push('|');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_consecutive_same_direction_into_16_byte_rows() {
        let tap = HexTap::new();
        tap.push_at(WireDir::Rx, b"abc", 10);
        tap.push_at(WireDir::Rx, b"defgh", 20);
        tap.push_at(WireDir::Rx, b"123456789012", 30);

        assert_eq!(tap.len(), 2);
        let rows = tap.snapshot_range(0..2, HexFilter::All);
        assert_eq!(rows[0].offset, 0);
        assert_eq!(rows[0].dir, WireDir::Rx);
        assert_eq!(rows[0].len, 16);
        assert_eq!(&rows[0].bytes[..16], b"abcdefgh12345678");
        assert_eq!(rows[0].at_ms, 10);

        assert_eq!(rows[1].offset, 16);
        assert_eq!(rows[1].dir, WireDir::Rx);
        assert_eq!(rows[1].len, 4);
        assert_eq!(&rows[1].bytes[..4], b"9012");
        assert_eq!(rows[1].at_ms, 30);
    }

    #[test]
    fn direction_change_starts_new_row_and_filter_works() {
        let tap = HexTap::new();
        tap.push_at(WireDir::Tx, b"AT\r", 1);
        tap.push_at(WireDir::Rx, b"OK\r\n", 2);
        tap.push_at(WireDir::Tx, b"ATI\r", 3);

        assert_eq!(tap.len(), 3);
        assert_eq!(tap.filtered_len(HexFilter::All), 3);
        assert_eq!(tap.filtered_len(HexFilter::Tx), 2);
        assert_eq!(tap.filtered_len(HexFilter::Rx), 1);

        let rx = tap.snapshot_range(0..5, HexFilter::Rx);
        assert_eq!(rx.len(), 1);
        assert_eq!(rx[0].dir, WireDir::Rx);
        assert_eq!(rx[0].offset, 3);
        assert_eq!(&rx[0].bytes[..4], b"OK\r\n");

        let tx = tap.snapshot_range(0..5, HexFilter::Tx);
        assert_eq!(tx.len(), 2);
        assert_eq!(&tx[0].bytes[..3], b"AT\r");
        assert_eq!(&tx[1].bytes[..4], b"ATI\r");
    }

    #[test]
    fn ring_evicts_oldest_at_cap_and_preserves_monotonic_offsets() {
        let tap = HexTap::with_cap(4);
        for i in 0..10u8 {
            let buf = [i; 16];
            tap.push_at(WireDir::Rx, &buf, u64::from(i));
        }
        assert_eq!(tap.len(), 4);
        let rows = tap.snapshot_range(0..4, HexFilter::All);
        assert_eq!(rows[0].offset, 6 * 16);
        assert_eq!(rows[0].bytes[0], 6);
        assert_eq!(rows[3].offset, 9 * 16);
        assert_eq!(rows[3].bytes[0], 9);

        let gen_before = tap.generation();
        tap.clear();
        assert_eq!(tap.len(), 0);
        assert_eq!(tap.filtered_len(HexFilter::Rx), 0);
        assert_eq!(tap.filtered_len(HexFilter::Tx), 0);
        assert!(tap.generation() > gen_before);
    }

    #[test]
    fn filtered_len_stays_exact_across_mixed_evictions_and_clear() {
        let tap = HexTap::with_cap(4);
        // Push 6 alternating rows (TX, RX, TX, RX, TX, RX); oldest 2 (TX, RX) evict.
        for i in 0..6u64 {
            let dir = if i.is_multiple_of(2) {
                WireDir::Tx
            } else {
                WireDir::Rx
            };
            tap.push_at(dir, &[i as u8], i);
        }
        assert_eq!(tap.filtered_len(HexFilter::All), 4);
        assert_eq!(tap.filtered_len(HexFilter::Tx), 2);
        assert_eq!(tap.filtered_len(HexFilter::Rx), 2);

        // Push 3 more RX rows -> evicts 3 oldest (TX, RX, TX), leaving [RX, RX, RX, RX] (wait:
        // consecutive RX coalesces into 1 row, so push 16-byte RX rows to force new rows!).
        for i in 0..3u64 {
            tap.push_at(WireDir::Rx, &[0xAA; 16], 10 + i);
        }
        // Row at index 3 was 1-byte RX, so first 15 bytes filled it and 1 byte spilled into a new row,
        // and the next two 16-byte pushes created 2 more rows -> 3 evictions total!
        let all = tap.snapshot_range(0..10, HexFilter::All);
        let expected_rx = all.iter().filter(|r| r.dir == WireDir::Rx).count();
        let expected_tx = all.iter().filter(|r| r.dir == WireDir::Tx).count();
        assert_eq!(tap.filtered_len(HexFilter::Rx), expected_rx);
        assert_eq!(tap.filtered_len(HexFilter::Tx), expected_tx);
        assert_eq!(tap.filtered_len(HexFilter::All), all.len());

        tap.clear();
        assert_eq!(tap.filtered_len(HexFilter::All), 0);
        assert_eq!(tap.filtered_len(HexFilter::Rx), 0);
        assert_eq!(tap.filtered_len(HexFilter::Tx), 0);
    }

    #[test]
    fn ascii_column_replaces_control_bidi_and_non_ascii_with_dots() {
        // Includes NUL, ESC, BEL, DEL, high bytes, and UTF-8 RLO (U+202E = E2 80 AE).
        let payload: [u8; 16] = [
            0x00, 0x1B, 0x07, b'A', b' ', b'~', 0x7F, 0x80, 0xE2, 0x80, 0xAE, b'z', 0xFF, 0x0D,
            0x0A, b'0',
        ];
        let row = HexRow {
            offset: 0x20,
            dir: WireDir::Rx,
            len: 16,
            bytes: payload,
            at_ms: 0,
        };
        let line = format_hex_row(&row);
        assert!(
            line.starts_with("RX 00000020  00 1B 07 41 20 7E 7F 80  E2 80 AE 7A FF 0D 0A 30  |")
        );
        assert!(line.ends_with("|...A ~.....z...0|"), "{line}");
        assert!(
            line.chars().all(|c| (0x20..=0x7E).contains(&(c as u32))),
            "every character must be strictly printable ASCII: {line:?}"
        );
    }
}
