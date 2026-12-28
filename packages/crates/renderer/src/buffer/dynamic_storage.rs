//! Dynamic storage buffer utilities.

use slotmap::{Key, SecondaryMap};
use thiserror::Error;

use super::free_ranges::FreeRanges;

/// Errors from [`DynamicStorageBuffer`] allocation.
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicStorageBufferError {
    #[error("buffer capacity overflow (requested size exceeds platform limit)")]
    CapacityOverflow,
    #[error("subrange write outside an entry's allocation (or unknown key)")]
    SubrangeOutOfBounds,
}

/// Every block starts at a multiple of this and is a multiple of it long. 256 is
/// what WebGPU asks of a dynamic offset. Readers rely on it, too: shaders index
/// blocks in units of up to 64 bytes. Must be a power of two.
const MIN_BLOCK: usize = 256;

/// How much more than it needs a buffer takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sizing {
    /// Blocks are a power of two long and the capacity doubles: for entries that
    /// grow, which then mostly stay where they are, and for small buffers.
    Roomy,
    /// Blocks are as long as their data (rounded up to [`MIN_BLOCK`]) and the
    /// capacity grows by an eighth to a quarter ([`tight_growth`]): for large
    /// entries that are written once, like the shape of a mesh.
    Tight,
}

/// A buffer for entries of different sizes, with a copy in CPU memory that is
/// uploaded where it changed.
///
/// - An entry stays where it is until it is removed or outgrows its block, so
///   offsets can be kept. Nothing is moved to close holes.
/// - insert / remove: O(log n) in the number of holes, apart from growth.
/// - A new entry goes into the smallest hole it fits in, and holes next to each
///   other are one, so entries that come and go reuse the same memory.
/// - A buffer never shrinks, apart from [`Self::clear`].
/// - What growth costs: the caller makes a new GPU buffer and uploads
///   everything once, however many entries were added in between.
///
/// [`Self::new`] is for entries that may grow, [`Self::new_tight`] for large ones
/// that don't.
#[derive(Debug)]
pub struct DynamicStorageBuffer<K: Key, const ZERO: u8 = 0> {
    raw_data: Vec<u8>,
    dirty_ranges: Vec<(usize, usize)>,
    /// Recycled backing storage for [`Self::take_dirty_ranges`] — the
    /// per-frame `write_gpu` callers hand it back via
    /// [`Self::recycle_dirty_ranges`] so dirty frames reuse its capacity
    /// instead of allocating a fresh `Vec` ([[avoid-per-frame-allocations]]).
    dirty_ranges_spare: Vec<(usize, usize)>,
    free: FreeRanges,
    sizing: Sizing,
    slot_indices: SecondaryMap<K, (usize /*offset*/, usize /*size*/)>,

    // --- GPU side & misc ---
    gpu_buffer_needs_resize: bool,
    label: Option<String>,
    /// The original `initial_bytes` argument passed to [`Self::new`],
    /// kept so that [`Self::clear`] can reset to the same starting size.
    initial_bytes_arg: usize,
    /// The largest capacity this buffer may grow to.
    max_capacity: usize,
    /// TAA (G10): byte ranges allocated since the last
    /// [`Self::take_new_allocations`] — new keys, reused slots and
    /// relocations, i.e. data with no previous-frame value. `None` (the
    /// default) tracks nothing; see [`Self::set_track_new_allocations`].
    new_allocations: Option<Vec<(usize, usize)>>,
}

impl<K: Key, const ZERO: u8> DynamicStorageBuffer<K, ZERO> {
    /// Creates a buffer whose blocks and capacity are powers of two. For entries that may
    /// grow, and for small ones.
    pub fn new(initial_bytes: usize, label: Option<String>) -> Self {
        Self::with_sizing(initial_bytes, label, Sizing::Roomy)
    }

    /// Creates a buffer that takes hardly more memory than its entries need. For
    /// entries that keep their size: one that grows moves every time.
    pub fn new_tight(initial_bytes: usize, label: Option<String>) -> Self {
        Self::with_sizing(initial_bytes, label, Sizing::Tight)
    }

    fn with_sizing(initial_bytes: usize, label: Option<String>, sizing: Sizing) -> Self {
        let capacity = sizing
            .block(initial_bytes)
            .expect("an initial size that fits in memory");
        Self {
            raw_data: vec![ZERO; capacity],
            dirty_ranges: Vec::new(),
            dirty_ranges_spare: Vec::new(),
            free: FreeRanges::new(capacity),
            sizing,
            slot_indices: SecondaryMap::new(),
            gpu_buffer_needs_resize: capacity != initial_bytes,
            label,
            initial_bytes_arg: initial_bytes,
            max_capacity: sizing.largest(usize::MAX),
            new_allocations: None,
        }
    }

    /// Limits growth to `bytes` (rounded down to a capacity it can have): inserting
    /// what would need more fails with
    /// [`DynamicStorageBufferError::CapacityOverflow`].
    pub fn with_max_capacity(mut self, bytes: usize) -> Self {
        self.max_capacity = self.sizing.largest(bytes);
        self
    }

    /// Starts (`true`) or stops recording newly allocated byte ranges, for a
    /// previous-frame mirror of this buffer (`crate::buffer::history`).
    pub fn set_track_new_allocations(&mut self, on: bool) {
        self.new_allocations = on.then(Vec::new);
    }

    /// Takes the byte ranges allocated since the last call (empty when not
    /// tracking).
    pub fn take_new_allocations(&mut self) -> Vec<(usize, usize)> {
        match self.new_allocations.as_mut() {
            Some(list) => std::mem::take(list),
            None => Vec::new(),
        }
    }

    /// Resets the buffer to its initial capacity, dropping all allocations.
    ///
    /// After this call the buffer is in the same state as a freshly
    /// constructed one (with the same `initial_bytes` and `label`).
    pub fn clear(&mut self) {
        let mut fresh = Self::with_sizing(self.initial_bytes_arg, self.label.clone(), self.sizing);
        fresh.max_capacity = self.max_capacity;
        fresh.new_allocations = self.new_allocations.take().map(|_| Vec::new());
        *self = fresh;
    }

    /* ------------------------------------------------------------------ */
    /*                    PUBLIC API: update / remove                     */
    /* ------------------------------------------------------------------ */

    /// Updates or inserts data for the given key.
    ///
    /// If the key exists and the new data fits in the existing allocation,
    /// it reuses the same memory. Otherwise, it reallocates.
    ///
    /// Returns the byte offset of the data in the buffer, or an error if the
    /// buffer cannot grow large enough to accommodate the data.
    pub fn update(&mut self, key: K, bytes: &[u8]) -> Result<usize, DynamicStorageBufferError> {
        // remove & reinsert if new size doesn’t fit existing block
        if let Some((off, old_size)) = self.slot_indices.get(key).copied() {
            if bytes.len() <= old_size {
                self.raw_data[off..off + bytes.len()].copy_from_slice(bytes);
                // clear unused tail
                if bytes.len() < old_size {
                    self.raw_data[off + bytes.len()..off + old_size].fill(ZERO);
                }
                self.mark_dirty_range(off, old_size);
                return Ok(off);
            }
            self.remove(key);
        }
        self.insert(key, bytes)
    }

