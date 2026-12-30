//! Mesh storage and GPU buffer management.

pub mod buffer_info;
pub(crate) mod deform_data;
pub mod error;
pub mod geometry;
pub mod mesh;
pub mod meta;
pub mod morphs;
#[cfg(feature = "lod")]
pub mod skin_lod;
pub mod skins;

use std::collections::HashMap;

use awsm_renderer_core::buffers::{BufferDescriptor, BufferUsage};
use awsm_renderer_core::renderer::AwsmRendererWebGpu;
use glam::Mat4;
use slotmap::{new_key_type, DenseSlotMap, SecondaryMap};

use crate::bind_groups::{BindGroupCreate, BindGroups};
use crate::bounds::Aabb;
use crate::buffer::dynamic_storage::DynamicStorageBuffer;
use crate::instances::Instances;
use crate::materials::Materials;
use crate::meshes::buffer_info::MeshBufferVertexInfo;
use crate::transforms::{Transform, TransformKey, Transforms};
use crate::{AwsmRenderer, AwsmRendererLogging};
use buffer_info::{MeshBufferInfoKey, MeshBufferInfos};
use meta::MeshMeta;
use skins::{SkinKey, Skins};

use error::{AwsmMeshError, Result};
use mesh::{BillboardMode, Mesh};
use morphs::{GeometryMorphKey, MaterialMorphKey, Morphs};

impl AwsmRenderer {
    /// Duplicates a mesh into an existing transform key and mirrors transparent pass pipeline state.
    pub fn duplicate_mesh_with_transform(
        &mut self,
        mesh_key: MeshKey,
        new_transform_key: TransformKey,
    ) -> crate::error::Result<MeshKey> {
        let new_mesh_key = self.meshes.duplicate_with_transform(
            mesh_key,
            new_transform_key,
            &self.materials,
            &self.transforms,
        )?;

        self.render_passes
            .material_transparent
            .pipelines
            .clone_render_pipeline_key(mesh_key, new_mesh_key);

        self.sync_spatial_for_mesh(new_mesh_key);

        Ok(new_mesh_key)
    }

    /// Register a per-instance skin cloned from `template_skin_key` bound to a
    /// fresh joint set (prefab instancing). Thin wrapper over
    /// [`Meshes::clone_skin_for_joints`] returning the renderer-level error.
    pub fn clone_skin_for_joints(
        &mut self,
        template_skin_key: SkinKey,
        instance_joints: Vec<TransformKey>,
    ) -> crate::error::Result<SkinKey> {
        Ok(self
            .meshes
            .clone_skin_for_joints(template_skin_key, instance_joints)?)
    }

    /// Duplicate a skinned mesh with an INDEPENDENT per-instance skin (prefab
    /// instancing). Skinned counterpart of [`Self::duplicate_mesh_with_transform`]
    /// — the clone SHARES the source's geometry resource (nothing re-uploads);
    /// see [`Meshes::duplicate_skinned_with_new_skin`] for the per-instance
    /// skin/morph override model.
    pub fn duplicate_skinned_mesh_with_skin(
        &mut self,
        mesh_key: MeshKey,
        new_transform_key: TransformKey,
        new_skin_key: SkinKey,
    ) -> crate::error::Result<MeshKey> {
        let new_mesh_key = self.meshes.duplicate_skinned_with_new_skin(
            mesh_key,
            new_transform_key,
            new_skin_key,
            &self.materials,
            &self.transforms,
        )?;

        self.render_passes
            .material_transparent
            .pipelines
            .clone_render_pipeline_key(mesh_key, new_mesh_key);

        self.sync_spatial_for_mesh(new_mesh_key);

        Ok(new_mesh_key)
    }

    /// Per-instance skin-weight edit. If `skin_key` SHARES its weights (it is a
    /// prefab/duplicate clone, or has some), copy-on-write it onto its own
    /// stream first — so the edit diverges only this skin, not every
    /// sharer — then apply `f` in place (layout per
    /// [`skins::Skins::read_joint_index_weights`]). When the CoW moves the
    /// skin's buffer offset, the geometry meta of every mesh reading this
    /// skin is re-patched so the GPU keeps pointing at the right stream.
    pub fn update_skin_weights(
        &mut self,
        skin_key: skins::SkinKey,
        f: impl FnOnce(&mut [u8]),
    ) -> crate::error::Result<()> {
        let moved = self.meshes.skins.make_weights_owned(skin_key)?;
        self.meshes
            .skins
            .update_joint_index_weights_with(skin_key, f);
        if moved {
            let offset = self.meshes.skins.joint_index_weights_offset(skin_key)? as u32;
            let affected: Vec<MeshKey> = self
                .meshes
                .keys()
                .filter(|mk| self.meshes.mesh_skin_key(*mk).flatten() == Some(skin_key))
                .collect();
            for mk in affected {
                self.meshes.meta.set_skin_weights_offset(mk, offset);
            }
        }
        Ok(())
    }

    /// Clones a mesh and its current transform under the same parent.
    pub fn clone_mesh(&mut self, mesh_key: MeshKey) -> crate::error::Result<MeshKey> {
        let transform_key = self.meshes.get(mesh_key)?.transform_key;
        let local_transform = self.transforms.get_local(transform_key)?.clone();
        let parent_transform = self.transforms.get_parent(transform_key).ok();
        let new_transform_key = self.transforms.insert(local_transform, parent_transform);

        self.duplicate_mesh_with_transform(mesh_key, new_transform_key)
    }

    /// Duplicates all meshes that share a transform, returning the new transform and mesh keys.
    ///
    /// Transparent pass pipeline mappings are copied per duplicated mesh.
    pub fn duplicate_meshes_by_transform_key(
        &mut self,
        transform_key: TransformKey,
    ) -> crate::error::Result<(TransformKey, Vec<MeshKey>)> {
        let source_mesh_keys = self
            .meshes
            .keys_by_transform_key(transform_key)
            .cloned()
            .ok_or(AwsmMeshError::TransformHasNoMeshes(transform_key))?;

        let (new_transform_key, new_mesh_keys) = self.meshes.duplicate_by_transform_key(
            transform_key,
            &self.materials,
            &mut self.transforms,
        )?;

        for (source_mesh_key, new_mesh_key) in source_mesh_keys
            .into_iter()
            .zip(new_mesh_keys.iter().copied())
        {
            self.render_passes
                .material_transparent
                .pipelines
                .clone_render_pipeline_key(source_mesh_key, new_mesh_key);
            self.sync_spatial_for_mesh(new_mesh_key);
        }

        Ok((new_transform_key, new_mesh_keys))
    }

    /// Sets the local-space bounds culling uses for this mesh (camera and
    /// shadow frustums, occlusion, shadow cascade fitting) in place of its
    /// geometry's own; `None` goes back to those.
    ///
    /// The renderer cannot see what a vertex hook does, so a mesh the hook
    /// moves outside its authored shape is culled by the shape it no longer
    /// has: it vanishes, or loses its shadow, while still in view. Give such a
    /// mesh a box that contains every displaced vertex, in the space the hook
    /// writes (before skinning and the node transform). Duplicates copy it.
    pub fn set_mesh_local_bounds(
        &mut self,
        mesh_key: MeshKey,
        bounds: Option<Aabb>,
    ) -> crate::error::Result<()> {
        self.meshes
            .set_local_bounds(mesh_key, bounds, &self.transforms, &self.instances)?;
        if self.meshes.resource_key(mesh_key).is_ok() {
            self.sync_spatial_for_mesh(mesh_key);
        }
        self.shadows.note_shadow_caster_moved();
        Ok(())
    }

    /// Sets mesh visibility state. Under TAA, showing a hidden mesh again
    /// counts as a new object for its next frame
    /// (`TaaTuning::reactive_new_objects`): what its pixels held meanwhile
    /// is not its history.
    pub fn set_mesh_hidden(&mut self, mesh_key: MeshKey, hidden: bool) -> crate::error::Result<()> {
        self.set_mesh_hidden_inner(mesh_key, hidden, true)
    }

    /// Shows `shown` in place of `hidden`: two versions of the same surface
    /// (an app's own level of detail, a terrain ring with its hole moved).
    /// Unlike [`Self::set_mesh_hidden`], TAA keeps the history of the pixels,
    /// because what they show has not changed.
    pub fn swap_visible_mesh(
        &mut self,
        hidden: MeshKey,
        shown: MeshKey,
    ) -> crate::error::Result<()> {
        // An unknown key must not leave neither of them on screen.
        self.meshes.get(shown)?;
        self.set_mesh_hidden_inner(hidden, true, false)?;
        self.set_mesh_hidden_inner(shown, false, false)
    }

    /// `set_mesh_hidden`; `new_object: false` for a discrete-LOD swap (the
    /// level shown replaces the same object, whose history is still right).
    pub(crate) fn set_mesh_hidden_inner(
        &mut self,
        mesh_key: MeshKey,
        hidden: bool,
        new_object: bool,
    ) -> crate::error::Result<()> {
        let mesh = self.meshes.get_mut(mesh_key)?;
        let shown = mesh.hidden && !hidden;
        mesh.hidden = hidden;
        self.meshes.bvh_tlas_revision += 1;
        self.sync_spatial_for_mesh(mesh_key);
        if shown && new_object {
            self.meshes.meta.mark_new_object(mesh_key);
        }
        Ok(())
    }

    /// Routes the mesh through the HUD render pass so it draws on top of
    /// world geometry. Used by editor overlay primitives (gizmos, point
    /// handles) that need to remain visible regardless of occluding meshes.
    pub fn set_mesh_hud(&mut self, mesh_key: MeshKey, hud: bool) -> crate::error::Result<()> {
        let mesh = self.meshes.get_mut(mesh_key)?;
        mesh.hud = hud;
        self.meshes.bvh_tlas_revision += 1;
        if hud {
            // T2.6: first HUD usage flips the sticky flag so the next
            // `RenderTextures::views` allocates the HUD depth
            // attachment. Stays true for the renderer's lifetime —
            // a single HUD transition is cheap and the alternative
            // would be re-shrinking on every HUD toggle.
            self.meshes.mark_hud_used();
        }
        self.sync_spatial_for_mesh(mesh_key);
        Ok(())
    }

    /// Reassign the material a mesh references. The previous material is left
    /// in the materials map for reuse; callers may remove it via the
    /// `materials` API if they're sure nothing else references it.
    ///
    /// Refreshes the mesh's metadata in the meta buffer so the visibility-
    /// buffer compute pass picks up the new material on the next frame.
    pub fn set_mesh_material(
        &mut self,
        mesh_key: MeshKey,
        new_material_key: crate::materials::MaterialKey,
    ) -> crate::error::Result<()> {
        // Culling is decided per mesh, so the mesh's sidedness follows the
        // material it now renders with (a swap to a double-sided material
        // used to keep culling back faces).
        let new_double_sided = self
            .materials
            .get(new_material_key)
            .map(crate::materials::Material::double_sided)
            .ok();
        let mesh = self.meshes.get_mut(mesh_key)?;
        let old_material_key = mesh.material_key;
        let old_double_sided = mesh.double_sided;
        mesh.material_key = new_material_key;
        if let Some(double_sided) = new_double_sided {
            mesh.double_sided = double_sided;
        }
        // Two looks of one shader (a team's home and away colours) are drawn
        // by one pipeline: keeping it, the mesh misses no frame.
        let old_traits = self.materials.forward_pipeline_traits(old_material_key);
        let same_pipeline = old_double_sided == mesh.double_sided
            && old_traits.is_some()
            && old_traits == self.materials.forward_pipeline_traits(new_material_key);
        self.meshes
            .refresh_meta_for_mesh_public(mesh_key, &self.materials, &self.transforms)?;
        // The spatial index mirrors the material's blend classification
        // (`SceneNodeFlags::blend_material` — blend meshes are excluded from
        // the shadow-caster set). Re-sync it, and when the classification
        // actually flipped, bump the caster-set revision so cached per-view
        // shadow caster lists rebuild (same contract as a cast-flag flip in
        // `set_mesh_shadow_flags`).
        if !same_pipeline {
            self.drop_forward_pipeline(mesh_key);
        }
        let blend_changed = self.materials.is_transparency_pass(old_material_key)
            != self.materials.is_transparency_pass(new_material_key);
        self.sync_spatial_for_mesh(mesh_key);
        if blend_changed {
            self.shadows.bump_shadow_caster_revision();
        }
        Ok(())
    }

    /// Sets (or clears) the cheap-material variant for a mesh. The
    /// cheap variant takes over the mesh's shading whenever last-frame
    /// coverage drops below the threshold (per-mesh
    /// `cheap_material_pixel_threshold`, falling back to the
    /// renderer's `default_cheap_material_pixel_threshold`).
    ///
    /// Constraint (validated here): the cheap material MUST share the
    /// authored material's [`crate::materials::MaterialShaderId`] AND its
    /// [`is_transparency_pass`](crate::materials::Material::is_transparency_pass) classification. The per-frame routing
    /// in `Meshes::refresh_cheap_material_routing` only swaps the
    /// GPU-side `material_offset` — it doesn't migrate the mesh
    /// between the opaque / transparent renderable pools or rebuild
    /// the opaque-compute pipeline key. A mismatched pair would
    /// either silently no-op the cheap path (same-pass, different
    /// shader_id → wrong compute kernel) or, worse, run a transparent
    /// material through the opaque pipeline → layout mismatch /
    /// garbage shading. Returns `IncompatibleCheapMaterial` rather
    /// than swallowing the mistake.
    ///
    /// Pass `cheap_material_key = None` to clear an existing cheap
    /// variant. The next frame's `refresh_cheap_material_routing`
    /// re-patches the mesh's `material_offset` back to the authored
    /// material.
    pub fn set_mesh_cheap_material(
        &mut self,
        mesh_key: MeshKey,
        cheap_material_key: Option<crate::materials::MaterialKey>,
        cheap_material_pixel_threshold: Option<u32>,
    ) -> crate::error::Result<()> {
        let authored_material = {
            let mesh = self.meshes.get(mesh_key)?;
            mesh.material_key
        };
        if let Some(cheap) = cheap_material_key {
            let authored_shader = self.materials.shader_id(authored_material);
            let cheap_shader = self.materials.shader_id(cheap);
            if authored_shader != cheap_shader {
                return Err(crate::meshes::AwsmMeshError::IncompatibleCheapMaterial {
                    authored: authored_material,
                    cheap,
                    reason: format!(
                        "shader_id mismatch (authored {authored_shader:?} vs cheap {cheap_shader:?}) — \
                         the per-frame routing only swaps material_offset; cross-shader cheap variants \
                         need a separate pipeline + render pool migration that isn't wired."
                    ),
                }
                .into());
            }
            let authored_blend = self.materials.is_transparency_pass(authored_material);
            let cheap_blend = self.materials.is_transparency_pass(cheap);
            if authored_blend != cheap_blend {
                return Err(crate::meshes::AwsmMeshError::IncompatibleCheapMaterial {
                    authored: authored_material,
                    cheap,
                    reason: format!(
                        "transparency-pass classification mismatch (authored opaque?={} vs cheap opaque?={}) — \
                         a cheap variant on the opposite pass would land in the wrong renderable list.",
                        !authored_blend, !cheap_blend
                    ),
                }
                .into());
            }
        }
        let mesh = self.meshes.get_mut(mesh_key)?;
        mesh.cheap_material_key = cheap_material_key;
        mesh.cheap_material_pixel_threshold = cheap_material_pixel_threshold;
        Ok(())
    }

    /// Removes all meshes under a transform and clears any pass-local mesh state.
    pub fn remove_meshes_by_transform_key(&mut self, transform_key: TransformKey) -> Vec<MeshKey> {
        let mesh_keys = self
            .meshes
            .keys_by_transform_key(transform_key)
            .cloned()
            .unwrap_or_default();

        if mesh_keys.is_empty() {
            return mesh_keys;
        }

        self.meshes.remove_by_transform_key(transform_key);

        for mesh_key in &mesh_keys {
            self.render_passes
                .material_transparent
                .pipelines
                .remove_render_pipeline_key(*mesh_key);
            self.hud_resolve.forget(*mesh_key);
            self.drop_spatial_for_mesh(*mesh_key);
            self.drop_cluster_lod_for_mesh(*mesh_key);
        }

        mesh_keys
    }

