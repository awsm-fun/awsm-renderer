//! Mesh metadata buffers.

pub mod geometry_meta;
pub mod material_meta;
pub mod new_objects;

use awsm_renderer_core::{buffers::BufferDescriptor, renderer::AwsmRendererWebGpu};

use crate::{
    bind_groups::{BindGroupCreate, BindGroups},
    buffer::dynamic_uniform::DynamicUniformBuffer,
    debug::AwsmRendererLogging,
    materials::Materials,
    meshes::{
        buffer_info::MeshBufferInfo,
        error::{AwsmMeshError, Result},
        meta::{
            geometry_meta::{
                GeometryMeshMeta, GEOMETRY_BUFFER_USAGE, GEOMETRY_MESH_META_BYTE_ALIGNMENT,
                GEOMETRY_MESH_META_BYTE_SIZE,
            },
            material_meta::{
                MaterialMeshMeta, MATERIAL_BUFFER_USAGE, MATERIAL_MESH_META_BYTE_ALIGNMENT,
                MATERIAL_MESH_META_BYTE_SIZE,
            },
        },
        morphs::Morphs,
        morphs::{GeometryMorphKey, MaterialMorphKey},
        skins::SkinKey,
        skins::Skins,
        Mesh, MeshKey,
    },
    render_passes::material_prep::PrepSets,
    transforms::Transforms,
};

// Reduced from 1024 to stay under 128MB default storage buffer limit.
// Initial visibility buffer size = 512 * 3 * 1000 * 52 = ~76MB
// This is conservative; buffer will grow dynamically as needed.
/// Initial capacity for mesh meta buffers.
pub const MESH_META_INITIAL_CAPACITY: usize = 512;

/// Mesh metadata buffers for geometry and materials.
pub struct MeshMeta {
    // meta data buffers
    geometry_buffers: DynamicUniformBuffer<MeshKey>,
    geometry_gpu_buffer: web_sys::GpuBuffer,
    geometry_dirty: bool,
    // meta data buffers
    material_buffers: DynamicUniformBuffer<MeshKey>,
    material_gpu_buffer: web_sys::GpuBuffer,
    material_dirty: bool,
    geometry_uploader: crate::buffer::mapped_uploader::MappedUploader,
    material_uploader: crate::buffer::mapped_uploader::MappedUploader,
    /// Last-frame value of the per-mesh shadow-receiver gate. Lets
    /// `set_shadow_receiver_gate` skip the GPU patch when nothing
    /// changed — without this, a 10k-mesh stress scene would patch
    /// every meta slot every frame and the mapped-buffer ring would
    /// spend an unreasonable chunk of its budget on a u32 that hasn't
    /// changed since N frames ago.
    shadow_receiver_gate_cache: slotmap::SecondaryMap<MeshKey, u32>,
    /// Meshes whose material meta carries the non-rigid flag
    /// (`MaterialMeshMeta::non_rigid`). Gates the TAA reactive seed in the
    /// prep-pass fallback: no non-rigid mesh, no seed draw.
    non_rigid: slotmap::SecondaryMap<MeshKey, NonRigidMesh>,
    /// How many of `non_rigid` currently have their meta flag set.
    non_rigid_gated: usize,
    /// Calls of `update_non_rigid_gates` (its own clock: the renderer's
    /// `frame_index` is public and test harnesses rewind it).
    non_rigid_clock: u64,
    /// TAA fallback velocity overlay: the meshes it draws this frame (those
    /// it covers that deformed this frame, vertex hooks always). Rebuilt by
    /// `update_non_rigid_gates`.
    overlay_draws: std::collections::HashSet<MeshKey>,
    /// TAA "new object" flags (`TaaTuning::reactive_new_objects`): which
    /// meshes are in their first rendered frame. Marked only while
    /// `new_objects_on` (TAA on, weight above 0).
    new_objects: new_objects::NewObjects,
    new_objects_on: bool,
    /// The most UV and color sets a mesh has had so far. Never goes down, so
    /// loading and unloading doesn't replace the prep textures again and again.
    prep_sets: PrepSets,
    /// Material-meta word 22 (the TAA flags) as last written in full, so the
    /// per-frame new-object patch can set and clear its bit.
    taa_flags: slotmap::SecondaryMap<MeshKey, u32>,
}

