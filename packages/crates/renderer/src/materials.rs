//! Material storage + GPU upload management.
//!
//! Material **shading models** (PBR / Unlit / Toon, the `MaterialShader`
//! trait, the WGSL fragments) live in the sibling `awsm-renderer-materials` crate and
//! are re-exported here for back-compat. This module owns the renderer-side
//! `Materials` slotmap manager, the per-material `MaterialKey`, the GPU
//! storage buffer, and the `Material` sum type the slotmap stores.

use std::sync::LazyLock;

use awsm_renderer_core::{
    buffers::{BufferDescriptor, BufferUsage},
    error::AwsmCoreError,
    renderer::AwsmRendererWebGpu,
};
use awsm_renderer_materials::MaterialShader;
use slotmap::{new_key_type, SecondaryMap, SlotMap};
use thiserror::Error;

use crate::{
    bind_groups::{AwsmBindGroupError, BindGroupCreate, BindGroups},
    buffer::dynamic_storage::DynamicStorageBuffer,
    textures::{AwsmTextureError, Textures},
    transparency::Transparency,
    AwsmRenderer, AwsmRendererLogging,
};

// Re-export the material types from `awsm-renderer-materials` so consumers can keep
// using `crate::materials::*` paths.
pub use awsm_renderer_materials::{
    MaterialAlphaMode, MaterialShaderId, MaterialTexture, TextureContext,
};

/// PBR material parameters — re-exported from `awsm-renderer-materials`.
pub mod pbr {
    pub use awsm_renderer_materials::pbr::*;
}

/// Unlit material parameters — re-exported from `awsm-renderer-materials`.
pub mod unlit {
    pub use awsm_renderer_materials::unlit::*;
}

/// Toon material parameters — re-exported from `awsm-renderer-materials`.
pub mod toon {
    pub use awsm_renderer_materials::toon::*;
}

/// FlipBook (sprite-sheet) material parameters — re-exported from
/// `awsm-renderer-materials`. The upstream module is itself gated by the
/// `flipbook` Cargo feature on `awsm-renderer-materials` (default-on); since
/// this crate depends on `awsm-renderer-materials` with default features, the
/// re-export is always available here.
pub mod flipbook {
    pub use awsm_renderer_materials::flipbook::*;
}

/// Storage-buffer writer helpers — re-exported from `awsm-renderer-materials`.
pub mod writer {
    pub use awsm_renderer_materials::writer::*;
}

use awsm_renderer_core::keys::{TextureKey, TextureTransformKey};
use awsm_renderer_materials::{
    dynamic::{DynamicMaterial, DynamicTextureBinding},
    flipbook::FlipBookMaterial,
    pbr::PbrMaterial,
    toon::ToonMaterial,
    unlit::UnlitMaterial,
};

/// See [`Materials::forward_pipeline_traits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ForwardPipelineTraits {
    shader_id: MaterialShaderId,
    pbr_features: u32,
    transparent: bool,
    writes_depth: bool,
    tangents: bool,
}

/// What a change of material means for a pipeline that was made for the old one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForwardPipelineChange {
    /// It still draws the mesh right. Also when the new material no longer reads
    /// the tangent: the pipeline then samples a flat normal map.
    None,
    /// It draws the mesh, but without the new normal map.
    GainsTangents,
    /// It can't draw the mesh any more.
    Other,
}

impl ForwardPipelineTraits {
    pub(crate) fn change(before: Option<Self>, after: Option<Self>) -> ForwardPipelineChange {
        match (before, after) {
            (Some(before), Some(after))
                if after
                    == (Self {
                        tangents: after.tangents,
                        ..before
                    }) =>
            {
                if after.tangents && !before.tangents {
                    ForwardPipelineChange::GainsTangents
                } else {
                    ForwardPipelineChange::None
                }
            }
            _ => ForwardPipelineChange::Other,
        }
    }
}

impl AwsmRenderer {
    /// Updates a material in place.
    pub fn update_material(&mut self, key: MaterialKey, f: impl FnMut(&mut Material)) {
        let before = self.materials.forward_pipeline_traits(key);
        let temporal_changed = self.materials.update(
            key,
            &self.textures,
            &self.dynamic_materials,
            &self.extras_pool,
            f,
        );
        // A user edit may have changed the material's derived feature-set
        // (e.g. added a normal map) → its variant bucket may differ. Flag
        // the reconcile pass to re-resolve on the next frame.
        self.materials.mark_variants_dirty();
        // Forward path: the edit changed what its meshes' pipelines were made
        // for. Never on a plain parameter edit.
        let change =
            ForwardPipelineTraits::change(before, self.materials.forward_pipeline_traits(key));
        if before.is_some() && change != ForwardPipelineChange::None {
            let users: Vec<_> = self
                .meshes
                .iter()
                .filter(|(_, mesh)| mesh.material_key == key)
                .map(|(mesh_key, _)| mesh_key)
                .collect();
            for mesh_key in users {
                self.apply_forward_pipeline_change(mesh_key, change);
            }
        }
        // Its TAA temporal class changed (e.g. moved to a re-registered
        // custom material whose WGSL now reads the clock): the users' mesh
        // meta carries the flag. Rare; never on a plain parameter edit.
        if temporal_changed {
            if let Err(err) = self.refresh_temporal_meta(&[key]) {
                tracing::warn!("material temporal: mesh meta refresh failed: {err:?}");
            }
        }
    }

    /// Sets how TAA treats the material's colour over time (see
    /// [`MaterialTemporal`]; `Auto` by default). Refreshes the mesh meta of
    /// every mesh using it when its resolved class changes. No effect (and
    /// nothing read) without TAA.
    pub fn set_material_temporal(
        &mut self,
        key: MaterialKey,
        temporal: MaterialTemporal,
    ) -> crate::error::Result<()> {
        if !self
            .materials
            .set_temporal(key, temporal, &self.dynamic_materials)
        {
            return Ok(());
        }
        self.refresh_temporal_meta(&[key])
    }

    /// Sets what `MaterialTemporal::Auto` resolves to for every instance of
    /// the custom material `shader_id` (its authored default; `Auto` =
    /// stable, whatever its WGSL reads, since 0.46.8). Refreshes the mesh meta of the
    /// meshes whose class changed. No effect without TAA.
    pub fn set_custom_material_temporal(
        &mut self,
        shader_id: MaterialShaderId,
        temporal: MaterialTemporal,
    ) -> crate::error::Result<()> {
        let changed =
            self.materials
                .set_custom_temporal(shader_id, temporal, &self.dynamic_materials);
        if changed.is_empty() {
            return Ok(());
        }
        self.refresh_temporal_meta(&changed)
    }

    /// TAA (03 §5.2): resolves every material an animation clip drives
    /// (built-in factors, texture transforms, custom uniforms; per instance or
    /// asset-wide) to `MaterialTemporal::Reactive`, unless the material or
    /// its registration was set explicitly. An animated factor changes the
    /// colour of a still surface, which no motion vector explains. Call it
    /// with each clip before inserting it (the scene loader and the editor
    /// do). Sticky: removing the clip later leaves the materials reactive.
    /// No effect without TAA beyond the flag.
    ///
    /// Every target is marked before any mesh meta is rewritten, so a mesh
    /// that cannot be refreshed never leaves a later target unmarked. During
    /// a load the meshes are bound but not yet wired to their geometry; their
    /// meta is written at the commit, from the class set here.
    #[cfg(feature = "animation")]
    pub fn mark_animated_materials_reactive(
        &mut self,
        group: &crate::animation::AnimationClipGroup,
    ) -> crate::error::Result<()> {
        use crate::animation::AnimationTarget;
        let targets: Vec<AnimatedMaterialTarget> = group
            .channels
            .iter()
            .filter_map(|channel| match channel.target {
                AnimationTarget::BuiltinParam { material, .. }
                | AnimationTarget::TextureUv { material, .. }
                | AnimationTarget::Uniform { material, .. } => {
                    Some(AnimatedMaterialTarget::Material(material))
                }
                AnimationTarget::SharedUniform { shader, .. } => {
                    Some(AnimatedMaterialTarget::Shader(shader))
                }
                _ => None,
            })
            .collect();
        mark_targets_reactive(self, &targets)
    }

