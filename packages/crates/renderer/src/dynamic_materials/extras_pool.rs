//! The storage buffer behind custom materials' `BufferSlot`s.
//!
//! A material's slot reads a contiguous `u32` slice of this pool; the
//! generated `MaterialData` struct exposes it as `<slot>_offset: u32` +
//! `<slot>_length: u32`, and WGSL reads it with
//! `extras_load_f32(material.<slot>_offset + i)` and friends, in the fragment
//! and in the vertex hook.
//!
//! Two kinds of slice share the pool and its allocator:
//!
//! - **CPU words**, one slice per `(shader_id, slot)`, written with
//!   [`ExtrasPool::assign_or_update`].
//! - **GPU-written** slices ([`ExtrasPool::add_gpu_written`]), which the
//!   application's compute passes write and any material's slot can be bound
//!   to. Optionally with *history*: a second copy holding what the last frame
//!   drew, which the vertex hook reads when it is evaluated for TAA's motion
//!   vectors.
//!
//! Nothing here keeps a CPU copy of the pool. A CPU write goes straight to its
//! own range, so it never touches a neighbour, and growth copies the old
//! buffer on the GPU. Every operation takes effect at once, on the queue:
//! nothing is deferred to `render()`, so the buffer handle never changes while
//! a frame is being recorded. A slice's offset is fixed for its lifetime.
//!
//! Growth destroys the buffer it replaces. Using a stale handle is then a
//! WebGPU validation error rather than a write that goes nowhere.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use awsm_renderer_core::{
    buffers::{BufferDescriptor, BufferUsage},
    command::CommandEncoder,
    error::AwsmCoreError,
    keys::GpuWrittenBufferKey,
    renderer::AwsmRendererWebGpu,
};
use awsm_renderer_materials::{dynamic::BufferSlice, MaterialShaderId};
use slotmap::SlotMap;

/// Default extras-pool capacity in u32 words. 1 MiB = 262 144 u32s —
/// plenty for hand-authored sprite atlases, irregular-cell grids, and
/// the scattered tabular data a typical custom material reads.
pub const DEFAULT_CAPACITY_WORDS: u32 = 262_144;

static BUFFER_USAGE: LazyLock<BufferUsage> = LazyLock::new(|| {
    BufferUsage::new()
        .with_copy_dst()
        .with_copy_src()
        .with_storage()
});

/// Where to write a GPU-written slice this moment: bind `offset..offset +
/// size` (bytes) of `buffer` as a storage buffer, or copy into it.
///
/// Fetch it again whenever you record: adding a buffer or a material can grow
/// the pool, which replaces `buffer` and destroys the old one. `offset` and
/// `size` never change.
#[derive(Clone, Copy, Debug)]
pub struct GpuWrittenBuffer<'a> {
    pub buffer: &'a web_sys::GpuBuffer,
    /// Byte offset, a multiple of `minStorageBufferOffsetAlignment`.
    pub offset: usize,
    /// Byte size: 4 × the words asked for.
    pub size: usize,
}

struct GpuSlice {
    offset: u32,
    words: u32,
    /// Words the allocation takes, history included.
    allocated: u32,
    /// Offset of the last drawn contents, for a slice with history.
    previous: Option<u32>,
    /// No previous contents yet: the next frame draws it as standing still.
    fresh: Cell<bool>,
}

/// See the module docs.
pub struct ExtrasPool {
    pub(crate) buffer: web_sys::GpuBuffer,
    ranges: Ranges,
    /// `(shader_id, slot_index) → (offset, length)` of the CPU words.
    slices: HashMap<(MaterialShaderId, usize), (u32, u32)>,
    gpu_slices: SlotMap<GpuWrittenBufferKey, GpuSlice>,
    /// `minStorageBufferOffsetAlignment`, in words.
    align_words: u32,
    /// What each frame drew of the slices with history, kept until the frame
    /// ends. `Some` only while something reads the history.
    drawn: Option<(web_sys::GpuBuffer, u32)>,
}

/// A handle kept past [`crate::AwsmRenderer::remove_all`] must fail like one
/// kept past a growth.
impl Drop for ExtrasPool {
    fn drop(&mut self) {
        self.buffer.destroy();
        if let Some((drawn, _)) = &self.drawn {
            drawn.destroy();
        }
    }
}

