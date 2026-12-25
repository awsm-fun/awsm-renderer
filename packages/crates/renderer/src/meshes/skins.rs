//! Skinning data and GPU updates.

use std::{collections::HashMap, sync::LazyLock};

use awsm_renderer_core::{
    buffers::{BufferDescriptor, BufferUsage},
    error::AwsmCoreError,
    renderer::AwsmRendererWebGpu,
};
use glam::Mat4;
use slotmap::{new_key_type, DenseSlotMap, SecondaryMap};
use thiserror::Error;

use crate::{
    bind_groups::{AwsmBindGroupError, BindGroupCreate, BindGroups},
    buffer::dynamic_storage::{DynamicStorageBuffer, DynamicStorageBufferError},
    buffer::history::BufferHistory,
    meshes::deform_data::{DeformData, DeformSliceKey},
    transforms::TransformKey,
    AwsmRendererLogging,
};

/// Skinning data and GPU buffers.
pub struct Skins {
    skeleton_transforms: DenseSlotMap<SkinKey, Vec<TransformKey>>,
    /// Per-SKIN inverse bind matrices, index-aligned with the skin's joint
    /// list. Keyed by skin (not joint): glTF allows multiple skins to share
    /// the same joint nodes with DIFFERENT IBMs — gltfpack's
    /// KHR_mesh_quantization output does exactly this, baking each mesh's
    /// dequantization scale into its own skin's IBMs over one shared
    /// skeleton. Missing entries act as identity.
    inverse_bind_matrices: SecondaryMap<SkinKey, Vec<Mat4>>,
    sets_len: SecondaryMap<SkinKey, usize>,
    skin_matrices: DynamicStorageBuffer<SkinKey>,
    matrices_gpu_dirty: bool,
    /// Skins inserted since the last `update_transforms` pass. Each gets a
    /// ONE-SHOT full joint-matrix refresh (every joint, not just dirty ones)
    /// on the next pass: `insert` can only seed `inverse_bind` (joint worlds
    /// may not be derived yet mid-import), and an async insert can land AFTER
    /// the frame consumed its joints' dirty flags — leaving every un-animated
    /// joint's matrix as bare IBM forever (mesh renders collapsed/shredded;
    /// the editor's mid-session skinned imports hit exactly this).
    pending_full_refresh: Vec<SkinKey>,
    /// TAA prep-pass fallback only (03 §2.4): record which keys were written
    /// this frame (`take_deformed`), so a mesh is flagged non-rigid only while
    /// it deforms. Off (nothing recorded) otherwise.
    track_deformed: bool,
    deformed: Vec<SkinKey>,
    /// Where the per-vertex joint/weight streams live: a buffer shared with
    /// the geometry-morph targets.
    deform_data: DeformData,
    /// Each skin's joint/weight stream. An instance skin
    /// ([`Self::insert_instance`]) holds its source's slice instead of a copy:
    /// the stream is geometry-shaped and identical across clones; only the
    /// joint-matrix palette is per-instance.
    joint_index_weights: SecondaryMap<SkinKey, DeformSliceKey>,
    pub(crate) matrices_gpu_buffer: web_sys::GpuBuffer,
    matrices_uploader: crate::buffer::mapped_uploader::MappedUploader,
    /// TAA: last frame's joint matrices (same layout and offsets as
    /// `matrices_gpu_buffer`). Disabled, owning nothing, unless TAA is on.
    matrices_history: BufferHistory,
    // (No special case for skins the skip gate skipped: `prev` mirrors the
    // matrices the GPU actually drew with last frame, so a skin that resumes
    // after skipped frames gets the vector of the pose step it really shows.
    // Marking it fresh instead gave cadence-gated skins zero vectors on every
    // update frame.)
}

// COPY_SRC: the source of TAA's previous-joint-matrix copy (a usage flag only;
// nothing is copied unless TAA is on).
static BUFFER_USAGE: LazyLock<BufferUsage> = LazyLock::new(|| {
    BufferUsage::new()
        .with_storage()
        .with_copy_dst()
        .with_copy_src()
});
impl Skins {
    /// Initial size for skin matrix storage.
    pub const SKIN_MATRICES_INITIAL_SIZE: usize = 16 * 4 * 32; // 32 elements is a good starting point