    /// Removes one mesh and clears any pass-local mesh state.
    pub fn remove_mesh(&mut self, mesh_key: MeshKey) -> bool {
        let removed = self.meshes.remove(mesh_key).is_some();

        if removed {
            self.render_passes
                .material_transparent
                .pipelines
                .remove_render_pipeline_key(mesh_key);
            self.hud_resolve.forget(mesh_key);
            self.drop_spatial_for_mesh(mesh_key);
            self.drop_cluster_lod_for_mesh(mesh_key);
        }

        removed
    }

    /// Drop any cluster-LOD ("cluster") render state keyed by this mesh — so a
    /// removed cluster render mesh `M` doesn't leave a dangling
    /// [`crate::render_passes::cluster_lod::ClusterMeshState`] whose per-frame
    /// paging/cut would then hit `MeshNotFound`. No-op without the `lod` feature or
    /// when `mesh_key` isn't a cluster render mesh.
    #[cfg(feature = "lod")]
    fn drop_cluster_lod_for_mesh(&mut self, mesh_key: MeshKey) {
        if let Some(pass) = self.render_passes.cluster_lod.as_mut() {
            pass.remove_mesh(mesh_key);
        }
    }
    #[cfg(not(feature = "lod"))]
    fn drop_cluster_lod_for_mesh(&mut self, _mesh_key: MeshKey) {}

    /// Splits a mesh out to a new transform key.
    pub fn split_mesh(&mut self, mesh_key: MeshKey) -> crate::error::Result<TransformKey> {
        let new_transform_key =
            self.meshes
                .split_mesh(mesh_key, &mut self.transforms, &self.materials)?;
        self.sync_spatial_for_mesh(mesh_key);
        Ok(new_transform_key)
    }

    /// Splits all meshes under a transform into new transform keys.
    pub fn split_meshes_by_transform_key(
        &mut self,
        transform_key: TransformKey,
    ) -> crate::error::Result<Vec<(MeshKey, TransformKey)>> {
        let result = self.meshes.split_meshes_by_transform_key(
            transform_key,
            &mut self.transforms,
            &self.materials,
        )?;
        for (mesh_key, _) in &result {
            self.sync_spatial_for_mesh(*mesh_key);
        }
        Ok(result)
    }

    /// Joins meshes under a shared transform, optionally overriding the transform.
    pub fn join_meshes(
        &mut self,
        mesh_keys: &[MeshKey],
        transform_override: Option<Transform>,
    ) -> crate::error::Result<(TransformKey, Vec<MeshKey>)> {
        let (new_transform_key, moved) = self.meshes.join_meshes(
            mesh_keys,
            &mut self.transforms,
            &self.materials,
            transform_override,
        )?;
        for mesh_key in &moved {
            self.sync_spatial_for_mesh(*mesh_key);
        }
        Ok((new_transform_key, moved))
    }

    /// Enables GPU instancing for an opaque mesh — sync because the
    /// transparent pipeline rebuild is unnecessary when the mesh doesn't
    /// flow through the transparent pass (and on the forward path the
    /// per-frame resolve does it). Use `enable_mesh_instancing` for
    /// meshes that may also render via the transparent pipeline.
    pub fn enable_mesh_instancing_opaque(
        &mut self,
        mesh_key: MeshKey,
        transforms: &[Transform],
    ) -> crate::error::Result<()> {
        let transform_key = self.meshes.get(mesh_key)?.transform_key;
        if transforms.is_empty() {
            return Err(AwsmMeshError::InstancingMissingTransforms(mesh_key).into());
        }
        {
            let mesh = self.meshes.get_mut(mesh_key)?;
            if mesh.instanced {
                return Err(AwsmMeshError::InstancingAlreadyEnabled(mesh_key).into());
            }
            mesh.instanced = true;
        }
        self.drop_forward_pipeline(mesh_key);
        self.instances.transform_insert(transform_key, transforms)?;
        Ok(())
    }

    /// Forward path: forgets the mesh's pipeline because what it was made for
    /// has changed (its material, or that it is instanced). The per-frame
    /// resolve makes the right one; until then the mesh isn't drawn, which is
    /// better than drawn with the wrong shader or vertex layout. On the
    /// visibility path an opaque mesh has no pipeline of its own.
    pub(crate) fn drop_forward_pipeline(&mut self, mesh_key: MeshKey) {
        if self.features.opaque_path.is_forward() {
            self.render_passes
                .material_transparent
                .pipelines
                .remove_render_pipeline_key(mesh_key);
            self.hud_resolve.forget(mesh_key);
        }
    }

    /// Enables GPU instancing for a mesh with explicit instance transforms.
    pub async fn enable_mesh_instancing(
        &mut self,
        mesh_key: MeshKey,
        transforms: &[Transform],
    ) -> crate::error::Result<()> {
        let buffer_info_key = self.meshes.buffer_info_key(mesh_key)?;
        let transform_key = self.meshes.get(mesh_key)?.transform_key;
        if transforms.is_empty() {
            return Err(AwsmMeshError::InstancingMissingTransforms(mesh_key).into());
        }
        {
            let mesh = self.meshes.get_mut(mesh_key)?;
            if mesh.instanced {
                return Err(AwsmMeshError::InstancingAlreadyEnabled(mesh_key).into());
            }
            mesh.instanced = true;
        }
        self.drop_forward_pipeline(mesh_key);

        self.instances.transform_insert(transform_key, transforms)?;

        let mesh = self.meshes.get(mesh_key)?;
        // Only transparent-pass meshes get a transparent pipeline (see the
        // matching guard in `add_raw_mesh`): an opaque dynamic material's
        // author WGSL targets the opaque contract and can't compile against
        // the transparent fragment.
        if !self.materials.wants_forward_pipeline(mesh.material_key) {
            return Ok(());
        }
        let writes_depth = self.materials.transparent_writes_depth(mesh.material_key);
        let (mat_base, mat_pbr_features) = self.materials.transparent_variant(mesh.material_key);
        let dynamic_shader_id = matches!(mat_base, crate::dynamic_materials::ShadingBase::Custom)
            .then(|| self.materials.shader_id(mesh.material_key));
        let dynamic_shader =
            dynamic_shader_id.and_then(|id| self.dynamic_materials.shader_info_for(id));
        // See the matching guard in `finalize_gpu_textures`: a mesh whose
        // custom material is no longer registered gets no pipeline rather
        // than a shader that cannot compile.
        if dynamic_shader_id.is_some() && dynamic_shader.is_none() {
            return Ok(());
        }
        let dynamic_vertex_shader =
            dynamic_shader_id.and_then(|id| self.dynamic_materials.vertex_shader_info_for(id));
        self.render_passes
            .material_transparent
            .pipelines
            .set_render_pipeline_key(
                &self.gpu,
                mesh,
                mesh_key,
                buffer_info_key,
                &mut self.shaders,
                &mut self.pipelines,
                &self.render_passes.material_transparent.bind_groups,
                &self.pipeline_layouts,
                &self.meshes.buffer_infos,
                &self.anti_aliasing,
                &self.textures,
                &self.render_textures.formats,
                self.features.depth().compare(),
                self.features.reverse_z,
                writes_depth,
                self.materials.is_forward_opaque(mesh.material_key),
                mat_base,
                mat_pbr_features,
                dynamic_shader_id,
                dynamic_shader,
                dynamic_vertex_shader,
            )
            .await?;

        Ok(())
    }

    /// Replaces all instance transforms for an instanced mesh.
    pub fn set_mesh_instances(
        &mut self,
        mesh_key: MeshKey,
        transforms: &[Transform],
    ) -> crate::error::Result<()> {
        if transforms.is_empty() {
            return Err(AwsmMeshError::InstancingMissingTransforms(mesh_key).into());
        }
        let mesh = self.meshes.get(mesh_key)?;
        if !mesh.instanced {
            return Err(AwsmMeshError::InstancingNotEnabled(mesh_key).into());
        }

        // In-place when the count is unchanged (the per-frame particle path
        // allocates nothing); insert on shape changes.
        self.instances
            .transform_write_all(mesh.transform_key, transforms)?;

        Ok(())
    }

    /// Sets the per-mesh camera-facing billboard mode and refreshes geometry
    /// meta so the next frame's vertex shader picks up the new mode.
    /// Mark a mesh as particles for TAA (see [`crate::meshes::mesh::Mesh::taa_particles`]):
    /// its covered pixels take `TaaTuning::reactive_particles` in the
    /// reactive mask. The scene loader sets it on every emitter; apps that
    /// build particle meshes themselves call it once. Inert without TAA.
    pub fn set_mesh_taa_particles(
        &mut self,
        mesh_key: MeshKey,
        particles: bool,
    ) -> crate::error::Result<()> {
        if let Ok(mesh) = self.meshes.get_mut(mesh_key) {
            if mesh.taa_particles == particles {
                return Ok(());
            }
            mesh.taa_particles = particles;
        } else {
            return Err(AwsmMeshError::MeshNotFound(mesh_key).into());
        }
        self.meshes
            .refresh_meta_for_mesh_public(mesh_key, &self.materials, &self.transforms)?;
        Ok(())
    }

    pub fn set_mesh_billboard_mode(
        &mut self,
        mesh_key: MeshKey,
        mode: BillboardMode,
    ) -> crate::error::Result<()> {
        if let Ok(mesh) = self.meshes.get_mut(mesh_key) {
            mesh.billboard_mode = mode;
        } else {
            return Err(AwsmMeshError::MeshNotFound(mesh_key).into());
        }
        self.meshes
            .refresh_meta_for_mesh_public(mesh_key, &self.materials, &self.transforms)?;
        Ok(())
    }

    /// Writes per-instance attributes (color + alpha + size) for every mesh
    /// sharing the given transform key, and refreshes those meshes' geometry
    /// meta so the shading pass picks up the new `instance_attr_base`.
    ///
    /// The number of `attrs` must match the number of transforms previously
    /// written via `set_mesh_instances` / `transform_insert`. Mismatches
    /// (including the case where no transforms exist yet for the key)
    /// return `AwsmMeshError::InstanceAttrCountMismatch` — silently
    /// accepting a shorter slice would leave the shader reading past the
    /// logical attr range into zero-fill / neighbor allocations and tint
    /// the trailing instances with garbage.
    pub fn set_mesh_instance_attrs(
        &mut self,
        transform_key: TransformKey,
        attrs: &[crate::instances::InstanceAttr],
    ) -> crate::error::Result<()> {
        let transforms = self
            .instances
            .transform_instance_count(transform_key)
            .unwrap_or(0);
        if transforms != attrs.len() {
            return Err(AwsmMeshError::InstanceAttrCountMismatch {
                transform_key,
                attrs: attrs.len(),
                transforms,
            }
            .into());
        }
        self.instances.attribute_write_all(transform_key, attrs)?;

        let base = self
            .instances
            .attribute_buffer_offset(transform_key)
            .map(|off| (off / crate::instances::InstanceAttr::BYTE_SIZE) as u32)
            .unwrap_or(u32::MAX);

        // Snapshot into the reused scratch (this runs every frame on the
        // particle path) — decouples the `transform_to_meshes` borrow from
        // the per-mesh meta refresh without a per-frame `Vec` clone. An
        // error `?` below drops the scratch instead of restoring it —
        // harmless, it just re-allocates next call.
        let mut mesh_keys = std::mem::take(&mut self.meshes.instance_attr_keys_scratch);
        mesh_keys.clear();
        mesh_keys.extend(
            self.meshes
                .keys_by_transform_key(transform_key)
                .into_iter()
                .flatten()
                .copied(),
        );

        for mesh_key in mesh_keys.iter().copied() {
            if let Ok(mesh) = self.meshes.get_mut(mesh_key) {
                mesh.instance_attr_base = base;
            }
            self.meshes.refresh_meta_for_mesh_public(
                mesh_key,
                &self.materials,
                &self.transforms,
            )?;
        }
        self.meshes.instance_attr_keys_scratch = mesh_keys;

        Ok(())
    }

    /// Appends a single instance transform to an instanced mesh.
    pub fn append_mesh_instance(
        &mut self,
        mesh_key: MeshKey,
        transform: Transform,
    ) -> crate::error::Result<usize> {
        let start_index = self.append_mesh_instances(mesh_key, &[transform])?;
        Ok(start_index)
    }

    /// Appends instance transforms to an instanced mesh. Keeps any
    /// already-bound per-instance attributes extended in lockstep with
    /// default `InstanceAttr` entries so the shading pass's
    /// `instance_attrs[base + instance_index]` lookup never reads past
    /// the logical slice.
    pub fn append_mesh_instances(
        &mut self,
        mesh_key: MeshKey,
        transforms: &[Transform],
    ) -> crate::error::Result<usize> {
        if transforms.is_empty() {
            return Err(AwsmMeshError::InstancingMissingTransforms(mesh_key).into());
        }

        let mesh = self.meshes.get(mesh_key)?;
        if !mesh.instanced {
            return Err(AwsmMeshError::InstancingNotEnabled(mesh_key).into());
        }
        let transform_key = mesh.transform_key;
        if self
            .instances
            .transform_instance_count(transform_key)
            .is_none()
        {
            return Err(AwsmMeshError::InstancingMissingTransforms(mesh_key).into());
        }

        let start_index = self.instances.transform_extend(transform_key, transforms)?;
        self.instances
            .attribute_extend_with_default(transform_key, transforms.len())?;
        Ok(start_index)
    }

    /// Reserves additional instance slots for an instanced mesh. Mirrors
    /// `append_mesh_instances` for attrs: if attrs are already bound,
    /// extend with defaults so the invariant holds even when reserved
    /// slots are written via `attribute_update` directly.
    pub fn reserve_mesh_instances(
        &mut self,
        mesh_key: MeshKey,
        additional: usize,
    ) -> crate::error::Result<usize> {
        let mesh = self.meshes.get(mesh_key)?;
        if !mesh.instanced {
            return Err(AwsmMeshError::InstancingNotEnabled(mesh_key).into());
        }
        let transform_key = mesh.transform_key;
        if self
            .instances
            .transform_instance_count(transform_key)
            .is_none()
        {
            return Err(AwsmMeshError::InstancingMissingTransforms(mesh_key).into());
        }

        let start_index = self
            .instances
            .transform_reserve(transform_key, additional)?;
        self.instances
            .attribute_extend_with_default(transform_key, additional)?;
        Ok(start_index)
    }
}

/// Shared mesh resource data and buffer offsets.
#[derive(Debug, Clone)]
pub struct MeshResource {
    pub buffer_info_key: MeshBufferInfoKey,
    pub visibility_geometry_data_offset: Option<usize>,
    pub transparency_geometry_data_offset: Option<usize>,
    pub custom_attribute_data_offset: usize,
    pub custom_attribute_index_offset: usize,
    pub aabb: Option<Aabb>,
    pub geometry_morph_key: Option<GeometryMorphKey>,
    pub material_morph_key: Option<MaterialMorphKey>,
    pub skin_key: Option<SkinKey>,
    pub refcount: usize,
}