impl ExtrasPool {
    /// Creates the pool with room for `capacity_words`.
    pub fn new(gpu: &AwsmRendererWebGpu, capacity_words: u32) -> Result<Self, AwsmCoreError> {
        let limits = gpu.device.limits();
        let max_words = (limits
            .max_storage_buffer_binding_size()
            .min(limits.max_buffer_size())
            / 4.0)
            .min(u32::MAX as f64 / 4.0) as u32;
        let capacity_words = capacity_words.clamp(1, max_words);
        Ok(Self {
            buffer: create_buffer(gpu, "ExtrasPool", capacity_words)?,
            ranges: Ranges::new(capacity_words, max_words),
            slices: HashMap::new(),
            gpu_slices: SlotMap::with_key(),
            align_words: (limits.min_storage_buffer_offset_alignment() / 4).max(1),
            drawn: None,
        })
    }

    /// Pool capacity in u32 words.
    pub fn capacity_words(&self) -> u32 {
        self.ranges.capacity
    }

    /// The CPU words' `(offset, length)` for `(shader_id, slot_index)`, if
    /// assigned. `None` means the slot is unassigned — the packer writes
    /// `(0, 0)` and the author's WGSL sees `<slot>_length == 0`.
    pub fn slice_for(&self, shader_id: MaterialShaderId, slot_index: usize) -> Option<(u32, u32)> {
        self.slices.get(&(shader_id, slot_index)).copied()
    }