    /// Creates skin buffers. The joint/weight streams go into `deform_data`.
    pub(crate) fn new(gpu: &AwsmRendererWebGpu, deform_data: DeformData) -> Result<Self> {
        let matrices_gpu_buffer = gpu.create_buffer(
            &BufferDescriptor::new(
                Some("Skin Matrices"),
                Self::SKIN_MATRICES_INITIAL_SIZE,
                *BUFFER_USAGE,
            )
            .into(),
        )?;

        Ok(Self {
            skeleton_transforms: DenseSlotMap::with_key(),
            inverse_bind_matrices: SecondaryMap::new(),
            sets_len: SecondaryMap::new(),
            skin_matrices: DynamicStorageBuffer::new(
                Self::SKIN_MATRICES_INITIAL_SIZE,
                Some("Skin Matrices".to_string()),
            ),
            matrices_gpu_dirty: true,
            pending_full_refresh: Vec::new(),
            track_deformed: false,
            deformed: Vec::new(),
            deform_data,
            joint_index_weights: SecondaryMap::new(),
            matrices_gpu_buffer,
            matrices_uploader: crate::buffer::mapped_uploader::MappedUploader::new("Skin Matrices"),
            matrices_history: BufferHistory::new("Skin Matrices (previous frame)"),
        })
    }