    /// Rewrites the mesh meta of every mesh using one of `materials`. A mesh
    /// not yet wired to its geometry (bound during a load) is skipped: its
    /// meta is written when the commit wires it, from the materials' current
    /// class. Any other failure does not stop the rest; the first is
    /// returned.
    fn refresh_temporal_meta(&mut self, materials: &[MaterialKey]) -> crate::error::Result<()> {
        let users: Vec<(crate::meshes::MeshKey, bool)> = self
            .meshes
            .iter()
            .filter(|(_, mesh)| materials.contains(&mesh.material_key))
            .map(|(mesh_key, _)| (mesh_key, self.meshes.is_wired(mesh_key)))
            .collect();
        let (not_wired, first_err) = refresh_each(users, |mesh_key| {
            self.meshes
                .refresh_meta_for_mesh_public(mesh_key, &self.materials, &self.transforms)
        });
        if not_wired > 0 {
            tracing::debug!(
                "material temporal: {not_wired} mesh(es) not wired to their geometry yet; \
                 their meta is written at the commit"
            );
        }
        first_err.map_or(Ok(()), |err| Err(err.into()))
    }

    /// Removes a material and frees its slot in the materials storage
    /// buffer. Callers must ensure no live mesh still references `key`
    /// (e.g. tear down meshes first). Returns `true` if the material
    /// existed; `false` if it was already gone.
    pub fn remove_material(&mut self, key: MaterialKey) -> bool {
        self.remove_material_inner(key, true)
    }

    /// Like [`remove_material`] but does NOT reclaim the material's pooled
    /// **textures** (it still reclaims its texture-transforms). Used by the
    /// editor's RE-MATERIALIZE teardown: a kind/material edit tears the old
    /// material down and immediately rebuilds, and the rebuild re-references the
    /// SAME textures **by key** (they're owned by the editor's session texture
    /// cache, keyed by asset id — not by the material). Reclaiming them here would
    /// free a `TextureKey` the rebuild then resolves on the cache-hit path and
    /// reads as absent (`texture_entry` → None) → the mesh renders untextured.
    /// Transforms ARE reclaimed (recreated fresh each build, not cache-owned).
    /// Actual node deletion uses [`remove_material`] (full reclaim — the glTF
    /// import/delete leak fix).
    pub fn remove_material_keep_textures(&mut self, key: MaterialKey) -> bool {
        self.remove_material_inner(key, false)
    }

    fn remove_material_inner(&mut self, key: MaterialKey, reclaim_textures: bool) -> bool {
        // Texture-leak fix: reclaim this material's pooled GPU textures + their
        // texture-transforms when NO OTHER live material still references them.
        // Imported-model textures were never freed (`remove_texture` was dead
        // code) → unbounded GPU-texture growth under model import/delete churn,
        // an "aw snap" contributor. A scan-on-remove (rather than refcounting the
        // insert path) keeps every insert site untouched, and freeing only
        // unreferenced keys is dangle-free — a texture shared by another live
        // material is kept. `reclaim_textures = false` keeps the textures (the
        // editor re-materialize case — see `remove_material_keep_textures`).
        let handles = self
            .materials
            .get(key)
            .map(|m| m.texture_handles())
            .unwrap_or_default();
        let removed = self.materials.remove(key);
        if removed && !handles.is_empty() {
            let mut live_tex: std::collections::HashSet<TextureKey> =
                std::collections::HashSet::new();
            let mut live_tt: std::collections::HashSet<TextureTransformKey> =
                std::collections::HashSet::new();
            for (_, m) in self.materials.iter() {
                for (tk, ttk) in m.texture_handles() {
                    live_tex.insert(tk);
                    if let Some(tt) = ttk {
                        live_tt.insert(tt);
                    }
                }
            }
            for (tk, ttk) in handles {
                if reclaim_textures && !live_tex.contains(&tk) {
                    self.textures.remove(tk);
                }
                if let Some(tt) = ttk {
                    if !live_tt.contains(&tt) {
                        self.textures.remove_texture_transform(tt);
                    }
                }
            }
        }
        removed
    }
}

/// Material variants supported by the renderer.
#[derive(Debug, Clone)]
pub enum Material {
    Pbr(Box<PbrMaterial>),
    Unlit(UnlitMaterial),
    Toon(Box<ToonMaterial>),
    /// Sprite-sheet flipbook. See [`awsm_renderer_materials::flipbook`] for
    /// authoring + WGSL semantics.
    FlipBook(Box<FlipBookMaterial>),
    /// Runtime-registered custom material. Backed by the generic
    /// [`DynamicMaterial`] interpreter — see
    /// [`crate::dynamic_materials`] for the registration API and the
    /// WGSL author contract.
    Custom(Box<DynamicMaterial>),
}

impl Material {
    /// Returns the shader-id of this material — the load-bearing
    /// dispatch key for the opaque compute pass. Pipelines are cached
    /// per `(MsaaConfig, mipmaps, shader_id)` so a PBR mesh and a
    /// Toon mesh in the same frame route to distinct, specialized
    /// pipelines instead of one fat shader with a runtime branch.
    pub fn shader_id(&self) -> MaterialShaderId {
        match self {
            Material::Pbr(_) => MaterialShaderId::PBR,
            Material::Unlit(_) => MaterialShaderId::UNLIT,
            Material::Toon(_) => MaterialShaderId::TOON,
            Material::FlipBook(_) => MaterialShaderId::FLIPBOOK,
            Material::Custom(m) => m.shader_id,
        }
    }

    /// Every `(texture, optional texture-transform)` handle this material
    /// references — across all PBR slots incl. KHR extensions, Unlit/Toon,
    /// the FlipBook atlas, and Custom (dynamic) pooled bindings.
    ///
    /// Used by [`crate::AwsmRenderer::remove_material`] to reclaim a deleted
    /// material's pooled GPU textures (the texture-leak fix). The SAME enumerator
    /// gates both the freed set and the "still-referenced by another live
    /// material" scan, so the two can never disagree: under-enumerating a slot
    /// would merely leak it (safe), never free a still-referenced texture.
    pub fn texture_handles(&self) -> Vec<(TextureKey, Option<TextureTransformKey>)> {
        fn push(
            out: &mut Vec<(TextureKey, Option<TextureTransformKey>)>,
            t: &Option<MaterialTexture>,
        ) {
            if let Some(t) = t {
                out.push((t.key, t.transform_key));
            }
        }
        let mut out = Vec::new();
        match self {
            Material::Pbr(m) => {
                push(&mut out, &m.base_color_tex);
                push(&mut out, &m.metallic_roughness_tex);
                push(&mut out, &m.normal_tex);
                push(&mut out, &m.occlusion_tex);
                push(&mut out, &m.emissive_tex);
                if let Some(x) = &m.specular {
                    push(&mut out, &x.tex);
                    push(&mut out, &x.color_tex);
                }
                if let Some(x) = &m.transmission {
                    push(&mut out, &x.tex);
                }
                if let Some(x) = &m.diffuse_transmission {
                    push(&mut out, &x.tex);
                    push(&mut out, &x.color_tex);
                }
                if let Some(x) = &m.volume {
                    push(&mut out, &x.thickness_tex);
                }
                if let Some(x) = &m.clearcoat {
                    push(&mut out, &x.tex);
                    push(&mut out, &x.roughness_tex);
                    push(&mut out, &x.normal_tex);
                }
                if let Some(x) = &m.sheen {
                    push(&mut out, &x.roughness_tex);
                    push(&mut out, &x.color_tex);
                }
                if let Some(x) = &m.anisotropy {
                    push(&mut out, &x.tex);
                }
                if let Some(x) = &m.iridescence {
                    push(&mut out, &x.tex);
                    push(&mut out, &x.thickness_tex);
                }
            }
            Material::Unlit(m) => {
                push(&mut out, &m.base_color_tex);
                push(&mut out, &m.emissive_tex);
            }
            Material::Toon(m) => {
                push(&mut out, &m.base_color_tex);
                push(&mut out, &m.emissive_tex);
            }
            Material::FlipBook(m) => {
                push(&mut out, &m.atlas_tex);
            }
            Material::Custom(m) => {
                for binding in m.textures.iter().flatten() {
                    let DynamicTextureBinding::Pooled { texture, .. } = binding;
                    out.push((*texture, None));
                }
            }
        }
        out
    }

    /// Returns true if the material renders in the transparency pass.
    pub fn is_transparency_pass(&self) -> bool {
        match self {
            Material::Pbr(m) => MaterialShader::is_transparency_pass(m.as_ref()),
            Material::Unlit(m) => MaterialShader::is_transparency_pass(m),
            Material::Toon(m) => MaterialShader::is_transparency_pass(m.as_ref()),
            Material::FlipBook(m) => MaterialShader::is_transparency_pass(m.as_ref()),
            // Dynamic instances snapshot the registration's `alpha_mode` at
            // construction time (`DynamicMaterial::alpha_mode`). MASK is NOT
            // transparency — like built-in PBR (step A), a custom MASK material
            // is alpha-tested OPAQUE: its MAIN WGSL shades in the opaque compute
            // (OpaqueShadingOutput contract) and its 2nd alpha-only WGSL discards
            // cutouts in the masked visibility raster. Only BLEND routes to the
            // forward transparent pass.
            Material::Custom(m) => {
                matches!(
                    m.alpha_mode,
                    awsm_renderer_materials::MaterialAlphaMode::Blend
                )
            }
        }
    }

