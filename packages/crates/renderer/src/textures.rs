//! Texture management and GPU uploads.

use std::{collections::HashMap, sync::LazyLock};

use awsm_renderer_core::{
    buffers::{BufferDescriptor, BufferUsage},
    compare::CompareFunction,
    cubemap::{self, CubemapBytesLayout, CubemapFace},
    error::AwsmCoreError,
    image::ImageData,
    renderer::AwsmRendererWebGpu,
    sampler::{AddressMode, FilterMode, MipmapFilterMode, SamplerDescriptor},
    texture::{
        texture_pool::{TextureColorInfo, TexturePool, TexturePoolEntryInfo},
        TextureFormat,
    },
};
use indexmap::IndexSet;
use ordered_float::OrderedFloat;
use slotmap::{new_key_type, SecondaryMap, SlotMap};
use thiserror::Error;

use crate::{
    bind_groups::{BindGroupCreate, BindGroups},
    buffer::dynamic_uniform::DynamicUniformBuffer,
    error::AwsmError,
    render_passes::RenderPassInitContext,
    AwsmRenderer, AwsmRendererLogging,
};

static TEXTURE_TRANSFORM_BUFFER_USAGE: LazyLock<BufferUsage> =
    LazyLock::new(|| BufferUsage::new().with_storage().with_copy_dst());

/// Initial capacity for texture transform storage.
pub const TEXTURE_TRANSFORMS_INITIAL_CAPACITY: usize = 32; // 32 elements is a good starting point
/// Byte size for a single texture transform.
pub const TEXTURE_TRANSFORMS_BYTE_SIZE: usize = 32; // 32 bytes per texture transform (must match shader struct size)

/// A UV flow's offset at elapsed time `t`: `base + velocity * t` (recompute from
/// base, no drift). Shared by `advance_texture_flows` (real dt) and
/// `set_texture_flows_elapsed` (pinned absolute time, §7) so both agree.
fn flow_offset(base: [f32; 2], velocity: [f32; 2], t: f32) -> [f32; 2] {
    [base[0] + velocity[0] * t, base[1] + velocity[1] * t]
}

#[cfg(test)]
mod flow_tests {
    use super::flow_offset;

    fn close(a: [f32; 2], b: [f32; 2]) -> bool {
        (a[0] - b[0]).abs() < 1e-5 && (a[1] - b[1]).abs() < 1e-5
    }

    #[test]
    fn flow_offset_is_base_plus_velocity_times_time() {
        // Deterministic: same t → same offset; t scales linearly from base.
        assert!(close(flow_offset([0.1, 0.2], [0.3, 0.0], 0.0), [0.1, 0.2]));
        assert!(close(flow_offset([0.1, 0.2], [0.3, 0.0], 2.0), [0.7, 0.2]));
        assert!(close(
            flow_offset([0.0, 0.0], [0.3, -0.5], 2.0),
            [0.6, -1.0]
        ));
        // Idempotent at a fixed t (the §7 determinism property): bit-identical.
        assert_eq!(
            flow_offset([0.1, 0.2], [0.3, 0.0], 1.5),
            flow_offset([0.1, 0.2], [0.3, 0.0], 1.5),
        );
    }
}

impl AwsmRenderer {
    // this should ideally only be called after all the textures have been loaded
    /// Uploads texture pool data and refreshes dependent pipelines.
    ///
    /// On a cold PSO disk cache this is the biggest single phase of
    /// boot-time wall-clock by a wide margin: every render-pass that
    /// indexes into the texture pool (opaque + decal + transparent)
    /// has its shader text templated against the pool's
    /// `(arrays_len, samplers_len)`, so when the pool grows from 0
    /// to the real count, every existing PSO is invalidated and the
    /// driver has to compile every variant from scratch.
    ///
    /// Architecture: bind-group rebuilds run synchronously up front
    /// (no Dawn work), then a single `Shaders::ensure_keys` pools the
    /// opaque + decal + per-mesh-transparent shader cache keys, then
    /// a single `ComputePipelines::ensure_keys` pools opaque + decal
    /// pipeline cache keys, then a single
    /// `RenderPipelines::ensure_keys` pools the per-mesh transparent
    /// keys. Three awaits total instead of the previous six (per
    /// pass: one shader-batch + one pipeline-batch × three passes),
    /// each running its compiles in parallel through Dawn's pool.
    /// Read back a pooled texture as PNG bytes (GPU→CPU). Looks up the texture's
    /// array + layer + dimensions, copies that layer to a mappable buffer, and
    /// encodes a PNG (sRGB-corrected per the texture's upload colour space).
    /// Used by the editor's image-query seam to snapshot file/raster textures.
    #[cfg(feature = "texture-export")]
    pub async fn texture_png_bytes(
        &self,
        key: TextureKey,
    ) -> std::result::Result<Vec<u8>, AwsmError> {
        let (array_index, layer_index, srgb) = {
            let e = self.textures.get_entry(key)?;
            (e.array_index, e.layer_index, e.color.srgb_to_linear)
        };
        let (texture, width, height, format) = {
            let array = self
                .textures
                .pool
                .array_by_index(array_index)
                .ok_or(AwsmTextureError::TextureNotFound(key))?;
            let texture = array
                .gpu_texture
                .clone()
                .ok_or(AwsmTextureError::TextureNotFound(key))?;
            (texture, array.width, array.height, array.format)
        };
        let png = self
            .gpu
            .export_texture_as_png(
                &texture,
                width,
                height,
                layer_index as u32,
                format,
                None,
                false,
                Some(srgb),
            )
            .await?;
        Ok(png)
    }

    /// The texture pool's arrays next to the device budget for them — the
    /// answer to "how close is this scene to the texture-array limit?".
    /// Every distinct (width, height, format, compressed mip count) group is
    /// one array, and each array is one sampled-texture binding.
    pub fn texture_pool_summary(&self) -> TexturePoolSummary {
        use crate::render_passes::shared::material::bind_group::{
            pool_array_budget, pool_binding_slots, POOL_RESERVED_SAMPLED_TEXTURES,
        };
        let device_limit = self
            .gpu
            .device
            .limits()
            .max_sampled_textures_per_shader_stage();
        let budget = pool_array_budget(device_limit);
        let mut arrays = Vec::new();
        let len = self.textures.pool.arrays_len();
        for i in 0..len {
            if let Some(a) = self.textures.pool.array_by_index(i) {
                arrays.push(TexturePoolArraySummary {
                    width: a.width,
                    height: a.height,
                    format: format!("{:?}", a.format),
                    layers: a.images.len(),
                });
            }
        }
        TexturePoolSummary {
            arrays,
            array_budget: budget,
            bound_slots: pool_binding_slots(len, budget),
            reserved_fixed_bindings: POOL_RESERVED_SAMPLED_TEXTURES,
            device_max_sampled_textures_per_shader_stage: device_limit,
        }
    }

