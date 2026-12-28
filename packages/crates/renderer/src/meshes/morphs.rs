//! Morph target storage and GPU updates.

use std::sync::LazyLock;

use awsm_renderer_core::buffers::{BufferDescriptor, BufferUsage};
use awsm_renderer_core::renderer::AwsmRendererWebGpu;
use slotmap::{new_key_type, SecondaryMap, SlotMap};

use super::deform_data::{DeformData, DeformSliceKey};
use super::error::{AwsmMeshError, Result};
use crate::bind_groups::BindGroupCreate;
use crate::bind_groups::BindGroups;
use crate::buffer::dynamic_storage::DynamicStorageBuffer;
use crate::buffer::history::BufferHistory;
use crate::meshes::buffer_info::{MeshBufferGeometryMorphInfo, MeshBufferMaterialMorphInfo};
use crate::AwsmRendererLogging;

// The weights are dynamic and updated on a per-mesh basis as frequently as needed
// The values are essentially static, but may be sourced from different (large) buffers
// e.g. they are loaded up front per-gltf file
/// Geometry and material morph target storage.
pub struct Morphs {
    pub geometry: MorphData<GeometryMorphKey, MeshBufferGeometryMorphInfo>,
    pub material: MorphData<MaterialMorphKey, MeshBufferMaterialMorphInfo>,
}

impl Morphs {
    /// Creates morph target buffers. The geometry targets go into
    /// `deform_data`, the buffer the vertex stage reads skin weights from too.
    pub(crate) fn new(gpu: &AwsmRendererWebGpu, deform_data: DeformData) -> Result<Self> {
        Ok(Self {
            geometry: MorphData::new(gpu, deform_data)?,
            material: MorphData::new(gpu, DeformData::new(gpu, "Material Morph Values")?)?,
        })
    }

    /// Writes morph target data to the GPU, except the geometry target values:
    /// they go with the rest of the deform data
    /// (`Meshes::write_deform_data_gpu`).
    pub fn write_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        // Scenes without morph targets — the common case — pay nothing
        // beyond this two-load comparison. Skipping the inner
        // `write_gpu` calls avoids the per-frame initial-dirty
        // `writeBuffer` of the empty 4 kB starter buffer on the first
        // frame after construction, plus any future change to
        // `*_dirty` defaults can't accidentally trigger an empty
        // upload mid-session.
        if self.geometry.is_empty() && self.material.is_empty() {
            return Ok(());
        }
        self.geometry.write_gpu(
            logging,
            gpu,
            bind_groups,
            BindGroupCreate::GeometryMorphTargetWeightsResize,
        )?;
        self.material.write_gpu(
            logging,
            gpu,
            bind_groups,
            BindGroupCreate::MaterialMorphTargetWeightsResize,
        )?;
        self.material.values.write_gpu(
            logging,
            gpu,
            bind_groups,
            BindGroupCreate::MaterialMorphTargetValuesResize,
        )?;
        Ok(())
    }
}

/// Trait for morph info metadata.
pub trait MorphInfo: Clone {
    fn targets_len(&self) -> usize;
}

impl MorphInfo for MeshBufferGeometryMorphInfo {
    fn targets_len(&self) -> usize {
        self.targets_len
    }
}

impl MorphInfo for MeshBufferMaterialMorphInfo {
    fn targets_len(&self) -> usize {
        self.targets_len
    }
}

// COPY_SRC: the source of TAA's previous-weights copy (a usage flag only;
// nothing is copied unless TAA is on).
static BUFFER_USAGE_WEIGHTS: LazyLock<BufferUsage> = LazyLock::new(|| {
    BufferUsage::new()
        .with_storage()
        .with_copy_dst()
        .with_copy_src()
});

impl<Key: slotmap::Key, Info: MorphInfo> MorphData<Key, Info> {
    /// Initial size for morph weights buffer.
    pub const WEIGHTS_INITIAL_SIZE: usize = 4096; // 4kB is a good starting point