    /// Whether the material's shading reads the tangent: for a normal map, for
    /// anisotropy, or because its author's code may.
    pub fn reads_tangents(&self) -> bool {
        match self {
            Material::Pbr(m) => {
                m.normal_tex.is_some()
                    || m.anisotropy.is_some()
                    || m.clearcoat
                        .as_ref()
                        .is_some_and(|clearcoat| clearcoat.normal_tex.is_some())
                    || m.secondary_maps
                        .as_ref()
                        .is_some_and(|detail| detail.normal_tex.is_some())
            }
            Material::Unlit(_) | Material::Toon(_) | Material::FlipBook(_) => false,
            Material::Custom(_) => true,
        }
    }

    /// Returns the alpha mask cutoff if applicable.
    pub fn alpha_mask(&self) -> Option<f32> {
        match self {
            Material::Pbr(m) => m.alpha_cutoff(),
            Material::Unlit(m) => m.alpha_cutoff(),
            Material::Toon(m) => m.alpha_cutoff(),
            Material::FlipBook(m) => m.alpha_cutoff(),
            Material::Custom(m) => match m.alpha_mode {
                awsm_renderer_materials::MaterialAlphaMode::Mask { cutoff } => Some(cutoff),
                _ => None,
            },
        }
    }

    /// Returns true if the material is flagged as double-sided. Callers
    /// that build a `Mesh` from a `MaterialKey` use this to propagate the
    /// flag onto `Mesh::double_sided`, which is what actually drives
    /// `cull_mode` at pipeline-build time.
    pub fn double_sided(&self) -> bool {
        match self {
            Material::Pbr(m) => m.double_sided(),
            Material::Unlit(m) => m.double_sided(),
            Material::Toon(m) => m.double_sided(),
            Material::FlipBook(m) => m.double_sided(),
            Material::Custom(m) => m.double_sided,
        }
    }

    /// Returns true if the material implements
    /// `KHR_materials_transmission` (transmission factor > 0 or a
    /// transmission texture). Used by the transparent pipeline
    /// builder to flip on depth-write — transmissive surfaces want
    /// a single front-face fragment per pixel (so back-face refraction
    /// doesn't double-composite over front-face refraction and wipe
    /// the silhouette), while pure alpha-blend transparents want
    /// depth-write off so layered alpha (smoke through dome) composes
    /// correctly. Only PBR currently exposes the extension.
    pub fn has_transmission(&self) -> bool {
        match self {
            Material::Pbr(m) => m.has_transmission(),
            Material::Unlit(_) | Material::Toon(_) => false,
            Material::FlipBook(_) => false,
            // Dynamic materials cannot opt into KHR_materials_transmission.
            // Reasoning: transmission samples the pre-blit opaque
            // target, which the dynamic-material wrapper intentionally
            // doesn't expose (the `frag_pos: vec4<f32>` + `Camera` args
            // that `sample_transmission_background(...)` needs aren't on
            // `TransparentShadingInput`). Materials that need refractive
            // sampling promote to first-party PBR.
            Material::Custom(_) => false,
        }
    }

    /// Returns the packed uniform buffer data for the material.
    ///
    /// `dynamic_ctx` is only consulted for [`Material::Custom`]
    /// instances; first-party variants take the simpler
    /// [`TextureContext`]-only path.
    pub fn uniform_buffer_data(
        &self,
        ctx: &dyn TextureContext,
        dynamic_ctx: &dyn awsm_renderer_materials::dynamic::DynamicMaterialContext,
    ) -> Vec<u8> {
        let mut data = Vec::with_capacity(256);
        match self {
            Material::Pbr(m) => {
                MaterialShader::write_uniform_buffer(m.as_ref(), ctx, &mut data);
            }
            Material::Unlit(m) => {
                MaterialShader::write_uniform_buffer(m, ctx, &mut data);
            }
            Material::Toon(m) => {
                MaterialShader::write_uniform_buffer(m.as_ref(), ctx, &mut data);
            }
            Material::FlipBook(m) => {
                MaterialShader::write_uniform_buffer(m.as_ref(), ctx, &mut data);
            }
            Material::Custom(m) => {
                // Dynamic materials walk the registry's layout via the
                // context (DynamicMaterialContext). See
                // crates/materials/src/dynamic.rs.
                m.write_uniform_buffer_with_layout(dynamic_ctx, &mut data);
            }
        }
        data
    }
}

/// How TAA treats a material's colour over time (plan 03 §5.2).
///
/// Colour that changes on a still surface (UV flow, flipbooks, animated
/// emissive, custom shaders reading time) has no motion vector that explains
/// it, so the resolve must not trust its history: `Reactive` writes
/// `reactive = k_material` (`TaaTuning::reactive_material`) for the
/// material's opaque pixels. Transparent materials are reactive by their
/// alpha regardless. No effect without TAA.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MaterialTemporal {
    /// `Reactive` for flipbook materials, and for custom materials whose
    /// registration's default says so
    /// (`AwsmRenderer::set_custom_material_temporal`); `Stable` otherwise,
    /// including custom materials that read the frame clock (reactive
    /// before 0.46.8: it silently cost them most of their anti-aliasing).
    /// (The scene loader resolves UV flow to `Reactive`.)
    #[default]
    Auto,
    /// The colour is stable over time: TAA accumulates it normally.
    Stable,
    /// The colour changes over time: TAA distrusts its history.
    Reactive,
}

const INITIAL_SIZE: usize = 8192; //Why not
static BUFFER_USAGE: LazyLock<BufferUsage> =
    LazyLock::new(|| BufferUsage::new().with_copy_dst().with_storage());

/// Material storage and GPU buffer manager.
pub struct Materials {
    pub(crate) gpu_buffer: web_sys::GpuBuffer,
    lookup: SlotMap<MaterialKey, Material>,
    buffer: DynamicStorageBuffer<MaterialKey>,
    gpu_dirty: bool,
    /// Per-material override for the payload's first u32 (the
    /// `shader_id`). The specialize-only design routes an opaque PBR/Toon
    /// material to a per-feature-set *variant* bucket whose id is
    /// registry-allocated; that variant id — not the canonical
    /// `Material::shader_id()` — is what `material_classify` routes on and
    /// what the variant's opaque pipeline guards against. The
    /// `AwsmRenderer` variant-reconcile pass resolves each material's
    /// variant and records it here; [`Self::update`] patches the first 4
    /// payload bytes with it, and [`Self::shader_id`] returns it for
    /// pipeline selection. Absent → the material uses its canonical id
    /// (Unlit/Flipbook/Custom/unreconciled).
    resolved_shader_id: SecondaryMap<MaterialKey, MaterialShaderId>,
    /// Set when a material that may need (re)routing to a feature-set
    /// variant enters or is edited; cleared by the renderer's reconcile
    /// pass. Starts `true` so the first frame reconciles.
    variants_dirty: bool,
    /// Membership set of the material keys that render in the transparency
    /// pass (Blend/Mask/transmission), kept in sync on insert/update/remove.
    /// Read by [`Self::is_transparency_pass`].
    transparency_pass_keys: SecondaryMap<MaterialKey, ()>,
    /// The renderer was built with
    /// [`OpaquePath::Forward`](crate::features::OpaquePath::Forward).
    forward_opaque: bool,
    transparency: Transparency,
    /// Per-material TAA temporal override (absent = `Auto`).
    temporal: SecondaryMap<MaterialKey, MaterialTemporal>,
    /// Membership set of the materials that resolve to reactive (see
    /// [`MaterialTemporal`]); read by the mesh meta packer and the TAA
    /// reactive seed's per-frame gate.
    temporal_reactive_keys: SecondaryMap<MaterialKey, ()>,
    /// Per custom material (registration) default for its instances' `Auto`
    /// (`AwsmRenderer::set_custom_material_temporal`).
    custom_temporal: std::collections::HashMap<MaterialShaderId, MaterialTemporal>,
    /// Custom materials with a vertex hook (`wgsl_vertex`): their surface
    /// moves with more than the node's matrix. Read by the mesh meta packer
    /// for TAA's prep-pass fallback (03 §2.4: such meshes get the rigid
    /// motion only and are marked reactive).
    vertex_hook_keys: SecondaryMap<MaterialKey, ()>,
    uploader: crate::buffer::mapped_uploader::MappedUploader,
    /// Sticky: set to true the first time a material implementing
    /// `KHR_materials_transmission` enters the registry, and never
    /// reset. Drives the lazy-allocation of the opaque
    /// render-texture mip chain — when this is `false`, the opaque
    /// texture is allocated with `mip_level_count = 1` (the only
    /// mip the opaque pass actually writes), saving ~33% of its
    /// allocation size. Goes true → triggers a one-time texture
    /// reallocation with the full chain next time
    /// `RenderTextures::views` runs.
    has_seen_transmission: bool,
    /// Live count of alpha-tested (glTF `MASK`) materials per built-in
    /// family. See [`MaskedBuiltinCounts`].
    masked_builtin: MaskedBuiltinCounts,
    /// Set when the set of buckets something shades through may have GROWN:
    /// an opaque-routed material entered, or an edit moved one to another
    /// family or into the opaque pass. Such a material's bucket may have no
    /// kernel yet (kernels are compiled only for buckets in use — see
    /// `AwsmRenderer::buckets_wanting_kernel`). Every ensure pass clears it;
    /// between commits the render loop reads it to compile what is missing
    /// (`AwsmRenderer::kick_missing_kernels`).
    kernel_demand_dirty: bool,
}