    pub(crate) async fn finalize_gpu_textures(&mut self) -> std::result::Result<(), AwsmError> {
        // Refuse a pool the device cannot bind BEFORE any GPU state is
        // rebuilt: failing here keeps the previous bind groups and pipelines
        // valid (the scene keeps rendering, minus the new textures) and gives
        // the caller one clear error, where failing later left a half-rebuilt
        // layout and a black frame.
        {
            use crate::render_passes::shared::material::bind_group::pool_array_budget;
            let device_limit = self
                .gpu
                .device
                .limits()
                .max_sampled_textures_per_shader_stage();
            let budget = pool_array_budget(device_limit);
            let total = self.textures.pool.arrays_len();
            if total > budget {
                return Err(
                    awsm_renderer_core::error::AwsmCoreError::TexturePoolTooManyArrays {
                        total_arrays: total as u32,
                        max_arrays: budget as u32,
                        device_limit,
                    }
                    .into(),
                );
            }
        }
        // Take the sampler-pool dirty bit *before* the pool write —
        // both bits feed the same rebuild gate below. Without this OR,
        // `ensure_sampler_in_pool` (cache-hit texture bound to a
        // not-yet-pooled sampler) would land in the set but the
        // texture-pool bind group + dependent pipeline layouts would
        // still reflect the old sampler count, so `sampler_index()`
        // would point past the end of the bound sampler array. The
        // editor's `MaterialDef` override + the particles_sync path
        // are the canonical callers.
        let sampler_pool_dirty = self.textures.take_sampler_pool_dirty();
        let pool_dirty = self
            .textures
            .write_gpu_texture_pool(&self.logging, &self.gpu)
            .await?;
        // A custom-material register/alpha-edit can need the masked variant
        // (re)built with no texture change (procedural cutout). Take the flag so
        // the rebuild below runs; with an unchanged pool the opaque/transparent
        // descriptors below are cache hits and only the new masked variant compiles.
        let force_masked = std::mem::take(&mut self.masked_dynamic_dirty);
        // A BUILTIN material can also start routing masked with no texture
        // change — the editor flipping a node's alpha mode to Mask. Nothing
        // sets a dirty flag on that path, so probe directly: any non-instanced
        // mesh whose material carries a cutoff but whose masked variant isn't
        // compiled at the live MSAA needs this rebuild (else it silently
        // renders solid via the plain-geometry fallback forever).
        let geometry_targets = crate::render_passes::geometry::pipeline::GeometryTargets::from_aa(
            &self.anti_aliasing,
            &self.render_textures.formats,
        );
        // The built-in families that have an alpha-tested material right now.
        // Only these get masked geometry / masked shadow variants below: the
        // masked pipelines are selected per mesh on `alpha_cutoff().is_some()`,
        // so a family with no such material never dispatches one. Compiling
        // all four families regardless was 12 geometry + 32 shadow pipelines
        // on every load — including the many scenes with no cutout at all.
        let masked_builtin_families: Vec<(
            awsm_renderer_materials::MaterialShaderId,
            crate::dynamic_materials::ShadingBase,
        )> = self.materials.masked_builtin().families().collect();
        let masked_builtin_missing = self.meshes.iter().any(|(_, mesh)| {
            !mesh.instanced
                && self.materials.alpha_cutoff(mesh.material_key).is_some()
                && !self
                    .render_passes
                    .geometry
                    .masked_pipelines
                    .has_variant(
                        geometry_targets,
                        self.materials.canonical_shader_id(mesh.material_key),
                    )
        })
        // …or a built-in family that has just gained its first alpha-tested
        // material (possibly only on instanced meshes, which the mesh probe
        // above skips but whose masked SHADOW variants are still needed).
        || masked_builtin_families.iter().any(|(family, _)| {
            !self
                .render_passes
                .geometry
                .masked_pipelines
                .has_variant(geometry_targets, *family)
        });
        // A registered custom-vertex material whose variant isn't compiled for
        // the live geometry targets (an AA-mode change: MSAA, or TAA's motion
        // vector variant) needs the same rebuild, else its meshes draw
        // un-displaced through the plain pipeline (and, under TAA, with the
        // plain pipeline's un-displaced motion vectors). Also fires with TAA
        // off: it fixes a 0.45 state (custom-vertex meshes drawn un-displaced
        // after an MSAA flip), a deliberate change recorded in the TAA plan.
        let seen_hud = self.meshes.has_seen_hud();
        let custom_vertex_missing = self.dynamic_materials.iter().any(|(id, _)| {
            let Some(passes) = self.dynamic_materials.vertex_hook_passes(id, seen_hud) else {
                return false;
            };
            let geometry = &self.render_passes.geometry;
            // TAA fallback: the velocity overlay's variant of a hook material.
            let overlay_missing =
                passes.shadow_and_overlay
                    && self.render_passes.taa_overlay.as_ref().is_some_and(|o| {
                        o.tier().vertex_hooks() && !o.has_custom_vertex_variant(id)
                    });
            let geometry_missing = passes.geometry
                && if self.dynamic_materials.alpha_info_for(id).is_some() {
                    !geometry
                        .masked_custom_vertex_pipelines
                        .has_variant(geometry_targets, id)
                } else {
                    !geometry
                        .custom_vertex_pipelines
                        .has_variant(geometry_targets, id)
                };
            overlay_missing || geometry_missing
        });
        // The forward path draws no masked or custom-vertex geometry variants.
        let forward = self.features.opaque_path.is_forward();
        let masked_builtin_missing = masked_builtin_missing && !forward;
        let custom_vertex_missing = custom_vertex_missing && !forward;
        let was_dirty = pool_dirty || sampler_pool_dirty;

        if !was_dirty && !force_masked && !masked_builtin_missing && !custom_vertex_missing {
            return Ok(());
        }

        self.bind_groups.mark_create(BindGroupCreate::TexturePool);
        self.hud_resolve.forget_all();
        self.textures.pool.destroy_replaced();

        // -----------------------------------------------------------
        // Phase A — sync bind-group + pipeline-layout rebuild
        // -----------------------------------------------------------
        // Every pass that indexes into the texture pool needs its
        // bind-group + pipeline-layout cache entry rebuilt against
        // the new pool dimensions. These are pure hash registrations
        // — no Dawn compile work.
        let opaque_bind_groups = {
            let mut render_pass_ctx = RenderPassInitContext {
                gpu: &mut self.gpu,
                pipelines: &mut self.pipelines,
                shaders: &mut self.shaders,
                textures: &mut self.textures,
                render_texture_formats: &mut self.render_textures.formats,
                bind_group_layouts: &mut self.bind_group_layouts,
                pipeline_layouts: &mut self.pipeline_layouts,
                features: &self.features,
                anti_aliasing: &self.anti_aliasing,
                post_processing: &self.post_processing,
                prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
            };
            self.render_passes
                .material_opaque
                .bind_groups
                .clone_because_texture_pool_changed(&mut render_pass_ctx)?
        };
        let transparent_bind_groups = {
            let mut render_pass_ctx = RenderPassInitContext {
                gpu: &mut self.gpu,
                pipelines: &mut self.pipelines,
                shaders: &mut self.shaders,
                textures: &mut self.textures,
                render_texture_formats: &mut self.render_textures.formats,
                bind_group_layouts: &mut self.bind_group_layouts,
                pipeline_layouts: &mut self.pipeline_layouts,
                features: &self.features,
                anti_aliasing: &self.anti_aliasing,
                post_processing: &self.post_processing,
                prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
            };
            self.render_passes
                .material_transparent
                .bind_groups
                .clone_because_texture_pool_changed(&mut render_pass_ctx)?
        };
        let decal_bind_groups = if let Some(decal) = self.render_passes.material_decal.as_ref() {
            let mut render_pass_ctx = RenderPassInitContext {
                gpu: &mut self.gpu,
                pipelines: &mut self.pipelines,
                shaders: &mut self.shaders,
                textures: &mut self.textures,
                render_texture_formats: &mut self.render_textures.formats,
                bind_group_layouts: &mut self.bind_group_layouts,
                pipeline_layouts: &mut self.pipeline_layouts,
                features: &self.features,
                anti_aliasing: &self.anti_aliasing,
                post_processing: &self.post_processing,
                prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
            };
            Some(
                decal
                    .bind_groups
                    .clone_because_texture_pool_changed(&mut render_pass_ctx)?,
            )
        } else {
            None
        };

        self.render_passes.material_opaque.bind_groups = opaque_bind_groups;
        self.render_passes.material_transparent.bind_groups = transparent_bind_groups;
        if let Some(new_bg) = decal_bind_groups {
            if let Some(decal) = self.render_passes.material_decal.as_mut() {
                decal.bind_groups = new_bg;
            }
        }
        // Transparent has no global pipeline set, just a layout key
        // that gets used by the per-mesh batch below — refresh it.
        self.render_passes
            .material_transparent
            .pipelines
            .refresh_pipeline_layout(
                &self.gpu,
                &mut self.bind_group_layouts,
                &mut self.pipeline_layouts,
                &self.render_passes.material_transparent.bind_groups,
            )?;

        // -----------------------------------------------------------
        // Phase B — collect every shader cache key across every pass
        // -----------------------------------------------------------
        use crate::render_passes::material_transparent::pipeline::TransparentMeshPipelineRequest;

        // Build one request per mesh. The previous OR-style dedup
        // ("skip if buffer_info OR material was already seen") was a
        // pre-existing bug — for mesh sets like (A,M1), (B,M2),
        // (A,M2), (B,M1) it skips the third / fourth pair even
        // though they produce different pipeline cache keys (e.g.
        // when M1 and M2 differ in `writes_depth`), leaving
        // those meshes with stale pipeline-key map entries after
        // the layout change. `Shaders::ensure_keys` and
        // `RenderPipelines::ensure_keys` both dedupe internally by
        // their cache keys, so the cost of sending all meshes is
        // just a couple of extra hash probes per mesh.
        let mut transparent_requests: Vec<TransparentMeshPipelineRequest> = Vec::new();
        for (mesh_key, mesh) in self.meshes.iter() {
            // Only transparent-pass meshes get a transparent pipeline — an
            // opaque (incl. opaque-dynamic) material can't compile against the
            // transparent fragment contract.
            if !self.materials.wants_forward_pipeline(mesh.material_key) {
                continue;
            }
            let buffer_info_key = self.meshes.buffer_info_key(mesh_key)?;
            let writes_depth = self.materials.transparent_writes_depth(mesh.material_key);
            let (base, pbr_features) = self.materials.transparent_variant(mesh.material_key);
            let dynamic_shader_id = matches!(base, crate::dynamic_materials::ShadingBase::Custom)
                .then(|| self.materials.shader_id(mesh.material_key));
            let dynamic_shader =
                dynamic_shader_id.and_then(|id| self.dynamic_materials.shader_info_for(id));
            // A mesh can outlive its custom material's registration (the
            // material was unregistered while the mesh awaits teardown).
            // Without the registration there is no `MaterialData` struct to
            // emit, and the shader would fail to compile ("unresolved type
            // 'MaterialData'") — failing the whole batch, i.e. every other
            // mesh's pipeline too. Leave that one mesh without a pipeline.
            if dynamic_shader_id.is_some() && dynamic_shader.is_none() {
                continue;
            }
            let dynamic_vertex_shader =
                dynamic_shader_id.and_then(|id| self.dynamic_materials.vertex_shader_info_for(id));
            transparent_requests.push(TransparentMeshPipelineRequest {
                mesh,
                mesh_key,
                buffer_info_key,
                writes_depth,
                opaque: self.materials.is_forward_opaque(mesh.material_key),
                base,
                pbr_features,
                dynamic_shader_id,
                dynamic_shader,
                dynamic_vertex_shader,
            });
        }

        let mut all_shader_keys: Vec<crate::shaders::ShaderCacheKey> = Vec::new();
        {
            let mut render_pass_ctx = RenderPassInitContext {
                gpu: &mut self.gpu,
                pipelines: &mut self.pipelines,
                shaders: &mut self.shaders,
                textures: &mut self.textures,
                render_texture_formats: &mut self.render_textures.formats,
                bind_group_layouts: &mut self.bind_group_layouts,
                pipeline_layouts: &mut self.pipeline_layouts,
                features: &self.features,
                anti_aliasing: &self.anti_aliasing,
                post_processing: &self.post_processing,
                prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
            };
            if !forward {
                all_shader_keys.extend(
                    crate::render_passes::material_opaque::pipeline::MaterialOpaquePipelines::build_shader_cache_keys(
                        &mut render_pass_ctx,
                        &self.render_passes.material_opaque.bind_groups,
                    )?,
                );
            }
            // Content-lazy decal pipelines: only re-key when they were already
            // compiled (a decal is or was live). While `None`, the eventual
            // `ensure_config_pipelines` compile builds against the final pool.
            if let Some(decal) = self
                .render_passes
                .material_decal
                .as_ref()
                .filter(|d| d.pipelines.is_some())
            {
                all_shader_keys.extend(
                    crate::render_passes::material_decal::pipeline::MaterialDecalPipelines::build_shader_cache_keys(
                        &mut render_pass_ctx,
                        &decal.bind_groups,
                    )?,
                );
            }
        }
        all_shader_keys.extend(
            crate::render_passes::material_transparent::pipeline::MaterialTransparentPipelines::shader_cache_keys_for_requests(
                transparent_requests.iter(),
                &self.render_passes.material_transparent.bind_groups,
                &self.meshes.buffer_infos,
                &self.anti_aliasing,
                self.features.reverse_z,
            )?
            .into_iter()
            .map(crate::shaders::ShaderCacheKey::from),
        );

        // Single cross-pass shader compile batch.
        self.shaders.ensure_keys(&self.gpu, all_shader_keys).await?;

        // -----------------------------------------------------------
        // Phase C — build pipeline cache keys (shaders are warm)
        // -----------------------------------------------------------
        let (opaque_descs, decal_descs) = {
            let mut render_pass_ctx = RenderPassInitContext {
                gpu: &mut self.gpu,
                pipelines: &mut self.pipelines,
                shaders: &mut self.shaders,
                textures: &mut self.textures,
                render_texture_formats: &mut self.render_textures.formats,
                bind_group_layouts: &mut self.bind_group_layouts,
                pipeline_layouts: &mut self.pipeline_layouts,
                features: &self.features,
                anti_aliasing: &self.anti_aliasing,
                post_processing: &self.post_processing,
                prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
            };
            let opaque_descs = if forward {
                Default::default()
            } else {
                crate::render_passes::material_opaque::pipeline::MaterialOpaquePipelines::build_descriptors(
                    &mut render_pass_ctx,
                    &self.render_passes.material_opaque.bind_groups,
                )
                .await?
            };
            // Content-lazy gate mirrors the shader-key collection above.
            let decal_descs = if let Some(decal) = self
                .render_passes
                .material_decal
                .as_ref()
                .filter(|d| d.pipelines.is_some())
            {
                Some(
                    crate::render_passes::material_decal::pipeline::MaterialDecalPipelines::build_descriptors(
                        &mut render_pass_ctx,
                        &decal.bind_groups,
                    )
                    .await?,
                )
            } else {
                None
            };
            (opaque_descs, decal_descs)
        };

        let transparent_pipeline_cache_keys = self
            .render_passes
            .material_transparent
            .pipelines
            .pipeline_cache_keys_for_requests(
                &self.gpu,
                transparent_requests.iter(),
                &mut self.shaders,
                &self.render_passes.material_transparent.bind_groups,
                &self.meshes.buffer_infos,
                &self.anti_aliasing,
                &self.render_textures.formats,
                self.features.depth().compare(),
                self.features.reverse_z,
            )
            .await?;

        // -----------------------------------------------------------
        // Phase D — one batched compute + one batched render compile
        // -----------------------------------------------------------
        let opaque_pipeline_count = opaque_descs.pipeline_cache_keys.len();
        let mut compute_cache_keys = opaque_descs.pipeline_cache_keys.clone();
        if let Some(ref decal_descs) = decal_descs {
            compute_cache_keys.extend(decal_descs.pipeline_cache_keys.iter().cloned());
        }

        let compute_pipeline_keys = self
            .pipelines
            .compute
            .ensure_keys(
                &self.gpu,
                &self.shaders,
                &self.pipeline_layouts,
                compute_cache_keys,
            )
            .await?;

        let transparent_pipeline_keys = self
            .pipelines
            .render
            .ensure_keys(
                &self.gpu,
                &self.shaders,
                &self.pipeline_layouts,
                transparent_pipeline_cache_keys,
            )
            .await?;

        // -----------------------------------------------------------
        // Phase E — sync fold-up of resolved keys
        // -----------------------------------------------------------
        let (opaque_keys_slice, decal_keys_slice) =
            compute_pipeline_keys.split_at(opaque_pipeline_count);
        self.render_passes.material_opaque.pipelines =
            crate::render_passes::material_opaque::pipeline::MaterialOpaquePipelines::from_resolved(
                opaque_descs.slots,
                opaque_keys_slice.to_vec(),
            );
        if let (Some(decal_descs), Some(decal)) =
            (decal_descs, self.render_passes.material_decal.as_mut())
        {
            decal.pipelines = Some(
                crate::render_passes::material_decal::pipeline::MaterialDecalPipelines::from_resolved(
                    decal_descs.is_msaa,
                    decal_keys_slice.to_vec(),
                ),
            );
        }
        let mesh_keys: Vec<_> = transparent_requests.iter().map(|r| r.mesh_key).collect();
        self.render_passes
            .material_transparent
            .pipelines
            .install_per_mesh_keys(mesh_keys, transparent_pipeline_keys);

        // -----------------------------------------------------------
        // Masked (alpha-tested) geometry — rebuild against the new pool
        // -----------------------------------------------------------
        // The masked group-0 carries the texture pool, so its layout changes
        // when the pool grows. Relayout the bind group + pipeline pool, then
        // (re)compile the built-in PBR masked variant (its base-color cutout
        // samples the pool), plus every registered MASK custom material that
        // carries a 2nd alpha-only WGSL window.
        {
            // Collect the registered MASK customs first (releases the
            // dynamic_materials borrow before the RenderPassInitContext below).
            let custom_masked: Vec<(
                awsm_renderer_materials::MaterialShaderId,
                crate::render_passes::geometry::shader::masked_cache_key::DynamicAlphaShaderInfo,
            )> = self
                .dynamic_materials
                .iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|id| {
                    self.dynamic_materials
                        .alpha_info_for(id)
                        .map(|info| (id, info))
                })
                .collect();

            // Collect the registered CUSTOM-VERTEX materials (those whose
            // registration carries a non-empty `wgsl_vertex`), with the passes
            // that draw them: a blended one is left out where nothing would
            // draw it (`vertex_hook_passes`). Strictly additive + opt-in: a
            // material with no `wgsl_vertex` never enters this list, so the
            // shared geometry path is byte-identical for everyone else.
            let custom_vertex: Vec<(
                awsm_renderer_materials::MaterialShaderId,
                crate::render_passes::geometry::shader::cache_key::DynamicVertexShaderInfo,
                crate::dynamic_materials::VertexHookPasses,
            )> = self
                .dynamic_materials
                .iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|id| {
                    let passes = self
                        .dynamic_materials
                        .vertex_hook_passes(id, seen_hud)
                        .filter(|p| p.geometry || p.shadow_and_overlay)?;
                    let info = self.dynamic_materials.vertex_shader_info_for(id)?;
                    Some((id, info, passes))
                })
                .collect();