/// Mesh list with shared resources and GPU buffers.
pub struct Meshes {
    list: DenseSlotMap<MeshKey, Mesh>,
    resources: DenseSlotMap<MeshResourceKey, MeshResource>,
    /// Registered geometry sources (§1 ②). CPU-only retained source, held from
    /// `register_geometry` until its first `commit_load` packs+uploads the kinds
    /// its bound materials need, then dropped. The transaction's geometry-dedup
    /// unit — many meshes share one [`GeometryKey`]. (Populated/consumed by later
    /// steps; for now the registry exists in parallel to the legacy `insert` path.)
    geometries: DenseSlotMap<geometry::GeometryKey, geometry::GeometrySource>,
    /// Which geometry each pending/committed mesh binds to (§1 ③). Set by
    /// `add_mesh`; read by `resolve_geometry` to wire the shared resource.
    mesh_to_geometry: SecondaryMap<MeshKey, geometry::GeometryKey>,
    /// Reverse: the meshes bound to each registered geometry, so `resolve_geometry`
    /// can union their materials' kinds + wire them all to the one shared resource.
    geometry_to_meshes: SecondaryMap<geometry::GeometryKey, Vec<MeshKey>>,
    mesh_to_resource: SecondaryMap<MeshKey, MeshResourceKey>,
    transform_to_meshes: SecondaryMap<TransformKey, Vec<MeshKey>>,
    // Merged geometry pool: one allocation per mesh holds
    // [visibility_data || custom_attribute_index || custom_attribute_data]
    // contiguously. Per-mesh sub-offsets live in `MeshResource`. Bound
    // once as `visibility_data` on the opaque compute pass and reused as
    // a vertex/index buffer by the geometry + transparent passes.
    mesh_geometry_pool_buffers: DynamicStorageBuffer<MeshResourceKey>,
    mesh_geometry_pool_gpu_buffer: web_sys::GpuBuffer,
    mesh_geometry_pool_dirty: bool,
    mesh_geometry_pool_first_upload: bool,
    // visibility geometry index buffers (position, triangle-id, barycentric, etc.)
    visibility_geometry_index_buffers: DynamicStorageBuffer<MeshResourceKey>,
    visibility_geometry_index_gpu_buffer: web_sys::GpuBuffer,
    visibility_geometry_index_dirty: bool,
    visibility_geometry_index_first_upload: bool,
    // transparency geometry data buffers (position, etc.)
    transparency_geometry_data_buffers: DynamicStorageBuffer<MeshResourceKey>,
    transparency_geometry_data_gpu_buffer: web_sys::GpuBuffer,
    transparency_geometry_data_dirty: bool,
    transparency_geometry_data_first_upload: bool,
    mesh_geometry_pool_uploader: crate::buffer::mapped_uploader::MappedUploader,
    visibility_geometry_index_uploader: crate::buffer::mapped_uploader::MappedUploader,
    transparency_geometry_data_uploader: crate::buffer::mapped_uploader::MappedUploader,
    /// Software-BVH BLAS store for off-screen reflections (architecture in
    /// the bvh.rs module docs). Built at commit (see `resolve_one`), dropped in
    /// `remove` alongside the shared resource; GPU upload happens on the SSR
    /// path only while `ssr.bvh_reflections` is enabled.
    pub bvh: crate::bvh::BvhStore,
    /// Monotonic revision for everything the software-BVH TLAS depends on:
    /// mesh add/remove/rewire, hidden/HUD flips, transform updates, and
    /// BLAS store changes. `render.rs` rebuilds + re-uploads the TLAS only
    /// when this moves — a static scene costs ZERO TLAS work per frame
    /// (house standard: no idle rebuilds/uploads).
    pub bvh_tlas_revision: u64,
    // buffer infos
    pub buffer_infos: MeshBufferInfos,
    // meta
    pub meta: MeshMeta,
    // morphs and skins
    pub morphs: Morphs,
    pub skins: Skins,
    /// Geometry-morph targets and skin joint indices/weights, in one buffer
    /// (the vertex stage's `deform_data`). `skins` and `morphs` fill it.
    pub(crate) deform_data: deform_data::DeformData,
    /// Last-frame effective `MaterialKey` per mesh — the value
    /// `Mesh::effective_material_key` resolved to. Used by
    /// `refresh_cheap_material_routing` to detect coverage-cross-threshold
    /// transitions and patch `MaterialMeshMeta.material_offset` only on
    /// the meshes that actually crossed; steady-state writes are O(0)
    /// even when every mesh has a cheap variant authored.
    last_effective_material: SecondaryMap<MeshKey, crate::materials::MaterialKey>,
    /// Per-skin "frames-since-last-frame-with-coverage > 0" counter,
    /// driving the coverage-skin-skip grace period in `update_world`.
    ///
    /// Tracks: while ANY consumer mesh of a skin had non-zero coverage
    /// last frame, the counter resets to 0. When every consumer hit
    /// zero coverage, the counter increments. The skip gate only
    /// fires once the counter clears the grace threshold AND no
    /// consumer mesh sits inside the camera frustum (the BVH override).
    ///
    /// Default 0 = never-observed-skin / fresh-insertion = "still in
    /// grace period" so the very first frame after a skin's meshes
    /// materialise, skinning runs normally (no rest-pose pop).
    skin_zero_coverage_grace: SecondaryMap<SkinKey, u32>,
    /// Scratch inverted-index `skin_key → Vec<MeshKey>` reused across
    /// `update_world` invocations. The outer HashMap is cleared (not
    /// dropped) at the start of each frame so the bucket-storage Vec
    /// allocations stick around — steady-state per-frame cost drops
    /// to "rebucket meshes that have a skin", with zero heap traffic
    /// once the map's capacity has stabilised. A persistent inverted
    /// index maintained on mesh insert/remove would be marginally
    /// faster still, but every mesh-mutation path would have to
    /// remember to keep it in sync; reuse-and-clear gets us the bulk
    /// of the win with none of the maintenance burden.
    skin_consumers_scratch: HashMap<SkinKey, Vec<MeshKey>>,
    /// Recycled backing storage for `update_world`'s returned
    /// `touched` mesh list — handed out each call and returned via
    /// [`Self::recycle_touched`], so the per-frame caller reuses its
    /// capacity ([[avoid-per-frame-allocations]]).
    touched_spare: Vec<MeshKey>,
    /// Reused per-frame set of skins the skin-skip gate decided to
    /// skip this frame (`update_world`; cleared, capacity kept).
    skip_skins_scratch: std::collections::HashSet<SkinKey>,
    /// Reused per-frame snapshot of the live skin keys (`update_world`
    /// collects it to decouple the `skins` borrow from the per-skin
    /// grace-counter writes; cleared, capacity kept).
    skin_keys_scratch: Vec<SkinKey>,
    /// Reused snapshot of a transform's mesh keys for the per-frame
    /// `set_mesh_instance_attrs` path (decouples the
    /// `transform_to_meshes` borrow from the per-mesh meta refresh;
    /// cleared, capacity kept).
    instance_attr_keys_scratch: Vec<MeshKey>,
    /// T2.6 sticky flag — set to `true` the first time any mesh
    /// transitions to the HUD render group, and never cleared. The
    /// HUD depth texture is allocated only when this flag is true,
    /// saving a full-screen Depth32/Depth24 attachment on builds
    /// that never use HUD overlays (the library / game default).
    has_seen_hud: bool,
    /// Monotonic counter bumped every time a mesh enters the HUD render
    /// group (post-insert `set_mesh_hud(true)` or insert-with-`hud`).
    /// The per-frame transparent/HUD pipeline-resolve kick in `render()`
    /// folds this into its dirty signal so a freshly-inserted HUD
    /// overlay (editor gizmo, in-game HUD primitive) gets its transparent
    /// pipeline variant resolved on the next frame — even when the
    /// texture-pool shape hasn't changed. Stays at 0 for builds that
    /// never use HUD, so the resolve kick early-outs and they pay
    /// nothing.
    hud_revision: u64,
}
/// Uploads what is new without the staging ring, which takes three times the
/// size of the buffer. For the first upload: a game that loads once never needs
/// the ring. Returns whether there was anything to upload.
fn write_directly(
    gpu: &AwsmRendererWebGpu,
    gpu_buffer: &web_sys::GpuBuffer,
    buffers: &mut DynamicStorageBuffer<MeshResourceKey>,
) -> Result<bool> {
    let ranges = buffers.take_dirty_ranges();
    let span = direct_span(&ranges, buffers.raw_slice().len());
    buffers.recycle_dirty_ranges(ranges);
    let Some((start, end)) = span else {
        return Ok(false);
    };
    gpu.write_buffer(
        gpu_buffer,
        Some(start),
        &buffers.raw_slice()[start..end],
        None,
        None,
    )?;
    Ok(true)
}

/// From the first to the last changed byte of `(offset, length)` ranges, with
/// the ends moved to what WebGPU can copy.
fn direct_span(ranges: &[(usize, usize)], len: usize) -> Option<(usize, usize)> {
    let changed = ranges.iter().filter(|(_, size)| *size > 0);
    let start = changed.clone().map(|(offset, _)| *offset).min()?;
    let end = changed.map(|(offset, size)| offset + size).max()?;
    Some((start & !3, end.next_multiple_of(4).min(len)))
}

impl Meshes {
    /// Creates mesh storage and GPU buffers.
    pub fn new(
        gpu: &AwsmRendererWebGpu,
        preallocation: &crate::preallocation::Preallocation,
    ) -> Result<Self> {
        let limits = gpu.device.limits();
        // The pool is bound as storage too, which has a limit of its own.
        let max_buffer = limits.max_buffer_size() as usize;
        let max_pool = max_buffer.min(limits.max_storage_buffer_binding_size() as usize);
        let start = crate::preallocation::starting_size;
        let pool_size = start(preallocation.mesh_geometry_bytes, max_pool);
        let indices_size = start(preallocation.mesh_index_bytes, max_buffer);
        let transparency_size = start(preallocation.transparent_geometry_bytes, max_buffer);
        let deform_data = deform_data::DeformData::new(gpu, "Mesh Deform Data")?;

        Ok(Self {
            list: DenseSlotMap::with_key(),
            resources: DenseSlotMap::with_key(),
            bvh: crate::bvh::BvhStore::new(gpu)?,
            bvh_tlas_revision: 1,
            geometries: DenseSlotMap::with_key(),
            mesh_to_geometry: SecondaryMap::new(),
            geometry_to_meshes: SecondaryMap::new(),
            mesh_to_resource: SecondaryMap::new(),
            transform_to_meshes: SecondaryMap::new(),
            buffer_infos: MeshBufferInfos::new(),
            // Merged geometry pool: vis_data + attr_index + attr_data per mesh.
            mesh_geometry_pool_buffers: DynamicStorageBuffer::new_tight(
                pool_size,
                Some("MeshGeometryPool".to_string()),
            )
            .with_max_capacity(max_pool),
            mesh_geometry_pool_gpu_buffer: gpu.create_buffer(
                &BufferDescriptor::new(
                    Some("MeshGeometryPool"),
                    pool_size,
                    BufferUsage::new()
                        .with_copy_dst()
                        .with_vertex()
                        .with_storage()
                        .with_index(),
                )
                .into(),
            )?,
            mesh_geometry_pool_dirty: true,
            mesh_geometry_pool_first_upload: true,
            // visibility index
            visibility_geometry_index_buffers: DynamicStorageBuffer::new_tight(
                indices_size,
                Some("MeshVisibilityIndex".to_string()),
            )
            .with_max_capacity(max_buffer),
            visibility_geometry_index_gpu_buffer: gpu.create_buffer(
                &BufferDescriptor::new(
                    Some("MeshVisibilityIndex"),
                    indices_size,
                    BufferUsage::new().with_copy_dst().with_index(),
                )
                .into(),
            )?,
            visibility_geometry_index_dirty: true,
            visibility_geometry_index_first_upload: true,
            // transparency geometry
            transparency_geometry_data_buffers: DynamicStorageBuffer::new_tight(
                transparency_size,
                Some("MeshTransparencyData".to_string()),
            )
            .with_max_capacity(max_buffer),
            transparency_geometry_data_gpu_buffer: gpu.create_buffer(
                &BufferDescriptor::new(
                    Some("MeshTransparencyData"),
                    transparency_size,
                    BufferUsage::new()
                        .with_copy_dst()
                        .with_vertex()
                        .with_storage(),
                )
                .into(),
            )?,
            transparency_geometry_data_dirty: true,
            transparency_geometry_data_first_upload: true,
            mesh_geometry_pool_uploader: crate::buffer::mapped_uploader::MappedUploader::new(
                "MeshGeometryPool",
            ),
            visibility_geometry_index_uploader: crate::buffer::mapped_uploader::MappedUploader::new(
                "MeshVisibilityIndex",
            ),
            transparency_geometry_data_uploader:
                crate::buffer::mapped_uploader::MappedUploader::new("MeshTransparencyData"),
            meta: MeshMeta::new(gpu)?,
            // attribute morphs and skins
            morphs: Morphs::new(gpu, deform_data.clone())?,
            skins: Skins::new(gpu, deform_data.clone())?,
            deform_data,
            last_effective_material: SecondaryMap::new(),
            skin_zero_coverage_grace: SecondaryMap::new(),
            skin_consumers_scratch: HashMap::new(),
            touched_spare: Vec::new(),
            skip_skins_scratch: std::collections::HashSet::new(),
            skin_keys_scratch: Vec::new(),
            instance_attr_keys_scratch: Vec::new(),
            has_seen_hud: false,
            hud_revision: 0,
        })
    }

