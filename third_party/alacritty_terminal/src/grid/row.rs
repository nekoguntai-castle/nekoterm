//! Defines the Row type which makes up lines in the grid.

use std::cmp::{max, min};
use std::ops::{Index, IndexMut, Range, RangeFrom, RangeFull, RangeTo, RangeToInclusive};
use std::{ptr, slice};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::grid::GridCell;
use crate::index::Column;
use crate::term::cell::ResetDiscriminant;

/// A row in the grid.
#[derive(Default, Clone, Debug)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Row<T> {
    inner: Vec<T>,

    /// Maximum number of occupied entries.
    ///
    /// This is the upper bound on the number of elements in the row, which have been modified
    /// since the last reset. All cells after this point are guaranteed to be equal.
    pub(crate) occ: usize,
}

impl<T: PartialEq + GridCell> PartialEq for Row<T> {
    fn eq(&self, other: &Self) -> bool {
        let min_len = min(self.inner.len(), other.inner.len());
        if self.inner[..min_len] != other.inner[..min_len] {
            return false;
        }
        let default = T::default_cell();
        self.inner[min_len..].iter().all(|c| c == default)
            && other.inner[min_len..].iter().all(|c| c == default)
    }
}

impl<T: Default> Row<T> {
    /// NekoTerm patch: the most cells a row may be grown to (the widest terminal is far below
    /// this). A larger index is a caller bug and panics with a clear message; without the cap it
    /// would be an allocation failure or an overflow.
    const MAX_GROWN_CELLS: usize = 1 << 16;

    /// NekoTerm patch: make sure the row has at least `len` cells; a compacted history row is
    /// shorter than the grid is wide, and the cells it lost are default cells.
    #[inline]
    fn grow_to(&mut self, len: usize) {
        assert!(
            len <= Self::MAX_GROWN_CELLS,
            "row index {len} is past the largest supported row ({} cells)",
            Self::MAX_GROWN_CELLS
        );
        if self.inner.len() < len {
            self.inner.resize_with(len, T::default);
        }
    }

    /// Create a new terminal row.
    ///
    /// Ideally the `template` should be `Copy` in all performance sensitive scenarios.
    pub fn new(columns: usize) -> Row<T> {
        debug_assert!(columns >= 1);

        let mut inner: Vec<T> = Vec::with_capacity(columns);

        // This is a slightly optimized version of `std::vec::Vec::resize`.
        unsafe {
            let mut ptr = inner.as_mut_ptr();

            for _ in 1..columns {
                ptr::write(ptr, T::default());
                ptr = ptr.offset(1);
            }
            ptr::write(ptr, T::default());

            inner.set_len(columns);
        }

        Row { inner, occ: 0 }
    }

    /// Increase the number of columns in the row.
    #[inline]
    pub fn grow(&mut self, columns: usize) {
        if self.inner.len() >= columns {
            return;
        }

        self.inner.resize_with(columns, T::default);
    }

    /// Reduce the number of columns in the row.
    ///
    /// This will return all non-empty cells that were removed.
    pub fn shrink(&mut self, columns: usize) -> Option<Vec<T>>
    where
        T: GridCell,
    {
        if self.inner.len() <= columns {
            return None;
        }

        // Split off cells for a new row.
        let mut new_row = self.inner.split_off(columns);
        let index = new_row.iter().rposition(|c| !c.is_empty()).map_or(0, |i| i + 1);
        new_row.truncate(index);

        self.occ = min(self.occ, columns);

        if new_row.is_empty() { None } else { Some(new_row) }
    }

    /// Reset all cells in the row to the `template` cell.
    #[inline]
    pub fn reset<D>(&mut self, template: &T)
    where
        T: ResetDiscriminant<D> + GridCell,
        D: PartialEq,
    {
        let len = self.inner.len();
        if len == 0 {
            self.occ = 0;
            return;
        }

        // Mark all cells as dirty if template cell changed.
        if self.inner[len - 1].discriminant() != template.discriminant() {
            self.occ = len;
        }

        // Reset every dirty cell in the row.
        for item in &mut self.inner[0..self.occ] {
            item.reset(template);
        }

        self.occ = 0;
    }

    /// NekoTerm patch: reset all cells to `template` and ensure the row has `columns` cells
    /// (used when a compacted scrollback row is recycled into the visible viewport).
    #[inline]
    pub fn reset_to_len<D>(&mut self, columns: usize, template: &T)
    where
        T: ResetDiscriminant<D> + GridCell,
        D: PartialEq,
    {
        if self.inner.len() == columns {
            self.reset(template);
            return;
        }

        self.occ = min(self.occ, self.inner.len());
        self.reset(template);
        if self.inner.len() < columns {
            self.inner.resize_with(columns, || {
                let mut cell = T::default();
                cell.reset(template);
                cell
            });
        } else {
            self.inner.truncate(columns);
        }
        self.occ = 0;
    }
}