            // Collect the COMBINED materials — those that are BOTH glTF MASK
            // (carry an alpha-only WGSL window) AND custom-vertex (carry a
            // `wgsl_vertex` body). Each gets one combined geometry + one combined
            // shadow variant so a Mask + custom-vertex material renders DISPLACED
            // AND alpha-cut (and casts a matching displaced + cutout shadow). A
            // material missing either body never enters this list (non-regression
            // — the plain masked / custom-vertex / solid paths are untouched).
            #[allow(clippy::type_complexity)]
            let custom_masked_vertex: Vec<(
                awsm_renderer_materials::MaterialShaderId,
                crate::render_passes::geometry::shader::cache_key::DynamicVertexShaderInfo,
                crate::render_passes::geometry::shader::masked_cache_key::DynamicAlphaShaderInfo,
            )> = self
                .dynamic_materials
                .iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|id| {
                    match (
                        self.dynamic_materials.vertex_shader_info_for(id),
                        self.dynamic_materials.alpha_info_for(id),
                    ) {
                        (Some(v), Some(a)) => Some((id, v, a)),
                        _ => None,
                    }
                })
                .collect();

            let new_masked_bg = {
                let mut ctx = RenderPassInitContext {
                    gpu: &mut self.gpu,
                    pipelines: &mut self.pipelines,
                    shaders: &mut self.shaders,
                    textures: &mut self.textures,
                    render_texture_formats: &mut self.render_textures.formats,
                    bind_group_layouts: &mut self.bind_group_layouts,
                    pipeline_layouts: &mut self.pipeline_layouts,
                    features: &self.features,
                    anti_aliasing: &self.anti_aliasing,
                    post_processing: &self.post_processing,
                    prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
                };
                self.render_passes
                    .geometry
                    .masked_bind_group
                    .clone_because_texture_pool_changed(&mut ctx)?
            };
            self.render_passes.geometry.masked_bind_group = new_masked_bg;

            let mut ctx = RenderPassInitContext {
                gpu: &mut self.gpu,
                pipelines: &mut self.pipelines,
                shaders: &mut self.shaders,
                textures: &mut self.textures,
                render_texture_formats: &mut self.render_textures.formats,
                bind_group_layouts: &mut self.bind_group_layouts,
                pipeline_layouts: &mut self.pipeline_layouts,
                features: &self.features,
                anti_aliasing: &self.anti_aliasing,
                post_processing: &self.post_processing,
                prep_config: &self.prep_config,
                max_edge_budget: self.material_edge_buffers.as_ref().map(|b| b.max_edge_budget).unwrap_or(crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP),
            };
            self.render_passes.geometry.masked_pipelines.relayout(
                &mut ctx,
                &self.render_passes.geometry.masked_bind_group,
                &self.render_passes.geometry.bind_groups,
            )?;
            // Built-in MASK materials route alpha-tested-OPAQUE: PBR, Unlit,
            // Toon share the same header prefix (shader_id, alpha_mode,
            // alpha_cutoff, base_color_tex(5), base_color_factor(4)), so the
            // masked fragment's base-color path covers them with one WGSL —
            // only the cache-key shader_id differs. FlipBook gets its OWN
            // masked WGSL arm (the mask alpha is the time-varying atlas cell,
            // evaluated by the shared cell math the shaded material also runs).
            //
            // Only the families that have an alpha-tested material (see
            // `masked_builtin_families`), and those as ONE batch (they are
            // independent; awaited one at a time they were serial waves of a
            // cold load).
            //
            // The forward path draws no geometry variants, only the shadow
            // ones further down.
            let builtin_masked: Vec<_> = masked_builtin_families
                .iter()
                .filter(|_| !forward)
                .copied()
                .map(|(shader_id, base)| {
                    crate::render_passes::geometry::masked_pipeline::MaskedVariant {
                        shader_id,
                        base,
                        dynamic_alpha: None,
                    }
                })
                .collect();
            self.render_passes
                .geometry
                .masked_pipelines
                .ensure_variants(
                    &mut ctx,
                    &self.render_passes.geometry.masked_bind_group,
                    &builtin_masked,
                )
                .await?;

            // Custom MASK materials — one masked variant each, emitting the
            // author's alpha-only fragment. Iterate by reference so the same
            // list feeds the masked-shadow build below. A batch of their own,
            // AFTER the built-ins have landed: an author's broken alpha WGSL
            // fails this batch without taking the built-in variants with it.
            let custom_masked_variants: Vec<_> = custom_masked
                .iter()
                .filter(|_| !forward)
                .map(|(shader_id, info)| {
                    crate::render_passes::geometry::masked_pipeline::MaskedVariant {
                        shader_id: *shader_id,
                        base: crate::dynamic_materials::ShadingBase::Custom,
                        dynamic_alpha: Some(info.clone()),
                    }
                })
                .collect();
            self.render_passes
                .geometry
                .masked_pipelines
                .ensure_variants(
                    &mut ctx,
                    &self.render_passes.geometry.masked_bind_group,
                    &custom_masked_variants,
                )
                .await?;

            // -------------------------------------------------------------
            // Custom-vertex geometry — rebuild against the new pool. The
            // custom-vertex variant reuses the masked group-0 bind group (its
            // `material_data_load` reads the `materials` buffer + samples the
            // texture pool the masked group declares), so its pipeline layout
            // also changes when the pool grows. Relayout the pool, then compile
            // one variant per registered custom-vertex material (non-instanced
            // shape; instanced custom-vertex is a follow-on). Mirrors the
            // masked-custom build above. The render path falls back to the plain
            // geometry pipeline until these land, so the mesh always draws.
            // -------------------------------------------------------------
            self.render_passes
                .geometry
                .custom_vertex_pipelines
                .relayout(
                    &mut ctx,
                    &self.render_passes.geometry.masked_bind_group,
                    &self.render_passes.geometry.bind_groups,
                )?;
            for (shader_id, info, _) in custom_vertex
                .iter()
                .filter(|(_, _, passes)| passes.geometry && !forward)
            {
                let variant =
                    crate::render_passes::geometry::custom_vertex_pipeline::CustomVertexVariant {
                        shader_id: *shader_id,
                        dynamic_vertex: info.clone(),
                        instancing_transforms: false,
                    };
                self.render_passes
                    .geometry
                    .custom_vertex_pipelines
                    .ensure_variant(
                        &mut ctx,
                        &self.render_passes.geometry.masked_bind_group,
                        &variant,
                    )
                    .await?;
            }

            // TAA fallback: the velocity overlay's vertex-hook variants share
            // the masked group 0 too (no-op unless the overlay covers hooks).
            if let Some(overlay) = self
                .render_passes
                .taa_overlay
                .as_mut()
                .filter(|o| o.tier().vertex_hooks())
            {
                overlay.relayout_custom_vertex(
                    &mut ctx,
                    &self.render_passes.geometry.bind_groups,
                    &self.render_passes.geometry.masked_bind_group,
                )?;
                for (shader_id, info, _) in custom_vertex
                    .iter()
                    .filter(|(_, _, passes)| passes.shadow_and_overlay)
                {
                    overlay
                        .ensure_custom_vertex_variant(
                            &mut ctx,
                            &self.render_passes.geometry.masked_bind_group,
                            *shader_id,
                            info,
                        )
                        .await?;
                }
            }

            // -------------------------------------------------------------
            // COMBINED masked + custom-vertex geometry — so a material that is
            // BOTH Mask AND custom-vertex renders DISPLACED *and* alpha-cut.
            // Reuses the masked group-0 bind group (same as the plain masked +
            // custom-vertex pools), so its layout also changes on a pool grow.
            // Relayout the pool, then compile one combined variant per registered
            // Mask + custom-vertex material (non-instanced shape). The render path
            // falls back via precedence to the plain custom-vertex / masked /
            // solid pipeline until these land, so the mesh always draws.
            // -------------------------------------------------------------
            self.render_passes
                .geometry
                .masked_custom_vertex_pipelines
                .relayout(
                    &mut ctx,
                    &self.render_passes.geometry.masked_bind_group,
                    &self.render_passes.geometry.bind_groups,
                )?;
            for (shader_id, vertex_info, alpha_info) in
                custom_masked_vertex.iter().filter(|_| !forward)
            {
                let variant =
                    crate::render_passes::geometry::masked_custom_vertex_pipeline::MaskedCustomVertexVariant {
                        shader_id: *shader_id,
                        // A registered material with both a `wgsl_vertex` body and
                        // an alpha body is a dynamic (Custom) material; its MASK
                        // cutout takes the Custom alpha path.
                        base: crate::dynamic_materials::ShadingBase::Custom,
                        dynamic_vertex: vertex_info.clone(),
                        dynamic_alpha: Some(alpha_info.clone()),
                    };
                self.render_passes
                    .geometry
                    .masked_custom_vertex_pipelines
                    .ensure_variant(
                        &mut ctx,
                        &self.render_passes.geometry.masked_bind_group,
                        &variant,
                    )
                    .await?;
            }

            // -------------------------------------------------------------
            // Masked (alpha-tested) SHADOW casters — same per-shader-id pool,
            // for hole-shaped (cutout) shadows (B2). The masked-shadow group-0
            // carries the texture pool too, so relayout it against the new pool,
            // then compile the built-in PBR/Unlit/Toon variants (base-color
            // cutout) + every registered MASK custom (alpha-only WGSL). The
            // shadow render path falls back to the solid pipeline until these
            // land, so a masked caster always casts *some* shadow.
            // -------------------------------------------------------------
            let new_shadow_masked_bg = self
                .render_passes
                .shadow_masked
                .bind_group
                .clone_because_texture_pool_changed(&mut ctx)?;
            self.render_passes.shadow_masked.bind_group = new_shadow_masked_bg;
            self.render_passes.shadow_masked.pipelines.relayout(
                &mut ctx,
                &self.render_passes.shadow_masked.bind_group,
                &self.render_passes.geometry.bind_groups,
            )?;
            // Built-ins as one batch, then the customs as another — same
            // shape and same reasons as the masked geometry variants above.
            let builtin_shadow_masked: Vec<_> = masked_builtin_families
                .iter()
                .copied()
                .map(|(shader_id, base)| {
                    crate::render_passes::shadow_masked::pipeline::MaskedShadowVariant {
                        shader_id,
                        base,
                        dynamic_alpha: None,
                    }
                })
                .collect();
            self.render_passes
                .shadow_masked
                .pipelines
                .ensure_variants(
                    &mut ctx,
                    &self.render_passes.shadow_masked.bind_group,
                    &builtin_shadow_masked,
                )
                .await?;
            let custom_shadow_masked: Vec<_> = custom_masked
                .iter()
                .map(|(shader_id, info)| {
                    crate::render_passes::shadow_masked::pipeline::MaskedShadowVariant {
                        shader_id: *shader_id,
                        base: crate::dynamic_materials::ShadingBase::Custom,
                        dynamic_alpha: Some(info.clone()),
                    }
                })
                .collect();
            self.render_passes
                .shadow_masked
                .pipelines
                .ensure_variants(
                    &mut ctx,
                    &self.render_passes.shadow_masked.bind_group,
                    &custom_shadow_masked,
                )
                .await?;

            // -------------------------------------------------------------
            // Custom-vertex SHADOW casters — so a custom-vertex material's
            // shadow is DISPLACED identically to its geometry (no detached /
            // smooth shadow). Same per-shader-id lazy pool as the masked-shadow
            // pass; reuses the (vertex-augmented) masked-shadow group-0 bind group
            // (its hook's `material_data_load` reads `materials` + samples the
            // pool the masked-shadow group declares — with VERTEX visibility), so
            // its layout also changes when the pool grows. Relayout the pool
            // against the just-rebuilt masked-shadow bind group, then compile one
            // variant per registered custom-vertex material (non-instanced shape;
            // instanced is a follow-on). The shadow render path falls back to the
            // solid pipeline until these land, so a custom-vertex caster always
            // casts *some* shadow (un-displaced). Strictly additive + opt-in: a
            // material with no `wgsl_vertex` never enters `custom_vertex`, so
            // shadows are byte-identical for everyone else (non-regression).
            // -------------------------------------------------------------
            self.render_passes.shadow_custom_vertex.pipelines.relayout(
                &mut ctx,
                &self.render_passes.shadow_masked.bind_group,
                &self.render_passes.geometry.bind_groups,
            )?;
            for (shader_id, info, _) in custom_vertex
                .iter()
                .filter(|(_, _, passes)| passes.shadow_and_overlay)
            {
                let variant =
                    crate::render_passes::shadow_custom_vertex::pipeline::ShadowCustomVertexVariant {
                        shader_id: *shader_id,
                        dynamic_vertex: info.clone(),
                    };
                self.render_passes
                    .shadow_custom_vertex
                    .pipelines
                    .ensure_variant(
                        &mut ctx,
                        &self.render_passes.shadow_masked.bind_group,
                        &variant,
                    )
                    .await?;
            }

            // -------------------------------------------------------------
            // COMBINED masked + custom-vertex SHADOW casters — so a material
            // that is BOTH Mask AND custom-vertex casts a DISPLACED *and* cutout
            // shadow. Same per-shader-id lazy pool as the masked-shadow +
            // custom-vertex-shadow passes; reuses the (vertex-augmented)
            // masked-shadow group-0 bind group, so its layout also changes on a
            // pool grow. Relayout the pool against the just-rebuilt masked-shadow
            // bind group, then compile one combined variant per registered Mask +
            // custom-vertex material (non-instanced shape). The shadow render path
            // falls back via precedence until these land, so a combined caster
            // always casts *some* shadow.
            // -------------------------------------------------------------
            self.render_passes
                .shadow_masked_custom_vertex
                .pipelines
                .relayout(
                    &mut ctx,
                    &self.render_passes.shadow_masked.bind_group,
                    &self.render_passes.geometry.bind_groups,
                )?;
            for (shader_id, vertex_info, alpha_info) in &custom_masked_vertex {
                let variant =
                    crate::render_passes::shadow_masked_custom_vertex::pipeline::ShadowMaskedCustomVertexVariant {
                        shader_id: *shader_id,
                        base: crate::dynamic_materials::ShadingBase::Custom,
                        dynamic_vertex: vertex_info.clone(),
                        dynamic_alpha: Some(alpha_info.clone()),
                    };
                self.render_passes
                    .shadow_masked_custom_vertex
                    .pipelines
                    .ensure_variant(
                        &mut ctx,
                        &self.render_passes.shadow_masked.bind_group,
                        &variant,
                    )
                    .await?;
            }
        }

        // Re-launch the compile for every currently-registered
        // scheduler material entry.
        //
        // The opaque-pipeline rebuild above only emits descriptors for
        // the `OpaquePipelineSlot::Empty*` slots (`MaterialOpaquePipelines::
        // shader_descriptors_and_layouts` passes `include_first_party:
        // false`), and `from_resolved` constructs the typed cache
        // from those slots wholesale — wiping any first-party /
        // dynamic material pipeline keys that were previously
        // compiled. That wipe is intentional: their underlying
        // shaders were compiled with the OLD `texture_pool_arrays_len`
        // template substitution, and the new `texture_pool_textures`
        // BGL doesn't match the OLD pipeline's layout, so reusing
        // those keys would either silently sample the
        // `default → vec4(0)` branch (the bug that motivated the
        // Stage 3 silhouette-quality fix in `53202fa`) or fail
        // outright at dispatch validation.
        //
        // Mirror that wipe on the edge_pipelines per-pass cache: the
        // edge_resolve shaders also depend on the OLD
        // `texture_pool_arrays_len`, and after the wipe above the
        // dispatch path skips the affected materials via the Option
        // guards on `get_compute_pipeline_key`. Without clearing
        // `edge_pipelines.per_shader` + the global skybox /
        // final_blend keys here too, edge dispatch would still hit
        // the OLD-pool-shape pipelines until the new ones land.
        self.render_passes
            .material_opaque
            .edge_pipelines
            .clear_dynamic_pipelines();

        // Force a recompile against the new texture-pool layout. A pool grow
        // doesn't change the bucket SET (dispatch_hash / count unchanged), so it
        // wouldn't trip `ensure_scene_pipelines`' layout-change detector on its
        // own — but it DOES invalidate every opaque/classify/edge pipeline
        // (their cache keys embed `texture_pool_arrays_len` /
        // `texture_pool_samplers_len`). Reset the ensure fingerprint so the
        // `ensure_scene_pipelines` later in THIS commit treats the pool change
        // as a layout change: it re-runs the buffer-relayout (idempotent — the
        // buffers are already the right size, so a no-op) + the cache-clear +
        // generation-bump (dropping any in-flight old-pool resolutions), then
        // recompiles every bucket against the new pool. `finalize_gpu_textures`
        // runs at the START of `commit_load`, so `mark_variants_dirty` here is
        // consumed by the commit's own `reconcile_material_variants`.
        //
        // Tier gate: the cache keys embed the PADDED TIER counts (see
        // `pool_binding_tier`), not the raw pool counts — so this reset is
        // only needed when the tier of (arrays, samplers) actually crosses a
        // boundary since the last finalize. Within a tier, growth is absorbed
        // by the placeholder-padded bind groups rebuilt above.
        let tier_now = {
            use crate::render_passes::shared::material::bind_group::{
                pool_array_budget, pool_binding_slots, pool_sampler_budget,
            };
            let limits = self.gpu.device.limits();
            (
                pool_binding_slots(
                    self.textures.pool.arrays_len(),
                    pool_array_budget(limits.max_sampled_textures_per_shader_stage()),
                ),
                pool_binding_slots(
                    self.textures.pool_sampler_set.len(),
                    pool_sampler_budget(limits.max_samplers_per_shader_stage()),
                ),
            )
        };
        if self.last_pool_tier != Some(tier_now) {
            self.last_ensured_bucket_layout = None;
            self.materials.mark_variants_dirty();
            self.last_pool_tier = Some(tier_now);
        }

        // (Removed: the eager `edge_pipelines.ensure_compiled(...)` block that
        // used to recompile the full edge-resolve set HERE, against the new
        // texture-pool layout. Because `finalize_gpu_textures` runs several
        // times across a load (gltf populate, scene-loader, IBL/skybox batches),
        // that eager edge compile fired ~3× per load at a different
        // `texture_pool_arrays_len` each time — the TTFR recompile this design
        // deletes. The edge set now compiles exactly ONCE per load: the
        // `reset` above (`last_ensured_bucket_layout = None` +
        // `mark_variants_dirty`) forces `commit_load`'s single
        // `reconcile_material_variants` → `ensure_scene_pipelines` →
        // `launch_edge_resolve_compile` to rebuild it against the final pool.)

        Ok(())
    }

    /// Updates one face of a cubemap texture in-place from raw bytes.
    pub fn update_cubemap_texture_face(
        &self,
        texture_key: CubemapTextureKey,
        face: CubemapFace,
        mip_level: u32,
        width: u32,
        height: u32,
        data: &[u8],
        layout: CubemapBytesLayout,
    ) -> crate::error::Result<()> {
        let texture = self.textures.get_cubemap(texture_key)?;
        cubemap::update_texture_face(
            &self.gpu, texture, face, mip_level, width, height, data, layout,
        )?;
        Ok(())
    }

    /// Updates all six faces of a cubemap texture in-place from one contiguous byte buffer.
    ///
    /// Data must be packed in face order: +X, -X, +Y, -Y, +Z, -Z.
    pub fn update_cubemap_texture_all_faces(
        &self,
        texture_key: CubemapTextureKey,
        mip_level: u32,
        width: u32,
        height: u32,
        data: &[u8],
        layout: CubemapBytesLayout,
    ) -> crate::error::Result<()> {
        let texture = self.textures.get_cubemap(texture_key)?;
        cubemap::update_texture_all_faces(
            &self.gpu, texture, mip_level, width, height, data, layout,
        )?;
        Ok(())
    }

    /// Removes a pool texture. Consumers should ensure no live material
    /// still binds `key` (i.e. trigger a re-resolve cascade before
    /// calling), then drop their cached handle. Returns `true` if the
    /// key existed; `false` if it was already gone.
    pub fn remove_texture(&mut self, key: TextureKey) -> bool {
        self.textures.remove(key)
    }

    /// Regenerates mipmaps for an existing cubemap texture.
    pub async fn regenerate_cubemap_texture_mipmaps(
        &self,
        texture_key: CubemapTextureKey,
        mip_levels: u32,
    ) -> crate::error::Result<()> {
        let texture = self.textures.get_cubemap(texture_key)?;
        cubemap::regenerate_texture_mipmaps(&self.gpu, texture, mip_levels).await?;
        Ok(())
    }
}

