//! High-level `AwsmRenderer` type, its builder, and core impls.
//! Module tree + crate attributes live in [`crate`] (lib.rs);
//! this file holds the logic. `use crate::*` brings the crate-root
//! module names + re-exports into scope so the original crate-root-
//! relative paths resolve unchanged.

use crate::*;
use std::sync::LazyLock;

use awsm_renderer_core::{
    brdf_lut::generate::{BrdfLut, BrdfLutOptions},
    command::color::Color,
    compatibility::CompatibilityRequirements,
    cubemap::images::CubemapBitmapColors,
    renderer::{AwsmRendererWebGpu, AwsmRendererWebGpuBuilder},
};
use bind_groups::BindGroups;
use camera::CameraBuffer;
use instances::Instances;
use light_buckets::LightMeshBuckets;
use lights::Lights;
use materials::Materials;
use meshes::Meshes;
use pipelines::Pipelines;
use scene_spatial::SceneSpatial;
use shaders::Shaders;
use textures::Textures;
use transforms::Transforms;

use crate::{
    anti_alias::AntiAliasing,
    bind_group_layout::BindGroupLayouts,
    debug::AwsmRendererLogging,
    environment::{Environment, Skybox},
    features::RendererFeatures,
    lights::ibl::{Ibl, IblTexture},
    meshes::MeshKey,
    picker::Picker,
    pipeline_layouts::PipelineLayouts,
    post_process::PostProcessing,
    render_passes::{lines::LineRenderer, RenderPassInitContext, RenderPasses},
    render_textures::{RenderTextureFormats, RenderTextures},
};

/// Per-frame state for the GPU coverage readback loop.
///
/// The renderer dispatches `coverage` after geometry, copies the
/// counts into a CPU-mappable buffer, and kicks a `mapAsync` that
/// resolves on a future frame. To keep the path single-buffered,
/// `inflight` short-circuits the next kick while a prior `mapAsync`
/// hasn't yet resolved; `pending_snapshot` carries the resolved
/// `(MeshKey, count)` pairs back to the next render frame which
/// calls `MeshCoverage::ingest`.
#[derive(Default)]
pub struct CoverageReadbackState {
    pub inflight: bool,
    pub pending_snapshot: Option<Vec<(MeshKey, u32)>>,
}

/// Verification of the Phase B per-cluster GPU cut+compaction: reads
/// `draw_args.index_count` back and logs the drawn cut size (a sanity check vs the
/// tested `select_cut_per_cluster`). `inflight` single-buffers the `mapAsync`.
/// Opt-in: only while the GPU timing tier (`AwsmRendererLogging::gpu`) is on.
/// Re-fires on a cadence (frame 5, then every 30) — NOT one-shot — so the drawn cut
/// is observable as the camera/scene change (Gap-B paging A2 + the A3 cut-vs-source
/// numbers); the async handler logs only when the value changes (`last_value`,
/// init `-1`).
pub struct ClusterCutReadback {
    pub inflight: bool,
    pub frames: u64,
    pub last_value: i64,
}

impl Default for ClusterCutReadback {
    fn default() -> Self {
        Self {
            inflight: false,
            frames: 0,
            last_value: -1,
        }
    }
}

/// Per-frame state for the MSAA edge-budget overflow readback loop.
///
/// The render frame copies 8 bytes
/// (`edge_count`, `edge_overflow_count`) from
/// [`crate::render_passes::material_opaque::edge_buffers::MaterialEdgeBuffers::data_buffer`]
/// into a CPU-mappable buffer, then kicks `mapAsync`. When the read
/// resolves, the next frame's preamble inspects
/// `pending_overflow_count`: if > 0, the renderer calls
/// [`crate::AwsmRenderer::set_max_edge_budget`]`(current * 2)` so
/// subsequent frames have headroom. Single-buffered (`inflight`
/// gates the next kick) — under high mapping latency we lose one
/// frame's signal rather than ringing a buffer.
#[derive(Default)]
pub struct EdgeOverflowReadbackState {
    /// `true` while a `mapAsync` is in flight against
    /// `MaterialEdgeBuffers::overflow_readback_buffer`. Subsequent
    /// frames skip the copy + kick until the prior resolves.
    pub inflight: bool,
    /// Pending `(edge_count, edge_overflow_count)` snapshot from the
    /// most recently resolved `mapAsync`. Ingested at the top of the
    /// next render (set to `None` after reading).
    pub pending_overflow_count: Option<(u32, u32)>,
}

/// Mirror of [`EdgeOverflowReadbackState`] for the GPU light-culling
/// per-froxel capacity auto-grow loop. The cull shader atomic-adds
/// into `LightCullingBuffers::overflow_buffer` every time it bumps a
/// froxel's count past `max_per_froxel_capacity`; the host records a
/// `copy_buffer_to_buffer` into the per-frame command encoder, then
/// `mapAsync`'s the staging copy. When the resolved value is non-zero,
/// the next render preamble calls
/// [`crate::AwsmRenderer::set_max_per_froxel_capacity`]`(current * 2)`
/// so subsequent frames have headroom. Single-buffered (`inflight`
/// gates the next kick).
#[derive(Default)]
pub struct FroxelOverflowReadbackState {
    /// `true` while a `mapAsync` is in flight against
    /// `LightCullingBuffers::overflow_readback_buffer`. Subsequent
    /// frames skip the copy + kick until the prior resolves.
    pub inflight: bool,
    /// Pending `overflow_count` snapshot from the most recently
    /// resolved `mapAsync`. Ingested at the top of the next render
    /// (set to `None` after reading).
    pub pending_overflow_count: Option<u32>,
}

/// Main renderer state and GPU resources.
pub struct AwsmRenderer {
    pub gpu: core::renderer::AwsmRendererWebGpu,
    pub bind_group_layouts: BindGroupLayouts,
    pub bind_groups: BindGroups,
    pub meshes: Meshes,
    pub camera: CameraBuffer,
    /// Renderer-wide per-frame uniform — `time`, `delta_time`,
    /// `frame_count`, `resolution`. Updated once per `render()` call and
    /// bound alongside the camera uniform in every shader pass. See
    /// [`crate::frame_globals`] and [`AwsmRenderer::frame_globals`].
    pub frame_globals: crate::frame_globals::FrameGlobals,
    pub transforms: Transforms,
    pub instances: Instances,
    /// Renderer-owned spatial index over every mesh's world-space AABB.
    /// Mirrors `Mesh::world_aabb`. Drives camera-frustum culling,
    /// per-view shadow culling, and the per-mesh light-overlap query.
    pub scene_spatial: SceneSpatial,
    /// Per-light → per-mesh AABB-overlap buckets, rebuilt once per
    /// frame from `scene_spatial`. Feeds the per-mesh light-list shader
    /// path.
    pub light_buckets: LightMeshBuckets,
    /// Per-frame classify-pass output. Holds the per-`shader_id` tile
    /// buckets + indirect-dispatch args the opaque material pipelines
    /// consume.
    pub material_classify_buffers: render_passes::material_classify::buffers::ClassifyBuffers,
    /// `shader_id → bucket_index` lookup table (§4a) bound read-only into
    /// the classify pass — the O(1) replacement for the old per-pixel
    /// `shader_id == SHADER_ID_*` if/else chain. Rebuilt only when the
    /// bucket set changes (`relayout_bucket_buffers`), independent of the
    /// classify buckets (which realloc on viewport resize).
    pub material_bucket_lut: render_passes::material_classify::bucket_lut::MaterialBucketLut,
    /// GPU light-culling froxel buffers (per-frame params uniform +
    /// per-froxel counts + flat indices + overflow counter). Owned at
    /// the top level so the per-frame `ensure_viewport` / `write_params`
    /// / `reset_overflow` calls run before bind-group recreation.
    pub light_culling_buffers: render_passes::light_culling::LightCullingBuffers,
    /// Debug toggle (dev aid): when non-zero, the shading shaders output a
    /// per-pixel applied-punctual-light-count heatmap instead of normal
    /// shading. Written into `CullParams.debug_light_heatmap` each frame via
    /// `write_params`. Owned here (not on `LightCullingBuffers`) so it
    /// survives froxel-buffer recreation on resize / auto-grow.
    pub light_culling_debug_heatmap: u32,
    /// Global debug view mode: 0 = normal shading, 1 = unlit/flat (base color
    /// only). Written into `CullParams.debug_view_mode` each frame via
    /// `write_params`; no recompile. Owned here (survives froxel-buffer
    /// recreation). The shader branch that reads it is compiled only under the
    /// `debug-views` cargo feature; in a game build the value is written but
    /// never read.
    pub debug_view_mode: u32,
    /// Global debug wireframe overlay: 0 = off, 1 = on. Tints pixels near a
    /// triangle edge (barycentric distance) in the deferred shade. Written into
    /// `CullParams.debug_wireframe` each frame; no recompile. Read only by the
    /// `debug-views`-gated shader branch.
    pub debug_wireframe: u32,
    /// MSAA-edge-resolve buffers (Stage 3 / Priority 3 dispatch wiring).
    /// `None` when MSAA is off — there are no edges to resolve. When
    /// MSAA is on, holds the two split GPU buffers carrying:
    ///
    /// - **`args_buffer`** — atomic counters + per-shader indirect
    ///   dispatch args. Indirect + Storage + CopyDst usage.
    /// - **`data_buffer`** — `edge_to_xy` + `edge_slot_map` +
    ///   accumulator + per-shader/skybox sample lists. Storage +
    ///   CopyDst usage.
    ///
    /// Split so a single buffer is never simultaneously bound as
    /// Storage(read-write) and used as Indirect inside one compute
    /// pass (WebGPU rejects that combination). Reset per-frame via
    /// `MaterialEdgeBuffers::reset_header`. Resized when bucket count
    /// grows past current capacity.
    pub material_edge_buffers:
        Option<render_passes::material_opaque::edge_buffers::MaterialEdgeBuffers>,
    /// `EdgeBufferLayout` uniform companion to `material_edge_buffers`.
    /// Carries the u32-stride offsets the shaders use to slice into
    /// the data buffer. Same lifecycle: `None` until first MSAA boot;
    /// resized on bucket-count growth.
    pub material_edge_layout_uniform: Option<web_sys::GpuBuffer>,
    /// Projection-decal subsystem. Owns the per-decal GPU storage
    /// buffer the `material_decal` compute pass reads at shading time.
    /// `None` when `features.decals == false`.
    pub decals: Option<decals::Decals>,
    /// GPU occlusion-cull buffers. The per-frame instance list
    /// (CPU-populated) + the per-instance visibility output. `None`
    /// when `features.gpu_culling == false`.
    pub occlusion_buffers: Option<render_passes::occlusion::buffers::OcclusionBuffers>,
    /// Per-tile decal classify buckets. Populated by a `decal_classify`
    /// compute pass run before the decal shading pass; the shading pass
    /// reads only the per-tile subset. `None` when
    /// `features.decals == false`.
    pub decal_classify_buffers:
        Option<render_passes::material_decal::classify::buffers::DecalClassifyBuffers>,
    /// GPU compaction `IndirectDrawArgs` buffer. `None` when
    /// `features.gpu_culling == false`.
    pub compaction_buffers: Option<render_passes::occlusion::compaction::CompactionBuffers>,
    /// Last-frame per-mesh pixel coverage. Populated by the GPU
    /// coverage compute pass via `coverage_buffers` + asynchronous
    /// readback; consumed by skin-skip / material-LOD gates. The
    /// table itself is always present (it's CPU-only and tiny); when
    /// `features.coverage_lod == false` it just stays empty, which
    /// makes `is_below_threshold` return `false` for everything.
    pub coverage: coverage::MeshCoverage,
    /// Discrete-LOD level chains, keyed by base `MeshKey`. Populated by the
    /// scene loader only when `features.lod` is on (otherwise empty, and every
    /// instance draws its base mesh). The per-frame selection pass reads this to
    /// choose a level per instance. See [`crate::lod`].
    #[cfg(feature = "lod")]
    pub lod: crate::lod::LodRegistry,
    /// Screen-space error budget (pixels) for LOD selection and the cluster
    /// cut. Defaults to [`Self::LOD_ERROR_THRESHOLD_PX`]; runtime-tunable via
    /// [`Self::set_lod_error_calibration`] for calibration passes.
    #[cfg(feature = "lod")]
    pub lod_error_threshold_px: f32,
    /// Calibration factor applied to baked discrete-LOD errors at selection
    /// time (the bake's sqrt-QEM metric under-reports perceptual error — see
    /// [`Self::LOD_ERROR_CONSERVATISM`], the default).
    #[cfg(feature = "lod")]
    pub lod_error_conservatism: f32,
    /// GPU coverage producer buffers. The producer pass
    /// (`render_passes/coverage/`) atomic-adds per-pixel into
    /// `counts_buffer`; the renderer copies to `readback_buffer`
    /// each frame and a `mapAsync` resolves with last-frame's
    /// counts on a future frame. The result feeds
    /// [`crate::coverage::MeshCoverage::ingest`]. `None` when
    /// `features.coverage_lod == false`.
    pub coverage_buffers: Option<render_passes::coverage::buffers::CoverageBuffers>,
    /// State for the coverage readback loop. `Arc<Mutex<…>>` so the
    /// `spawn_local`-detached `mapAsync` future can write back into
    /// it without re-borrowing the renderer — and so it stays
    /// future-proof for the day the renderer moves across threads
    /// (single-threaded today, so the lock is uncontested).
    pub coverage_readback_state: std::sync::Arc<std::sync::Mutex<CoverageReadbackState>>,
    /// One-shot Phase B cluster-cut readback verification (gated by
    /// `virtual_geometry`; same `Arc<Mutex>` + `spawn_local` discipline).
    pub cluster_cut_readback: std::sync::Arc<std::sync::Mutex<ClusterCutReadback>>,
    /// State for the MSAA edge-budget auto-grow readback loop. Same
    /// `Arc<Mutex<…>>` discipline as `coverage_readback_state` —
    /// `mapAsync` writes through the lock from a detached
    /// `spawn_local` future.
    pub edge_overflow_readback_state: std::sync::Arc<std::sync::Mutex<EdgeOverflowReadbackState>>,
    /// State for the GPU light-culling per-froxel capacity auto-grow
    /// loop. Same `Arc<Mutex<…>>` discipline as the other readback
    /// states.
    pub froxel_overflow_readback_state:
        std::sync::Arc<std::sync::Mutex<FroxelOverflowReadbackState>>,
    /// Monotonic frame index. Wraps every ~272 years at 60 Hz — safe to
    /// treat as unbounded for any practical session. Drives the
    /// `skin_update_period` gate and other "every Nth frame" cadences.
    pub frame_index: u64,
    pub shaders: Shaders,
    pub materials: Materials,
    /// Runtime-registered dynamic materials. See
    /// [`crate::dynamic_materials`].
    pub dynamic_materials: crate::dynamic_materials::DynamicMaterials,
    /// Set when a custom material registers/unregisters or its alpha-only WGSL
    /// changes, so the next `finalize_gpu_textures` rebuilds the masked
    /// (alpha-tested) pipelines for MASK customs even if no texture changed
    /// (a procedural cutout needs no texture). Cleared by `finalize_gpu_textures`.
    pub masked_dynamic_dirty: bool,
    /// The render loop's lazy compile of built-in masked variants for a
    /// material that turned alpha-tested between commits. See
    /// [`crate::render_passes::masked_lazy`].
    pub(crate) masked_lazy: crate::render_passes::masked_lazy::MaskedLazyCompile,
    /// The PADDED texture-pool tier `(arrays, samplers)` (see
    /// [`crate::render_passes::shared::material::bind_group::pool_binding_tier`])
    /// as of the last `finalize_gpu_textures`. The pool-grow recompile reset
    /// in that fn only fires when this tier changes — within-tier growth is
    /// absorbed by the placeholder-padded bind groups.
    pub(crate) last_pool_tier: Option<(usize, usize)>,
    /// Edge pixels (pixels shaded per MSAA sample) in the most recent frame
    /// whose count has been read back, `None` before the first readback or
    /// with MSAA off. Every edge pixel is shaded up to four times, so
    /// `edge pixels / total pixels` is what MSAA costs in the shading passes.
    pub last_msaa_edge_pixels: Option<u32>,
    /// Renderer-wide variable-length per-material data pool. Backs
    /// `BufferSlot` declarations on registered dynamic materials.
    pub extras_pool: crate::dynamic_materials::extras_pool::ExtrasPool,
    pub pipeline_layouts: PipelineLayouts,
    pub pipelines: Pipelines,
    pub lights: Lights,
    pub textures: Textures,
    pub logging: AwsmRendererLogging,
    /// GPU timestamp-query subsystem — `Some` only when the device exposes the
    /// `timestamp-query` feature and `logging.gpu` has been on (at build, or
    /// at a frame since). Emits nothing while `logging.gpu` is `Off`.
    pub gpu_timestamps: Option<crate::profiling::GpuTimestamps>,
    /// The query set has been asked for (it is `None` for good on a device
    /// without `timestamp-query`).
    pub(crate) gpu_timestamps_tried: bool,
    pub render_textures: RenderTextures,
    pub render_passes: RenderPasses,
    pub environment: Environment,
    pub anti_aliasing: AntiAliasing,
    /// Supersampling factor: internal render targets are allocated at
    /// `swap_chain_size * render_scale` and the display pass downsamples
    /// back to the canvas. 1.0 (the default) is byte-identical to no
    /// supersampling (the display shader keeps its 1:1 `textureLoad`
    /// variant). Runtime-settable via [`AwsmRenderer::set_render_scale`];
    /// clamped to [1.0, 2.0]. NOT persisted scene data — a player/editor
    /// quality option, same class as MSAA/SMAA.
    pub(crate) render_scale: f32,
    /// TAA runtime state (jitter phase, pending reset, debug view). Plain
    /// CPU values; see [`crate::taa`].
    pub(crate) taa: crate::taa::TaaRuntime,
    /// Test override of [`AwsmRenderer::taa_velocity_path`] (forces the
    /// phase-5 prep-pass fallback on a capable device). `None` = by limits.
    pub(crate) taa_velocity_path_override: Option<crate::anti_alias::TaaVelocityPath>,
    /// Test override of the storage-buffer limit behind
    /// [`AwsmRenderer::taa_fallback_overlay`]. `None` = the device's.
    pub(crate) taa_fallback_storage_limit_override: Option<u32>,
    /// TAA test hook: build the fallback's velocity overlay as its debug
    /// check variant (`set_taa_debug_overlay_check`).
    pub(crate) taa_overlay_debug_check: bool,
    /// TAA test hook: the motion-history self-check
    /// (`set_debug_motion_history_check`). `None` (no cost) unless enabled.
    pub(crate) motion_check: Option<crate::buffer::history::MotionHistoryDebug>,
    /// Plan B shared-prep + deferred-shadow config, captured at build time
    /// (`docs/plans/deferred-shared-prep-pass.md`). The shared prep pass is
    /// unconditional; this only carries the `K` shadow-caster sizing knob.
    pub prep_config: crate::render_passes::material_prep::PrepPassConfig,
    pub post_processing: PostProcessing,
    /// GPU mesh-picking subsystem. `None` when
    /// `features.picking == false` (the default for library /
    /// game builds). When `None`, [`Self::pick`] returns
    /// [`crate::picker::PickResult::Disabled`].
    pub picker: Option<Picker>,
    pub lines: LineRenderer,
    /// Auto-drive state for re-resolving HUD meshes' transparent
    /// pipeline variants when a HUD mesh appears or the texture-pool /
    /// MSAA shape changes. `None`-cost for builds that never insert a
    /// HUD mesh (gated on `Meshes::has_seen_hud`). See
    /// [`crate::render`]'s `kick_hud_resolve` / `poll_hud_resolve`.
    pub(crate) hud_resolve: crate::render::HudResolveState,
    /// Per-frame mipmap generator for the opaque RT — only dispatched
    /// when the visible material set contains a transmissive material.
    /// Transmission-only mipgen pipeline. `None` until the first commit whose
    /// content has a transmissive material (`ensure_config_pipelines`) —
    /// non-transmission scenes never compile it.
    pub opaque_mipgen: Option<opaque_mipgen::OpaqueMipgen>,
    /// Deferred-boot placeholder tracking: true while the corresponding
    /// lighting resource is still the 1×1 build-time placeholder. Cleared by
    /// the real `set_*` (app/scene-loader content) or by
    /// `ensure_config_pipelines` generating the authored defaults.
    skybox_is_placeholder: bool,
    ibl_is_placeholder: bool,
    brdf_lut_is_placeholder: bool,
    /// The default BRDF LUT being generated in the background for a cold
    /// commit (see `ensure_lighting_defaults`); collected by
    /// `collect_pending_brdf_lut` before the commit ends.
    #[allow(clippy::type_complexity)]
    pending_brdf_lut: Option<
        futures::channel::oneshot::Receiver<
            std::result::Result<BrdfLut, awsm_renderer_core::error::AwsmCoreError>,
        >,
    >,
    /// Shadow mapping subsystem. Owns the depth atlas, EVSM atlas,
    /// cube-array pool, descriptors, and the comparison / filterable
    /// samplers used by the shadow-aware shading passes.
    pub shadows: shadows::Shadows,
    /// Opt-in feature gates picked at construction time.
    pub features: RendererFeatures,
    /// Adaptive runtime policy on top of `features`. `RendererFeatures`
    /// decides which buffers/passes exist; `RendererOptimizationPolicy`
    /// decides which of those are engaged this frame. Mutable via
    /// `set_optimization_policy` — flips take effect on the next
    /// `render()` call.
    pub optimization_policy: crate::optimization_policy::RendererOptimizationPolicy,
    /// Most recently computed per-frame derived flags. Used as the
    /// previous-frame state for the next call to
    /// `compute_frame_optimizations` (hysteresis input).
    pub frame_optimizations: crate::optimization_policy::FrameOptimizations,
    /// Consecutive frames the current `gpu_occlusion` mode has held.
    /// Bumped each frame `frame_optimizations.gpu_occlusion` stays the
    /// same; reset to 1 on a flip. Feeds the Auto-mode cooldown check
    /// in `compute_frame_optimizations`.
    pub frames_in_current_mode: u32,
    /// Global default for `Mesh::cheap_material_pixel_threshold`.
    /// Per-mesh override still wins; this is the value used when a
    /// mesh has its threshold set to `None`.
    /// Default `64`. Games tying material LOD to their own quality
    /// system can write this directly each frame; no automatic
    /// coupling to `ShadowQualityTier` (which is per-light, not
    /// global).
    pub default_cheap_material_pixel_threshold: u32,
    /// Reusable scratch space for the per-frame renderable lists.
    /// Held here (not constructed per-frame) so the Vec allocations
    /// survive across frames; `collect_renderables` clears-in-place.
    pub(crate) renderable_pool: crate::renderable::RenderablePool,
    /// Pipeline-readiness scheduler. Owns the `FuturesUnordered` that
    /// drives async compile, the SlotMap of material groups, and the
    /// per-pass-kind map. Per the architecture in
    /// `https://github.com/dakom/awsm-renderer/pull/99`, frontends submit
    /// [`crate::pipeline_scheduler::PipelineGroupDef`]s, get [`crate::pipeline_scheduler::PipelineGroupId`]s back
    /// immediately, and watch for status transitions via
    /// `drain_pipeline_status_events` or `pipeline_group_status`.
    ///
    /// **Stage 1 status**: the scheduler is attached; the public API
    /// surface (`submit_pipeline_group_batch`, `pipeline_group_status`,
    /// `drain_pipeline_status_events`, `drop_material_group`,
    /// `poll_pipeline_scheduler`) is wired below this struct. Compile
    /// futures are currently stubs — Stage 1 follow-up wires each
    /// `PipelineGroupDef` variant to the real compile path.
    pub pipeline_scheduler: crate::pipeline_scheduler::PipelineScheduler,
    /// The eager pass groups registered at build (Pending). Marked Ready by
    /// [`Self::ensure_config_pipelines`] once the deferred boot pool drains.
    eager_pass_ids: Vec<crate::pipeline_scheduler::PipelineGroupId>,
    /// Bucket-layout fingerprint of the last `ensure_scene_pipelines`
    /// run. The render-driven compile path
    /// ([`crate::AwsmRenderer::ensure_scene_pipelines`]) compares the
    /// live bucket list's `dispatch_hash` + entry count against this to
    /// decide whether the bucket SET changed (a new dynamic material
    /// registered, a feature-set variant allocated, a material removed)
    /// — which requires resizing the classify / edge GPU buffers +
    /// rebuilding the edge-layout uniform + clearing the stale
    /// layout-keyed pipeline caches BEFORE compiling against the new
    /// layout. `None` until the first ensure. See
    /// `ensure_scene_pipelines` for the ordering invariant.
    pub(crate) last_ensured_bucket_layout: Option<(u64, usize)>,
    /// True once `AwsmRendererBuilder::build` has finished its eager
    /// batch. Config-change APIs (`set_anti_aliasing`,
    /// `set_post_processing`) gate on this and return
    /// [`crate::error::AwsmError::NotReady`] when called before. Per
    /// the architecture doc's race policy.
    pub(crate) build_complete: bool,
    /// Recommended `ShadowQualityTier` set by the active
    /// [`crate::profile::RendererProfile`]. Scene-side code that
    /// registers shadow-casting lights should apply the matching
    /// `LightShadowParams` preset to keep per-light shadow knobs
    /// (cascade count, hardness, EVSM cutoff) coherent with the
    /// rest of the profile's defaults. `None` when no profile was
    /// applied.
    pub recommended_shadow_quality_tier: Option<crate::shadows::ShadowQualityTier>,
    // we pick between these on the fly.
    // `pub(crate)` (not private) because `AwsmRenderer` now lives in the
    // `renderer` submodule rather than the crate root: sibling modules
    // (e.g. `render.rs`) read these directly, which previously worked via
    // the private-at-crate-root → visible-to-all-descendants rule. Crate
    // visibility is identical to before; external API is unchanged.
    pub(crate) _clear_color_perceptual_to_linear: Color,
    pub(crate) _clear_color: Color,

