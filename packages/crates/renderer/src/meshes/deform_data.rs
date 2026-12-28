//! Per-vertex deformation data: refcounted slices of one GPU storage buffer.
//!
//! The vertex stage reads geometry-morph target deltas and skin joint
//! indices/weights from the same `deform_data: array<f32>` binding. They are
//! both static, geometry-shaped `f32` data, and sharing a buffer leaves the
//! vertex stage one storage buffer more (Chrome on Apple GPUs allows 10 per
//! stage). Both live in one allocator, so every offset is absolute, and offsets
//! never move when the buffer grows: nothing has to be re-patched because the
//! OTHER kind of data needed room.
//!
//! A slice can be shared: instances of a skinned or morphed mesh read the
//! source's data. The slice is freed with its last holder.

use std::{cell::RefCell, rc::Rc};

use awsm_renderer_core::{
    buffers::{BufferDescriptor, BufferUsage},
    error::AwsmCoreError,
    renderer::AwsmRendererWebGpu,
};
use slotmap::{new_key_type, SlotMap};

use crate::{
    bind_groups::{BindGroupCreate, BindGroups},
    buffer::{
        dynamic_storage::{DynamicStorageBuffer, DynamicStorageBufferError},
        mapped_staging_ring::UploadStats,
        mapped_uploader::MappedUploader,
    },
    AwsmRendererLogging,
};

new_key_type! {
    /// Opaque key of one refcounted slice.
    pub(crate) struct DeformSliceKey;
}

/// The CPU side: a refcount per slice over the allocator.
struct DeformSlices {
    holders: SlotMap<DeformSliceKey, u32>,
    data: DynamicStorageBuffer<DeformSliceKey>,
}

impl DeformSlices {
    fn new(initial_bytes: usize, max_bytes: usize, label: &str) -> Self {
        Self {
            holders: SlotMap::with_key(),
            data: DynamicStorageBuffer::new_tight(initial_bytes, Some(label.to_string()))
                .with_max_capacity(max_bytes),
        }
    }

    fn insert(&mut self, bytes: &[u8]) -> Result<DeformSliceKey, DynamicStorageBufferError> {
        let key = self.holders.insert(1);
        if let Err(e) = self.data.update(key, bytes) {
            self.holders.remove(key);
            return Err(e);
        }
        Ok(key)
    }

    fn retain(&mut self, key: DeformSliceKey) {
        if let Some(holders) = self.holders.get_mut(key) {
            *holders += 1;
        }
    }

    fn release(&mut self, key: DeformSliceKey) {
        let Some(holders) = self.holders.get_mut(key) else {
            return;
        };
        *holders -= 1;
        if *holders == 0 {
            self.holders.remove(key);
            self.data.remove(key);
        }
    }

    /// A slice only this holder reads: `None` if `key` already is one,
    /// otherwise a copy, which replaces the holder's claim on `key`.
    fn make_unique(
        &mut self,
        key: DeformSliceKey,
    ) -> Result<Option<DeformSliceKey>, DynamicStorageBufferError> {
        if self.holders.get(key).copied().unwrap_or(0) <= 1 {
            return Ok(None);
        }
        let bytes = self.data.get(key).unwrap_or_default().to_vec();
        let copy = self.insert(&bytes)?;
        self.release(key);
        Ok(Some(copy))
    }
}

/// The slices plus the GPU buffer they are uploaded to.
struct DeformStore {
    slices: DeformSlices,
    dirty: bool,
    gpu_buffer: web_sys::GpuBuffer,
    uploader: MappedUploader,
    label: &'static str,
}

/// Handle to a store of deformation slices. Clones share the store: the skins
/// and the geometry morphs each hold one.
#[derive(Clone)]
pub(crate) struct DeformData(Rc<RefCell<DeformStore>>);

impl DeformData {
    const INITIAL_SIZE: usize = 8 * 1024;

    pub(crate) fn new(
        gpu: &AwsmRendererWebGpu,
        label: &'static str,
    ) -> Result<Self, AwsmCoreError> {
        let limits = gpu.device.limits();
        let max_bytes = limits
            .max_storage_buffer_binding_size()
            .min(limits.max_buffer_size()) as usize;
        Ok(Self(Rc::new(RefCell::new(DeformStore {
            slices: DeformSlices::new(Self::INITIAL_SIZE, max_bytes, label),
            dirty: true,
            gpu_buffer: create_buffer(gpu, label, Self::INITIAL_SIZE)?,
            uploader: MappedUploader::new(label),
            label,
        }))))
    }

    /// Stores `bytes` in a slice of its own, held once.
    pub(crate) fn insert(&self, bytes: &[u8]) -> Result<DeformSliceKey, DynamicStorageBufferError> {
        let mut store = self.0.borrow_mut();
        store.dirty = true;
        store.slices.insert(bytes)
    }

    /// Adds a holder to a slice.
    pub(crate) fn retain(&self, key: DeformSliceKey) {
        self.0.borrow_mut().slices.retain(key);
    }

    /// Drops a holder; the last one frees the slice.
    pub(crate) fn release(&self, key: DeformSliceKey) {
        let mut store = self.0.borrow_mut();
        store.dirty = true;
        store.slices.release(key);
    }

    /// See [`DeformSlices::make_unique`].
    pub(crate) fn make_unique(
        &self,
        key: DeformSliceKey,
    ) -> Result<Option<DeformSliceKey>, DynamicStorageBufferError> {
        let mut store = self.0.borrow_mut();
        store.dirty = true;
        store.slices.make_unique(key)
    }

    /// A copy of the slice's bytes (padded to its allocation).
    pub(crate) fn read(&self, key: DeformSliceKey) -> Option<Vec<u8>> {
        self.0.borrow().slices.data.get(key).map(<[u8]>::to_vec)
    }