    /// Creates the weights buffer; the target values go into `values`.
    pub(crate) fn new(gpu: &AwsmRendererWebGpu, values: DeformData) -> Result<Self> {
        let gpu_buffer_weights = gpu.create_buffer(
            &BufferDescriptor::new(
                Some("Morph Weights"),
                Self::WEIGHTS_INITIAL_SIZE,
                *BUFFER_USAGE_WEIGHTS,
            )
            .into(),
        )?;

        Ok(Self {
            weights: DynamicStorageBuffer::new(
                Self::WEIGHTS_INITIAL_SIZE,
                Some("MorphWeights".to_string()),
            ),
            values,
            value_slices: SecondaryMap::new(),
            weights_dirty: true,
            infos: SlotMap::with_key(),
            gpu_buffer_weights,
            weights_uploader: crate::buffer::mapped_uploader::MappedUploader::new("Morph Weights"),
            weights_history: BufferHistory::new("Morph Weights (previous frame)"),
            track_deformed: false,
            deformed: Vec::new(),
        })
    }

    /// Mapped-ring upload telemetry for the morph weights buffer.
    pub fn weights_upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.weights_uploader.stats()
    }

    /// Returns morph info by key.
    pub fn get_info(&self, key: Key) -> Result<&Info> {
        self.infos
            .get(key)
            .ok_or_else(|| AwsmMeshError::MorphNotFound(format!("{:?}", key)))
    }

    /// Returns `true` when no morph data is registered. Cheap (one
    /// SlotMap length read); the morph `write_gpu` path uses this to
    /// skip its inner `geometry` + `material` writes entirely on
    /// scenes with no morph targets.
    pub fn is_empty(&self) -> bool {
        self.infos.is_empty()
    }

    /// Inserts morph data from f32 weights and values.
    pub fn insert(
        &mut self,
        morph_buffer_info: Info,
        weights: &[f32],
        values: &[f32],
    ) -> Result<Key> {
        let weights_u8 =
            unsafe { std::slice::from_raw_parts(weights.as_ptr() as *const u8, weights.len() * 4) };
        let values_u8 =
            unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, values.len() * 4) };

        self.insert_raw(morph_buffer_info, weights_u8, values_u8)
    }

    /// Inserts morph data from raw bytes. `weights` is `targets_len` little-endian
    /// f32s with **no** count word; the slot is stored as
    /// `[count, weight_0, .. weight_{n-1}]` — a leading `targets_len` count word
    /// the WGSL skips with `+ 1u`. Prepending it here is what sizes the slot for
    /// `n + 1` floats, so the shader and the per-frame update/read paths (which
    /// also skip index 0) stay in bounds — including when `n * 4` lands exactly on
    /// a 256-byte alloc unit (e.g. 64 targets). `values` carries no count word.
    pub fn insert_raw(
        &mut self,
        morph_buffer_info: Info,
        weights: &[u8],
        values: &[u8],
    ) -> Result<Key> {
        let targets = morph_buffer_info.targets_len();
        if weights.len() / 4 != targets {
            return Err(AwsmMeshError::MorphWeightsTargetsMismatch {
                weights: weights.len(),
                targets,
            });
        }

        // Store [count, weight_0, .. weight_{n-1}] to match the WGSL `+ 1u`
        // offset and the update/read paths that skip index 0.
        let mut weights_with_count = Vec::with_capacity(4 + weights.len());
        weights_with_count.extend_from_slice(&(targets as f32).to_le_bytes());
        weights_with_count.extend_from_slice(weights);

        let key = self.infos.insert(morph_buffer_info.clone());

        let slice = self
            .weights
            .update(key, &weights_with_count)
            .map_err(|e| AwsmMeshError::BufferCapacityOverflow(format!("morph weights: {e}")))
            .and_then(|_| {
                self.values.insert(values).map_err(|e| {
                    AwsmMeshError::BufferCapacityOverflow(format!("morph values: {e}"))
                })
            });
        match slice {
            Ok(slice) => self.value_slices.insert(key, slice),
            Err(e) => {
                // Roll back the info entry (and any successful weights write) so we don't
                // leak an orphaned key when a buffer update fails.
                self.weights.remove(key);
                self.infos.remove(key);
                return Err(e);
            }
        };

        self.weights_dirty = true;

        Ok(key)
    }

    /// Register a PER-INSTANCE morph entry over `source`'s targets (prefab
    /// clones): a fresh WEIGHTS slot seeded from `source`'s current weights —
    /// so each clone's morph animation state is independent — while the big
    /// target-delta stream is SHARED with `source`'s values slot (it's static
    /// geometry data, identical across clones).
    pub fn insert_instance(&mut self, source: Key) -> Result<Key> {
        let info = self.get_info(source)?.clone();
        // Snapshot [count, w_0, .. w_{n-1}] verbatim — the clone starts at the
        // source's CURRENT weights (matching how a duplicated mesh visually
        // matches its source at duplicate time).
        let weights_with_count = self
            .weights
            .get(source)
            .ok_or_else(|| AwsmMeshError::MorphNotFound(format!("{source:?}")))?
            .to_vec();
        let values = self.value_slice(source)?;

        let key = self.infos.insert(info);
        if let Err(e) = self
            .weights
            .update(key, &weights_with_count)
            .map_err(|e| AwsmMeshError::BufferCapacityOverflow(format!("morph weights: {e}")))
        {
            self.infos.remove(key);
            return Err(e);
        }
        self.values.retain(values);
        self.value_slices.insert(key, values);
        self.weights_dirty = true;
        Ok(key)
    }

    fn value_slice(&self, key: Key) -> Result<DeformSliceKey> {
        self.value_slices
            .get(key)
            .copied()
            .ok_or_else(|| AwsmMeshError::MorphNotFound(format!("{key:?}")))
    }

    /// Mapped-ring upload telemetry for the buffer holding the target values.
    pub fn values_upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.values.upload_stats()
    }

    /// Removes morph data by key.
    pub fn remove(&mut self, key: Key) {
        self.weights.remove(key);
        self.infos.remove(key);

        if let Some(slice) = self.value_slices.remove(key) {
            self.values.release(slice);
        }

        self.weights_dirty = true;
    }

    /// Returns the weights buffer offset for a morph key.
    pub fn weights_buffer_offset(&self, key: Key) -> Result<usize> {
        self.weights
            .offset(key)
            .ok_or_else(|| AwsmMeshError::MorphNotFound(format!("{:?}", key)))
    }

    /// Returns the values buffer offset for a morph key (for an instance, the
    /// shared data it reads).
    pub fn values_buffer_offset(&self, key: Key) -> Result<usize> {
        self.values
            .offset(self.value_slice(key)?)
            .ok_or_else(|| AwsmMeshError::MorphNotFound(format!("{:?}", key)))
    }

    /// Reads the current morph weights into a freshly-allocated `Vec<f32>`.
    /// Mirrors the slice layout that [`Self::update_morph_weights_with`]
    /// writes: the leading `targets_len` count word is skipped, so the
    /// returned vector holds exactly `targets_len()` weights. Returns the
    /// morph error if the key is unknown.
    pub fn read_morph_weights(&self, key: Key) -> Result<Vec<f32>> {
        let len = self.get_info(key).map(|info| info.targets_len())?;

        let slice_u8 = self
            .weights
            .get(key)
            .ok_or_else(|| AwsmMeshError::MorphNotFound(format!("{:?}", key)))?;

        // The buffer holds [count: f32, weight_0, .. weight_{len-1}] — read the
        // `len` weights after the leading count word. Decode each f32 from its
        // four little-endian bytes: the `u8` slice carries no `f32` alignment
        // guarantee, so casting its pointer to `*const f32` would be UB.
        let weights = (0..len)
            .map(|i| {
                let start = (i + 1) * 4;
                let bytes = slice_u8[start..start + 4].try_into().expect("4-byte chunk");
                f32::from_le_bytes(bytes)
            })
            .collect();
        Ok(weights)
    }

    /// Updates morph weights without writing to the GPU.
    pub fn update_morph_weights_with(
        &mut self,
        key: Key,
        f: impl FnOnce(&mut [f32]),
    ) -> Result<()> {
        let len = self.get_info(key).map(|info| info.targets_len())?;
        let track = self.track_deformed;
        let mut changed = false;

        self.weights.update_with_unchecked(key, |_, slice_u8| {
            // Layout is [count: f32, weight_0, .. weight_{len-1}]. Reinterpret the
            // bytes as `f32` in place — no copy, no alloc — on the per-frame morph
            // path. The `u8 -> f32` cast is sound because the pointer is 4-aligned:
            //  • offset: `DynamicStorageBuffer` starts every block at a
            //    multiple of MIN_BLOCK = 256, so every slot offset is a multiple of 256.
            //  • base: the backing `Vec<u8>` is >= 16-byte aligned on wasm32.
            // The debug_assert pins that invariant under test (it fires if the
            // allocator granularity or backing store ever changes); it compiles
            // out of release, so the hot path pays nothing for it.
            debug_assert!(
                slice_u8.as_ptr().cast::<f32>().is_aligned(),
                "morph weights buffer must be f32-aligned"
            );
            let weights_f32 = unsafe {
                std::slice::from_raw_parts_mut(slice_u8.as_mut_ptr() as *mut f32, len + 1)
            };

            // The first value is the count word; expose the `len` weights after it.
            if track {
                // TAA prep fallback: only a weight that changed deforms (a
                // driver re-writing the same weights each frame does not).
                let before = weights_f32[1..].to_vec();
                f(&mut weights_f32[1..]);
                changed = before[..] != weights_f32[1..];
            } else {
                f(&mut weights_f32[1..])
            }
        });
        if changed {
            self.deformed.push(key);
        }

        self.weights_dirty = true;

        Ok(())
    }

    // This *does* write to the gpu, should be called only once per frame
    // just write the entire buffer in one fell swoop
    fn write_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
        bind_group_create_weight_kind: BindGroupCreate,
    ) -> Result<()> {
        if self.weights_dirty {
            let _maybe_span_guard = if logging.cpu.sub_frame() {
                Some(tracing::span!(tracing::Level::INFO, "Morph Weights GPU write").entered())
            } else {
                None
            };

            let mut resized = false;
            if let Some(new_size) = self.weights.take_gpu_needs_resize() {
                let new = gpu.create_buffer(
                    &BufferDescriptor::new(Some("Morph Weights"), new_size, *BUFFER_USAGE_WEIGHTS)
                        .into(),
                )?;
                gpu.replace_buffer(&mut self.gpu_buffer_weights, new);

                bind_groups.mark_create(bind_group_create_weight_kind);
                resized = true;
            }
            if resized {
                self.weights.clear_dirty_ranges();
                gpu.write_buffer(
                    &self.gpu_buffer_weights,
                    None,
                    self.weights.raw_slice(),
                    None,
                    None,
                )?;
            } else {
                let ranges = self.weights.take_dirty_ranges();
                self.weights_uploader.write_dirty_ranges(
                    gpu,
                    &self.gpu_buffer_weights,
                    self.weights.raw_slice().len(),
                    self.weights.raw_slice(),
                    &ranges,
                )?;
                self.weights.recycle_dirty_ranges(ranges);
            }

            self.weights_dirty = false;
            self.weights_history.mark_written();
        }
        if self.weights_history.enabled() {
            // G10: new morph instances (and relocations) have no previous
            // weights.
            for (offset, size) in self.weights.take_new_allocations() {
                self.weights_history.mark_fresh(offset, size);
            }
        }
        Ok(())
    }
}