    #[cfg(feature = "animation")]
    pub animations: animation::Animations,

    /// Per-camera authorable parameter store (projection, clip planes,
    /// depth-of-field). Driven by `AnimationTarget::Camera` channels.
    pub cameras: crate::camera::Cameras,
    /// Reused per-frame scratch for the cull path's mesh-count-scaling
    /// allocations (opaque-snapshot list + packed occlusion-instance bytes).
    /// `take`/restored across each `render()` to avoid per-frame allocator/GC
    /// churn at high mesh counts. See [`crate::render::RenderFrameScratch`].
    pub(crate) render_frame_scratch: crate::render::RenderFrameScratch,
    /// The load-transaction render gate. `false` at build and after
    /// [`AwsmRenderer::begin_load`] (show the loading screen); set `true` by
    /// [`AwsmRenderer::commit_load`] once the scene's pipelines are compiled.
    /// `render()` dispatches to `render_all` when true, `render_loading` (clear
    /// only) when false. This is the WHOLE render-gate state — there is no
    /// reactive per-frame compile to reason about (the old render-preamble
    /// `reconcile_material_variants` → `ensure_scene_pipelines` compile now lives
    /// only in `commit_load`).
    pub(crate) scene_committed: bool,
    /// Live phase of the in-flight (or last) [`AwsmRenderer::commit_load`], read
    /// back by [`AwsmRenderer::loading_stats`] for imperative pollers.
    pub(crate) load_phase: crate::loading::LoadPhase,
    /// Texture-pool counts the current/last commit is uploading. Set by
    /// `commit_load` around its single `finalize_gpu_textures`; surfaced through
    /// `LoadingStats` so a loader can show texture-upload progress.
    pub(crate) loading_textures_total: usize,
    pub(crate) loading_textures_uploaded: usize,
    /// Geometry-resolution counts for the current/last commit (the
    /// `UploadingGeometry` phase) — surfaced through `LoadingStats` for granular
    /// loading UI.
    pub(crate) loading_geometry_total: usize,
    pub(crate) loading_geometry_uploaded: usize,
    /// Immutable snapshot of every build-time config knob, captured in `build()`.
    /// [`AwsmRenderer::remove_all`] rebuilds from it so a scene-data wipe can't
    /// drift a config. See [`RendererConfigSpec`].
    pub(crate) config_spec: RendererConfigSpec,
}

/// Compatibility requirements for this renderer.
///
/// `storage_buffers` is the most storage buffers any pipeline binds to one
/// shader stage (`maxStorageBuffersPerShaderStage`), and ten is also all that
/// Chrome grants on Apple GPUs, so no stage has a spare one. Two reach it:
///   * the opaque compute pass: visibility data, mesh metas, materials,
///     attribute indices and data, transforms, texture transforms, instance
///     attributes, `extras_pool` (the buffer slots of custom materials) and
///     `lights_storage` (the per-froxel light lists);
///   * the vertex stage of a custom vertex hook with TAA: transforms, their
///     previous-frame state, morph weights, `deform_data`, joint matrices,
///     materials, material metas, the geometry pool, texture transforms and
///     `extras_pool`.
///
/// `wgsl_layout_tests` holds every render pipeline's layout to the limit. A
/// device below what a pipeline binds passes the adapter check and fails when
/// that pipeline is created.
pub static COMPATIBITLIY_REQUIREMENTS: LazyLock<CompatibilityRequirements> =
    LazyLock::new(|| CompatibilityRequirements {
        storage_buffers: Some(10),
    });

impl AwsmRenderer {
    /// Removes all scene data by rebuilding the renderer state.
    ///
    /// Preserves every field the user picked at build time — both the
    /// historical set (`logging`, `clear_color`, `render_texture_formats`,
    /// `features`, `optimization_policy`) and the
    /// [`crate::profile::RendererProfile`]-derived bundle
    /// (`anti_aliasing`, `post_processing`, `shadows_config`,
    /// `max_edge_budget`, `scene_spatial_config`,
    /// `recommended_shadow_quality_tier`). Forwarding the *current
    /// values* rather than re-resolving the profile means any
    /// post-profile per-knob override the frontend chained on top is
    /// preserved too — `remove_all` is a scene-data wipe, not a
    /// config-reset.
    pub async fn remove_all(&mut self) -> crate::error::Result<()> {
        // Scene-data wipe = rebuild from the build-time config snapshot. ONE line,
        // no hand-copy, no drift: `config_spec` captured EVERY `with_*` knob at
        // `build()`, so this can't silently drop a config the way the old
        // field-by-field copy did (it dropped bucket cap / shadow-K / brdf-lut /
        // env colors across this boundary). Scene content — meshes, lights, the
        // live IBL/skybox textures — is intentionally NOT carried; the caller
        // reloads the scene + re-sets the environment. See `RendererConfigSpec`.
        *self = AwsmRendererBuilder::from_spec(self.gpu.clone(), self.config_spec.clone())
            .build()
            .await?;
        Ok(())
    }

    // =====================================================================
    // The load transaction: begin_load → adds →
    // commit_load. The ONE public way to get content compiled + on screen.
    // =====================================================================

    /// Request the loading screen until the next commit: sets
    /// `scene_committed = false` so `render()` clears to the clear-color (a
    /// loading overlay draws on top) instead of drawing a half-compiled scene.
    ///
    /// Call this before a **cold / full load**. **SKIP it for a live add** —
    /// leaving `scene_committed` true keeps the existing scene on screen while
    /// the new content compiles in the background; the new meshes simply aren't
    /// drawn until the matching `commit_load` resolves.
    ///
    /// While no scene is committed the pipeline caches are DEFERRED
    /// (`ComputePipelines::set_deferred`): everything set up before the commit
    /// reserves its pipelines instead of compiling and awaiting them one pass
    /// at a time, and the commit compiles the lot in a single batch.
    pub fn begin_load(&mut self) {
        self.scene_committed = false;
        // The scene on screen is going away (teardown / reload): forget the
        // temporal history now; `commit_load` resets again when the new scene
        // lands (03 §8). Free with TAA off.
        self.reset_temporal_history();
        self.pipelines.set_deferred(true);
        self.load_phase = crate::loading::LoadPhase::Idle;
    }

    /// THE single compile point of the load transaction. Finalizes the texture
    /// pool ONCE, resolves material variants, kicks every needed pipeline
    /// compile, drains them CONCURRENTLY (`FuturesUnordered`), reports progress
    /// through `on_progress`, and sets `scene_committed = true`. Identical code
    /// for cold-load, full-reload, and live add — the only differences are the
    /// app's choices to call `begin_load` and to `await` (or not) this future.
    ///
    /// Cheap no-op when nothing changed since the last commit (the content-keyed
    /// caches make finalize + every compile a hit).
    /// Compile everything the CURRENT config needs that isn't compiled yet —
    /// the deferred boot pool (reserved at `build()`) plus any config-keyed
    /// piece that re-keyed since (material-prep SSCS/denoise drift).
    /// Idempotent and cheap when warm: every ensure is cache-keyed, so a
    /// second call is a no-op.
    ///
    /// Config pipelines only: the material kernels (classify / per-bucket
    /// shade / final blend) depend on the scene's bucket layout and compile in
    /// [`Self::commit_load`], never here.
    ///
    /// `build()` compiles NOTHING — an empty project never pays for pipelines
    /// it doesn't draw. This is the single warm-up point:
    /// - [`Self::commit_load`] calls it first, so content loads Just Work and
    ///   report the compile through their existing progress callback;
    /// - an app that knows its config up front can call it right after
    ///   `build()` to overlap the warm-up with its own asset fetching;
    /// - config setters (`set_anti_aliasing`) drain the pool before their
    ///   branch bookkeeping so `has_branch_for`-style guards see reality.
    ///
    /// Returns the number of pipelines compiled (0 when already warm).
    pub async fn ensure_config_pipelines(&mut self) -> crate::error::Result<usize> {
        self.ensure_config_pipelines_staged(true).await
    }

    /// [`Self::ensure_config_pipelines`] with the pool drain optional.
    ///
    /// `drain = false` is `commit_load`'s cold-load form: with no scene
    /// committed the caches are deferred, so every later phase of the commit
    /// (texture finalize's masked variants, the transparent and line
    /// pipelines) only RESERVES. Draining here would compile the boot pool as
    /// a wave of its own and make those phases wait for it; instead the commit
    /// drains once, after everything is reserved and the material kernels are
    /// in flight (`drain_commit_compiles`), so the whole load is one batch.
    async fn ensure_config_pipelines_staged(&mut self, drain: bool) -> crate::error::Result<usize> {
        // 1. Material prep: re-derive the ACTIVE branch's cache keys from the
        //    live config and RESERVE them (cold load) or compile them (a
        //    committed scene — see `ensure_material_prep_pipelines`). Catches SSCS / denoise re-keys that
        //    happened after boot (`set_shadows_config` mirrors them into
        //    `prep_config` but compiles nothing) — unchanged configs resolve
        //    to the slots they already hold. Done BEFORE the drain so the
        //    re-keyed pipelines compile in the same batch as the rest of the
        //    pool, and so a boot-time reservation the live config no longer
        //    uses is released instead of compiled.
        self.ensure_material_prep_pipelines().await?;

        // 2. Drain the reserved pool (concurrent; both classes overlap inside
        //    Dawn's worker pool) — unless the caller drains later.
        let compiled = if drain {
            self.drain_reserved_pool().await?
        } else {
            0
        };

        // (The MSAA edge-resolve / material kernels are deliberately NOT ensured
        //  here. They are keyed on the live bucket LAYOUT — every kernel bakes in
        //  the bucket count, its own bucket index and the texture-pool tier — so
        //  they belong to `ensure_scene_pipelines`, which `commit_load` runs once
        //  the layout and the pool are final. This used to compile the
        //  FIRST-PARTY-ONLY layout's set here and install it: on any scene with a
        //  feature-set variant or a custom material that was a wasted compile on
        //  every commit — the dominant serial wave of a cold load — and, when
        //  called outside a commit, it replaced the live sky / canonical kernels
        //  with ones reading the classify tile lists at the wrong offsets.)

        // 3. Real lighting defaults: build() installs 1×1 placeholders for
        //    the skybox / IBL cubemaps and the BRDF LUT. If content hasn't
        //    replaced them by now (the scene loader's environment apply
        //    happens BEFORE its commit, so a real scene skips all of this),
        //    generate the authored defaults from the config snapshot through
        //    the same setter paths. One-shot per slot.
        self.ensure_lighting_defaults().await?;

        // 4. Content-gated pipelines that used to compile at build:
        //    the transmission mipgen (only if a transmissive material is
        //    actually attached), the decal compute + classify + composite
        //    (only when a decal is actually live), and the cluster-LOD cut +
        //    compaction (only when a cluster mesh is resident), and the
        //    shadow casters + EVSM (only when a light casts).
        self.ensure_opaque_mipgen_compiled().await?;
        self.ensure_decal_pipelines_compiled().await?;
        self.ensure_shadow_pipelines_compiled().await?;
        #[cfg(feature = "lod")]
        self.ensure_cluster_pipelines_compiled().await?;

        // A caller that drains here (a standalone `ensure_config_pipelines`,
        // or a live commit) gets the finished LUT here too; a cold commit
        // collects it with its batch.
        if drain {
            self.collect_pending_brdf_lut().await?;
        }

        Ok(compiled)
    }

    /// Compile every reserved pipeline in one concurrent batch, then mark the
    /// eager pass groups registered Pending at build as Ready — they are real
    /// now. Idempotent; returns how many pipelines compiled.
    ///
    /// A POST-PROCESS pipeline the driver rejects does not fail the drain:
    /// the effect it belongs to is turned off, with a warning (see
    /// [`Self::degrade_failed_post_processing`]). Any other rejected pipeline
    /// is an error, as before.
    async fn drain_reserved_pool(&mut self) -> crate::error::Result<usize> {
        let mut compiled = 0;
        // Turning an effect off re-keys the effects / display variants, which
        // are then reserved in their turn (while no scene is committed) and
        // need a drain of their own. Each round turns something off or moves
        // to the built config, so it ends; the cap is a backstop.
        const MAX_ROUNDS: usize = 4;
        for round in 0.. {
            let pending = self.compile_pending_pipelines().await?;
            compiled += pending.compiled;
            // The SSR composite is not in the pools; a compile it left
            // running before the commit is collected here, with the batch.
            let composite_error = match self.render_passes.ssr.as_mut() {
                Some(ssr) => ssr.composite.resolve_pipeline().await.err(),
                None => None,
            };
            if !pending.has_failures() && composite_error.is_none() {
                break;
            }
            if round == MAX_ROUNDS {
                return match composite_error {
                    Some(err) if !pending.has_failures() => Err(err),
                    _ => pending.into_result(),
                };
            }
            // A failure post-processing cannot absorb, with TAA on: run the
            // scene with MSAA 4x instead of not at all (TAA's variants are
            // the newest, least driver-tested ones). The next round drains
            // what the switch reserves; a failure that survives it is
            // reported as before.
            let failed_keys = (
                pending
                    .failed_compute
                    .iter()
                    .map(|(key, _)| *key)
                    .collect::<Vec<_>>(),
                pending
                    .failed_render
                    .iter()
                    .map(|(key, _)| *key)
                    .collect::<Vec<_>>(),
            );
            if let Err(err) = self
                .degrade_failed_post_processing(pending, composite_error)
                .await
            {
                if !self.taa_may_fall_back() {
                    return Err(err);
                }
                self.fall_back_from_taa(err.to_string(), failed_keys.0, failed_keys.1)
                    .await?;
            }
        }
        let eager_ids = std::mem::take(&mut self.eager_pass_ids);
        for id in &eager_ids {
            self.pipeline_scheduler.mark_ready(*id);
        }
        if !eager_ids.is_empty() {
            tracing::info!(
                target: "awsm_renderer::pipeline_readiness",
                "reserved pool drained ({compiled} compiled), {} eager groups marked Ready",
                eager_ids.len()
            );
        }
        Ok(compiled)
    }

    /// A pass was rebuilt and holds `new` pipeline keys where it held `old`:
    /// give back the slots only the old one used, if they never compiled.
    ///
    /// Before the first commit a pass's pipelines are only reserved, and one
    /// rebuilt for a config change (SSR on an MSAA flip or a structural SSR
    /// change, the froxel volume on its temporal flag) leaves its old
    /// reservations behind. Nothing would ever dispatch them, but the commit
    /// would still compile them — and if the driver rejected one, it would
    /// belong to no pass, so the failure could not be absorbed as "that
    /// effect off". Compiled slots are left alone (valid cache entries a
    /// flip-back reuses).
    pub(crate) fn release_replaced_pass_slots(
        &mut self,
        old: Vec<pipelines::compute_pipeline::ComputePipelineKey>,
        new: &[pipelines::compute_pipeline::ComputePipelineKey],
    ) {
        self.pipelines
            .compute
            .release_reserved(old.into_iter().filter(|key| !new.contains(key)));
    }

    /// The pipeline keys the post-process passes hold right now — what a
    /// failed compile is matched against.
    fn post_process_pipeline_keys(&self) -> crate::post_process::PostProcessPipelineKeys {
        let passes = &self.render_passes;
        crate::post_process::PostProcessPipelineKeys {
            ssr: passes
                .ssr
                .as_ref()
                .map(|pass| pass.pipelines.keys())
                .unwrap_or_default(),
            bloom: passes
                .bloom
                .as_ref()
                .map(|pass| pass.pipelines.keys())
                .unwrap_or_default(),
            volumetrics: passes
                .volumetrics
                .as_ref()
                .map(|pass| pass.pipelines.keys())
                .unwrap_or_default(),
            effects: passes
                .effects
                .pipelines
                .get_bloom_pipeline(
                    crate::render_passes::effects::shader::cache_key::BloomPhase::None,
                )
                .into_iter()
                // DoF's first dispatch fails with the variant it feeds.
                .chain(passes.effects.pipelines.dof_prepare_pipeline())
                .collect(),
            effects_bloom_blend: passes
                .effects
                .pipelines
                .get_bloom_pipeline(
                    crate::render_passes::effects::shader::cache_key::BloomPhase::Blend,
                )
                .into_iter()
                .collect(),
            display: passes
                .display
                .pipelines
                .render_pipeline_key
                .into_iter()
                .collect(),
        }
    }

    /// A reserved-pool drain came back with pipelines the driver rejected.
    /// When every one of them belongs to post-processing, carry on without
    /// the effects they belong to: drop the failed passes, turn those effects
    /// off in the config, and warn. A scene whose SSR (or bloom, or froxel
    /// volume) cannot be built on this device then loads without it instead
    /// of not loading at all.
    ///
    /// This is where such a failure surfaces for everything set up before a
    /// commit: the setter (`set_post_processing`) only reserves, so it has
    /// nothing to report, and the compile happens in the commit's batch. On a
    /// committed scene the setter compiles on the spot and returns the error
    /// itself.
    ///
    /// Any failure outside post-processing — or of the effects / display
    /// variant of the config the renderer was built with, which there is
    /// nothing to fall back from — is returned as the error.
    async fn degrade_failed_post_processing(
        &mut self,
        pending: PendingPipelines,
        ssr_composite_error: Option<crate::error::AwsmError>,
    ) -> crate::error::Result<()> {
        let keys = self.post_process_pipeline_keys();
        let failed = keys
            .attribute(
                pending.failed_compute.iter().map(|(key, _)| *key),
                pending.failed_render.iter().map(|(key, _)| *key),
            )
            .map(|mut failed| {
                // The composite belongs to the SSR pass like its compute
                // pipelines do.
                failed.ssr |= ssr_composite_error.is_some();
                failed
            });
        let degraded = failed.and_then(|failed| {
            self.post_processing
                .degraded(failed, &self.config_spec.post_processing)
                .map(|degraded| (failed, degraded))
        });
        let Some((failed, degraded)) = degraded else {
            // Not ours to absorb: report it as the drain always has.
            pending.into_result()?;
            return Ok(());
        };

        for err in pending
            .failed_compute
            .iter()
            .map(|(_, err)| err.to_string())
            .chain(pending.failed_render.iter().map(|(_, err)| err.to_string()))
            .chain(ssr_composite_error.iter().map(|err| err.to_string()))
        {
            tracing::warn!("post-processing pipeline failed to compile: {err}");
        }
        // `degraded` turns only the shader off then (see there).
        let shader_dropped = failed.display
            && !failed.effects
            && self.post_processing.grade.active_shader().is_some();
        tracing::warn!(
            "post-processing degraded after {} failed pipeline compile(s): {}{}{}{}{}",
            pending.failed_compute.len()
                + pending.failed_render.len()
                + usize::from(ssr_composite_error.is_some()),
            if failed.ssr { "SSR off; " } else { "" },
            if failed.bloom { "bloom off; " } else { "" },
            if failed.volumetrics {
                "volumetric atmosphere off; "
            } else {
                ""
            },
            if shader_dropped {
                "the grading shader off; "
            } else {
                ""
            },
            if failed.effects || (failed.display && !shader_dropped) {
                "effects variant unavailable, using the renderer's built post-processing config"
            } else {
                "everything else as authored"
            },
        );

        // Drop the passes that cannot run, so a later enable rebuilds them
        // (and reports its own error) instead of dispatching a pass with no
        // pipeline — and give their reserved slots back, or every later drain
        // would compile, and fail, them again.
        if failed.ssr {
            self.render_passes.ssr = None;
        }
        if failed.bloom {
            if let Some(bloom) = self.render_passes.bloom.take() {
                bloom.texture.destroy();
                if let Some(stabilize) = bloom.stabilize {
                    stabilize.destroy();
                }
            }
        }
        if failed.volumetrics {
            if let Some(volumetrics) = self.render_passes.volumetrics.take() {
                volumetrics.texture.destroy();
            }
        }
        // The effects pass keeps its bloom-blend variant across a bloom
        // toggle, so with bloom going off it has to be told to let go of one
        // that never compiled.
        if failed.bloom {
            self.render_passes.effects.pipelines.forget_bloom_blend();
        }
        let dropped = [
            (failed.ssr, keys.ssr),
            (failed.bloom, keys.bloom),
            (failed.bloom, keys.effects_bloom_blend),
            (failed.volumetrics, keys.volumetrics),
        ];
        self.pipelines.compute.release_reserved(
            dropped
                .into_iter()
                .filter(|(failed, _)| *failed)
                .flat_map(|(_, keys)| keys),
        );
        self.bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::TextureViewRecreate);