    /// Overwrites a SUB-RANGE of an existing entry's bytes IN the CPU mirror,
    /// marking exactly that range dirty (not the whole entry).
    ///
    /// This is the write path for callers that patch a small window of a large
    /// allocation every frame (the cluster-paging slot streamer): going through
    /// the mirror is what makes the write survive a pool RESIZE — a resize
    /// re-uploads `raw_slice()` wholesale, so anything written straight to the
    /// GPU buffer behind the mirror's back is silently reverted (the
    /// nanite-paging holes bug).
    ///
    /// Errors if the key is absent or the range exceeds the entry's allocation.
    pub fn update_subrange(
        &mut self,
        key: K,
        offset_in_entry: usize,
        bytes: &[u8],
    ) -> Result<(), DynamicStorageBufferError> {
        let Some(&(entry_off, entry_size)) = self.slot_indices.get(key) else {
            return Err(DynamicStorageBufferError::SubrangeOutOfBounds);
        };
        let end = offset_in_entry
            .checked_add(bytes.len())
            .ok_or(DynamicStorageBufferError::SubrangeOutOfBounds)?;
        if end > entry_size {
            return Err(DynamicStorageBufferError::SubrangeOutOfBounds);
        }
        let abs = entry_off + offset_in_entry;
        self.raw_data[abs..abs + bytes.len()].copy_from_slice(bytes);
        self.mark_dirty_range(abs, bytes.len());
        Ok(())
    }

    /// Updates existing data using a callback, without reallocation.
    ///
    /// # Panics
    /// Panics if the key doesn't exist.
    pub fn update_with_unchecked(&mut self, key: K, f: impl FnOnce(usize, &mut [u8])) {
        match self.slot_indices.get(key) {
            Some((off, size)) => {
                f(*off, &mut self.raw_data[*off..*off + *size]);
                self.mark_dirty_range(*off, *size);
            }
            None => {
                panic!("Key {key:?} not found in DynamicBuddyBuffer");
            }
        }
    }

    // Use update() instead; this always inserts a new allocation.
    fn insert(&mut self, key: K, bytes: &[u8]) -> Result<usize, DynamicStorageBufferError> {
        let req = self
            .sizing
            .block(bytes.len())
            .ok_or(DynamicStorageBufferError::CapacityOverflow)?;
        let off = match self.free.alloc(req) {
            Some(off) => off,
            None => {
                // grow, then retry
                self.grow(req)?;
                self.free.alloc(req).ok_or_else(|| {
                    tracing::error!(
                        "alloc failed after grow: \
                         requested={req} capacity={} used={} label={:?}",
                        self.raw_data.len(),
                        self.used_size(),
                        self.label,
                    );
                    DynamicStorageBufferError::CapacityOverflow
                })?
            }
        };
        self.raw_data[off..off + bytes.len()].copy_from_slice(bytes);
        self.slot_indices.insert(key, (off, req));
        self.mark_dirty_range(off, req);
        if let Some(list) = self.new_allocations.as_mut() {
            list.push((off, req));
        }

        Ok(off)
    }

    /// Transfers `old`'s allocation to `new` without touching the bytes.
    /// Used by the instance-sharing stores (skins / morphs) to PROMOTE a
    /// shared slot to a surviving instance when its original owner is
    /// removed — the data stays in place, only the key that addresses it
    /// changes, so no GPU write happens. No-op when `old` has no slot;
    /// `new` must not already have one (debug-pinned).
    pub fn rekey(&mut self, old: K, new: K) {
        if let Some(slot) = self.slot_indices.remove(old) {
            debug_assert!(
                self.slot_indices.get(new).is_none(),
                "rekey target {new:?} already has an allocation"
            );
            self.slot_indices.insert(new, slot);
        }
    }

    /// Removes a key and frees its allocation.
    pub fn remove(&mut self, key: K) {
        if let Some((off, size)) = self.slot_indices.remove(key) {
            self.raw_data[off..off + size].fill(ZERO);
            self.mark_dirty_range(off, size);
            self.free.free(off, size);
        }
    }

    /// Returns the total size of all active allocations (excluding fragmentation).
    pub fn used_size(&self) -> usize {
        self.slot_indices
            .values()
            .map(|(_, size)| *size)
            .sum::<usize>()
    }

    /// Gets an immutable view into the slice
    pub fn get(&self, key: K) -> Option<&[u8]> {
        let (off, size) = self.slot_indices.get(key)?;
        Some(&self.raw_data[*off..*off + *size])
    }

    /// Returns the allocated block size (in bytes) for the given key.
    pub fn allocated_size(&self, key: K) -> Option<usize> {
        self.slot_indices.get(key).map(|(_, size)| *size)
    }

    /* ------------------------------------------------------------------ */
    /*                GPU write                                           */
    /* ------------------------------------------------------------------ */

    /// Returns the full raw buffer slice.
    pub fn raw_slice(&self) -> &[u8] {
        &self.raw_data
    }

    /// Takes and clears dirty ranges.
    ///
    /// The returned `Vec`'s backing storage is recycled: hand it back via
    /// [`Self::recycle_dirty_ranges`] after the upload so dirty frames
    /// reuse its capacity instead of allocating.
    pub fn take_dirty_ranges(&mut self) -> Vec<(usize, usize)> {
        std::mem::replace(
            &mut self.dirty_ranges,
            std::mem::take(&mut self.dirty_ranges_spare),
        )
    }

    /// Return the `Vec` handed out by [`Self::take_dirty_ranges`] so its
    /// capacity is reused. Dropping it instead is harmless — the next
    /// take just re-allocates.
    pub fn recycle_dirty_ranges(&mut self, mut ranges: Vec<(usize, usize)>) {
        ranges.clear();
        self.dirty_ranges_spare = ranges;
    }

    /// Clears dirty ranges without returning them.
    pub fn clear_dirty_ranges(&mut self) {
        self.dirty_ranges.clear();
    }

    /// Returns the new size if the GPU buffer needs resizing.
    pub fn take_gpu_needs_resize(&mut self) -> Option<usize> {
        let size = match self.gpu_buffer_needs_resize {
            true => Some(self.raw_data.len()),
            false => None,
        };

        self.gpu_buffer_needs_resize = false;

        size
    }

    fn mark_dirty_range(&mut self, offset: usize, size: usize) {
        if size == 0 || self.raw_data.is_empty() || offset >= self.raw_data.len() {
            return;
        }

        let mut start = offset;
        let mut end = offset.saturating_add(size).min(self.raw_data.len());

        // WebGPU writeBuffer offsets/sizes must be 4-byte aligned.
        start &= !3;
        end = ((end + 3) & !3).min(self.raw_data.len());

        if start < end {
            self.dirty_ranges.push((start, end - start));
        }
    }