/// Morph target data and GPU buffers.
pub struct MorphData<Key: slotmap::Key, Info> {
    weights: DynamicStorageBuffer<Key>,
    /// The store holding the target deltas (geometry morphs share theirs with
    /// the skin weights).
    values: DeformData,
    /// Each entry's target deltas. An instance ([`Self::insert_instance`])
    /// owns its WEIGHTS (per-instance animation state) but holds its source's
    /// deltas, which are static geometry data.
    value_slices: SecondaryMap<Key, DeformSliceKey>,
    weights_dirty: bool,
    infos: SlotMap<Key, Info>,
    pub(crate) gpu_buffer_weights: web_sys::GpuBuffer,
    weights_uploader: crate::buffer::mapped_uploader::MappedUploader,
    /// TAA: last frame's weights (same layout and offsets as
    /// `gpu_buffer_weights`). Only the geometry morphs enable it (material
    /// morphs do not move vertices). Disabled, owning nothing, unless TAA is
    /// on.
    weights_history: BufferHistory,
    /// TAA prep-pass fallback only (03 §2.4): record which keys were written
    /// this frame (`take_deformed`), so a mesh is flagged non-rigid only while
    /// it deforms. Off (nothing recorded) otherwise.
    track_deformed: bool,
    deformed: Vec<Key>,
}