        // Re-key everything that depends on the config (effects, display, the
        // SSR axis of the material kernels). The effects pass releases the
        // slot of a variant it moves away from, so a failed one goes too.
        self.set_post_processing(degraded).await
    }

    /// Deferred-boot flag clears — called by the real `set_skybox` /
    /// `set_ibl` / `set_brdf_lut` so `ensure_lighting_defaults` knows the
    /// placeholder was replaced by content.
    pub(crate) fn mark_skybox_real(&mut self) {
        self.skybox_is_placeholder = false;
    }
    pub(crate) fn mark_ibl_real(&mut self) {
        self.ibl_is_placeholder = false;
    }
    pub(crate) fn mark_brdf_lut_real(&mut self) {
        self.brdf_lut_is_placeholder = false;
    }

    /// Swap any still-placeholder lighting resource for the authored default
    /// (from the build-time config snapshot), through the same setter paths a
    /// scene load uses. One-shot per slot; no-op once real content or a prior
    /// call replaced it.
    async fn ensure_lighting_defaults(&mut self) -> crate::error::Result<()> {
        if self.skybox_is_placeholder {
            let resources =
                Skybox::prepare_resources(&self.gpu, self.config_spec.skybox_colors.clone())
                    .await?;
            let skybox = Skybox::register(&self.gpu, &mut self.textures, resources)?;
            self.set_skybox(skybox);
        }
        if self.ibl_is_placeholder {
            let (filtered, irradiance) = futures::try_join!(
                IblTexture::prepare_resources(
                    &self.gpu,
                    self.config_spec.ibl_filtered_env_colors.clone()
                ),
                IblTexture::prepare_resources(
                    &self.gpu,
                    self.config_spec.ibl_irradiance_colors.clone()
                ),
            )?;
            let ibl = Ibl::new(
                IblTexture::register(&self.gpu, &mut self.textures, filtered)?,
                IblTexture::register(&self.gpu, &mut self.textures, irradiance)?,
            );
            self.set_ibl(ibl);
        }
        if self.brdf_lut_is_placeholder {
            if self.pipelines.is_deferred() {
                // Cold commit: nothing draws until the commit ends, and the
                // LUT's pipeline compile is one more thing awaited alone
                // ahead of the load's batch. Generate it in the background
                // and collect it with the batch (`collect_pending_brdf_lut`).
                if self.pending_brdf_lut.is_none() {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    let gpu = self.gpu.clone();
                    let options = self.config_spec.brdf_lut_options.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        let _ = tx.send(BrdfLut::new(&gpu, options).await);
                    });
                    self.pending_brdf_lut = Some(rx);
                }
            } else {
                let lut =
                    BrdfLut::new(&self.gpu, self.config_spec.brdf_lut_options.clone()).await?;
                self.set_brdf_lut(lut);
            }
        }
        Ok(())
    }

    /// Installs the default BRDF LUT a cold commit started generating in the
    /// background. A no-op when none is pending. If content supplied a real
    /// LUT in the meantime, the default is dropped.
    async fn collect_pending_brdf_lut(&mut self) -> crate::error::Result<()> {
        let Some(pending) = self.pending_brdf_lut.take() else {
            return Ok(());
        };
        // A cancelled channel means the generating task was dropped (page
        // teardown): leave the placeholder; the next commit retries.
        if let Ok(result) = pending.await {
            // Only a LUT that is still needed can fail the commit: if content
            // installed its own while this one was generating, the default —
            // and whatever went wrong making it — is dropped.
            if self.brdf_lut_is_placeholder {
                self.set_brdf_lut(result?);
            }
        }
        Ok(())
    }

    /// Compile the transmission mipgen pipeline iff any attached mesh's
    /// material is transmissive and it isn't compiled yet. Content-gated —
    /// non-transmission scenes never pay for it.
    async fn ensure_opaque_mipgen_compiled(&mut self) -> crate::error::Result<()> {
        if self.opaque_mipgen.is_some() {
            return Ok(());
        }
        let any_transmission = self
            .meshes
            .iter()
            .any(|(_, mesh)| self.materials.has_transmission(mesh.material_key));
        if any_transmission {
            self.opaque_mipgen = Some(opaque_mipgen::OpaqueMipgen::new(&self.gpu).await?);
        }
        Ok(())
    }

    /// Compile the decal pass's pipelines — the two MSAA-variant compute
    /// kernels, the classify cull, and the composite's two inline-WGSL render
    /// pipelines — iff the decals feature is on, **a decal is actually live**,
    /// and they aren't compiled yet. Content-lazy (axis 1): a decals-enabled
    /// build that never places a decal compiles none of them. Runs at every
    /// `ensure_config_pipelines` (i.e. every `commit_load`), so both a scene
    /// load's decals and a live editor insert (whose change lands via the
    /// per-change commit) get their pipelines before the committed frame.
    async fn ensure_decal_pipelines_compiled(&mut self) -> crate::error::Result<()> {
        let any_decals = self.decals.as_ref().is_some_and(|d| !d.is_empty());
        let needs = any_decals
            && self.render_passes.material_decal.as_ref().is_some_and(|d| {
                d.pipelines.is_none()
                    || d.classify_pass.pipelines.is_none()
                    || d.composite.is_none()
            });
        if !needs {
            return Ok(());
        }
        // The render-loop kick (`kick_decal_pipelines_compile`) may have a
        // compile in flight for the same pieces — cancel it so only THIS
        // awaited path installs (the orphaned browser promises resolve into
        // dropped futures, harmlessly).
        if let Some(decal) = self.render_passes.material_decal.as_mut() {
            decal.cancel_inflight();
        }
        let mut ctx = crate::render_passes::RenderPassInitContext {
            gpu: &self.gpu,
            bind_group_layouts: &mut self.bind_group_layouts,
            pipeline_layouts: &mut self.pipeline_layouts,
            pipelines: &mut self.pipelines,
            shaders: &mut self.shaders,
            render_texture_formats: &mut self.render_textures.formats,
            textures: &mut self.textures,
            features: &self.features,
            anti_aliasing: &self.anti_aliasing,
            post_processing: &self.post_processing,
            prep_config: &self.prep_config,
            max_edge_budget: self
                .material_edge_buffers
                .as_ref()
                .map(|b| b.max_edge_budget)
                .unwrap_or(
                    crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP,
                ),
        };
        // Disjoint field borrows: `ctx` holds `&mut` on cache fields only —
        // `render_passes` is not part of it (same shape as
        // `ensure_material_prep_pipelines`).
        let decal = self
            .render_passes
            .material_decal
            .as_ref()
            .expect("checked is_some_and above");
        let pipelines = if decal.pipelines.is_none() {
            Some(
                crate::render_passes::material_decal::pipeline::MaterialDecalPipelines::new(
                    &mut ctx,
                    &decal.bind_groups,
                )
                .await?,
            )
        } else {
            None
        };
        let classify_pipelines = if decal.classify_pass.pipelines.is_none() {
            Some(
                crate::render_passes::material_decal::classify::pipeline::DecalClassifyPipelines::new(
                    &mut ctx,
                    &decal.classify_pass.bind_groups,
                )
                .await?,
            )
        } else {
            None
        };
        let composite = if decal.composite.is_none() {
            Some(
                crate::render_passes::material_decal::composite::MaterialDecalComposite::new(
                    &mut ctx,
                )
                .await?,
            )
        } else {
            None
        };
        let composite_installed = composite.is_some();
        if let Some(decal) = self.render_passes.material_decal.as_mut() {
            if let Some(p) = pipelines {
                decal.pipelines = Some(p);
            }
            if let Some(p) = classify_pipelines {
                decal.classify_pass.pipelines = Some(p);
            }
            if let Some(c) = composite {
                decal.composite = Some(c);
            }
        }
        if composite_installed {
            // A fresh composite starts UNBOUND (its bind group is only built
            // by the `MaterialDecalComposite` recreate arm on this event) and
            // skip-renders until bound. Mark it so the next frame's recreate
            // drain binds it before the decal dispatch.
            self.bind_groups
                .mark_create(crate::bind_groups::BindGroupCreate::TextureViewRecreate);
        }
        Ok(())
    }

    /// Compile the cluster-LOD cut + compaction pipelines iff a cluster mesh
    /// is resident and they aren't compiled yet. Content-lazy (axis 1): a
    /// `virtual_geometry` build that never loads a cluster mesh compiles
    /// neither. The scene-loader's `upload_cluster_pages` runs inside the load
    /// transaction, so the commit's `ensure_config_pipelines` lands here with
    /// the states populated.
    #[cfg(feature = "lod")]
    async fn ensure_cluster_pipelines_compiled(&mut self) -> crate::error::Result<()> {
        if self
            .render_passes
            .cluster_lod
            .as_ref()
            .is_none_or(|p| p.pipelines.is_some() || p.states.is_empty())
        {
            return Ok(());
        }
        let mut ctx = crate::render_passes::RenderPassInitContext {
            gpu: &self.gpu,
            bind_group_layouts: &mut self.bind_group_layouts,
            pipeline_layouts: &mut self.pipeline_layouts,
            pipelines: &mut self.pipelines,
            shaders: &mut self.shaders,
            render_texture_formats: &mut self.render_textures.formats,
            textures: &mut self.textures,
            features: &self.features,
            anti_aliasing: &self.anti_aliasing,
            post_processing: &self.post_processing,
            prep_config: &self.prep_config,
            max_edge_budget: self
                .material_edge_buffers
                .as_ref()
                .map(|b| b.max_edge_budget)
                .unwrap_or(
                    crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP,
                ),
        };
        if let Some(pass) = self.render_passes.cluster_lod.as_mut() {
            pass.ensure_pipelines_compiled(&mut ctx).await?;
        }
        Ok(())
    }

    /// Drain every reserved (uncompiled) slot in the compute + render
    /// pipeline caches in one concurrent batch. Idempotent.
    ///
    /// A pipeline the driver rejects does not stop the rest from compiling:
    /// it is reported in the returned [`PendingPipelines`], still reserved.
    /// Callers that cannot go on without every pipeline turn that into the
    /// error it used to be with [`PendingPipelines::into_result`].
    pub(crate) async fn compile_pending_pipelines(
        &mut self,
    ) -> crate::error::Result<PendingPipelines> {
        if self.pipelines.compute.pending_count() == 0 && self.pipelines.render.pending_count() == 0
        {
            return Ok(PendingPipelines::default());
        }
        let pipelines::Pipelines {
            render: render_pipelines,
            compute: compute_pipelines,
        } = &mut self.pipelines;
        // A reserved slot the material scheduler is already compiling fills
        // when that resolution is applied — don't compile it a second time.
        let scheduler = &self.pipeline_scheduler;
        let edge_pipelines = &self.render_passes.material_opaque.edge_pipelines;
        let in_flight = |key: &pipelines::compute_pipeline::ComputePipelineCacheKey| {
            scheduler.has_compute_compile_waiter(key) || edge_pipelines.edge_key_in_flight(key)
        };
        let compute_fut = async {
            compute_pipelines
                .compile_pending_except(&self.gpu, &self.shaders, &self.pipeline_layouts, in_flight)
                .await
                .map_err(crate::error::AwsmError::from)
        };
        let render_fut = async {
            render_pipelines
                .compile_pending(&self.gpu, &self.shaders, &self.pipeline_layouts)
                .await
                .map_err(crate::error::AwsmError::from)
        };
        let (compute, render) = futures::future::try_join(compute_fut, render_fut).await?;
        Ok(PendingPipelines {
            compiled: compute.compiled + render.compiled,
            failed_compute: compute.failed,
            failed_render: render.failed,
        })
    }

    /// Bring the material-prep pipelines in line with the LIVE config (active
    /// MSAA branch, edge under MSAA + device support, blur pair while denoise
    /// is on). Re-derives cache keys from `prep_config`, so an SSCS / denoise
    /// change re-keys here; an unchanged config resolves to the slots it
    /// already holds.
    ///
    /// Before a scene is committed (the pools are deferred) this only
    /// RESERVES: the caller's drain compiles the new keys in the same batch as
    /// the rest of the load, and nothing draws through the pass meanwhile.
    ///
    /// On a committed scene the pass is drawing every frame, so the new keys
    /// are COMPILED FIRST and installed only once they exist. If a compile
    /// fails the error is returned with the pass untouched — it keeps
    /// rendering through the pipelines it had. (Installing reserved keys and
    /// compiling afterwards, as the cold path does, would leave the pass
    /// holding keys with no pipeline behind them after a failure, and every
    /// frame from then on would fail to find them.)
    ///
    /// Reservations the live config no longer uses are released: the slots it
    /// re-keyed away from, and the slots it dropped altogether. At a cold
    /// load that is the boot-time prep megashader after the scene changed
    /// SSCS or the caster cap — otherwise one of the larger compiles of the
    /// boot wave, for a pipeline nothing would ever dispatch.
    pub(crate) async fn ensure_material_prep_pipelines(&mut self) -> crate::error::Result<()> {
        use crate::render_passes::material_prep::render_pass::MaterialPrepPipelines;
        if self.render_passes.material_prep.is_none() {
            return Ok(());
        }
        let multisampled = self.anti_aliasing.has_msaa_checked()?;
        let edge_resolve = multisampled && crate::edge_resolve_supported(&self.gpu);
        self.shaders
            .ensure_keys(
                &self.gpu,
                MaterialPrepPipelines::shader_cache_keys(
                    multisampled,
                    &self.prep_config,
                    self.features.reverse_z,
                    self.render_textures
                        .formats
                        .taa_prep_velocity(&self.anti_aliasing),
                ),
            )
            .await?;
        let mut ctx = crate::render_passes::RenderPassInitContext {
            gpu: &self.gpu,
            bind_group_layouts: &mut self.bind_group_layouts,
            pipeline_layouts: &mut self.pipeline_layouts,
            pipelines: &mut self.pipelines,
            shaders: &mut self.shaders,
            render_texture_formats: &mut self.render_textures.formats,
            textures: &mut self.textures,
            features: &self.features,
            anti_aliasing: &self.anti_aliasing,
            post_processing: &self.post_processing,
            prep_config: &self.prep_config,
            max_edge_budget: self
                .material_edge_buffers
                .as_ref()
                .map(|b| b.max_edge_budget)
                .unwrap_or(
                    crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP,
                ),
        };
        let prep = self
            .render_passes
            .material_prep
            .as_ref()
            .expect("checked is_none above");
        let descs = MaterialPrepPipelines::build_descriptors_for_config(
            &mut ctx,
            &prep.bind_groups,
            multisampled,
            edge_resolve,
        )
        .await?;
        // Deferred: reserves (see `ComputePipelines::set_deferred`).
        // Committed: compiles and awaits; `?` leaves the pass as it was.
        let keys = self
            .pipelines
            .compute
            .ensure_keys(
                &self.gpu,
                &self.shaders,
                &self.pipeline_layouts,
                descs.pipeline_cache_keys.clone(),
            )
            .await?;
        if let Some(prep) = self.render_passes.material_prep.as_mut() {
            let mut stale = prep.pipelines.merge_resolved(&descs, keys);
            let compute = &self.pipelines.compute;
            stale.extend(
                prep.pipelines
                    .take_unwanted_reserved(&descs.slots, |key| compute.is_reserved(key)),
            );
            self.pipelines.compute.release_reserved(stale);
        }
        // Back at full resolution with its pipeline in place: free the
        // half-resolution shadow targets.
        let half = self.prep_config.shadow_mask_half;
        let velocity = self
            .render_textures
            .formats
            .taa_prep_velocity(&self.anti_aliasing);
        if let Some(prep) = self.render_passes.material_prep.as_mut() {
            let compute = &self.pipelines.compute;
            prep.drop_unused_half_shadow(half, multisampled, velocity, |key| {
                compute.get(key).is_ok()
            });
        }
        Ok(())
    }

    pub async fn commit_load(
        &mut self,
        mut on_progress: impl FnMut(crate::loading::LoadingStats),
    ) -> crate::error::Result<crate::loading::LoadingStats> {
        use crate::loading::{LoadPhase, LoadingStats};

        // A commit that ends a full load (after `begin_load`) puts a new scene
        // on screen: TAA must not blend it with the old one (03 §8). A live
        // add keeps the history.
        let ends_full_load = !self.scene_committed;

        // ── Phase -1: the deferred boot pool — compile everything the current
        //    config needs that build() only reserved (plus any config re-keys
        //    since). Cheap no-op when already warm. Reported under `Compiling`
        //    so loading UIs label the (first-visit-expensive) wait honestly.
        //
        //    COLD LOAD (no scene committed → the caches are deferred): reserve
        //    only. Every later phase reserves too, and phase 3 compiles the
        //    whole pool in one batch alongside the material kernels. Draining
        //    here instead would put the boot pool, then each later phase's
        //    pipelines, in front of the kernels as separate waves — and the
        //    kernels are the long pole of a cold load.
        //
        //    LIVE ADD (a scene is already on screen): drain now, as before —
        //    passes built from here on compile as they are created.
        let cold_load = self.pipelines.is_deferred();
        {
            let pending =
                self.pipelines.compute.pending_count() + self.pipelines.render.pending_count();
            if pending > 0 && !cold_load {
                self.load_phase = LoadPhase::Compiling;
                let mut stats = self.loading_stats();
                stats.pipelines_pending = pending;
                on_progress(stats);
            }
            self.ensure_config_pipelines_staged(!cold_load).await?;
        }

        // ── Phase 0: resolve geometry — derive + upload each registered geometry's
        //    needed pass representations (visibility/transparency) from the union of
        //    its bound materials, ONCE each, then free the source (§1 ②). Runs first
        //    so meshes have their buffers before the texture/compile phases. (The
        //    resolution body + the bindings it consumes land with the add_mesh
        //    deferral; today the registry is empty so this just reports the phase.)
        self.load_phase = LoadPhase::UploadingGeometry;
        self.resolve_geometry(&mut on_progress)?;

        // ── Phase 1: finalize the texture pool ONCE (the single batched GPU
        //    upload of every staged image). Ordered FIRST — every
        //    opaque/classify/edge pipeline's shader bakes in
        //    `texture_pool_arrays_len`, so compiling before the pool is final
        //    would compile against a stale pool that finalize then wipes,
        //    forcing the recompile this design exists to delete. finalize-first
        //    ⇒ the compile in phase 2 runs exactly ONCE against the final pool.
        //    (The spec lists reconcile before finalize, but reconcile *embeds*
        //    the compile-kick, so finalize must precede it to hit the §7
        //    "one edge compile per load" goal.)
        self.load_phase = LoadPhase::FinalizingTextures;
        self.loading_textures_total = self.textures.resource_counts().0;
        self.loading_textures_uploaded = 0;
        on_progress(self.loading_stats());

        self.finalize_gpu_textures().await?;

        self.loading_textures_total = self.textures.resource_counts().0;
        self.loading_textures_uploaded = self.loading_textures_total;
        on_progress(self.loading_stats());

        // ── Phase 2: resolve PBR/Toon feature-set variants against the now-final
        //    textures and kick the scene's pipeline compiles. This is the moved
        //    render-preamble compile: `reconcile_material_variants` internally
        //    drives `ensure_scene_pipelines` (opaque + classify + edge) — run
        //    ONLY here now, never per render frame.
        //
        //    Reported as its OWN phase: this is synchronous WGSL codegen that
        //    can dominate a commit's wall clock on slow machines, and without
        //    the report it displays under the texture phase's last snapshot
        //    (a stale "Uploading textures n/n" while no upload is happening).
        self.load_phase = LoadPhase::PreparingMaterials;
        on_progress(self.loading_stats());
        self.reconcile_material_variants()?;

        // ── Phase 3: drain every kicked compile to completion CONCURRENTLY,
        //    mapping each resolution into `LoadingStats`. This reuses the
        //    existing concurrent drain (which also warms the transparent + line
        //    pipelines) — it is not reimplemented here. Reported once on entry —
        //    the drain's own callback only fires per RESOLUTION, so without this
        //    the label would sit on the previous phase until the first pipeline
        //    lands.
        self.load_phase = LoadPhase::Compiling;
        on_progress(self.loading_stats());
        let textures_total = self.loading_textures_total;
        let geometry_total = self.loading_geometry_total;
        self.drain_commit_compiles(|cp| {
            on_progress(LoadingStats::from_parts(
                LoadPhase::Compiling,
                geometry_total,
                geometry_total,
                textures_total,
                textures_total,
                cp,
            ));
        })
        .await?;

        // ── Phase 4: committed — `render()` switches to `render_all`, and
        //    pipelines created from here on compile when they are created
        //    (every reserved slot was compiled by the drain above).
        self.pipelines.set_deferred(false);
        self.scene_committed = true;
        self.load_phase = LoadPhase::Ready;
        if ends_full_load {
            // Two field writes; free with TAA off (nothing reads them).
            self.reset_temporal_history();
        }
        let final_stats = self.loading_stats();
        on_progress(final_stats);
        Ok(final_stats)
    }

    /// Phase 0 of [`Self::commit_load`]: derive + upload each registered geometry's
    /// needed pass representations (visibility / transparency) from the union of its
    /// bound materials — once each — then free the source (§1 ②).
    ///
    /// The resolution body + the mesh→geometry bindings it consumes land with the
    /// `add_mesh` deferral; today the geometry registry is empty (producers still use
    /// the legacy eager `insert`), so this reports the phase over a 0-count registry.
    fn resolve_geometry(
        &mut self,
        on_progress: &mut impl FnMut(crate::loading::LoadingStats),
    ) -> crate::error::Result<()> {
        let total = self.meshes.geometry_count();
        self.loading_geometry_total = total;
        self.loading_geometry_uploaded = 0;
        on_progress(self.loading_stats());

        // Derive + upload each geometry's needed representations once (per the union
        // of its bound materials), wire the bound meshes to the shared resource, and
        // free the source. Then sync each newly-resolved mesh into the spatial index
        // (deferred to here so skinned meshes flag correctly — the resource exists now).
        let wired = self
            .meshes
            .resolve_geometry(&self.materials, &self.transforms)?;
        for mesh_key in wired {
            self.sync_spatial_for_mesh(mesh_key);
        }

        self.loading_geometry_uploaded = total;
        on_progress(self.loading_stats());
        Ok(())
    }

    /// Imperative snapshot of the same `LoadingStats` that `commit_load`'s
    /// `on_progress` reports — for pollers driving a loading UI off a render-loop
    /// tick rather than the callback.
    pub fn loading_stats(&self) -> crate::loading::LoadingStats {
        crate::loading::LoadingStats::from_parts(
            self.load_phase,
            self.loading_geometry_total,
            self.loading_geometry_uploaded,
            self.loading_textures_total,
            self.loading_textures_uploaded,
            self.compile_progress(),
        )
    }

    /// Returns the active feature gates picked at construction time.
    pub fn features(&self) -> &RendererFeatures {
        &self.features
    }

    /// Force-compile the routinely-used WebGPU pipelines ahead of the
    /// first user-interactive frame, so the first draw doesn't stall
    /// on shader compilation, exploiting the browser's PSO cache so the
    /// driver reuses already-compiled pipeline state objects.
    ///
    /// ## What's already prewarmed at construction time
    ///
    /// `AwsmRendererBuilder::build()` already compiles, in parallel:
    ///
    /// - **Opaque-compute** material kernels — only the empty kernel for the
    ///   active MSAA (the no-meshes / skybox-only fallback). The first-party
    ///   material shaders (PBR / Unlit / Toon / Flipbook) are **NOT** compiled
    ///   at boot — they compile lazily on first use via
    ///   [`Self::ensure_scene_pipelines`], so a project that uses none of them
    ///   pays zero material-shader compile cost at startup. See the
    ///   `MaterialOpaquePipelines` module docs + `shader_descriptors_and_layouts`.
    /// - **Geometry render pipelines** — every (MSAA × instancing ×
    ///   storage-array × cull_mode) variant. See
    ///   `GeometryRenderPipelineKeys::new`.
    /// - **HZB / coverage / classify / light-culling** passes — built once
    ///   during `RenderPasses::new`. Shadow caster + EVSM compile on the
    ///   first shadow-casting light; decal (+ classify/composite) and the
    ///   cluster-LOD cut compile at the first commit that actually has a
    ///   decal / cluster mesh; bloom + SSR compile on their first
    ///   `set_post_processing` enable (axis 1 — see the classification
    ///   comment in `render_passes.rs::describe_shaders`).
    ///
    /// So this method is **mostly a labelling hook today** — its real
    /// payoff is the call-site UX: a consumer can advance their boot
    /// loader to "Compiling shaders…" before this call and back to
    /// "Loading assets…" after, giving users a precise progress
    /// indicator over the multi-hundred-ms shader-compile window that
    /// previously appeared as a generic "Initializing renderer…".
    ///
    /// ## What this method does today
    ///
    /// - **Builder-time prewarm** has already compiled the empty-opaque kernel,
    ///   the geometry passes, hzb, material_classify, effects, decal, shadows,
    ///   and the picker / line variants — but **not** the first-party material
    ///   pipelines (those are lazy). Calling this at the end of `build()` kicks
    ///   `ensure_scene_pipelines`, which compiles whatever the *live* scene
    ///   actually needs (none, on an empty scene); cached keys return
    ///   immediately.
    ///
    /// - **Per-scene transparent prewarm** runs whenever the caller
    ///   invokes this method after meshes have been populated. It
    ///   walks `self.meshes`, deduplicates by
    ///   `(buffer_info, material)` (the granularity the transparent
    ///   pipeline cache keys against), and issues one batched
    ///   `ensure_keys` covering every unique transparent shader +
    ///   pipeline variant the live scene needs. The first transparent
    ///   draw then hits warm cache instead of stalling on N
    ///   `createRenderPipelineAsync` awaits. Mirrors what
    ///   `finalize_gpu_textures` does on a texture-pool-dirty cycle;
    ///   safe to call any number of times (subsequent calls are
    ///   cache-hit no-ops).
    ///
    /// ## When the warm prewarm helps vs not
    ///
    /// The transparent shader/pipeline cache key includes
    /// `texture_pool_arrays_len` + `texture_pool_samplers_len`. Those
    /// values change every time a *new texture array shape* enters the
    /// pool — which on a fresh load happens once when the first model's
    /// textures finalize, and then never again for the same scene.
    /// So:
    ///
    /// - If the caller invokes `prewarm_pipelines()` **before any
    ///   models are loaded** (the historical pattern), the texture
    ///   pool is empty (`arrays_len = 0`), and any pipelines warmed
    ///   here are invalidated the moment the first model finishes
    ///   loading and the pool grows. The call is a no-op for that
    ///   case — only its tracing span fires.
    /// - If the caller invokes it **after a model has loaded** (or
    ///   the texture-pool capacity is otherwise pinned at the value
    ///   the scene will actually use), the warmed pipelines are the
    ///   real ones the renderer will draw with. This is the case
    ///   that absorbs the per-mesh first-draw stall when *switching*
    ///   between models that share the texture-pool shape but
    ///   introduce new geometry attribute combinations.
    ///
    /// ## Idempotent + cheap on warm cache
    ///
    /// Calling this multiple times is a no-op past the first
    /// invocation: every underlying `ensure_keys` is a cache-keyed
    /// lookup. On a Chrome session with a warm GPU disk cache, the
    /// whole call completes in <5 ms. On a cold cache (post-redeploy
    /// first-ever visit) it costs 50–500 ms per N transparent
    /// variants — the same compile tax the first draw would have
    /// paid, just relocated to a phase the consumer can label
    /// clearly.
    ///
    /// ## Material pipelines (classify / opaque / edge resolve)
    ///
    /// These are compiled by the single render-driven operation
    /// [`Self::ensure_scene_pipelines`], which this method kicks once up
    /// front so the awaited readiness path (`wait_for_pipelines_ready`)
    /// has promises to drain. It covers every live bucket (first-party
    /// canonical, PBR/Toon feature-set variants, and custom dynamic
    /// materials) at the active AA config; idempotent on cache hits.
    pub(crate) async fn prewarm_pipelines(&mut self) -> crate::error::Result<()> {
        let _maybe_span = if self.logging.cpu.sub_frame() {
            Some(tracing::span!(tracing::Level::INFO, "Prewarm Pipelines").entered())
        } else {
            None
        };

        // Material pipelines (classify / opaque / per-shader + skybox +
        // final_blend edge resolve) are compiled by THE single render-driven
        // operation: `ensure_scene_pipelines`. Kick it here so the up-front
        // warm path (`wait_for_pipelines_ready`) has the promises in flight
        // to drain. It compiles only the ACTIVE config's variants for every
        // live bucket (incl. PBR feature-set variants — they live in
        // `bucket_entries` even with an empty custom registry), handles any
        // bucket-SET change (resize buffers + clear stale caches first), and
        // is idempotent on a warm cache. The edge-resolve set is rebuilt
        // inside it via the same `MaterialEdgePipelines::build_descriptors` /
        // `desired_keys` path the background relaunch uses, so the two never
        // diverge.
        self.ensure_scene_pipelines()?;

        // Build one request per mesh. `ensure_keys` on both caches
        // dedupes internally by cache key, so we don't need to
        // dedupe at the request level — and dedup'ing here by
        // `(buffer_info, material)` OR-style (the previous
        // pre-existing pattern) misses pairs like (A,M1)(B,M2)(A,M2)
        // when M1 and M2 differ in `writes_depth`, which would
        // leave some meshes with stale pipeline-key map entries.
        let mut requests: Vec<
            crate::render_passes::material_transparent::pipeline::TransparentMeshPipelineRequest,
        > = Vec::new();
        for (mesh_key, mesh) in self.meshes.iter() {
            // Only warm transparent pipelines for transparent-pass meshes — an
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
            requests.push(
                crate::render_passes::material_transparent::pipeline::TransparentMeshPipelineRequest {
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
                },
            );
        }

        if requests.is_empty() {
            return Ok(());
        }

        self.render_passes
            .material_transparent
            .pipelines
            .set_render_pipeline_keys_batched(
                &self.gpu,
                requests,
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
            )
            .await?;

        Ok(())
    }

    /// Returns the current adaptive policy.
    pub fn optimization_policy(&self) -> &crate::optimization_policy::RendererOptimizationPolicy {
        &self.optimization_policy
    }

    /// Replaces the adaptive policy. Takes effect on the next
    /// `render()`. If the new policy disables `gpu_occlusion`
    /// (Force→Off, or Auto's hysteresis later landing there), the next
    /// frame's `compute_frame_optimizations` will flip
    /// `frame_optimizations.gpu_occlusion = false`, which render.rs
    /// uses to poison `compaction_buffers.args_ready` — so a future
    /// re-enable warms up through the CPU geometry path for one frame
    /// before drawIndirect resumes.
    pub fn set_optimization_policy(
        &mut self,
        policy: crate::optimization_policy::RendererOptimizationPolicy,
    ) {
        // Reset cooldown when the mode itself changes — flipping from
        // Auto to Force (or vice versa) shouldn't be held off by a
        // residual Auto cooldown counter.
        if policy.gpu_culling != self.optimization_policy.gpu_culling {
            self.frames_in_current_mode = u32::MAX / 2;
        }
        self.optimization_policy = policy;
    }

    /// Aggregate Phase-2.1 upload-ring telemetry across every
    /// renderer subsystem with a `MappedUploader`. Returned as a
    /// `(label, stats)` list so a caller (e.g. a dev telemetry export)
    /// can render per-subsystem + rolled-up totals.
    pub fn upload_ring_stats(
        &self,
    ) -> Vec<(
        &'static str,
        crate::buffer::mapped_staging_ring::UploadStats,
    )> {
        let mut v = vec![
            ("transforms", self.transforms.upload_stats()),
            ("materials", self.materials.upload_stats()),
            (
                "instances.transforms",
                self.instances.transform_upload_stats(),
            ),
            (
                "instances.attributes",
                self.instances.attribute_upload_stats(),
            ),
            (
                "meshes.meta.geometry",
                self.meshes.meta.geometry_upload_stats(),
            ),
            (
                "meshes.meta.material",
                self.meshes.meta.material_upload_stats(),
            ),
            (
                "meshes.skins.matrices",
                self.meshes.skins.matrices_upload_stats(),
            ),
            ("meshes.deform_data", self.meshes.deform_data.upload_stats()),
            (
                "meshes.morphs.geometry.weights",
                self.meshes.morphs.geometry.weights_upload_stats(),
            ),
            (
                "meshes.morphs.material.weights",
                self.meshes.morphs.material.weights_upload_stats(),
            ),
            (
                "meshes.morphs.material.values",
                self.meshes.morphs.material.values_upload_stats(),
            ),
            (
                "textures.transforms",
                self.textures.texture_transforms_upload_stats(),
            ),
            ("meshes.pool", self.meshes.upload_stats()),
            // Phase-2.1 raw-writeBuffer promotions (this sprint):
            ("camera", self.camera.upload_stats()),
            ("frame_globals", self.frame_globals.upload_stats()),
            ("lights", self.lights.upload_stats()),
            ("shadows", self.shadows.upload_stats()),
        ];
        if let Some(occ) = self.occlusion_buffers.as_ref() {
            v.push(("occlusion", occ.upload_stats()));
        }
        v
    }
}

