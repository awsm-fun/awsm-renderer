//! The free parts of a buffer, for [`super::dynamic_storage`].

use std::collections::{BTreeMap, BTreeSet};

/// The free byte ranges of a buffer. No two of them touch: freeing a range
/// joins it with its free neighbours, so a hole is always as large as it can be.
#[derive(Debug, Default)]
pub(super) struct FreeRanges {
    /// offset -> size
    by_offset: BTreeMap<usize, usize>,
    /// (size, offset): the first one that is large enough is the best fit.
    by_size: BTreeSet<(usize, usize)>,
}

impl FreeRanges {
    /// Everything from 0 to `size` is free.
    pub fn new(size: usize) -> Self {
        let mut this = Self::default();
        this.free(0, size);
        this
    }

    /// Takes `size` bytes out of the smallest range that has them (of several,
    /// the one nearest to the start), at its beginning.
    pub fn alloc(&mut self, size: usize) -> Option<usize> {
        let &(found, offset) = self.by_size.range((size, 0)..).next()?;
        self.take(offset, found);
        if found > size {
            self.put(offset + size, found - size);
        }
        Some(offset)
    }

    /// Gives a range back. It must not overlap a free one.
    pub fn free(&mut self, mut offset: usize, mut size: usize) {
        if size == 0 {
            return;
        }
        if let Some((&before, &len)) = self.by_offset.range(..offset).next_back() {
            debug_assert!(before + len <= offset, "freed twice");
            if before + len == offset {
                self.take(before, len);
                offset = before;
                size += len;
            }
        }
        if let Some((&after, &len)) = self.by_offset.range(offset..).next() {
            debug_assert!(offset + size <= after, "freed twice");
            if offset + size == after {
                self.take(after, len);
                size += len;
            }
        }
        self.put(offset, size);
    }

    /// How much is free right before `end`, where the buffer ends.
    pub fn before(&self, end: usize) -> usize {
        match self.by_offset.last_key_value() {
            Some((&offset, &size)) if offset + size == end => size,
            _ => 0,
        }
    }

    fn put(&mut self, offset: usize, size: usize) {
        self.by_offset.insert(offset, size);
        self.by_size.insert((size, offset));
    }

    fn take(&mut self, offset: usize, size: usize) {
        self.by_offset.remove(&offset);
        self.by_size.remove(&(size, offset));
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.by_offset.iter().map(|(&offset, &size)| (offset, size))
    }
}

#[cfg(test)]
mod tests {
    use super::FreeRanges;

    #[test]
    fn neighbours_join_whatever_order_they_are_freed_in() {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut free = FreeRanges::new(900);
            for _ in 0..3 {
                free.alloc(300).unwrap();
            }
            assert_eq!(free.alloc(1), None);
            for i in order {
                free.free(i * 300, 300);
            }
            assert_eq!(free.iter().collect::<Vec<_>>(), [(0, 900)]);
            assert_eq!(free.by_size.len(), 1);
        }
    }

    #[test]
    fn the_smallest_hole_that_fits_is_used() {
        let mut free = FreeRanges::default();
        free.free(0, 1000);
        free.free(2000, 300);
        free.free(3000, 300);
        assert_eq!(free.alloc(256), Some(2000));
        assert_eq!(free.alloc(300), Some(3000));
        assert_eq!(free.alloc(300), Some(0));
        assert_eq!(free.iter().collect::<Vec<_>>(), [(300, 700), (2256, 44)]);
    }

    #[test]
    fn only_what_touches_the_end_is_before_it() {
        let mut free = FreeRanges::new(1000);
        assert_eq!(free.before(1000), 1000);
        assert_eq!(free.before(2000), 0);
        free.alloc(1000);
        assert_eq!(free.before(1000), 0);
        free.free(100, 100);
        assert_eq!(free.before(1000), 0);
        free.free(800, 200);
        assert_eq!(free.before(1000), 200);
    }
}