#[allow(clippy::len_without_is_empty)]
impl<T> Row<T> {
    #[inline]
    pub fn from_vec(vec: Vec<T>, occ: usize) -> Row<T> {
        Row { inner: vec, occ }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    #[inline]
    pub fn last(&self) -> Option<&T> {
        self.inner.last()
    }

    #[inline]
    pub fn last_mut(&mut self) -> Option<&mut T> {
        self.occ = self.inner.len();
        self.inner.last_mut()
    }

    #[inline]
    pub fn append(&mut self, vec: &mut Vec<T>)
    where
        T: GridCell,
    {
        self.occ += vec.len();
        self.inner.append(vec);
    }

    #[inline]
    pub fn append_front(&mut self, mut vec: Vec<T>) {
        self.occ += vec.len();

        vec.append(&mut self.inner);
        self.inner = vec;
    }

    /// Check if all cells in the row are empty.
    #[inline]
    pub fn is_clear(&self) -> bool
    where
        T: GridCell,
    {
        self.inner.iter().all(GridCell::is_empty)
    }

    #[inline]
    pub(crate) fn capacity_bytes(&self, cell_size: usize) -> usize {
        self.inner.capacity() * cell_size
    }

    /// NekoTerm patch: compact trailing default cells from a scrollback row, returning the
    /// approximate number of heap bytes freed.
    pub fn compact(&mut self) -> usize
    where
        T: GridCell + PartialEq,
    {
        let old_cap = self.inner.capacity();
        if old_cap == 0 {
            return 0;
        }

        let default = T::default_cell();
        let len = self.inner.len();
        if self.inner.last().is_some_and(|c| c != default)
            && (len * 4 > old_cap * 3 || old_cap - len < 16)
        {
            return 0;
        }

        let mut used = len;
        while used > 0 && &self.inner[used - 1] == default {
            used -= 1;
        }

        let cell_size = std::mem::size_of::<T>();
        if used == 0 {
            self.inner = Vec::new();
            self.occ = 0;
            return old_cap * cell_size;
        }

        if used * 4 <= old_cap * 3 && old_cap - used >= 16 {
            self.inner.truncate(used);
            self.inner.shrink_to_fit();
            self.occ = min(self.occ, used);
            return old_cap.saturating_sub(self.inner.capacity()) * cell_size;
        }

        if used < len {
            self.inner.truncate(used);
            self.occ = min(self.occ, used);
        }

        0
    }

    #[inline]
    pub fn front_split_off(&mut self, at: usize) -> Vec<T> {
        self.occ = self.occ.saturating_sub(at);

        let mut split = self.inner.split_off(at);
        std::mem::swap(&mut split, &mut self.inner);
        split
    }
}

impl<'a, T> IntoIterator for &'a Row<T> {
    type IntoIter = slice::Iter<'a, T>;
    type Item = &'a T;

    #[inline]
    fn into_iter(self) -> slice::Iter<'a, T> {
        self.inner.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Row<T> {
    type IntoIter = slice::IterMut<'a, T>;
    type Item = &'a mut T;

    #[inline]
    fn into_iter(self) -> slice::IterMut<'a, T> {
        self.occ = self.len();
        self.inner.iter_mut()
    }
}

impl<T: GridCell> Index<Column> for Row<T> {
    type Output = T;

    #[inline]
    fn index(&self, index: Column) -> &T {
        match self.inner.get(index.0) {
            Some(cell) => cell,
            None => T::default_cell(),
        }
    }
}

impl<T: GridCell + Default> IndexMut<Column> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: Column) -> &mut T {
        self.grow_to(index.0.saturating_add(1));
        self.occ = max(self.occ, *index + 1);
        &mut self.inner[index.0]
    }
}

impl<T> Index<Range<Column>> for Row<T> {
    type Output = [T];

    /// NekoTerm patch: cells past the end of a compacted row are default cells; the slice stops
    /// at the stored ones.
    #[inline]
    fn index(&self, index: Range<Column>) -> &[T] {
        let end = min(index.end.0, self.inner.len());
        let start = min(index.start.0, end);
        &self.inner[start..end]
    }
}

impl<T: Default> IndexMut<Range<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: Range<Column>) -> &mut [T] {
        self.grow_to(index.end.0);
        self.occ = max(self.occ, *index.end);
        &mut self.inner[(index.start.0)..(index.end.0)]
    }
}

impl<T> Index<RangeTo<Column>> for Row<T> {
    type Output = [T];

    /// NekoTerm patch: see `Index<Range<Column>>`.
    #[inline]
    fn index(&self, index: RangeTo<Column>) -> &[T] {
        &self.inner[..min(index.end.0, self.inner.len())]
    }
}

impl<T: Default> IndexMut<RangeTo<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeTo<Column>) -> &mut [T] {
        self.grow_to(index.end.0);
        self.occ = max(self.occ, *index.end);
        &mut self.inner[..(index.end.0)]
    }
}

impl<T> Index<RangeFrom<Column>> for Row<T> {
    type Output = [T];

    /// NekoTerm patch: see `Index<Range<Column>>`.
    #[inline]
    fn index(&self, index: RangeFrom<Column>) -> &[T] {
        &self.inner[min(index.start.0, self.inner.len())..]
    }
}

impl<T: Default> IndexMut<RangeFrom<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeFrom<Column>) -> &mut [T] {
        self.grow_to(index.start.0);
        self.occ = self.len();
        &mut self.inner[(index.start.0)..]
    }
}

impl<T> Index<RangeFull> for Row<T> {
    type Output = [T];

    #[inline]
    fn index(&self, _: RangeFull) -> &[T] {
        &self.inner[..]
    }
}

impl<T> IndexMut<RangeFull> for Row<T> {
    #[inline]
    fn index_mut(&mut self, _: RangeFull) -> &mut [T] {
        self.occ = self.len();
        &mut self.inner[..]
    }
}

impl<T> Index<RangeToInclusive<Column>> for Row<T> {
    type Output = [T];

    /// NekoTerm patch: see `Index<Range<Column>>`.
    #[inline]
    fn index(&self, index: RangeToInclusive<Column>) -> &[T] {
        &self.inner[..min(index.end.0.saturating_add(1), self.inner.len())]
    }
}

impl<T: Default> IndexMut<RangeToInclusive<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeToInclusive<Column>) -> &mut [T] {
        self.grow_to(index.end.0.saturating_add(1));
        self.occ = max(self.occ, *index.end + 1);
        &mut self.inner[..=(index.end.0)]
    }
}