/// Coarse-grained stages the renderer passes through during
/// [`AwsmRendererBuilder::build`]. Subscribers passed via
/// [`AwsmRendererBuilder::with_phase_handler`] get a callback at each
/// transition; consumer UIs can map these to whatever progress
/// message they want to show.
///
/// The most useful UX win these surface is the **cold WebGPU cache**
/// case: a fresh Chrome profile can sit on `CompilingShaders` for
/// tens of seconds while Dawn + the GPU driver lower every shader to
/// MSL on the first visit. Showing "Browser is compiling shaders…
/// (first load may take a while)" rather than a frozen "Initializing
/// renderer…" is the difference between a user assuming the app is
/// broken and a user knowing the browser is doing real work that
/// will be cached next time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RendererLoadingPhase {
    /// Adapter / device acquisition + initial bookkeeping +
    /// supporting GPU resource generation (IBL default cubemaps,
    /// BRDF LUT compute, opaque-mipgen pipeline) + render-pass
    /// shader cache key collection. No Dawn shader / pipeline
    /// compile work in this phase — it's the concurrent setup that
    /// feeds the cross-renderer pool.
    Init,
    /// The cross-renderer shader pool is running:
    /// one `Shaders::ensure_keys` covering every shader the
    /// renderer compiles (RenderPasses + Picker + LineRenderer +
    /// Shadows caster + Effects + Display), joined with EVSM
    /// inline-shader `validate_shader` futures. On a cold PSO disk
    /// cache this is where Dawn lowers WGSL → MSL; on a warm cache
    /// it's a cache-hit lookup.
    CompilingShaders,
    /// The cross-renderer pipeline pool is running: one
    /// `try_join`'d `ComputePipelines::ensure_keys` +
    /// `RenderPipelines::ensure_keys` covering every compute and
    /// render pipeline across the entire renderer.
    BuildingPipelines,
    /// All renderer-init work done; ready to render.
    Ready,
}

/// Boxed phase-transition callback handed to the builder via
/// [`AwsmRendererBuilder::with_phase_handler`]. wasm is
/// single-threaded so we don't need `Send + Sync`.
pub type RendererLoadingPhaseHandler = Box<dyn FnMut(RendererLoadingPhase)>;

/// Immutable snapshot of every build-time config knob the embedder chose — the
/// declare→commit-for-config analog of the load transaction. Captured at
/// `build()` and stored on [`AwsmRenderer`]; [`AwsmRenderer::remove_all`]
/// rebuilds straight from it via [`AwsmRendererBuilder::from_spec`], so a
/// scene-data wipe can NEVER silently drop a config (the historical hand-copy
/// in `remove_all` repeatedly did — bucket cap, shadow-K, brdf-lut, env colors).
///
/// Mirrors the builder's raw inputs exactly (the `Option`s + the depth override),
/// not resolved values, so `from_spec(...).build()` re-runs identical resolution.
/// The only builder fields NOT captured are `gpu` (passed to `from_spec`
/// separately) and `phase_handler` (a non-clonable callback irrelevant to a
/// rebuild). Add a field here whenever a new build-time `with_*` knob is added.
#[derive(Clone)]
pub struct RendererConfigSpec {
    logging: AwsmRendererLogging,
    render_texture_formats: Option<RenderTextureFormats>,
    brdf_lut_options: BrdfLutOptions,
    clear_color: Color,
    skybox_colors: CubemapBitmapColors,
    ibl_filtered_env_colors: CubemapBitmapColors,
    ibl_irradiance_colors: CubemapBitmapColors,
    anti_aliasing: AntiAliasing,
    post_processing: PostProcessing,
    shadows_config: Option<shadows::ShadowsConfig>,
    features: RendererFeatures,
    preallocation: crate::preallocation::Preallocation,
    max_edge_budget: Option<u32>,
    bucket_config: Option<crate::dynamic_materials::BucketConfig>,
    pbr_specialization: awsm_renderer_materials::pbr::PbrSpecialization,
    prep_config: crate::render_passes::material_prep::PrepPassConfig,
    optimization_policy: crate::optimization_policy::RendererOptimizationPolicy,
    scene_spatial_config: Option<crate::scene_spatial::SceneSpatialConfig>,
    recommended_shadow_quality_tier: Option<crate::shadows::ShadowQualityTier>,
    render_texture_formats_depth_override: Option<awsm_renderer_core::texture::TextureFormat>,
}

/// What a reserved-pool drain did (`AwsmRenderer::compile_pending_pipelines`).
#[derive(Default)]
pub(crate) struct PendingPipelines {
    /// Reserved slots that now hold a compiled pipeline.
    pub compiled: usize,
    /// Compute pipelines the driver rejected. Their slots are still reserved.
    pub failed_compute: Vec<(
        pipelines::compute_pipeline::ComputePipelineKey,
        pipelines::compute_pipeline::AwsmComputePipelineError,
    )>,
    /// Render pipelines the driver rejected. Their slots are still reserved.
    pub failed_render: Vec<(
        pipelines::render_pipeline::RenderPipelineKey,
        pipelines::render_pipeline::AwsmRenderPipelineError,
    )>,
}

impl PendingPipelines {
    pub(crate) fn has_failures(&self) -> bool {
        !self.failed_compute.is_empty() || !self.failed_render.is_empty()
    }

    /// The strict reading: any rejected pipeline is the error, otherwise the
    /// number compiled.
    pub(crate) fn into_result(self) -> crate::error::Result<usize> {
        if let Some((_, err)) = self.failed_compute.into_iter().next() {
            return Err(err.into());
        }
        if let Some((_, err)) = self.failed_render.into_iter().next() {
            return Err(err.into());
        }
        Ok(self.compiled)
    }
}

/// Builder for `AwsmRenderer`.
pub struct AwsmRendererBuilder {
    gpu: AwsmRendererGpuBuilderKind,
    logging: AwsmRendererLogging,
    render_texture_formats: Option<RenderTextureFormats>,
    brdf_lut_options: BrdfLutOptions,
    clear_color: Color,
    // all these colors are typically replaced when loading external textures
    // but we want something to show by default
    skybox_colors: CubemapBitmapColors,
    ibl_filtered_env_colors: CubemapBitmapColors,
    ibl_irradiance_colors: CubemapBitmapColors,
    anti_aliasing: AntiAliasing,
    post_processing: PostProcessing,
    /// Renderer-wide shadow config picked up at construction time.
    /// Resource-shaped fields (`atlas_size`, `point_shadow_resolution`,
    /// `max_point_shadows`, `evsm_atlas_size`) are baked into the
    /// shadow textures; runtime tweaks of those need a renderer
    /// rebuild. Defaults via `ShadowsConfig::default()` if unset.
    shadows_config: Option<shadows::ShadowsConfig>,
    /// Opt-in feature gates. Defaults to both flags `false` so library
    /// consumers pay zero cost for unused GPU-driven culling / decal
    /// infrastructure.
    features: RendererFeatures,
    /// Memory to take at the start. See [`Self::with_preallocation`].
    preallocation: crate::preallocation::Preallocation,
    /// Block C.2: optional override for the
    /// [`MaterialEdgeBuffers`](crate::render_passes::material_opaque::edge_buffers::MaterialEdgeBuffers)
    /// `MAX_EDGE_BUDGET`. `None` → platform default (desktop). Set
    /// via [`AwsmRendererBuilder::with_max_edge_budget`] to grow the
    /// edge budget upfront for pathological-edge-density scenes
    /// (dense foliage at 4K, etc.). Consumers monitoring
    /// edge_overflow_count via CPU readback can also grow the budget
    /// at runtime via [`AwsmRenderer::set_max_edge_budget`].
    max_edge_budget: Option<u32>,
    /// Registration ceiling for co-resident material buckets (§2). `None`
    /// → default 32 (identical to today). Set via
    /// [`AwsmRendererBuilder::with_bucket_config`]; validated `1..=65534`.
    bucket_config: Option<crate::dynamic_materials::BucketConfig>,
    /// Which PBR features give a material an opaque kernel of its own.
    /// Default [`PbrSpecialization::ExpensiveFeatures`]; set via
    /// [`AwsmRendererBuilder::with_pbr_specialization`].
    ///
    /// [`PbrSpecialization::ExpensiveFeatures`]: awsm_renderer_materials::pbr::PbrSpecialization::ExpensiveFeatures
    pbr_specialization: awsm_renderer_materials::pbr::PbrSpecialization,
    /// Plan B shared-prep + deferred-shadow config
    /// (`docs/plans/deferred-shared-prep-pass.md`). Inert until the prep pass is
    /// wired in; `enabled` defaults `false` (legacy recompute-in-shader path).
    prep_config: crate::render_passes::material_prep::PrepPassConfig,
    /// Adaptive runtime policy. Defaults to `Auto` mode for the
    /// gpu_culling path; library consumers can override at build time
    /// (or via `AwsmRenderer::set_optimization_policy` later) to force
    /// the path on/off or to retune the Auto thresholds.
    optimization_policy: crate::optimization_policy::RendererOptimizationPolicy,
    /// Optional consumer-supplied callback fired at each
    /// [`RendererLoadingPhase`] transition during `build()`. UI
    /// consumers wire this to update a loading overlay; tracing /
    /// telemetry consumers can use it to record per-phase elapsed
    /// time.
    phase_handler: Option<RendererLoadingPhaseHandler>,
    /// Optional override for the BVH rebuild cadence. `None` →
    /// `SceneSpatialConfig::default()`. Set via
    /// [`AwsmRendererBuilder::with_scene_spatial_config`] directly
    /// or indirectly via [`AwsmRendererBuilder::with_profile`].
    scene_spatial_config: Option<crate::scene_spatial::SceneSpatialConfig>,
    /// Recommended `ShadowQualityTier` from the active profile.
    /// Surfaced via [`AwsmRenderer::recommended_shadow_quality_tier`]
    /// so scene-side code that registers shadow-casting lights can
    /// apply the matching `LightShadowParams` preset on insert.
    /// `None` when no profile is set.
    recommended_shadow_quality_tier: Option<crate::shadows::ShadowQualityTier>,
    /// Pending depth-format override stashed by `with_profile` when
    /// no user-supplied `RenderTextureFormats` exists yet. Applied
    /// inside `build()` after the per-device probe — that's where
    /// the rest of the format defaults come from. `None` when no
    /// profile selected one (or the user already supplied a full
    /// formats struct, in which case `with_profile` mutates it in
    /// place).
    render_texture_formats_depth_override: Option<awsm_renderer_core::texture::TextureFormat>,
}

/// WebGPU builder input for `AwsmRendererBuilder`.
pub enum AwsmRendererGpuBuilderKind {
    /// Build from a WebGPU builder.
    WebGpuBuilder(AwsmRendererWebGpuBuilder),
    /// Use an already-built WebGPU context.
    WebGpuBuilt(AwsmRendererWebGpu),
}

impl From<AwsmRendererWebGpuBuilder> for AwsmRendererGpuBuilderKind {
    fn from(builder: AwsmRendererWebGpuBuilder) -> Self {
        AwsmRendererGpuBuilderKind::WebGpuBuilder(builder)
    }
}

impl From<AwsmRendererWebGpu> for AwsmRendererGpuBuilderKind {
    fn from(gpu: AwsmRendererWebGpu) -> Self {
        AwsmRendererGpuBuilderKind::WebGpuBuilt(gpu)
    }
}