impl<Key: slotmap::Key, Info> MorphData<Key, Info> {
    /// Turns the previous-frame weights copy (TAA motion vectors) on or off.
    pub(crate) fn set_motion_history(&mut self, on: bool) {
        self.weights_history.set_enabled(on);
        self.weights.set_track_new_allocations(on);
    }

    /// See the `track_deformed` field (TAA prep-pass fallback).
    pub(crate) fn set_track_deformed(&mut self, on: bool) {
        self.track_deformed = on;
        self.deformed.clear();
    }

    /// The keys whose weights were written since the last call.
    pub(crate) fn take_deformed(&mut self) -> Vec<Key> {
        std::mem::take(&mut self.deformed)
    }

    /// The weights history and the current buffer's byte size, for the
    /// shared previous-frame buffer (`Transforms::sync_motion_buffer`).
    pub(crate) fn motion_history_mut(&mut self) -> (&mut BufferHistory, usize) {
        let size = self.weights.raw_slice().len();
        (&mut self.weights_history, size)
    }

    /// This morph's weights jumped: zero motion this frame.
    pub fn reset_history(&self, key: Key) {
        if let (Some(offset), Some(size)) =
            (self.weights.offset(key), self.weights.allocated_size(key))
        {
            self.weights_history.mark_fresh(offset, size);
        }
    }