    /// Mapped-ring upload telemetry for the skin matrices buffer.
    pub fn matrices_upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.matrices_uploader.stats()
    }

    /// Inserts a skin and returns its key.
    pub fn insert(
        &mut self,
        skeleton_joint_transforms: Vec<TransformKey>,
        inverse_bind_matrices: &[Mat4],
        set_len: usize,
        joint_index_weights: &[u8],
    ) -> Result<SkinKey> {
        let skin_key = self.insert_skeleton(skeleton_joint_transforms, inverse_bind_matrices)?;

        match self.deform_data.insert(joint_index_weights) {
            Ok(slice) => self.joint_index_weights.insert(skin_key, slice),
            Err(e) => {
                // Roll back partial state so a failed allocation doesn't leave an orphan skin.
                self.skin_matrices.remove(skin_key);
                self.skeleton_transforms.remove(skin_key);
                self.inverse_bind_matrices.remove(skin_key);
                return Err(weights_overflow(e));
            }
        };

        self.sets_len.insert(skin_key, set_len);
        self.pending_full_refresh.push(skin_key);

        self.matrices_gpu_dirty = true;
        Ok(skin_key)
    }

    /// Register a PER-INSTANCE skin over `instance_joints` (a cloned skeleton),
    /// SHARING `source_skin`'s per-vertex joint/weight stream instead of
    /// duplicating it — the stream is geometry-shaped and identical across
    /// prefab clones, so only the joint-matrix palette (uploaded here, refreshed
    /// per frame from the instance joints) is per-instance GPU data. The
    /// instance binds at the same rest pose as the source (same IBMs, in the
    /// source's joint-array order — `instance_joints` must pair 1:1 with it).
    pub fn insert_instance(
        &mut self,
        source_skin: SkinKey,
        instance_joints: Vec<TransformKey>,
    ) -> Result<SkinKey> {
        let ibms = self.read_inverse_bind_matrices(source_skin)?;
        if ibms.len() != instance_joints.len() {
            return Err(AwsmSkinError::SkinJointMatrixMismatch {
                skin_key: source_skin,
                matrix_len: ibms.len(),
                joint_len: instance_joints.len(),
            });
        }
        let set_len = self.sets_len(source_skin)?;
        let weights = self.weights_slice(source_skin)?;

        let skin_key = self.insert_skeleton(instance_joints, &ibms)?;
        self.deform_data.retain(weights);
        self.joint_index_weights.insert(skin_key, weights);

        self.sets_len.insert(skin_key, set_len);
        self.pending_full_refresh.push(skin_key);
        self.matrices_gpu_dirty = true;
        Ok(skin_key)
    }

    fn weights_slice(&self, skin_key: SkinKey) -> Result<DeformSliceKey> {
        self.joint_index_weights
            .get(skin_key)
            .copied()
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))
    }

    /// Shared skeleton half of [`Self::insert`] / [`Self::insert_instance`]:
    /// registers the joint list + IBMs and uploads the initial joint-matrix
    /// palette (bare IBMs; the one-shot `pending_full_refresh` in
    /// `update_transforms` folds in the joint worlds). Does NOT touch the
    /// weights stream, `sets_len`, or the refresh queue.
    fn insert_skeleton(
        &mut self,
        skeleton_joint_transforms: Vec<TransformKey>,
        inverse_bind_matrices: &[Mat4],
    ) -> Result<SkinKey> {
        let len = skeleton_joint_transforms.len();
        let mut initial_fill = Vec::with_capacity(len * 16 * 4);
        // Index-aligned per-skin IBMs (identity where the source has none) —
        // no cross-skin divergence check: skins legitimately share joints
        // with different IBMs (see the field doc).
        let mut skin_ibms = Vec::with_capacity(len);

        for index in 0..len {
            let joint_matrix = inverse_bind_matrices
                .get(index)
                .cloned()
                .unwrap_or(Mat4::IDENTITY);

            let bytes = unsafe {
                std::slice::from_raw_parts(joint_matrix.as_ref().as_ptr() as *const u8, 16 * 4)
            };
            initial_fill.extend_from_slice(bytes);
            skin_ibms.push(joint_matrix);
        }

        let skin_key = self.skeleton_transforms.insert(skeleton_joint_transforms);
        self.inverse_bind_matrices.insert(skin_key, skin_ibms);

        if let Err(e) = self
            .skin_matrices
            .update(skin_key, &initial_fill)
            .map_err(|e| AwsmSkinError::BufferCapacityOverflow(format!("skin matrices: {e}")))
        {
            // Roll back partial state so a failed allocation doesn't leave an orphan skin.
            self.skin_matrices.remove(skin_key);
            self.skeleton_transforms.remove(skin_key);
            self.inverse_bind_matrices.remove(skin_key);
            return Err(e);
        }

        self.matrices_gpu_dirty = true;
        Ok(skin_key)
    }

    /// Raw copy of a skin's packed per-vertex joint/weight stream. Layout per
    /// ORIGINAL vertex, per set: 4 × (u32 joint index, f32 weight), little-
    /// endian — 32 bytes per set per vertex (see renderer-gltf buffers/skin.rs,
    /// which packs it, and shared_wgsl/vertex/skin.wgsl, which consumes it).
    pub fn read_joint_index_weights(&self, skin_key: SkinKey) -> Result<Vec<u8>> {
        self.deform_data
            .read(self.weights_slice(skin_key)?)
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))
    }

    /// CPU copy of the skin's joint-matrix palette (one `joint_world × IBM`
    /// `Mat4` per joint, in the skin's joint-array order) — exactly the
    /// matrices GPU skinning reads. For CPU-side posed-position math: a rest
    /// vertex's deformed WORLD position is `Σ wᵢ · Mᵢ · rest_p` (skinned
    /// vertices are world-space; no node model matrix applies — see
    /// shared_wgsl/vertex/apply_vertex.wgsl).
    pub fn read_joint_matrices(&self, skin_key: SkinKey) -> Result<Vec<Mat4>> {
        let bytes = self
            .skin_matrices
            .get(skin_key)
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))?;
        Ok(bytes
            .chunks_exact(64)
            .map(|c| {
                let mut f = [0.0f32; 16];
                for (i, ch) in c.chunks_exact(4).enumerate() {
                    f[i] = f32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                }
                Mat4::from_cols_array(&f)
            })
            .collect())
    }

    /// The joint `TransformKey`s of a skin, in the skin's joint-array order —
    /// the same order [`Self::read_inverse_bind_matrices`] returns IBMs in.
    /// Prefab instancing reads these to know which joints to clone into a fresh
    /// per-instance skeleton, then `insert`s a new skin over the clones so each
    /// instance deforms independently of the template.
    pub fn read_joint_transforms(&self, skin_key: SkinKey) -> Result<Vec<TransformKey>> {
        self.skeleton_transforms
            .get(skin_key)
            .map(|v| v.to_vec())
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))
    }

    /// The inverse-bind matrices of a skin, in joint-array order (identity for
    /// any joint that had none). Pairs 1:1 with [`Self::read_joint_transforms`]
    /// — the input a per-instance `insert` needs so a cloned skeleton binds at
    /// the same rest pose as the template.
    pub fn read_inverse_bind_matrices(&self, skin_key: SkinKey) -> Result<Vec<Mat4>> {
        let joints = self
            .skeleton_transforms
            .get(skin_key)
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))?;
        let ibms = self.inverse_bind_matrices.get(skin_key);
        Ok((0..joints.len())
            .map(|index| {
                ibms.and_then(|v| v.get(index))
                    .copied()
                    .unwrap_or(Mat4::IDENTITY)
            })
            .collect())
    }

    /// Copy-on-write for a joint/weight stream shared between a skin and its
    /// instances (see [`Self::insert_instance`]): gives `skin_key` its OWN
    /// copy, so a following [`Self::update_joint_index_weights_with`] edits
    /// only this skin. Works on the original as on an instance. Returns
    /// `false` (no-op) when no other skin reads the stream.
    ///
    /// On `true`, this skin's [`Self::joint_index_weights_offset`] CHANGED —
    /// the caller must re-patch any geometry meta that baked the old offset
    /// (see `AwsmRenderer::update_skin_weights`, which does).
    pub fn make_weights_owned(&mut self, skin_key: SkinKey) -> Result<bool> {
        let shared = self.weights_slice(skin_key)?;
        let own = self
            .deform_data
            .make_unique(shared)
            .map_err(weights_overflow)?;
        if let Some(own) = own {
            self.joint_index_weights.insert(skin_key, own);
        }
        Ok(own.is_some())
    }

    /// In-place edit of the packed joint/weight stream (same layout as
    /// [`Self::read_joint_index_weights`]). The next frame uploads it, so live
    /// skinned meshes re-deform immediately. Does nothing for an unknown skin.
    ///
    /// NOTE: a skin and its instances ([`Self::insert_instance`]) SHARE the
    /// stream — this edits it for all of them. For a per-instance edit, call
    /// [`Self::make_weights_owned`] first (the editor's weight-edit command
    /// does, via `AwsmRenderer::update_skin_weights`).
    pub fn update_joint_index_weights_with(
        &mut self,
        skin_key: SkinKey,
        f: impl FnOnce(&mut [u8]),
    ) {
        if let Ok(slice) = self.weights_slice(skin_key) {
            self.deform_data.update_with(slice, f);
        }
    }

    pub fn sets_len(&self, skin_key: SkinKey) -> Result<usize> {
        self.sets_len
            .get(skin_key)
            .cloned()
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))
    }

    /// Returns the GPU buffer offset for joint matrices.
    pub fn joint_matrices_offset(&self, skin_key: SkinKey) -> Result<usize> {
        self.skin_matrices
            .offset(skin_key)
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))
    }

    /// Returns the GPU buffer offset for joint index/weight data (for an
    /// instance skin, the shared data it reads).
    pub fn joint_index_weights_offset(&self, skin_key: SkinKey) -> Result<usize> {
        self.deform_data
            .offset(self.weights_slice(skin_key)?)
            .ok_or(AwsmSkinError::SkinNotFound(skin_key))
    }

    /// Iterates every live `SkinKey`. Cheap — used by
    /// `Meshes::update_world`'s skinning-LOD gate to discover the set
    /// of skins that exist this frame.
    pub fn iter_skin_keys(&self) -> impl Iterator<Item = SkinKey> + '_ {
        self.skeleton_transforms.keys()
    }

    /// Updates skin matrices from dirty joint transforms.
    ///
    /// `should_update_skin` is consulted once per `SkinKey` and lets the
    /// caller throttle expensive skin matrix refreshes for distant /
    /// low-coverage characters. Default predicate `|_| true`
    /// preserves the previous behaviour.
    pub fn update_transforms(
        &mut self,
        dirty_skin_joints: &HashMap<TransformKey, Mat4>,
        transforms: &crate::transforms::Transforms,
        mut should_update_skin: impl FnMut(SkinKey) -> bool,
    ) {
        // One-shot full seed for freshly inserted skins — every joint, from the
        // CURRENT derived worlds, bypassing the dirty set AND the skip gate
        // (this is a correctness seed, not a per-frame refresh). See the field
        // doc on `pending_full_refresh` for why insert can't do this itself.
        for skin_key in std::mem::take(&mut self.pending_full_refresh) {
            let Some(transform_keys) = self.skeleton_transforms.get(skin_key) else {
                continue;
            };
            if self.track_deformed {
                self.deformed.push(skin_key);
            }
            for (index, transform_key) in transform_keys.clone().iter().enumerate() {
                let Ok(world_mat) = transforms.get_world(*transform_key).copied() else {
                    continue;
                };
                let world_matrix = match self
                    .inverse_bind_matrices
                    .get(skin_key)
                    .and_then(|ibms| ibms.get(index))
                    .cloned()
                {
                    Some(ibm) => world_mat * ibm,
                    None => world_mat,
                };
                let bytes = unsafe {
                    std::slice::from_raw_parts(world_matrix.as_ref().as_ptr() as *const u8, 16 * 4)
                };
                self.skin_matrices
                    .update_with_unchecked(skin_key, |_, matrices| {
                        let start = index * 16 * 4;
                        matrices[start..start + (16 * 4)].copy_from_slice(bytes);
                    });
                self.matrices_gpu_dirty = true;
            }
        }
        // Diagnostic counters for the editor's pose-doesn't-deform class of bug:
        // a non-empty dirty set that matches ZERO registered joints means the
        // writer (e.g. the editor's skin bridge) is using different
        // TransformKeys than the skin registered — silently nothing updates.
        let mut matched = 0usize;
        let mut skipped_skins = 0usize;
        // different skins can theoretically share the same joint, so, iterate over them all
        for (skin_key, transform_keys) in self.skeleton_transforms.iter() {
            if !should_update_skin(skin_key) {
                skipped_skins += 1;
                continue;
            }
            let mut skin_deformed = false;
            for (index, transform_key) in transform_keys.iter().enumerate() {
                if let Some(world_mat) = dirty_skin_joints.get(transform_key) {
                    matched += 1;
                    // could cache this for revisited joints, but, it's not a huge deal - might even be faster to redo the math
                    let world_matrix = match self
                        .inverse_bind_matrices
                        .get(skin_key)
                        .and_then(|ibms| ibms.get(index))
                        .cloned()
                    {
                        Some(inverse_bind_matrix) => *world_mat * inverse_bind_matrix,
                        None => *world_mat,
                    };

                    // just overwrite this one matrix
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            world_matrix.as_ref().as_ptr() as *const u8,
                            16 * 4,
                        )
                    };

                    let track = self.track_deformed;
                    self.skin_matrices
                        .update_with_unchecked(skin_key, |_, matrices| {
                            let start = index * 16 * 4;
                            let slot = &mut matrices[start..start + (16 * 4)];
                            // TAA prep fallback: a rewrite of the same pose
                            // (e.g. a paused clip) is not a deformation.
                            if track && slot != bytes {
                                skin_deformed = true;
                            }
                            slot.copy_from_slice(bytes);
                        });

                    self.matrices_gpu_dirty = true;
                }
            }

            if skin_deformed && self.track_deformed {
                self.deformed.push(skin_key);
            }

            //tracing::info!("{:#?}", u8_to_f32_vec(&self.skin_matrices.raw_slice()[self.skin_matrices.offset(skin_key).unwrap()..]).chunks(16).take(2).collect::<Vec<_>>());
        }
        if matched > 0 || skipped_skins > 0 {
            tracing::debug!(
                "skins.update_transforms: {} joint matrices updated, {} skins skipped (dirty set: {})",
                matched,
                skipped_skins,
                dirty_skin_joints.len(),
            );
        }
    }

    /// Returns `true` when no skin is registered. Cheap (one DenseSlotMap
    /// length read); used by `write_gpu` to skip its work entirely on
    /// scenes without any skinned meshes.
    pub fn is_empty(&self) -> bool {
        self.skeleton_transforms.is_empty()
    }

    /// Writes the joint matrices to the GPU (the joint/weight streams go with
    /// the rest of the deform data, `Meshes::write_deform_data_gpu`).
    pub fn write_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        // Scenes without any skins — the common case — pay nothing
        // beyond this length read. Skipping the inner writes avoids the
        // first-frame `writeBuffer` of the empty 2 kB starter buffer
        // (`matrices_gpu_dirty` defaults to `true` at construction).
        if self.is_empty() {
            return Ok(());
        }
        if self.matrices_gpu_dirty {
            let _maybe_span_guard = if logging.cpu.sub_frame() {
                Some(tracing::span!(tracing::Level::INFO, "Skin Matrices GPU write").entered())
            } else {
                None
            };

            let mut resized = false;
            if let Some(new_size) = self.skin_matrices.take_gpu_needs_resize() {
                let new = gpu.create_buffer(
                    &BufferDescriptor::new(Some("Skins"), new_size, *BUFFER_USAGE).into(),
                )?;
                gpu.replace_buffer(&mut self.matrices_gpu_buffer, new);

                bind_groups.mark_create(BindGroupCreate::SkinJointMatricesResize);
                resized = true;
            }

            if resized {
                self.skin_matrices.clear_dirty_ranges();
                gpu.write_buffer(
                    &self.matrices_gpu_buffer,
                    None,
                    self.skin_matrices.raw_slice(),
                    None,
                    None,
                )?;
            } else {
                let ranges = self.skin_matrices.take_dirty_ranges();
                self.matrices_uploader.write_dirty_ranges(
                    gpu,
                    &self.matrices_gpu_buffer,
                    self.skin_matrices.raw_slice().len(),
                    self.skin_matrices.raw_slice(),
                    &ranges,
                )?;
                self.skin_matrices.recycle_dirty_ranges(ranges);
            }

            self.matrices_gpu_dirty = false;
            self.matrices_history.mark_written();
        }
        if self.matrices_history.enabled() {
            // G10: new skins (and skin instances) have no previous pose.
            for (offset, size) in self.skin_matrices.take_new_allocations() {
                self.matrices_history.mark_fresh(offset, size);
            }
        }

        Ok(())
    }

    /// Turns the previous-frame copy (TAA motion vectors) on or off.
    pub(crate) fn set_motion_history(&mut self, on: bool) {
        self.matrices_history.set_enabled(on);
        self.skin_matrices.set_track_new_allocations(on);
    }

    /// See the `track_deformed` field (TAA prep-pass fallback).
    pub(crate) fn set_track_deformed(&mut self, on: bool) {
        self.track_deformed = on;
        self.deformed.clear();
    }

    /// The skins whose joint matrices were written since the last call.
    pub(crate) fn take_deformed(&mut self) -> Vec<SkinKey> {
        std::mem::take(&mut self.deformed)
    }

    /// The joint-matrix history and the current buffer's byte size, for the
    /// shared previous-frame buffer (`Transforms::sync_motion_buffer`).
    pub(crate) fn motion_history_mut(&mut self) -> (&mut BufferHistory, usize) {
        let size = self.skin_matrices.raw_slice().len();
        (&mut self.matrices_history, size)
    }

    /// The skin's pose jumped: zero motion this frame. No-op when TAA is off.
    pub fn reset_history(&self, key: SkinKey) {
        if let (Some(offset), Some(size)) = (
            self.skin_matrices.offset(key),
            self.skin_matrices.allocated_size(key),
        ) {
            self.matrices_history.mark_fresh(offset, size);
        }
    }

    /// Skins with any joint in `joints` (for a subtree reset).
    pub(crate) fn skins_with_joints<'a>(
        &'a self,
        joints: &'a std::collections::HashSet<TransformKey>,
    ) -> impl Iterator<Item = SkinKey> + 'a {
        self.skeleton_transforms
            .iter()
            .filter(|(_, keys)| keys.iter().any(|k| joints.contains(k)))
            .map(|(key, _)| key)
    }

    /// TAA frame-start fix-ups. No-op when TAA is off.
    pub(crate) fn record_history_frame_start(
        &self,
        encoder: &awsm_renderer_core::command::CommandEncoder,
    ) -> std::result::Result<(), AwsmCoreError> {
        self.matrices_history.record_frame_start(
            encoder,
            &self.matrices_gpu_buffer,
            self.skin_matrices.raw_slice().len(),
        )
    }

    /// The history and the current buffer's CPU mirror (the bytes as
    /// uploaded), for the motion-history self-check.
    pub(crate) fn motion_history_view(&self) -> (&BufferHistory, &[u8]) {
        (&self.matrices_history, self.skin_matrices.raw_slice())
    }

    /// The frame that recorded this history's copies was submitted.
    pub(crate) fn history_frame_submitted(&self) {
        self.matrices_history.frame_submitted();
    }

    /// TAA end-of-frame `current -> prev` copy. No-op when TAA is off.
    pub(crate) fn record_history_frame_end(
        &self,
        encoder: &awsm_renderer_core::command::CommandEncoder,
    ) -> std::result::Result<(), AwsmCoreError> {
        self.matrices_history.record_frame_end(
            encoder,
            &self.matrices_gpu_buffer,
            self.skin_matrices.raw_slice().len(),
        )
    }

    /// Removes a skin and associated data.
    pub fn remove(&mut self, key: SkinKey, transform: Option<TransformKey>) {
        self.skeleton_transforms.remove(key);
        self.skin_matrices.remove(key);
        self.sets_len.remove(key);
        self.inverse_bind_matrices.remove(key);
        self.pending_full_refresh.retain(|k| *k != key);

        if let Some(slice) = self.joint_index_weights.remove(key) {
            self.deform_data.release(slice);
        }

        // `transform` was only consumed by the old per-JOINT IBM map (removed:
        // IBMs are per-skin now and were already dropped above with the key).
        let _ = transform;
        self.matrices_gpu_dirty = true;
    }
}