impl AwsmRendererBuilder {
    /// Creates a new renderer builder from a WebGPU builder or context.
    pub fn new(gpu: impl Into<AwsmRendererGpuBuilderKind>) -> Self {
        Self {
            gpu: gpu.into(),
            logging: AwsmRendererLogging::default(),
            render_texture_formats: None,
            clear_color: Color::BLACK,
            brdf_lut_options: BrdfLutOptions::default(),
            skybox_colors: CubemapBitmapColors {
                z_positive: Color::BLACK,
                z_negative: Color::BLACK,
                x_positive: Color::BLACK,
                x_negative: Color::BLACK,
                y_positive: Color::BLACK,
                y_negative: Color::BLACK,
            },
            // skybox_colors: CubemapBitmapColors {
            //     z_positive: Color::from_hex_rgb(0xFF0000), // red
            //     z_negative: Color::from_hex_rgb(0x00FF00), // green
            //     x_positive: Color::from_hex_rgb(0x0000FF), // blue
            //     x_negative: Color::from_hex_rgb(0xFFFF00), // yellow
            //     y_positive: Color::from_hex_rgb(0xFF00FF), // magenta
            //     y_negative: Color::from_hex_rgb(0x00FFFF), // cyan
            // },
            ibl_filtered_env_colors: CubemapBitmapColors {
                z_positive: Color::WHITE,
                z_negative: Color::WHITE,
                x_positive: Color::WHITE,
                x_negative: Color::WHITE,
                y_positive: Color::WHITE,
                y_negative: Color::WHITE,
            },
            ibl_irradiance_colors: CubemapBitmapColors {
                z_positive: Color::WHITE,
                z_negative: Color::WHITE,
                x_positive: Color::WHITE,
                x_negative: Color::WHITE,
                y_positive: Color::WHITE,
                y_negative: Color::WHITE,
            },
            anti_aliasing: AntiAliasing::default(),
            post_processing: PostProcessing::default(),
            shadows_config: None,
            features: RendererFeatures::default(),
            preallocation: Default::default(),
            max_edge_budget: None,
            bucket_config: None,
            pbr_specialization: awsm_renderer_materials::pbr::PbrSpecialization::default(),
            prep_config: crate::render_passes::material_prep::PrepPassConfig::default(),
            optimization_policy: crate::optimization_policy::RendererOptimizationPolicy::default(),
            phase_handler: None,
            scene_spatial_config: None,
            recommended_shadow_quality_tier: None,
            render_texture_formats_depth_override: None,
        }
    }

    /// Snapshot every build-time config knob into a [`RendererConfigSpec`].
    /// Called by `build()` to stash the spec on the renderer for `remove_all`.
    /// Every field except `gpu` + `phase_handler` is captured.
    fn to_config_spec(&self) -> RendererConfigSpec {
        RendererConfigSpec {
            logging: self.logging.clone(),
            render_texture_formats: self.render_texture_formats.clone(),
            brdf_lut_options: self.brdf_lut_options.clone(),
            clear_color: self.clear_color.clone(),
            skybox_colors: self.skybox_colors.clone(),
            ibl_filtered_env_colors: self.ibl_filtered_env_colors.clone(),
            ibl_irradiance_colors: self.ibl_irradiance_colors.clone(),
            anti_aliasing: self.anti_aliasing.clone(),
            post_processing: self.post_processing.clone(),
            shadows_config: self.shadows_config.clone(),
            features: self.features.clone(),
            preallocation: self.preallocation,
            max_edge_budget: self.max_edge_budget,
            bucket_config: self.bucket_config,
            pbr_specialization: self.pbr_specialization,
            prep_config: self.prep_config,
            optimization_policy: self.optimization_policy.clone(),
            scene_spatial_config: self.scene_spatial_config,
            recommended_shadow_quality_tier: self.recommended_shadow_quality_tier,
            render_texture_formats_depth_override: self.render_texture_formats_depth_override,
        }
    }

    /// Reconstruct a builder from a [`RendererConfigSpec`] + a GPU context — the
    /// one-line, drift-free basis for [`AwsmRenderer::remove_all`]. `phase_handler`
    /// is `None` (a rebuild needs no boot-phase callback).
    pub fn from_spec(gpu: impl Into<AwsmRendererGpuBuilderKind>, spec: RendererConfigSpec) -> Self {
        Self {
            gpu: gpu.into(),
            logging: spec.logging,
            render_texture_formats: spec.render_texture_formats,
            brdf_lut_options: spec.brdf_lut_options,
            clear_color: spec.clear_color,
            skybox_colors: spec.skybox_colors,
            ibl_filtered_env_colors: spec.ibl_filtered_env_colors,
            ibl_irradiance_colors: spec.ibl_irradiance_colors,
            anti_aliasing: spec.anti_aliasing,
            post_processing: spec.post_processing,
            shadows_config: spec.shadows_config,
            features: spec.features,
            preallocation: spec.preallocation,
            max_edge_budget: spec.max_edge_budget,
            bucket_config: spec.bucket_config,
            pbr_specialization: spec.pbr_specialization,
            prep_config: spec.prep_config,
            optimization_policy: spec.optimization_policy,
            phase_handler: None,
            scene_spatial_config: spec.scene_spatial_config,
            recommended_shadow_quality_tier: spec.recommended_shadow_quality_tier,
            render_texture_formats_depth_override: spec.render_texture_formats_depth_override,
        }
    }

    /// Apply a coordinated set of defaults from a
    /// [`crate::profile::RendererProfile`]. Sets `anti_aliasing`,
    /// `post_processing`, `features`, `optimization_policy`,
    /// `shadows_config`, `max_edge_budget`, `scene_spatial_config`,
    /// and the recommended shadow quality tier — all the knobs whose
    /// right starting value differs between mobile-class and
    /// desktop-class targets.
    ///
    /// **Call order**: invoke this **first**, then chain any per-knob
    /// `with_*` overrides — the profile mutates the builder's state
    /// immediately, so later `with_*` calls win.
    ///
    /// Frontends typically resolve the profile from a URL parameter
    /// (`?mobile=true`) via
    /// [`awsm_renderer_web_shared::perf::resolve_renderer_profile`](https://github.com/dakom/awsm-renderer/blob/main/crates/web-shared/src/perf.rs)
    /// and pass the result here.
    ///
    /// **Per-light shadow params** aren't owned by the renderer
    /// builder — scene-side code reads
    /// [`AwsmRenderer::recommended_shadow_quality_tier`] after build
    /// and applies the matching `LightShadowParams` preset on each
    /// shadow-casting light registration.
    pub fn with_profile(mut self, profile: crate::profile::RendererProfile) -> Self {
        let defaults = profile.defaults();
        self.anti_aliasing = defaults.anti_aliasing;
        self.post_processing = defaults.post_processing;
        self.features = defaults.features;
        self.optimization_policy = defaults.optimization_policy;
        self.shadows_config = Some(defaults.shadows_config);
        self.max_edge_budget = Some(defaults.max_edge_budget);
        self.scene_spatial_config = Some(defaults.scene_spatial);
        self.recommended_shadow_quality_tier = Some(defaults.shadow_quality_tier);
        // Render-texture format override: only the `depth` field
        // varies by profile today. Build a `RenderTextureFormats`
        // around the per-device baseline at `build()` time if the
        // user hasn't supplied one — we can't do the async default
        // probe here in a sync builder method. The depth override
        // gets re-applied inside `build()` (see the
        // `render_texture_formats` materialization there).
        if let Some(formats) = self.render_texture_formats.as_mut() {
            formats.depth = defaults.render_texture_formats.depth;
        } else {
            // Stash the override on a builder-private field so the
            // build() async path can apply it once the per-device
            // defaults have been probed. We re-use
            // `render_texture_formats` indirectly via the
            // post-profile mutation below.
            self.render_texture_formats_depth_override =
                Some(defaults.render_texture_formats.depth);
        }
        self
    }

    /// Override the BVH rebuild cadence directly. The
    /// [`crate::profile::RendererProfile`] is the usual surface for
    /// this; only call this directly for bespoke tuning.
    pub fn with_scene_spatial_config(
        mut self,
        config: crate::scene_spatial::SceneSpatialConfig,
    ) -> Self {
        self.scene_spatial_config = Some(config);
        self
    }

    /// Block C.2: override the default `MAX_EDGE_BUDGET` for the
    /// MSAA edge-resolve buffers. Default picks
    /// `DEFAULT_MAX_EDGE_BUDGET_DESKTOP` (512k edge pixels). Mobile
    /// consumers should pass `DEFAULT_MAX_EDGE_BUDGET_MOBILE`
    /// (256k); pathological-edge content can pass higher values
    /// (e.g. 1M) to absorb dense foliage at 4K.
    ///
    /// Live tuning at runtime is also available via
    /// [`AwsmRenderer::set_max_edge_budget`] — call it when
    /// [`note_edge_overflow_observed`](crate::render_passes::material_opaque::edge_buffers::note_edge_overflow_observed)
    /// fires (indicating overflow this session).
    pub fn with_max_edge_budget(mut self, budget: u32) -> Self {
        self.max_edge_budget = Some(budget.max(1));
        self
    }

    /// Sets the registration ceiling for co-resident material buckets
    /// (`docs/plans/increase-materials.md` §2). Default is 32 (identical to
    /// today). Valid range `1..=65534`; an out-of-range value is clamped
    /// into range here and logged, so the builder never produces a registry
    /// that can mint a bucket index the edge encoding can't represent. The
    /// cap sizes nothing per-frame — every GPU width follows the *live*
    /// bucket count, so a high cap costs nothing until the count grows.
    pub fn with_bucket_config(mut self, config: crate::dynamic_materials::BucketConfig) -> Self {
        let config = match config.validate() {
            Ok(()) => config,
            Err(msg) => {
                let clamped = config
                    .max_bucket_entries
                    .clamp(1, crate::dynamic_materials::MAX_BUCKET_ENTRIES_CEILING);
                tracing::warn!(
                    target: "awsm_renderer::dynamic_materials",
                    "with_bucket_config: {msg}; clamping to {clamped}"
                );
                crate::dynamic_materials::BucketConfig {
                    max_bucket_entries: clamped,
                }
            }
        };
        self.bucket_config = Some(config);
        self
    }

    /// Chooses which PBR features give a material an opaque kernel (bucket)
    /// of its own. A kernel is ~240 KB of WGSL and about half a second of
    /// cold compile, so every distinct feature set costs a load that much.
    ///
    /// The default, [`PbrSpecialization::ExpensiveFeatures`], compiles the
    /// three features that are free to carry unused (vertex colour, emissive
    /// strength, IOR) into every opaque PBR kernel, so materials that differ
    /// only in those share one kernel; every other feature still gets its
    /// own. A scene renders exactly as with one kernel per feature set, and
    /// a frame costs the same.
    ///
    /// [`PbrSpecialization::LobesOnly`] shares specular, transmission, volume
    /// and dispersion as well: one kernel fewer for each pair of materials
    /// that differ only in those, at a GPU cost on every opaque PBR pixel
    /// (opaque pass +15 to +68 %, frame +3 to +13 % on an Apple M1).
    /// [`PbrSpecialization::EveryFeature`] restores one kernel per exact
    /// feature set (the behaviour up to 0.40).
    ///
    /// Build-time only. The transparent pass is not affected.
    ///
    /// [`PbrSpecialization::ExpensiveFeatures`]: awsm_renderer_materials::pbr::PbrSpecialization::ExpensiveFeatures
    /// [`PbrSpecialization::LobesOnly`]: awsm_renderer_materials::pbr::PbrSpecialization::LobesOnly
    /// [`PbrSpecialization::EveryFeature`]: awsm_renderer_materials::pbr::PbrSpecialization::EveryFeature
    pub fn with_pbr_specialization(
        mut self,
        specialization: awsm_renderer_materials::pbr::PbrSpecialization,
    ) -> Self {
        self.pbr_specialization = specialization;
        self
    }

    /// Max shadow casters that can overlap a single pixel (`K`) — sizes the
    /// per-pixel shadow-visibility buffer. Clamped to
    /// `1..=PrepPassConfig::MAX_SHADOW_CASTERS_PER_PIXEL_CEILING`.
    pub fn with_max_shadow_casters_per_pixel(mut self, k: u32) -> Self {
        self.prep_config.max_shadow_casters_per_pixel =
            k.clamp(1, crate::render_passes::material_prep::PrepPassConfig::MAX_SHADOW_CASTERS_PER_PIXEL_CEILING);
        self
    }

    /// Subscribes to renderer-init phase transitions. The callback
    /// fires once per [`RendererLoadingPhase`] entry — see the enum
    /// docs for what each phase covers. Frontends use this to render
    /// a phase-specific loading message instead of one generic
    /// "Initializing renderer…" line that covers the entire (cold
    /// load: tens of seconds; warm load: ~1s) window.
    pub fn with_phase_handler<F>(mut self, handler: F) -> Self
    where
        F: FnMut(RendererLoadingPhase) + 'static,
    {
        self.phase_handler = Some(Box::new(handler));
        self
    }

    /// Opts into renderer features. Both flags default to `false` so
    /// library consumers pay no cost for GPU-driven culling / decals
    /// when they don't need them. Game-side and editor builds should
    /// set this explicitly.
    pub fn with_features(mut self, features: RendererFeatures) -> Self {
        self.features = features;
        self
    }

    /// Allocates geometry buffers and shadow maps at the start that would
    /// otherwise grow, or be made, when they are first needed. For games that know
    /// what they will use. [`AwsmRenderer::remove_all`] keeps the setting.
    pub fn with_preallocation(
        mut self,
        preallocation: crate::preallocation::Preallocation,
    ) -> Self {
        self.preallocation = preallocation;
        self
    }

    /// Sets the adaptive runtime policy. Independent of
    /// `with_features`: features gate **allocation** (does the HZB
    /// texture exist?), policy gates **engagement** (do we build it
    /// this frame?). Default is `Auto` for `gpu_culling`; pass
    /// `OptimizationMode::Force` for editor / regression-testing
    /// builds, or `Off` for a CPU-only baseline.
    pub fn with_optimization_policy(
        mut self,
        policy: crate::optimization_policy::RendererOptimizationPolicy,
    ) -> Self {
        self.optimization_policy = policy;
        self
    }

    /// Pins a renderer-wide shadow configuration that the new
    /// `Shadows` will use at construction. Use this when loading an
    /// `awsm_renderer_scene::EditorProject` so the cube-pool size, EVSM
    /// atlas size, and 2D atlas size match the authored intent before
    /// any frame renders.
    pub fn with_shadows_config(mut self, config: shadows::ShadowsConfig) -> Self {
        self.shadows_config = Some(config);
        self
    }

    /// Sets BRDF LUT generation options.
    pub fn with_brdf_lut_options(mut self, options: BrdfLutOptions) -> Self {
        self.brdf_lut_options = options;
        self
    }

    /// Sets the filtered environment colors for IBL.
    pub fn with_ibl_filtered_env_colors(mut self, colors: CubemapBitmapColors) -> Self {
        self.ibl_filtered_env_colors = colors;
        self
    }

    /// Sets the anti-aliasing configuration.
    pub fn with_anti_aliasing(mut self, anti_aliasing: AntiAliasing) -> Self {
        self.anti_aliasing = anti_aliasing;
        self
    }

    /// Sets the post-processing configuration. Mirrors
    /// [`Self::with_anti_aliasing`] — used by
    /// [`AwsmRenderer::remove_all`] to preserve the live post-process
    /// state across the scene-clear rebuild, and by frontends that
    /// want to start from a non-default tonemapper / bloom / DoF
    /// config without going through `set_post_processing` after build.
    pub fn with_post_processing(mut self, post_processing: PostProcessing) -> Self {
        self.post_processing = post_processing;
        self
    }

    /// Pins the recommended shadow quality tier reported by
    /// [`AwsmRenderer::recommended_shadow_quality_tier`]. Normally set
    /// implicitly via [`Self::with_profile`]; this setter exists so
    /// [`AwsmRenderer::remove_all`] can preserve the value across a
    /// scene-clear rebuild without re-running profile resolution
    /// (which would clobber any post-profile per-knob overrides the
    /// frontend chained on top).
    pub fn with_recommended_shadow_quality_tier(
        mut self,
        tier: crate::shadows::ShadowQualityTier,
    ) -> Self {
        self.recommended_shadow_quality_tier = Some(tier);
        self
    }

    /// Sets the irradiance colors for IBL.
    pub fn with_ibl_irradiance_colors(mut self, colors: CubemapBitmapColors) -> Self {
        self.ibl_irradiance_colors = colors;
        self
    }

    /// Sets the skybox colors.
    pub fn with_skybox_colors(mut self, colors: CubemapBitmapColors) -> Self {
        self.skybox_colors = colors;
        self
    }

    /// Sets logging options for the renderer.
    pub fn with_logging(mut self, logging: AwsmRendererLogging) -> Self {
        self.logging = logging;
        self
    }

    /// Sets render texture formats.
    ///
    /// Clears any pending depth-format override stashed by an earlier
    /// [`Self::with_profile`] call — the explicit formats struct the
    /// caller is supplying here wins, per the documented builder
    /// contract ("later `with_*` calls win" over `with_profile`).
    /// Without this clear, the call sequence
    ///
    /// ```ignore
    /// .with_profile(RendererProfile::Mobile)            // stashes Depth24Plus
    /// .with_render_texture_formats(my_custom_formats)   // depth = Depth32Float
    /// ```
    ///
    /// would silently clobber `my_custom_formats.depth` back to
    /// `Depth24Plus` inside `build()`'s post-probe override-apply
    /// step.
    pub fn with_render_texture_formats(mut self, formats: RenderTextureFormats) -> Self {
        self.render_texture_formats = Some(formats);
        self.render_texture_formats_depth_override = None;
        self
    }

    /// Sets the clear color used for the main render pass.
    pub fn with_clear_color(mut self, color: Color) -> Self {
        self.clear_color = color;
        self
    }

