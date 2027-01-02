//! Strictly bounded bitmap cache for `MS-RDPEGFX` (`SMALL_CACHE`: 16 MiB, 4096 slots).

use super::GfxError;
use std::collections::HashMap;

/// Maximum number of bitmap cache slots (`SMALL_CACHE` promise, MS-RDPEGFX §3.3.1.4).
pub const MAX_CACHE_SLOTS: usize = 4096;
/// Maximum total cached bitmap bytes (`SMALL_CACHE` promise: 16 MiB).
pub const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// A single cached top-down BGRA bitmap entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub key: u64,
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
}

/// Bounded `MS-RDPEGFX` bitmap cache.
#[derive(Debug, Default)]
pub struct BitmapCache {
    slots: HashMap<u16, CacheEntry>,
    total_bytes: usize,
}

impl BitmapCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Insert or replace `slot`, enforcing both [`MAX_CACHE_SLOTS`] and [`MAX_CACHE_BYTES`]
    /// without mutating existing state on failure.
    pub fn insert(&mut self, slot: u16, entry: CacheEntry) -> Result<(), GfxError> {
        if usize::from(slot) > MAX_CACHE_SLOTS {
            return Err(GfxError::Limit("bitmap cache slot index exceeds 4096"));
        }
        let existing_bytes = self.slots.get(&slot).map_or(0, |e| e.pixels.len());
        if !self.slots.contains_key(&slot) && self.slots.len() >= MAX_CACHE_SLOTS {
            return Err(GfxError::Limit("bitmap cache slot limit (4096) exceeded"));
        }
        let new_bytes = entry.pixels.len();
        let next_total = self
            .total_bytes
            .saturating_sub(existing_bytes)
            .checked_add(new_bytes)
            .filter(|&n| n <= MAX_CACHE_BYTES)
            .ok_or(GfxError::Limit("bitmap cache byte limit (16 MiB) exceeded"))?;

        self.slots.insert(slot, entry);
        self.total_bytes = next_total;
        Ok(())
    }

    pub fn get(&self, slot: u16) -> Result<&CacheEntry, GfxError> {
        self.slots
            .get(&slot)
            .ok_or_else(|| GfxError::Protocol(format!("bitmap cache miss on slot {slot}")))
    }

    pub fn evict(&mut self, slot: u16) {
        if let Some(removed) = self.slots.remove(&slot) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.pixels.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_existing_zero_byte_slot_at_capacity_succeeds() {
        let mut cache = BitmapCache::new();
        for slot in 1..=MAX_CACHE_SLOTS as u16 {
            cache
                .insert(
                    slot,
                    CacheEntry {
                        key: u64::from(slot),
                        width: 0,
                        height: 0,
                        pixels: Vec::new(),
                    },
                )
                .unwrap();
        }
        assert_eq!(cache.len(), MAX_CACHE_SLOTS);
        // Replacing an existing slot (even if it held 0 bytes) must not trip the slot cap.
        cache
            .insert(
                1,
                CacheEntry {
                    key: 99,
                    width: 1,
                    height: 1,
                    pixels: vec![1, 2, 3, 4],
                },
            )
            .unwrap();
        assert_eq!(cache.len(), MAX_CACHE_SLOTS);
        assert_eq!(cache.total_bytes(), 4);

        // Inserting a brand-new slot at capacity still fails.
        assert!(matches!(
            cache.insert(
                0,
                CacheEntry {
                    key: 100,
                    width: 1,
                    height: 1,
                    pixels: vec![1, 2, 3, 4],
                },
            ),
            Err(GfxError::Limit(_))
        ));
    }
}