    /// Makes room for a block of `req` bytes that fits in no hole.
    fn grow(&mut self, req: usize) -> Result<(), DynamicStorageBufferError> {
        let old_cap = self.raw_data.len();
        let new_cap = self
            .sizing
            .grown(old_cap, self.free.before(old_cap), req, self.max_capacity)
            // `resize` alone would reserve twice the size, and abort if there isn't enough.
            .filter(|new_cap| self.raw_data.try_reserve_exact(new_cap - old_cap).is_ok());
        let Some(new_cap) = new_cap else {
            tracing::error!(
                "DynamicStorageBuffer cannot grow enough: \
                 requested={req} capacity={old_cap} used={} max={} label={:?}",
                self.used_size(),
                self.max_capacity,
                self.label,
            );
            return Err(DynamicStorageBufferError::CapacityOverflow);
        };
        self.raw_data.resize(new_cap, ZERO);
        self.free.free(old_cap, new_cap - old_cap);
        self.gpu_buffer_needs_resize = true;
        Ok(())
    }

    /* ---------- tiny query helpers (unchanged APIs) -------------------- */

    /// Returns the byte offset for a key.
    pub fn offset(&self, key: K) -> Option<usize> {
        self.slot_indices.get(key).map(|&(off, _)| off)
    }
    /// Returns the allocated size for a key.
    pub fn size(&self, key: K) -> Option<usize> {
        self.slot_indices.get(key).map(|&(_, sz)| sz)
    }

    /// Returns the number of currently allocated keys
    pub fn len(&self) -> usize {
        self.slot_indices.len()
    }

    /// Returns true if no keys are allocated
    pub fn is_empty(&self) -> bool {
        self.slot_indices.is_empty()
    }

    /// Returns the total buffer capacity in bytes
    pub fn capacity(&self) -> usize {
        self.raw_data.len()
    }

    /// Checks if a key exists in the buffer
    pub fn contains_key(&self, key: K) -> bool {
        self.slot_indices.contains_key(key)
    }

    /// Returns an iterator over all keys
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.slot_indices.keys()
    }
}

impl Sizing {
    /// How long a block for `bytes` is, or a capacity that has them.
    fn block(self, bytes: usize) -> Option<usize> {
        let bytes = bytes.max(MIN_BLOCK);
        match self {
            Self::Roomy => bytes.checked_next_power_of_two(),
            Self::Tight => bytes.checked_next_multiple_of(MIN_BLOCK),
        }
    }

    /// The largest capacity within `bytes`, and within what a `Vec` can have.
    fn largest(self, bytes: usize) -> usize {
        let bytes = bytes.clamp(MIN_BLOCK, isize::MAX as usize);
        match self {
            Self::Roomy => 1 << bytes.ilog2(),
            Self::Tight => bytes - bytes % MIN_BLOCK,
        }
    }

    /// The capacity after growing for a block of `req` bytes, or `None` if `max` is
    /// too small. The last `tail` bytes of the old capacity are free.
    fn grown(self, old: usize, tail: usize, req: usize, max: usize) -> Option<usize> {
        match self {
            Self::Roomy => {
                let needed = old.checked_add(req)?;
                let mut capacity = old;
                while capacity < needed {
                    capacity = capacity.checked_mul(2).filter(|&c| c <= max)?;
                }
                Some(capacity)
            }
            Self::Tight => {
                let needed = (old - tail).checked_add(req).filter(|&c| c <= max)?;
                let roomier = old.saturating_add(tight_growth(old));
                Some(needed.max(roomier.min(max)))
            }
        }
    }
}

/// The least a tight buffer of `capacity` bytes grows by: a quarter while that is
/// little, later an eighth. In proportion, so that adding entries one by one
/// copies each byte a limited number of times, whatever the size.
fn tight_growth(capacity: usize) -> usize {
    const LITTLE: usize = 16 << 20;
    let grown = (capacity / 4).min(LITTLE).max(capacity / 8);
    // At least 64 KB: a small buffer isn't worth growing often.
    grown.max(64 << 10) & !(MIN_BLOCK - 1)
}

#[cfg(test)]
mod test {
    use super::*;
    use slotmap::SlotMap;

    type TestKey = slotmap::DefaultKey;

    fn create_test_buffer() -> DynamicStorageBuffer<TestKey> {
        DynamicStorageBuffer::new(
            1024, // initial capacity of 1024 bytes
            Some("test_buffer".to_string()),
        )
    }

    fn create_keys() -> (SlotMap<TestKey, ()>, TestKey, TestKey, TestKey) {
        let mut key_map = SlotMap::new();
        let key1 = key_map.insert(());
        let key2 = key_map.insert(());
        let key3 = key_map.insert(());
        (key_map, key1, key2, key3)
    }

    #[test]
    fn test_new_buffer_initialization() {
        let buffer = create_test_buffer();

        // Initial capacity should be rounded to power of 2
        assert_eq!(buffer.raw_data.len(), 1024);

        // All data should initially be zeros
        assert!(buffer.raw_data.iter().all(|&b| b == 0));

        // No keys should be assigned
        assert_eq!(buffer.slot_indices.len(), 0);

        // All of it is free
        assert_eq!(buffer.free.iter().collect::<Vec<_>>(), [(0, 1024)]);
    }

    #[test]
    fn test_insert_single_item() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        let test_data = b"hello world test data";
        let offset = buffer.update(key1, test_data).unwrap();

        // Should have allocated space
        assert!(buffer.slot_indices.contains_key(key1));

        // Offset should be valid
        assert_eq!(offset, 0); // First allocation should be at offset 0

        // Check that data was written correctly
        assert_eq!(
            &buffer.raw_data[offset..offset + test_data.len()],
            test_data
        );