    /// Builds the renderer and initializes GPU resources.
    pub async fn build(self) -> std::result::Result<AwsmRenderer, crate::error::AwsmError> {
        // Snapshot every build-time config knob BEFORE consuming the builder, so
        // `remove_all` can rebuild from it drift-free (the config analog of the
        // load transaction — see `RendererConfigSpec`).
        let config_spec = self.to_config_spec();
        let Self {
            gpu,
            logging,
            render_texture_formats,
            brdf_lut_options,
            clear_color,
            skybox_colors,
            ibl_filtered_env_colors,
            ibl_irradiance_colors,
            anti_aliasing,
            post_processing,
            shadows_config,
            mut features,
            preallocation,
            max_edge_budget,
            bucket_config,
            pbr_specialization,
            prep_config,
            optimization_policy,
            phase_handler,
            scene_spatial_config,
            recommended_shadow_quality_tier,
            render_texture_formats_depth_override,
        } = self;

        // Reject an unsupported AA mode before any GPU work (TAA combined with
        // MSAA / SMAA, a TAA scale outside 0.5..=1, an unsupported MSAA count).
        anti_aliasing.validate()?;
        if let Some(name) = features.unsupported_in_forward() {
            return Err(crate::error::AwsmError::ForwardUnsupported(name));
        }
        if features.opaque_path.is_forward() && anti_aliasing.taa.is_some() {
            return Err(crate::error::AwsmError::ForwardUnsupported("TAA"));
        }
        let post_processing = forward_post_processing(&features, post_processing);

        // The shadow-mask resolution selects the prep pass's pipelines (see
        // `PrepPassConfig::shadow_mask_half`), so a boot-time shadow config
        // must reach the first pipeline build.
        let mut prep_config = prep_config;
        prep_config.shadow_mask_half = shadows_config
            .as_ref()
            .is_some_and(|c| c.mask_resolution == shadows::ShadowMaskResolution::Half);

        let mut phase_handler = phase_handler;
        let build_start_ms = crate::profiling::boot_clock_ms();
        let mut phase_start_ms = build_start_ms;
        let mut emit_phase = |phase: RendererLoadingPhase| {
            // Log wall-clock between phases so the user can see where
            // cold-boot time actually goes (the boot-loader caption
            // shows the phase NAME but not how long the previous one
            // took). Tracing target is `awsm_renderer::boot_timing`
            // so consumers can filter for it explicitly.
            let now = crate::profiling::boot_clock_ms();
            let dt_phase = now - phase_start_ms;
            let dt_total = now - build_start_ms;
            tracing::info!(
                target: "awsm_renderer::boot_timing",
                "phase = {:?}  (+{:.0}ms phase, {:.0}ms total)",
                phase,
                dt_phase,
                dt_total,
            );
            phase_start_ms = now;
            if let Some(handler) = phase_handler.as_mut() {
                handler(phase);
            }
        };
        emit_phase(RendererLoadingPhase::Init);

        // Init sub-phase wall-clock marks (same `boot_timing` target as the
        // phase log) — Init used to lump device acquisition, resource
        // generation, and descriptor staging into one number; these say
        // where a slow Init actually goes.
        let mut sub_t = crate::profiling::boot_clock_ms();
        let mut submark = move |label: &str| {
            let now = crate::profiling::boot_clock_ms();
            tracing::info!(
                target: "awsm_renderer::boot_timing",
                "init sub-phase: {label} (+{:.0}ms)",
                now - sub_t,
            );
            sub_t = now;
        };

        let gpu = match gpu {
            AwsmRendererGpuBuilderKind::WebGpuBuilder(builder) => builder.build().await?,
            AwsmRendererGpuBuilderKind::WebGpuBuilt(gpu) => gpu,
        };
        submark("WebGPU device acquired");

        // Resolve `indirect_first_instance` against device capability.
        // After this point any `Auto` in the toggle is replaced by
        // `On` (when the device exposes the feature) or `Off` (when it
        // doesn't), so downstream code can read `.resolve(false)` and
        // get a deterministic boolean. `On` / `Off` overrides bypass
        // the capability probe entirely — useful for forcing the
        // portable fallback on a supported device (testing) or for
        // forcing the optimized path when out-of-band knowledge says
        // the device supports it.
        //
        // The two paths are *both* fully optimized for their config —
        // see [`crate::features::FeatureToggle`] and
        // [`AwsmRendererWebGpu::has_indirect_first_instance`] for the
        // capability semantics, and the geometry-pass + compaction
        // templating for the per-path code paths.
        let indirect_capability = gpu.has_indirect_first_instance();
        let resolved_indirect = features
            .indirect_first_instance
            .resolve(indirect_capability);
        if matches!(
            features.indirect_first_instance,
            crate::features::FeatureToggle::On
        ) && !indirect_capability
        {
            tracing::warn!(
                "`indirect_first_instance = On` but the device doesn't expose \
                 the `indirect-first-instance` WebGPU feature. drawIndirect \
                 calls with non-zero firstInstance will silently fail. \
                 Switch to Auto (default) or Off to use the portable path."
            );
        }
        features.indirect_first_instance = if resolved_indirect {
            crate::features::FeatureToggle::On
        } else {
            crate::features::FeatureToggle::Off
        };

        let mut render_texture_formats = match render_texture_formats {
            Some(formats) => formats,
            None => RenderTextureFormats::new(&gpu.device).await,
        };
        // Apply the profile's depth-format override (if any) on top of
        // the per-device defaults. Frontends that supplied their own
        // `RenderTextureFormats` already have `with_profile` mutate
        // the depth field in place — no second pass needed there.
        if let Some(depth_override) = render_texture_formats_depth_override {
            render_texture_formats.depth = depth_override;
        }
        // TAA's motion-vector path is renderer state (03 §2.4): the device's
        // at build (the debug override applies at the next
        // `set_anti_aliasing`).
        render_texture_formats.prep_velocity_path =
            crate::anti_alias::velocity_path_for_device(&gpu)
                == crate::anti_alias::TaaVelocityPath::PrepReconstruction;
        render_texture_formats.fallback_overlay =
            crate::anti_alias::TaaFallbackOverlay::for_storage_buffer_limit(
                gpu.device.limits().max_storage_buffers_per_shader_stage(),
            );

        // tracing::info!("Max bind groups: {}", gpu.device.limits().max_bind_groups());
        // tracing::info!(
        //     "Max texture size: {}",
        //     gpu.device.limits().max_texture_dimension_2d()
        // );

        let mut pipeline_layouts = PipelineLayouts::new();
        let mut bind_group_layouts = BindGroupLayouts::new();
        // DEFERRED from the start, until the first `commit_load`: no scene is
        // committed, so nothing can dispatch a pipeline. The passes that set
        // themselves up during `build()` (TAA, SMAA, bloom, SSR) and whatever
        // the app sets up before that commit (lights, post-processing, a scene
        // load) reserve their pipelines, and the commit compiles them all in
        // one batch, with the scene's settings (see
        // `ComputePipelines::set_deferred`).
        let mut pipelines = Pipelines::new();
        pipelines.set_deferred(true);
        let mut shaders = Shaders::new();

        let mut textures = Textures::new(&gpu)?;
        // The shared 1×1 NEUTRALS (white + flat normal) + default sampler:
        // every unbound built-in texture slot packs one of these, so the five
        // core slots sample unconditionally (branchless) with identity
        // results. Registered before ANY material can pack. Also guarantees
        // the pool is never empty, which the tiered pool layout leans on.
        textures.ensure_neutrals(&gpu)?;
        let camera = camera::CameraBuffer::new(&gpu)?;
        let frame_globals = crate::frame_globals::FrameGlobals::new(&gpu)?;

        // One mega-join covering every independent &gpu-only async
        // task in the build's setup stage:
        //
        //   - 3 default-cubemap creations (prefiltered IBL / irradiance
        //     IBL / skybox)
        //   - BRDF LUT generation
        //   - opaque-mipgen pipeline construction
        //   - `RenderPasses::describe_shaders` (bind-group setup +
        //     per-pass shader cache key collection — no Dawn
        //     shader/pipeline compile yet; that's stages 2 and 3
        //     below)
        //   - `RenderTextures::new`
        //
        // The five texture-prep futures only touch `&gpu` (the
        // `prepare_resources` half of the prepare/register split is
        // intentional infrastructure for exactly this kind of merge).
        // `RenderPasses::describe_shaders` holds `&mut` on the
        // shader / pipeline / bind-group-layout caches and reads
        // from `&mut textures` via `RenderPassInitContext`, but
        // those reads (pool.arrays_len, pool_sampler_set,
        // pool.texture_views, get_sampler over pool_sampler_set,
        // texture_transforms_gpu_buffer) are disjoint from anything
        // `IblTexture::register` / `Skybox::register` later mutate —
        // register inserts into `cubemaps` (separate from `pool`)
        // and pulls a sampler key out of `sampler_cache` without
        // ever touching `pool_sampler_set`. So we can safely defer
        // the registers (and the dependent Lights / Environment
        // construction) to the post-await sync block.
        let formats_for_textures = render_texture_formats.clone();
        // The two blit pipelines `RenderTextures::new` needs are the first
        // pipelines a renderer compiles, and on a cold GPU process that first
        // compile is slow (measured: ~0.35 s for 1.2 KB of WGSL). Nothing in
        // `build()` depends on them, so they are STARTED here and only
        // collected at the very end (`RenderTextures::new`, below, joins the
        // compiles already running — `blit_get_pipeline` dedupes in flight).
        // The shader plan, the boot shader modules and the pipeline
        // reservations all overlap with the wait instead of queueing behind
        // it. A failure is reported by the awaited call at the end.
        for sample_count in [None, Some(4)] {
            let gpu = gpu.clone();
            let color_format = formats_for_textures.color;
            wasm_bindgen_futures::spawn_local(async move {
                let _ = awsm_renderer_core::texture::blit::blit_get_pipeline(
                    &gpu,
                    color_format,
                    sample_count,
                )
                .await;
            });
        }
        let bind_groups = BindGroups::new(&features);
        // Resolved edge-pixel budget — mirrors what `MaterialEdgeBuffers` uses
        // (the builder override or the desktop default). Sizes the prep pass's
        // compact per-edge-sample shadow texture (Stage 5b-shadow). Computed here
        // since the edge buffers themselves are allocated further below.
        let resolved_max_edge_budget = max_edge_budget.unwrap_or(
            crate::render_passes::material_opaque::edge_buffers::DEFAULT_MAX_EDGE_BUDGET_DESKTOP,
        );

        let mut render_pass_init = RenderPassInitContext {
            gpu: &gpu,
            bind_group_layouts: &mut bind_group_layouts,
            pipeline_layouts: &mut pipeline_layouts,
            pipelines: &mut pipelines,
            shaders: &mut shaders,
            render_texture_formats: &mut render_texture_formats,
            textures: &mut textures,
            features: &features,
            anti_aliasing: &anti_aliasing,
            post_processing: &post_processing,
            prep_config: &prep_config,
            max_edge_budget: resolved_max_edge_budget,
        };

        // Phase A of RenderPasses (bind groups + shader cache key
        // collection) joins the texture-prep block. RenderPasses is
        // NOT a full `new()` here anymore — it's split into 3
        // stages so the orchestrator below can pool RenderPasses'
        // shader + pipeline cache keys with every tail subsystem
        // into one cross-renderer shader ensure_keys and one
        // try_join'd compute + render ensure_keys.
        //
        // The work inside this try_join! falls under
        // `RendererLoadingPhase::Init` per the enum's contract
        // (adapter / device + supporting GPU resources + cache-key
        // collection — no Dawn compile yet). The `CompilingShaders`
        // transition fires further down, right before the
        // cross-renderer `Shaders::ensure_keys` call where actual
        // WGSL → MSL compilation begins.
        // Deferred-boot: the IBL / skybox slots get 1×1 PLACEHOLDER cubemaps
        // and the BRDF LUT a 1×1 zero texture — structurally valid (every
        // lighting bind-group layout binds *something*) but generated for
        // free. `ensure_config_pipelines` swaps in the real defaults (via
        // the same `set_skybox`/`set_ibl`/`set_brdf_lut` paths a scene load
        // uses) unless the app already replaced them — so an empty project
        // never generates 256² cubemaps or bakes a 1024² LUT it won't show.
        // The opaque-mipgen pipeline (transmission-only) is likewise
        // deferred: compiled by `ensure_config_pipelines` on the first
        // commit whose content actually has a transmissive material.
        // The builder's authored colors + LUT options ride `config_spec`
        // (snapshotted above) for the deferred real-default generation;
        // the placeholders reuse the same colors so even a stray sample
        // reads the authored tint.
        let _ = brdf_lut_options;
        let (
            ibl_filtered_resources,
            ibl_irradiance_resources,
            skybox_resources,
            brdf_lut,
            mut render_passes_plan,
        ) = futures::try_join!(
            IblTexture::prepare_resources_sized(&gpu, ibl_filtered_env_colors, 1),
            IblTexture::prepare_resources_sized(&gpu, ibl_irradiance_colors, 1),
            Skybox::prepare_resources_sized(&gpu, skybox_colors, 1),
            async {
                BrdfLut::placeholder(&gpu)
                    .await
                    .map_err(crate::error::AwsmError::from)
            },
            RenderPasses::describe_shaders(&mut render_pass_init, &features),
        )?;
        let opaque_mipgen: Option<opaque_mipgen::OpaqueMipgen> = None;
        submark("placeholder lighting resources + shader plan");
        // Move `render_pass_init` into a discard binding so its
        // `&mut`-borrows of bind_group_layouts / pipeline_layouts /
        // pipelines / shaders / render_texture_formats / textures /
        // features end here unambiguously, freeing the post-await
        // registers below (which mutate `textures`) to compile
        // regardless of any future code that might otherwise extend
        // the borrow's NLL lifetime.
        let _ = render_pass_init;

        let lights = Lights::new(
            &gpu,
            Ibl::new(
                IblTexture::register(&gpu, &mut textures, ibl_filtered_resources)?,
                IblTexture::register(&gpu, &mut textures, ibl_irradiance_resources)?,
            ),
            brdf_lut,
        )?;
        let forward = features.opaque_path.is_forward();
        let meshes = Meshes::new(&gpu, &preallocation)?;
        let transforms = Transforms::new(&gpu)?;
        let instances = Instances::new(&gpu)?;
        let materials = Materials::new(&gpu, forward)?;
        let environment =
            Environment::new(Skybox::register(&gpu, &mut textures, skybox_resources)?);

        // Item (2): cross-renderer orchestration. After
        // describe_shaders + the texture-prep block finished above,
        // we now drive the full renderer-wide compile pool from one
        // place. Three awaits cover EVERYTHING (RenderPasses + tail
        // subsystems):
        //
        //   1. ONE `Shaders::ensure_keys` covering RenderPasses-owned
        //      shaders + Picker + LineRenderer + Shadows caster +
        //      Effects + Display.
        //   2. ONE EVSM validate join (3 inline-shader validates —
        //      kicked off via `compile_shader` inside
        //      `Shadows::build_descriptors` immediately after the
        //      shader ensure_keys returns).
        //   3. ONE `try_join`'d compute + render `ensure_keys`
        //      covering every compute / render pipeline across the
        //      entire renderer.
        //
        // The orchestrator owns the pool — `RenderPasses` can't
        // smuggle in a sequential `.await?` because its public API
        // is `describe_shaders → describe_pipelines → from_resolved`,
        // none of which compile pipelines themselves.

        // Sized for a small initial viewport; recreated by
        // `ClassifyBuffers::ensure_capacity` on first frame once the
        // real render-texture size is known.
        // Builder-time sizing — no dynamic materials yet, so bucket
        // count is the first-party-only baseline.
        // `register_material` calls `ensure_bucket_count` if it grows
        // the registry past the current value.
        let first_party_bucket_count =
            crate::dynamic_materials::first_party_bucket_entries().len() as u32;
        let material_classify_buffers =
            render_passes::material_classify::buffers::ClassifyBuffers::new(
                &gpu,
                1024,
                first_party_bucket_count,
            )?;
        // Seed the bucket LUT from the first-party entries so a scene that
        // never registers a dynamic material still classifies correctly;
        // `relayout_bucket_buffers` rebuilds it as the registry grows.
        let material_bucket_lut =
            render_passes::material_classify::bucket_lut::MaterialBucketLut::new(
                &gpu,
                &crate::dynamic_materials::first_party_bucket_entries(),
            )?;

        // Light-culling froxel buffers. Sized to a tiny placeholder
        // viewport; per-frame `ensure_viewport` grows them once the real
        // swap-chain size is known.
        let light_culling_buffers = render_passes::light_culling::LightCullingBuffers::new(
            &gpu,
            16,
            16,
            render_passes::light_culling::DEFAULT_SLICE_COUNT,
            render_passes::light_culling::DEFAULT_MAX_PER_FROXEL_CAPACITY,
            render_passes::light_culling::DEFAULT_MESH_INDICES_CAPACITY,
            render_passes::light_culling::DEFAULT_TILE_LIGHT_CAPACITY,
        )?;

        // MSAA-edge-resolve buffers (Stage 3 dispatch wiring). Allocated only
        // when MSAA is on AND the device supports the required limits
        // (maxStorageBuffersPerShaderStage >= 10 — the WebGPU baseline).
        // The per-shader edge_resolve pipeline layout fits in 4 bind groups
        // since the group(4) → extended-shadows(3) fold; the only remaining
        // device-cap constraint is the storage-buffer count.
        let multisampled_geometry = anti_aliasing.has_msaa_checked()?;
        let edge_resolve_enabled =
            multisampled_geometry && !forward && edge_resolve_supported(&gpu);
        let (material_edge_buffers, material_edge_layout_uniform) = if edge_resolve_enabled {
            use render_passes::material_opaque::edge_buffers::{
                build_edge_layout_uniform, MaterialEdgeBuffers,
            };
            // Built with NARROW slots: post-processing defaults have SSR off
            // at build time; enabling SSR recreates the buffers wide (see
            // set_post_processing's edge-slot flip).
            let edge_buffers = if let Some(budget) = max_edge_budget {
                MaterialEdgeBuffers::new_with_budget(&gpu, first_party_bucket_count, budget, false)?
            } else {
                MaterialEdgeBuffers::new(&gpu, first_party_bucket_count, false)?
            };
            let max_edge_budget = edge_buffers.max_edge_budget;
            let (uniform, _bytes) =
                build_edge_layout_uniform(&gpu, first_party_bucket_count, max_edge_budget)?;
            (Some(edge_buffers), Some(uniform))
        } else {
            (None, None)
        };

        // Decals subsystem — fixed-capacity GPU storage buffer
        // allocated up front; per-frame upload only touches the
        // bytes for currently-active decals. Gated by `features.decals`.
        let decals = if features.decals {
            Some(decals::Decals::new(&gpu)?)
        } else {
            None
        };

        // Occlusion-cull buffers. Starts at 1024 instances; grows 2×
        // when needed. Gated by `features.gpu_culling`.
        let occlusion_buffers = if features.gpu_culling {
            Some(render_passes::occlusion::buffers::OcclusionBuffers::new(
                &gpu,
            )?)
        } else {
            None
        };

        // Decal classify buckets. Starts at 1×1 tiles; `ensure_capacity`
        // resizes against the live viewport on first render. Gated by
        // `features.decals`.
        let decal_classify_buffers = if features.decals {
            Some(render_passes::material_decal::classify::buffers::DecalClassifyBuffers::new(&gpu)?)
        } else {
            None
        };

        // GPU compaction args buffer. Gated by `features.gpu_culling`.
        let compaction_buffers = if features.gpu_culling {
            Some(render_passes::occlusion::compaction::CompactionBuffers::new(&gpu)?)
        } else {
            None
        };

        // GPU mesh-pixel-coverage producer buffers. Allocated only
        // when `features.coverage_lod` is on — the producer pass
        // populates `MeshCoverage`, and with no opt-in consumer the
        // per-frame compute + readback would be pure waste.
        let coverage_buffers = if features.coverage_lod {
            Some(render_passes::coverage::buffers::CoverageBuffers::new(
                &gpu,
            )?)
        } else {
            None
        };

        // ── 1. Cross-renderer shader pool. Assemble every shader
        //       cache key — RenderPasses-owned (from the describe
        //       phase) + tail subsystems' statically-known keys. ONE
        //       Shaders::ensure_keys.
        //
        // `mem::take` the keys out of the plan rather than cloning:
        // `describe_pipelines` (which consumes the plan below) only
        // reads `plan.bindings`, never `plan.shader_cache_keys`, so
        // leaving the field empty is fine and avoids a per-build
        // allocation of a ~40-entry Vec on the cold path.
        let mut all_shader_keys: Vec<shaders::ShaderCacheKey> =
            std::mem::take(&mut render_passes_plan.shader_cache_keys);
        all_shader_keys.extend(shadows::ShadowsDescriptors::caster_shader_cache_keys());
        // Picker shaders are no longer batched here — the entire Picker
        // subsystem is deferred until first `pick()` query
        // (`AwsmRenderer::ensure_picker_compiled`). Cold-boot compiles
        // 0 picker pipelines even when `features.picking == true`.
        all_shader_keys.push(shaders::ShaderCacheKey::from(
            render_passes::lines::ShaderCacheKeyLine::default(),
        ));
        all_shader_keys.extend(
            render_passes::effects::pipeline::EffectsPipelines::shader_cache_keys_for(
                &anti_aliasing,
                &post_processing,
                features.reverse_z,
            )?,
        );
        all_shader_keys.extend(
            render_passes::display::pipeline::DisplayPipelines::shader_cache_keys_for(
                &post_processing,
                // Boot is always render_scale 1.0 (the supersample display
                // variant recompiles via `set_render_scale`).
                false,
            ),
        );
        // Deferred-boot: create every module SYNCHRONOUSLY without awaiting
        // validation — `compile_shader` returns immediately and the browser
        // compiles in the background; nothing blocks here. Validation errors
        // surface through the (deferred) pipeline creations, which carry the
        // shader diagnostics. This is what makes `build()` compile-free: the
        // pipelines that consume these modules are RESERVED below and only
        // compiled by `ensure_config_pipelines` (first `commit_load`, or the
        // app's explicit call).
        emit_phase(RendererLoadingPhase::CompilingShaders);
        shaders.ensure_keys_sync_skip_validate(&gpu, all_shader_keys)?;

        // ── 2. Tail descriptors (cache-hit shader resolutions for
        //       Shadows caster; Shadows internally issues 3 EVSM
        //       `compile_shader` calls that return modules immediately
        //       + surface their validate futures via
        //       `ShadowsDescriptors::evsm`).
        //
        // Picker is no longer built here (Block B.4) — it's compiled
        // on the first `pick()` query via
        // `AwsmRenderer::ensure_picker_compiled`.
        //
        // Lines (Block B.3) are no longer built here — the 4 pipeline
        // variants compile on first line primitive insertion via
        // `AwsmRenderer::ensure_line_pipelines_compiled`, driven by
        // `wait_for_pipelines_ready`. The line BGL is still registered
        // eagerly below (`LineRenderer::new_deferred`) so `add_line_*`
        // can construct per-line bind groups before any pipeline
        // exists.
        // Shadows::build_descriptors needs the geometry bind groups,
        // which now live inside render_passes_plan.bindings. We don't
        // have render_passes_plan.bindings as a public field — drill
        // through describe_pipelines first to get bind groups via the
        // typed RenderPasses handle... actually no, we need them
        // BEFORE describe_pipelines to construct shadows here.
        //
        // The bindings struct stores GeometryBindGroups; we need that
        // for Shadows::build_descriptors. Expose a borrow via a
        // helper on the shader plan.
        let mut shadows_descs = shadows::Shadows::build_descriptors(
            &gpu,
            &mut bind_group_layouts,
            &mut pipeline_layouts,
            &mut shaders,
            render_passes_plan.geometry_bind_groups(),
            &formats_for_textures,
            shadows_config.unwrap_or_default(),
            // 003 stage 7: shadows follow the renderer-wide depth convention
            // (writer projections + sampler + pipeline compare/bias + clear +
            // receiver WGSL all flip together off this one value).
            features.depth(),
        )
        .await?;

        // ── 3. EVSM validation is NOT awaited (deferred-boot): the modules
        //       were created synchronously inside `build_descriptors` and the
        //       browser validates in the background. Any error surfaces at
        //       the (already-deferred, Block B.1) EVSM pipeline creation with
        //       the shader diagnostic attached — the same trade-off the
        //       pooled `ensure_keys_sync_skip_validate` path accepts.

        // Register the 3 EVSM modules into the shader cache via
        // `insert_uncached`; the resulting `ShaderKey`s let us build
        // the 3 EVSM compute pipeline cache keys for the
        // cross-renderer compute pool.
        let evsm_shader_keys: [shaders::ShaderKey; 3] = [
            shaders.insert_uncached(shadows_descs.evsm.modules[0].clone()),
            shaders.insert_uncached(shadows_descs.evsm.modules[1].clone()),
            shaders.insert_uncached(shadows_descs.evsm.modules[2].clone()),
        ];
        let evsm_pipeline_cache_keys = shadows_descs.evsm.pipeline_cache_keys(evsm_shader_keys);
        submark("shadow descriptors (EVSM modules created, validation deferred)");

        // ── 4. Now that all shaders are warm, drive RenderPasses
        //       phase 2 (build pipeline cache keys per pass) and the
        //       Effects + Display descriptors. All sync apart from
        //       cache-hit `get_key`s.
        let mut render_pass_init = RenderPassInitContext {
            gpu: &gpu,
            bind_group_layouts: &mut bind_group_layouts,
            pipeline_layouts: &mut pipeline_layouts,
            pipelines: &mut pipelines,
            shaders: &mut shaders,
            render_texture_formats: &mut render_texture_formats,
            textures: &mut textures,
            features: &features,
            anti_aliasing: &anti_aliasing,
            post_processing: &post_processing,
            prep_config: &prep_config,
            max_edge_budget: resolved_max_edge_budget,
        };
        let render_passes_descs =
            RenderPasses::describe_pipelines(render_passes_plan, &mut render_pass_init, &features)
                .await?;
        // `render_pass_init`'s `&mut`-borrows of bind_group_layouts /
        // pipeline_layouts / pipelines / shaders / etc. expire at
        // the next statement boundary; the subsequent code below
        // re-borrows them through the same names.
        let _ = render_pass_init;

        let caster_pipeline_cache_keys =
            std::mem::take(&mut shadows_descs.caster_pipeline_cache_keys);

        let effects_descs = render_passes_descs
            .effects_pipelines()
            .build_descriptors(
                &anti_aliasing,
                &post_processing,
                &gpu,
                &mut shaders,
                features.reverse_z,
            )
            .await?;
        let display_descs = render_passes_descs
            .display_pipelines()
            .build_descriptors(&post_processing, false, &gpu, &mut shaders)
            .await?;

        // ── 5. Assemble the cross-renderer compute + render cache
        //       key pools and record each subsystem's slice range.
        let mut compute_pool: Vec<pipelines::compute_pipeline::ComputePipelineCacheKey> =
            render_passes_descs.compute_pipeline_cache_keys.clone();
        let render_passes_compute_len = compute_pool.len();
        // Picker compute pipelines are deferred (Block B.4) — no
        // entries appended here.
        // EVSM compute pipelines are deferred (Block B.1) — held on
        // `shadows.pending_evsm_cache_keys` and resolved by
        // `Shadows::ensure_pipelines_compiled` on the first
        // shadow-casting light. No entries appended.
        let effects_compute_range = {
            let s = compute_pool.len();
            compute_pool.extend(effects_descs.pipeline_cache_keys.iter().cloned());
            s..compute_pool.len()
        };

        let mut render_pool: Vec<pipelines::render_pipeline::RenderPipelineCacheKey> =
            render_passes_descs.render_pipeline_cache_keys.clone();
        let render_passes_render_len = render_pool.len();
        // Line pipelines are deferred (Block B.3) — no entries
        // appended here. The 4 variants compile on first line primitive
        // insertion via `AwsmRenderer::ensure_line_pipelines_compiled`.
        // Shadow caster render pipelines are deferred (Block B.2) —
        // held on `shadows.pending_caster_cache_keys` and resolved by
        // `Shadows::ensure_pipelines_compiled` on the first
        // shadow-casting light. No entries appended.
        let display_render_range = {
            let s = render_pool.len();
            render_pool.extend(display_descs.pipeline_cache_keys.iter().cloned());
            s..render_pool.len()
        };

        // ── 6. RESERVE every compute + render pipeline key across the
        //       entire renderer (~36 compute + ~27 render on a fully-
        //       featured build) WITHOUT compiling — the deferred boot
        //       pool. `AwsmRenderer::ensure_config_pipelines` (called by
        //       the first `commit_load`, or explicitly by an app that
        //       wants to overlap the warmup with its asset fetches)
        //       drains the reserved slots in one batched, concurrent
        //       compile. An empty project therefore compiles NOTHING.
        submark("pipeline descriptors staged");
        emit_phase(RendererLoadingPhase::BuildingPipelines);
        let compute_keys = pipelines.compute.reserve_keys(compute_pool);
        let render_keys = pipelines.render.reserve_keys(render_pool);

        // ── 7. Sync fold-up — slice resolved keys back to each
        //       subsystem.
        let render_passes_compute_keys = compute_keys[..render_passes_compute_len].to_vec();
        let render_passes_render_keys = render_keys[..render_passes_render_len].to_vec();
        let mut render_passes = RenderPasses::from_resolved(
            render_passes_descs,
            render_passes_compute_keys,
            render_passes_render_keys,
        )?;

        // Picker stays `None` at build (Block B.4) — compiled lazily on
        // first `pick()` via `AwsmRenderer::ensure_picker_compiled`.
        let picker: Option<Picker> = None;
        // Block B.3: cold-boot LineRenderer registers the line BGL but
        // leaves the 4 pipeline variants unbuilt. The first
        // `add_line_*` call sets `pipelines_compile_requested = true`;
        // `wait_for_pipelines_ready` then drives `ensure_pipelines_compiled`.
        let lines = LineRenderer::new_deferred(&gpu, &mut bind_group_layouts)?;
        // Shadows are constructed in the deferred path (Block B.1 + B.2):
        // empty `caster_resolved` / `evsm_resolved` slices stash the
        // pending cache keys on `Shadows`; pipeline compile is
        // triggered by `Shadows::ensure_pipelines_compiled` on the
        // first shadow-casting light. Non-pipeline GPU resources
        // (atlases, bind groups, buffers) still materialise here.
        let mut shadows = shadows::Shadows::from_resolved(
            &gpu,
            &bind_group_layouts,
            shadows_descs,
            Vec::new(),
            Vec::new(),
            caster_pipeline_cache_keys,
            evsm_pipeline_cache_keys,
        )?;
        shadows.preallocate(preallocation.shadow_maps);
        render_passes.effects.pipelines.install_resolved(
            &anti_aliasing,
            &post_processing,
            compute_keys[effects_compute_range].to_vec(),
        );
        render_passes
            .display
            .pipelines
            .install_resolved(render_keys[display_render_range].to_vec());

        #[cfg(feature = "animation")]
        let animations = animation::Animations::default();

        let extras_pool_built = crate::dynamic_materials::extras_pool::ExtrasPool::new(
            &gpu,
            crate::dynamic_materials::extras_pool::DEFAULT_CAPACITY_WORDS,
        )?;

        // NOTE: the layout-level edge-resolve pipeline set (Priority 3
        // dispatch wiring) is no longer compiled here — it moved into
        // `ensure_config_pipelines` (the deferred boot pool's drain), keyed
        // off the same MSAA + device gate. The commit path also rebuilds it
        // for config changes via `ensure_scene_pipelines` →
        // `launch_edge_resolve_compile` (cache-keyed, so overlaps are hits).

        // Opt-in like every measurement: the query set is only created when
        // the GPU timing tier is on. Here if it already is (so that a caller
        // can tell from `gpu_timestamps` whether the device has timestamp
        // queries); otherwise by the first frame that has it on (`render`).
        // Constructed before `gpu` is moved into the struct below.
        let gpu_timestamps = if logging.gpu.enabled() {
            crate::profiling::GpuTimestamps::new(&gpu)
        } else {
            None
        };
        // Whether the measurements with no `logging` at hand may run; also
        // refreshed at the start of every frame.
        crate::profiling::set_cpu_timing(&logging);

        // Collect the blit pipelines started at the top (see there). By now
        // they have usually resolved; if not, this is the one place `build()`
        // waits for them.
        let render_textures = RenderTextures::new(
            &gpu,
            formats_for_textures,
            &features,
            prep_config.shadow_visibility_layers(),
        )
        .await?;
        submark("render textures (blit pipelines collected)");

        let mut _self = AwsmRenderer {
            gpu,
            gpu_timestamps,
            gpu_timestamps_tried: logging.gpu.enabled(),
            meshes,
            camera,
            frame_globals,
            transforms,
            instances,
            scene_spatial: SceneSpatial::new(scene_spatial_config.unwrap_or_default()),
            recommended_shadow_quality_tier,
            light_buckets: LightMeshBuckets::default(),
            material_classify_buffers,
            material_bucket_lut,
            light_culling_buffers,
            light_culling_debug_heatmap: 0,
            debug_view_mode: 0,
            debug_wireframe: 0,
            material_edge_buffers,
            material_edge_layout_uniform,
            decals,
            occlusion_buffers,
            decal_classify_buffers,
            compaction_buffers,
            coverage: coverage::MeshCoverage::default(),
            #[cfg(feature = "lod")]
            lod: crate::lod::LodRegistry::default(),
            #[cfg(feature = "lod")]
            lod_error_threshold_px: AwsmRenderer::LOD_ERROR_THRESHOLD_PX,
            #[cfg(feature = "lod")]
            lod_error_conservatism: AwsmRenderer::LOD_ERROR_CONSERVATISM,
            coverage_buffers,
            coverage_readback_state: std::sync::Arc::new(std::sync::Mutex::new(
                CoverageReadbackState::default(),
            )),
            cluster_cut_readback: std::sync::Arc::new(std::sync::Mutex::new(
                ClusterCutReadback::default(),
            )),
            edge_overflow_readback_state: std::sync::Arc::new(std::sync::Mutex::new(
                EdgeOverflowReadbackState::default(),
            )),
            froxel_overflow_readback_state: std::sync::Arc::new(std::sync::Mutex::new(
                FroxelOverflowReadbackState::default(),
            )),
            frame_index: 0,
            shaders,
            bind_group_layouts,
            bind_groups,
            materials,
            dynamic_materials: crate::dynamic_materials::DynamicMaterials::new(),
            masked_dynamic_dirty: false,
            masked_lazy: Default::default(),
            last_pool_tier: None,
            last_msaa_edge_pixels: None,
            extras_pool: extras_pool_built,
            pipeline_layouts,
            pipelines,
            lights,
            textures,
            environment,
            render_passes,
            _clear_color: clear_color.clone(),
            _clear_color_perceptual_to_linear: clear_color.perceptual_to_linear(),
            logging,
            render_textures,
            anti_aliasing,
            render_scale: 1.0,
            taa: crate::taa::TaaRuntime::default(),
            taa_velocity_path_override: None,
            taa_fallback_storage_limit_override: None,
            taa_overlay_debug_check: false,
            motion_check: None,
            prep_config,
            post_processing,
            picker,
            lines,
            opaque_mipgen,
            shadows,
            features,
            optimization_policy,
            // First frame's previous-state input. All flags `false` is
            // the safe baseline: render.rs's policy computation pass
            // will derive `gpu_occlusion=false` for Auto until the
            // cooldown elapses (so the first frames after init route
            // through the CPU path) and Force / Off behave per spec
            // from frame 0.
            frame_optimizations: crate::optimization_policy::FrameOptimizations::default(),
            // Set to the cooldown threshold so Auto can flip on at the
            // very first qualifying frame instead of waiting through a
            // cooldown of empty frames after startup. Without this,
            // every fresh renderer would burn `gpu_culling_cooldown_frames`
            // before Auto could engage — a poor UX for editor builds
            // that load a large scene immediately.
            frames_in_current_mode: u32::MAX / 2,
            default_cheap_material_pixel_threshold: 64,
            renderable_pool: crate::renderable::RenderablePool::default(),
            hud_resolve: crate::render::HudResolveState::default(),
            pipeline_scheduler: crate::pipeline_scheduler::PipelineScheduler::new(),
            eager_pass_ids: Vec::new(),
            skybox_is_placeholder: true,
            ibl_is_placeholder: true,
            brdf_lut_is_placeholder: true,
            pending_brdf_lut: None,
            last_ensured_bucket_layout: None,
            // Flipped to true at end of build(). Used by config-change
            // APIs to enforce the race policy from the architecture doc.
            build_complete: false,
            #[cfg(feature = "animation")]
            animations,
            cameras: crate::camera::Cameras::new(),
            render_frame_scratch: crate::render::RenderFrameScratch::default(),
            // The render gate starts closed: a freshly built renderer shows the
            // loading screen until its first `commit_load` lands.
            scene_committed: false,
            load_phase: crate::loading::LoadPhase::Idle,
            loading_textures_total: 0,
            loading_textures_uploaded: 0,
            loading_geometry_total: 0,
            loading_geometry_uploaded: 0,
            config_spec,
        };

        // TAA from the start: the previous-frame buffers turn on (no-op
        // without TAA).
        _self.sync_motion_history();
        // ...the fallback's velocity overlay (no-op unless TAA runs on the
        // prep-pass fallback)...
        _self.sync_taa_overlay_pass().await?;
        // ...and its RCAS pass when the boot config sharpens (a preset other
        // than native). No-op without TAA or at sharpen 0.
        _self.sync_taa_rcas().await?;
        _self.sync_taa_dof_pre().await?;

        // Apply the configured registration ceiling (§2). Validated +
        // clamped in `with_bucket_config`, so this only sets the field; it
        // sizes nothing per-frame (widths follow the live count, §0).
        if let Some(bucket_config) = bucket_config {
            _self
                .dynamic_materials
                .set_max_bucket_entries(bucket_config.max_bucket_entries);
        }
        _self
            .dynamic_materials
            .set_pbr_specialization(pbr_specialization);

        // Initial AA + PP state — the effects + display pipelines we
        // installed in the cross-tail pool above already match the
        // configured `anti_aliasing` + `post_processing`, so the
        // pipeline-rebuild path inside set_anti_aliasing /
        // set_post_processing would just no-op through cache hits.
        // We still need the state-side bookkeeping (bind-group recreate
        // marks). `BindGroups::new` already marks every variant for
        // create on first frame, so the AA / PP marks are redundant —
        // but adding them explicitly mirrors the dynamic-setter
        // contract and keeps the surface honest if `BindGroups::new`
        // ever stops marking everything.
        _self
            .bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::AntiAliasingChange);
        _self
            .bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::TextureViewRecreate);

        // Block D.1 PART 3: register the eager set with the scheduler.
        // The eager set (the pipelines compiled inline above by the
        // per-pass `from_resolved` calls) is now tracked through the
        // scheduler's PassDef SlotMap. They're already-compiled, so we
        // immediately transition Pending → Ready. Frontends watching
        // drain_pipeline_status_events observe each PassKind register;
        // config-flip semantics (Block D.3) can walk the Pass entries
        // similarly to materials.
        //
        // The literal "compile drives THROUGH the scheduler" shape
        // (submit → scheduler kicks off compile → wait_for_pipelines_ready)
        // would additionally require each render-pass's `from_resolved`
        // to factor into `new_deferred` + `ensure_pipelines_compiled`
        // for the eager set's individual passes — that's a multi-day
        // refactor and is parked for a follow-up. The bookkeeping here
        // is the architectural promise's observability piece: scheduler
        // knows the full eager set; frontends + config-flip + status
        // queries all see it.
        {
            use crate::pipeline_scheduler::{
                PassDef, PipelineConfigSnapshot, PipelineGroupDef, PipelineGroupId,
            };
            let snapshot = PipelineConfigSnapshot {
                msaa: _self.anti_aliasing.clone(),
                mipmap: if _self.anti_aliasing.mipmap {
                    crate::render_passes::material_opaque::shader::template::MipmapMode::Gradient
                } else {
                    crate::render_passes::material_opaque::shader::template::MipmapMode::None
                },
                gpu_culling: _self.features.gpu_culling,
                coverage_lod: _self.features.coverage_lod,
                debug_bitmask: 0,
                default_cull_mode: awsm_renderer_core::pipeline::primitive::CullMode::Back,
            };
            let active_msaa_samples: u8 = if _self.anti_aliasing.has_msaa_checked()? {
                4
            } else {
                1
            };
            let mut eager_passes: Vec<PipelineGroupDef> = vec![
                PipelineGroupDef::Pass(PassDef::ClassifyMsaa {
                    samples: active_msaa_samples,
                    snapshot: snapshot.clone(),
                }),
                PipelineGroupDef::Pass(PassDef::GeometryMsaa {
                    samples: active_msaa_samples,
                    snapshot: snapshot.clone(),
                }),
                PipelineGroupDef::Pass(PassDef::Display),
                PipelineGroupDef::Pass(PassDef::ScenePassClear),
            ];
            if _self.features.gpu_culling {
                eager_passes.push(PipelineGroupDef::Pass(PassDef::HzbSeed {
                    samples: active_msaa_samples,
                }));
            }
            if edge_resolve_enabled {
                eager_passes.push(PipelineGroupDef::Pass(PassDef::EdgeResolveBlend {
                    snapshot: snapshot.clone(),
                }));
            }
            let pass_ids = _self
                .pipeline_scheduler
                .submit_pipeline_group_batch(eager_passes);
            // Deferred-boot: the pass pipelines are RESERVED, not compiled, so
            // the groups stay Pending here. `ensure_config_pipelines` marks
            // them Ready once the reserved pool actually drains.
            _self.eager_pass_ids = pass_ids
                .iter()
                .copied()
                .filter(|id| matches!(id, PipelineGroupId::Pass(_)))
                .collect();
            tracing::info!(
                target: "awsm_renderer::pipeline_readiness",
                "eager-set registered with scheduler: {} groups Pending until ensure_config_pipelines",
                pass_ids.len()
            );
        }

        // Race-policy: config-change APIs become available now that
        // the eager batch is done.
        _self.build_complete = true;

        emit_phase(RendererLoadingPhase::Ready);

        Ok(_self)
    }
}