/// The built-in material families that have a masked (alpha-tested) geometry
/// and shadow variant, in the fixed order [`MaskedBuiltinCounts`] indexes them.
pub(crate) const MASKED_BUILTIN_FAMILIES: [(
    MaterialShaderId,
    crate::dynamic_materials::ShadingBase,
); 4] = [
    (
        MaterialShaderId::PBR,
        crate::dynamic_materials::ShadingBase::Pbr,
    ),
    (
        MaterialShaderId::UNLIT,
        crate::dynamic_materials::ShadingBase::Unlit,
    ),
    (
        MaterialShaderId::TOON,
        crate::dynamic_materials::ShadingBase::Toon,
    ),
    (
        MaterialShaderId::FLIPBOOK,
        crate::dynamic_materials::ShadingBase::Flipbook,
    ),
];

/// How many live materials of each built-in family are alpha-tested right now.
///
/// The masked geometry / masked shadow pipelines are compiled per family, and
/// only for the families that need them (a scene with no cutout compiles
/// none). This is what says which families those are, exactly and in O(1):
/// the commit reads it (`finalize_gpu_textures`), and so does the render
/// loop's lazy compile for a material that turns alpha-tested between commits
/// (`kick_masked_variants_compile`). Kept in step by every path that can
/// change a material — insert, update, remove.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MaskedBuiltinCounts([u32; 4]);

impl MaskedBuiltinCounts {
    /// The counter slot `material` occupies: `Some` only for an alpha-tested
    /// material of a built-in family (custom materials carry their own
    /// alpha-only WGSL and are compiled by their own path).
    fn slot(material: &Material) -> Option<usize> {
        material.alpha_mask()?;
        match material {
            Material::Pbr(_) => Some(0),
            Material::Unlit(_) => Some(1),
            Material::Toon(_) => Some(2),
            Material::FlipBook(_) => Some(3),
            Material::Custom(_) => None,
        }
    }

    fn add(&mut self, slot: Option<usize>) {
        if let Some(slot) = slot {
            self.0[slot] += 1;
        }
    }

    fn sub(&mut self, slot: Option<usize>) {
        if let Some(slot) = slot {
            self.0[slot] = self.0[slot].saturating_sub(1);
        }
    }

    /// A material moved from `was` to `is` (an in-place edit).
    fn moved(&mut self, was: Option<usize>, is: Option<usize>) {
        if was != is {
            self.sub(was);
            self.add(is);
        }
    }

    /// The families with at least one alpha-tested material.
    pub(crate) fn families(
        &self,
    ) -> impl Iterator<Item = (MaterialShaderId, crate::dynamic_materials::ShadingBase)> + '_ {
        MASKED_BUILTIN_FAMILIES
            .iter()
            .zip(self.0.iter())
            .filter(|(_, count)| **count > 0)
            .map(|(family, _)| *family)
    }

    /// True when no built-in material is alpha-tested.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.iter().all(|count| *count == 0)
    }
}

impl Materials {
    /// Number of live materials (observability / leak checks).
    pub fn len(&self) -> usize {
        self.lookup.len()
    }

    /// True when no materials exist.
    pub fn is_empty(&self) -> bool {
        self.lookup.is_empty()
    }

    /// Creates material storage and GPU buffers.
    pub fn new(
        gpu: &AwsmRendererWebGpu,
        forward_opaque: bool,
        transparency: Transparency,
    ) -> Result<Self> {
        let gpu_buffer = gpu.create_buffer(
            &BufferDescriptor::new(Some("Materials"), INITIAL_SIZE, *BUFFER_USAGE).into(),
        )?;

        let buffer = DynamicStorageBuffer::new(INITIAL_SIZE, Some("Materials".to_string()));

        Ok(Materials {
            lookup: SlotMap::with_key(),
            gpu_buffer,
            buffer,
            gpu_dirty: true,
            resolved_shader_id: SecondaryMap::new(),
            variants_dirty: true,
            transparency_pass_keys: SecondaryMap::new(),
            forward_opaque,
            transparency,
            temporal: SecondaryMap::new(),
            temporal_reactive_keys: SecondaryMap::new(),
            vertex_hook_keys: SecondaryMap::new(),
            custom_temporal: std::collections::HashMap::new(),
            uploader: crate::buffer::mapped_uploader::MappedUploader::new("Materials"),
            has_seen_transmission: false,
            masked_builtin: MaskedBuiltinCounts::default(),
            kernel_demand_dirty: false,
        })
    }

    /// Has any material implementing `KHR_materials_transmission`
    /// entered the registry during this session? Sticky-true; used by
    /// `RenderTextures::views` to lazily grow the opaque mip chain
    /// from `mip_level_count = 1` to the full
    /// `floor(log2(max(W,H))) + 1`. Scenes that never insert a
    /// transmissive material pay 0 for the mip-chain GPU storage
    /// (~33% of the opaque texture size, a few MB on mobile / 10–20
    /// MB on desktop).
    pub fn has_seen_transmission(&self) -> bool {
        self.has_seen_transmission
    }

    /// See the `kernel_demand_dirty` field.
    pub(crate) fn kernel_demand_dirty(&self) -> bool {
        self.kernel_demand_dirty
    }

    /// Clears the `kernel_demand_dirty` flag — an ensure pass is about to
    /// compile whatever the live materials shade through.
    pub(crate) fn clear_kernel_demand_dirty(&mut self) {
        self.kernel_demand_dirty = false;
    }

    /// Which built-in families have an alpha-tested material right now — the
    /// families whose masked geometry / shadow variants must exist.
    pub(crate) fn masked_builtin(&self) -> &MaskedBuiltinCounts {
        &self.masked_builtin
    }

    /// Mapped-ring upload telemetry for this subsystem.
    pub fn upload_stats(&self) -> crate::buffer::mapped_staging_ring::UploadStats {
        self.uploader.stats()
    }