/// Where to write a texture from [`Textures::add_gpu_written`]: one layer of
/// a pool texture array (2D views and copies must select `layer`). Usable as a
/// storage texture and as a copy source or destination.
#[derive(Clone, Copy, Debug)]
pub struct GpuWrittenTexture<'a> {
    pub texture: &'a web_sys::GpuTexture,
    pub layer: u32,
}

fn gpu_written_supported(format: TextureFormat, width: u32, height: u32, max_size: u32) -> bool {
    matches!(
        format,
        TextureFormat::Rgba16float | TextureFormat::Rgba8unorm | TextureFormat::Rgba8snorm
    ) && (1..=max_size).contains(&width)
        && (1..=max_size).contains(&height)
}

/// Texture pool, samplers, and texture transforms.
pub struct Textures {
    pub pool: TexturePool<TextureKey>,
    pub pool_sampler_set: IndexSet<SamplerKey>,
    pub texture_transform_identity_offset: usize,
    /// The shared 1×1 NEUTRAL pool entries (white + flat normal) + the default
    /// filtering sampler, registered by [`Self::ensure_neutrals`] at build.
    /// Every unbound built-in texture slot packs one of these, so slot
    /// sampling is unconditional (branchless) and always an identity
    /// operation. The default sampler is inserted FIRST so it takes pool
    /// sampler index 0 (the decal shader hard-codes `pool_sampler_0`).
    neutral_white: Option<TextureKey>,
    neutral_flat_normal: Option<TextureKey>,
    neutral_sampler: Option<SamplerKey>,
    /// For starting upload helper compiles in the background — see
    /// [`Self::kick_upload_pipelines`].
    gpu: AwsmRendererWebGpu,
    /// The upload helper pipelines already started (or compiled), so each is
    /// kicked once: sRGB conversion per format, mipmap per (format, is_array).
    kicked_srgb_pipelines: Vec<TextureFormat>,
    kicked_mipmap_pipelines: Vec<(TextureFormat, bool)>,
    pool_textures: SlotMap<TextureKey, TexturePoolEntryInfo<TextureKey>>,
    cubemaps: SlotMap<CubemapTextureKey, web_sys::GpuTexture>,
    samplers: SlotMap<SamplerKey, web_sys::GpuSampler>,
    sampler_cache: HashMap<SamplerCacheKey, SamplerKey>,
    /// Runtime anisotropic-filtering master switch (default ON). When OFF,
    /// [`Self::get_sampler`] transparently redirects any anisotropic sampler
    /// to its pre-built no-aniso twin — pool indices and material data are
    /// untouched, only the bound sampler objects differ, so a toggle is just
    /// a `BindGroupCreate::TexturePool` rebuild away.
    anisotropy_enabled: bool,
    /// key-with-aniso → identical-key-with-aniso-stripped twin. Populated
    /// eagerly by [`Self::get_sampler_key`] for every anisotropic sampler.
    aniso_twin: SecondaryMap<SamplerKey, SamplerKey>,
    // We keep a mirror of the sampler address modes so that materials can adjust UVs manually when
    sampler_address_modes: SecondaryMap<SamplerKey, (Option<AddressMode>, Option<AddressMode>)>,
    // Stores the CPU-side `TextureTransform` per key (not just `()`), so an
    // animation track can read-modify-write a single component (offset / scale /
    // rotation) while preserving the others. The GPU bytes live in
    // `texture_transforms_buffer`; this is the authoritative struct mirror.
    texture_transforms: SlotMap<TextureTransformKey, TextureTransform>,
    // UV-flow (auto-scroll) state per transform key. `advance_texture_flows(dt)`
    // (driven each frame by `update_animations`) accumulates `velocity * elapsed`
    // into the transform's offset (recompute-from-`base_offset`, so no drift).
    // Empty unless a binding declares `TextureRef.flow` — zero per-frame cost
    // otherwise. (B3 — texture flow over the B1 UV transform.)
    texture_flows: SecondaryMap<TextureTransformKey, TextureFlow>,
    // Pooled scratch for the per-frame flow flush — reused (capacity retained)
    // so an active UV flow does NOT heap-allocate every frame in the render hot
    // path. Borrowed out via `mem::take` while `update_texture_transform` needs
    // `&mut self`. Empty/cap-0 until the first flow ticks.
    texture_flow_scratch: Vec<(TextureTransformKey, [f32; 2])>,
    texture_transforms_buffer: DynamicUniformBuffer<TextureTransformKey>,
    texture_transforms_gpu_dirty: bool,
    pub(crate) texture_transforms_gpu_buffer: web_sys::GpuBuffer,
    texture_transforms_uploader: crate::buffer::mapped_uploader::MappedUploader,
    /// Set when `pool_sampler_set` mutates without an accompanying
    /// pool-array `gpu_dirty` flip (i.e. `ensure_sampler_in_pool` or
    /// `add_image` inserting a sampler that wasn't already present).
    /// `finalize_gpu_textures` ORs this with the pool-write dirty bit
    /// when deciding whether to rebuild material bind groups /
    /// pipeline layouts — without it, a new sampler would land in the
    /// set but `sampler_index()` would point past the end of the
    /// previously-cached bind group's sampler array.
    sampler_pool_dirty: bool,
}