// =============================================================================
// Pipeline-readiness scheduler — public API on AwsmRenderer
// =============================================================================
//
// Wraps the scheduler with renderer-side ergonomics (a single import
// surface, race-policy enforcement on the config-change APIs, a test
// helper for awaiting Pending → Ready).
//
// Per the architecture in `https://github.com/dakom/awsm-renderer/pull/99`:
//
// - `submit_pipeline_group_batch` is the public submission API.
// - `pipeline_group_status` is the pull-side status query.
// - `drain_pipeline_status_events` is the push-side event drain.
// - `drop_material_group` cleans up orphans from the editor's
//   recompile flow.
// - `poll_pipeline_scheduler` drives the FuturesUnordered from the
//   render loop's pre-frame phase.
// - `wait_for_pipelines_ready` is the test-only helper.

/// Cluster-LOD (virtual geometry) GPU upload + paging wrappers. Compiled only
/// with the `lod` feature; the scene-loader's calls to these are gated the same
/// way, so a no-LOD build omits them entirely.
#[cfg(feature = "lod")]
impl AwsmRenderer {
    /// Upload a cluster mesh's pages into the cluster-LOD cut pass (Phase B,
    /// B.2). No-op unless `virtual_geometry` built the pass. Called once at mesh
    /// load by the scene loader; (re)allocates the GPU buffers + rebuilds the cut
    /// bind group. Disjoint sub-borrows of `self` (pass vs gpu vs layouts).
    pub fn upload_cluster_pages(
        &mut self,
        render_mesh: crate::meshes::MeshKey,
        pages: &[crate::cluster_lod::ClusterPage],
        indices: &[u32],
        resident_tris: u32,
    ) -> crate::error::Result<()> {
        if let Some(pass) = self.render_passes.cluster_lod.as_mut() {
            pass.upload_pages(
                render_mesh,
                &self.gpu,
                &self.bind_group_layouts,
                pages,
                indices,
                resident_tris,
            )?;
        }
        Ok(())
    }

    /// Total resident triangles across every loaded cluster mesh. The scene loader
    /// reads this before selecting a new cluster mesh's resident set, so it can cap
    /// itself against the global residency budget (bounded total VRAM, any mesh
    /// count). `0` when the cluster pass isn't built.
    pub fn cluster_resident_tris_total(&self) -> usize {
        self.render_passes
            .cluster_lod
            .as_ref()
            .map_or(0, |pass| pass.resident_tris_total())
    }

    /// Upload the Gap-B dynamic-paging residency table (`cluster_id → page-pool
    /// slot`, `-1` = absent). Call after [`Self::upload_cluster_pages`]. No-op
    /// unless `virtual_geometry` built the pass; only the `cluster_paging` loader
    /// path calls it (so the non-paging path allocates no resident buffer).
    pub fn upload_cluster_resident(
        &mut self,
        render_mesh: crate::meshes::MeshKey,
        resident: &[i32],
    ) -> crate::error::Result<()> {
        if let Some(pass) = self.render_passes.cluster_lod.as_mut() {
            pass.upload_resident(render_mesh, &self.gpu, &self.bind_group_layouts, resident)?;
        }
        Ok(())
    }

    /// Arm the Gap-B dynamic-paging manager with the full DAG + CPU geometry + the
    /// initial residency seed (see
    /// [`crate::render_passes::cluster_lod::ClusterPagingInit`]). The pages carry the
    /// bake's real `[lod_error, parent_error)` (NOT the resident frontier's clamped
    /// values). Call after [`Self::upload_cluster_pages`]; only the `cluster_paging`
    /// loader path calls it, so the shipped path stays byte-identical. No-op unless
    /// the pass exists.
    pub fn init_cluster_paging(
        &mut self,
        render_mesh: crate::meshes::MeshKey,
        init: crate::render_passes::cluster_lod::ClusterPagingInit,
    ) {
        if let Some(pass) = self.render_passes.cluster_lod.as_mut() {
            pass.init_paging(render_mesh, init);
        }
    }
}

impl AwsmRenderer {
    /// Submit a batch of pipeline groups for compile. Returns ids
    /// immediately in `Pending` state; transitions to `Ready` /
    /// `Failed` surface via [`Self::drain_pipeline_status_events`] or
    /// [`Self::pipeline_group_status`].
    ///
    /// Per the architecture doc, this is the unified API over both
    /// materials and passes. Stage 1 follow-up will wire each
    /// `PipelineGroupDef` variant to its real compile path; today the
    /// scheduler queues stub futures that resolve immediately with
    /// `Ok(())`.
    pub fn submit_pipeline_group_batch(
        &mut self,
        defs: Vec<crate::pipeline_scheduler::PipelineGroupDef>,
    ) -> Vec<crate::pipeline_scheduler::PipelineGroupId> {
        self.pipeline_scheduler.submit_pipeline_group_batch(defs)
    }

    /// Per-group status query — O(1) lookup. Returns `None` if the id
    /// doesn't exist in the scheduler (dropped or never submitted).
    pub fn pipeline_group_status(
        &self,
        id: crate::pipeline_scheduler::PipelineGroupId,
    ) -> Option<&crate::pipeline_scheduler::PipelineGroupStatus> {
        self.pipeline_scheduler.pipeline_group_status(id)
    }

    /// Drain status events accumulated since the last call. Frontends
    /// use this to drive "compiling N of M" UI without per-frame
    /// polling.
    pub fn drain_pipeline_status_events(&mut self) -> Vec<crate::pipeline_scheduler::StatusEvent> {
        self.pipeline_scheduler.drain_status_events()
    }

    /// Aggregate compile-progress snapshot for a loading bar / "compiling
    /// N materials…" UI (Decision 14, pull half). Counts pending / ready
    /// / failed materials plus the total in-flight sub-pipeline compiles.
    /// Cheap; safe to call every frame. See
    /// [`crate::pipeline_scheduler::CompileProgress`].
    pub fn compile_progress(&self) -> crate::pipeline_scheduler::CompileProgress {
        self.pipeline_scheduler.compile_progress()
    }

    /// Compile status of a registered dynamic material's pipeline group, by
    /// shader id. `None` while the compile is still pending (or the material has
    /// no scheduler group yet); `Some(Ok(()))` once its pipelines are `Ready`;
    /// `Some(Err(msg))` with the real WGSL/driver compile error once `Failed`.
    ///
    /// The launch path skips synchronous shader validation
    /// (`ensure_keys_sync_skip_validate`); the actual compile resolves
    /// asynchronously via `poll_pipeline_scheduler` and lands the error here. The
    /// editor polls this after register so it can surface a true compile failure
    /// (undefined symbol, type error, …) instead of only the trailing-`;`
    /// heuristic.
    pub fn dynamic_material_compile_status(
        &self,
        shader_id: awsm_renderer_materials::MaterialShaderId,
    ) -> Option<std::result::Result<(), String>> {
        let mid = self
            .pipeline_scheduler
            .find_material_by_shader_id(shader_id)?;
        match self
            .pipeline_scheduler
            .pipeline_group_status(crate::pipeline_scheduler::PipelineGroupId::Material(mid))?
        {
            crate::pipeline_scheduler::PipelineGroupStatus::Pending => None,
            crate::pipeline_scheduler::PipelineGroupStatus::Ready => Some(Ok(())),
            crate::pipeline_scheduler::PipelineGroupStatus::Failed { error } => {
                Some(Err(error.to_string()))
            }
        }
    }