    /// Writes `data` to the slice of `(shader_id, slot_index)`, allocating it
    /// first if there is none of that length. What happened is added to
    /// `outcome`, also when this fails: the pool may have grown before it.
    pub(crate) fn assign_or_update(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shader_id: MaterialShaderId,
        slot_index: usize,
        data: &[u32],
        outcome: &mut AssignOutcome,
    ) -> Result<(), ExtrasPoolError> {
        let length = data.len() as u32;
        let key = (shader_id, slot_index);
        let offset = match self.slices.get(&key).copied() {
            Some((offset, len)) if len == length => offset,
            old => {
                let offset = self.allocate(gpu, length, 1, &mut outcome.resized)?;
                if let Some((offset, len)) = old {
                    self.ranges.free(offset, len);
                    outcome.moved = true;
                }
                self.slices.insert(key, (offset, length));
                offset
            }
        };
        // SAFETY: the same memory, viewed as the bytes of its `u32`s.
        let bytes =
            unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 4) };
        // An exact write: neighbours may belong to the GPU.
        gpu.write_buffer(&self.buffer, Some(offset as usize * 4), bytes, None, None)
            .map_err(ExtrasPoolError::Core)
    }

    /// Frees the CPU words of `shader_id` (its registration is gone). Returns
    /// how many slices that was.
    pub fn drop_shader(&mut self, shader_id: MaterialShaderId) -> usize {
        let before = self.slices.len();
        let ranges = &mut self.ranges;
        self.slices.retain(|(sid, _), (offset, len)| {
            if *sid == shader_id {
                ranges.free(*offset, *len);
            }
            *sid != shader_id
        });
        before - self.slices.len()
    }

    /// Adds a GPU-written slice of `words`, zeroed. See
    /// [`crate::AwsmRenderer::add_gpu_written_buffer`].
    pub(crate) fn add_gpu_written(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        words: u32,
        history: bool,
        resized: &mut bool,
    ) -> Result<GpuWrittenBufferKey, ExtrasPoolError> {
        if words == 0 {
            return Err(ExtrasPoolError::Empty);
        }
        let too_big = || ExtrasPoolError::OutOfCapacity {
            needed: words,
            max: self.ranges.max,
        };
        let stride = words
            .checked_next_multiple_of(self.align_words)
            .ok_or_else(too_big)?;
        let allocated = if history {
            stride.checked_mul(2).ok_or_else(too_big)?
        } else {
            stride
        };
        let offset = self.allocate(gpu, allocated, self.align_words, resized)?;
        // The range may be a freed one. An encoder of its own, submitted now:
        // a clear recorded with the frame's uploads would run after whatever
        // the application submits before `render()`.
        let encoder = gpu.create_command_encoder(Some("ExtrasPool clear"));
        encoder.clear_buffer(&self.buffer, Some(offset * 4), Some(allocated * 4));
        gpu.submit_commands(&encoder.finish());
        Ok(self.gpu_slices.insert(GpuSlice {
            offset,
            words,
            allocated,
            previous: history.then_some(offset + stride),
            fresh: Cell::new(true),
        }))
    }

    /// Frees a GPU-written slice. `false` if `key` was already gone.
    pub(crate) fn remove_gpu_written(&mut self, key: GpuWrittenBufferKey) -> bool {
        match self.gpu_slices.remove(key) {
            Some(slice) => {
                self.ranges.free(slice.offset, slice.allocated);
                true
            }
            None => false,
        }
    }

    /// Where to write the slice now. `None` once it is removed.
    pub fn gpu_written(&self, key: GpuWrittenBufferKey) -> Option<GpuWrittenBuffer<'_>> {
        let slice = self.gpu_slices.get(key)?;
        Some(GpuWrittenBuffer {
            buffer: &self.buffer,
            offset: slice.offset as usize * 4,
            size: slice.words as usize * 4,
        })
    }

    /// The offsets a material bound to the slice packs. Without history, the
    /// previous-frame evaluation reads the current contents.
    pub(crate) fn gpu_written_slice(&self, key: GpuWrittenBufferKey) -> Option<BufferSlice> {
        let slice = self.gpu_slices.get(key)?;
        Some(BufferSlice {
            offset: slice.offset,
            length: slice.words,
            previous_offset: slice.previous.unwrap_or(slice.offset),
        })
    }

    /// The next frame draws the slice's contents as standing still.
    pub(crate) fn reset_history(&self, key: GpuWrittenBufferKey) {
        if let Some(slice) = self.gpu_slices.get(key) {
            slice.fresh.set(true);
        }
    }

    /// Before a frame is recorded: `wanted` = something reads the history this
    /// frame (TAA with vertex-hook vectors). Off costs nothing per frame.
    pub(crate) fn sync_history(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        wanted: bool,
    ) -> Result<(), AwsmCoreError> {
        let words: u32 = self.history_slices().map(|(slice, _, _)| slice.words).sum();
        if !wanted || words == 0 {
            if let Some((buffer, _)) = self.drawn.take() {
                buffer.destroy();
            }
            return Ok(());
        }
        match &self.drawn {
            Some((_, capacity)) if *capacity >= words => {}
            old => {
                // Just turned on: what `previous` holds is from long ago.
                if old.is_none() {
                    self.gpu_slices.values().for_each(|s| s.fresh.set(true));
                }
                let buffer = create_buffer(gpu, "ExtrasPool drawn history", words)?;
                if let Some((old, _)) = self.drawn.replace((buffer, words)) {
                    old.destroy();
                }
            }
        }
        Ok(())
    }

    /// Slices with history: `(slice, previous offset, offset in `drawn`)`.
    fn history_slices(&self) -> impl Iterator<Item = (&GpuSlice, u32, u32)> {
        let mut at = 0;
        self.gpu_slices.values().filter_map(move |slice| {
            let previous = slice.previous?;
            let entry = (slice, previous, at);
            at += slice.words;
            Some(entry)
        })
    }

    /// Once the application's own writes are recorded and before anything
    /// draws: keeps what this frame draws. (Keeping it here rather than
    /// copying at the end of the frame means a write recorded after the
    /// geometry pass does not pass for something that was on screen.)
    ///
    /// Through a second buffer because WebGPU does not copy within one.
    pub(crate) fn record_history_drawn(
        &self,
        encoder: &CommandEncoder,
    ) -> Result<(), AwsmCoreError> {
        let Some((drawn, _)) = &self.drawn else {
            return Ok(());
        };
        for (slice, previous, at) in self.history_slices() {
            let size = slice.words * 4;
            encoder.copy_buffer_to_buffer(&self.buffer, slice.offset * 4, drawn, at * 4, size)?;
            if slice.fresh.get() {
                encoder.copy_buffer_to_buffer(drawn, at * 4, &self.buffer, previous * 4, size)?;
            }
        }
        Ok(())
    }

    /// After the last pass: what this frame drew becomes the previous
    /// contents. An application that skips a step leaves the current contents
    /// alone, so the next frame has previous == current: no motion.
    pub(crate) fn record_history_frame_end(
        &self,
        encoder: &CommandEncoder,
    ) -> Result<(), AwsmCoreError> {
        let Some((drawn, _)) = &self.drawn else {
            return Ok(());
        };
        for (slice, previous, at) in self.history_slices() {
            encoder.copy_buffer_to_buffer(
                drawn,
                at * 4,
                &self.buffer,
                previous * 4,
                slice.words * 4,
            )?;
        }
        Ok(())
    }

    /// The frame was submitted. One that failed first leaves its slices fresh.
    pub(crate) fn history_frame_submitted(&self) {
        if self.drawn.is_some() {
            self.gpu_slices.values().for_each(|s| s.fresh.set(false));
        }
    }

    /// Takes `len` words, growing the pool if there is no gap for them.
    fn allocate(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        len: u32,
        align: u32,
        resized: &mut bool,
    ) -> Result<u32, ExtrasPoolError> {
        if let Some(offset) = self.ranges.allocate(len, align) {
            return Ok(offset);
        }
        let capacity =
            self.ranges
                .capacity_for(len, align)
                .ok_or(ExtrasPoolError::OutOfCapacity {
                    needed: len,
                    max: self.ranges.max,
                })?;
        let buffer = create_buffer(gpu, "ExtrasPool", capacity).map_err(ExtrasPoolError::Core)?;
        // Copied and submitted now, so the old buffer can go. Recorded with
        // the frame's uploads, the copy would run after the destroy and take
        // every upload of the frame down with it.
        let encoder = gpu.create_command_encoder(Some("ExtrasPool grow"));
        encoder
            .copy_buffer_to_buffer(&self.buffer, 0, &buffer, 0, self.ranges.capacity * 4)
            .map_err(ExtrasPoolError::Core)?;
        gpu.submit_commands(&encoder.finish());
        std::mem::replace(&mut self.buffer, buffer).destroy();
        *resized = true;
        self.ranges.grow(capacity);
        tracing::info!(
            target: "awsm_renderer::extras_pool",
            "ExtrasPool grew to {capacity} words ({} bytes)",
            capacity as usize * 4,
        );
        Ok(self
            .ranges
            .allocate(len, align)
            .expect("capacity_for made room"))
    }
}