    /// Iterates over material keys.
    pub fn keys(&self) -> impl Iterator<Item = MaterialKey> + '_ {
        self.lookup.keys()
    }

    /// Iterates over materials.
    pub fn iter(&self) -> impl Iterator<Item = (MaterialKey, &Material)> {
        self.lookup.iter()
    }

    /// Is any [`Material::FlipBook`] currently registered? Used by the §B
    /// static-shadow cache: a FlipBook's alpha cutout is driven by
    /// `frame_globals.time`, so its (alpha-tested) shadow changes every frame with
    /// NO transform movement — a transform-quiet shadow cache must NOT freeze it.
    /// Coarse by design (any FlipBook present, not just FlipBook *casters*) per the
    /// §B spec; material counts are small so the scan is negligible.
    pub fn has_flipbook(&self) -> bool {
        self.lookup
            .iter()
            .any(|(_, m)| matches!(m, Material::FlipBook(_)))
    }

    /// Returns a material by key.
    pub fn get(&self, key: MaterialKey) -> Result<&Material> {
        self.lookup.get(key).ok_or(AwsmMaterialError::NotFound(key))
    }

    /// Inserts a material and returns its key.
    pub fn insert(
        &mut self,
        material: Material,
        textures: &Textures,
        dynamic_materials: &crate::dynamic_materials::DynamicMaterials,
        extras_pool: &crate::dynamic_materials::extras_pool::ExtrasPool,
    ) -> MaterialKey {
        let is_transparency_pass = material.is_transparency_pass();
        // Track first transmissive-material registration so the
        // opaque texture's mip chain grows on demand instead of being
        // allocated up-front. Sticky — flipped once, never reset.
        if material.has_transmission() {
            self.has_seen_transmission = true;
        }

        self.masked_builtin
            .add(MaskedBuiltinCounts::slot(&material));

        let key = self.lookup.insert(material);
        if is_transparency_pass {
            self.transparency_pass_keys.insert(key, ());
        }
        // A newly-inserted material may need routing to a feature-set
        // variant bucket — flag the renderer's reconcile pass.
        self.variants_dirty = true;
        // …and, opaque-routed, it shades through a bucket that may have no
        // kernel yet.
        if !is_transparency_pass {
            self.kernel_demand_dirty = true;
        }

        self.update(key, textures, dynamic_materials, extras_pool, |_| {});

        key
    }

    /// Returns and clears the "materials may need variant (re)routing"
    /// flag. Called once per frame by the renderer's reconcile pass.
    pub fn take_variants_dirty(&mut self) -> bool {
        std::mem::take(&mut self.variants_dirty)
    }

    /// Marks that a material was edited in a way that may change its
    /// derived feature-set (and thus its variant bucket). Drives the
    /// renderer's reconcile pass on the next frame.
    pub fn mark_variants_dirty(&mut self) {
        self.variants_dirty = true;
    }

    /// Records the resolved feature-set variant id for a material and
    /// re-packs its payload so the first u32 carries it. Called by the
    /// renderer's reconcile pass; does NOT re-flag `variants_dirty` (it
    /// is the reconcile, not a user edit).
    pub fn set_resolved_shader_id(
        &mut self,
        key: MaterialKey,
        resolved: MaterialShaderId,
        textures: &Textures,
        dynamic_materials: &crate::dynamic_materials::DynamicMaterials,
        extras_pool: &crate::dynamic_materials::extras_pool::ExtrasPool,
    ) {
        if self.resolved_shader_id.get(key) == Some(&resolved) {
            return; // unchanged — no re-pack
        }
        self.resolved_shader_id.insert(key, resolved);
        // Re-pack with the new override (the closure is a no-op; the
        // override is applied inside `update`).
        self.update(key, textures, dynamic_materials, extras_pool, |_| {});
    }

    /// Removes a material from the slotmap + storage buffer. Returns
    /// `true` if the key existed; `false` if it was already gone.
    pub fn remove(&mut self, key: MaterialKey) -> bool {
        let removed = match self.lookup.remove(key) {
            Some(material) => {
                self.masked_builtin
                    .sub(MaskedBuiltinCounts::slot(&material));
                true
            }
            None => false,
        };
        if removed {
            self.transparency_pass_keys.remove(key);
            self.temporal.remove(key);
            self.temporal_reactive_keys.remove(key);
            self.vertex_hook_keys.remove(key);
            self.resolved_shader_id.remove(key);
            self.buffer.remove(key);
            self.gpu_dirty = true;
        }
        removed
    }

    /// Returns the GPU buffer offset for a material.
    pub fn buffer_offset(&self, key: MaterialKey) -> Result<usize> {
        let offset = self
            .buffer
            .offset(key)
            .ok_or(AwsmMaterialError::BufferSlotMissing(key))?;

        #[cfg(debug_assertions)]
        {
            let max: usize = f32::MAX.to_bits() as usize;
            if offset >= max {
                tracing::error!(
                    "[material] material buffer offset {} exceeds f32 max {} - see note in material compute shader",
                    offset, max
                );
            }
        }

        Ok(offset)
    }

    /// Updates a material and refreshes GPU data.
    ///
    /// Intentionally non-atomic: `f` mutates the stored `Material` in place
    /// and the transparency-pass classification is updated before the
    /// fallible GPU buffer write. On failure we log and leave CPU state
    /// as-is rather than rolling back. The buffer-write path is a hot path,
    /// and the error cases (GPU buffer capacity overflow) are not expected
    /// to occur in normal operation.
    pub fn update(
        &mut self,
        key: MaterialKey,
        textures: &Textures,
        dynamic_materials: &crate::dynamic_materials::DynamicMaterials,
        extras_pool: &crate::dynamic_materials::extras_pool::ExtrasPool,
        mut f: impl FnMut(&mut Material),
    ) -> bool {
        let mut temporal_changed = false;
        if let Some(material) = self.lookup.get_mut(key) {
            let was_transparent = material.is_transparency_pass();
            let was_masked = MaskedBuiltinCounts::slot(material);
            let was_family = material.shader_id();
            f(material);
            let is_transparent = material.is_transparency_pass();
            // Now shading through a bucket it was not in before (another
            // family, or newly in the opaque pass)?
            if !is_transparent && (was_transparent || material.shader_id() != was_family) {
                self.kernel_demand_dirty = true;
            }
            // An edit can turn a material alpha-tested (or back), or replace
            // it with one of another family.
            self.masked_builtin
                .moved(was_masked, MaskedBuiltinCounts::slot(material));
            if was_transparent != is_transparent {
                if is_transparent {
                    self.transparency_pass_keys.insert(key, ());
                } else {
                    self.transparency_pass_keys.remove(key);
                }
            }
            // A previously-non-transmissive material can become
            // transmissive via `update_material` (e.g. authoring
            // pipeline that constructs the material first, then
            // edits in `KHR_materials_transmission` later). Sticky-true
            // so the opaque texture grows its mip chain on the next
            // `RenderTextures::views` — otherwise the transparent
            // shader's `textureNumLevels(opaque_tex)`-based
            // transmission-blur sampling reads from a 1-mip chain
            // and silently breaks transmission. The insert path
            // already does this check (`insert(...)` above); this
            // closes the post-insert-mutation gap.
            if material.has_transmission() {
                self.has_seen_transmission = true;
            }
            let temporal = self.temporal.get(key).copied().unwrap_or_default();
            let was_reactive = self.temporal_reactive_keys.contains_key(key);
            let reactive = resolve_temporal_reactive(
                temporal,
                material,
                &self.custom_temporal,
                dynamic_materials,
            );
            if reactive {
                self.temporal_reactive_keys.insert(key, ());
            } else {
                self.temporal_reactive_keys.remove(key);
            }
            // E.g. an instance moved to a re-registered custom material whose
            // new WGSL reads the clock: the caller refreshes the users' mesh
            // meta (the TAA seed reads the flag from there).
            temporal_changed = was_reactive != reactive;
            let vertex_hook = matches!(material, Material::Custom(m)
                if dynamic_materials
                    .get(m.shader_id)
                    .is_some_and(|reg| reg.wgsl_vertex.is_some()));
            // The vertex-hook class feeds the mesh meta's non-rigid flag (TAA
            // prep-pass fallback): a change also needs the users' meta
            // refreshed, the same as a temporal change.
            let had_vertex_hook = if vertex_hook {
                self.vertex_hook_keys.insert(key, ()).is_some()
            } else {
                self.vertex_hook_keys.remove(key).is_some()
            };
            temporal_changed |= had_vertex_hook != vertex_hook;

            let dynamic_ctx =
                crate::dynamic_materials::DynamicMaterialPackContext::new(dynamic_materials)
                    .with_textures(textures)
                    .with_extras(extras_pool);
            let mut data = material.uniform_buffer_data(textures, &dynamic_ctx);
            // Patch the payload's first u32 (the shader_id) with the
            // resolved variant id when the reconcile pass has routed this
            // material to a feature-set bucket. `write_uniform_buffer`
            // writes `Material::shader_id()` (the canonical id) there in
            // little-endian; the classify pass + the variant's opaque
            // pipeline both key on this word, so it must be the variant id.
            if let Some(resolved) = self.resolved_shader_id.get(key) {
                if data.len() >= 4 {
                    data[0..4].copy_from_slice(&resolved.as_u32().to_le_bytes());
                }
            }
            match self.buffer.update(key, &data) {
                Ok(_) => {
                    self.gpu_dirty = true;
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to update material buffer for key {:?}: {:?}",
                        key,
                        e
                    );
                }
            }
        }
        temporal_changed
    }

    /// Returns true if the material uses the transparency pass.
    pub fn is_transparency_pass(&self, key: MaterialKey) -> bool {
        self.transparency_pass_keys.contains_key(key)
    }

    /// True when the renderer draws opaque materials forward.
    pub(crate) fn forward_opaque(&self) -> bool {
        self.forward_opaque
    }

    /// True for an opaque or alpha-tested material that is drawn in the
    /// forward pass (always false on the visibility path).
    pub(crate) fn is_forward_opaque(&self, key: MaterialKey) -> bool {
        self.forward_opaque && !self.is_transparency_pass(key)
    }

    /// What a pipeline of the forward path is made for, as far as the material
    /// decides it. `None` on the visibility path, and for a material that is
    /// gone: nothing says what its pipeline was.
    pub(crate) fn forward_pipeline_traits(
        &self,
        key: MaterialKey,
    ) -> Option<ForwardPipelineTraits> {
        if !self.forward_opaque || !self.lookup.contains_key(key) {
            return None;
        }
        Some(ForwardPipelineTraits {
            shader_id: self.canonical_shader_id(key),
            pbr_features: self.transparent_variant(key).1,
            transparent: self.is_transparency_pass(key),
            writes_depth: self.transparent_writes_depth(key),
            tangents: self.reads_tangents(key),
        })
    }

    /// Whether the pipeline of the forward (transparent) pass gets the tangent
    /// of the mesh, and with it the code of the normal map. On the visibility
    /// path always: only blended meshes are drawn there, and a material can
    /// get a normal map later without a new pipeline.
    pub(crate) fn reads_tangents(&self, key: MaterialKey) -> bool {
        !self.forward_opaque || self.lookup.get(key).is_none_or(Material::reads_tangents)
    }

    /// True when a mesh with this material needs a pipeline of the forward
    /// (transparent) pass: every material on the forward path, only the
    /// transparent ones on the visibility path.
    pub(crate) fn wants_forward_pipeline(&self, key: MaterialKey) -> bool {
        self.forward_opaque || self.is_transparency_pass(key)
    }

    /// Returns the material's `MaterialShaderId` (PBR / Unlit / Toon).
    /// `collect_renderables` passes each mesh's authored `material_key`
    /// through this to pick the matching specialized compute pipeline.
    /// A cheap-material LOD path historically routed through the
    /// *effective* key here; that's parked until the cheap material's
    /// offset is also plumbed into `MaterialMeshMeta`, otherwise the
    /// pipeline wouldn't match the data the shader reads.
    /// Returns `Pbr` for unknown keys — defensive default; the caller
    /// should never hit this path because the key came from a `Mesh`
    /// already validated against `Materials::insert`.
    pub fn shader_id(&self, key: MaterialKey) -> MaterialShaderId {
        // A resolved feature-set variant id (set by the reconcile pass)
        // wins over the material's canonical id — it's what classify
        // routes on and what the specialized opaque pipeline guards.
        if let Some(resolved) = self.resolved_shader_id.get(key) {
            return *resolved;
        }
        self.lookup
            .get(key)
            .map(|m| m.shader_id())
            .unwrap_or(MaterialShaderId::PBR)
    }

    /// Returns the material's **canonical** shader id (PBR / Unlit / Toon /
    /// FlipBook / a custom material's own id), ignoring any resolved
    /// feature-set variant id. The masked (alpha-tested) geometry variant keys
    /// on this: its fragment only reads base-color alpha (for built-ins) or the
    /// custom alpha-only WGSL — neither depends on a PBR feature-set variant, so
    /// one masked pipeline per *canonical* id serves every variant. Returns
    /// `Pbr` for unknown keys (defensive).
    pub fn canonical_shader_id(&self, key: MaterialKey) -> MaterialShaderId {
        self.lookup
            .get(key)
            .map(|m| m.shader_id())
            .unwrap_or(MaterialShaderId::PBR)
    }

    /// Returns the material's alpha-mask cutoff when it's a glTF `MASK`
    /// material, else `None`. Drives two things: (1) routing — a `Some`
    /// material is alpha-tested-opaque, so it renders through the masked
    /// geometry variant; (2) `MaterialMeshMeta` packing, which writes the
    /// cutoff per-mesh so the masked raster can `discard` below it.
    /// Returns `None` for unknown keys (defensive — the caller's key came
    /// from a validated `Mesh`).
    pub fn alpha_cutoff(&self, key: MaterialKey) -> Option<f32> {
        self.lookup.get(key).and_then(|m| m.alpha_mask())
    }

    /// The material's TAA temporal setting (`Auto` unless set).
    pub fn temporal(&self, key: MaterialKey) -> MaterialTemporal {
        self.temporal.get(key).copied().unwrap_or_default()
    }

    /// Sets the material's TAA temporal setting. Returns whether its
    /// resolved class (reactive or not) changed: the caller then refreshes
    /// the mesh meta of the meshes using it.
    pub fn set_temporal(
        &mut self,
        key: MaterialKey,
        temporal: MaterialTemporal,
        dynamic_materials: &crate::dynamic_materials::DynamicMaterials,
    ) -> bool {
        let Some(material) = self.lookup.get(key) else {
            return false;
        };
        if temporal == MaterialTemporal::Auto {
            self.temporal.remove(key);
        } else {
            self.temporal.insert(key, temporal);
        }
        let was = self.temporal_reactive_keys.contains_key(key);
        let now =
            resolve_temporal_reactive(temporal, material, &self.custom_temporal, dynamic_materials);
        if now {
            self.temporal_reactive_keys.insert(key, ());
        } else {
            self.temporal_reactive_keys.remove(key);
        }
        was != now
    }

    /// Sets the default `Auto` resolves to for instances of the custom
    /// material `shader_id` (`Auto` = by its WGSL). Returns the instances
    /// whose resolved class changed.
    pub fn set_custom_temporal(
        &mut self,
        shader_id: MaterialShaderId,
        temporal: MaterialTemporal,
        dynamic_materials: &crate::dynamic_materials::DynamicMaterials,
    ) -> Vec<MaterialKey> {
        if temporal == MaterialTemporal::Auto {
            self.custom_temporal.remove(&shader_id);
        } else {
            self.custom_temporal.insert(shader_id, temporal);
        }
        let mut changed = Vec::new();
        for (key, material) in self.lookup.iter() {
            if !matches!(material, Material::Custom(m) if m.shader_id == shader_id) {
                continue;
            }
            let own = self.temporal.get(key).copied().unwrap_or_default();
            let now =
                resolve_temporal_reactive(own, material, &self.custom_temporal, dynamic_materials);
            if now != self.temporal_reactive_keys.contains_key(key) {
                changed.push(key);
            }
        }
        for &key in &changed {
            if self.temporal_reactive_keys.contains_key(key) {
                self.temporal_reactive_keys.remove(key);
            } else {
                self.temporal_reactive_keys.insert(key, ());
            }
        }
        changed
    }

    /// The default `Auto` resolves to for instances of the custom material
    /// `shader_id` (`Auto` unless set).
    pub fn custom_temporal(&self, shader_id: MaterialShaderId) -> MaterialTemporal {
        self.custom_temporal
            .get(&shader_id)
            .copied()
            .unwrap_or_default()
    }

    /// Whether the material is a custom material with a vertex hook (packed
    /// into the mesh meta for TAA's prep-pass fallback).
    pub fn has_vertex_hook(&self, key: MaterialKey) -> bool {
        self.vertex_hook_keys.contains_key(key)
    }

    /// Whether the material resolves to temporally reactive (packed into the
    /// mesh meta for the TAA reactive seed).
    pub fn is_temporal_reactive(&self, key: MaterialKey) -> bool {
        self.temporal_reactive_keys.contains_key(key)
    }

    /// Whether any live material is temporally reactive: gates the TAA
    /// reactive seed draw.
    pub fn has_temporal_reactive(&self) -> bool {
        !self.temporal_reactive_keys.is_empty()
    }

    /// Iterates `(key, &Material)` for materials that may route to a
    /// first-party feature-set variant (opaque PBR/Toon). Used by the
    /// renderer's reconcile pass to derive each one's feature mask.
    pub fn iter_for_variant_reconcile(&self) -> impl Iterator<Item = (MaterialKey, &Material)> {
        self.lookup
            .iter()
            .filter(|(_, m)| !m.is_transparency_pass())
    }

    /// Returns the `(ShadingBase, pbr_features)` for a material — the
    /// compile-time specialization key for its TRANSPARENT pipeline (the
    /// transparent fragment selects its body on `base` and gates PBR
    /// features, instead of a runtime `shader_id ==` uber branch). Unknown
    /// keys / non-PBR families report an inert empty mask (their bodies
    /// don't read `pbr_features`). PBR's mask is derived from the
    /// material's actual Option fields.
    pub fn transparent_variant(
        &self,
        key: MaterialKey,
    ) -> (crate::dynamic_materials::ShadingBase, u32) {
        use crate::dynamic_materials::ShadingBase;
        match self.lookup.get(key) {
            Some(Material::Pbr(m)) => (
                ShadingBase::Pbr,
                awsm_renderer_materials::pbr::PbrFeatures::from_material(m).bits(),
            ),
            Some(Material::Toon(_)) => (ShadingBase::Toon, 0),
            Some(Material::Unlit(_)) => (ShadingBase::Unlit, 0),
            Some(Material::FlipBook(_)) => (ShadingBase::Flipbook, 0),
            Some(Material::Custom(_)) | None => (ShadingBase::Custom, 0),
        }
    }

    /// Returns true if the material implements
    /// `KHR_materials_transmission`. See [`Material::has_transmission`]
    /// for why the transparent pipeline branches depth-write on this.
    pub fn has_transmission(&self, key: MaterialKey) -> bool {
        self.lookup
            .get(key)
            .map(|m| m.has_transmission())
            .unwrap_or(false)
    }

    /// Returns true if a transparent-pass material should write depth.
    ///
    /// Two material classes behave *opaquely per pixel* even though they
    /// render in the transparency pass, and both need depth-write ON:
    ///
    ///   - Transmissive (`KHR_materials_transmission`) — a single
    ///     front-face fragment per pixel (see [`Material::has_transmission`]).
    ///   - Alpha-masked / cutout (`alphaMode = MASK`) — each fragment is
    ///     either fully opaque or discarded, so masked surfaces must
    ///     occlude one another via the depth buffer. Without depth-write,
    ///     interpenetrating cutout geometry (e.g. double-sided foliage)
    ///     relies solely on the per-primitive back-to-front sort and the
    ///     leaves "pop" through each other as the camera orbits.
    ///
    /// Pure alpha-*blend* surfaces (smoke, dome panes) deliberately keep
    /// depth-write OFF so layered transparents compose under the sort.
    ///
    /// An opaque material on the forward path writes depth like any opaque
    /// surface.
    pub fn transparent_writes_depth(&self, key: MaterialKey) -> bool {
        if self.is_forward_opaque(key) {
            return true;
        }
        self.lookup
            .get(key)
            .map(|m| m.has_transmission() || m.alpha_mask().is_some())
            .unwrap_or(false)
    }

    pub(crate) fn transparency(&self) -> Transparency {
        self.transparency
    }

    pub(crate) fn set_transparency(&mut self, transparency: Transparency) {
        self.transparency = transparency;
    }

    /// Whether a mesh with this material belongs in the weighted blended pass
    /// ([`Transparency::WeightedBlended`]): what is blended and doesn't hide what
    /// is behind it. (Not the HUD, which the material doesn't know.)
    pub(crate) fn is_weighted_blended(&self, key: MaterialKey) -> bool {
        self.transparency == Transparency::WeightedBlended
            && self.is_transparency_pass(key)
            && !self.transparent_writes_depth(key)
    }

    /// Writes material data to the GPU.
    pub fn write_gpu(
        &mut self,
        logging: &AwsmRendererLogging,
        gpu: &AwsmRendererWebGpu,
        bind_groups: &mut BindGroups,
    ) -> Result<()> {
        if self.gpu_dirty {
            let _maybe_span_guard = if logging.cpu.sub_frame() {
                Some(tracing::span!(tracing::Level::INFO, "Material Buffer GPU write").entered())
            } else {
                None
            };

            let mut resized = false;
            if let Some(new_size) = self.buffer.take_gpu_needs_resize() {
                let new = gpu.create_buffer(
                    &BufferDescriptor::new(Some("Material"), new_size, *BUFFER_USAGE).into(),
                )?;
                gpu.replace_buffer(&mut self.gpu_buffer, new);

                bind_groups.mark_create(BindGroupCreate::MaterialResize);
                resized = true;
            }

            if resized {
                self.buffer.clear_dirty_ranges();
                gpu.write_buffer(&self.gpu_buffer, None, self.buffer.raw_slice(), None, None)?;
            } else {
                let ranges = self.buffer.take_dirty_ranges();
                self.uploader.write_dirty_ranges(
                    gpu,
                    &self.gpu_buffer,
                    self.buffer.raw_slice().len(),
                    self.buffer.raw_slice(),
                    &ranges,
                )?;
                self.buffer.recycle_dirty_ranges(ranges);
            }

            self.gpu_dirty = false;
        }
        Ok(())
    }
}