/// Which non-rigid meshes the TAA fallback's velocity overlay gives exact
/// vectors this frame (see [`MeshMeta::update_non_rigid_gates`]).
pub struct OverlayCoverage<'a> {
    /// Skinned, morphed and instanced meshes without a vertex hook.
    pub plain: bool,
    /// Vertex-hook meshes whose overlay variant is compiled.
    pub vertex_hooks: &'a std::collections::HashSet<MeshKey>,
}

/// A mesh whose surface can move with more than its node's matrix (TAA
/// prep-pass fallback, 03 §2.4) and what makes it deform. Its meta flag
/// (word 23) is set only while it actually deforms: a vertex hook always
/// (unknowable), a skin / morph / instanced mesh for
/// [`NON_RIGID_LINGER_FRAMES`] frames after its joint matrices / weights /
/// instance transforms were written. At rest the prep vector is exact.
#[derive(Clone, Copy, Debug)]
struct NonRigidMesh {
    skin: Option<SkinKey>,
    morph: Option<GeometryMorphKey>,
    /// The instance transforms' key (the mesh's node), when instanced.
    instances: Option<crate::transforms::TransformKey>,
    vertex_hook: bool,
    /// `MeshMeta::non_rigid_clock` at the last deformation seen.
    last_deformed: Option<u64>,
    /// The flag as packed into the meta.
    gate: bool,
}

/// Frames a deformation keeps a mesh flagged (the frame of the write plus
/// two: the history it would otherwise accumulate across the change).
pub const NON_RIGID_LINGER_FRAMES: u64 = 2;

/// What deformed this frame (see [`MeshMeta::update_non_rigid_gates`]).
#[derive(Default)]
pub struct DeformedThisFrame {
    pub skins: Vec<SkinKey>,
    pub morphs: Vec<GeometryMorphKey>,
    pub instances: Vec<crate::transforms::TransformKey>,
}

impl MeshMeta {
    /// Creates mesh meta buffers.
    pub fn new(gpu: &AwsmRendererWebGpu) -> Result<Self> {
        Ok(Self {
            geometry_buffers: DynamicUniformBuffer::new(
                MESH_META_INITIAL_CAPACITY,
                GEOMETRY_MESH_META_BYTE_SIZE,
                Some(GEOMETRY_MESH_META_BYTE_ALIGNMENT),
                Some("GeometryMeshMetaData".to_string()),
            ),
            geometry_gpu_buffer: gpu.create_buffer(&<web_sys::GpuBufferDescriptor>::from(
                BufferDescriptor::new(
                    Some("GeometryMeshMetaData"),
                    MESH_META_INITIAL_CAPACITY * GEOMETRY_MESH_META_BYTE_ALIGNMENT,
                    *GEOMETRY_BUFFER_USAGE,
                ),
            ))?,
            geometry_dirty: true,
            material_buffers: DynamicUniformBuffer::new(
                MESH_META_INITIAL_CAPACITY,
                MATERIAL_MESH_META_BYTE_SIZE,
                Some(MATERIAL_MESH_META_BYTE_ALIGNMENT),
                Some("MaterialMeshMetaData".to_string()),
            ),
            material_gpu_buffer: gpu.create_buffer(&<web_sys::GpuBufferDescriptor>::from(
                BufferDescriptor::new(
                    Some("MaterialMeshMetaData"),
                    MESH_META_INITIAL_CAPACITY * MATERIAL_MESH_META_BYTE_ALIGNMENT,
                    *MATERIAL_BUFFER_USAGE,
                ),
            ))?,
            material_dirty: true,
            geometry_uploader: crate::buffer::mapped_uploader::MappedUploader::new(
                "GeometryMeshMetaData",
            ),
            material_uploader: crate::buffer::mapped_uploader::MappedUploader::new(
                "MaterialMeshMetaData",
            ),
            shadow_receiver_gate_cache: slotmap::SecondaryMap::new(),
            non_rigid: slotmap::SecondaryMap::new(),
            non_rigid_gated: 0,
            non_rigid_clock: 0,
            overlay_draws: std::collections::HashSet::new(),
            new_objects: new_objects::NewObjects::default(),
            new_objects_on: false,
            prep_sets: PrepSets::default(),
            taa_flags: slotmap::SecondaryMap::new(),
        })
    }