/// Cache key for samplers.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct SamplerCacheKey {
    pub address_mode_u: Option<AddressMode>,
    pub address_mode_v: Option<AddressMode>,
    pub address_mode_w: Option<AddressMode>,
    pub compare: Option<CompareFunction>,
    pub lod_min_clamp: Option<OrderedFloat<f32>>,
    pub lod_max_clamp: Option<OrderedFloat<f32>>,
    pub max_anisotropy: Option<u16>,
    pub mag_filter: Option<FilterMode>,
    pub min_filter: Option<FilterMode>,
    pub mipmap_filter: Option<MipmapFilterMode>,
}

impl SamplerCacheKey {
    /// Returns true if anisotropy is allowed with the current filters.
    pub fn allowed_ansiotropy(&self) -> bool {
        match (self.min_filter, self.mag_filter, self.mipmap_filter) {
            (Some(FilterMode::Nearest), _, _)
            | (_, Some(FilterMode::Nearest), _)
            | (_, _, Some(MipmapFilterMode::Nearest)) => false,
            _ => true,
        }
    }

    /// Apply the AUTO-anisotropy policy for material-texture samplers:
    /// `requested = None` means 16× whenever the filter trio allows it (all
    /// linear — the default-on direction: thin texture detail survives grazing
    /// angles); `Some(n)` is an explicit level clamped to 1..=16 (1 = off).
    /// Anisotropy is always dropped when a `nearest` filter is present —
    /// WebGPU validation requires linear min/mag/mipmap with anisotropy > 1.
    pub fn with_anisotropy_policy(mut self, requested: Option<u16>) -> Self {
        let level = match requested {
            None => 16,
            Some(n) => n.clamp(1, 16),
        };
        self.max_anisotropy = (level > 1 && self.allowed_ansiotropy()).then_some(level);
        self
    }
}

impl std::hash::Hash for SamplerCacheKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.address_mode_u.map(|x| x as u32).hash(state);
        self.address_mode_v.map(|x| x as u32).hash(state);
        self.address_mode_w.map(|x| x as u32).hash(state);
        self.compare.map(|x| x as u32).hash(state);
        self.lod_min_clamp.hash(state);
        self.lod_max_clamp.hash(state);
        self.max_anisotropy.hash(state);
        self.mag_filter.map(|x| x as u32).hash(state);
        self.min_filter.map(|x| x as u32).hash(state);
        self.mipmap_filter.map(|x| x as u32).hash(state);
    }
}

/// Per-key UV-flow state: a `[u,v]` velocity (UV/sec) accumulated into the
/// transform's offset, recomputed from `base_offset` each frame so it can't drift.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextureFlow {
    /// The offset the flow accumulates ON TOP of (the binding's authored offset).
    pub base_offset: [f32; 2],
    /// UV-units per second.
    pub velocity: [f32; 2],
    /// Seconds accumulated since the flow was (re)set.
    pub elapsed: f32,
}

/// Texture transform parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct TextureTransform {
    pub offset: [f32; 2],
    pub origin: [f32; 2],
    pub rotation: f32,
    pub scale: [f32; 2],
}

impl TextureTransform {
    /// Returns an identity transform.
    pub fn identity() -> Self {
        Self {
            offset: [0.0, 0.0],
            origin: [0.0, 0.0],
            rotation: 0.0,
            scale: [1.0, 1.0],
        }
    }

    /// Packs the transform into GPU bytes.
    pub fn as_gpu_bytes(&self) -> [u8; TEXTURE_TRANSFORMS_BYTE_SIZE] {
        let mut bytes = [0u8; TEXTURE_TRANSFORMS_BYTE_SIZE];

        let sx = self.scale[0];
        let sy = self.scale[1];
        let ox = self.offset[0];
        let oy = self.offset[1];
        let px = self.origin[0];
        let py = self.origin[1];

        let c = self.rotation.cos();
        let s = self.rotation.sin();

        // M = R * S
        // glTF rotation matrix (counter-clockwise, with V pointing down):
        // [ cos   sin ] * [ sx  0  ]   =   [ cos*sx   sin*sy ]
        // [ -sin  cos ]   [ 0   sy ]       [ -sin*sx  cos*sy ]
        let m00 = c * sx;
        let m01 = s * sy;
        let m10 = -s * sx;
        let m11 = c * sy;

        // B = offset + origin - M * origin
        let mx_px = m00 * px + m01 * py;
        let my_py = m10 * px + m11 * py;

        let bx = ox + px - mx_px;
        let by = oy + py - my_py;

        bytes[0..4].copy_from_slice(&m00.to_le_bytes());
        bytes[4..8].copy_from_slice(&m01.to_le_bytes());
        bytes[8..12].copy_from_slice(&m10.to_le_bytes());
        bytes[12..16].copy_from_slice(&m11.to_le_bytes());
        bytes[16..20].copy_from_slice(&bx.to_le_bytes());
        bytes[20..24].copy_from_slice(&by.to_le_bytes());

        bytes
    }
}

/// One texture-pool array, for [`AwsmRenderer::texture_pool_summary`].
#[derive(Clone, Debug)]
pub struct TexturePoolArraySummary {
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub layers: usize,
}

/// The texture pool's arrays and the device budget they count against.
#[derive(Clone, Debug)]
pub struct TexturePoolSummary {
    pub arrays: Vec<TexturePoolArraySummary>,
    /// How many arrays this device can bind (its sampled-texture limit minus
    /// the renderer's fixed bindings).
    pub array_budget: usize,
    /// Binding slots currently declared (arrays padded to a tier, clamped to
    /// the budget).
    pub bound_slots: usize,
    pub reserved_fixed_bindings: usize,
    pub device_max_sampled_textures_per_shader_stage: u32,
}