new_key_type! {
    /// Opaque key for materials.
    pub struct MaterialKey;
}

/// Result type for material operations.
pub type Result<T> = std::result::Result<T, AwsmMaterialError>;

/// Material-related errors.
#[derive(Error, Debug)]
pub enum AwsmMaterialError {
    #[error("[material] not found: {0:?}")]
    NotFound(MaterialKey),
    #[error("[material] missing alpha blend lookup: {0:?}")]
    MissingAlphaBlendLookup(MaterialKey),

    #[error("[material] missing alpha cutoff lookup: {0:?}")]
    MissingAlphaCutoffLookup(MaterialKey),

    #[error("[material] create texture view: {0}")]
    CreateTextureView(String),

    #[error("[material] unable to create bind group: {0:?}")]
    MaterialBindGroup(AwsmBindGroupError),

    #[error("[material] unable to create bind group layout: {0:?}")]
    MaterialBindGroupLayout(AwsmBindGroupError),

    #[error("[material] unable to set alpha cutoff, alpha mode is {0:?}")]
    InvalidAlphaModeForCutoff(MaterialAlphaMode),

    #[error("[material] pbr unable to resize bind group: {0:?}")]
    PbrMaterialBindGroupResize(AwsmBindGroupError),

    #[error("[material] pbr unable to write bind group: {0:?}")]
    PbrMaterialBindGroupWrite(AwsmBindGroupError),