    /// TAA frame-start fix-ups. No-op when TAA is off.
    pub(crate) fn record_history_frame_start(
        &self,
        encoder: &awsm_renderer_core::command::CommandEncoder,
    ) -> std::result::Result<(), awsm_renderer_core::error::AwsmCoreError> {
        self.weights_history.record_frame_start(
            encoder,
            &self.gpu_buffer_weights,
            self.weights.raw_slice().len(),
        )
    }

    /// The history and the current buffer's CPU mirror (the bytes as
    /// uploaded), for the motion-history self-check.
    pub(crate) fn motion_history_view(&self) -> (&BufferHistory, &[u8]) {
        (&self.weights_history, self.weights.raw_slice())
    }

    /// The frame that recorded this history's copies was submitted.
    pub(crate) fn history_frame_submitted(&self) {
        self.weights_history.frame_submitted();
    }

    /// TAA end-of-frame `current -> prev` copy. No-op when TAA is off.
    pub(crate) fn record_history_frame_end(
        &self,
        encoder: &awsm_renderer_core::command::CommandEncoder,
    ) -> std::result::Result<(), awsm_renderer_core::error::AwsmCoreError> {
        self.weights_history.record_frame_end(
            encoder,
            &self.gpu_buffer_weights,
            self.weights.raw_slice().len(),
        )
    }
}

new_key_type! {
    /// Opaque key for geometry morph targets.
    pub struct GeometryMorphKey;
}

new_key_type! {
    /// Opaque key for material morph targets.
    pub struct MaterialMorphKey;
}
