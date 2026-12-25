//! Bind group recreation coordination.

use std::collections::HashSet;

use awsm_renderer_core::renderer::AwsmRendererWebGpu;
use strum::{EnumIter, IntoEnumIterator};
use thiserror::Error;

use crate::{
    anti_alias::AntiAliasing, bind_group_layout::BindGroupLayouts, camera::CameraBuffer,
    environment::Environment, features::RendererFeatures, instances::Instances, lights::Lights,
    materials::Materials, meshes::Meshes, picker::Picker, render_passes::RenderPasses,
    render_textures::RenderTextureViews, shadows::Shadows, textures::Textures,
    transforms::Transforms,
};

// There are no cache keys for bind groups, they are created on demand
// Since changes to storages, uniforms, and textures are the reason to recreate bind groups,
// and these may be shared across multiple bind groups, we use a "create list" to track which bind groups need to be recreated
//
// Specifically, typical causes of change are:
// 1. A change in raw buffer size which causes a reallocation
// 2. A change in texture view size which causes new textures to be created
//
// That conscpicuously does not include changes to material textures
// since those are looked up via the material key and do not require a bind group recreation
/// Inputs required to rebuild bind groups.
pub struct BindGroupRecreateContext<'a> {
    pub gpu: &'a AwsmRendererWebGpu,
    pub render_texture_views: &'a RenderTextureViews,
    pub textures: &'a Textures,
    pub materials: &'a Materials,
    pub bind_group_layouts: &'a BindGroupLayouts,
    pub meshes: &'a Meshes,
    pub camera: &'a CameraBuffer,
    /// Frame-globals uniform — bound alongside camera in every pass
    /// that needs renderer-wide per-frame state (`time`, `delta_time`,
    /// `frame_count`, `resolution`). Lifetimes are identical to
    /// camera's so the binding rides on the same group.
    pub frame_globals: &'a crate::frame_globals::FrameGlobals,
    pub environment: &'a Environment,
    pub lights: &'a Lights,
    pub transforms: &'a Transforms,
    pub instances: &'a Instances,
    pub anti_aliasing: &'a AntiAliasing,
    pub shadows: &'a Shadows,
    /// Classify-pass output buffer. Bound read-write by the classify
    /// pass; bound read-only as the per-`shader_id` tile bucket source
    /// on the opaque main bind group; consumed as indirect-args by
    /// the opaque dispatch.
    pub material_classify_buffers:
        &'a crate::render_passes::material_classify::buffers::ClassifyBuffers,
    /// `shader_id → bucket_index` LUT (§4a), bound read-only into classify
    /// as the O(1) per-pixel/per-sample bucket map.
    pub material_bucket_lut:
        &'a crate::render_passes::material_classify::bucket_lut::MaterialBucketLut,
    /// GPU light-culling froxel buffers (params uniform + per-froxel
    /// counts + flat indices + overflow counter). Bound RW on the cull
    /// pass; bound read-only by the transparent + opaque-oversized
    /// shaders that consume the per-froxel light slice.
    pub light_culling_buffers: &'a crate::render_passes::light_culling::LightCullingBuffers,
    /// Priority-3 MSAA edge-resolve composite buffer. `Some` only when
    /// MSAA is on (no edges to resolve under single-sample). Bound
    /// read-write to the classify pass (binding 4) and the per-shader
    /// edge_resolve / skybox_edge_resolve / final_blend pipelines.
    pub material_edge_buffers:
        Option<&'a crate::render_passes::material_opaque::edge_buffers::MaterialEdgeBuffers>,
    /// `EdgeBufferLayout` uniform companion. Same `Some` discipline as
    /// `material_edge_buffers`.
    pub material_edge_layout_uniform: Option<&'a web_sys::GpuBuffer>,
    /// Renderer-wide variable-length per-material data pool. Bound on
    /// the opaque + transparent main bind groups so custom-material
    /// WGSL fragments can resolve `<slot>_offset` /
    /// `<slot>_length` via `extras_load_*` helpers.
    pub extras_pool: &'a crate::dynamic_materials::extras_pool::ExtrasPool,
    /// Projection-decal subsystem. Holds the per-decal GPU buffer the
    /// `material_decal` compute pass reads at shading time. `None`
    /// when `features.decals == false` — the decal pass's bind groups
    /// are skipped in that mode.
    pub decals: Option<&'a crate::decals::Decals>,
    /// Occlusion-cull instance + visibility buffers. `None` when
    /// `features.gpu_culling == false`.
    pub occlusion_buffers: Option<&'a crate::render_passes::occlusion::buffers::OcclusionBuffers>,
    /// Full-chain HZB view used by the cull pass to sample at
    /// per-instance mip levels. `None` when
    /// `features.gpu_culling == false`.
    pub hzb_full_view: Option<web_sys::GpuTextureView>,
    /// Per-tile decal classify buckets. `None` when
    /// `features.decals == false`.
    pub decal_classify_buffers:
        Option<&'a crate::render_passes::material_decal::classify::buffers::DecalClassifyBuffers>,
    /// GPU compaction `IndirectDrawArgs` buffer. `None` when
    /// `features.gpu_culling == false`.
    pub compaction_buffers:
        Option<&'a crate::render_passes::occlusion::compaction::CompactionBuffers>,
    /// GPU mesh-pixel-coverage producer buffers. `None` when
    /// `features.coverage_lod == false`.
    pub coverage_buffers: Option<&'a crate::render_passes::coverage::buffers::CoverageBuffers>,
    /// Active feature gates — the dispatcher uses these to skip
    /// recreating bind groups for passes whose feature is disabled.
    pub features: &'a RendererFeatures,
    /// Plan B (stage 5b-shadow): the prep pass's compact per-edge-sample shadow
    /// texture (sampled view), bound at opaque group(0) binding 27 so `cs_edge`
    /// (EDGE mode) reads it. `Some` only under prep + MSAA (the prep pass owns
    /// the texture; cloned here so the recreate borrow doesn't conflict with the
    /// `&mut render_passes` the dispatcher also takes). `None` otherwise → the
    /// opaque main layout omits binding 27.
    pub prep_edge_shadow_view: Option<web_sys::GpuTextureView>,
    /// Opaque-RT mipgen pass (transmission background mips). `Some` once the
    /// lazy pass is built. The `OpaqueMipgen` dispatch arm calls
    /// `rebuild` on it (interior-mutable `&self`), keeping its per-mip bind
    /// groups on the central `mark_create` → `recreate` path.
    pub opaque_mipgen: Option<&'a crate::opaque_mipgen::OpaqueMipgen>,
    /// `(opaque_texture, mip_count)` the mipgen build binds. `Some` only when
    /// the sticky opaque mip chain is active (`mip_count >= 2`); the dispatch
    /// arm no-ops otherwise. Owned clone of the JS texture handle (refcount
    /// bump) so it doesn't borrow `render_textures` across the recreate call.
    pub opaque_mip_info: Option<(web_sys::GpuTexture, u32)>,
}