        // Verify the allocation size is power of 2 and >= MIN_BLOCK
        let size = buffer.size(key1).unwrap();
        assert!(size.is_power_of_two());
        assert!(size >= MIN_BLOCK);
    }

    #[test]
    fn test_insert_multiple_items() {
        let mut buffer = create_test_buffer();
        let (_, key1, key2, _) = create_keys();

        let data1 = b"first data block";
        let data2 = b"second data block with more content";

        let offset1 = buffer.update(key1, data1).unwrap();
        let offset2 = buffer.update(key2, data2).unwrap();

        // Both items should be stored
        assert!(buffer.slot_indices.contains_key(key1));
        assert!(buffer.slot_indices.contains_key(key2));

        // Offsets should be different
        assert_ne!(offset1, offset2);

        // Verify data integrity
        assert_eq!(&buffer.raw_data[offset1..offset1 + data1.len()], data1);
        assert_eq!(&buffer.raw_data[offset2..offset2 + data2.len()], data2);
    }

    #[test]
    fn test_update_existing_item_same_size() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Insert initial data
        let initial_data = b"initial data content";
        let initial_offset = buffer.update(key1, initial_data).unwrap();
        let initial_size = buffer.size(key1).unwrap();

        // Update with data that fits in same block
        let updated_data = b"updated data content";
        let updated_offset = buffer.update(key1, updated_data).unwrap();

        // Should reuse same allocation
        assert_eq!(initial_offset, updated_offset);
        assert_eq!(buffer.size(key1).unwrap(), initial_size);

        // Data should be updated
        assert_eq!(
            &buffer.raw_data[updated_offset..updated_offset + updated_data.len()],
            updated_data
        );
    }

    #[test]
    fn test_update_existing_item_larger_size() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Insert small data
        let small_data = vec![1u8; 10];
        buffer.update(key1, &small_data).unwrap();

        // Update with larger data that needs reallocation
        let large_data = vec![2u8; 300];
        let new_offset = buffer.update(key1, &large_data).unwrap();

        // Should have reallocated
        let new_size = buffer.size(key1).unwrap();
        assert!(new_size >= 512); // Next power of 2 after 300

        // Data should be correct
        assert_eq!(
            &buffer.raw_data[new_offset..new_offset + large_data.len()],
            &large_data[..]
        );
    }

    #[test]
    fn test_remove_item() {
        let mut buffer = create_test_buffer();
        let (_, key1, key2, _) = create_keys();

        // Insert two items
        let data1 = b"data one";
        let data2 = b"data two";

        let offset1 = buffer.update(key1, data1).unwrap();
        buffer.update(key2, data2).unwrap();

        let size1 = buffer.size(key1).unwrap();

        // Remove first item
        buffer.remove(key1);

        // Key should no longer exist
        assert_eq!(buffer.offset(key1), None);
        assert_eq!(buffer.size(key1), None);
        assert!(!buffer.slot_indices.contains_key(key1));

        // Data should be zeroed out
        assert!(buffer.raw_data[offset1..offset1 + size1]
            .iter()
            .all(|&b| b == 0));

        // Second key should still work
        assert!(buffer.offset(key2).is_some());
    }

    #[test]
    fn test_allocation_reuse() {
        let mut buffer = create_test_buffer();
        let (_key_map, key1, key2, key3) = create_keys();

        // Allocate and free to test reuse
        let data = vec![1u8; 100];

        buffer.update(key1, &data).unwrap();
        buffer.update(key2, &data).unwrap();

        let offset1 = buffer.offset(key1).unwrap();

        // Remove first item
        buffer.remove(key1);

        // New allocation should potentially reuse the freed space
        buffer.update(key3, &data).unwrap();
        let offset3 = buffer.offset(key3).unwrap();

        // Should reuse the freed block
        assert_eq!(offset1, offset3);
    }

    #[test]
    fn test_buffer_growth() {
        let mut buffer: DynamicStorageBuffer<TestKey> = DynamicStorageBuffer::new(
            512, // Start small
            Some("growth_test".to_string()),
        );

        let (mut key_map, _, _, _) = create_keys();

        // Fill buffer beyond initial capacity
        let large_data = vec![42u8; 400];
        let key1 = key_map.insert(());
        let key2 = key_map.insert(());

        buffer.update(key1, &large_data).unwrap();

        let initial_capacity = buffer.raw_data.len();

        // This should trigger growth
        buffer.update(key2, &large_data).unwrap();

        // Buffer should have grown
        assert!(buffer.raw_data.len() > initial_capacity);
        assert!(buffer.raw_data.len().is_power_of_two());

        // Both allocations should be valid
        assert!(buffer.offset(key1).is_some());
        assert!(buffer.offset(key2).is_some());
    }

    #[test]
    fn test_gpu_resize_flag() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(256, Some("resize_flag_test".to_string()));

        let (_, key1, key2, _) = create_keys();

        // Initially no resize needed (unless initial size was adjusted)
        let _initial_flag = buffer.take_gpu_needs_resize();

        // Small allocations shouldn't trigger resize
        buffer.update(key1, b"small").unwrap();
        assert_eq!(buffer.take_gpu_needs_resize(), None);

        // Large allocation should trigger growth
        let large_data = vec![1u8; 200];
        buffer.update(key2, &large_data).unwrap();

        // Should indicate resize needed
        let resize_size = buffer.take_gpu_needs_resize();
        assert!(resize_size.is_some());

        // Flag should be reset after taking
        assert_eq!(buffer.take_gpu_needs_resize(), None);
    }

    #[test]
    fn test_power_of_two_rounding() {
        let mut buffer = create_test_buffer();
        let mut key_map = SlotMap::new();

        // Test various sizes to ensure power-of-2 rounding
        let test_sizes = vec![1, 15, 16, 17, 100, 255, 256, 257, 500];

        for size in test_sizes {
            let key = key_map.insert(());
            let data = vec![0xAA; size];

            buffer.update(key, &data).unwrap();

            let allocated_size = buffer.size(key).unwrap();
            assert!(allocated_size.is_power_of_two());
            assert!(allocated_size >= size);
            assert!(allocated_size >= MIN_BLOCK);
        }
    }

    #[test]
    fn test_coalescing() {
        let mut buffer = create_test_buffer();
        let (mut key_map, _, _, _) = create_keys();

        // Allocate adjacent blocks
        let key1 = key_map.insert(());
        let key2 = key_map.insert(());

        let data = vec![1u8; MIN_BLOCK];

        buffer.update(key1, &data).unwrap();
        buffer.update(key2, &data).unwrap();

        // Remove both to test if buddies coalesce
        buffer.remove(key1);
        buffer.remove(key2);

        // Allocate larger block that should use coalesced space
        let key3 = key_map.insert(());
        let large_data = vec![2u8; MIN_BLOCK * 2];

        let offset = buffer.update(key3, &large_data).unwrap();

        // Should be able to allocate at beginning (coalesced buddies)
        assert_eq!(offset, 0);
    }

    #[test]
    fn test_update_with_unchecked() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Insert initial data
        let initial_data = vec![0u8; 100];
        buffer.update(key1, &initial_data).unwrap();

        // Update using the callback
        buffer.update_with_unchecked(key1, |offset, data| {
            assert_eq!(offset, 0); // First allocation at offset 0
            assert!(data.len() >= 100); // Should have at least requested size

            // Modify the data
            data[0..4].copy_from_slice(b"TEST");
        });

        // Verify modification
        let offset = buffer.offset(key1).unwrap();
        assert_eq!(&buffer.raw_data[offset..offset + 4], b"TEST");
    }

    #[test]
    #[should_panic(expected = "not found")]
    fn test_update_with_unchecked_missing_key() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Try to update non-existent key
        buffer.update_with_unchecked(key1, |_, _| {});
    }

    #[test]
    fn test_zero_value_variants() {
        // Test with default zero value (0)
        let mut buffer1: DynamicStorageBuffer<TestKey, 0> =
            DynamicStorageBuffer::new(512, Some("zero_buffer".to_string()));

        // Test with custom zero value (0xFF)
        let mut buffer2: DynamicStorageBuffer<TestKey, 0xFF> =
            DynamicStorageBuffer::new(512, Some("ones_buffer".to_string()));

        let (_, key1, key2, _) = create_keys();

        // Add and remove items to test zero fill behavior
        buffer1.update(key1, b"testdata").unwrap();
        buffer2.update(key2, b"testdata").unwrap();

        let offset1 = buffer1.offset(key1).unwrap();
        let size1 = buffer1.size(key1).unwrap();
        let offset2 = buffer2.offset(key2).unwrap();
        let size2 = buffer2.size(key2).unwrap();

        buffer1.remove(key1);
        buffer2.remove(key2);

        // Check that removed blocks are filled with correct zero value
        assert!(buffer1.raw_data[offset1..offset1 + size1]
            .iter()
            .all(|&b| b == 0));
        assert!(buffer2.raw_data[offset2..offset2 + size2]
            .iter()
            .all(|&b| b == 0xFF));
    }

    #[test]
    fn test_large_scale_operations() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(1024, Some("stress_test".to_string()));

        let mut key_map = SlotMap::new();
        let mut keys = Vec::new();

        // Insert many items of varying sizes
        for i in 0..50 {
            let key = key_map.insert(());
            keys.push(key);

            // Vary the size
            let size = 10 + (i * 7) % 200;
            let data = vec![(i % 256) as u8; size];

            buffer.update(key, &data).unwrap();
        }

        // Verify all items are accessible
        for (i, &key) in keys.iter().enumerate() {
            assert!(buffer.offset(key).is_some());
            assert!(buffer.size(key).is_some());

            // Verify data integrity
            let offset = buffer.offset(key).unwrap();
            let size = 10 + (i * 7) % 200;
            let expected_byte = (i % 256) as u8;

            for j in 0..size {
                assert_eq!(buffer.raw_data[offset + j], expected_byte);
            }
        }

        // Remove every other item
        for (i, &key) in keys.iter().enumerate() {
            if i % 2 == 0 {
                buffer.remove(key);
            }
        }

        // Add new items that should reuse freed space
        for i in 100..125 {
            let key = key_map.insert(());
            let size = 15 + (i * 11) % 150;
            let data = vec![(i % 256) as u8; size];

            buffer.update(key, &data).unwrap();
        }
    }

    #[test]
    fn test_raw_slice_access() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Initially should be all zeros
        let raw = buffer.raw_slice();
        assert_eq!(raw.len(), 1024);

        // Add data
        let test_data = b"test data content here";
        buffer.update(key1, test_data).unwrap();

        // Raw slice should reflect the changes
        let raw = buffer.raw_slice();
        let offset = buffer.offset(key1).unwrap();
        assert_eq!(&raw[offset..offset + test_data.len()], test_data);
    }

    #[test]
    fn test_used_size_tracking() {
        let mut buffer = create_test_buffer();
        let (_, key1, key2, key3) = create_keys();

        // Initially no space used
        assert_eq!(buffer.used_size(), 0);

        // Add items and track used size
        buffer.update(key1, &[1u8; 100]).unwrap();
        let size1 = buffer.size(key1).unwrap();
        assert_eq!(buffer.used_size(), size1);

        buffer.update(key2, &[2u8; 200]).unwrap();
        let size2 = buffer.size(key2).unwrap();
        assert_eq!(buffer.used_size(), size1 + size2);

        buffer.update(key3, &[3u8; 50]).unwrap();
        let size3 = buffer.size(key3).unwrap();
        assert_eq!(buffer.used_size(), size1 + size2 + size3);

        // Remove an item
        buffer.remove(key2);
        assert_eq!(buffer.used_size(), size1 + size3);
    }

    #[test]
    fn test_minimum_block_size() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Allocate very small data
        let tiny_data = b"x";
        buffer.update(key1, tiny_data).unwrap();

        // Should still allocate at least MIN_BLOCK
        let size = buffer.size(key1).unwrap();
        assert_eq!(size, MIN_BLOCK);
    }

    #[test]
    fn test_remove_and_reinsert() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(1024, Some("tree_test".to_string()));

        let mut key_map = SlotMap::new();

        // Perform various operations
        let key1 = key_map.insert(());
        let key2 = key_map.insert(());
        let key3 = key_map.insert(());

        buffer.update(key1, &[1u8; 100]).unwrap();
        buffer.update(key2, &[2u8; 200]).unwrap();
        buffer.remove(key1);
        buffer.update(key3, &[3u8; 150]).unwrap();

        // Verify that allocations work correctly and don't overlap
        let offset2 = buffer.offset(key2).unwrap();
        let size2 = buffer.size(key2).unwrap();
        let offset3 = buffer.offset(key3).unwrap();
        let size3 = buffer.size(key3).unwrap();

        // Ensure no overlaps
        assert!(
            offset3 + size3 <= offset2 || offset2 + size2 <= offset3,
            "Allocations overlap: key2=[{}, {}), key3=[{}, {})",
            offset2,
            offset2 + size2,
            offset3,
            offset3 + size3
        );

        // Verify data integrity
        for i in 0..200.min(size2) {
            assert_eq!(buffer.raw_data[offset2 + i], 2u8);
        }
        for i in 0..150.min(size3) {
            assert_eq!(buffer.raw_data[offset3 + i], 3u8);
        }
    }

    #[test]
    fn test_allocation_patterns() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(2048, Some("pattern_test".to_string()));

        let mut key_map = SlotMap::new();
        let mut keys = Vec::new();

        // Allocate in specific pattern to test the allocator
        // First, fill with small allocations
        for _ in 0..4 {
            let key = key_map.insert(());
            keys.push(key);
            buffer.update(key, &[0xAA; MIN_BLOCK]).unwrap();
        }

        // Remove alternating ones to create fragmentation
        buffer.remove(keys[0]);
        buffer.remove(keys[2]);

        // Try to allocate a larger block
        let key_large = key_map.insert(());
        let large_data = vec![0xBB; MIN_BLOCK * 2];
        let offset = buffer.update(key_large, &large_data).unwrap();

        // Should not be able to use fragmented space at beginning
        assert!(offset >= MIN_BLOCK * 4);
    }

    #[test]
    fn test_grow_with_existing_allocations() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(512, Some("grow_preserve_test".to_string()));

        let (mut key_map, _, _, _) = create_keys();

        // Make initial allocations
        let key1 = key_map.insert(());
        let key2 = key_map.insert(());

        let data1 = vec![0x11; 100];
        let data2 = vec![0x22; 150];

        let offset1 = buffer.update(key1, &data1).unwrap();
        let offset2 = buffer.update(key2, &data2).unwrap();

        // Force growth
        let key3 = key_map.insert(());
        let large_data = vec![0x33; 400];
        buffer.update(key3, &large_data).unwrap();

        // Original allocations should still be valid
        assert_eq!(buffer.offset(key1), Some(offset1));
        assert_eq!(buffer.offset(key2), Some(offset2));

        // Data should be preserved
        assert_eq!(&buffer.raw_data[offset1..offset1 + data1.len()], &data1[..]);
        assert_eq!(&buffer.raw_data[offset2..offset2 + data2.len()], &data2[..]);
    }

    #[test]
    fn test_initial_size_rounding() {
        // Test that initial size is rounded to power of 2
        let buffer1: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(1000, Some("round_test_1".to_string()));
        assert_eq!(buffer1.raw_data.len(), 1024);

        let buffer2: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(2000, Some("round_test_2".to_string()));
        assert_eq!(buffer2.raw_data.len(), 2048);

        // Test minimum size
        let buffer3: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(10, Some("round_test_3".to_string()));
        assert_eq!(buffer3.raw_data.len(), MIN_BLOCK);
    }

    #[test]
    fn test_offset_and_size_queries() {
        let mut buffer = create_test_buffer();
        let (_, key1, key2, _) = create_keys();

        // Test with non-existent key
        assert_eq!(buffer.offset(key1), None);
        assert_eq!(buffer.size(key1), None);

        // Add items
        let data1 = vec![1u8; 100];
        buffer.update(key1, &data1).unwrap();

        let offset1 = buffer.offset(key1).unwrap();
        let size1 = buffer.size(key1).unwrap();

        assert_eq!(offset1, 0); // First allocation
        assert!(size1 >= 100);
        assert!(size1.is_power_of_two());

        // Add another
        let data2 = vec![2u8; 300];
        buffer.update(key2, &data2).unwrap();

        let offset2 = buffer.offset(key2).unwrap();
        let size2 = buffer.size(key2).unwrap();

        assert_ne!(offset1, offset2);
        assert!(size2 >= 300);
        assert!(size2.is_power_of_two());

        // Remove and check
        buffer.remove(key1);
        assert_eq!(buffer.offset(key1), None);
        assert_eq!(buffer.size(key1), None);
    }

    #[test]
    fn test_update_smaller_data_clears_tail() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Insert larger data
        let large_data = vec![0xAA; 200];
        buffer.update(key1, &large_data).unwrap();

        let offset = buffer.offset(key1).unwrap();
        let size = buffer.size(key1).unwrap();

        // Update with smaller data
        let small_data = vec![0xBB; 50];
        buffer.update(key1, &small_data).unwrap();

        // Should reuse same allocation
        assert_eq!(buffer.offset(key1), Some(offset));
        assert_eq!(buffer.size(key1), Some(size));

        // First 50 bytes should be new data
        assert_eq!(&buffer.raw_data[offset..offset + 50], &small_data[..]);

        // Rest should be cleared to zero
        for i in 50..size {
            assert_eq!(
                buffer.raw_data[offset + i],
                0,
                "Byte at offset {} not cleared",
                i
            );
        }
    }

    #[test]
    fn blocks_and_capacities_have_the_sizes_of_their_kind() {
        let blocks = [0, 1, 256, 257, 1000, 1025];
        let (roomy, tight) = (Sizing::Roomy, Sizing::Tight);
        let sizes = |sizing: Sizing| blocks.map(|bytes| sizing.block(bytes).unwrap());
        assert_eq!(sizes(roomy), [256, 256, 256, 512, 1024, 2048]);
        assert_eq!(sizes(tight), [256, 256, 256, 512, 1024, 1280]);
        for sizing in [roomy, tight] {
            assert_eq!(sizing.block(usize::MAX), None);
            assert!(sizing.largest(usize::MAX) <= isize::MAX as usize);
            assert_eq!(sizing.largest(0), 256);
        }
        assert_eq!(roomy.largest(5000), 4096);
        assert_eq!(tight.largest(5000), 4864);
    }

    #[test]
    fn test_complex_allocation_deallocation_pattern() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(4096, Some("complex_pattern_test".to_string()));

        let mut key_map = SlotMap::new();
        let mut allocations = Vec::new();

        // Create a complex pattern of allocations
        for i in 0..10 {
            let key = key_map.insert(());
            let size = MIN_BLOCK * (1 << (i % 3)); // Sizes: 256, 512, 1024, 256, ...
            let data = vec![(i % 256) as u8; size];

            buffer.update(key, &data).unwrap();
            allocations.push((key, size));
        }

        // Remove some allocations in a pattern
        for i in (1..10).step_by(3) {
            buffer.remove(allocations[i].0);
        }

        // Add new allocations that might fit in gaps
        for i in 20..25 {
            let key = key_map.insert(());
            let size = MIN_BLOCK * (1 << (i % 2)); // Sizes: 256, 512, 256, ...
            let data = vec![(i % 256) as u8; size];

            let offset = buffer.update(key, &data).unwrap();

            // Verify data was written correctly
            for j in 0..size {
                assert_eq!(
                    buffer.raw_data[offset + j],
                    (i % 256) as u8,
                    "Data corruption at offset {}",
                    offset + j
                );
            }
        }
    }

    #[test]
    fn test_extreme_fragmentation_handling() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(8192, Some("fragmentation_test".to_string()));

        let mut key_map = SlotMap::new();
        let mut keys = Vec::new();

        // Create maximum fragmentation: allocate all MIN_BLOCK sized chunks
        let num_blocks = 8192 / MIN_BLOCK;
        for i in 0..num_blocks {
            let key = key_map.insert(());
            keys.push(key);
            buffer.update(key, &vec![i as u8; MIN_BLOCK]).unwrap();
        }

        // Remove every other block
        for i in (0..num_blocks).step_by(2) {
            buffer.remove(keys[i]);
        }

        // Try to allocate a larger block - should trigger growth
        let large_key = key_map.insert(());
        let large_data = vec![0xFF; MIN_BLOCK * 4];

        let offset = buffer.update(large_key, &large_data).unwrap();

        // Should have grown the buffer
        assert!(buffer.raw_data.len() > 8192);

        // Data should be intact
        assert_eq!(
            &buffer.raw_data[offset..offset + large_data.len()],
            &large_data[..]
        );
    }

    #[test]
    fn test_new_utility_methods() {
        let mut buffer = create_test_buffer();
        let (_, key1, key2, _) = create_keys();

        // Test is_empty and len
        assert!(buffer.is_empty());
        assert_eq!(buffer.len(), 0);

        buffer.update(key1, b"data1").unwrap();
        assert!(!buffer.is_empty());
        assert_eq!(buffer.len(), 1);

        buffer.update(key2, b"data2_longer").unwrap();
        assert_eq!(buffer.len(), 2);

        // Test contains_key
        assert!(buffer.contains_key(key1));
        assert!(buffer.contains_key(key2));

        // Test capacity
        assert_eq!(buffer.capacity(), 1024);

        // Test keys iterator
        let keys: Vec<_> = buffer.keys().collect();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&key1));
        assert!(keys.contains(&key2));

        buffer.remove(key1);
        assert_eq!(buffer.len(), 1);
        assert!(!buffer.contains_key(key1));
        assert!(buffer.contains_key(key2));
    }

    #[test]
    fn test_zero_sized_allocation() {
        let mut buffer = create_test_buffer();
        let (_, key1, _, _) = create_keys();

        // Zero-sized allocation should still work and allocate MIN_BLOCK
        buffer.update(key1, &[]).unwrap();

        assert!(buffer.contains_key(key1));
        assert_eq!(buffer.size(key1), Some(MIN_BLOCK));
        assert_eq!(buffer.offset(key1), Some(0));
    }

    #[test]
    fn test_maximum_fragmentation_recovery() {
        let mut buffer: DynamicStorageBuffer<TestKey> = DynamicStorageBuffer::new(2048, None);
        let mut key_map = SlotMap::new();
        let mut keys = Vec::new();

        // Create maximum fragmentation
        for i in 0..8 {
            let key = key_map.insert(());
            keys.push(key);
            buffer.update(key, &vec![i as u8; MIN_BLOCK]).unwrap();
        }

        // Remove alternating allocations
        for i in (0..8).step_by(2) {
            buffer.remove(keys[i]);
        }

        // Now we have fragmented memory - try to allocate something that fits
        let key_new = key_map.insert(());
        buffer.update(key_new, &vec![0xFF; MIN_BLOCK]).unwrap();

        // Should reuse one of the freed blocks
        let offset = buffer.offset(key_new).unwrap();
        assert!(offset % (MIN_BLOCK * 2) == 0, "Should reuse a freed block");
    }

    #[test]
    fn test_concurrent_like_access_pattern() {
        let mut buffer = create_test_buffer();
        let mut key_map = SlotMap::new();
        let mut operations = Vec::new();

        // Simulate mixed operations
        for i in 0..20 {
            let key = key_map.insert(());
            let size = 50 + (i * 17) % 200; // Varying sizes
            let data = vec![(i % 256) as u8; size];

            buffer.update(key, &data).unwrap();
            operations.push((key, data));

            // Sometimes remove older items
            if i > 5 && i % 3 == 0 {
                let idx = (i - 5) / 2;
                if idx < operations.len() {
                    buffer.remove(operations[idx].0);
                }
            }
        }

        // Verify remaining data integrity
        for (key, expected_data) in &operations {
            if let Some(offset) = buffer.offset(*key) {
                let actual = &buffer.raw_data[offset..offset + expected_data.len()];
                assert_eq!(actual, expected_data.as_slice());
            }
        }
    }

    #[test]
    fn test_growth_with_multiple_size_requirements() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(512, Some("multi_growth_test".to_string()));

        let (mut key_map, _, _, _) = create_keys();

        // Test that growth accommodates the required size
        let key1 = key_map.insert(());
        let huge_data = vec![0x42; 2048];

        buffer.update(key1, &huge_data).unwrap();

        // Buffer should have grown enough to accommodate the data
        assert!(buffer.raw_data.len() >= 2048);

        // Data should be stored correctly
        let offset = buffer.offset(key1).unwrap();
        assert_eq!(
            &buffer.raw_data[offset..offset + huge_data.len()],
            &huge_data[..]
        );
    }

    #[test]
    fn test_capacity_overflow_returns_error() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(MIN_BLOCK, Some("overflow_test".to_string()));

        // Exercise the real overflow path deterministically: asking to grow by
        // usize::MAX makes `old_cap + min_extra` and the subsequent doublings
        // overflow, which `grow` must surface as `CapacityOverflow` rather than
        // panicking.
        let result = buffer.grow(usize::MAX);
        assert_eq!(result, Err(DynamicStorageBufferError::CapacityOverflow));

        // Verify the error message remains meaningful.
        assert!(format!("{}", DynamicStorageBufferError::CapacityOverflow)
            .contains("capacity overflow"));
    }

    /// The cluster-paging streamer's contract: a subrange write lands in the
    /// CPU MIRROR (`raw_slice()` — what a pool RESIZE re-uploads wholesale),
    /// marks a precise dirty range, and never disturbs neighbouring bytes.
    /// The nanite-paging holes bug was exactly this write bypassing the
    /// mirror: the next resize re-uploaded stale mirror bytes over it.
    #[test]
    fn update_subrange_lands_in_the_mirror_and_survives_a_regrow() {
        let mut buffer: DynamicStorageBuffer<TestKey> =
            DynamicStorageBuffer::new(MIN_BLOCK, Some("subrange".to_string()));
        let mut sm = slotmap::SlotMap::<TestKey, ()>::with_key();
        let key = sm.insert(());
        let other = sm.insert(());

        buffer.update(key, &[0xAAu8; 512]).unwrap();
        buffer.take_dirty_ranges();

        // Patch a 64-byte window at offset 128 (a "slot" write).
        buffer.update_subrange(key, 128, &[0x5Au8; 64]).unwrap();

        let off = buffer.offset(key).unwrap();
        let mirror = buffer.raw_slice();
        assert!(mirror[off + 128..off + 192].iter().all(|&b| b == 0x5A));
        assert!(mirror[off..off + 128].iter().all(|&b| b == 0xAA));
        assert!(mirror[off + 192..off + 512].iter().all(|&b| b == 0xAA));

        // Dirty range covers exactly the patched window (4-byte aligned).
        let ranges = buffer.take_dirty_ranges();
        assert_eq!(ranges, vec![(off + 128, 64)]);

        // A GROW (what a later mesh insert triggers → full mirror re-upload)
        // must still see the patched bytes in the re-upload source.
        buffer.update(other, &vec![0x11u8; 8192]).unwrap();
        let off = buffer.offset(key).unwrap();
        assert!(
            buffer.raw_slice()[off + 128..off + 192]
                .iter()
                .all(|&b| b == 0x5A),
            "the resize re-upload source must carry the subrange write"
        );
    }

    #[test]
    fn update_subrange_rejects_out_of_bounds_and_unknown_keys() {
        let mut buffer: DynamicStorageBuffer<TestKey> = DynamicStorageBuffer::new(MIN_BLOCK, None);
        let mut sm = slotmap::SlotMap::<TestKey, ()>::with_key();
        let key = sm.insert(());
        let stranger = sm.insert(());
        buffer.update(key, &[0u8; 256]).unwrap();

        assert_eq!(
            buffer.update_subrange(key, 200, &[0u8; 100]),
            Err(DynamicStorageBufferError::SubrangeOutOfBounds),
            "past the entry's allocation"
        );
        assert_eq!(
            buffer.update_subrange(stranger, 0, &[0u8; 4]),
            Err(DynamicStorageBufferError::SubrangeOutOfBounds),
            "unknown key"
        );
        // In-bounds is fine right up to the allocation end.
        buffer.update_subrange(key, 192, &[7u8; 64]).unwrap();
    }

    const MB: usize = 1 << 20;

    /// The sizes of 600 shapes, a few large and many small, like in a real scene.
    fn shapes(random: &mut Random) -> Vec<usize> {
        (0..600)
            .map(|_| 4 * (64 << random.below(12)) + 4 * random.below(20_000))
            .collect()
    }

    /// The reason for `new_tight`: a block had up to twice the size of its data, and
    /// the buffer up to twice that of its blocks.
    #[test]
    fn a_tight_buffer_is_hardly_larger_than_its_data() {
        for seed in 1..20 {
            let mut random = Random(seed);
            let mut keys = SlotMap::<TestKey, ()>::new();
            let mut buffer = DynamicStorageBuffer::<TestKey>::new_tight(MB, None);
            let mut needed = 0;
            for size in shapes(&mut random) {
                buffer.update(keys.insert(()), &vec![1; size]).unwrap();
                needed += size;
            }
            assert!(needed > 20 * MB);
            assert!(buffer.used_size() <= needed + 600 * 256);
            assert!(buffer.capacity() * 100 <= needed * 126);
        }
        // Large ones have less to spare, in proportion.
        let mut keys = SlotMap::<TestKey, ()>::new();
        let mut buffer = DynamicStorageBuffer::<TestKey>::new_tight(MB, None);
        for _ in 0..137 {
            buffer.update(keys.insert(()), &vec![1; MB]).unwrap();
        }
        assert!(buffer.capacity() <= 154 * MB, "{}", buffer.capacity());
    }

    /// Growing copies everything, so it must not happen for every entry.
    #[test]
    fn a_tight_buffer_grows_seldom() {
        let mut keys = SlotMap::<TestKey, ()>::new();
        let mut buffer = DynamicStorageBuffer::<TestKey>::new_tight(256, None);
        let (mut times, mut copied) = (0, 0);
        for _ in 0..4000 {
            let before = buffer.capacity();
            buffer.update(keys.insert(()), &[1; 16 << 10]).unwrap();
            if buffer.capacity() != before {
                times += 1;
                copied += buffer.capacity();
            }
        }
        assert!(times < 40, "{times}");
        assert!(copied < 8 * buffer.capacity(), "{copied}");
    }

    /// What is free at the end counts when the buffer grows.
    #[test]
    fn growth_uses_the_free_end() {
        let mut keys = SlotMap::<TestKey, ()>::new();
        let mut buffer =
            DynamicStorageBuffer::<TestKey>::new_tight(4096, None).with_max_capacity(8192 + 255);
        buffer.update(keys.insert(()), &[1; 1024]).unwrap();
        // 3 KB are free, 7 KB are needed, and 8 KB is all there may be.
        let offset = buffer.update(keys.insert(()), &[2; 7168]).unwrap();
        assert_eq!((offset, buffer.capacity()), (1024, 8192));
        let full = buffer.update(keys.insert(()), &[3; 1]);
        assert_eq!(full, Err(DynamicStorageBufferError::CapacityOverflow));
        assert_eq!(buffer.capacity(), 8192);
    }

    #[test]
    fn clearing_keeps_the_kind_and_the_limit() {
        let mut keys = SlotMap::<TestKey, ()>::new();
        let mut buffer =
            DynamicStorageBuffer::<TestKey>::new_tight(1024, None).with_max_capacity(5000);
        buffer.update(keys.insert(()), &[1; 4000]).unwrap();
        buffer.clear();
        assert_eq!(buffer.capacity(), 1024);
        let key = keys.insert(());
        buffer.update(key, &[1; 700]).unwrap();
        assert_eq!(buffer.size(key), Some(768));
        assert!(buffer.update(keys.insert(()), &[1; 4300]).is_err());
    }

    /// Shapes that come and go for a long time, as in a streamed world, must not
    /// spread the holes so far that the buffer keeps growing. (A buddy allocator that
    /// was here before did not see all of what was freed: this made it double again
    /// and again.)
    #[test]
    fn coming_and_going_does_not_grow_a_buffer_without_end() {
        for (seed, sizing, limit) in [
            (1, Sizing::Tight, 1.35),
            (2, Sizing::Tight, 1.35),
            (3, Sizing::Tight, 1.35),
            (1, Sizing::Roomy, 2.0),
            (2, Sizing::Roomy, 2.0),
        ] {
            let mut random = Random(seed);
            let mut keys = SlotMap::<TestKey, ()>::new();
            let mut buffer = DynamicStorageBuffer::<TestKey>::with_sizing(MB, None, sizing);
            let mut live = Vec::new();
            for size in shapes(&mut random) {
                let key = keys.insert(());
                buffer.update(key, &vec![1; size]).unwrap();
                live.push(key);
            }
            let mut most = buffer.used_size();
            for _ in 0..40 {
                // A quarter goes, and about as much comes.
                for _ in 0..150 {
                    buffer.remove(live.swap_remove(random.below(live.len())));
                }
                for size in shapes(&mut random).into_iter().take(150) {
                    let key = keys.insert(());
                    buffer.update(key, &vec![1; size]).unwrap();
                    live.push(key);
                }
                most = most.max(buffer.used_size());
            }
            let ratio = buffer.capacity() as f64 / most as f64;
            assert!(ratio <= limit, "{sizing:?}: {ratio}");
        }
    }

    /// xorshift: the same numbers every time.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() >> 16) as usize % n
        }
    }

    /// Thousands of random changes against a simple model of what the buffer should
    /// hold, and against a GPU buffer that only gets what the buffer says has changed.
    #[test]
    fn random_changes_match_a_simple_model() {
        const EMPTY: u8 = 0xEE;
        for sizing in [Sizing::Roomy, Sizing::Tight] {
            for seed in 1..12 {
                let mut random = Random(seed);
                let mut keys = SlotMap::<TestKey, ()>::new();
                let mut buffer =
                    DynamicStorageBuffer::<TestKey, EMPTY>::with_sizing(1000, None, sizing)
                        .with_max_capacity(60_000);
                let mut model: Vec<(TestKey, Vec<u8>)> = Vec::new();
                let mut gpu = vec![0u8; 1000];
                for step in 0..1500 {
                    let most = 1 << (1 + random.below(12));
                    let data = vec![step as u8; random.below(most)];
                    let i = random.below(model.len().max(1));
                    match random.below(if model.is_empty() { 1 } else { 10 }) {
                        0..=3 => {
                            let key = keys.insert(());
                            if buffer.update(key, &data).is_ok() {
                                model.push((key, data));
                            } else {
                                assert!(!buffer.contains_key(key));
                            }
                        }
                        4..=5 => {
                            let key = model[i].0;
                            let (offset, size) =
                                (buffer.offset(key).unwrap(), buffer.size(key).unwrap());
                            if let Ok(now) = buffer.update(key, &data) {
                                if data.len() <= size {
                                    assert_eq!(now, offset, "it still fits, so it stays");
                                }
                                model[i].1 = data;
                            } else {
                                model.swap_remove(i);
                            }
                        }
                        6 => {
                            let (key, held) = &mut model[i];
                            let at = random.below(held.len() + 1);
                            let part = &data[..data.len().min(held.len() - at)];
                            buffer.update_subrange(*key, at, part).unwrap();
                            held[at..at + part.len()].copy_from_slice(part);
                        }
                        7 => {
                            let key = keys.insert(());
                            buffer.rekey(model[i].0, key);
                            model[i].0 = key;
                        }
                        _ => buffer.remove(model.swap_remove(i).0),
                    }

                    // Every byte is either in one entry or in one hole.
                    let mut parts: Vec<_> = buffer.free.iter().collect();
                    let mut taken = vec![false; buffer.capacity()];
                    for &(offset, size) in &parts {
                        assert!(buffer.raw_data[offset..offset + size]
                            .iter()
                            .all(|&b| b == EMPTY));
                        taken[offset..offset + size].fill(true);
                    }
                    assert_eq!(buffer.len(), model.len());
                    for (key, held) in &model {
                        let (offset, size) =
                            (buffer.offset(*key).unwrap(), buffer.size(*key).unwrap());
                        assert_eq!((offset % MIN_BLOCK, size % MIN_BLOCK), (0, 0));
                        let bytes = buffer.get(*key).unwrap();
                        assert_eq!(&bytes[..held.len()], &held[..]);
                        assert!(bytes[held.len()..].iter().all(|&b| b == EMPTY));
                        parts.push((offset, size));
                        taken[offset..offset + size].fill(true);
                    }
                    assert!(taken.iter().all(|&t| t));
                    let total: usize = parts.iter().map(|(_, size)| size).sum();
                    assert_eq!(total, buffer.capacity());
                    assert!(buffer.capacity() <= 60_000);

                    // Upload now and then, like a frame does.
                    if random.below(4) == 0 {
                        if let Some(size) = buffer.take_gpu_needs_resize() {
                            assert_eq!(size, buffer.capacity());
                            buffer.clear_dirty_ranges();
                            gpu = buffer.raw_slice().to_vec();
                        } else {
                            let ranges = buffer.take_dirty_ranges();
                            for &(offset, size) in &ranges {
                                assert_eq!((offset % 4, size % 4), (0, 0));
                                gpu[offset..offset + size]
                                    .copy_from_slice(&buffer.raw_slice()[offset..offset + size]);
                            }
                            buffer.recycle_dirty_ranges(ranges);
                        }
                        assert_eq!(gpu, buffer.raw_slice());
                    }
                }
            }
        }
    }
}
