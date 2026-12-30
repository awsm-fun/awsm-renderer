//! Shader cache key for the transparent material pass.

use awsm_renderer_materials::MaterialShaderId;

use crate::{
    dynamic_materials::ShadingBase,
    render_passes::{
        geometry::shader::cache_key::DynamicVertexShaderInfo,
        material_opaque::shader::cache_key::DynamicShaderInfo,
        shader_cache_key::ShaderCacheKeyRenderPass,
        shared::material::cache_key::ShaderMaterialVertexAttributes,
    },
    shaders::ShaderCacheKey,
};

/// Cache key for transparent material shaders.
///
/// Same shape as the pre-dynamic-materials build for the common path
/// (one fragment shader handles every transparent mesh with a runtime
/// branch on `shader_id`). When a dynamic material is registered,
/// `dynamic_shader` carries the auto-generated `MaterialData` struct
/// and the author's WGSL fragment, so the transparent fragment
/// template emits a wrapped `custom_shade_transparent_dynamic(...)`
/// function + dispatch arm — same model as the opaque cache key.
///
/// `dispatch_hash` mirrors the opaque variant's — `0` is the stable
/// empty-state sentinel that preserves bit-identical compiled WGSL
/// when no dynamic transparent materials are registered.
#[derive(Hash, Debug, Clone, PartialEq, Eq)]
pub struct ShaderCacheKeyMaterialTransparent {
    pub instancing_transforms: bool,
    pub attributes: ShaderMaterialVertexAttributes,
    pub texture_pool_arrays_len: u32,
    pub texture_pool_samplers_len: u32,
    pub msaa_sample_count: Option<u32>,
    /// TAA: also write the reactive mask (`@location(1)`, r8unorm, MAX
    /// blended): `alpha * k_transparent` (03 §5.1). `false` renders exactly
    /// the pre-TAA shader.
    pub reactive: bool,
    /// TAA: a HUD mesh drawn after the resolve, into `taa_out` at post size.
    /// The vertex stage projects with the UNJITTERED view-projection (the
    /// output is never accumulated, so jitter would only shake its edges).
    /// `false` renders exactly the pre-TAA shader.
    pub hud_post: bool,
    /// Writes the targets of weighted blended transparency (`@location(0)` and
    /// `(1)`; the reactive mask is then `@location(2)`). `false` renders exactly
    /// the shader for sorted meshes.
    pub weighted: bool,
    pub mipmaps: bool,
    /// Depth convention (003).
    pub reverse_z: bool,
    /// Which built-in shading family this transparent material is — the
    /// fragment selects its body at COMPILE time (`{% if base == … %}`),
    /// not via a runtime `shader_id ==` branch. Each distinct
    /// `(base, pbr_features)` is its own specialized transparent pipeline
    /// (transparent is drawn per-mesh / one material per draw, so it's
    /// already material-homogeneous — no uber fragment, per the
    /// specialize-only design). `Custom` for a dynamic author material.
    pub base: ShadingBase,
    /// The mesh's material is opaque and drawn in this pass
    /// ([`OpaquePath::Forward`](crate::features::OpaquePath::Forward)): the
    /// output is opaque, and a custom material is wrapped in the opaque author
    /// contract.
    pub forward_opaque: bool,
    /// PBR feature mask ([`awsm_renderer_materials::pbr::PbrFeatures::bits`]) this
    /// transparent PBR pipeline is specialized for — drives the compile-
    /// time `{% if pbr_features.<x> %}` gating in the shared brdf /
    /// material_color_calc includes. Inert for non-PBR bases.
    pub pbr_features: u32,
    /// Whether the shading reads the tangent
    /// ([`Material::reads_tangents`](crate::materials::Material::reads_tangents)).
    /// Without it, the tangent is neither read nor interpolated and the code of
    /// the PBR normal map is left out. Always `true` on the visibility path.
    pub tangents: bool,
    /// This shader's part in the depth prepass of the forward path.
    pub prepass: PrepassRole,
    /// Stable hash over the currently-registered dynamic-material set
    /// (sorted by shader_id). `0` when none registered — pre-feature
    /// WGSL is bit-identical.
    pub dispatch_hash: u64,
    /// Per-mesh dynamic-material shader_id, if any. `Some` when the
    /// transparent mesh's material is `Material::Custom`; the
    /// fragment template emits the wrapper + dispatch arm for it.
    pub dynamic_shader_id: Option<MaterialShaderId>,
    /// Carries the registered material's struct decl + WGSL fragment
    /// when `dynamic_shader_id.is_some()`. The fragment template
    /// renders it into a `custom_shade_transparent_dynamic` function.
    pub dynamic_shader: Option<DynamicShaderInfo>,
    /// `Some` → this transparent mesh's material declared a
    /// `custom_displace_vertex` hook (`wgsl_vertex`): the transparent vertex
    /// shader compiles the displacement hook (the SAME auto-generated
    /// `MaterialData` struct/loader + author body the geometry custom-vertex
    /// path uses). `None` → the shared transparent vertex path (byte-identical
    /// to today for every transparent mesh without a custom-vertex material).
    /// Independent of `dynamic_shader` (the fragment hook): a material can carry
    /// either, both, or neither. See [`DynamicVertexShaderInfo`].
    pub dynamic_vertex_shader: Option<DynamicVertexShaderInfo>,
    /// GPU light-culling froxel slice count baked into the consumer
    /// shader (matches the cull pass's WGSL `SLICE_COUNT`). The
    /// shading-time froxel index calculation constant-folds this.
    pub froxel_slice_count: u32,
}

/// See [`RendererFeatures::forward_depth_prepass`](crate::features::RendererFeatures::forward_depth_prepass).
#[derive(Hash, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrepassRole {
    /// There is none, or the mesh is not in it.
    #[default]
    None,
    /// Draws the depth and nothing else.
    DepthOnly,
    /// Shades what the prepass left visible: the same position, to the bit.
    After,
}

impl From<ShaderCacheKeyMaterialTransparent> for ShaderCacheKey {
    fn from(key: ShaderCacheKeyMaterialTransparent) -> Self {
        ShaderCacheKey::RenderPass(ShaderCacheKeyRenderPass::MaterialTransparent(key))
    }
}