impl Textures {
    /// Live GPU-texture-resource counts `(pool_textures, cubemaps, samplers)` for
    /// leak diagnostics (surfaced via `memory_stats`). `memory_stats` historically
    /// counted only pipelines/shaders/transforms/meshes — textures were a blind
    /// spot, yet "Destroyed texture" GPU-validation spam + Chrome "aw snap" point
    /// at texture/sampler accumulation. A growing count under add/delete churn of
    /// textured materials / imported models signals a leak.
    pub fn resource_counts(&self) -> (usize, usize, usize) {
        (
            self.pool_textures.len(),
            self.cubemaps.len(),
            self.samplers.len(),
        )
    }

    /// Creates texture storage and GPU buffers.
    pub fn new(gpu: &AwsmRendererWebGpu) -> Result<Self> {
        let samplers = SlotMap::with_key();
        let sampler_cache = HashMap::new();
        let sampler_address_modes = SecondaryMap::new();

        let texture_transforms_gpu_buffer = gpu.create_buffer(
            &BufferDescriptor::new(
                Some("Texture Transforms"),
                TEXTURE_TRANSFORMS_INITIAL_CAPACITY * TEXTURE_TRANSFORMS_BYTE_SIZE,
                *TEXTURE_TRANSFORM_BUFFER_USAGE,
            )
            .into(),
        )?;
        let mut texture_transforms_buffer = DynamicUniformBuffer::new(
            TEXTURE_TRANSFORMS_INITIAL_CAPACITY,
            TEXTURE_TRANSFORMS_BYTE_SIZE,
            None,
            Some("Texture Transforms".to_string()),
        );

        let mut texture_transforms = SlotMap::with_key();

        let texture_transform_identity_offset = {
            let transform = TextureTransform::identity();
            let key = texture_transforms.insert(transform.clone());

            texture_transforms_buffer.update(key, &transform.as_gpu_bytes());

            texture_transforms_buffer
                .offset(key)
                .expect("just inserted key must have offset")
        };

        Ok(Self {
            pool: TexturePool::new(),
            pool_sampler_set: IndexSet::new(),
            neutral_white: None,
            neutral_flat_normal: None,
            neutral_sampler: None,
            gpu: gpu.clone(),
            kicked_srgb_pipelines: Vec::new(),
            kicked_mipmap_pipelines: Vec::new(),
            pool_textures: SlotMap::with_key(),
            cubemaps: SlotMap::with_key(),
            texture_transforms,
            texture_flows: SecondaryMap::new(),
            texture_flow_scratch: Vec::new(),
            texture_transforms_buffer,
            texture_transforms_gpu_buffer,
            texture_transforms_gpu_dirty: true,
            texture_transform_identity_offset,
            samplers,
            sampler_cache,
            anisotropy_enabled: true,
            aniso_twin: SecondaryMap::new(),
            sampler_address_modes,
            texture_transforms_uploader: crate::buffer::mapped_uploader::MappedUploader::new(
                "Texture Transforms",
            ),
            sampler_pool_dirty: false,
        })
    }