/// Reasons to recreate bind groups.
#[derive(Hash, Debug, Clone, PartialEq, Eq, EnumIter)]
pub enum BindGroupCreate {
    CameraInitOnly,
    /// TAA: the unjittered HUD camera twin was created or dropped
    /// (`CameraBuffer::hud_gpu_buffer`). The geometry camera group and the
    /// masked group 0 carry a HUD variant. Never fires without TAA.
    CameraHud,
    LightsResize,
    LightsInfoCreate,
    BrdfLutTextures,
    IblTextures,
    EnvironmentSkyboxCreate,
    TransformsResize,
    /// TAA: the shared previous-frame buffer (transforms, joint matrices,
    /// morph weights) was created, regrown or dropped. The geometry pass's
    /// TAA-variant group 1 binds it. Never fires with TAA off.
    MotionHistoryBuffers,
    GeometryMorphTargetWeightsResize,
    /// The buffer with the geometry-morph targets and the skin joint
    /// indices/weights grew.
    DeformDataResize,
    MaterialMorphTargetWeightsResize,
    MaterialMorphTargetValuesResize,
    SkinJointMatricesResize,
    GeometryMeshMetaResize,
    MaterialMeshMetaResize,
    /// Merged geometry pool was reallocated — opaque main must rebind
    /// the new buffer handle (transparent's vertex/index buffers are
    /// bound per-draw via setVertexBuffer / setIndexBuffer, so its
    /// main bind group is unaffected).
    MeshGeometryPoolResize,
    /// Occlusion-cull instance / visibility buffers were reallocated.
    /// Only the cull pass's bind group binds them.
    OcclusionBuffersResize,
    /// Software-BVH BLAS/TLAS storage buffers were reallocated — the SSR
    /// bvh_trace bind group binds them and must rebuild.
    SsrBvhBuffers,
    /// Decal classify buckets were reallocated (viewport tile-count
    /// grew). The classify pass + decal shading pass both rebind.
    DecalClassifyBuffersResize,
    /// Compaction `IndirectDrawArgs` buffer was reallocated. Only the
    /// compaction pass binds it.
    CompactionBuffersResize,
    /// GPU coverage `counts_buffer` was reallocated. Only the
    /// coverage pass binds it.
    CoverageBuffersResize,
    /// Opaque-RT mipgen per-mip views + bind groups are stale — the
    /// opaque texture was (re)allocated with a mip chain, or its
    /// identity/size changed. Fired by the render loop's early phase off
    /// `OpaqueMipgen::needs_rebuild`; the build runs in `recreate` so this
    /// pass's bind-group creation flows through the central ledger like
    /// every other, instead of being built inline mid-frame.
    OpaqueMipgen,
    /// The three EVSM shadow compute bind groups (moment-write + blur H/V)
    /// are stale — the shadow resource-recreate path reallocated a cascade /
    /// EVSM-atlas / ping-pong view they bind. Fired from
    /// `Shadows::apply_pending_resource_recreate`; the rebuild runs in
    /// `recreate` (`Shadows::recreate_evsm_bind_groups`) so, like every other
    /// bind group, creation flows through the ledger instead of inline in the
    /// resource path. NOT in the initial seed — the eager construction build
    /// covers frame 0; this only fires on later atlas/cascade resizes.
    ShadowEvsmBindGroups,
    MaterialResize,
    TextureViewRecreate,
    TexturePool,
    TextureTransformsResize,
    AntiAliasingChange,
    /// Per-instance attribute storage buffer was reallocated; opaque + transparent
    /// shading bind groups must re-bind the new buffer.
    InstanceAttributesResize,
    /// Shadow atlas, EVSM atlas, cube array, or descriptors buffer was recreated;
    /// the opaque + transparent shading bind groups must re-bind the new resources.
    ShadowsResourcesChange,
    /// Classify output buffer was (re)allocated (first frame, or
    /// viewport resize bumped the tile count past current capacity).
    /// The classify pass's bind group and the opaque main bind group
    /// (which reads the classify output for the tile lookup) must
    /// re-bind the new buffer.
    MaterialClassifyBuffersResize,
    /// Decals GPU buffer was re-allocated (capacity grew). The decal
    /// pass's main bind group must re-bind the new buffer handle.
    /// In v1 the buffer is fixed-capacity so this event never fires;
    /// kept here so a future dynamic-resize path (when MAX_DECAL_COUNT
    /// becomes a per-frame value) doesn't need to add a new variant.
    DecalsResize,
    /// The `extras_pool` GPU buffer was replaced by a bigger one, and
    /// destroyed: every bind group holding it must be rebuilt.
    ExtrasPoolResize,
    /// GPU light-culling froxel buffers were (re)allocated — either
    /// because the viewport tile count grew, or because the auto-grow
    /// path bumped `max_per_froxel_capacity`. The cull pass rebinds
    /// the new buffer handles; the transparent + opaque main bind
    /// groups also rebind (Phase 1C / Phase 2 of the light-culling
    /// plan land the consumer-side bindings).
    LightCullingFroxelsResize,
    /// MSAA edge-resolve `data_buffer` / `args_buffer` (and the
    /// `EdgeBufferLayout` uniform companion) were reallocated —
    /// `MaterialEdgeBuffers::ensure_bucket_count` grew them, or
    /// `set_max_edge_budget` bumped the budget after an overflow. The
    /// prep-edge group(3), the opaque unified-shade group(3), and the
    /// opaque final-blend group(0) all bind those buffers and must
    /// rebind the new handles. (Resize + shadow-atlas changes are
    /// covered by `TextureViewRecreate` / `ShadowsResourcesChange`;
    /// MSAA on/off by `AntiAliasingChange` — this variant is only the
    /// edge-buffer-grow trigger.)
    MaterialEdgeResize,
    /// TAA: the resolve's previous-depth texture was swapped in after a
    /// render-size change (`TaaTextures::ensure_render_size`). Only the TAA
    /// resolve binds it. Never fires with TAA off.
    TaaResources,
}