    /// Mapped-ring upload telemetry for the geometry-meta buffer.
    pub fn geometry_upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.geometry_uploader.stats()
    }

    /// Mapped-ring upload telemetry for the material-meta buffer.
    pub fn material_upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.material_uploader.stats()
    }

    /// How many layers the prep pass's UV and color textures need.
    pub(crate) fn prep_sets(&self) -> PrepSets {
        self.prep_sets
    }

    /// Writes mesh metadata into GPU-bound buffers.
    #[allow(clippy::too_many_arguments)]
    pub fn insert(
        &mut self,
        mesh_key: MeshKey,
        mesh: &Mesh,
        buffer_info: &MeshBufferInfo,
        visibility_geometry_data_offset: Option<usize>,
        custom_attribute_indices_offset: usize,
        custom_attribute_data_offset: usize,
        geometry_morph_key: Option<GeometryMorphKey>,
        material_morph_key: Option<MaterialMorphKey>,
        skin_key: Option<SkinKey>,
        materials: &Materials,
        transforms: &Transforms,
        morphs: &Morphs,
        skins: &Skins,
    ) -> Result<()> {
        let instance_attr_base = mesh.instance_attr_base;
        let billboard_mode = mesh.billboard_mode.as_u32();
        let transform_key = mesh.transform_key;
        let material_key = mesh.material_key;
        let transform_offset = transforms.buffer_offset(transform_key)?;
        let normal_matrix_offset = transforms.normals_buffer_offset(transform_key)?;

        let vertex_hook = materials.has_vertex_hook(material_key);
        let non_rigid_class =
            skin_key.is_some() || geometry_morph_key.is_some() || mesh.instanced || vertex_hook;
        // A re-insert (meta refresh) keeps the live gate; a new entry starts
        // flagged only for a vertex hook (the rest flag on their first write).
        let previous = self.non_rigid.get(mesh_key).copied();
        let gate = vertex_hook || previous.is_some_and(|p| p.gate && non_rigid_class);
        let non_rigid = gate;
        let meta_data = MaterialMeshMeta {
            mesh_key,
            material_morph_key,
            material_key,
            buffer_info,
            custom_attribute_indices_offset,
            custom_attribute_data_offset,
            visibility_geometry_data_offset,
            transform_offset,
            normal_matrix_offset,
            materials,
            morphs,
            mesh,
            non_rigid,
        }
        .to_bytes()?;
        let (uv_sets, color_sets) = material_meta::calculate_attribute_counts(buffer_info);
        self.prep_sets.include(uv_sets, color_sets);
        if previous.is_some_and(|p| p.gate) {
            self.non_rigid_gated -= 1;
        }
        if non_rigid_class {
            self.non_rigid.insert(
                mesh_key,
                NonRigidMesh {
                    skin: skin_key,
                    morph: geometry_morph_key,
                    instances: mesh.instanced.then_some(transform_key),
                    vertex_hook,
                    last_deformed: previous.and_then(|p| p.last_deformed),
                    gate,
                },
            );
            if gate {
                self.non_rigid_gated += 1;
            }
        } else {
            self.non_rigid.remove(mesh_key);
        }
        let new_entry = !self.material_buffers.contains_key(mesh_key);
        let off = material_meta::MATERIAL_MESH_META_TAA_FLAGS_OFFSET;
        let taa_flags = u32::from_le_bytes([
            meta_data[off],
            meta_data[off + 1],
            meta_data[off + 2],
            meta_data[off + 3],
        ]);
        self.material_buffers.update(mesh_key, &meta_data);
        self.material_dirty = true;
        self.taa_flags.insert(mesh_key, taa_flags);
        if new_entry && self.new_objects_on {
            self.new_objects.mark(mesh_key);
        }
        if self.new_objects.is_live(mesh_key) {
            // A full rewrite during the mesh's first frame keeps the flag.
            self.write_taa_flags(mesh_key, taa_flags | new_objects::TAA_FLAG_NEW_OBJECT);
        }

        // Seed the gate cache with the initial packed value
        // (`MaterialMeshMeta::to_bytes` writes `1u` into the
        // `shadow_receiver_gate` slot — the conservative
        // "assume receiver until proven otherwise" default).
        // Without this seed the very first frame's per-mesh
        // `set_shadow_receiver_gate(mesh, 1)` from
        // `LightMeshBuckets::mark_shadow_receivers` would miss the
        // cache (no entry → `Option::None != Some(1)`) and patch
        // every mesh's 4-byte gate slot. On the 10k-mesh stress
        // scene that turned the first frame after a mass-insert
        // into a 40 KB+ dirty-range upload through the mapped
        // ring — pure waste, since the GPU buffer already
        // contained `1` for every entry. Seeding here drops that
        // back to "patch only the meshes whose gate actually
        // flipped to 0 this frame", which on a typical scene is a
        // tiny fraction.
        self.shadow_receiver_gate_cache.insert(mesh_key, 1);

        let meta_data = GeometryMeshMeta {
            mesh_key,
            material_key,
            transform_key,
            geometry_morph_key,
            skin_key,
            materials,
            transforms,
            morphs,
            skins,
            material_meta_buffers: &self.material_buffers,
            instance_attr_base,
            billboard_mode,
        }
        .to_bytes()?;

        self.geometry_buffers.update(mesh_key, &meta_data);
        self.geometry_dirty = true;

        Ok(())
    }

    /// Returns the GPU buffer for geometry metadata.
    pub fn geometry_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.geometry_gpu_buffer
    }
    /// Returns the geometry metadata buffer offset for a mesh.
    pub fn geometry_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        self.geometry_buffers
            .offset(key)
            .ok_or(AwsmMeshError::MetaNotFound(key))
    }
    /// Total geometry-meta SLOT capacity — the exclusive upper bound of every
    /// `mesh_meta_idx` (`geometry_buffer_offset / GEOMETRY_MESH_META_BYTE_ALIGNMENT`)
    /// this buffer can currently hand out. Per-mesh-slot GPU buffers that are
    /// INDEXED by `mesh_meta_idx` (compaction indirect args, coverage counts)
    /// must size themselves from THIS, not from the live mesh count: the slot
    /// allocator recycles freed slots but its indices are sparse, so under
    /// insert/remove churn the highest live index legitimately exceeds
    /// `meshes.len()` — sizing by count made `DrawIndexedIndirect` read past
    /// the args buffer (GPUValidationError → invalid command buffer → a
    /// permanently white viewport) once enough churn had raised the watermark.
    pub fn geometry_slot_capacity(&self) -> usize {
        self.geometry_buffers.size() / GEOMETRY_MESH_META_BYTE_ALIGNMENT
    }

    /// Returns the GPU buffer for material metadata.
    pub fn material_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.material_gpu_buffer
    }
    /// Returns the material metadata buffer offset for a mesh.
    pub fn material_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        self.material_buffers
            .offset(key)
            .ok_or(AwsmMeshError::MetaNotFound(key))
    }

    /// In-place patch of the `receive_shadows` u32 inside an
    /// already-registered mesh's material metadata. Avoids the full
    /// re-pack that `insert` would require (which needs Materials /
    /// Transforms / Morphs / buffer_info in scope). The next
    /// `write_gpu` flushes the dirty sub-range to the GPU buffer.
    pub fn set_receive_shadows(&mut self, mesh_key: MeshKey, receive_shadows: bool) -> Result<()> {
        if !self.material_buffers.contains_key(mesh_key) {
            return Err(AwsmMeshError::MetaNotFound(mesh_key));
        }
        let value: u32 = if receive_shadows { 1 } else { 0 };
        self.material_buffers.update_offset(
            mesh_key,
            material_meta::MATERIAL_MESH_META_RECEIVE_SHADOWS_OFFSET,
            &value.to_le_bytes(),
        );
        self.material_dirty = true;
        Ok(())
    }

    /// Patches the `material_offset` u32 (offset
    /// `MATERIAL_MESH_META_MATERIAL_OFFSET_OFFSET`) inside an
    /// already-registered mesh's material metadata. Used by the
    /// cheap-material LOD routing in `Meshes::refresh_cheap_material_routing`
    /// to point the GPU at either the authored material or the cheap
    /// variant based on last-frame coverage — same shader_id + same
    /// transparency classification on both sides means swapping the
    /// offset is enough; no pass-routing or pipeline-key changes.
    pub fn set_material_offset(&mut self, mesh_key: MeshKey, offset: u32) -> bool {
        if !self.material_buffers.contains_key(mesh_key) {
            return false;
        }
        self.material_buffers.update_offset(
            mesh_key,
            material_meta::MATERIAL_MESH_META_MATERIAL_OFFSET_OFFSET,
            &offset.to_le_bytes(),
        );
        self.material_dirty = true;
        true
    }

    /// Patches the skin `joint_index_weights` buffer-offset u32 (offset
    /// `GEOMETRY_MESH_META_SKIN_WEIGHTS_OFFSET_OFFSET`) inside an
    /// already-registered mesh's geometry metadata. Used after a
    /// copy-on-write weight edit ([`Skins::make_weights_owned`]) moves an
    /// instance skin onto its own slot — the record otherwise keeps pointing
    /// at the still-shared source stream.
    pub fn set_skin_weights_offset(&mut self, mesh_key: MeshKey, offset: u32) -> bool {
        if !self.geometry_buffers.contains_key(mesh_key) {
            return false;
        }
        self.geometry_buffers.update_offset(
            mesh_key,
            geometry_meta::GEOMETRY_MESH_META_SKIN_WEIGHTS_OFFSET_OFFSET,
            &offset.to_le_bytes(),
        );
        self.geometry_dirty = true;
        true
    }

    /// Patches the per-frame `shadow_receiver_gate` u32 (offset
    /// `MATERIAL_MESH_META_SHADOW_RECEIVER_GATE_OFFSET`) for an
    /// already-registered mesh. Returns whether the patch actually
    /// happened — `false` when the cached last-frame value matched the
    /// new gate, so the caller (per-frame walk) doesn't double-count
    /// "transitions" in any future telemetry.
    ///
    /// The cache is critical for steady-state perf: on a 10k-mesh stress
    /// scene most meshes' gate values don't change frame-to-frame
    /// (lights stay in the same buckets), so skipping the
    /// `update_offset` write keeps the material-meta dirty-range set
    /// sparse — the mapped-buffer ring then uploads only the actual
    /// transitions instead of the entire 2.56 MB buffer.
    pub fn set_shadow_receiver_gate(&mut self, mesh_key: MeshKey, gate: u32) -> bool {
        if !self.material_buffers.contains_key(mesh_key) {
            return false;
        }
        if self.shadow_receiver_gate_cache.get(mesh_key).copied() == Some(gate) {
            return false;
        }
        self.shadow_receiver_gate_cache.insert(mesh_key, gate);
        self.material_buffers.update_offset(
            mesh_key,
            material_meta::MATERIAL_MESH_META_SHADOW_RECEIVER_GATE_OFFSET,
            &gate.to_le_bytes(),
        );
        self.material_dirty = true;
        true
    }

    /// Removes mesh metadata entries.
    pub fn remove(&mut self, mesh_key: MeshKey) {
        if self.geometry_buffers.remove(mesh_key) {
            self.geometry_dirty = true;
        }

        if self.material_buffers.remove(mesh_key) {
            self.material_dirty = true;
        }
        // Drop the cached shadow-gate value so a recycled MeshKey
        // doesn't inherit a stale "no change since last frame" hit.
        self.shadow_receiver_gate_cache.remove(mesh_key);
        if self.non_rigid.remove(mesh_key).is_some_and(|n| n.gate) {
            self.non_rigid_gated -= 1;
        }
        self.overlay_draws.remove(&mesh_key);
        self.new_objects.remove(mesh_key);
        self.taa_flags.remove(mesh_key);
    }

    /// TAA: a mesh became visible again (`set_mesh_hidden(false)` on a
    /// hidden mesh): flag it as new for its next frame. No-op while the new
    /// object weight is off.
    pub fn mark_new_object(&mut self, mesh_key: MeshKey) {
        if self.new_objects_on && self.material_buffers.contains_key(mesh_key) {
            self.new_objects.mark(mesh_key);
        }
    }

    /// The meshes marked as new and not yet flagged (see
    /// [`Self::update_new_objects`]).
    pub fn pending_new_objects(&self) -> impl Iterator<Item = MeshKey> + '_ {
        self.new_objects.pending()
    }

    /// The meshes marked or flagged as new (whose bounds the frame step
    /// reads).
    pub fn new_object_candidates(&self) -> impl Iterator<Item = MeshKey> + '_ {
        self.new_objects.candidates()
    }

    /// TAA, once per frame before the meta upload: flag the marked meshes
    /// that draw this frame (their first frame) and unflag last frame's
    /// (material-meta word 22, bit 2). `enabled`: TAA on and
    /// `reactive_new_objects` above 0; `reset`: this frame's resolve discards
    /// all history anyway; `state`: whether a marked mesh draws this frame.
    /// Returns whether any mesh is flagged this frame (the reactive seed must
    /// draw). O(marked + flag changes).
    pub fn update_new_objects(
        &mut self,
        enabled: bool,
        reset: bool,
        state: impl Fn(MeshKey) -> new_objects::NewObjectState,
        bounds: impl Fn(MeshKey) -> Option<new_objects::Bounds>,
    ) -> bool {
        if !enabled && !self.new_objects_on && !self.new_objects.any_live() {
            return false;
        }
        self.new_objects_on = enabled;
        let step = self.new_objects.advance(enabled, reset, state, bounds);
        for key in step.clear {
            if let Some(flags) = self.taa_flags.get(key).copied() {
                self.write_taa_flags(key, flags);
            }
        }
        for key in step.set {
            if let Some(flags) = self.taa_flags.get(key).copied() {
                self.write_taa_flags(key, flags | new_objects::TAA_FLAG_NEW_OBJECT);
            }
        }
        self.new_objects.any_live()
    }

    fn write_taa_flags(&mut self, mesh_key: MeshKey, flags: u32) {
        self.material_buffers.update_offset(
            mesh_key,
            material_meta::MATERIAL_MESH_META_TAA_FLAGS_OFFSET,
            &flags.to_le_bytes(),
        );
        self.material_dirty = true;
    }

    /// Whether any live mesh is flagged non-rigid right now (see
    /// [`Self::update_non_rigid_gates`]): gates the TAA reactive seed in the
    /// prep-pass fallback.
    pub fn has_non_rigid(&self) -> bool {
        self.non_rigid_gated > 0
    }

    /// The vertex-hook meshes among the non-rigid ones (the caller decides
    /// which of them the velocity overlay covers).
    pub fn non_rigid_vertex_hook_meshes(&self) -> impl Iterator<Item = MeshKey> + '_ {
        self.non_rigid
            .iter()
            .filter(|(_, n)| n.vertex_hook)
            .map(|(k, _)| k)
    }

    /// The TAA fallback's velocity overlay draws this mesh this frame.
    pub fn overlay_draws(&self, mesh_key: MeshKey) -> bool {
        self.overlay_draws.contains(&mesh_key)
    }

    /// How many meshes the overlay draws this frame (visible or not).
    pub fn non_rigid_overlay_draws(&self) -> usize {
        self.overlay_draws.len()
    }

    /// The overlay has anything to draw this frame (visible or not).
    pub fn has_overlay_draws(&self) -> bool {
        !self.overlay_draws.is_empty()
    }

    /// Forget the overlay's draw set (TAA left the fallback path).
    pub fn clear_overlay_draws(&mut self) {
        self.overlay_draws.clear();
    }

    /// TAA prep-pass fallback, once per frame.
    ///
    /// A non-rigid mesh the velocity overlay covers (`overlay`) is drawn by
    /// it on every frame it deformed (a vertex hook: every frame) and is
    /// never flagged: its vectors are exact. One frame after its last
    /// deformation the previous state equals the current one and the prep's
    /// rigid vector is exact, so no linger is needed.
    ///
    /// Every other non-rigid mesh is flagged (meta word 23, reactive) while
    /// it deformed within the last [`NON_RIGID_LINGER_FRAMES`] frames (a
    /// vertex hook: always). Only transitions are patched into the meta.
    /// O(non-rigid meshes).
    pub fn update_non_rigid_gates(
        &mut self,
        deformed: &DeformedThisFrame,
        overlay: &OverlayCoverage<'_>,
    ) {
        self.overlay_draws.clear();
        if self.non_rigid.is_empty() {
            return;
        }
        self.non_rigid_clock += 1;
        let frame_index = self.non_rigid_clock;
        let skins: std::collections::HashSet<SkinKey> = deformed.skins.iter().copied().collect();
        let morphs: std::collections::HashSet<GeometryMorphKey> =
            deformed.morphs.iter().copied().collect();
        let instances: std::collections::HashSet<crate::transforms::TransformKey> =
            deformed.instances.iter().copied().collect();
        let mut patches: Vec<(MeshKey, bool)> = Vec::new();
        for (mesh_key, entry) in self.non_rigid.iter_mut() {
            let deformed_now = entry.skin.is_some_and(|k| skins.contains(&k))
                || entry.morph.is_some_and(|k| morphs.contains(&k))
                || entry.instances.is_some_and(|k| instances.contains(&k));
            if deformed_now {
                entry.last_deformed = Some(frame_index);
            }
            let covered = if entry.vertex_hook {
                overlay.vertex_hooks.contains(&mesh_key)
            } else {
                overlay.plain
            };
            if covered && (entry.vertex_hook || deformed_now) {
                self.overlay_draws.insert(mesh_key);
            }
            let gate = !covered
                && (entry.vertex_hook
                    || entry
                        .last_deformed
                        .is_some_and(|f| frame_index.saturating_sub(f) <= NON_RIGID_LINGER_FRAMES));
            if gate != entry.gate {
                entry.gate = gate;
                patches.push((mesh_key, gate));
            }
        }
        for (mesh_key, gate) in patches {
            if gate {
                self.non_rigid_gated += 1;
            } else {
                self.non_rigid_gated -= 1;
            }
            if self.material_buffers.contains_key(mesh_key) {
                self.material_buffers.update_offset(
                    mesh_key,
                    material_meta::MATERIAL_MESH_META_NON_RIGID_OFFSET,
                    &u32::from(gate).to_le_bytes(),
                );
                self.material_dirty = true;
            }
        }
    }

    /// Writes dirty metadata buffers to the GPU.
    pub fn write_gpu(
        &mut self,
        _logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        if self.geometry_dirty {
            let mut resized = false;
            if let Some(new_size) = self.geometry_buffers.take_gpu_needs_resize() {
                let new = gpu.create_buffer(
                    &BufferDescriptor::new(
                        Some("GeometryMeshMetaData"),
                        new_size,
                        *GEOMETRY_BUFFER_USAGE,
                    )
                    .into(),
                )?;
                gpu.replace_buffer(&mut self.geometry_gpu_buffer, new);
                bind_groups.mark_create(BindGroupCreate::GeometryMeshMetaResize);
                resized = true;
            }

            if resized {
                self.geometry_buffers.clear_dirty_ranges();
                gpu.write_buffer(
                    &self.geometry_gpu_buffer,
                    None,
                    self.geometry_buffers.raw_slice(),
                    None,
                    None,
                )?;
            } else {
                let ranges = self.geometry_buffers.take_dirty_ranges();
                self.geometry_uploader.write_dirty_ranges(
                    gpu,
                    &self.geometry_gpu_buffer,
                    self.geometry_buffers.raw_slice().len(),
                    self.geometry_buffers.raw_slice(),
                    &ranges,
                )?;
                self.geometry_buffers.recycle_dirty_ranges(ranges);
            }

            self.geometry_dirty = false;
        }

        if self.material_dirty {
            let mut resized = false;
            if let Some(new_size) = self.material_buffers.take_gpu_needs_resize() {
                let new = gpu.create_buffer(
                    &BufferDescriptor::new(
                        Some("MaterialMeshMetaData"),
                        new_size,
                        *MATERIAL_BUFFER_USAGE,
                    )
                    .into(),
                )?;
                gpu.replace_buffer(&mut self.material_gpu_buffer, new);
                bind_groups.mark_create(BindGroupCreate::MaterialMeshMetaResize);
                resized = true;
            }

            if resized {
                self.material_buffers.clear_dirty_ranges();
                gpu.write_buffer(
                    &self.material_gpu_buffer,
                    None,
                    self.material_buffers.raw_slice(),
                    None,
                    None,
                )?;
            } else {
                let ranges = self.material_buffers.take_dirty_ranges();
                self.material_uploader.write_dirty_ranges(
                    gpu,
                    &self.material_gpu_buffer,
                    self.material_buffers.raw_slice().len(),
                    self.material_buffers.raw_slice(),
                    &ranges,
                )?;
                self.material_buffers.recycle_dirty_ranges(ranges);
            }

            self.material_dirty = false;
        }

        Ok(())
    }
}

impl Drop for MeshMeta {
    fn drop(&mut self) {
        self.geometry_gpu_buffer.destroy();
        self.material_gpu_buffer.destroy();
    }
}