    /// Synchronously validate a registered dynamic (custom-WGSL) material's
    /// ASSEMBLED opaque kernel with `naga`, returning the compile error
    /// message(s) (empty = valid). naga is the same WGSL front-end Chrome's Tint
    /// mirrors for the common breakage (undefined symbol / type mismatch / the
    /// padding-constructor class), so this catches a broken custom material
    /// up-front — the editor calls it at register time and surfaces the result in
    /// material diagnostics. It exists because the GPU compiles the *shared*
    /// `Material Opaque` kernel asynchronously and never attributes a failure back
    /// to one material, so diagnostics otherwise reported a silent `ok` (D2b).
    ///
    /// Validation-only: it does NOT gate rendering (a false positive vs. Tint
    /// would mis-report a diagnostic, never break a frame). No-op (always empty)
    /// unless the `dynamic-material-validation` feature is on — the player never
    /// authors materials, so it pays nothing for `naga`.
    pub fn validate_dynamic_material_wgsl(
        &self,
        shader_id: awsm_renderer_materials::MaterialShaderId,
    ) -> Vec<String> {
        #[cfg(not(feature = "dynamic-material-validation"))]
        {
            let _ = shader_id;
            Vec::new()
        }
        #[cfg(feature = "dynamic-material-validation")]
        {
            use crate::dynamic_materials::{first_party_bucket_entries, BucketEntry, ShadingBase};
            use awsm_renderer_materials::MaterialAlphaMode;

            let Some(info) = self.dynamic_materials.shader_info_for(shader_id) else {
                return Vec::new();
            };
            // §12: a BLEND custom material's MAIN WGSL is wrapped in the
            // TRANSPARENT contract (`TransparentShadingOutput`); Opaque/Mask route
            // to the opaque contract (`OpaqueShadingOutput`). Validating against
            // the wrong template falsely reported "no definition in scope for
            // identifier: TransparentShadingOutput". Pick the template that matches
            // the material's actual render pass (mirrors `launch.rs` build_opaque).
            let is_blend = matches!(
                self.dynamic_materials.get(shader_id).map(|r| r.alpha_mode),
                Some(MaterialAlphaMode::Blend)
            );
            // Representative config: validation only depends on the dynamic
            // struct/loader/fragment + declared includes, not the exact pool/AA
            // sizes (those change array lengths, never the WGSL's validity).
            let src = if is_blend {
                use crate::render_passes::light_culling::buffers::DEFAULT_SLICE_COUNT;
                use crate::render_passes::material_transparent::shader::cache_key::ShaderCacheKeyMaterialTransparent;
                use crate::render_passes::material_transparent::shader::template::ShaderTemplateMaterialTransparent;
                use crate::render_passes::shared::material::cache_key::ShaderMaterialVertexAttributes;
                let key = ShaderCacheKeyMaterialTransparent {
                    instancing_transforms: false,
                    attributes: ShaderMaterialVertexAttributes {
                        normals: true,
                        tangents: true,
                        color_sets: None,
                        uv_sets: Some(1),
                    },
                    texture_pool_arrays_len: 1,
                    texture_pool_samplers_len: 1,
                    msaa_sample_count: None,
                    reactive: false,
                    hud_post: false,
                    mipmaps: false,
                    // Depth convention (003) — match the live feature set.
                    reverse_z: self.features.reverse_z,
                    base: ShadingBase::Custom,
                    forward_opaque: false,
                    pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
                    dispatch_hash: 0,
                    dynamic_shader_id: Some(shader_id),
                    dynamic_shader: Some(info),
                    // Fragment-hook validation only; the custom-vertex path has
                    // its own validator (`validate_dynamic_vertex_transparent_wgsl`).
                    dynamic_vertex_shader: None,
                    froxel_slice_count: DEFAULT_SLICE_COUNT,
                };
                let template = match ShaderTemplateMaterialTransparent::try_from(&key) {
                    Ok(t) => t,
                    Err(e) => return vec![format!("shader template build failed: {e:?}")],
                };
                match template.into_source() {
                    Ok(s) => s,
                    Err(e) => return vec![format!("shader render failed: {e:?}")],
                }
            } else {
                use crate::render_passes::material_opaque::shader::cache_key::ShaderCacheKeyMaterialOpaque;
                use crate::render_passes::material_opaque::shader::template::ShaderTemplateMaterialOpaque;
                let mut bucket_entries = first_party_bucket_entries();
                bucket_entries.push(BucketEntry {
                    shader_id,
                    base: ShadingBase::Custom,
                    pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
                    name: "custom".to_string(),
                });
                let key = ShaderCacheKeyMaterialOpaque {
                    texture_pool_arrays_len: 1,
                    texture_pool_samplers_len: 1,
                    // Exercise the descriptor-store path in dynamic-material
                    // WGSL validation (custom materials write the default 0
                    // descriptor when SSR is on).
                    write_ssr_descriptor: true,
                    // Depth convention (003) — match the live feature set.
                    reverse_z: self.features.reverse_z,
                    msaa_sample_count: None,
                    mipmaps: false,
                    max_shadow_casters: 4,
                    sscs_enabled: self.prep_config.sscs_enabled,
                    sscs_step_count: self.prep_config.sscs_step_count,
                    shader_id,
                    base: ShadingBase::Custom,
                    owns_skybox: false,
                    pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
                    dispatch_hash: 0,
                    dynamic_shader: Some(info),
                    bucket_entries,
                };
                let template = match ShaderTemplateMaterialOpaque::try_from(&key) {
                    Ok(t) => t,
                    Err(e) => return vec![format!("shader template build failed: {e:?}")],
                };
                match template.into_source() {
                    Ok(s) => s,
                    Err(e) => return vec![format!("shader render failed: {e:?}")],
                }
            };
            match naga::front::wgsl::parse_str(&src) {
                Err(e) => vec![e.emit_to_string(&src)],
                Ok(module) => {
                    let mut validator = naga::valid::Validator::new(
                        naga::valid::ValidationFlags::all(),
                        naga::valid::Capabilities::all(),
                    );
                    match validator.validate(&module) {
                        Ok(_) => Vec::new(),
                        Err(e) => vec![e.emit_to_string(&src)],
                    }
                }
            }
        }
    }

    /// Synchronously validate a registered custom-**vertex** material's
    /// ASSEMBLED geometry custom-vertex module with `naga`, returning the
    /// compile error message(s) (empty = valid). The vertex-stage sibling of
    /// [`Self::validate_dynamic_material_wgsl`]: it assembles the masked
    /// geometry bind groups + the geometry vertex shader compiled with the
    /// `custom_displace_vertex` hook + the plain geometry fragment, then runs
    /// naga so the editor catches a broken `wgsl_vertex` body up-front.
    ///
    /// Validation-only (never gates rendering). No-op (always empty) unless the
    /// `dynamic-material-validation` feature is on — the player pays nothing for
    /// `naga`. Empty when the material isn't registered or declared no
    /// `wgsl_vertex` (→ shared fast vertex pipeline; nothing to validate).
    pub fn validate_dynamic_vertex_wgsl(
        &self,
        shader_id: awsm_renderer_materials::MaterialShaderId,
    ) -> Vec<String> {
        #[cfg(not(feature = "dynamic-material-validation"))]
        {
            let _ = shader_id;
            Vec::new()
        }
        #[cfg(feature = "dynamic-material-validation")]
        {
            self.dynamic_materials
                .validate_dynamic_vertex_wgsl(shader_id)
        }
    }

    /// Drop a material group. No-op if the id isn't in the scheduler.
    pub fn drop_material_group(&mut self, id: crate::pipeline_scheduler::MaterialId) {
        self.pipeline_scheduler.drop_material_group(id);
    }

    /// Poll the scheduler's `FuturesUnordered` for resolved compiles.
    /// Called from the render loop's pre-frame phase.
    ///
    /// Drives BOTH inflight queues:
    /// - Legacy `inflight` (whole-batch CompileResolutions, currently
    ///   driven by explicit `mark_ready` / `mark_failed`).
    /// - Block D.1 PART 2 `inflight_compile` (per-sub-pipeline
    ///   compile promises). Each resolution installs the resolved
    ///   `GpuComputePipeline` into the per-pass cache + decrements
    ///   the material's sub-compile counter (transition to Ready
    ///   when counter hits 0).
    ///
    /// Returns the number of transitions applied this poll.
    pub fn poll_pipeline_scheduler(&mut self) -> usize {
        // Legacy inflight (whole-batch).
        let mut applied = self.pipeline_scheduler.poll_resolved();
        // D.1 PART 2 inflight_compile (per-sub-pipeline).
        while self.apply_compile_resolution() {
            applied += 1;
        }
        applied
    }

    /// Block C.2 full: grow (or shrink) the
    /// [`MaterialEdgeBuffers::max_edge_budget`](crate::render_passes::material_opaque::edge_buffers::MaterialEdgeBuffers)
    /// at runtime.
    ///
    /// Use case: a frontend running on a pathological-edge-density
    /// scene observes `edge_overflow_count > 0` (via the one-shot
    /// `tracing::warn!` from
    /// [`note_edge_overflow_observed`](crate::render_passes::material_opaque::edge_buffers::note_edge_overflow_observed)
    /// OR via direct CPU readback of `edge_buffers.args_buffer`'s
    /// counter). Calling `set_max_edge_budget(current * 2)` recreates
    /// `material_edge_buffers` with the new size, rebuilds the
    /// edge-layout uniform, and marks classify + edge-resolve +
    /// final-blend bind groups for recreation.
    ///
    /// This is the architectural answer to the doc's "atomic-add
    /// hash-bucket overflow accumulator" (Stage 3.8 / Block C.2
    /// full) — instead of routing overflow samples into a separate
    /// shading pipeline (which would need a new compute pipeline +
    /// bind group + indirect dispatch + per-shader-id specialization
    /// to avoid Stage 3's SPIR-V bloat), the budget itself grows
    /// dynamically to absorb the pathological case. Steady-state
    /// scenes pay nothing; overflow scenes recover via consumer-
    /// driven budget growth.
    ///
    /// Returns `Ok(true)` when buffers were recreated; `Ok(false)`
    /// when `new_budget` matches the current value; `Err` if MSAA
    /// is off (no edge buffers to size — flip MSAA on first).
    pub fn set_max_edge_budget(&mut self, new_budget: u32) -> crate::error::Result<bool> {
        if !self.build_complete {
            return Err(crate::error::AwsmError::NotReady);
        }
        let new_budget = new_budget.max(1);
        let Some(edge_buffers) = self.material_edge_buffers.as_mut() else {
            return Err(crate::error::AwsmError::PipelineVariantNotCompiled(
                "edge buffers absent (MSAA off or device unsupported); flip MSAA on first",
            ));
        };
        let resized = edge_buffers.set_max_edge_budget(&self.gpu, new_budget)?;
        if !resized {
            return Ok(false);
        }
        let bucket_count = edge_buffers.bucket_count;
        // Rebuild the edge-layout uniform with the new max_edge_budget.
        if let Ok((uniform, _bytes)) =
            crate::render_passes::material_opaque::edge_buffers::build_edge_layout_uniform(
                &self.gpu,
                bucket_count,
                new_budget,
            )
        {
            if let Some(old) = self.material_edge_layout_uniform.replace(uniform) {
                self.gpu.retire_buffer(old);
            }
        }
        // Stage 5b-shadow: resize the prep pass's compact edge-shadow texture to
        // match the new budget (else cs_prep_edge writes / cs_edge reads beyond
        // the texture's row count for the overflow edges). The opaque main bind
        // group re-clones the new view next frame (TextureViewRecreate below
        // fans out to OpaqueMain).
        if let Some(prep) = self.render_passes.material_prep.as_mut() {
            prep.set_max_edge_budget(&self.gpu, new_budget)?;
        }
        // Mark dependent bind groups for recreation.
        self.bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::MaterialClassifyBuffersResize);
        // The opaque main bind group binds the compact edge-shadow texture
        // (binding 27); rebind it against the resized view.
        self.bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::TextureViewRecreate);
        // The prep-edge / opaque-shade / final-blend bind groups bind the edge
        // data/args buffers + layout uniform, all reallocated just now.
        self.bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::MaterialEdgeResize);
        tracing::info!(
            target: "awsm_renderer::edge_resolve",
            "set_max_edge_budget: edge budget grown to {} (was tracked via overflow CPU surface)",
            new_budget
        );
        Ok(true)
    }

    /// Bumps the per-froxel light-index budget used by the GPU
    /// light-culling pass. Symmetric with
    /// [`Self::set_max_edge_budget`]: when the per-frame CPU readback
    /// of `LightCullingBuffers::overflow_buffer` shows that the cull
    /// shader bumped a froxel's count past
    /// `max_per_froxel_capacity` (so subsequent lights for that
    /// froxel were dropped), the renderer doubles the budget on the
    /// next render. The budget lives as a *runtime* field on the
    /// `cull_params` uniform, so this only reallocates the per-froxel
    /// storage (via `LightCullingBuffers::set_max_per_froxel_capacity`)
    /// and re-binds it — no shader recompile is needed, and the cull +
    /// consumer shaders read the new capacity from `cull_params`.
    ///
    /// Returns `Ok(true)` when the buffers were recreated; `Ok(false)`
    /// when `new_capacity` matches the current value.
    pub fn set_max_per_froxel_capacity(&mut self, new_capacity: u32) -> crate::error::Result<bool> {
        if !self.build_complete {
            return Err(crate::error::AwsmError::NotReady);
        }
        let new_capacity = new_capacity.max(1);
        let resized = self
            .light_culling_buffers
            .set_max_per_froxel_capacity(&self.gpu, new_capacity)?;
        if !resized {
            return Ok(false);
        }
        self.bind_groups
            .mark_create(crate::bind_groups::BindGroupCreate::LightCullingFroxelsResize);
        tracing::info!(
            target: "awsm_renderer::light_culling",
            "set_max_per_froxel_capacity: per-froxel budget grown to {} after observed overflow",
            new_capacity,
        );
        Ok(true)
    }

    /// Toggle the light-culling debug heatmap (dev aid). When `on`, the
    /// shading shaders output a per-pixel applied-punctual-light-count
    /// heatmap instead of normal shading — blue (few) → red (many) — so
    /// froxel occupancy / cull behaviour can be inspected visually. The
    /// value is written into `CullParams.debug_light_heatmap` on the next
    /// `write_params`; no buffer recreation or shader recompile needed.
    pub fn set_light_culling_debug_heatmap(&mut self, on: bool) {
        self.light_culling_debug_heatmap = u32::from(on);
    }

    /// Global debug view mode: 0 = normal lit shading, 1 = unlit/flat (base
    /// color only). Written into `CullParams.debug_view_mode` on the next
    /// `write_params`; no buffer recreation or shader recompile. Affects PBR
    /// materials (the common case); already-unlit/Toon/custom materials are
    /// unchanged. The shader branch that reads it exists only under the
    /// `debug-views` cargo feature (the editor enables it); in a game build
    /// this setter still writes the uniform but nothing reads it.
    pub fn set_debug_view_mode(&mut self, mode: u32) {
        self.debug_view_mode = mode;
    }

    /// Toggle the global debug wireframe overlay (triangle edges tinted in the
    /// deferred shade). Written into `CullParams.debug_wireframe` each frame; no
    /// recompile. Read only by the `debug-views`-gated shader branch.
    pub fn set_debug_wireframe(&mut self, on: bool) {
        self.debug_wireframe = u32::from(on);
    }

    /// The commit's CONCURRENT compile drain — `commit_load`'s phase 3. Kicks
    /// the render-driven scene compile (`ensure_scene_pipelines`, inside
    /// `prewarm_pipelines`) + the transparent-mesh + line prewarm, then drains
    /// every resulting `inflight_compile` promise CONCURRENTLY via
    /// `Stream::next` (each `.await` yields to the JS event loop so Dawn's
    /// compile promises fire), installing each as it resolves and invoking
    /// `on_progress` with a fresh [`CompileProgress`] snapshot per resolution.
    ///
    /// `pub(crate)`: the ONLY caller is `commit_load` (the one compile path).
    /// It is not a free-floating "wait for pipelines" an embedder calls mid-
    /// render — there is no such surface anymore.
    ///
    /// Returns the total number of transitions applied (diagnostic only).
    pub(crate) async fn drain_commit_compiles(
        &mut self,
        mut on_progress: impl FnMut(crate::pipeline_scheduler::CompileProgress),
    ) -> crate::error::Result<usize> {
        // Phase 1: kick the render-driven material compile
        // (`ensure_scene_pipelines`, inside `prewarm_pipelines`) +
        // transparent-mesh prewarm. The promises land in
        // `inflight_compile`; Phase 2 below drains them async.
        self.prewarm_pipelines().await?;

        // Block B.3: if any line primitive has been registered since
        // build (or since the last commit), drive the lazy line-pipeline
        // compile here so the next frame can dispatch the fat-line pass
        // instead of warn-skipping.
        self.ensure_line_pipelines_compiled().await?;

        // Everything this load needs is now either in flight (the material
        // kernels, kicked by `ensure_scene_pipelines`) or reserved. Compile
        // the reserved pool as ONE concurrent batch. On a cold load that is
        // every config and content pipeline at once — shadows, SSR, bloom,
        // volumetrics, effects, display, the boot pool, material prep, masked
        // variants, transparent, lines — overlapping with the kernels instead
        // of queueing in front of them. On a live add the pool was drained in
        // phase -1 and passes compiled as they were built, so this is a no-op.
        //
        // If the drain had to turn a post-process effect off (its pipeline
        // failed to compile — see `degrade_failed_post_processing`), what was
        // issued above was keyed on the config as authored: bring the kernels
        // and the transparent pipelines in line with the config as it is now,
        // and drain what that reserves. The stale kernels still in flight are
        // dropped when they resolve (they are no longer wanted).
        //
        // The batch has no per-pipeline callback, and on a cold load it is the
        // longest wait there is: say how much is about to compile before it
        // starts, so a loading UI has a number to show for it.
        let reserved =
            self.pipelines.compute.pending_count() + self.pipelines.render.pending_count();
        if self.pipelines.is_deferred() {
            // A cold load: have the plain-RGBA upload helpers compiling inside
            // this batch, for whatever uploads such a texture after the load.
            self.textures.kick_default_upload_pipelines();
        }
        if reserved > 0 {
            let mut progress = self.compile_progress();
            progress.in_flight_subcompiles = progress
                .in_flight_subcompiles
                .saturating_add(reserved as u32);
            on_progress(progress);
        }
        loop {
            let post_processing = self.post_processing.clone();
            let anti_aliasing = self.anti_aliasing.clone();
            self.drain_reserved_pool().await?;
            if self.post_processing == post_processing && self.anti_aliasing == anti_aliasing {
                break;
            }
            self.reconcile_material_variants()?;
            self.prewarm_pipelines().await?;
            // TAA fell back to MSAA 4x in the drain: the lines re-key too.
            if self.anti_aliasing != anti_aliasing {
                self.ensure_line_pipelines_compiled().await?;
            }
        }

        // The default BRDF LUT a cold commit generates in the background
        // (see `ensure_lighting_defaults`) — long resolved by now.
        self.collect_pending_brdf_lut().await?;

        // Report the initial in-flight count before the drain so the splash
        // shows a number immediately rather than after the first resolution.
        on_progress(self.compile_progress());

        // Phase 2: drain real D.1 PART 2 inflight_compile via async
        // Stream::next — each .await yields to the JS event loop so
        // Dawn's compile promises can fire. Once next() returns None
        // (the FuturesUnordered is empty), every sub-pipeline has
        // resolved and apply_compile_resolution installed it.
        let mut total = 0usize;
        loop {
            let resolution_opt = {
                use futures::StreamExt;
                self.pipeline_scheduler.inflight_compile.next().await
            };
            let Some(resolution) = resolution_opt else {
                break;
            };
            self.apply_compile_resolution_inline(resolution);
            total += 1;
            on_progress(self.compile_progress());
        }

        // Phase 3: drain legacy whole-batch inflight (currently empty
        // — explicit mark_ready / mark_failed callers don't push to
        // it). Kept for future Pass-flavoured push-futures work.
        const MAX_ROUNDS: usize = 1024;
        for _ in 0..MAX_ROUNDS {
            let applied = self.pipeline_scheduler.poll_resolved();
            total += applied;
            if applied == 0 {
                break;
            }
        }
        Ok(total)
    }
}

/// The post-processing [`OpaquePath::Forward`](crate::features::OpaquePath::Forward)
/// can run: SSR needs normals, so it is turned off, and the rest stays. (An
/// error would cost a scene that asks for SSR its bloom and tone mapping too.)
pub(crate) fn forward_post_processing(
    features: &RendererFeatures,
    mut post_processing: PostProcessing,
) -> PostProcessing {
    if features.opaque_path.is_forward() && post_processing.ssr.enabled {
        tracing::warn!("SSR is off: it needs the visibility path");
        post_processing.ssr.enabled = false;
    }
    post_processing
}

/// Returns true if the device can host the Stage 3 / Priority 3
/// per-shader-id MSAA edge-resolve pipelines.
///
/// After the group(4) → extended-shadows fold (see
/// `MaterialEdgeBindGroupLayouts`), the per-shader-id edge_resolve
/// pipeline layout fits in 4 bind groups — universally supported, so
/// the bind-group constraint no longer matters. The only remaining
/// constraint is the storage-buffer count: edge_resolve's compute
/// stage now takes two extra storage buffer slots above primary
/// opaque's (the read-write `edge_data` binding + the read-only
/// `edge_args` binding from the args/data split). Primary opaque uses
/// 9 storage buffers in its compute stage; edge_resolve uses 11. Both
/// fit under the WebGPU baseline `maxStorageBuffersPerShaderStage`
/// (≥ 10 on Android Vulkan / macOS Metal / Windows Vulkan / iOS Metal
/// — the spec minimum is 8, but every modern WebGPU stack reports
/// ≥ 10).
///
/// Devices below the storage-buffer limit fall back to the inline
/// `msaa_resolve_samples` path in the primary opaque shader. This
/// almost never triggers in practice, but the safety net stays.
///
/// **Args/data buffer split (now in place).** Earlier this returned
/// `false` because `MaterialEdgeBuffers` was a single GpuBuffer used
/// as both `Indirect` (dispatch source) and `Storage(read-write)`
/// (accumulator + sample lists) inside one compute pass — WebGPU
/// rejects that combination per-buffer per-pass. The buffer is now
/// split: `args_buffer` (`Indirect | Storage | CopyDst`, the
/// dispatch-indirect source + counters) and `data_buffer`
/// (`Storage | CopyDst`, the writable accumulator + sample lists).
/// The args buffer is bound only as `Storage(read)` in the
/// edge_resolve / skybox / final_blend passes — `Storage(read)` +
/// `Indirect` on the same buffer is allowed (no writable usage in
/// the sync scope). This unlocks Priority 3 end-to-end.
pub fn edge_resolve_supported(_gpu: &awsm_renderer_core::renderer::AwsmRendererWebGpu) -> bool {
    true
}

/// Absolute byte offset of page-pool slot `slot` in the cluster render mesh's
/// visibility-data section (Gap-B dynamic paging): `mesh_data_offset +
/// slot*slot_bytes`, where `slot_bytes` is one slot's packed length
/// (`CLUSTER_PAGE_VERTS*56`). Pure ⇒ unit-tested without a device; the slot stride
/// equals the data length so every slot is interchangeable (the paging invariant).
#[cfg(feature = "lod")]
pub(crate) fn cluster_slot_data_offset(
    mesh_data_offset: usize,
    slot: usize,
    slot_bytes: usize,
) -> usize {
    mesh_data_offset + slot * slot_bytes
}

#[cfg(all(test, feature = "lod"))]
mod cluster_slot_tests {
    use super::cluster_slot_data_offset;

    #[test]
    fn slot_data_offset_is_base_plus_slot_stride() {
        // One slot = CLUSTER_PAGE_VERTS(384) * 56 B = 21504 B.
        let slot_bytes = 384 * 56;
        assert_eq!(cluster_slot_data_offset(0, 0, slot_bytes), 0);
        assert_eq!(cluster_slot_data_offset(0, 1, slot_bytes), 21504);
        assert_eq!(cluster_slot_data_offset(0, 5, slot_bytes), 5 * 21504);
        // A non-zero mesh section base (the pool packs many meshes) just shifts it.
        let base = 1_000_000;
        assert_eq!(cluster_slot_data_offset(base, 0, slot_bytes), base);
        assert_eq!(
            cluster_slot_data_offset(base, 3, slot_bytes),
            base + 3 * 21504
        );
        // Slots are contiguous + non-overlapping: slot s ends exactly where s+1
        // begins.
        for s in 0..8usize {
            assert_eq!(
                cluster_slot_data_offset(base, s, slot_bytes) + slot_bytes,
                cluster_slot_data_offset(base, s + 1, slot_bytes)
            );
        }
    }
}