/// Tracks pending bind group recreations.
pub struct BindGroups {
    create_list: HashSet<BindGroupCreate>,
}

impl BindGroups {
    /// Creates a bind group tracker with all groups marked dirty.
    /// Variants belonging to passes gated off by [`RendererFeatures`]
    /// are filtered out — they would otherwise fire on the first
    /// frame and try to bind resources that were never allocated.
    pub fn new(features: &RendererFeatures) -> Self {
        let create_list = BindGroupCreate::iter()
            .filter(|v| match v {
                BindGroupCreate::OcclusionBuffersResize
                | BindGroupCreate::CompactionBuffersResize => features.gpu_culling,
                BindGroupCreate::DecalsResize | BindGroupCreate::DecalClassifyBuffersResize => {
                    features.decals
                }
                // Built eagerly in `Shadows` construction; the ledger only
                // rebuilds them on later resource-recreate, never on the
                // initial seed (which has no reallocated views to bind).
                BindGroupCreate::ShadowEvsmBindGroups => false,
                _ => true,
            })
            .collect::<HashSet<_>>();
        Self { create_list }
    }

    /// Marks a bind group recreation reason.
    pub fn mark_create(&mut self, create: BindGroupCreate) {
        self.create_list.insert(create);
    }

    /// Recreates bind groups affected by pending changes.
    pub fn recreate(
        &mut self,
        ctx: BindGroupRecreateContext<'_>,
        render_passes: &mut RenderPasses,
        picker: Option<&mut Picker>,
    ) -> crate::error::Result<()> {
        if self.create_list.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.create_list);
        let result = Self::recreate_for(&pending, ctx, render_passes, picker);
        if result.is_err() {
            // Try again next frame. A forgotten mark would leave its groups on
            // a buffer that may be destroyed by now, failing every submit.
            self.create_list.extend(pending);
        }
        result
    }

    fn recreate_for(
        create_list: &HashSet<BindGroupCreate>,
        ctx: BindGroupRecreateContext<'_>,
        render_passes: &mut RenderPasses,
        picker: Option<&mut Picker>,
    ) -> crate::error::Result<()> {
        #[derive(Hash, Debug, Clone, Copy, PartialEq, Eq)]
        enum FunctionToCall {
            GeometryCamera,
            GeometryTransformMaterials,
            GeometryMeta,
            GeometryAnimation,
            GeometryMasked,
            ShadowMasked,
            Hzb,
            Occlusion,
            OcclusionCompaction,
            Coverage,
            MaterialClassify,
            /// Opaque-RT mipgen per-mip bind groups — built ahead of the
            /// per-frame dispatch, no longer created inline in `record`.
            OpaqueMipgen,
            /// EVSM shadow compute bind groups (moment-write + blur H/V),
            /// rebuilt via `Shadows::recreate_evsm_bind_groups` instead of
            /// inline in the shadow resource-recreate path.
            ShadowEvsm,
            MaterialPrep,
            /// Prep-edge group(3) — the `cs_prep_edge` compute pass's
            /// per-frame-until-now edge bind group, now cached + event-driven.
            MaterialPrepEdge,
            /// Opaque unified-shade group(3) + final-blend group(0) — the two
            /// edge bind groups the opaque pass built inline every frame.
            MaterialOpaqueEdge,
            MaterialDecalMain,
            MaterialDecalComposite,
            MaterialDecalClassify,
            MaterialDecalTextures,
            OpaqueMain,
            OpaqueLights,
            OpaqueTextures,
            OpaqueShadows,
            TransparentMain,
            TransparentMeshMaterial,
            TransparentLights,
            TransparentTextures,
            TransparentShadows,
            LightCulling,
            Bloom,
            Volumetrics,
            Smaa,
            Ssr,
            Taa,
            /// TAA fallback velocity overlay's group 2 (meta, identity
            /// targets, velocity; no-op while the pass is `None`).
            TaaOverlay,
            Effects,
            Display,
            Picker,
        }

        let mut functions_to_call = HashSet::new();

        // A buffer that is replaced is destroyed soon after. Every group that
        // binds it has to be listed here: one that keeps the old buffer makes
        // every later submit fail. The live-buffer-growth check in player-tests
        // covers the ones a running scene can grow.
        for create in create_list {
            match create {
                BindGroupCreate::CameraHud => {
                    functions_to_call.insert(FunctionToCall::GeometryCamera);
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                }
                BindGroupCreate::CameraInitOnly => {
                    functions_to_call.insert(FunctionToCall::GeometryCamera);
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                }
                BindGroupCreate::LightsInfoCreate => {
                    functions_to_call.insert(FunctionToCall::OpaqueLights);
                    functions_to_call.insert(FunctionToCall::TransparentLights);
                    // Prep's group(1) binds lights_info / lights (Stage 3b).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                }
                BindGroupCreate::LightsResize => {
                    functions_to_call.insert(FunctionToCall::OpaqueLights);
                    functions_to_call.insert(FunctionToCall::TransparentLights);
                    // Prep's group(1) binds the punctual-light buffer (Stage 3b).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                }
                BindGroupCreate::TransformsResize => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::GeometryTransformMaterials);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                    functions_to_call.insert(FunctionToCall::TransparentMeshMaterial);
                    // TAA prep-pass fallback: cs_prep binds the transforms.
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                }
                BindGroupCreate::MaterialResize => {
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                    functions_to_call.insert(FunctionToCall::GeometryTransformMaterials);
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMeshMaterial);
                    // The deferred material-classify pass binds the material
                    // data buffer (`materials.gpu_buffer`, slot 2) to read each
                    // material's shader_id when bucketing tiles. Materials
                    // register asynchronously during a scene load, so this
                    // buffer reallocates mid-load; without rebinding, classify
                    // reads stale material data, misclassifies, and emits zero
                    // workgroups for the live buckets — the indirect opaque
                    // shading dispatch then covers no tiles and the geometry
                    // renders black until an unrelated event (e.g. a viewport
                    // resize) rebuilds the classify bind group.
                    functions_to_call.insert(FunctionToCall::MaterialClassify);
                }
                BindGroupCreate::MotionHistoryBuffers => {
                    functions_to_call.insert(FunctionToCall::GeometryTransformMaterials);
                    // TAA prep-pass fallback: cs_prep binds the previous
                    // transforms.
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                }
                BindGroupCreate::GeometryMeshMetaResize => {
                    functions_to_call.insert(FunctionToCall::GeometryMeta);
                    functions_to_call.insert(FunctionToCall::TaaOverlay);
                    functions_to_call.insert(FunctionToCall::TransparentMeshMaterial);
                }
                BindGroupCreate::GeometryMorphTargetWeightsResize
                | BindGroupCreate::DeformDataResize
                | BindGroupCreate::SkinJointMatricesResize => {
                    functions_to_call.insert(FunctionToCall::GeometryAnimation);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                }
                BindGroupCreate::TextureViewRecreate => {
                    functions_to_call.insert(FunctionToCall::Hzb);
                    functions_to_call.insert(FunctionToCall::Occlusion);
                    functions_to_call.insert(FunctionToCall::LightCulling);
                    functions_to_call.insert(FunctionToCall::MaterialClassify);
                    // Prep binds the visibility + barycentric views and its own
                    // output storage textures (all recreated on resize). No-op
                    // when prep is off (the dispatch arm skips when `None`).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                    functions_to_call.insert(FunctionToCall::MaterialDecalMain);
                    functions_to_call.insert(FunctionToCall::MaterialDecalComposite);
                    // The decal classify bind group binds the HZB view
                    // when `gpu_culling && decals`; rebuild on every
                    // HZB view recreate. No-op when the HZB is off
                    // (the dispatcher filter below short-circuits).
                    functions_to_call.insert(FunctionToCall::MaterialDecalClassify);
                    functions_to_call.insert(FunctionToCall::Display);
                    functions_to_call.insert(FunctionToCall::Effects);
                    // Bloom pyramid pass binds composite (read) + the full-res
                    // bloom texture (write) + its per-mip pyramid views — all
                    // recreated on resize.
                    functions_to_call.insert(FunctionToCall::Bloom);
                    // The froxel volume is sized from the viewport (tiles of
                    // 16px), so a resize reallocates it and both stage bind
                    // groups have to rebind.
                    functions_to_call.insert(FunctionToCall::Volumetrics);
                    // SMAA pre-pass binds composite (read) + its edges/weights
                    // textures — all recreated on resize/toggle.
                    functions_to_call.insert(FunctionToCall::Smaa);
                    // SSR binds depth + normal + transparent (read) + the ssr
                    // target (write); all recreated on resize.
                    functions_to_call.insert(FunctionToCall::Ssr);
                    // TAA binds composite + depth + velocity (read) and its
                    // own textures; bloom / effects (above) bind its `out`.
                    // No-op while the pass is `None` (TAA off).
                    functions_to_call.insert(FunctionToCall::Taa);
                    functions_to_call.insert(FunctionToCall::TaaOverlay);
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                    functions_to_call.insert(FunctionToCall::Picker);
                    // Coverage pass binds `visibility_data`; rebuild
                    // on view recreate.
                    functions_to_call.insert(FunctionToCall::Coverage);
                    // The edge groups bind resize-recreated views: prep-edge
                    // binds edge_shadow_out; opaque shade binds edge_id; opaque
                    // final-blend binds opaque + reflection. All rebuild on
                    // resize. No-op when MSAA is off (edge buffers absent).
                    functions_to_call.insert(FunctionToCall::MaterialPrepEdge);
                    functions_to_call.insert(FunctionToCall::MaterialOpaqueEdge);
                }
                BindGroupCreate::TexturePool => {
                    functions_to_call.insert(FunctionToCall::OpaqueTextures);
                    functions_to_call.insert(FunctionToCall::TransparentTextures);
                    functions_to_call.insert(FunctionToCall::MaterialDecalTextures);
                    // Masked group-0 carries the texture pool too. NOTE: when the
                    // pool *grows* the masked layout changes — the finalize flow
                    // relayouts the bind group + recompiles the pipelines first,
                    // then marks TexturePool so this rebinds against the new layout.
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                }
                BindGroupCreate::TextureTransformsResize => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                    functions_to_call.insert(FunctionToCall::OpaqueTextures);
                    functions_to_call.insert(FunctionToCall::TransparentTextures);
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                }
                BindGroupCreate::BrdfLutTextures => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentLights);
                }
                BindGroupCreate::SsrBvhBuffers => {
                    functions_to_call.insert(FunctionToCall::Ssr);
                }
                BindGroupCreate::TaaResources => {
                    functions_to_call.insert(FunctionToCall::Taa);
                    functions_to_call.insert(FunctionToCall::TaaOverlay);
                }
                BindGroupCreate::IblTextures => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentLights);
                    // The SSR trace binds the prefiltered specular env as its
                    // miss-path fallback; a specular-slot swap must rebind
                    // the trace group or it samples a stale view.
                    functions_to_call.insert(FunctionToCall::Ssr);
                }
                BindGroupCreate::EnvironmentSkyboxCreate => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentLights);
                    // The SSR trace binds the skybox cubemap + sampler as its
                    // miss-path environment fallback; a skybox swap must
                    // rebind the trace group or it samples a stale view.
                    functions_to_call.insert(FunctionToCall::Ssr);
                }
                BindGroupCreate::MaterialMorphTargetWeightsResize => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                }
                BindGroupCreate::MaterialMorphTargetValuesResize => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                }
                BindGroupCreate::MaterialMeshMetaResize => {
                    functions_to_call.insert(FunctionToCall::MaterialDecalMain);
                    functions_to_call.insert(FunctionToCall::TransparentMeshMaterial);
                    // The TAA reactive seed reads the material meta (no-op
                    // while TAA is off); the overlay's debug counters are
                    // sized to it.
                    functions_to_call.insert(FunctionToCall::Taa);
                    functions_to_call.insert(FunctionToCall::TaaOverlay);
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                    functions_to_call.insert(FunctionToCall::Picker);
                    // The deferred material-classify pass also binds the
                    // per-mesh material-meta buffer (`meta.material_gpu_buffer`,
                    // slot 1) to map each visibility sample → shader_id when
                    // bucketing tiles. When the meta buffer is reallocated on
                    // grow, classify must rebind it too — otherwise it reads a
                    // stale buffer, misclassifies (often emitting zero
                    // workgroups for the live buckets), and the indirect opaque
                    // shading dispatch covers no tiles, so freshly-loaded
                    // geometry renders black until some unrelated event (e.g. a
                    // viewport resize) rebuilds the classify bind group.
                    functions_to_call.insert(FunctionToCall::MaterialClassify);
                    // Prep binds the per-mesh material-meta buffer (slot 3).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                }
                BindGroupCreate::MeshGeometryPoolResize => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                    // Prep binds the merged geometry pool (storage slot 2).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                }
                BindGroupCreate::AntiAliasingChange => {
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                    // Coverage pass binds a multisampled vs
                    // single-sample visibility-data view depending
                    // on the active MSAA setting.
                    functions_to_call.insert(FunctionToCall::Coverage);
                    // Edge buffers + edge textures are allocated in lockstep
                    // with MSAA: an MSAA on/off transition allocates (or drops)
                    // them, so this is the edge groups' build/rebuild trigger.
                    // Also fires from the initial create_list, giving the edge
                    // groups their first build. No-op when MSAA is off.
                    functions_to_call.insert(FunctionToCall::MaterialPrepEdge);
                    functions_to_call.insert(FunctionToCall::MaterialOpaqueEdge);
                }
                BindGroupCreate::MaterialEdgeResize => {
                    // Edge data/args buffers (+ layout uniform) grew. All three
                    // edge bind groups bind them.
                    functions_to_call.insert(FunctionToCall::MaterialPrepEdge);
                    functions_to_call.insert(FunctionToCall::MaterialOpaqueEdge);
                }
                BindGroupCreate::InstanceAttributesResize => {
                    // Per-instance attribute storage buffer is bound on the
                    // opaque + transparent main bind groups for shading lookup.
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                }
                BindGroupCreate::ShadowsResourcesChange => {
                    functions_to_call.insert(FunctionToCall::OpaqueShadows);
                    functions_to_call.insert(FunctionToCall::TransparentShadows);
                    // Prep's group(2) binds the shadow atlas / cube / cascade /
                    // EVSM views + globals (Stage 3b — prep samples shadows).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                    // The opaque unified-shade group(3) also carries the shadow
                    // bindings (the "Extended Shadows" layout) alongside the
                    // edge data/id — rebind on a shadow-resource change.
                    functions_to_call.insert(FunctionToCall::MaterialOpaqueEdge);
                    // The volumetrics shadows group binds the same atlas /
                    // cube / cascade views (via
                    // `build_shadow_bind_group_entries`), so an atlas grow or
                    // shadow-config change must rebind it too — otherwise the
                    // froxel pass keeps sampling the orphaned old atlas and
                    // beam shadows diverge from surface shadows. No-op while
                    // the pass is `None` (the dispatch arm skips).
                    functions_to_call.insert(FunctionToCall::Volumetrics);
                }
                BindGroupCreate::MaterialClassifyBuffersResize => {
                    // Classify rebuilds its own bind group; opaque
                    // main re-binds the buckets read-only.
                    functions_to_call.insert(FunctionToCall::MaterialClassify);
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                }
                BindGroupCreate::DecalsResize => {
                    // Decals buffer is bound on the decal pass's
                    // main bind group.
                    functions_to_call.insert(FunctionToCall::MaterialDecalMain);
                }
                BindGroupCreate::OcclusionBuffersResize => {
                    functions_to_call.insert(FunctionToCall::Occlusion);
                    functions_to_call.insert(FunctionToCall::OcclusionCompaction);
                }
                BindGroupCreate::CompactionBuffersResize => {
                    functions_to_call.insert(FunctionToCall::OcclusionCompaction);
                }
                BindGroupCreate::CoverageBuffersResize => {
                    functions_to_call.insert(FunctionToCall::Coverage);
                }
                BindGroupCreate::OpaqueMipgen => {
                    functions_to_call.insert(FunctionToCall::OpaqueMipgen);
                }
                BindGroupCreate::ShadowEvsmBindGroups => {
                    functions_to_call.insert(FunctionToCall::ShadowEvsm);
                }
                BindGroupCreate::DecalClassifyBuffersResize => {
                    functions_to_call.insert(FunctionToCall::MaterialDecalClassify);
                    functions_to_call.insert(FunctionToCall::MaterialDecalMain);
                }
                BindGroupCreate::ExtrasPoolResize => {
                    // The pool backs buffer slots: bound on the opaque and
                    // transparent main groups, and on the masked groups that
                    // vertex-hook geometry, overlay and shadow draws use. The
                    // old buffer is destroyed, so a group left out here would
                    // fail every submit.
                    functions_to_call.insert(FunctionToCall::GeometryMasked);
                    functions_to_call.insert(FunctionToCall::ShadowMasked);
                    functions_to_call.insert(FunctionToCall::OpaqueMain);
                    functions_to_call.insert(FunctionToCall::TransparentMain);
                }
                BindGroupCreate::LightCullingFroxelsResize => {
                    // Cull pass owns the froxel buffers; on resize it
                    // must re-bind them. The merged `storage_buffer` +
                    // `params_buffer` are also bound on the opaque /
                    // transparent **lights** bind groups (via
                    // `recreate_lights`), NOT the main bind groups —
                    // `recreate_main` binds only frame_globals +
                    // extras_pool. So the consumer fan-out must target
                    // OpaqueLights / TransparentLights, otherwise the
                    // lights bind groups keep a stale buffer handle
                    // after every viewport / mesh-indices / per-froxel
                    // capacity resize.
                    functions_to_call.insert(FunctionToCall::LightCulling);
                    functions_to_call.insert(FunctionToCall::OpaqueLights);
                    functions_to_call.insert(FunctionToCall::TransparentLights);
                    // Prep's group(1) binds lights_storage + cull_params, both
                    // reallocated on a froxel-buffer resize (Stage 3b).
                    functions_to_call.insert(FunctionToCall::MaterialPrep);
                    // The volumetrics lights group binds the same merged
                    // `storage_buffer` + `params_buffer` (`inject`'s froxel
                    // walk reads the culled light lists). A per-froxel
                    // capacity grow reallocates both with NO viewport change
                    // — no `TextureViewRecreate` fires — so without this the
                    // medium keeps walking the orphaned old buffers until a
                    // resize. No-op while the pass is `None`.
                    functions_to_call.insert(FunctionToCall::Volumetrics);
                }
            }
        }

        // Gate the function calls for passes whose feature is off.
        // The dispatcher receives events from unrelated resources
        // (e.g. `TextureViewRecreate` fires for every pass that owns
        // a texture-view-dependent bind group, including the HZB /
        // occlusion / decal passes); without this filter, the
        // recreators would try to bind buffers / texture views that
        // were never allocated.
        let features = ctx.features;
        let mut picker = picker;
        let picker_present = picker.is_some();
        let visibility_path = !features.opaque_path.is_forward();
        let allow_function = |f: FunctionToCall| match f {
            // The passes the forward path does not run.
            FunctionToCall::GeometryMasked
            | FunctionToCall::MaterialClassify
            | FunctionToCall::MaterialPrep
            | FunctionToCall::MaterialPrepEdge
            | FunctionToCall::MaterialOpaqueEdge
            | FunctionToCall::OpaqueLights
            | FunctionToCall::OpaqueTextures
            | FunctionToCall::OpaqueShadows => visibility_path,
            FunctionToCall::Hzb
            | FunctionToCall::Occlusion
            | FunctionToCall::OcclusionCompaction => features.gpu_culling,
            FunctionToCall::MaterialDecalMain
            | FunctionToCall::MaterialDecalComposite
            | FunctionToCall::MaterialDecalClassify
            | FunctionToCall::MaterialDecalTextures => features.decals,
            FunctionToCall::Picker => picker_present,
            _ => true,
        };

        for f in functions_to_call.into_iter().filter(|f| allow_function(*f)) {
            match f {
                FunctionToCall::GeometryCamera => {
                    render_passes.geometry.bind_groups.camera.recreate(&ctx)?;
                }
                FunctionToCall::GeometryTransformMaterials => {
                    render_passes
                        .geometry
                        .bind_groups
                        .transforms
                        .recreate(&ctx)?;
                }
                FunctionToCall::GeometryMeta => {
                    render_passes.geometry.bind_groups.meta.recreate(&ctx)?;
                }
                FunctionToCall::GeometryAnimation => {
                    render_passes
                        .geometry
                        .bind_groups
                        .animation
                        .recreate(&ctx)?;
                }
                FunctionToCall::GeometryMasked => {
                    // Masked group-0 binds camera/frame_globals + materials,
                    // material_mesh_metas, the merged geometry pool,
                    // texture_transforms and the texture pool — so it recreates
                    // on the union of those buffers' resize events (see the
                    // fan-out above).
                    render_passes.geometry.masked_bind_group.recreate(&ctx)?;
                }
                FunctionToCall::ShadowMasked => {
                    // Masked-shadow group-0 binds shadow_view (from
                    // `ctx.shadows`) + materials, material_mesh_metas, the merged
                    // geometry pool, texture_transforms and the texture pool —
                    // the same resize-event union as the geometry masked group.
                    render_passes.shadow_masked.bind_group.recreate(&ctx)?;
                }
                FunctionToCall::OpaqueMain => {
                    if let Some(sky) = render_passes.forward_sky.as_mut() {
                        sky.recreate(&ctx)?;
                    } else {
                        render_passes
                            .material_opaque
                            .bind_groups
                            .recreate_main(&ctx)?;
                    }
                }
                FunctionToCall::OpaqueLights => {
                    render_passes
                        .material_opaque
                        .bind_groups
                        .recreate_lights(&ctx)?;
                }
                FunctionToCall::OpaqueTextures => {
                    render_passes
                        .material_opaque
                        .bind_groups
                        .recreate_texture_pool(&ctx)?;
                }
                FunctionToCall::OpaqueShadows => {
                    render_passes
                        .material_opaque
                        .bind_groups
                        .recreate_shadows(&ctx)?;
                }
                FunctionToCall::TransparentShadows => {
                    render_passes
                        .material_transparent
                        .bind_groups
                        .recreate_shadows(&ctx)?;
                }
                FunctionToCall::TransparentMain => {
                    render_passes
                        .material_transparent
                        .bind_groups
                        .recreate_main(&ctx)?;
                }
                FunctionToCall::TransparentMeshMaterial => {
                    render_passes
                        .material_transparent
                        .bind_groups
                        .recreate_mesh_material(&ctx)?;
                }
                FunctionToCall::TransparentLights => {
                    // 16.B folded `lights` into `main` on the transparent
                    // pipeline; the upstream signal still fires, but it
                    // now routes through `recreate_main` so the merged
                    // group picks up the new IBL / light buffer views.
                    render_passes
                        .material_transparent
                        .bind_groups
                        .recreate_main(&ctx)?;
                }
                FunctionToCall::TransparentTextures => {
                    render_passes
                        .material_transparent
                        .bind_groups
                        .recreate_texture_pool(&ctx)?;
                }
                FunctionToCall::LightCulling => {
                    render_passes.light_culling.bind_groups.recreate(&ctx)?;
                }
                FunctionToCall::Hzb => {
                    // `allow_function` already gated this on
                    // `features.gpu_culling`; the unwrap is sound.
                    let hzb = render_passes
                        .hzb
                        .as_mut()
                        .expect("HZB pass missing despite gpu_culling feature on");
                    hzb.bind_groups.recreate(&ctx, &hzb.texture)?;
                }
                FunctionToCall::Occlusion => {
                    render_passes
                        .occlusion
                        .as_mut()
                        .expect("Occlusion pass missing despite gpu_culling feature on")
                        .bind_groups
                        .recreate(&ctx)?;
                }
                FunctionToCall::OcclusionCompaction => {
                    render_passes
                        .occlusion_compaction
                        .as_mut()
                        .expect("Compaction pass missing despite gpu_culling feature on")
                        .bind_groups
                        .recreate(&ctx)?;
                }
                FunctionToCall::MaterialClassify => {
                    render_passes.material_classify.bind_groups.recreate(&ctx)?;
                }
                FunctionToCall::MaterialPrep => {
                    // Skip when prep is disabled (`None`) — the output storage
                    // textures don't exist, so there's nothing to (re)bind.
                    if let Some(prep) = render_passes.material_prep.as_mut() {
                        prep.bind_groups.recreate(&ctx)?;
                    }
                }
                FunctionToCall::MaterialPrepEdge => {
                    // Prep-edge group(3). No-op inside when MSAA is off (edge
                    // buffers / edge_shadow absent) — leaves the cached group
                    // `None`, which `render_edge` never fetches in that mode.
                    if let Some(prep) = render_passes.material_prep.as_mut() {
                        prep.recreate_edge_bind_group(&ctx)?;
                    }
                }
                FunctionToCall::MaterialOpaqueEdge => {
                    // Opaque unified-shade group(3) + final-blend group(0).
                    // No-op inside when MSAA is off / edge resources absent.
                    render_passes
                        .material_opaque
                        .recreate_edge_bind_groups(&ctx)?;
                }
                FunctionToCall::Coverage => {
                    // Only rebuild the bind group that matches the
                    // current MSAA setting. Building both would bind
                    // a multisampled visibility_data view through a
                    // single-sample layout (or vice versa) →
                    // validation error. The render-time `render()`
                    // path picks the matching variant; the inactive
                    // variant's bind group stays `None` and is
                    // ignored.
                    if let Some(coverage) = render_passes.coverage.as_mut() {
                        if ctx.anti_aliasing.msaa_sample_count.is_some() {
                            coverage.bind_groups_multisampled.recreate(&ctx)?;
                        } else {
                            coverage.bind_groups_singlesampled.recreate(&ctx)?;
                        }
                    }
                }
                FunctionToCall::OpaqueMipgen => {
                    // Build the per-mip views + bind groups against the current
                    // opaque texture. `opaque_mipgen` is `Some` once the lazy
                    // pass exists; `opaque_mip_info` is `Some` only when the
                    // sticky mip chain is active (`mip_count >= 2`). Either
                    // being `None` (e.g. the first-frame create_list fires this
                    // before transmission is ever used) makes it a no-op.
                    if let (Some(mipgen), Some((tex, mip_count))) =
                        (ctx.opaque_mipgen, ctx.opaque_mip_info.as_ref())
                    {
                        mipgen.rebuild(ctx.gpu, tex, *mip_count)?;
                    }
                }
                FunctionToCall::ShadowEvsm => {
                    // Rebuild the three EVSM shadow bind groups against the
                    // views the resource-recreate path just reallocated
                    // (interior-mutable, so shared `ctx.shadows` suffices).
                    ctx.shadows
                        .recreate_evsm_bind_groups(ctx.gpu, ctx.bind_group_layouts)?;
                }
                FunctionToCall::MaterialDecalMain => {
                    render_passes
                        .material_decal
                        .as_mut()
                        .expect("Decal pass missing despite decals feature on")
                        .bind_groups
                        .recreate_main(&ctx)?;
                }
                FunctionToCall::MaterialDecalComposite => {
                    // Deferred-boot: composite may not be compiled yet — its
                    // eventual `new()` builds bind groups against the
                    // then-current views, so skipping here loses nothing.
                    if let Some(composite) = render_passes
                        .material_decal
                        .as_mut()
                        .expect("Decal pass missing despite decals feature on")
                        .composite
                        .as_mut()
                    {
                        composite.recreate(&ctx)?;
                    }
                }
                FunctionToCall::MaterialDecalClassify => {
                    render_passes
                        .material_decal
                        .as_mut()
                        .expect("Decal pass missing despite decals feature on")
                        .classify_pass
                        .bind_groups
                        .recreate(&ctx)?;
                }
                FunctionToCall::MaterialDecalTextures => {
                    render_passes
                        .material_decal
                        .as_mut()
                        .expect("Decal pass missing despite decals feature on")
                        .bind_groups
                        .recreate_texture_pool(&ctx)?;
                }
                FunctionToCall::Smaa => {
                    // Lazy pass: `None` while SMAA is off (dropped on disable —
                    // zero-cost). Rebind against the live composite + its own
                    // textures.
                    if let Some(smaa) = render_passes.smaa.as_mut() {
                        let crate::render_passes::smaa::render_pass::SmaaRenderPass {
                            bind_groups,
                            textures,
                            ..
                        } = smaa;
                        bind_groups.recreate(&ctx, textures)?;
                    }
                }
                FunctionToCall::Bloom => {
                    // Lazy pass: `None` until bloom is first enabled — its
                    // eventual construction marks `TextureViewRecreate`, so
                    // this arm runs against the live views right after.
                    // In TAA mode bloom reads the resolve's output (RCAS's
                    // while sharpening is on) instead of
                    // `composite` (cheap JS-handle clone, as for SMAA below).
                    // Unless `TaaConfig::bloom_source` says this frame's HDR
                    // render (`composite`): see `TaaBloomSource`.
                    let resolved =
                        ctx.anti_aliasing.taa.as_ref().is_some_and(|t| {
                            t.bloom_source == crate::taa::TaaBloomSource::Resolved
                        });
                    let taa_out = render_passes
                        .taa
                        .as_ref()
                        .filter(|_| resolved)
                        .map(|t| t.final_view().clone());
                    // `Stabilized`: the prefilter also reads TAA's motion
                    // vectors, depth (which pixels are sky) and the
                    // resolve's own output as a guide (`taa_out`, not the
                    // sharpened image; the HUD is drawn after bloom then).
                    let stabilize_views = render_passes
                        .taa
                        .as_ref()
                        .filter(|_| {
                            crate::render_passes::bloom::render_pass::wants_stabilize(
                                ctx.anti_aliasing,
                            )
                        })
                        .map(|t| t.textures.out_view.clone())
                        .zip(ctx.render_texture_views.velocity.clone());
                    if let Some(bloom) = render_passes.bloom.as_mut() {
                        // Split-borrow: bind_groups (mut) vs texture/params (shared).
                        let crate::render_passes::bloom::render_pass::BloomRenderPass {
                            bind_groups,
                            texture,
                            params,
                            stabilize,
                            ..
                        } = bloom;
                        bind_groups.recreate(
                            &ctx,
                            texture,
                            &params.gpu_buffer,
                            taa_out.as_ref(),
                            stabilize.as_mut().map(|s| {
                                (
                                    s,
                                    stabilize_views.as_ref().map(|(resolved, velocity)| {
                                        crate::render_passes::bloom::stabilize::BloomStabilizeInputs {
                                            velocity,
                                            resolved,
                                            depth: &ctx.render_texture_views.depth,
                                            camera: &ctx.camera.gpu_buffer,
                                        }
                                    }),
                                )
                            }),
                        )?;
                    }
                }
                FunctionToCall::Volumetrics => {
                    // Lazy pass: `None` until haze mode is first set to
                    // Volumetric (same flow as bloom above).
                    if let Some(volumetrics) = render_passes.volumetrics.as_mut() {
                        let crate::render_passes::volumetrics::render_pass::VolumetricsRenderPass {
                            bind_groups,
                            texture,
                            params,
                            ..
                        } = volumetrics;
                        bind_groups.recreate(&ctx, texture, &params.gpu_buffer)?;
                    }
                }
                FunctionToCall::Ssr => {
                    // Lazy pass: `None` until SSR is first enabled (same flow
                    // as bloom above).
                    if let Some(ssr) = render_passes.ssr.as_mut() {
                        let crate::render_passes::ssr::render_pass::SsrRenderPass {
                            bind_groups,
                            params,
                            composite,
                            tlas,
                            ..
                        } = ssr;
                        bind_groups.recreate(&ctx, &params.gpu_buffer, &tlas.gpu_buffer)?;
                        composite.recreate(&ctx)?;
                    }
                }
                FunctionToCall::Taa => {
                    // Lazy pass: `None` while TAA is off (dropped on disable).
                    if let Some(taa) = render_passes.taa.as_mut() {
                        let crate::render_passes::taa::render_pass::TaaRenderPass {
                            bind_groups,
                            params,
                            textures,
                            reactive_seed,
                            rcas,
                            dof_pre,
                            ..
                        } = taa;
                        // DoF before the resolve: the resolve reads its output
                        // instead of `composite` (bloom's `CurrentFrame` source
                        // still reads `composite`, pre-DoF).
                        if let Some(dof_pre) = dof_pre.as_mut() {
                            dof_pre.recreate(
                                ctx.gpu,
                                &ctx.render_texture_views.composite,
                                &ctx.render_texture_views.depth,
                                &ctx.camera.gpu_buffer,
                            )?;
                        }
                        bind_groups.recreate(
                            &ctx,
                            textures,
                            &params.gpu_buffer,
                            dof_pre.as_ref().and_then(|d| d.out_view()),
                        )?;
                        if let Some(seed) = reactive_seed.as_mut() {
                            seed.recreate(&ctx)?;
                        }
                        if let (Some(rcas), Some(reactive)) =
                            (rcas.as_mut(), ctx.render_texture_views.reactive.as_ref())
                        {
                            rcas.recreate(ctx.gpu, &textures.out_view, reactive)?;
                        }
                    }
                }
                FunctionToCall::TaaOverlay => {
                    if let Some(overlay) = render_passes.taa_overlay.as_mut() {
                        overlay.recreate(&ctx)?;
                    }
                }
                FunctionToCall::Effects => {
                    // Cheap JS-handle clone dodges the smaa/effects split borrow.
                    let weights_view = render_passes
                        .smaa
                        .as_ref()
                        .map(|s| s.textures.weights_view.clone());
                    // Same trick for the volumetrics volume — `None` while the
                    // lazy pass doesn't exist, which binds the 1×1×1 dummy.
                    let volume_view = render_passes
                        .volumetrics
                        .as_ref()
                        .map(|v| v.texture.integrated_sample_view.clone());
                    // In TAA mode effects reads the resolve's output (RCAS's
                    // while sharpening is on; post
                    // size) instead of `composite`.
                    let taa_out = render_passes.taa.as_ref().map(|t| t.final_view().clone());
                    // Destructure so the atmosphere uniform and the bind groups
                    // borrow disjointly (same shape as the SSR arm above).
                    let crate::render_passes::effects::render_pass::EffectsRenderPass {
                        bind_groups,
                        atmosphere_params,
                        pipelines,
                    } = &mut render_passes.effects;
                    bind_groups.recreate(
                        &ctx,
                        weights_view.as_ref(),
                        &atmosphere_params.gpu_buffer,
                        volume_view.as_ref(),
                        pipelines.dof_prepare_pipeline().is_some(),
                        taa_out.as_ref(),
                    )?;
                }
                FunctionToCall::Display => {
                    render_passes.display.bind_groups.recreate(&ctx)?;
                }
                FunctionToCall::Picker => {
                    // Guarded above by `allow_function`'s
                    // `picker_present` check, but we still need to
                    // dereference the Option for the call site.
                    if let Some(p) = picker.as_mut() {
                        p.recreate_bind_group(&ctx)?;
                    }
                }
            }
        }

        Ok(())
    }
}

/// Bind group errors.
#[derive(Error, Debug)]
pub enum AwsmBindGroupError {
    #[error("[bind group] bind group not found for {0}")]
    NotFound(String),

    #[error("[bind group] texture pool placeholder {0} missing (neutrals not uploaded yet)")]
    TexturePoolPlaceholderMissing(&'static str),
}