    /// Mapped-ring upload telemetry for the texture transforms buffer.
    pub fn texture_transforms_upload_stats(
        &self,
    ) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.texture_transforms_uploader.stats()
    }

    /// Registers the shared NEUTRAL pool entries + default sampler (idempotent;
    /// called once from `build()`). One 1×1 rgba8 array holds both layers:
    /// white (identity multiply for base-color / MR / occlusion / emissive)
    /// and the flat normal (128,128,255 — the same u8 quantization every
    /// authored normal map's flat regions carry; ~0.2° from exact, invisible).
    /// The default sampler is inserted before any content sampler so it lands
    /// at pool index 0.
    pub(crate) fn ensure_neutrals(&mut self, gpu: &AwsmRendererWebGpu) -> Result<()> {
        if self.neutral_white.is_some() {
            return Ok(());
        }
        let sampler_key = self.get_sampler_key(gpu, SamplerCacheKey::default())?;
        if self.pool_sampler_set.insert(sampler_key) {
            self.sampler_pool_dirty = true;
        }
        self.neutral_sampler = Some(sampler_key);
        let white = self.add_image_rgba_raw(
            &[255, 255, 255, 255],
            1,
            1,
            sampler_key,
            TextureColorInfo {
                mipmap_kind: awsm_renderer_core::texture::mipmap::MipmapTextureKind::Albedo,
                srgb_to_linear: false,
                premultiplied_alpha: Some(false),
            },
        )?;
        let flat_normal = self.add_image_rgba_raw(
            &[128, 128, 255, 255],
            1,
            1,
            sampler_key,
            TextureColorInfo {
                mipmap_kind: awsm_renderer_core::texture::mipmap::MipmapTextureKind::Normal,
                srgb_to_linear: false,
                premultiplied_alpha: Some(false),
            },
        )?;
        self.neutral_white = Some(white);
        self.neutral_flat_normal = Some(flat_normal);
        Ok(())
    }

    /// The neutral-white pool array's GPU view — the placeholder bound into
    /// PADDED texture-pool slots (tier > real array count). `None` only
    /// before the first `finalize_gpu_textures` upload, which precedes any
    /// bind-group recreate.
    pub fn pool_placeholder_view(&self) -> Option<&web_sys::GpuTextureView> {
        let entry = self.pool_textures.get(self.neutral_white?)?;
        self.pool
            .array_by_index(entry.array_index)
            .and_then(|a| a.gpu_texture_view.as_ref())
    }

    /// The default filtering sampler — the placeholder bound into PADDED
    /// sampler slots (and pool sampler index 0 from boot).
    pub fn pool_placeholder_sampler(&self) -> Option<&web_sys::GpuSampler> {
        self.samplers.get(self.neutral_sampler?)
    }

    /// Adds an image to the texture pool and returns its key.
    pub fn add_image(
        &mut self,
        image_data: ImageData,
        texture_format: TextureFormat,
        sampler_key: SamplerKey,
        color: TextureColorInfo,
    ) -> Result<TextureKey> {
        let key = self.pool_textures.try_insert_with_key(|key| {
            self.pool.add_image(key, image_data, texture_format, color);
            self.pool
                .entry(key)
                .ok_or(AwsmTextureError::TextureNotFound(key))
        })?;

        // `add_image` always flips the pool-array `gpu_dirty` bit, so
        // a *new* sampler insertion here will get picked up by the
        // standard `finalize_gpu_textures` rebuild path regardless of
        // `sampler_pool_dirty`. We still flip the flag so the
        // bookkeeping stays consistent with `ensure_sampler_in_pool`
        // — and so the rebuild gate is correct even if a future
        // change to `pool.add_image` ever skips the array dirty flag.
        if self.pool_sampler_set.insert(sampler_key) {
            self.sampler_pool_dirty = true;
        }

        self.kick_upload_pipelines(key);

        Ok(key)
    }

    /// Adds a texture the APP writes on the GPU (a compute pass or a texture
    /// copy) and materials sample like any other: same `TextureKey`, same
    /// material texture slots, in the fragment AND the vertex-displacement
    /// hook. Use it for data a simulation produces every frame, such as a
    /// height field.
    ///
    /// It has one mip level and starts zeroed. The format must be both
    /// filterable (materials bind every pool texture as a filterable float)
    /// and storage-capable: `Rgba16float`, `Rgba8unorm` or `Rgba8snorm`. Any
    /// other, or a size the device can't make, is an error here: in the pool
    /// it would break the drawing of every material.
    ///
    /// Allocated by the next `commit_load`; after that,
    /// [`Self::gpu_written_texture`] gives the texture to write into.
    pub fn add_gpu_written(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        format: TextureFormat,
        width: u32,
        height: u32,
        sampler_key: SamplerKey,
    ) -> Result<TextureKey> {
        let max_size = gpu.device.limits().max_texture_dimension_2d();
        if !gpu_written_supported(format, width, height, max_size) {
            return Err(AwsmTextureError::GpuWrittenUnsupported {
                format,
                width,
                height,
                max_size,
            });
        }
        self.add_image(
            ImageData::GpuWritten {
                format,
                width,
                height,
            },
            format,
            sampler_key,
            TextureColorInfo {
                mipmap_kind: awsm_renderer_core::texture::mipmap::MipmapTextureKind::Albedo,
                srgb_to_linear: false,
                premultiplied_alpha: None,
            },
        )
    }

    /// The GPU texture and array layer behind a key from
    /// [`Self::add_gpu_written`]. `None` until the commit after the add has
    /// allocated it, or for a texture the renderer uploaded itself.
    ///
    /// Textures of one size and format share a texture array. Adding another
    /// one reallocates that array: the contents are kept, but the old texture
    /// is destroyed. Fetch this again after any commit that added a GPU-written
    /// texture, and rebuild views and bind groups made from it; using the old
    /// one is a WebGPU validation error.
    pub fn gpu_written_texture(&self, key: TextureKey) -> Option<GpuWrittenTexture<'_>> {
        let entry = self.pool_textures.get(key)?;
        let array = self.pool.array_by_index(entry.array_index)?;
        let layer = entry.layer_index as u32;
        Some(GpuWrittenTexture {
            texture: array.gpu_written_layer(layer)?,
            layer,
        })
    }

    /// Starts, in the background, the helper pipelines the pool's next upload
    /// will need for the image just added (sRGB conversion, mipmap generation
    /// — uncompressed images only). Each is started once.
    ///
    /// The upload itself (`finalize_gpu_textures`, inside `commit_load`)
    /// creates them on first use and waits; on a cold load that was about
    /// 0.2 s spent before the load's pipeline batch could even be issued.
    /// Started here, when the image arrives, they are compiling while the
    /// rest of the scene is still being fetched and decoded.
    ///
    /// Looks only at the array the image landed in, so adding N images costs
    /// N small checks, not a rescan of the pool per image.
    fn kick_upload_pipelines(&mut self, key: TextureKey) {
        let Some(entry) = self.pool_textures.get(key) else {
            return;
        };
        let Some(array) = self.pool.array_by_index(entry.array_index) else {
            return;
        };
        if array.compressed || array.gpu_written {
            return;
        }
        let format = array.format;
        let mut needs = awsm_renderer_core::texture::texture_pool::UploadPipelineNeeds::default();
        if entry.color.srgb_to_linear && !self.kicked_srgb_pipelines.contains(&format) {
            needs.srgb.push(format);
        }
        // Follows the array's layer count so far, as the upload will: the
        // single-layer pipeline after the first image, the array one from
        // the second.
        let mipmap = (format, array.images.len() > 1);
        if array.mipmap
            && array.mipmap_levels() >= 2
            && !self.kicked_mipmap_pipelines.contains(&mipmap)
        {
            needs.mipmap.push(mipmap);
        }
        if needs.srgb.is_empty() && needs.mipmap.is_empty() {
            return;
        }
        self.kicked_srgb_pipelines
            .extend(needs.srgb.iter().copied());
        self.kicked_mipmap_pipelines
            .extend(needs.mipmap.iter().copied());
        needs.compile_in_background(&self.gpu);
    }

    /// Starts, in the background, the helper pipelines an upload of plain
    /// 8-bit RGBA images uses — the format [`Self::add_image_rgba_raw`] and
    /// every decoded PNG / JPEG / WebP goes in as — whether or not one has
    /// been added yet.
    ///
    /// A cold load calls this as it issues its pipeline batch. Content that
    /// uploads such a texture only AFTER the load (a HUD, a marquee, a dynamic
    /// texture, then a second `commit_load`) otherwise meets three pipelines
    /// nobody has compiled, and waits ~0.2 s for them alone at the very end.
    /// They are three small shaders; started here they finish inside the
    /// batch.
    pub(crate) fn kick_default_upload_pipelines(&mut self) {
        let format = TextureFormat::Rgba8unorm;
        let mut needs = awsm_renderer_core::texture::texture_pool::UploadPipelineNeeds {
            srgb: vec![format],
            mipmap: vec![(format, false), (format, true)],
        };
        needs
            .srgb
            .retain(|format| !self.kicked_srgb_pipelines.contains(format));
        needs
            .mipmap
            .retain(|pair| !self.kicked_mipmap_pipelines.contains(pair));
        self.kicked_srgb_pipelines
            .extend(needs.srgb.iter().copied());
        self.kicked_mipmap_pipelines
            .extend(needs.mipmap.iter().copied());
        needs.compile_in_background(&self.gpu);
    }

    /// Adds a texture from raw RGBA8 bytes by packing them through a synchronous
    /// `OffscreenCanvas` → `ImageBitmap` round-trip and inserting via the
    /// standard pool path. Caller is responsible for triggering
    /// `AwsmRenderer::finalize_gpu_textures()` after a batch of additions so
    /// the new bitmaps actually upload to the GPU.
    pub fn add_image_rgba_raw(
        &mut self,
        rgba_bytes: &[u8],
        width: u32,
        height: u32,
        sampler_key: SamplerKey,
        color: TextureColorInfo,
    ) -> Result<TextureKey> {
        use wasm_bindgen::JsCast;
        let expected_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| {
                AwsmTextureError::ImageBitmapCreate(format!(
                    "rgba dims overflow: width={width} height={height}"
                ))
            })?;
        if rgba_bytes.len() != expected_len {
            return Err(AwsmTextureError::ImageBitmapCreate(format!(
                "rgba length mismatch: got {} bytes, want {expected_len} (width={width} height={height})",
                rgba_bytes.len()
            )));
        }

        let canvas = web_sys::OffscreenCanvas::new(width, height)
            .map_err(|e| AwsmTextureError::ImageBitmapCreate(format!("{e:?}")))?;
        let ctx_obj = canvas
            .get_context("2d")
            .map_err(|e| AwsmTextureError::ImageBitmapCreate(format!("get_context: {e:?}")))?
            .ok_or_else(|| {
                AwsmTextureError::ImageBitmapCreate("2d context unavailable".to_string())
            })?;
        let ctx: web_sys::OffscreenCanvasRenderingContext2d = ctx_obj.dyn_into().map_err(|_| {
            AwsmTextureError::ImageBitmapCreate("cast OffscreenCanvas 2d context".to_string())
        })?;

        // Copy the pixels into a JS-owned (non-shared) `Uint8ClampedArray`
        // before building the `ImageData`. A `Clamped<&[u8]>` would hand
        // `ImageData` a view straight over the Wasm memory — and under
        // `crossOriginIsolated` (players enable SharedArrayBuffer for worker
        // threads) that memory IS a SharedArrayBuffer, which `ImageData` rejects
        // ("The provided Uint8ClampedArray value must not be shared").
        // `Uint8ClampedArray::from` copies into a fresh non-shared buffer — the
        // same pattern `renderer-core`'s `create_from_rgba` / `create_color` use.
        let clamped = web_sys::js_sys::Uint8ClampedArray::from(rgba_bytes);
        let image_data =
            web_sys::ImageData::new_with_js_u8_clamped_array_and_sh(&clamped, width, height)
                .map_err(|e| {
                    AwsmTextureError::ImageBitmapCreate(format!("ImageData::new: {e:?}"))
                })?;
        ctx.put_image_data(&image_data, 0, 0)
            .map_err(|e| AwsmTextureError::ImageBitmapCreate(format!("put_image_data: {e:?}")))?;
        let bitmap = canvas
            .transfer_to_image_bitmap()
            .map_err(|e| AwsmTextureError::ImageBitmapCreate(format!("transfer: {e:?}")))?;

        self.add_image(
            ImageData::Bitmap {
                image: bitmap,
                options: None,
            },
            TextureFormat::Rgba8unorm,
            sampler_key,
            color,
        )
    }

    /// Inserts a texture transform and returns its key.
    pub fn insert_texture_transform(
        &mut self,
        transform: &TextureTransform,
    ) -> TextureTransformKey {
        let key = self.texture_transforms.insert(transform.clone());
        let bytes = transform.as_gpu_bytes();
        self.texture_transforms_buffer.update(key, &bytes);
        self.texture_transforms_gpu_dirty = true;
        key
    }
    /// Updates an existing texture transform (CPU mirror + GPU bytes).
    pub fn update_texture_transform(
        &mut self,
        key: TextureTransformKey,
        transform: &TextureTransform,
    ) {
        if let Some(slot) = self.texture_transforms.get_mut(key) {
            *slot = transform.clone();
        }
        let bytes = transform.as_gpu_bytes();
        self.texture_transforms_buffer.update(key, &bytes);
        self.texture_transforms_gpu_dirty = true;
    }

    /// The current CPU-side transform for `key` (the read half of the
    /// read-modify-write an animation track does on one component).
    pub fn get_texture_transform(&self, key: TextureTransformKey) -> Option<&TextureTransform> {
        self.texture_transforms.get(key)
    }

    /// Register (or clear) UV flow for a transform key — `velocity` in UV-units/sec
    /// accumulated onto `base_offset` each frame by [`Self::advance_texture_flows`].
    /// `velocity == [0,0]` clears the flow (and snaps the offset back to base).
    pub fn set_texture_flow(
        &mut self,
        key: TextureTransformKey,
        base_offset: [f32; 2],
        velocity: [f32; 2],
    ) {
        if velocity == [0.0, 0.0] {
            self.texture_flows.remove(key);
            if let Some(t) = self.texture_transforms.get(key).cloned() {
                let mut t = t;
                if t.offset != base_offset {
                    t.offset = base_offset;
                    self.update_texture_transform(key, &t);
                }
            }
            return;
        }
        self.texture_flows.insert(
            key,
            TextureFlow {
                base_offset,
                velocity,
                elapsed: 0.0,
            },
        );
    }

    /// Advance every registered UV flow by `dt` seconds: `offset = base_offset +
    /// velocity * elapsed` (recompute-from-base, no drift), re-uploading the
    /// touched transforms. Called each frame from `update_animations`; a no-op
    /// when nothing flows.
    pub fn advance_texture_flows(&mut self, dt: f32) {
        if self.texture_flows.is_empty() {
            return;
        }
        for (_key, flow) in self.texture_flows.iter_mut() {
            flow.elapsed += dt;
        }
        self.flush_texture_flow_offsets();
    }

    /// Pin every UV flow to an ABSOLUTE elapsed time `t` (instead of integrating
    /// real `dt`): `offset = base_offset + velocity * t`. Used when the renderer's
    /// time source is pinned (`set_frame_time`, §7) so a flow scroll is
    /// **deterministic** for temporal screenshots — re-capturing at the same `t`
    /// yields the same offset. Idempotent; a no-op when nothing flows.
    pub fn set_texture_flows_elapsed(&mut self, t: f32) {
        if self.texture_flows.is_empty() {
            return;
        }
        for (_key, flow) in self.texture_flows.iter_mut() {
            flow.elapsed = t;
        }
        self.flush_texture_flow_offsets();
    }

    /// Recompute every flow's offset from its (already-updated) `elapsed` and
    /// re-upload the touched transforms. Splitting the offset compute from the
    /// `update_texture_transform` (which needs `&mut self`) needs a temporary —
    /// it reuses the pooled `texture_flow_scratch` (`mem::take`, capacity
    /// retained) so an active flow does NOT allocate every frame.
    fn flush_texture_flow_offsets(&mut self) {
        let mut updates = std::mem::take(&mut self.texture_flow_scratch);
        updates.clear();
        updates.extend(self.texture_flows.iter().map(|(key, flow)| {
            (
                key,
                flow_offset(flow.base_offset, flow.velocity, flow.elapsed),
            )
        }));
        for &(key, offset) in &updates {
            if let Some(mut t) = self.texture_transforms.get(key).cloned() {
                t.offset = offset;
                self.update_texture_transform(key, &t);
            }
        }
        self.texture_flow_scratch = updates;
    }

    /// Removes a texture transform.
    pub fn remove_texture_transform(&mut self, key: TextureTransformKey) {
        self.texture_transforms.remove(key);
        self.texture_flows.remove(key);
        self.texture_transforms_buffer.remove(key);
        self.texture_transforms_gpu_dirty = true;
    }

    /// Returns the byte offset for a texture transform.
    pub fn get_texture_transform_offset(&self, key: TextureTransformKey) -> Option<usize> {
        self.texture_transforms_buffer.offset(key)
    }

    /// Returns the slot index for a texture transform.
    pub fn get_texture_transform_slot_index(&self, key: TextureTransformKey) -> Option<usize> {
        self.texture_transforms_buffer.slot_index(key)
    }

    /// Inserts a cubemap texture and returns its key.
    pub fn insert_cubemap(&mut self, texture: web_sys::GpuTexture) -> CubemapTextureKey {
        self.cubemaps.insert(texture)
    }

    /// Removes a cubemap texture, destroying its GPU resource. Returns
    /// whether the key was live. Callers own the ordering — remove a cubemap
    /// only after nothing binds it (e.g. a streamed environment level freeing
    /// its predecessor AFTER the replacement skybox is set).
    pub fn remove_cubemap(&mut self, key: CubemapTextureKey) -> bool {
        match self.cubemaps.remove(key) {
            Some(texture) => {
                texture.destroy();
                true
            }
            None => false,
        }
    }

    /// Returns a cubemap texture by key.
    pub fn get_cubemap(&self, key: CubemapTextureKey) -> Result<&web_sys::GpuTexture> {
        self.cubemaps
            .get(key)
            .ok_or(AwsmTextureError::CubemapTextureNotFound(key))
    }

    async fn write_gpu_texture_pool(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
    ) -> Result<bool> {
        let _maybe_span_guard = if logging.cpu.sub_frame() {
            Some(tracing::span!(tracing::Level::INFO, "Textures GPU write").entered())
        } else {
            None
        };

        self.pool.write_gpu(gpu).await.map_err(|e| e.into())
    }

    /// Writes texture transform data to the GPU if dirty.
    pub fn write_texture_transforms_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        if self.texture_transforms_gpu_dirty {
            let _maybe_span_guard = if logging.cpu.sub_frame() {
                Some(tracing::span!(tracing::Level::INFO, "Texture Transforms GPU write").entered())
            } else {
                None
            };

            let mut resized = false;
            if let Some(new_size) = self.texture_transforms_buffer.take_gpu_needs_resize() {
                let new = gpu.create_buffer(
                    &BufferDescriptor::new(
                        Some("Texture Transforms"),
                        new_size,
                        *TEXTURE_TRANSFORM_BUFFER_USAGE,
                    )
                    .into(),
                )?;
                gpu.replace_buffer(&mut self.texture_transforms_gpu_buffer, new);

                bind_groups.mark_create(BindGroupCreate::TextureTransformsResize);
                resized = true;
            }

            if resized {
                self.texture_transforms_buffer.clear_dirty_ranges();
                gpu.write_buffer(
                    &self.texture_transforms_gpu_buffer,
                    None,
                    self.texture_transforms_buffer.raw_slice(),
                    None,
                    None,
                )?;
            } else {
                let ranges = self.texture_transforms_buffer.take_dirty_ranges();
                self.texture_transforms_uploader.write_dirty_ranges(
                    gpu,
                    &self.texture_transforms_gpu_buffer,
                    self.texture_transforms_buffer.raw_slice().len(),
                    self.texture_transforms_buffer.raw_slice(),
                    &ranges,
                )?;
                self.texture_transforms_buffer.recycle_dirty_ranges(ranges);
            }

            self.texture_transforms_gpu_dirty = false;
        }
        Ok(())
    }

    /// Removes a texture from the pool + slotmap. Returns `true` if the
    /// key existed; `false` if it was already gone. The pool recycles
    /// the freed layer slot for the next matching add — see
    /// [`TexturePool::remove`] for the invariants. Callers are
    /// responsible for ensuring no live material still binds this key
    /// (the renderer doesn't trace texture → material refs).
    pub fn remove(&mut self, key: TextureKey) -> bool {
        if self.pool.remove(key).is_some() {
            self.pool_textures.remove(key);
            true
        } else {
            false
        }
    }

    /// Returns pool entry info for a texture key.
    pub fn get_entry(&self, key: TextureKey) -> Result<&TexturePoolEntryInfo<TextureKey>> {
        self.pool_textures
            .get(key)
            .ok_or(AwsmTextureError::TextureNotFound(key))
    }

    /// Returns a sampler key, inserting if missing.
    pub fn get_sampler_key(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        cache_key: SamplerCacheKey,
    ) -> Result<SamplerKey> {
        if let Some(sampler_key) = self.sampler_cache.get(&cache_key) {
            return Ok(*sampler_key);
        }

        let key = create_sampler_key(
            gpu,
            cache_key.clone(),
            &mut self.samplers,
            &mut self.sampler_cache,
            &mut self.sampler_address_modes,
        )?;
        // Eagerly build the no-aniso twin so the runtime anisotropy switch
        // never has to create GPU objects on the hot toggle path.
        if cache_key.max_anisotropy.is_some_and(|a| a > 1) {
            let mut stripped = cache_key;
            stripped.max_anisotropy = None;
            let twin = if let Some(existing) = self.sampler_cache.get(&stripped) {
                *existing
            } else {
                create_sampler_key(
                    gpu,
                    stripped,
                    &mut self.samplers,
                    &mut self.sampler_cache,
                    &mut self.sampler_address_modes,
                )?
            };
            self.aniso_twin.insert(key, twin);
        }
        Ok(key)
    }

    /// Register `sampler_key` in `pool_sampler_set` if it's not already
    /// there, marking the sampler-pool dirty bit so the next
    /// `finalize_gpu_textures` call rebuilds the texture-pool bind
    /// group + dependent pipeline layouts. Returns `true` when the
    /// insertion was new (and therefore a rebuild is required), `false`
    /// when the sampler was already in the pool.
    ///
    /// `add_image` already inserts the sampler that was passed at upload
    /// time, but a sampler that's only ever bound to a *cache-hit*
    /// texture (the editor's MaterialDef override path resolving a
    /// renderer-gltf-seeded `TextureKey`) wouldn't reach `add_image` —
    /// it'd silently fail `sampler_index` lookup at draw time and the
    /// shader would `SkipTexture` (rendering the material's base-color
    /// factor alone, i.e. pure white for a `[1,1,1,1]` default).
    ///
    /// Call this from any path that binds an existing `TextureKey` to
    /// a new sampler that wasn't previously in the pool, then ensure
    /// `AwsmRenderer::finalize_gpu_textures()` runs at the batch end
    /// — both the editor (`instance_batcher`, `particles_sync`) and
    /// the glTF populate path already do so unconditionally, which is
    /// why this returns `bool` rather than triggering a rebuild
    /// itself: the rebuild is async + expensive and should stay
    /// batched.
    pub fn ensure_sampler_in_pool(&mut self, sampler_key: SamplerKey) -> bool {
        let inserted = self.pool_sampler_set.insert(sampler_key);
        if inserted {
            self.sampler_pool_dirty = true;
        }
        inserted
    }

    /// Consume the sampler-pool dirty bit. `finalize_gpu_textures`
    /// ORs the returned value with the pool-write dirty bit when
    /// deciding whether to rebuild material bind groups + pipeline
    /// layouts.
    pub(crate) fn take_sampler_pool_dirty(&mut self) -> bool {
        std::mem::take(&mut self.sampler_pool_dirty)
    }

    /// Returns a sampler by key. When the runtime anisotropy switch is OFF,
    /// anisotropic samplers resolve to their no-aniso twin (same filters and
    /// address modes, `max_anisotropy` stripped).
    pub fn get_sampler(&self, key: SamplerKey) -> Result<&web_sys::GpuSampler> {
        let key = if self.anisotropy_enabled {
            key
        } else {
            self.aniso_twin.get(key).copied().unwrap_or(key)
        };
        self.samplers
            .get(key)
            .ok_or(AwsmTextureError::SamplerNotFound(key))
    }

    /// Runtime anisotropic-filtering switch. Returns `true` when the value
    /// changed (caller marks `BindGroupCreate::TexturePool` so the pool bind
    /// groups rebind the redirected samplers).
    pub fn set_anisotropy_enabled(&mut self, on: bool) -> bool {
        let changed = self.anisotropy_enabled != on;
        self.anisotropy_enabled = on;
        changed
    }

    pub fn anisotropy_enabled(&self) -> bool {
        self.anisotropy_enabled
    }

    /// Returns cached sampler address modes.
    pub fn sampler_address_modes(
        &self,
        key: SamplerKey,
    ) -> (Option<AddressMode>, Option<AddressMode>) {
        self.sampler_address_modes
            .get(key)
            .copied()
            .unwrap_or((None, None))
    }
}