fn create_buffer(
    gpu: &AwsmRendererWebGpu,
    label: &str,
    words: u32,
) -> Result<web_sys::GpuBuffer, AwsmCoreError> {
    gpu.create_buffer(&BufferDescriptor::new(Some(label), words as usize * 4, *BUFFER_USAGE).into())
}

/// First-fit allocator over `0..capacity` words. Neighbouring free ranges are
/// merged, so slices of any size can reuse freed space.
struct Ranges {
    capacity: u32,
    /// What the device can bind.
    max: u32,
    /// Free ranges, `offset → length`. Never adjacent, never empty.
    free: BTreeMap<u32, u32>,
}

impl Ranges {
    fn new(capacity: u32, max: u32) -> Self {
        Self {
            capacity,
            max,
            free: BTreeMap::from([(0, capacity)]),
        }
    }

    fn allocate(&mut self, len: u32, align: u32) -> Option<u32> {
        let (start, size, offset) = self.free.iter().find_map(|(&start, &size)| {
            let offset = start.checked_next_multiple_of(align)?;
            let end = offset.checked_add(len)?;
            (end <= start + size).then_some((start, size, offset))
        })?;
        self.free.remove(&start);
        if offset > start {
            self.free.insert(start, offset - start);
        }
        let (end, free_end) = (offset + len, start + size);
        if free_end > end {
            self.free.insert(end, free_end - end);
        }
        Some(offset)
    }