    /// Uploads the geometry-morph targets and skin joint indices/weights.
    pub(crate) fn write_deform_data_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        Ok(self.deform_data.write_gpu(
            logging,
            gpu,
            bind_groups,
            BindGroupCreate::DeformDataResize,
        )?)
    }

    /// Has any mesh ever been routed through the HUD render group?
    /// Sticky-true; used by `RenderTextures::views` to defer
    /// allocation of the HUD depth attachment until a HUD renderable
    /// actually exists. Builds that never insert a HUD mesh (the
    /// library / game default) save a full-screen depth attachment.
    pub fn has_seen_hud(&self) -> bool {
        self.has_seen_hud
    }

    /// Revision counter that bumps whenever a mesh enters the HUD render
    /// group. The `render()` transparent/HUD resolve kick watches this
    /// (together with the texture-pool shape) to decide when to
    /// re-resolve HUD meshes' transparent pipeline variants.
    pub fn hud_revision(&self) -> u64 {
        self.hud_revision
    }

    /// Internal: stickily mark that HUD rendering is now in use, and
    /// bump the HUD revision so the per-frame resolve kick re-checks.
    /// Called from the public `set_mesh_hud(.., true)` and any other
    /// insertion path that places a mesh into the HUD group from
    /// scratch.
    pub(crate) fn mark_hud_used(&mut self) {
        self.has_seen_hud = true;
        self.hud_revision = self.hud_revision.wrapping_add(1);
    }

    /// Walk every mesh with a `cheap_material_key` authored and patch
    /// its `MaterialMeshMeta.material_offset` to point at the
    /// *effective* material for this frame (cheap when coverage is
    /// below threshold, authored otherwise). Idempotent — the
    /// `last_effective_material` sidecar tracks the last patched
    /// value, so meshes whose effective key didn't change generate no
    /// GPU writes.
    ///
    /// Safety: the cheap-material compatibility constraint (same
    /// `MaterialShaderId` AND same `is_transparency_pass()`
    /// classification) is enforced by
    /// [`AwsmRenderer::set_mesh_cheap_material`] at authoring time —
    /// it returns `AwsmMeshError::IncompatibleCheapMaterial` on any
    /// pair that would violate it. This per-frame refresh therefore
    /// only swaps `material_offset`, not pipeline keys or pass-list
    /// membership. Without that constraint a cross-pass cheap
    /// material would land in the wrong renderable list relative to
    /// the meta data the shader reads and either silently no-op the
    /// cheap path or, worse, route a transparent material through
    /// the opaque pipeline. There is no separate validation helper —
    /// the public setter IS the validation entrypoint.
    ///
    /// Called once per frame from `AwsmRenderer::render` after
    /// `coverage.ingest` and before `meshes.meta.write_gpu`.
    pub fn refresh_cheap_material_routing(
        &mut self,
        materials: &crate::materials::Materials,
        coverage: &crate::coverage::MeshCoverage,
        default_threshold: u32,
    ) -> Result<()> {
        // Two-pass to avoid the immutable-borrow-of-self vs
        // mutable-borrow-of-self.meta conflict — gather updates first,
        // then apply.
        let mut updates: Vec<(MeshKey, u32, crate::materials::MaterialKey)> = Vec::new();
        for (mesh_key, mesh) in self.list.iter() {
            if mesh.cheap_material_key.is_none() {
                continue;
            }
            let effective = mesh.effective_material_key(mesh_key, coverage, default_threshold);
            let last = self.last_effective_material.get(mesh_key).copied();
            if last == Some(effective) {
                continue;
            }
            // Resolve to GPU offset now (still inside the immutable
            // borrow) so the update step doesn't need `materials`
            // access — keeps the mutation set tiny.
            let offset = materials.buffer_offset(effective)? as u32;
            updates.push((mesh_key, offset, effective));
        }
        for (mesh_key, offset, effective) in updates {
            // Only cache the patched value when the meta-buffer write
            // actually went through. `set_material_offset` returns
            // `false` when the mesh has no material-meta slot (either
            // never registered or removed between the gather and apply
            // phase — possible if a sync action races this routine).
            // Updating `last_effective_material` unconditionally would
            // suppress every future patch for that mesh: the next
            // gather pass sees `last == effective` and skips it, so the
            // GPU `material_offset` stays at whatever it was when the
            // slot was last alive (frequently a stale, just-recycled
            // index).
            if self.meta.set_material_offset(mesh_key, offset) {
                self.last_effective_material.insert(mesh_key, effective);
            } else {
                tracing::debug!(
                    "refresh_cheap_material_routing: mesh {mesh_key:?} has no material-meta slot; \
                     skipping cache update so the next gather pass retries"
                );
            }
        }
        Ok(())
    }

    /// Mapped-ring upload telemetry for mesh-side per-frame buffers.
    /// Aggregates the three internal uploaders (geometry pool,
    /// visibility index, transparency data) into one rollup.
    pub fn upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        let mut s = self.mesh_geometry_pool_uploader.stats();
        let b = self.visibility_geometry_index_uploader.stats();
        let c = self.transparency_geometry_data_uploader.stats();
        s.peak_ring_depth_used = s
            .peak_ring_depth_used
            .max(b.peak_ring_depth_used)
            .max(c.peak_ring_depth_used);
        s.fallback_count += b.fallback_count + c.fallback_count;
        s.map_async_wait_ms += b.map_async_wait_ms + c.map_async_wait_ms;
        s.bytes_uploaded_via_ring += b.bytes_uploaded_via_ring + c.bytes_uploaded_via_ring;
        s.bytes_uploaded_via_fallback +=
            b.bytes_uploaded_via_fallback + c.bytes_uploaded_via_fallback;
        s.bytes_uploaded_via_writebuffer +=
            b.bytes_uploaded_via_writebuffer + c.bytes_uploaded_via_writebuffer;
        s.resize_count += b.resize_count + c.resize_count;
        s
    }

    /// Register a [`geometry::GeometrySource`] (§1 ②) — CPU-only, NO GPU upload.
    /// Returns a [`geometry::GeometryKey`] that meshes bind to via `add_mesh`; the
    /// per-pass representations are packed+uploaded at the next `commit_load` from
    /// the union of bound materials, then the source is dropped. Many meshes may
    /// share one key (geometry dedup).
    pub fn register_geometry(&mut self, source: geometry::GeometrySource) -> geometry::GeometryKey {
        self.geometries.insert(source)
    }

    /// The retained source for a registered geometry, while it's still present
    /// (i.e. before its first commit consumes + frees it). `None` after that, or
    /// for an unknown key.
    pub fn geometry_source(&self, key: geometry::GeometryKey) -> Option<&geometry::GeometrySource> {
        self.geometries.get(key)
    }

    /// Number of registered geometries still holding source (drives the
    /// `UploadingGeometry` progress count).
    pub fn geometry_count(&self) -> usize {
        self.geometries.len()
    }

    /// Bind an already-built [`Mesh`] to a registered geometry (the deferred
    /// "append" — `add_mesh`'s storage half). Inserts the mesh (sync MeshKey),
    /// fills its world AABB from the geometry source, and records the binding maps.
    /// NO GPU upload, NO resource, NO meta — those happen at the next
    /// `resolve_geometry` (commit). Returns the MeshKey.
    pub(crate) fn bind_mesh(
        &mut self,
        mut mesh: Mesh,
        geometry_key: geometry::GeometryKey,
    ) -> Result<MeshKey> {
        let source = self
            .geometries
            .get(geometry_key)
            .ok_or(AwsmMeshError::GeometryNotFound(geometry_key))?;
        if mesh.world_aabb.is_none() {
            mesh.world_aabb = mesh.local_bounds.clone().or_else(|| source.aabb.clone());
        }
        let mesh_key = self.list.insert(mesh);
        self.mesh_to_geometry.insert(mesh_key, geometry_key);
        self.geometry_to_meshes
            .entry(geometry_key)
            .unwrap()
            .or_default()
            .push(mesh_key);
        Ok(mesh_key)
    }

    /// THE geometry commit (`commit_load` phase 0, §2): for every registered
    /// geometry, derive + upload the representation(s) the union of its bound
    /// materials needs — ONCE each — into a single shared resource, wire every
    /// bound mesh to it, then FREE the source. Returns the wired mesh keys (for the
    /// caller to sync into the spatial index). Idempotent on an empty registry.
    ///
    /// Reuses the existing `insert_resource` (upload) + `wire_instance` (per-mesh)
    /// plumbing — the only new logic is the union-of-kinds + pack-from-source. A
    /// geometry registered but never bound is simply dropped (source freed).
    pub(crate) fn resolve_geometry(
        &mut self,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<Vec<MeshKey>> {
        let geometry_keys: Vec<geometry::GeometryKey> = self.geometries.keys().collect();
        let mut wired = Vec::new();
        for gkey in geometry_keys {
            wired.extend(self.resolve_one(gkey, materials, transforms)?);
        }
        Ok(wired)
    }

    /// Resolve a SINGLE registered geometry: pack the representation(s) the union
    /// of its bound materials needs (once each), upload into one shared resource,
    /// wire every bound mesh, and free the source. Returns the wired mesh keys
    /// (empty if the geometry is unknown or unbound). Shared by the commit-time
    /// `resolve_geometry` (all pending) and the eager `add_raw_mesh` (its one
    /// geometry — so a one-off raw mesh draws immediately, sync, without a commit).
    pub(crate) fn resolve_one(
        &mut self,
        gkey: geometry::GeometryKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<Vec<MeshKey>> {
        use crate::meshes::geometry::{geometry_kind, GeometryReps};

        // Take the source OUT (frees it — §1 ②) so the uploads below can borrow
        // `&mut self` without aliasing the registry. `remove` is unconditional, and
        // the returned `source` is dropped at the end of this scope — so after a
        // resolve the registry holds NO `GeometrySource` for `gkey` (source-freed
        // invariant, §7). The only retained CPU state is the GPU offsets + layout.
        let Some(source) = self.geometries.remove(gkey) else {
            return Ok(Vec::new());
        };
        let bound = self.geometry_to_meshes.remove(gkey).unwrap_or_default();
        if bound.is_empty() {
            return Ok(Vec::new()); // registered but never bound — nothing to build.
        }
        let mut wired = Vec::new();

        {
            // UNION the kinds over the bound meshes' materials → the distinct reps to
            // build, ONCE each (dedup, §7 — see `GeometryReps::count`). Same fold the
            // `reps_union_dedups_to_distinct_kinds_not_instance_count` test pins.
            let reps = GeometryReps::from_kinds(bound.iter().filter_map(|&mk| {
                let mesh = self.list.get(mk)?;
                let material = materials.get(mesh.material_key).ok()?;
                Some(geometry_kind(
                    material,
                    mesh.hud,
                    materials.forward_opaque(),
                    mesh.cast_shadows,
                ))
            }));
            let want_visibility = reps.visibility;
            let want_transparency = reps.transparency;
            // Tangents are generated once iff ANY bound material samples a normal map.
            let want_tangents = bound.iter().any(|&mk| {
                self.list
                    .get(mk)
                    .and_then(|mesh| materials.get(mesh.material_key).ok())
                    .is_some_and(crate::raw_mesh::material_wants_tangents)
            });

            // Tangents (commit-time): prefer AUTHORED tangents (e.g. glTF TANGENT);
            // else generate via MikkTSpace iff a bound material samples a normal map
            // (gated — see §6 step 2). `None` ⇒ the packer's synthetic fallback.
            let tangents = source.tangents.clone().or_else(|| {
                if want_tangents {
                    source.uvs0.as_ref().and_then(|uvs| {
                        awsm_renderer_tangents::generate_tangents(
                            &source.positions,
                            &source.normals,
                            uvs,
                            &source.indices,
                        )
                    })
                } else {
                    None
                }
            });

            // Pack exactly the needed representation(s), once each.
            let visibility_bytes = want_visibility.then(|| {
                crate::mesh_pack::pack_visibility_bytes(
                    &source.positions,
                    &source.normals,
                    tangents.as_deref(),
                    &source.indices,
                    source.front_face,
                )
            });
            let transparency_bytes = want_transparency.then(|| {
                crate::mesh_pack::pack_transparency_bytes(
                    &source.positions,
                    &source.normals,
                    tangents.as_deref(),
                    source.vertex_count(),
                )
            });

            // Rebuild the layout descriptor from the source (vis/transp Some/None
            // matches what we packed; triangles from the source attributes).
            let triangle_count = source.triangle_count();
            let buffer_info = buffer_info::MeshBufferInfo {
                visibility_geometry_vertex: visibility_bytes.as_ref().map(|_| {
                    MeshBufferVertexInfo {
                        count: triangle_count * 3,
                    }
                }),
                transparency_geometry_vertex: transparency_bytes.as_ref().map(|_| {
                    MeshBufferVertexInfo {
                        count: source.vertex_count(),
                    }
                }),
                triangles: buffer_info::MeshBufferTriangleInfo {
                    count: triangle_count,
                    vertex_attribute_indices: buffer_info::MeshBufferAttributeIndexInfo {
                        count: triangle_count * 3,
                    },
                    vertex_attributes: source.vertex_attributes.clone(),
                    vertex_attributes_size: source.custom_attribute_bytes.len(),
                    triangle_data: buffer_info::MeshBufferTriangleDataInfo {
                        size_per_triangle: 12,
                        total_size: triangle_count * 12,
                    },
                },
                // Morph/skin layout travels with the geometry source (deltas are
                // kind-independent). `None` for the raw path; the glTF decoder fills
                // these when it produces morphed/skinned geometry (§6 step 5).
                geometry_morph: source.geometry_morph_info.clone(),
                material_morph: source.material_morph_info.clone(),
                skin: source.skin_info.clone(),
            };
            let buffer_info_key = self.buffer_infos.insert(buffer_info);

            // ONE shared upload for this geometry; refcount = number of bound meshes.
            let resource_key = self.insert_resource(
                buffer_info_key,
                visibility_bytes.as_deref(),
                transparency_bytes.as_deref(),
                &source.custom_attribute_bytes,
                &source.attribute_index_bytes,
                source.aabb.clone(),
                source.geometry_morph_key,
                source.material_morph_key,
                source.skin_key,
            )?;
            if let Some(resource) = self.resources.get_mut(resource_key) {
                resource.refcount = bound.len();
            }

            // Software-BVH BLAS for reflections: STATIC meshes only — a
            // skinned mesh's rest pose would reflect frozen limbs, and a
            // geometry-morphed mesh would reflect its frozen base pose (the
            // same rationale). Built here because this is the last moment
            // the CPU-side positions/indices exist. Capped inside `add` —
            // over-cap meshes simply stay on the SSR/probe path.
            if source.skin_key.is_none()
                && source.geometry_morph_key.is_none()
                && !source.indices.is_empty()
            {
                self.bvh
                    .add(resource_key, &source.positions, &source.indices);
                self.bvh_tlas_revision += 1;
            }

            // Wire every bound mesh to the shared resource (flags + meta).
            for &mk in &bound {
                self.wire_instance(mk, resource_key, materials, transforms)?;
                self.mesh_to_geometry.remove(mk);
                wired.push(mk);
            }
        }

        Ok(wired)
    }

    // (The legacy eager `insert` / `insert_public` entry points are gone — all
    // geometry now flows through `register_geometry` → `add_mesh` → `resolve_one`
    // (commit), §1. `insert_resource` below is the shared upload primitive that
    // `resolve_one` calls per (geometry, kind); `insert_instance` wires a
    // duplicated instance to an already-built resource.)

    fn insert_resource(
        &mut self,
        buffer_info_key: MeshBufferInfoKey,
        visibility_geometry_data: Option<&[u8]>,
        transparency_geometry_data: Option<&[u8]>,
        attribute_data: &[u8],
        attribute_index: &[u8],
        aabb: Option<Aabb>,
        geometry_morph_key: Option<GeometryMorphKey>,
        material_morph_key: Option<MaterialMorphKey>,
        skin_key: Option<SkinKey>,
    ) -> Result<MeshResourceKey> {
        let buffer_info = self.buffer_infos.get(buffer_info_key)?;

        // Pre-validate geometry buffer info before any mutation.
        if visibility_geometry_data.is_some() && buffer_info.visibility_geometry_vertex.is_none() {
            return Err(AwsmMeshError::VisibilityGeometryBufferInfoNotFound(
                buffer_info_key,
            ));
        }

        let resource_key = self.resources.insert(MeshResource {
            buffer_info_key,
            visibility_geometry_data_offset: None,
            transparency_geometry_data_offset: None,
            custom_attribute_data_offset: 0,
            custom_attribute_index_offset: 0,
            aabb,
            geometry_morph_key,
            material_morph_key,
            skin_key,
            refcount: 1,
        });

        // Perform all fallible buffer updates in one pass so we can roll back on error.
        // The merged geometry pool holds [vis_data || attr_index || attr_data] per mesh
        // in one allocation; per-section offsets are computed from the section sizes.
        let vis_data_len = visibility_geometry_data.map(|d| d.len()).unwrap_or(0);
        let attr_index_len = attribute_index.len();
        let offsets_result: Result<(Option<usize>, Option<usize>, usize, usize)> = (|| {
            if let Some(geometry_data) = visibility_geometry_data {
                let vertex_info = buffer_info
                    .visibility_geometry_vertex
                    .as_ref()
                    .expect("visibility_geometry_vertex presence pre-validated");
                let mut geometry_index = Vec::new();
                for i in 0..vertex_info.count {
                    geometry_index.extend_from_slice(&(i as u32).to_le_bytes());
                }
                self.visibility_geometry_index_buffers
                    .update(resource_key, &geometry_index)
                    .map_err(|e| {
                        AwsmMeshError::BufferCapacityOverflow(format!(
                            "visibility geometry index: {e}"
                        ))
                    })?;
                self.visibility_geometry_index_dirty = true;

                let mut combined =
                    Vec::with_capacity(geometry_data.len() + attr_index_len + attribute_data.len());
                combined.extend_from_slice(geometry_data);
                combined.extend_from_slice(attribute_index);
                combined.extend_from_slice(attribute_data);
                let base = self
                    .mesh_geometry_pool_buffers
                    .update(resource_key, &combined)
                    .map_err(|e| {
                        AwsmMeshError::BufferCapacityOverflow(format!("mesh geometry pool: {e}"))
                    })?;
                self.mesh_geometry_pool_dirty = true;

                let visibility_offset = Some(base);
                let custom_attribute_indices_offset = base + vis_data_len;
                let custom_attribute_data_offset = base + vis_data_len + attr_index_len;

                let transparency_offset = match transparency_geometry_data {
                    Some(geometry_data) => {
                        let offset = self
                            .transparency_geometry_data_buffers
                            .update(resource_key, geometry_data)
                            .map_err(|e| {
                                AwsmMeshError::BufferCapacityOverflow(format!(
                                    "transparency geometry data: {e}"
                                ))
                            })?;
                        self.transparency_geometry_data_dirty = true;
                        Some(offset)
                    }
                    None => None,
                };

                Ok((
                    visibility_offset,
                    transparency_offset,
                    custom_attribute_indices_offset,
                    custom_attribute_data_offset,
                ))
            } else {
                let mut combined = Vec::with_capacity(attr_index_len + attribute_data.len());
                combined.extend_from_slice(attribute_index);
                combined.extend_from_slice(attribute_data);
                let base = self
                    .mesh_geometry_pool_buffers
                    .update(resource_key, &combined)
                    .map_err(|e| {
                        AwsmMeshError::BufferCapacityOverflow(format!("mesh geometry pool: {e}"))
                    })?;
                self.mesh_geometry_pool_dirty = true;

                let custom_attribute_indices_offset = base;
                let custom_attribute_data_offset = base + attr_index_len;

                let transparency_offset = match transparency_geometry_data {
                    Some(geometry_data) => {
                        let offset = self
                            .transparency_geometry_data_buffers
                            .update(resource_key, geometry_data)
                            .map_err(|e| {
                                AwsmMeshError::BufferCapacityOverflow(format!(
                                    "transparency geometry data: {e}"
                                ))
                            })?;
                        self.transparency_geometry_data_dirty = true;
                        Some(offset)
                    }
                    None => None,
                };

                Ok((
                    None,
                    transparency_offset,
                    custom_attribute_indices_offset,
                    custom_attribute_data_offset,
                ))
            }
        })();

        let (
            visibility_geometry_data_offset,
            transparency_geometry_data_offset,
            custom_attribute_indices_offset,
            custom_attribute_data_offset,
        ) = match offsets_result {
            Ok(offsets) => offsets,
            Err(e) => {
                // Roll back any partial buffer allocations and the resource entry itself.
                self.visibility_geometry_index_buffers.remove(resource_key);
                self.mesh_geometry_pool_buffers.remove(resource_key);
                self.transparency_geometry_data_buffers.remove(resource_key);
                self.resources.remove(resource_key);
                return Err(e);
            }
        };

        // KEEP THIS AROUND FOR DEBUGGING
        // Very helpful - shows all the non-position vertex attributes and triangle indices
        // tracing::info!(
        //     "attribute indices: {:?}",
        //     buffer_info
        //         .triangles
        //         .vertex_attribute_indices
        //         .debug_to_vec(attribute_index)
        // );
        // for attr in buffer_info.triangles.vertex_attributes.iter() {
        //     tracing::info!(
        //         "attribute data {:?}: {:?}",
        //         attr,
        //         buffer_info
        //             .triangles
        //             .debug_get_attribute_vec_f32(attr, attribute_data)
        //     );
        // }

        // for attr in buffer_info.triangles.vertex_attributes.iter() {
        //     match attr {
        //         crate::mesh::MeshBufferVertexAttributeInfo::Custom(
        //             crate::mesh::MeshBufferCustomVertexAttributeInfo::Colors { .. },
        //         ) => {
        //             tracing::info!(
        //                 "attribute data {:?}: {:?}",
        //                 attr,
        //                 buffer_info
        //                     .triangles
        //                     .debug_get_attribute_vec_f32(attr, attribute_data)
        //             );
        //         }
        //         _ => {}
        //     }
        // }

        if let Some(resource) = self.resources.get_mut(resource_key) {
            resource.visibility_geometry_data_offset = visibility_geometry_data_offset;
            resource.transparency_geometry_data_offset = transparency_geometry_data_offset;
            resource.custom_attribute_data_offset = custom_attribute_data_offset;
            resource.custom_attribute_index_offset = custom_attribute_indices_offset;
        }

        Ok(resource_key)
    }

    fn insert_instance(
        &mut self,
        mesh: Mesh,
        resource_key: MeshResourceKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<MeshKey> {
        let mesh_key = self.list.insert(mesh);
        self.wire_instance(mesh_key, resource_key, materials, transforms)?;
        Ok(mesh_key)
    }

    /// Wires an ALREADY-inserted mesh (in `self.list`) to its shared GPU
    /// `resource_key`: derives the pass-routing flags from the resource's
    /// representation offsets, fills the world AABB, registers the HUD/transform
    /// bookkeeping, and writes the per-mesh meta. The single choke point shared by
    /// the legacy `insert` path (via `insert_instance`) AND the geometry-transaction
    /// `resolve_geometry`, which binds N meshes to one resource. Bumps no refcount —
    /// the caller owns that (each `insert` resource starts at 1; `resolve_geometry`
    /// sets it to the bound-mesh count).
    fn wire_instance(
        &mut self,
        mesh_key: MeshKey,
        resource_key: MeshResourceKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<()> {
        // A mesh (re)bound to a resource/material is a TLAS instance change.
        self.bvh_tlas_revision += 1;
        let (
            resource_aabb,
            buffer_info_key,
            visibility_geometry_data_offset,
            transparency_geometry_data_offset,
            custom_attribute_index_offset,
            custom_attribute_data_offset,
            geometry_morph_key,
            material_morph_key,
            skin_key,
        ) = {
            let resource = self
                .resources
                .get(resource_key)
                .ok_or(AwsmMeshError::ResourceNotFound(resource_key))?;
            (
                resource.aabb.clone(),
                resource.buffer_info_key,
                resource.visibility_geometry_data_offset,
                resource.transparency_geometry_data_offset,
                resource.custom_attribute_index_offset,
                resource.custom_attribute_data_offset,
                resource.geometry_morph_key,
                resource.material_morph_key,
                resource.skin_key,
            )
        };

        let transform_key = {
            let mesh = self
                .list
                .get_mut(mesh_key)
                .ok_or(AwsmMeshError::MeshNotFound(mesh_key))?;
            // Flags DERIVED from the resource's actual representation offsets — the
            // routing flags can never disagree with the uploaded buffers.
            mesh.has_visibility_geometry = visibility_geometry_data_offset.is_some();
            mesh.has_transparency_geometry = transparency_geometry_data_offset.is_some();
            if mesh.world_aabb.is_none() {
                mesh.world_aabb = mesh.local_bounds.clone().or(resource_aabb);
            }
            // T2.6: catch the insert-with-`hud: true` path too — either route into
            // the HUD render group trips the sticky flag so the HUD depth attachment
            // lands by the next render frame.
            if mesh.hud {
                self.has_seen_hud = true;
                self.hud_revision = self.hud_revision.wrapping_add(1);
            }
            mesh.transform_key
        };

        self.mesh_to_resource.insert(mesh_key, resource_key);
        self.transform_to_meshes
            .entry(transform_key)
            .unwrap()
            .or_default()
            .push(mesh_key);

        let mesh = self
            .list
            .get(mesh_key)
            .ok_or(AwsmMeshError::MeshNotFound(mesh_key))?
            .clone();
        let buffer_info = self.buffer_infos.get(buffer_info_key)?;
        self.meta.insert(
            mesh_key,
            &mesh,
            buffer_info,
            visibility_geometry_data_offset,
            custom_attribute_index_offset,
            custom_attribute_data_offset,
            // Per-instance overrides (skinned/morphed prefab clones sharing the
            // resource) win over the shared resource's keys — the meta slot is
            // per-mesh, so each clone's shader reads its OWN skin palette /
            // morph weights over the shared geometry.
            mesh.instance_geometry_morph_key.or(geometry_morph_key),
            material_morph_key,
            mesh.instance_skin_key.or(skin_key),
            materials,
            transforms,
            &self.morphs,
            &self.skins,
        )?;

        Ok(())
    }

    /// Duplicates a mesh instance and assigns a new transform key.
    ///
    /// This low-level API only duplicates mesh storage state. Callers that need pass-specific
    /// renderer mappings (for example transparent material pipeline keys) should use
    /// `AwsmRenderer::duplicate_mesh_with_transform`.
    pub(crate) fn duplicate_with_transform(
        &mut self,
        mesh_key: MeshKey,
        new_transform_key: TransformKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<MeshKey> {
        let mesh = self.get(mesh_key)?.clone();
        // A source that is itself a per-instance clone carries OWNED instance
        // keys (skin / morph weights) — the duplicate must mint its OWN
        // (over the same joints / targets), never alias them: both meshes
        // free their instance keys on removal, so sharing would double-free
        // and couple their animation state.
        let instance_skin_key = match mesh.instance_skin_key {
            Some(sk) => {
                let joints = self.skins.read_joint_transforms(sk)?;
                Some(self.skins.insert_instance(sk, joints)?)
            }
            None => None,
        };
        let resource_key = self.resource_key(mesh_key)?;
        // Same fallback as `duplicate_skinned_with_new_skin`: when the source
        // is the ORIGINAL (morph weights live on the resource, no instance
        // key), the duplicate still mints its own weights slot — otherwise the
        // two meshes would animate through the one resource-level slot.
        let instance_geometry_morph_key = {
            let source_morph = mesh.instance_geometry_morph_key.or_else(|| {
                self.resources
                    .get(resource_key)
                    .and_then(|r| r.geometry_morph_key)
            });
            match source_morph {
                Some(mk) => Some(self.morphs.geometry.insert_instance(mk)?),
                None => None,
            }
        };
        let local_aabb = {
            let resource = self
                .resources
                .get_mut(resource_key)
                .ok_or(AwsmMeshError::ResourceNotFound(resource_key))?;
            resource.refcount += 1;
            mesh.local_bounds.clone().or_else(|| resource.aabb.clone())
        };

        // Pre-transform the AABB into the new transform's world space.
        // `update_world` only refreshes meshes whose transform key is
        // currently dirty — but a duplicated mesh is often re-parented
        // under a transform whose dirty flag has long since cleared,
        // so without this the world_aabb stays at the local-space AABB
        // and consumers (frustum culling, selection bboxes, gizmo
        // centering) see an unrotated, unscaled box.
        let world_aabb = match (
            local_aabb.as_ref(),
            transforms.get_world(new_transform_key).ok(),
        ) {
            (Some(aabb), Some(world_mat)) => Some(aabb.transformed(world_mat)),
            (Some(aabb), None) => Some(aabb.clone()),
            (None, _) => None,
        };

        let mut new_mesh = mesh.clone();
        new_mesh.transform_key = new_transform_key;
        new_mesh.world_aabb = world_aabb;
        new_mesh.instance_skin_key = instance_skin_key;
        new_mesh.instance_geometry_morph_key = instance_geometry_morph_key;

        self.insert_instance(new_mesh, resource_key, materials, transforms)
    }

    /// Duplicate a SKINNED mesh into `new_transform_key` with an INDEPENDENT
    /// per-instance skin. Unlike [`Self::duplicate_with_transform`] — which
    /// shares the source `MeshResource`, and thus its single `skin_key`, across
    /// every duplicate, binding them all to the ONE template skeleton (they
    /// render collapsed on top of each other) — this stores `new_skin_key` as a
    /// PER-MESH override ([`Mesh::instance_skin_key`]) so each prefab instance
    /// deforms through its own cloned skeleton while the geometry/buffer-info
    /// stay the source's SHARED resource (refcounted; NOTHING re-uploads —
    /// axis 4's "clone must never clone data"). Per-instance GPU data is the
    /// skin's joint-matrix palette plus (when the source is morphed) a fresh
    /// morph WEIGHTS slot — morph target values and the per-vertex
    /// joint/weight stream are shared with the source.
    pub(crate) fn duplicate_skinned_with_new_skin(
        &mut self,
        mesh_key: MeshKey,
        new_transform_key: TransformKey,
        new_skin_key: SkinKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<MeshKey> {
        let mesh = self.get(mesh_key)?.clone();
        let source_resource_key = self.resource_key(mesh_key)?;
        // Per-instance morph WEIGHTS over the source's (effective) morph
        // targets, so a clone's morph animation is independent — minted before
        // the refcount bump so an allocation failure leaves nothing to unwind.
        let instance_geometry_morph_key = {
            let source_morph = mesh.instance_geometry_morph_key.or_else(|| {
                self.resources
                    .get(source_resource_key)
                    .and_then(|r| r.geometry_morph_key)
            });
            match source_morph {
                Some(mk) => Some(self.morphs.geometry.insert_instance(mk)?),
                None => None,
            }
        };

        let aabb = {
            let resource = self
                .resources
                .get_mut(source_resource_key)
                .ok_or(AwsmMeshError::ResourceNotFound(source_resource_key))?;
            resource.refcount += 1;
            mesh.local_bounds.clone().or_else(|| resource.aabb.clone())
        };

        let world_aabb = match (aabb.as_ref(), transforms.get_world(new_transform_key).ok()) {
            (Some(a), Some(w)) => Some(a.transformed(w)),
            (Some(a), None) => Some(a.clone()),
            (None, _) => None,
        };
        let mut new_mesh = mesh;
        new_mesh.transform_key = new_transform_key;
        new_mesh.world_aabb = world_aabb;
        new_mesh.instance_skin_key = Some(new_skin_key);
        new_mesh.instance_geometry_morph_key = instance_geometry_morph_key;
        self.insert_instance(new_mesh, source_resource_key, materials, transforms)
    }

    /// Duplicates all meshes under a transform into a new transform key.
    pub(crate) fn duplicate_by_transform_key(
        &mut self,
        transform_key: TransformKey,
        materials: &Materials,
        transforms: &mut Transforms,
    ) -> Result<(TransformKey, Vec<MeshKey>)> {
        let mesh_keys = self
            .transform_to_meshes
            .get(transform_key)
            .cloned()
            .ok_or(AwsmMeshError::TransformHasNoMeshes(transform_key))?;

        if mesh_keys.is_empty() {
            return Err(AwsmMeshError::TransformHasNoMeshes(transform_key));
        }

        for mesh_key in &mesh_keys {
            if self.get(*mesh_key)?.instanced {
                return Err(AwsmMeshError::InstancedMeshUnsupported(*mesh_key));
            }
        }

        let new_transform_key = transforms.duplicate(transform_key)?;

        let mut new_mesh_keys = Vec::with_capacity(mesh_keys.len());
        for mesh_key in mesh_keys {
            let new_mesh_key =
                self.duplicate_with_transform(mesh_key, new_transform_key, materials, transforms)?;
            new_mesh_keys.push(new_mesh_key);
        }

        Ok((new_transform_key, new_mesh_keys))
    }

    /// Splits a mesh into a new transform key so it can move independently.
    pub(crate) fn split_mesh(
        &mut self,
        mesh_key: MeshKey,
        transforms: &mut Transforms,
        materials: &Materials,
    ) -> Result<TransformKey> {
        let old_transform_key = self.get(mesh_key)?.transform_key;
        if self.get(mesh_key)?.instanced {
            return Err(AwsmMeshError::InstancedMeshUnsupported(mesh_key));
        }

        let new_transform_key = transforms.duplicate(old_transform_key)?;

        self.update_mesh_transform(
            mesh_key,
            old_transform_key,
            new_transform_key,
            materials,
            transforms,
        )?;

        Ok(new_transform_key)
    }

    /// Splits all meshes under a transform into independent transforms.
    pub(crate) fn split_meshes_by_transform_key(
        &mut self,
        transform_key: TransformKey,
        transforms: &mut Transforms,
        materials: &Materials,
    ) -> Result<Vec<(MeshKey, TransformKey)>> {
        let mesh_keys = self
            .transform_to_meshes
            .get(transform_key)
            .cloned()
            .ok_or(AwsmMeshError::TransformHasNoMeshes(transform_key))?;

        if mesh_keys.is_empty() {
            return Err(AwsmMeshError::TransformHasNoMeshes(transform_key));
        }

        let mut out = Vec::with_capacity(mesh_keys.len());
        for mesh_key in mesh_keys {
            let new_transform_key = self.split_mesh(mesh_key, transforms, materials)?;
            out.push((mesh_key, new_transform_key));
        }

        Ok(out)
    }

    /// Joins multiple meshes under a single transform key.
    pub(crate) fn join_meshes(
        &mut self,
        mesh_keys: &[MeshKey],
        transforms: &mut Transforms,
        materials: &Materials,
        transform_override: Option<Transform>,
    ) -> Result<(TransformKey, Vec<MeshKey>)> {
        if mesh_keys.is_empty() {
            return Err(AwsmMeshError::MeshListEmpty);
        }

        for mesh_key in mesh_keys {
            if self.get(*mesh_key)?.instanced {
                return Err(AwsmMeshError::InstancedMeshUnsupported(*mesh_key));
            }
        }

        let mut common_parent = None;
        for (index, mesh_key) in mesh_keys.iter().enumerate() {
            let mesh = self.get(*mesh_key)?;
            let parent = transforms.get_parent(mesh.transform_key).ok();
            if index == 0 {
                common_parent = parent;
            } else if common_parent != parent {
                common_parent = None;
                break;
            }
        }

        let new_local = match transform_override {
            Some(transform) => transform,
            None => {
                let mut center_sum = glam::Vec3::ZERO;
                for mesh_key in mesh_keys {
                    let mesh = self.get(*mesh_key)?;
                    let center = mesh
                        .world_aabb
                        .as_ref()
                        .map(|aabb| aabb.center())
                        .or_else(|| {
                            transforms
                                .get_world(mesh.transform_key)
                                .ok()
                                .map(|m| m.w_axis.truncate())
                        })
                        .unwrap_or(glam::Vec3::ZERO);
                    center_sum += center;
                }
                let centroid_world = center_sum / mesh_keys.len() as f32;
                let local_translation = match common_parent {
                    Some(parent_key) => transforms
                        .get_world(parent_key)
                        .ok()
                        .map(|m| m.inverse().transform_point3(centroid_world))
                        .unwrap_or(centroid_world),
                    None => centroid_world,
                };
                Transform::IDENTITY.with_translation(local_translation)
            }
        };

        let new_transform_key = transforms.insert(new_local, common_parent);

        let moved = mesh_keys.to_vec();
        for mesh_key in &moved {
            let old_transform_key = self.get(*mesh_key)?.transform_key;
            self.update_mesh_transform(
                *mesh_key,
                old_transform_key,
                new_transform_key,
                materials,
                transforms,
            )?;
        }

        Ok((new_transform_key, moved))
    }

    /// Updates world-space AABBs for meshes affected by dirty transforms or instances.
    ///
    /// Returns every mesh key whose `world_aabb` was potentially refreshed
    /// this call. The caller (currently `AwsmRenderer::update_transforms`)
    /// uses the list to mirror the new AABBs into the spatial index.
    pub fn update_world(
        &mut self,
        dirty_transforms: &HashMap<TransformKey, Mat4>,
        dirty_instances: &std::collections::HashSet<TransformKey>,
        transforms: &Transforms,
        instances: &Instances,
        frame_index: u64,
        // Coverage data is consulted at gate time. Empty = consumers
        // fall through to their conservative defaults (always update),
        // so the parameter is harmless when the GPU coverage pass
        // isn't wired yet on the producer side.
        coverage: &crate::coverage::MeshCoverage,
        // Current camera frustum, if any. The coverage-driven
        // skin-skip uses this as a "BVH-visible override": a skin
        // whose consumer meshes' world AABBs are all *out of frustum*
        // is genuinely off-screen; if any AABB is in-frustum the
        // skin is likely about to (or already) disocclude, so we
        // continue animating to dodge rest-pose pop-in. `None` is
        // treated conservatively (assume in-frustum, never skip
        // via coverage) — used by first-frame paths that don't
        // have a camera matrix yet.
        frustum: Option<&crate::frustum::Frustum>,
    ) -> Vec<MeshKey> {
        // Dedup'd union of the two dirty sets, without materialising a
        // per-frame `HashSet`: walk the map's keys, then the instance keys
        // that aren't already in the map ([[avoid-per-frame-allocations]]).
        let update_keys = dirty_transforms.keys().copied().chain(
            dirty_instances
                .iter()
                .copied()
                .filter(|key| !dirty_transforms.contains_key(key)),
        );

        let mut touched = std::mem::take(&mut self.touched_spare);
        touched.clear();

        // Any moved transform can move a TLAS instance — one bump covers
        // the frame (the TLAS rebuild reads every instance anyway).
        if !dirty_transforms.is_empty() || !dirty_instances.is_empty() {
            self.bvh_tlas_revision += 1;
        }

        // This doesn't mark anything as dirty, it just updates the world AABB for frustum culling and depth sorting
        for transform_key in update_keys {
            let world_mat = dirty_transforms
                .get(&transform_key)
                .copied()
                .or_else(|| transforms.get_world(transform_key).ok().copied());

            let world_mat = match world_mat {
                Some(mat) => mat,
                None => continue,
            };

            if let Some(mesh_keys) = self.transform_to_meshes.get(transform_key) {
                for mesh_key in mesh_keys {
                    if !self.list.contains_key(*mesh_key) {
                        continue;
                    }
                    let world_aabb = self.rigid_world_aabb(*mesh_key, &world_mat, instances);
                    if let Some(mesh) = self.list.get_mut(*mesh_key) {
                        mesh.world_aabb = world_aabb;
                    }
                    touched.push(*mesh_key);
                }
            }
        }

        // Skin-skip gate. Two layers compose:
        //
        //   1. `skin_update_period` cadence — purely period-based, no
        //      coverage / frustum input. A `period = 4` skin only
        //      updates on frames whose `frame_index % 4 == 0`. Drives
        //      the distance-LOD skinning policy.
        //
        //   2. Coverage-driven skip with grace period + BVH override.
        //      Layer (1) gates *cadence*; this gates *visibility*. A
        //      skin every one of whose consumer meshes had coverage = 0
        //      last frame AND whose AABBs all sit outside the camera
        //      frustum is genuinely off-screen → safe to skip.
        //
        //      The grace period (`SKIN_COVERAGE_GRACE_FRAMES`) protects
        //      multi-primitive characters (e.g. BrainStem's 59
        //      primitives sharing one skeleton) where one submesh
        //      briefly self-occludes another for a frame or two. Without
        //      grace, that submesh freezes in its last-skinned pose;
        //      when the occluder moves and reveals it, it pops into
        //      view in rest pose. The grace counter lets the skin
        //      keep animating for the first ~2 frames of zero coverage
        //      so a brief self-occlusion doesn't propagate.
        //
        //      The BVH override (`frustum.intersects_aabb`) catches the
        //      complementary case: a skin re-entering the frustum is
        //      about to disocclude, so we resume animation immediately
        //      regardless of last-frame coverage.
        //
        // `cheap_material_pixel_threshold` (the other coverage consumer)
        // doesn't suffer from rest-pose persistence — it just picks
        // a cheaper shader on the next frame.
        const SKIN_COVERAGE_GRACE_FRAMES: u32 = 2;
        // Reused per-frame set (cleared, capacity kept) — restored to
        // `self.skip_skins_scratch` at the end of this call.
        let mut skip_skins = std::mem::take(&mut self.skip_skins_scratch);
        skip_skins.clear();
        // Build the inverted index skin_key → Vec<MeshKey> once so the
        // per-skin BVH / coverage walk is O(meshes) total instead of
        // O(skins × meshes). Empty entries are fine (a skin with no
        // consumer meshes can't show pop-in by definition).
        //
        // `skin_consumers_scratch` is a persistent field on `Meshes`
        // that's `clear()`-ed (not dropped) here so the outer HashMap
        // and each bucket Vec keep their capacities frame-to-frame.
        // Steady-state heap traffic drops to ~zero once the map sizes
        // up; we still pay one rebucket walk per frame, which is the
        // O(meshes) cost the original comment promised. The
        // disjoint-field destructure scopes the mutable borrow to
        // this block; downstream code then re-borrows the scratch
        // immutably via `&self.skin_consumers_scratch`.
        {
            let Self {
                list,
                mesh_to_resource,
                resources,
                skin_consumers_scratch,
                ..
            } = self;
            for bucket in skin_consumers_scratch.values_mut() {
                bucket.clear();
            }
            for (mesh_key, mesh) in list.iter() {
                let Some(resource_key) = mesh_to_resource.get(mesh_key).copied() else {
                    continue;
                };
                let Some(resource) = resources.get(resource_key) else {
                    continue;
                };
                // Per-instance skin override (prefab clones sharing the
                // resource) wins — each clone is a consumer of ITS skin.
                if let Some(skin_key) = mesh.instance_skin_key.or(resource.skin_key) {
                    skin_consumers_scratch
                        .entry(skin_key)
                        .or_default()
                        .push(mesh_key);
                }
            }
        }
        let skin_consumers: &HashMap<SkinKey, Vec<MeshKey>> = &self.skin_consumers_scratch;

        if frame_index > 0 {
            // Reused per-frame snapshot (cleared, capacity kept) — collected
            // to decouple the `skins` borrow from the grace-counter writes
            // below; restored to `self.skin_keys_scratch` at the end.
            let mut skin_keys = std::mem::take(&mut self.skin_keys_scratch);
            skin_keys.clear();
            skin_keys.extend(self.skins.iter_skin_keys());
            for skin_key in skin_keys.iter().copied() {
                // Layer 1: cadence gate.
                if !self.skin_should_update_this_frame(skin_key, frame_index) {
                    skip_skins.insert(skin_key);
                    continue;
                }

                // Layer 2: coverage + BVH + grace.
                let consumers = skin_consumers
                    .get(&skin_key)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);

                // A skin with no live consumers — its meshes were
                // removed but the skin slot lingers. No pop-in
                // possible, but no work to do either; the cadence
                // gate already lets it run if `period` allows, and
                // the skip below would also fire (no visible consumers,
                // no in-frustum consumers, grace counter expired
                // immediately since there's nothing to keep the
                // counter at 0). The default branch handles it
                // cleanly so we don't need a special case here.
                let any_visible_last_frame = consumers
                    .iter()
                    .any(|mk| !coverage.is_below_threshold(*mk, 1));

                let any_in_frustum = match frustum {
                    None => true, // conservative: assume in-frustum
                    Some(f) => consumers.iter().any(|mk| {
                        self.list
                            .get(*mk)
                            .and_then(|m| m.world_aabb.as_ref())
                            .map(|aabb| f.intersects_aabb(aabb))
                            .unwrap_or(true)
                    }),
                };

                // Grace counter: reset to 0 the moment ANY consumer
                // showed coverage last frame; otherwise increment
                // (saturating so it never wraps).
                let grace = if any_visible_last_frame {
                    0
                } else {
                    self.skin_zero_coverage_grace
                        .get(skin_key)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1)
                };
                self.skin_zero_coverage_grace.insert(skin_key, grace);

                // Skip only when (a) the BVH agrees the skin is
                // off-screen AND (b) coverage has been zero for long
                // enough that a brief self-occlusion is unlikely to
                // be the cause AND (c) no consumer showed coverage
                // last frame.
                if !any_visible_last_frame && !any_in_frustum && grace > SKIN_COVERAGE_GRACE_FRAMES
                {
                    skip_skins.insert(skin_key);
                }
            }
            self.skin_keys_scratch = skin_keys;
        }

        // This does update the GPU as dirty, bit skins manage their own GPU dirty state
        self.skins
            .update_transforms(dirty_transforms, transforms, |skin_key| {
                !skip_skins.contains(&skin_key)
            });
        self.skip_skins_scratch = skip_skins;

        // A SKINNED mesh's drawable ignores its own node transform — the joints
        // place it — so the AABB computed above (local box × an identity
        // transform) describes the BIND pose, not where the mesh actually is.
        // Any rig whose bones carry it away from its bind pose is then culled
        // against the wrong box: it vanishes when the camera looks at the
        // geometry and appears when it looks at empty space where the bind pose
        // used to be.
        for mesh_key in self.skinned_mesh_keys() {
            if let Some(world_aabb) = self.skinned_world_aabb(mesh_key) {
                if let Some(mesh) = self.list.get_mut(mesh_key) {
                    mesh.world_aabb = Some(world_aabb);
                    touched.push(mesh_key);
                }
            }
        }

        touched
    }

    /// The local-space bounds culling works from: the mesh's own override, else
    /// its geometry's (the registered source's before the commit).
    fn local_aabb(&self, mesh_key: MeshKey) -> Option<Aabb> {
        let mesh = self.list.get(mesh_key)?;
        mesh.local_bounds
            .clone()
            .or_else(|| match self.resource(mesh_key) {
                Ok(resource) => resource.aabb.clone(),
                Err(_) => {
                    let geometry = self.mesh_to_geometry.get(mesh_key)?;
                    self.geometry_source(*geometry)?.aabb.clone()
                }
            })
    }

    /// World bounds of a mesh placed by its node transform, over all of its
    /// instances.
    fn rigid_world_aabb(
        &self,
        mesh_key: MeshKey,
        world_mat: &glam::Mat4,
        instances: &Instances,
    ) -> Option<Aabb> {
        let aabb = self.local_aabb(mesh_key)?;
        let mesh = self.list.get(mesh_key)?;
        if !mesh.instanced {
            return Some(aabb.transformed(world_mat));
        }
        let mut transforms = instances
            .transform_list(mesh.transform_key)?
            .iter()
            .map(|transform| aabb.transformed(&(*world_mat * transform.to_matrix())));
        let mut combined = transforms.next()?;
        for transformed in transforms {
            combined.extend(&transformed);
        }
        Some(combined)
    }

    /// World bounds of a skinned mesh, which its joints place. `None` for any
    /// other mesh.
    ///
    /// The skin matrices are exactly `joint_world × inverse_bind`, so the
    /// union of the local box under each of them contains every deformed
    /// vertex: a vertex is a convex combination of those transformed points,
    /// and a convex combination lies inside the union's AABB.
    fn skinned_world_aabb(&self, mesh_key: MeshKey) -> Option<Aabb> {
        let skin_key = self.mesh_skin_key(mesh_key)??;
        let aabb = self.local_aabb(mesh_key)?;
        let matrices = self.skins.read_joint_matrices(skin_key).ok()?;
        let mut transforms = matrices.iter().map(|m| aabb.transformed(m));
        let mut combined = transforms.next()?;
        for transformed in transforms {
            combined.extend(&transformed);
        }
        Some(combined)
    }

    /// Replaces the mesh's local bounds and brings its world bounds up to date.
    pub(crate) fn set_local_bounds(
        &mut self,
        mesh_key: MeshKey,
        bounds: Option<Aabb>,
        transforms: &Transforms,
        instances: &Instances,
    ) -> Result<()> {
        let mesh = self
            .list
            .get_mut(mesh_key)
            .ok_or(AwsmMeshError::MeshNotFound(mesh_key))?;
        mesh.local_bounds = bounds;
        let transform_key = mesh.transform_key;
        let mut world_aabb = self.skinned_world_aabb(mesh_key).or_else(|| {
            let world_mat = transforms.get_world(transform_key).ok()?;
            self.rigid_world_aabb(mesh_key, world_mat, instances)
        });
        // A mesh without world bounds is drawn unculled, which one without a
        // GPU resource must not be: until the commit it keeps some box.
        if world_aabb.is_none() && self.resource_key(mesh_key).is_err() {
            world_aabb = self.local_aabb(mesh_key);
        }
        self.list[mesh_key].world_aabb = world_aabb;
        Ok(())
    }

    /// Every mesh currently bound to a skin.
    fn skinned_mesh_keys(&self) -> Vec<MeshKey> {
        self.list
            .iter()
            .filter(|(key, _)| matches!(self.mesh_skin_key(*key), Some(Some(_))))
            .map(|(key, _)| key)
            .collect()
    }

    /// Return the `touched` list handed out by [`Self::update_world`] so
    /// its capacity is reused next frame. Dropping it instead is harmless —
    /// the next call just re-allocates.
    pub fn recycle_touched(&mut self, mut touched: Vec<MeshKey>) {
        touched.clear();
        self.touched_spare = touched;
    }

    fn update_mesh_transform(
        &mut self,
        mesh_key: MeshKey,
        old_transform_key: TransformKey,
        new_transform_key: TransformKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<()> {
        let local_aabb = self.local_aabb(mesh_key);

        // Same reason as `duplicate_with_transform`: pre-transform into
        // world space rather than leave the AABB local — the new
        // transform key may not be dirty when the next `update_world`
        // runs.
        let world_aabb = match (
            local_aabb.as_ref(),
            transforms.get_world(new_transform_key).ok(),
        ) {
            (Some(aabb), Some(world_mat)) => Some(aabb.transformed(world_mat)),
            (Some(aabb), None) => Some(aabb.clone()),
            (None, _) => None,
        };

        if let Some(mesh) = self.list.get_mut(mesh_key) {
            mesh.transform_key = new_transform_key;
            mesh.world_aabb = world_aabb;
        }

        if let Some(meshes) = self.transform_to_meshes.get_mut(old_transform_key) {
            meshes.retain(|&key| key != mesh_key);
        }
        if let Some(meshes) = self.transform_to_meshes.get(old_transform_key) {
            if meshes.is_empty() {
                self.transform_to_meshes.remove(old_transform_key);
            }
        }

        if let Some(meshes) = self.transform_to_meshes.get_mut(new_transform_key) {
            meshes.push(mesh_key);
        } else {
            self.transform_to_meshes
                .insert(new_transform_key, vec![mesh_key]);
        }

        self.refresh_meta_for_mesh(mesh_key, materials, transforms)?;

        Ok(())
    }

    /// Public wrapper around `refresh_meta_for_mesh` for the `set_mesh_material`
    /// path on `AwsmRenderer`.
    pub fn refresh_meta_for_mesh_public(
        &mut self,
        mesh_key: MeshKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<()> {
        self.refresh_meta_for_mesh(mesh_key, materials, transforms)
    }

    fn refresh_meta_for_mesh(
        &mut self,
        mesh_key: MeshKey,
        materials: &Materials,
        transforms: &Transforms,
    ) -> Result<()> {
        let mesh = self
            .list
            .get(mesh_key)
            .ok_or(AwsmMeshError::MeshNotFound(mesh_key))?;

        let (
            buffer_info_key,
            visibility_geometry_data_offset,
            custom_attribute_index_offset,
            custom_attribute_data_offset,
            geometry_morph_key,
            material_morph_key,
            skin_key,
        ) = {
            let resource = self.resource(mesh_key)?;
            (
                resource.buffer_info_key,
                resource.visibility_geometry_data_offset,
                resource.custom_attribute_index_offset,
                resource.custom_attribute_data_offset,
                resource.geometry_morph_key,
                resource.material_morph_key,
                resource.skin_key,
            )
        };

        let buffer_info = self.buffer_infos.get(buffer_info_key)?;

        self.meta.insert(
            mesh_key,
            mesh,
            buffer_info,
            visibility_geometry_data_offset,
            custom_attribute_index_offset,
            custom_attribute_data_offset,
            // Same per-instance precedence as `wire_instance`.
            mesh.instance_geometry_morph_key.or(geometry_morph_key),
            material_morph_key,
            mesh.instance_skin_key.or(skin_key),
            materials,
            transforms,
            &self.morphs,
            &self.skins,
        )?;

        Ok(())
    }

    /// Returns mesh keys associated with a transform key.
    pub fn keys_by_transform_key(&self, transform_key: TransformKey) -> Option<&Vec<MeshKey>> {
        self.transform_to_meshes.get(transform_key)
    }

    /// Whether this mesh is skinned (its shared resource carries a `SkinKey`).
    /// Skinned meshes can't be naively duplicated/hidden by editor tooling:
    /// the per-frame joint-matrix update is driven through the live mesh, so a
    /// duplicate (or a hidden original) loses its skinning. Callers use this to
    /// leave skinned meshes rendering in place.
    pub fn mesh_is_skinned(&self, mesh_key: MeshKey) -> bool {
        self.mesh_skin_key(mesh_key)
            .map(|sk| sk.is_some())
            .unwrap_or(false)
    }

    /// The number of triangles in this mesh's geometry, if known. Editor tooling
    /// uses this to report a selection's real triangle count.
    pub fn mesh_triangle_count(&self, mesh_key: MeshKey) -> Option<usize> {
        let resource_key = self.resource_key(mesh_key).ok()?;
        let resource = self.resources.get(resource_key)?;
        let buffer_info = self.buffer_infos.get(resource.buffer_info_key).ok()?;
        Some(buffer_info.triangles.count)
    }

    /// Iterates over all mesh keys.
    pub fn keys(&self) -> impl Iterator<Item = MeshKey> + '_ {
        self.list.keys()
    }

    /// Returns the resource key for a mesh.
    /// The mesh is wired to its GPU geometry resource (and has mesh meta). A
    /// mesh bound during a load is not until the commit's `resolve_geometry`.
    pub fn is_wired(&self, mesh_key: MeshKey) -> bool {
        self.mesh_to_resource.contains_key(mesh_key)
    }

    pub fn resource_key(&self, mesh_key: MeshKey) -> Result<MeshResourceKey> {
        self.mesh_to_resource
            .get(mesh_key)
            .copied()
            .ok_or(AwsmMeshError::MeshNotFound(mesh_key))
    }

    /// Returns the buffer info key for a mesh.
    pub fn buffer_info_key(&self, mesh_key: MeshKey) -> Result<MeshBufferInfoKey> {
        Ok(self.resource(mesh_key)?.buffer_info_key)
    }

    /// Returns the buffer info for a mesh.
    pub fn buffer_info(&self, mesh_key: MeshKey) -> Result<&buffer_info::MeshBufferInfo> {
        let buffer_info_key = self.buffer_info_key(mesh_key)?;
        self.buffer_infos.get(buffer_info_key)
    }

    /// Returns the mesh resource referenced by a mesh key.
    pub fn resource(&self, mesh_key: MeshKey) -> Result<&MeshResource> {
        let resource_key = self.resource_key(mesh_key)?;
        self.resources
            .get(resource_key)
            .ok_or(AwsmMeshError::ResourceNotFound(resource_key))
    }

    /// Convenience accessor for the EFFECTIVE `SkinKey` of a mesh — the
    /// per-instance override (a skinned prefab clone sharing its source's
    /// resource) when set, otherwise the shared resource's skin. Returns
    /// `None` if the mesh has no resource. Used by the spatial-index
    /// auto-flagger to route skinned meshes through the dynamic sidecar.
    pub fn mesh_skin_key(&self, mesh_key: MeshKey) -> Option<Option<SkinKey>> {
        let mesh = self.list.get(mesh_key)?;
        self.resource(mesh_key)
            .ok()
            .map(|r| mesh.instance_skin_key.or(r.skin_key))
    }

    /// Joint `TransformKey`s of a mesh's skin (skin-array order), or `None` if
    /// the mesh isn't skinned. Prefab instancing clones these into a fresh
    /// per-instance skeleton so each instance deforms independently.
    pub fn mesh_skin_joint_transforms(&self, mesh_key: MeshKey) -> Option<Vec<TransformKey>> {
        let skin_key = self.mesh_skin_key(mesh_key).flatten()?;
        self.skins.read_joint_transforms(skin_key).ok()
    }

    /// Registers a fresh per-instance skin: same inverse-bind matrices and
    /// set-count as `template_skin_key`, SHARING its per-vertex joint/weight
    /// stream (geometry-shaped, identical across clones — see
    /// [`Skins::insert_instance`]), but bound to `instance_joints` (a cloned
    /// skeleton). The only per-instance GPU data is the joint-matrix palette.
    /// Returns the new key for [`Self::duplicate_skinned_with_new_skin`] to
    /// bind onto the instance mesh.
    pub fn clone_skin_for_joints(
        &mut self,
        template_skin_key: SkinKey,
        instance_joints: Vec<TransformKey>,
    ) -> Result<SkinKey> {
        Ok(self
            .skins
            .insert_instance(template_skin_key, instance_joints)?)
    }

    /// Convenience accessor for the EFFECTIVE `GeometryMorphKey` of a mesh —
    /// the per-instance override (a morphed prefab clone sharing its source's
    /// resource but owning its weights) when set, otherwise the shared
    /// resource's key. Returns `None` if the mesh has no resource or no
    /// geometry morph targets. Used by the editor's animation bridge to
    /// resolve a morph-weight animation track (which names a node) to the
    /// renderer morph-weight set it drives.
    pub fn geometry_morph_key_for_mesh(&self, mesh_key: MeshKey) -> Option<GeometryMorphKey> {
        let mesh = self.list.get(mesh_key)?;
        self.resource(mesh_key)
            .ok()
            .and_then(|r| mesh.instance_geometry_morph_key.or(r.geometry_morph_key))
    }

    /// Material-morph counterpart of [`Self::geometry_morph_key_for_mesh`] —
    /// `None` if the mesh has no resource or no material (UV/color) morph
    /// targets. Used by the editor's live `SetMorphWeight` path so a weight
    /// poke drives BOTH morph buffers, exactly like a morph animation track.
    pub fn material_morph_key_for_mesh(&self, mesh_key: MeshKey) -> Option<MaterialMorphKey> {
        self.resource(mesh_key)
            .ok()
            .and_then(|r| r.material_morph_key)
    }

    /// Smallest `skin_update_period` across every mesh that references
    /// `skin_key`. Used by the per-frame skinning-LOD gate: a skin is
    /// updated this frame if ANY of its consumer meshes wants the
    /// update, which is the conservative choice for shared skeletons.
    /// Returns `1` if no meshes reference the skin (forces an update
    /// if anything dirties the joints).
    pub fn skin_smallest_period(&self, skin_key: SkinKey) -> u8 {
        let mut min_period: u8 = u8::MAX;
        for (mesh_key, mesh) in self.iter() {
            let same_skin = self
                .resource(mesh_key)
                .ok()
                .and_then(|r| mesh.instance_skin_key.or(r.skin_key))
                .map(|k| k == skin_key)
                .unwrap_or(false);
            if !same_skin {
                continue;
            }
            min_period = min_period.min(mesh.skin_update_period.max(1));
        }
        if min_period == u8::MAX {
            1
        } else {
            min_period
        }
    }

    /// Coverage gate for skinning skip. Returns true if
    /// EVERY mesh that references `skin_key` had zero pixels last frame.
    /// One non-zero consumer is enough to keep the skin updating.
    pub fn skin_all_consumers_zero_coverage(
        &self,
        skin_key: SkinKey,
        coverage: &crate::coverage::MeshCoverage,
    ) -> bool {
        let mut had_any_consumer = false;
        for (mesh_key, mesh) in self.iter() {
            let same_skin = self
                .resource(mesh_key)
                .ok()
                .and_then(|r| mesh.instance_skin_key.or(r.skin_key))
                .map(|k| k == skin_key)
                .unwrap_or(false);
            if !same_skin {
                continue;
            }
            had_any_consumer = true;
            if coverage.is_visible_last_frame(mesh_key) {
                return false;
            }
        }
        // If no consumers exist, the skin isn't actually rendered —
        // skipping it is fine.
        had_any_consumer
    }

    /// Whether the skin should run its per-joint matrix refresh on this
    /// frame, given the renderer-wide `frame_index`. A skin updates if
    /// `frame_index % min_period == 0`. Always updates on the first
    /// frame after a load (frame_index == 0) so the initial pose lands.
    pub fn skin_should_update_this_frame(&self, skin_key: SkinKey, frame_index: u64) -> bool {
        let period = self.skin_smallest_period(skin_key).max(1) as u64;
        if period == 1 || frame_index == 0 {
            return true;
        }
        frame_index % period == 0
    }

    /// Returns the merged geometry pool GPU buffer. All three per-mesh
    /// sections — visibility, attribute indices, attribute data —
    /// live in this one buffer; per-mesh sub-offsets in `MeshResource`
    /// (visibility/custom_attribute_index/custom_attribute_data_offset)
    /// say where each section starts.
    pub fn mesh_geometry_pool_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.mesh_geometry_pool_gpu_buffer
    }

    /// Returns the merged geometry pool GPU buffer used by the opaque
    /// compute pass for visibility-data reads. Same handle as
    /// [`Self::mesh_geometry_pool_gpu_buffer`] — `visibility_data` in
    /// WGSL is now a view over the pool.
    pub fn visibility_geometry_data_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.mesh_geometry_pool_gpu_buffer
    }
    /// Returns the offset into the merged geometry pool where this mesh's
    /// visibility-data section starts.
    pub fn visibility_geometry_data_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        let resource_key = self.resource_key(key)?;
        self.resources
            .get(resource_key)
            .and_then(|r| r.visibility_geometry_data_offset)
            .ok_or(AwsmMeshError::VisibilityGeometryBufferNotFound(key))
    }

    /// Overwrite `bytes` at `offset_in_section` within this mesh's
    /// visibility-data section, THROUGH the geometry pool's CPU mirror
    /// (+ a precise dirty range uploaded by the next `write_gpu`).
    ///
    /// This is the Gap-B cluster-paging slot streamer's write path. It MUST go
    /// through the mirror: the pool re-uploads `raw_slice()` wholesale on any
    /// RESIZE (any later mesh insert can trigger one), so bytes written
    /// straight to the GPU buffer are silently reverted to the mirror's stale
    /// content — which is exactly how streamed cluster slots snapped back to
    /// their empty spare state and tore the mesh (the nanite-paging holes bug).
    pub fn write_visibility_geometry_bytes(
        &mut self,
        key: MeshKey,
        offset_in_section: usize,
        bytes: &[u8],
    ) -> Result<()> {
        let resource_key = self.resource_key(key)?;
        let section_abs = self
            .resources
            .get(resource_key)
            .and_then(|r| r.visibility_geometry_data_offset)
            .ok_or(AwsmMeshError::VisibilityGeometryBufferNotFound(key))?;
        let entry_abs = self
            .mesh_geometry_pool_buffers
            .offset(resource_key)
            .ok_or(AwsmMeshError::VisibilityGeometryBufferNotFound(key))?;
        // The vis section leads the combined [vis || attr_index || attr_data]
        // entry, but derive its in-entry delta rather than assuming 0.
        let delta = section_abs
            .checked_sub(entry_abs)
            .ok_or(AwsmMeshError::VisibilityGeometryBufferNotFound(key))?;
        self.mesh_geometry_pool_buffers
            .update_subrange(resource_key, delta + offset_in_section, bytes)
            .map_err(|e| {
                AwsmMeshError::BufferCapacityOverflow(format!("visibility geometry subrange: {e}"))
            })?;
        self.mesh_geometry_pool_dirty = true;
        Ok(())
    }

    /// Returns the GPU buffer for visibility geometry indices.
    pub fn visibility_geometry_index_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.visibility_geometry_index_gpu_buffer
    }
    /// Returns the offset into visibility geometry indices for a mesh.
    pub fn visibility_geometry_index_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        let resource_key = self.resource_key(key)?;
        self.visibility_geometry_index_buffers
            .offset(resource_key)
            .ok_or(AwsmMeshError::VisibilityGeometryBufferNotFound(key))
    }

    /// Returns the merged geometry pool — custom attribute data is a
    /// section inside it.
    pub fn custom_attribute_data_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.mesh_geometry_pool_gpu_buffer
    }
    /// Returns the offset into the pool where this mesh's custom-attribute
    /// data section starts.
    pub fn custom_attribute_data_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        let resource_key = self.resource_key(key)?;
        self.resources
            .get(resource_key)
            .map(|r| r.custom_attribute_data_offset)
            .ok_or(AwsmMeshError::CustomAttributeBufferNotFound(key))
    }

    /// Returns the GPU buffer for transparency geometry vertex data.
    pub fn transparency_geometry_data_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.transparency_geometry_data_gpu_buffer
    }
    /// Returns the offset into transparency geometry data for a mesh.
    pub fn transparency_geometry_data_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        let resource_key = self.resource_key(key)?;
        self.transparency_geometry_data_buffers
            .offset(resource_key)
            .ok_or(AwsmMeshError::TransparencyGeometryBufferNotFound(key))
    }
    /// Returns the merged geometry pool used as the transparent draw's
    /// index buffer.
    pub fn transparency_geometry_index_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.mesh_geometry_pool_gpu_buffer
    }
    /// Returns the offset into the pool where this mesh's attribute-index
    /// section starts — reused as the transparent path's index-buffer
    /// offset.
    pub fn transparency_geometry_index_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        let resource_key = self.resource_key(key)?;
        self.resources
            .get(resource_key)
            .map(|r| r.custom_attribute_index_offset)
            .ok_or(AwsmMeshError::CustomAttributeBufferNotFound(key))
    }

    /// Returns the merged geometry pool — custom attribute indices are a
    /// section inside it.
    pub fn custom_attribute_index_gpu_buffer(&self) -> &web_sys::GpuBuffer {
        &self.mesh_geometry_pool_gpu_buffer
    }
    /// Returns the offset into the pool where this mesh's custom-attribute
    /// index section starts.
    pub fn custom_attribute_index_buffer_offset(&self, key: MeshKey) -> Result<usize> {
        let resource_key = self.resource_key(key)?;
        self.resources
            .get(resource_key)
            .map(|r| r.custom_attribute_index_offset)
            .ok_or(AwsmMeshError::CustomAttributeBufferNotFound(key))
    }

    /// Total number of `Mesh` entries (including hidden / non-renderable).
    /// Used as an upper bound when sizing per-mesh GPU buffers before the
    /// per-frame renderables list is collected.
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Number of SHARED geometry resources (deduped uploads). The prefab
    /// geometry-sharing census metric (axis 4): duplicating a mesh — skinned
    /// or static — grows [`Self::len`] (one instance record each) but NOT
    /// this count, since clones refcount the source's resource.
    pub fn resource_count(&self) -> usize {
        self.resources.len()
    }

    /// Total bytes of live allocations in the merged geometry pool
    /// ([vis || attr_index || attr_data] per resource). Companion census
    /// metric to [`Self::resource_count`] — flat across prefab duplicates.
    pub fn geometry_pool_used_bytes(&self) -> usize {
        self.mesh_geometry_pool_buffers.used_size()
    }

    /// True when there are no `Mesh` entries.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Iterates over meshes and their keys.
    pub fn iter(&self) -> impl Iterator<Item = (MeshKey, &Mesh)> {
        self.list.iter()
    }

    /// Total triangles across all **visible** (`!hidden`) meshes — the geometry
    /// the frame submits, counting each mesh once. Discrete LOD reduces this by
    /// swapping an instance to a coarser level (fewer indices); it's the
    /// deterministic before/after metric for the LOD perf win (independent of
    /// GPU timers / vsync). Each mesh is counted once, so it reflects per-mesh
    /// LOD, not instance multiplicity.
    pub fn visible_triangle_count(&self) -> u64 {
        self.list
            .iter()
            .filter(|(_, m)| !m.hidden)
            .filter_map(|(k, _)| self.buffer_info(k).ok())
            .map(|info| (info.triangles.vertex_attribute_indices.count / 3) as u64)
            .sum()
    }

    /// Walk every mesh key and apply `gate_fn(mesh_key) -> u32` to
    /// `MeshMeta::set_shadow_receiver_gate`. Exists so the caller
    /// doesn't have to materialise a `Vec<MeshKey>` per frame just to
    /// step around the `&self.list` vs `&mut self.meta` split borrow
    /// — both fields are disjoint sub-borrows of `self`, so we do the
    /// split here and walk `self.list.keys()` in place. The cached
    /// last-frame-gate inside `MeshMeta::set_shadow_receiver_gate`
    /// keeps the per-call cost effectively `Cell::get + compare` on
    /// unchanged meshes; per-frame allocation drops to zero.
    pub fn update_shadow_receiver_gates<F: FnMut(MeshKey) -> u32>(&mut self, mut gate_fn: F) {
        for mesh_key in self.list.keys() {
            let gate = gate_fn(mesh_key);
            self.meta.set_shadow_receiver_gate(mesh_key, gate);
        }
    }

    /// Returns a mesh by key.
    pub fn get(&self, mesh_key: MeshKey) -> Result<&Mesh> {
        self.list
            .get(mesh_key)
            .ok_or(AwsmMeshError::MeshNotFound(mesh_key))
    }

    /// Returns a mutable mesh by key.
    pub(crate) fn get_mut(&mut self, mesh_key: MeshKey) -> Result<&mut Mesh> {
        self.list
            .get_mut(mesh_key)
            .ok_or(AwsmMeshError::MeshNotFound(mesh_key))
    }

    /// Removes all meshes that share the given transform key.
    pub(crate) fn remove_by_transform_key(
        &mut self,
        transform_key: TransformKey,
    ) -> Option<Vec<Mesh>> {
        if let Some(mesh_keys) = self.transform_to_meshes.get(transform_key).cloned() {
            let mut removed_meshes = Vec::with_capacity(mesh_keys.capacity());
            for mesh_key in mesh_keys.iter() {
                if let Some(mesh) = self.remove(*mesh_key) {
                    removed_meshes.push(mesh);
                }
            }
            Some(removed_meshes)
        } else {
            None
        }
    }
    /// Removes a mesh by key and returns it if found.
    pub(crate) fn remove(&mut self, mesh_key: MeshKey) -> Option<Mesh> {
        if let Some(mesh) = self.list.remove(mesh_key) {
            self.meta.remove(mesh_key);
            // Drop the cheap-material LOD cache entry so a recycled
            // MeshKey can't inherit a stale "effective_material was X"
            // hit (which would suppress the first frame's patch).
            self.last_effective_material.remove(mesh_key);

            // Per-instance keys are OWNED by this mesh (a skinned/morphed
            // prefab clone sharing the resource) — free them regardless of
            // the shared resource's refcount.
            if let Some(skin_key) = mesh.instance_skin_key {
                self.skins.remove(skin_key, None);
                self.skin_zero_coverage_grace.remove(skin_key);
            }
            if let Some(morph_key) = mesh.instance_geometry_morph_key {
                self.morphs.geometry.remove(morph_key);
            }

            if let Some(meshes) = self.transform_to_meshes.get_mut(mesh.transform_key) {
                meshes.retain(|&key| key != mesh_key)
            }

            if let Some(resource_key) = self.mesh_to_resource.remove(mesh_key) {
                let should_remove_resource = match self.resources.get_mut(resource_key) {
                    Some(resource) => {
                        if resource.refcount > 1 {
                            resource.refcount -= 1;
                            false
                        } else {
                            true
                        }
                    }
                    None => false,
                };

                if should_remove_resource {
                    if let Some(resource) = self.resources.remove(resource_key) {
                        self.mesh_geometry_pool_buffers.remove(resource_key);
                        self.visibility_geometry_index_buffers.remove(resource_key);
                        self.transparency_geometry_data_buffers.remove(resource_key);
                        self.bvh.remove(resource_key);
                        self.bvh_tlas_revision += 1;

                        self.mesh_geometry_pool_dirty = true;
                        self.visibility_geometry_index_dirty = true;
                        self.transparency_geometry_data_dirty = true;

                        if self.buffer_infos.remove(resource.buffer_info_key).is_some() {
                            self.mesh_geometry_pool_dirty = true;
                            self.visibility_geometry_index_dirty = true;
                            self.transparency_geometry_data_dirty = true;
                        }

                        if let Some(morph_key) = resource.geometry_morph_key {
                            self.morphs.geometry.remove(morph_key);
                        }

                        if let Some(morph_key) = resource.material_morph_key {
                            self.morphs.material.remove(morph_key);
                        }

                        if let Some(skin_key) = resource.skin_key {
                            self.skins.remove(skin_key, None);
                            // Drop the grace-period cache entry so a
                            // recycled SkinKey can't inherit a stale
                            // "out-of-frustum for N frames" counter.
                            self.skin_zero_coverage_grace.remove(skin_key);
                        }
                    }
                }
            }

            Some(mesh)
        } else {
            None
        }
    }

    /// Writes dirty mesh buffers to the GPU and updates bind groups.
    /// Assemble the software-BVH TLAS instance bytes for this frame into
    /// `out` (cleared first; capacity reused frame to frame — no per-frame
    /// heap allocation once warm). One instance per mesh whose shared
    /// resource carries a BLAS (static, under the caps) and whose world
    /// AABB is known. Returns the instance count. Linear array — the GPU
    /// pass scans it (fine to a few hundred instances; see bvh.rs).
    pub fn build_bvh_tlas(
        &self,
        transforms: &crate::transforms::Transforms,
        materials: &crate::materials::Materials,
        out: &mut Vec<u8>,
    ) -> u32 {
        out.clear();
        let mut count: u32 = 0;
        for (mesh_key, mesh) in self.list.iter() {
            // Hidden meshes must not reflect: the primary render and the
            // shadow pass both skip them, and discrete LOD keeps every
            // non-selected level loaded-but-hidden — without this filter a
            // mirror shows ALL LOD levels at once (and editor-hidden
            // objects). HUD overlays aren't world geometry either.
            if mesh.hidden || mesh.hud {
                continue;
            }
            let Some(&resource_key) = self.mesh_to_resource.get(mesh_key) else {
                continue;
            };
            let Some((node_base, tri_base)) = self.bvh.bases(resource_key) else {
                continue;
            };
            let Some(world_aabb) = &mesh.world_aabb else {
                continue;
            };
            let Ok(world) = transforms.get_world(mesh.transform_key) else {
                continue;
            };
            let inv = world.inverse();
            // Constrained hit shading: premultiplied emissive only (plus the
            // shared probe/env term added in the shader). Texture-emissive
            // surfaces are approximated by their factor — documented MVP.
            let emissive = match materials.get(mesh.material_key) {
                Ok(crate::materials::Material::Pbr(pbr)) => {
                    let strength = pbr
                        .emissive_strength
                        .as_ref()
                        .map(|s| s.strength)
                        .unwrap_or(1.0);
                    [
                        pbr.emissive_factor[0] * strength,
                        pbr.emissive_factor[1] * strength,
                        pbr.emissive_factor[2] * strength,
                    ]
                }
                Ok(crate::materials::Material::Toon(t)) => t.emissive_factor,
                _ => [0.0, 0.0, 0.0],
            };
            crate::bvh::push_instance(
                out,
                &inv,
                world_aabb.min.to_array(),
                world_aabb.max.to_array(),
                node_base,
                tri_base,
                emissive,
            );
            count += 1;
        }
        count
    }

    pub fn write_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        let any_dirty = self.mesh_geometry_pool_dirty
            || self.visibility_geometry_index_dirty
            || self.transparency_geometry_data_dirty;

        if any_dirty {
            let _maybe_span_guard = if logging.cpu.sub_frame() {
                Some(tracing::span!(tracing::Level::INFO, "Mesh GPU write").entered())
            } else {
                None
            };

            if self.mesh_geometry_pool_dirty {
                let mut resized = false;
                if let Some(new_size) = self.mesh_geometry_pool_buffers.take_gpu_needs_resize() {
                    let new = gpu.create_buffer(
                        &BufferDescriptor::new(
                            Some("MeshGeometryPool"),
                            new_size,
                            BufferUsage::new()
                                .with_copy_dst()
                                .with_vertex()
                                .with_storage()
                                .with_index(),
                        )
                        .into(),
                    )?;
                    gpu.replace_buffer(&mut self.mesh_geometry_pool_gpu_buffer, new);
                    bind_groups.mark_create(BindGroupCreate::MeshGeometryPoolResize);
                    resized = true;
                }
                if resized {
                    self.mesh_geometry_pool_buffers.clear_dirty_ranges();
                    gpu.write_buffer(
                        &self.mesh_geometry_pool_gpu_buffer,
                        None,
                        self.mesh_geometry_pool_buffers.raw_slice(),
                        None,
                        None,
                    )?;
                    self.mesh_geometry_pool_first_upload = false;
                } else if self.mesh_geometry_pool_first_upload {
                    self.mesh_geometry_pool_first_upload = !write_directly(
                        gpu,
                        &self.mesh_geometry_pool_gpu_buffer,
                        &mut self.mesh_geometry_pool_buffers,
                    )?;
                } else {
                    let ranges = self.mesh_geometry_pool_buffers.take_dirty_ranges();
                    self.mesh_geometry_pool_uploader.write_dirty_ranges(
                        gpu,
                        &self.mesh_geometry_pool_gpu_buffer,
                        self.mesh_geometry_pool_buffers.raw_slice().len(),
                        self.mesh_geometry_pool_buffers.raw_slice(),
                        &ranges,
                    )?;
                    self.mesh_geometry_pool_buffers.recycle_dirty_ranges(ranges);
                }
            }

            if self.visibility_geometry_index_dirty {
                let mut resized = false;
                if let Some(new_size) = self
                    .visibility_geometry_index_buffers
                    .take_gpu_needs_resize()
                {
                    let new = gpu.create_buffer(
                        &BufferDescriptor::new(
                            Some("MeshVisibilityIndex"),
                            new_size,
                            BufferUsage::new().with_copy_dst().with_index(),
                        )
                        .into(),
                    )?;
                    gpu.replace_buffer(&mut self.visibility_geometry_index_gpu_buffer, new);
                    resized = true;
                }
                if resized {
                    self.visibility_geometry_index_buffers.clear_dirty_ranges();
                    gpu.write_buffer(
                        &self.visibility_geometry_index_gpu_buffer,
                        None,
                        self.visibility_geometry_index_buffers.raw_slice(),
                        None,
                        None,
                    )?;
                    self.visibility_geometry_index_first_upload = false;
                } else if self.visibility_geometry_index_first_upload {
                    self.visibility_geometry_index_first_upload = !write_directly(
                        gpu,
                        &self.visibility_geometry_index_gpu_buffer,
                        &mut self.visibility_geometry_index_buffers,
                    )?;
                } else {
                    let ranges = self.visibility_geometry_index_buffers.take_dirty_ranges();
                    self.visibility_geometry_index_uploader.write_dirty_ranges(
                        gpu,
                        &self.visibility_geometry_index_gpu_buffer,
                        self.visibility_geometry_index_buffers.raw_slice().len(),
                        self.visibility_geometry_index_buffers.raw_slice(),
                        &ranges,
                    )?;
                    self.visibility_geometry_index_buffers
                        .recycle_dirty_ranges(ranges);
                }
            }

            if self.transparency_geometry_data_dirty {
                let mut resized = false;
                if let Some(new_size) = self
                    .transparency_geometry_data_buffers
                    .take_gpu_needs_resize()
                {
                    let new = gpu.create_buffer(
                        &BufferDescriptor::new(
                            Some("MeshTransparencyGeometryData"),
                            new_size,
                            BufferUsage::new()
                                .with_copy_dst()
                                .with_vertex()
                                .with_storage(),
                        )
                        .into(),
                    )?;
                    gpu.replace_buffer(&mut self.transparency_geometry_data_gpu_buffer, new);
                    resized = true;
                }
                if resized {
                    self.transparency_geometry_data_buffers.clear_dirty_ranges();
                    gpu.write_buffer(
                        &self.transparency_geometry_data_gpu_buffer,
                        None,
                        self.transparency_geometry_data_buffers.raw_slice(),
                        None,
                        None,
                    )?;
                    self.transparency_geometry_data_first_upload = false;
                } else if self.transparency_geometry_data_first_upload {
                    self.transparency_geometry_data_first_upload = !write_directly(
                        gpu,
                        &self.transparency_geometry_data_gpu_buffer,
                        &mut self.transparency_geometry_data_buffers,
                    )?;
                } else {
                    let ranges = self.transparency_geometry_data_buffers.take_dirty_ranges();
                    self.transparency_geometry_data_uploader
                        .write_dirty_ranges(
                            gpu,
                            &self.transparency_geometry_data_gpu_buffer,
                            self.transparency_geometry_data_buffers.raw_slice().len(),
                            self.transparency_geometry_data_buffers.raw_slice(),
                            &ranges,
                        )?;
                    self.transparency_geometry_data_buffers
                        .recycle_dirty_ranges(ranges);
                }
            }

            self.mesh_geometry_pool_dirty = false;
            self.visibility_geometry_index_dirty = false;
            self.transparency_geometry_data_dirty = false;
        }

        Ok(())
    }
}

impl Drop for Meshes {
    fn drop(&mut self) {
        self.mesh_geometry_pool_gpu_buffer.destroy();
        self.visibility_geometry_index_gpu_buffer.destroy();
        self.transparency_geometry_data_gpu_buffer.destroy();
    }
}

new_key_type! {
    /// Opaque key for mesh instances.
    pub struct MeshKey;
    /// Opaque key for shared mesh resources.
    pub struct MeshResourceKey;
}

#[cfg(test)]
mod direct_upload_tests {
    use super::direct_span;

    #[test]
    fn a_direct_upload_covers_every_change_and_is_aligned() {
        assert_eq!(direct_span(&[], 1024), None);
        assert_eq!(direct_span(&[(8, 0)], 1024), None);
        assert_eq!(direct_span(&[(513, 6), (258, 3)], 1024), Some((256, 520)));
        assert_eq!(direct_span(&[(0, 1024)], 1024), Some((0, 1024)));
    }
}