fn create_sampler_key(
    gpu: &AwsmRendererWebGpu,
    cache_key: SamplerCacheKey,
    samplers: &mut SlotMap<SamplerKey, web_sys::GpuSampler>,
    sampler_cache: &mut HashMap<SamplerCacheKey, SamplerKey>,
    sampler_address_modes: &mut SecondaryMap<
        SamplerKey,
        (Option<AddressMode>, Option<AddressMode>),
    >,
) -> Result<SamplerKey> {
    let descriptor = SamplerDescriptor {
        label: None,
        address_mode_u: cache_key.address_mode_u,
        address_mode_v: cache_key.address_mode_v,
        address_mode_w: cache_key.address_mode_w,
        compare: cache_key.compare,
        lod_min_clamp: cache_key.lod_min_clamp.map(|x| x.into_inner()),
        lod_max_clamp: cache_key.lod_max_clamp.map(|x| x.into_inner()),
        // Guard: anisotropy > 1 with any `nearest` filter is a WebGPU
        // validation error — drop it rather than fail sampler creation
        // (callers can request aniso without re-checking their filter trio).
        max_anisotropy: cache_key
            .max_anisotropy
            .filter(|&a| a > 1 && cache_key.allowed_ansiotropy()),
        mag_filter: cache_key.mag_filter,
        min_filter: cache_key.min_filter,
        mipmap_filter: cache_key.mipmap_filter,
    };

    // tracing::info!("address_mode_u: {address_mode_u:?}, address_mode_v: {address_mode_v:?}, address_mode_w: {address_mode_w:?}, compare: {compare:?}, lod_min_clamp: {lod_min_clamp:?}, lod_max_clamp: {lod_max_clamp:?}, max_anisotropy: {max_anisotropy:?}, mag_filter: {mag_filter:?}, min_filter: {min_filter:?}, mipmap_filter: {mipmap_filter:?}",
    //     address_mode_u = cache_key.address_mode_u,
    //     address_mode_v = cache_key.address_mode_v,
    //     address_mode_w = cache_key.address_mode_w,
    //     compare = cache_key.compare,
    //     lod_min_clamp = cache_key.lod_min_clamp,
    //     lod_max_clamp = cache_key.lod_max_clamp,
    //     max_anisotropy = cache_key.max_anisotropy,
    //     mag_filter = cache_key.mag_filter,
    //     min_filter = cache_key.min_filter,
    //     mipmap_filter = cache_key.mipmap_filter,
    // );

    let sampler = gpu.create_sampler(Some(&descriptor.into()));

    let key = samplers.insert(sampler);
    let address_mode_u = cache_key.address_mode_u;
    let address_mode_v = cache_key.address_mode_v;
    sampler_cache.insert(cache_key, key);
    // Persist the original (U,V) wrap modes so that shader-side helpers can reproduce the
    sampler_address_modes.insert(key, (address_mode_u, address_mode_v));

    Ok(key)
}

// `TextureKey`, `TextureTransformKey`, `SamplerKey` moved to
// `awsm-renderer-core::keys` so the `awsm-renderer-materials` crate can reference
// them without depending on `awsm-renderer`. Re-exported here for backward
// compat with existing callers that import via `awsm_renderer`.
pub use awsm_renderer_core::keys::{SamplerKey, TextureKey, TextureTransformKey};

impl awsm_renderer_materials::TextureContext for Textures {
    fn neutral_texture(
        &self,
        kind: awsm_renderer_materials::NeutralTexture,
    ) -> Option<(
        &awsm_renderer_core::texture::texture_pool::TexturePoolArray<TextureKey>,
        &TexturePoolEntryInfo<TextureKey>,
        u32,
    )> {
        let key = match kind {
            awsm_renderer_materials::NeutralTexture::White => self.neutral_white?,
            awsm_renderer_materials::NeutralTexture::FlatNormal => self.neutral_flat_normal?,
        };
        let entry = self.pool_textures.get(key)?;
        let array = self.pool.array_by_index(entry.array_index)?;
        let sampler_index = self.pool_sampler_set.get_index_of(&self.neutral_sampler?)? as u32;
        Some((array, entry, sampler_index))
    }

    fn pool_array_by_index(
        &self,
        index: usize,
    ) -> Option<&awsm_renderer_core::texture::texture_pool::TexturePoolArray<TextureKey>> {
        self.pool.array_by_index(index)
    }

    fn texture_entry(&self, key: TextureKey) -> Option<&TexturePoolEntryInfo<TextureKey>> {
        self.pool_textures.get(key)
    }

    fn sampler_index(&self, key: SamplerKey) -> Option<u32> {
        self.pool_sampler_set.get_index_of(&key).map(|i| i as u32)
    }

    fn sampler_address_modes(&self, key: SamplerKey) -> (Option<AddressMode>, Option<AddressMode>) {
        self.sampler_address_modes
            .get(key)
            .copied()
            .unwrap_or((None, None))
    }

    fn texture_transform_offset(&self, key: TextureTransformKey) -> Option<usize> {
        self.get_texture_transform_offset(key)
    }

    fn texture_transform_identity_offset(&self) -> usize {
        self.texture_transform_identity_offset
    }
}

new_key_type! {
    /// Opaque key for cubemap textures.
    pub struct CubemapTextureKey;
}

/// Result type for texture operations.
pub type Result<T> = std::result::Result<T, AwsmTextureError>;

/// Texture-related errors.
#[derive(Error, Debug)]
pub enum AwsmTextureError {
    #[error("[texture] {0:?}")]
    Core(#[from] AwsmCoreError),

    #[error("[texture] pool failure")]
    Pool,

    #[error("[texture] a GPU-written texture must be rgba16float, rgba8unorm or rgba8snorm, 1 to {max_size} pixels a side; got {format:?}, {width}x{height}")]
    GpuWrittenUnsupported {
        format: TextureFormat,
        width: u32,
        height: u32,
        max_size: u32,
    },

    #[error("[texture] sampler not found: {0:?}")]
    SamplerNotFound(SamplerKey),

    #[error("[texture] texture not found: {0:?}")]
    TextureNotFound(TextureKey),

    #[error("[texture] subemap texture not found: {0:?}")]
    CubemapTextureNotFound(CubemapTextureKey),

    #[error("[texture] no clamp sampler found in mega-texture")]
    NoClampSamplerInMegaTexture,

    #[error("[texture] runtime image bitmap creation failed: {0}")]
    ImageBitmapCreate(String),
}