fn weights_overflow(e: DynamicStorageBufferError) -> AwsmSkinError {
    AwsmSkinError::BufferCapacityOverflow(format!("joint index weights: {e}"))
}

new_key_type! {
    /// Opaque key for skins.
    pub struct SkinKey;
}

/// Result type for skin operations.
pub type Result<T> = std::result::Result<T, AwsmSkinError>;

/// Skin-related errors.
#[derive(Error, Debug)]
pub enum AwsmSkinError {
    #[error("[skin] {0:?}")]
    Core(#[from] AwsmCoreError),

    #[error("[skin] skin not found: {0:?}")]
    SkinNotFound(SkinKey),

    #[error("[skin] joint transform not found: {joint_transform:?}")]
    JointTransformNotFound { joint_transform: TransformKey },

    #[error("[skin] skin joint matrix mismatch, skin: {skin_key:?}, matrix len: {matrix_len:?} joint_len: {joint_len:?}")]
    SkinJointMatrixMismatch {
        skin_key: SkinKey,
        matrix_len: usize,
        joint_len: usize,
    },

    #[error("[skin] {0:?}")]
    BindGroup(#[from] AwsmBindGroupError),

    #[error("[skin] buffer capacity overflow: {0}")]
    BufferCapacityOverflow(String),
}