    #[error("[material] {0:?}")]
    Core(#[from] AwsmCoreError),

    #[error("[material] {0:?}")]
    Texture(#[from] AwsmTextureError),

    #[error("[material] buffer slot missing {0:?}")]
    BufferSlotMissing(MaterialKey),
}

/// [`MaterialTemporal`] resolved for `material`.
fn resolve_temporal_reactive(
    temporal: MaterialTemporal,
    material: &Material,
    custom_temporal: &std::collections::HashMap<MaterialShaderId, MaterialTemporal>,
    // Kept for the call sites: Auto used to read the registry's clock scan.
    _dynamic_materials: &crate::dynamic_materials::DynamicMaterials,
) -> bool {
    match temporal {
        MaterialTemporal::Reactive => true,
        MaterialTemporal::Stable => false,
        MaterialTemporal::Auto => match material {
            Material::FlipBook(_) => true,
            // Reactive only when its registration says so. A shader reading
            // the frame clock is NOT reactive by default (it was until
            // 0.46.8): one slow glow or twinkle then cost every pixel of
            // every mesh using it most of its anti-aliasing, all the time,
            // silently. The variance clip follows a changing colour; an
            // effect that changes faster than that opts in.
            Material::Custom(m) => matches!(
                custom_temporal.get(&m.shader_id),
                Some(MaterialTemporal::Reactive)
            ),
            _ => false,
        },
    }
}

/// A material an animation clip drives, or a custom material whose uniform
/// it drives for every instance (`SharedUniform`).
#[cfg(feature = "animation")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimatedMaterialTarget {
    Material(MaterialKey),
    Shader(MaterialShaderId),
}

/// What [`mark_targets_reactive`] needs from the renderer (a trait so the
/// order of marking and refreshing is testable without a GPU).
#[cfg(feature = "animation")]
pub(crate) trait TemporalMarkingHost {
    /// The target's temporal setting is `Auto` (not set explicitly).
    fn temporal_is_auto(&self, target: AnimatedMaterialTarget) -> bool;
    /// Sets the target reactive; returns the materials whose class changed.
    fn mark_reactive(&mut self, target: AnimatedMaterialTarget) -> Vec<MaterialKey>;
    /// Rewrites the mesh meta of the meshes using `changed`.
    fn refresh(&mut self, changed: &[MaterialKey]) -> crate::error::Result<()>;
}

/// Marks EVERY `Auto` target reactive, then refreshes the mesh meta once.
#[cfg(feature = "animation")]
pub(crate) fn mark_targets_reactive(
    host: &mut impl TemporalMarkingHost,
    targets: &[AnimatedMaterialTarget],
) -> crate::error::Result<()> {
    let mut changed: Vec<MaterialKey> = Vec::new();
    for &target in targets {
        if host.temporal_is_auto(target) {
            for key in host.mark_reactive(target) {
                if !changed.contains(&key) {
                    changed.push(key);
                }
            }
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    host.refresh(&changed)
}

/// Refreshes each `(mesh, wired)` that is wired; skips (and counts) the
/// rest; a failure does not stop the others. Returns (skipped, first error).
pub(crate) fn refresh_each<K: Copy, E>(
    users: Vec<(K, bool)>,
    mut refresh: impl FnMut(K) -> std::result::Result<(), E>,
) -> (usize, Option<E>) {
    let mut not_wired = 0;
    let mut first_err = None;
    for (key, wired) in users {
        if !wired {
            not_wired += 1;
            continue;
        }
        if let Err(err) = refresh(key) {
            first_err.get_or_insert(err);
        }
    }
    (not_wired, first_err)
}

#[cfg(feature = "animation")]
impl TemporalMarkingHost for AwsmRenderer {
    fn temporal_is_auto(&self, target: AnimatedMaterialTarget) -> bool {
        match target {
            AnimatedMaterialTarget::Material(key) => {
                self.materials.temporal(key) == MaterialTemporal::Auto
            }
            AnimatedMaterialTarget::Shader(shader) => {
                self.materials.custom_temporal(shader) == MaterialTemporal::Auto
            }
        }
    }

    fn mark_reactive(&mut self, target: AnimatedMaterialTarget) -> Vec<MaterialKey> {
        match target {
            AnimatedMaterialTarget::Material(key) => {
                if self.materials.set_temporal(
                    key,
                    MaterialTemporal::Reactive,
                    &self.dynamic_materials,
                ) {
                    vec![key]
                } else {
                    Vec::new()
                }
            }
            AnimatedMaterialTarget::Shader(shader) => self.materials.set_custom_temporal(
                shader,
                MaterialTemporal::Reactive,
                &self.dynamic_materials,
            ),
        }
    }

    fn refresh(&mut self, changed: &[MaterialKey]) -> crate::error::Result<()> {
        self.refresh_temporal_meta(changed)
    }
}

#[cfg(all(test, feature = "animation"))]
mod animated_temporal_tests {
    use super::*;

    fn keys(n: usize) -> Vec<MaterialKey> {
        let mut map: slotmap::SlotMap<MaterialKey, ()> = slotmap::SlotMap::with_key();
        (0..n).map(|_| map.insert(())).collect()
    }

    /// A host whose mesh-meta refresh fails, as it does for a mesh that a
    /// load has bound but not yet wired (`MeshNotFound`).
    struct Host {
        marked: Vec<AnimatedMaterialTarget>,
        refreshed: Vec<Vec<MaterialKey>>,
        refresh_fails: bool,
    }

    impl TemporalMarkingHost for Host {
        fn temporal_is_auto(&self, _: AnimatedMaterialTarget) -> bool {
            true
        }
        fn mark_reactive(&mut self, target: AnimatedMaterialTarget) -> Vec<MaterialKey> {
            self.marked.push(target);
            match target {
                AnimatedMaterialTarget::Material(key) => vec![key],
                AnimatedMaterialTarget::Shader(_) => Vec::new(),
            }
        }
        fn refresh(&mut self, changed: &[MaterialKey]) -> crate::error::Result<()> {
            self.refreshed.push(changed.to_vec());
            if self.refresh_fails {
                Err(crate::meshes::error::AwsmMeshError::MeshNotFound(Default::default()).into())
            } else {
                Ok(())
            }
        }
    }

    /// Dreidel Derby's warning: one mesh that cannot be refreshed must not
    /// leave the clip's later materials unmarked (they would never be
    /// reactive). Every target is marked, then the meta refreshed once.
    #[test]
    fn a_failing_refresh_leaves_no_target_unmarked() {
        let k = keys(3);
        let targets = [
            AnimatedMaterialTarget::Material(k[0]),
            AnimatedMaterialTarget::Shader(MaterialShaderId::PBR),
            AnimatedMaterialTarget::Material(k[1]),
            AnimatedMaterialTarget::Material(k[2]),
            AnimatedMaterialTarget::Material(k[1]),
        ];
        let mut host = Host {
            marked: Vec::new(),
            refreshed: Vec::new(),
            refresh_fails: true,
        };
        assert!(mark_targets_reactive(&mut host, &targets).is_err());
        assert_eq!(host.marked, targets.to_vec());
        assert_eq!(host.refreshed, vec![vec![k[0], k[1], k[2]]]);
    }

    /// A mesh bound but not wired is skipped (its meta is written at the
    /// commit), and a failing mesh does not stop the ones after it.
    #[test]
    fn refresh_skips_unwired_meshes_and_continues_after_a_failure() {
        let mut refreshed = Vec::new();
        let (skipped, err) = refresh_each(
            vec![(1, false), (2, true), (3, true), (4, false), (5, true)],
            |key| {
                refreshed.push(key);
                if key == 3 {
                    Err("mesh 3")
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(skipped, 2);
        assert_eq!(err, Some("mesh 3"));
        assert_eq!(refreshed, vec![2, 3, 5]);
    }
}

#[cfg(test)]
mod masked_builtin_counts_tests {
    use super::*;

    fn pbr(alpha_mode: MaterialAlphaMode) -> Material {
        Material::Pbr(Box::new(PbrMaterial::new(alpha_mode, false)))
    }

    fn unlit(alpha_mode: MaterialAlphaMode) -> Material {
        Material::Unlit(UnlitMaterial::new(alpha_mode, false))
    }

    const MASK: MaterialAlphaMode = MaterialAlphaMode::Mask { cutoff: 0.5 };

    fn families(counts: &MaskedBuiltinCounts) -> Vec<MaterialShaderId> {
        counts.families().map(|(family, _)| family).collect()
    }

    #[test]
    fn only_alpha_tested_materials_count() {
        let mut counts = MaskedBuiltinCounts::default();
        counts.add(MaskedBuiltinCounts::slot(&pbr(MaterialAlphaMode::Opaque)));
        counts.add(MaskedBuiltinCounts::slot(&pbr(MaterialAlphaMode::Blend)));
        assert!(counts.is_empty());
        assert!(families(&counts).is_empty());

        counts.add(MaskedBuiltinCounts::slot(&unlit(MASK)));
        assert_eq!(families(&counts), vec![MaterialShaderId::UNLIT]);
    }

    #[test]
    fn a_family_stays_until_its_last_alpha_tested_material_goes() {
        let mut counts = MaskedBuiltinCounts::default();
        let slot = MaskedBuiltinCounts::slot(&pbr(MASK));
        counts.add(slot);
        counts.add(slot);
        counts.sub(slot);
        assert_eq!(families(&counts), vec![MaterialShaderId::PBR]);
        counts.sub(slot);
        assert!(counts.is_empty());
        // Never underflows, whatever the caller does.
        counts.sub(slot);
        assert!(counts.is_empty());
    }

    #[test]
    fn an_edit_moves_the_material_between_families() {
        let mut counts = MaskedBuiltinCounts::default();
        let opaque = MaskedBuiltinCounts::slot(&pbr(MaterialAlphaMode::Opaque));
        let masked_pbr = MaskedBuiltinCounts::slot(&pbr(MASK));
        let masked_unlit = MaskedBuiltinCounts::slot(&unlit(MASK));

        // Opaque → masked: the family appears.
        counts.moved(opaque, masked_pbr);
        assert_eq!(families(&counts), vec![MaterialShaderId::PBR]);
        // A cutoff tweak (masked → masked) changes nothing.
        counts.moved(masked_pbr, masked_pbr);
        assert_eq!(families(&counts), vec![MaterialShaderId::PBR]);
        // Replaced by a masked material of another family.
        counts.moved(masked_pbr, masked_unlit);
        assert_eq!(families(&counts), vec![MaterialShaderId::UNLIT]);
        // Back to opaque: gone.
        counts.moved(masked_unlit, opaque);
        assert!(counts.is_empty());
    }
}

#[cfg(test)]
mod forward_pipeline_change_tests {
    use super::{ForwardPipelineChange, ForwardPipelineTraits, MaterialShaderId};

    #[test]
    fn a_normal_map_keeps_the_mesh_on_screen() {
        let plain = ForwardPipelineTraits {
            shader_id: MaterialShaderId::PBR,
            pbr_features: 0,
            transparent: false,
            writes_depth: true,
            tangents: false,
        };
        let mapped = ForwardPipelineTraits {
            tangents: true,
            ..plain
        };
        let glass = ForwardPipelineTraits {
            transparent: true,
            ..mapped
        };
        let change = |a, b| ForwardPipelineTraits::change(Some(a), Some(b));
        assert_eq!(change(plain, plain), ForwardPipelineChange::None);
        assert_eq!(change(plain, mapped), ForwardPipelineChange::GainsTangents);
        assert_eq!(change(mapped, plain), ForwardPipelineChange::None);
        assert_eq!(change(plain, glass), ForwardPipelineChange::Other);
        assert_eq!(
            ForwardPipelineTraits::change(None, Some(plain)),
            ForwardPipelineChange::Other
        );
    }
}