    /// Edits the slice in place, for all of its holders.
    pub(crate) fn update_with(&self, key: DeformSliceKey, f: impl FnOnce(&mut [u8])) {
        let mut store = self.0.borrow_mut();
        store.dirty = true;
        store
            .slices
            .data
            .update_with_unchecked(key, |_, bytes| f(bytes));
    }

    /// The slice's byte offset in the GPU buffer. Fixed for its lifetime.
    pub(crate) fn offset(&self, key: DeformSliceKey) -> Option<usize> {
        self.0.borrow().slices.data.offset(key)
    }

    pub(crate) fn gpu_buffer(&self) -> web_sys::GpuBuffer {
        self.0.borrow().gpu_buffer.clone()
    }

    pub(crate) fn upload_stats(&self) -> UploadStats {
        self.0.borrow().uploader.stats()
    }

    /// Uploads what changed, growing the GPU buffer (and marking `on_resize`)
    /// when needed. Free while no slice exists.
    pub(crate) fn write_gpu(
        &self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
        on_resize: BindGroupCreate,
    ) -> Result<(), AwsmCoreError> {
        let mut store = self.0.borrow_mut();
        if !store.dirty || store.slices.holders.is_empty() {
            return Ok(());
        }
        let _maybe_span_guard = logging.cpu.sub_frame().then(|| {
            tracing::span!(
                tracing::Level::INFO,
                "Deform Data GPU write",
                store = store.label
            )
            .entered()
        });

        let DeformStore {
            slices,
            gpu_buffer,
            uploader,
            label,
            ..
        } = &mut *store;
        let data = &mut slices.data;
        if let Some(new_size) = data.take_gpu_needs_resize() {
            gpu.replace_buffer(gpu_buffer, create_buffer(gpu, label, new_size)?);
            bind_groups.mark_create(on_resize);
            data.clear_dirty_ranges();
            gpu.write_buffer(gpu_buffer, None, data.raw_slice(), None, None)?;
        } else {
            let ranges = data.take_dirty_ranges();
            let raw = data.raw_slice();
            uploader.write_dirty_ranges(gpu, gpu_buffer, raw.len(), raw, &ranges)?;
            data.recycle_dirty_ranges(ranges);
        }
        store.dirty = false;
        Ok(())
    }
}

fn create_buffer(
    gpu: &AwsmRendererWebGpu,
    label: &str,
    size: usize,
) -> Result<web_sys::GpuBuffer, AwsmCoreError> {
    gpu.create_buffer(
        &BufferDescriptor::new(
            Some(label),
            size,
            BufferUsage::new().with_storage().with_copy_dst(),
        )
        .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slices(max_bytes: usize) -> DeformSlices {
        DeformSlices::new(512, max_bytes, "test")
    }

    fn bytes(value: u8, len: usize) -> Vec<u8> {
        vec![value; len]
    }

    /// A cloned skinned mesh shares its source's weights. Growing the buffer
    /// for morph data, then editing only the clone, must leave both reading
    /// the right data at offsets the mesh metadata already holds.
    #[test]
    fn growth_and_copy_on_write_keep_both_sharers_correct() {
        let mut s = slices(1 << 20);
        let weights = s.insert(&bytes(1, 300)).unwrap();
        let source_offset = s.data.offset(weights).unwrap();
        s.retain(weights); // the clone

        let morphs = s.insert(&bytes(2, 40_000)).unwrap();
        assert!(s.data.take_gpu_needs_resize().is_some(), "did not grow");
        assert_eq!(s.data.offset(weights), Some(source_offset));

        let own = s.make_unique(weights).unwrap().expect("was shared");
        s.data.update_with_unchecked(own, |_, b| b.fill(3));

        assert_eq!(s.data.offset(weights), Some(source_offset));
        assert_ne!(s.data.offset(own), Some(source_offset));
        assert_eq!(s.data.get(weights).unwrap()[..300], bytes(1, 300));
        assert_eq!(s.data.get(own).unwrap()[..300], bytes(3, 300));
        assert_eq!(s.data.get(morphs).unwrap()[..40_000], bytes(2, 40_000));
        // Both are sole holders now: nothing more to copy.
        assert_eq!(s.make_unique(weights), Ok(None));
        assert_eq!(s.make_unique(own), Ok(None));
    }

    /// The original may go before its instances: the data stays, in place.
    #[test]
    fn the_last_holder_frees_the_slice() {
        let mut s = slices(1 << 20);
        let key = s.insert(&bytes(7, 256)).unwrap();
        let offset = s.data.offset(key);
        s.retain(key);
        s.retain(key);
        s.release(key);
        s.release(key);
        assert_eq!(s.data.offset(key), offset);
        assert_eq!(s.data.get(key).unwrap(), bytes(7, 256));
        s.release(key);
        assert!(s.data.is_empty() && s.holders.is_empty());
        // A released key is dead, not recycled.
        s.release(key);
        s.retain(key);
        assert!(s.holders.is_empty());
    }

    /// Merging two buffers into one makes the one bigger: past what the device
    /// can bind, the insert fails and nothing is disturbed.
    #[test]
    fn growth_stops_at_the_device_limit() {
        // Not a size the buffer can have: it must stay below it.
        let mut s = slices(5000);
        let a = s.insert(&bytes(1, 2048)).unwrap();
        let before = s.data.capacity();
        assert!(before <= 5000);
        assert!(s.insert(&bytes(2, 4096)).is_err());
        assert_eq!(s.data.capacity(), before);
        assert_eq!(s.holders.len(), 1);
        assert_eq!(s.data.get(a).unwrap(), bytes(1, 2048));
        // What still fits is accepted.
        s.insert(&bytes(3, 2048)).unwrap();
    }
}