    fn free(&mut self, offset: u32, len: u32) {
        if len == 0 {
            return;
        }
        let (mut start, mut end) = (offset, offset + len);
        if let Some((&before, &size)) = self.free.range(..offset).next_back() {
            debug_assert!(before + size <= offset, "double free");
            if before + size == offset {
                self.free.remove(&before);
                start = before;
            }
        }
        if let Some(size) = self.free.remove(&end) {
            end += size;
        }
        self.free.insert(start, end - start);
    }

    /// The capacity (doubling, up to `max`) at which `len` fits.
    fn capacity_for(&self, len: u32, align: u32) -> Option<u32> {
        let tail = match self.free.last_key_value() {
            Some((&start, &size)) if start + size == self.capacity => start,
            _ => self.capacity,
        };
        let needed = tail.checked_next_multiple_of(align)?.checked_add(len)?;
        let mut capacity = self.capacity;
        while capacity < needed {
            if capacity >= self.max {
                return None;
            }
            capacity = capacity.saturating_mul(2).min(self.max);
        }
        Some(capacity)
    }

    fn grow(&mut self, capacity: u32) {
        let old = std::mem::replace(&mut self.capacity, capacity);
        self.free(old, capacity - old);
    }
}

/// What calls of [`ExtrasPool::assign_or_update`] did.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AssignOutcome {
    /// The pool grew: its buffer was replaced. Callers MUST mark
    /// [`crate::bind_groups::BindGroupCreate::ExtrasPoolResize`], or bind
    /// groups keep a destroyed buffer.
    pub resized: bool,
    /// A slot had a slice, and it is elsewhere now. Materials of its shader
    /// packed the old offset and must be packed again.
    pub moved: bool,
}

/// Errors produced by the extras-pool allocator.
#[derive(Debug, thiserror::Error)]
pub enum ExtrasPoolError {
    /// The pool cannot grow enough: it is bound whole, so it stays within the
    /// device's `maxStorageBufferBindingSize` and `maxBufferSize`.
    #[error("[extras-pool] no room for {needed} words: this device binds at most {max}")]
    OutOfCapacity {
        /// Words the slice needed.
        needed: u32,
        /// The most words the pool can have on this device.
        max: u32,
    },
    /// A GPU-written buffer needs at least one word.
    #[error("[extras-pool] a GPU-written buffer cannot be empty")]
    Empty,
    /// A GPU operation failed. The pool is unchanged.
    #[error("[extras-pool] gpu operation failed: {0:?}")]
    Core(AwsmCoreError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_neighbours_merge_and_are_reused_by_another_size() {
        let mut r = Ranges::new(1000, 1000);
        let a = r.allocate(100, 1).unwrap();
        let b = r.allocate(100, 1).unwrap();
        let c = r.allocate(100, 1).unwrap();
        assert_eq!((a, b, c), (0, 100, 200));
        // Freed in an order that merges with the range before, then after.
        r.free(a, 100);
        r.free(b, 100);
        assert_eq!(r.allocate(150, 1), Some(0));
        r.free(c, 100);
        r.free(0, 150);
        assert_eq!(r.free, BTreeMap::from([(0, 1000)]));
    }

    #[test]
    fn aligned_slices_leave_their_padding_free() {
        let mut r = Ranges::new(1000, 1000);
        assert_eq!(r.allocate(10, 1), Some(0));
        assert_eq!(r.allocate(64, 64), Some(64));
        // The gap before the aligned slice is still usable.
        assert_eq!(r.allocate(54, 1), Some(10));
        assert_eq!(r.allocate(1, 1), Some(128));
    }

    #[test]
    fn growth_keeps_offsets_and_stops_at_the_device_limit() {
        let mut r = Ranges::new(100, 350);
        let a = r.allocate(80, 1).unwrap();
        assert_eq!(r.allocate(64, 64), None);
        // 20 free words at the end count towards the need: 128 + 64 = 192.
        assert_eq!(r.capacity_for(64, 64), Some(200));
        r.grow(200);
        assert_eq!(r.allocate(64, 64), Some(128));
        assert_eq!(a, 0);
        // Doubling is clamped to the limit, and past it there is no room.
        assert_eq!(r.capacity_for(150, 1), Some(350));
        assert_eq!(r.capacity_for(159, 1), None);
        assert_eq!(r.capacity_for(u32::MAX, 64), None);
    }
}
