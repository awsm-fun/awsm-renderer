//! Render entry points and render context.

use awsm_renderer_core::command::{
    color::Color,
    render_pass::{
        ColorAttachment, DepthStencilAttachment, RenderPassDescriptor, RenderPassEncoder,
    },
    CommandEncoder, LoadOp, StoreOp,
};
use awsm_renderer_core::renderer::AwsmRendererWebGpu;
use awsm_renderer_core::texture::blit::{blit_draw, blit_tex};

use crate::anti_alias::AntiAliasing;
use crate::bind_groups::{BindGroupCreate, BindGroupRecreateContext, BindGroups};
use crate::error::{AwsmError, Result};
use crate::instances::Instances;
use crate::materials::Materials;
use crate::meshes::Meshes;
use crate::pipelines::Pipelines;
use crate::post_process::PostProcessing;
use crate::render_passes::RenderPasses;
use crate::render_textures::{RenderTextureViews, RenderTextures};
use crate::scene_spatial::SceneSpatial;
use crate::transforms::Transforms;
use crate::transparency::Transparency;
use crate::{AwsmRenderer, AwsmRendererLogging};

/// Per-opaque-renderable snapshot the occlusion + indirect-draw path consumes
/// after `renderables.opaque` is handed to the material pass. Module-scope (was a
/// `render()`-local struct) so it can live in the reused [`RenderFrameScratch`].
pub(crate) struct OcclusionSnapshot {
    pub aabb: crate::bounds::Aabb,
    pub mesh_meta_offset: u32,
    pub index_count: u32,
}

/// Reused per-frame scratch for the cull path's two mesh-count-scaling
/// allocations — the opaque-snapshot list and the packed occlusion-instance byte
/// buffer. Both were freshly `Vec`-allocated every frame (~176 KB/frame at 2K
/// meshes, more at higher counts); the churn shows up as GC-pause jank on the
/// frame-time p95, not the average. Held on [`AwsmRenderer`] and `take`/restored
/// across each `render()` so the allocations persist frame-to-frame.
#[derive(Default)]
pub(crate) struct RenderFrameScratch {
    pub opaque_snapshots: Vec<OcclusionSnapshot>,
    pub occlusion_instance_bytes: Vec<u8>,
}

/// Optional callbacks around render passes.
#[derive(Default)]
pub struct RenderHooks {
    /// Runs before per-frame CPU->GPU writes and pass execution.
    pub pre_render: Option<Box<dyn Fn(&mut AwsmRenderer) -> Result<()>>>,
    /// Runs before geometry/light/material passes (advanced setup use-cases).
    pub first_pass: Option<Box<dyn Fn(&RenderContext) -> Result<()>>>,
    /// Runs after geometry passes and before light culling/material opaque shading.
    ///
    /// Use this for advanced visibility-buffer extensions that need to contribute additional
    /// world-space opaque geometry.
    pub after_geometry_pass: Option<Box<dyn Fn(&RenderContext) -> Result<()>>>,
    /// Runs after opaque->transparent blit and before world transparent materials.
    pub before_transparent_pass: Option<Box<dyn Fn(&RenderContext) -> Result<()>>>,
    /// Runs after world transparent materials and before HUD transparent rendering.
    pub after_transparent_pass: Option<Box<dyn Fn(&RenderContext) -> Result<()>>>,
    /// Runs after display pass and before command submission.
    pub last_pass: Option<Box<dyn Fn(&RenderContext) -> Result<()>>>,
    /// Runs after command submission.
    pub post_render: Option<Box<dyn Fn(&mut AwsmRenderer) -> Result<()>>>,
}

impl AwsmRenderer {
    // this should only be called once per frame
    // the various underlying raw data can be updated on their own cadence
    // or just call .update_all() right before .render() for convenience
    /// Executes a full render with optional hooks.
    pub fn render(&mut self, hooks: Option<&RenderHooks>) -> Result<()> {
        // Tell the measurements that have no `logging` at hand whether any
        // is wanted (profiling::cpu_timing_enabled).
        crate::profiling::set_cpu_timing(&self.logging);
        // Per-pass call counts (profiling::pass_counts): one more frame.
        awsm_renderer_core::pass_stats::end_frame();
        // The GPU timing tier was turned on after the renderer was built:
        // this is where its query set is created.
        if self.logging.gpu.enabled() && !self.gpu_timestamps_tried {
            self.gpu_timestamps_tried = true;
            self.gpu_timestamps = crate::profiling::GpuTimestamps::new(&self.gpu);
        }
        // Outermost frame span — fires on any non-Off tier so the
        // shipping build still produces one `performance.measure`
        // per frame. Everything *inside* `render()` is gated on
        // `.sub_frame()`.
        let _maybe_span_guard =
            crate::profiling::cpu_scope(&self.logging, crate::profiling::CPU_FRAME_SCOPE, false);
        let mut laps = crate::profiling::CpuLaps::start(&self.logging);

        // Per-frame pre-amble: drain the pipeline scheduler's resolved
        // compile futures. Transitions (Pending → Ready / Failed) are
        // applied here; bucket-entries cache invalidations + per-pass
        // typed-accessor cache refreshes happen synchronously off the
        // status events. This is the load-bearing "transitions happen
        // between frames, not mid-frame" invariant from
        // https://github.com/dakom/awsm-renderer/pull/99 § Scheduler driving and
        // transition timing.
        let applied = self.poll_pipeline_scheduler();
        if applied > 0 {
            tracing::debug!(
                target: "awsm_renderer::pipeline_readiness",
                "render-preamble drain: {} transitions applied",
                applied
            );
        }
        laps.lap("Prep: Pipeline Scheduler");
        // The status events themselves are drained by frontends via
        // drain_pipeline_status_events. The renderer-internal side
        // effects (cache rebuilds) are applied directly inside the
        // scheduler's apply_resolution path — see
        // pipeline_scheduler/mod.rs for the wiring.

        // Render gate (load transaction). Only draw scene
        // frames once a `commit_load` has compiled the scene against its final
        // content; until then clear to the clear-color so a loading overlay sits
        // over a clean frame, not a half-compiled scene. NEITHER branch
        // compiles: `commit_load` is the SOLE compile path. `render()` only
        // drains already-resolved compiles (the `poll_pipeline_scheduler` above
        // — which lets a non-awaited live `commit_load` land over frames) and
        // draws what is already compiled.
        let result = if self.scene_committed {
            self.render_all(hooks)
        } else {
            self.render_loading()
        };
        // However the frame went, its timestamp slots are free again, the
        // app's own (`app_gpu_timing`) included.
        if let Some(ts) = &self.gpu_timestamps {
            ts.end_frame();
        }
        result
    }

    /// Capture the just-rendered frame as PNG bytes.
    ///
    /// MUST be called immediately after [`Self::render`], before the browser
    /// presents: a WebGPU swapchain texture is only valid + populated until the
    /// next `getCurrentTexture` (the following frame returns a fresh, blank
    /// one). This is the robust replacement for `OffscreenCanvas.convertToBlob`,
    /// which Chrome rejects on a WebGPU canvas with `NotReadableError` — the
    /// swapchain image isn't host-readable post-present. Here we GPU-copy the
    /// current context texture via `copyTextureToBuffer` → `mapAsync` (256-byte
    /// row-stride handled by the exporter) instead.
    ///
    /// Requires the canvas configured with `COPY_SRC` usage (see
    /// `CanvasConfiguration::with_usage`). The single-threaded model-viewer /
    /// editor and the worker remote path share this one entry point.
    ///
    /// The returned future captures the texture handle + a cloned GPU handle up
    /// front, so the caller can drop its `&self`/`RefCell` borrow before
    /// awaiting; the `copyTextureToBuffer` is encoded + submitted on first poll
    /// (a microtask, still pre-present) and only the trailing `mapAsync` readback
    /// actually suspends.
    #[cfg(feature = "texture-export")]
    pub fn capture_frame(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>>>> {
        // Snapshot the swapchain SYNCHRONOUSLY here (the copyTextureToBuffer is
        // encoded + submitted now, before this render callback yields and the
        // canvas presents/expires the texture); only the mapAsync readback +
        // PNG encode are deferred into the returned future.
        let readback = (|| {
            let texture = self.gpu.current_context_texture()?;
            let (width, height) = self.gpu.current_context_texture_size()?;
            let format = self.gpu.current_context_format();
            self.gpu
                .copy_texture_for_readback(&texture, width, height, 0, format)
        })();
        Box::pin(async move {
            // Swapchain bytes are already display-encoded (the display pass
            // hand-encodes sRGB into the non-sRGB canvas format) — mark them
            // so the readback doesn't double-gamma the capture.
            let bytes = readback?.mark_display_encoded().finish_png_opaque().await?;
            Ok::<Vec<u8>, AwsmError>(bytes)
        })
    }

    /// Clears the framebuffer to the clear-color and presents — the
    /// `scene_committed == false` render path. A model-tests/editor loading
    /// overlay (CSS / HUD) draws on top of this clean frame. Never compiles.
    fn render_loading(&mut self) -> Result<()> {
        let command_encoder = self.gpu.create_command_encoder(Some("Loading clear"));
        let render_pass = command_encoder.begin_render_pass(
            &RenderPassDescriptor {
                label: Some("Loading clear"),
                color_attachments: vec![ColorAttachment::new(
                    &self.gpu.current_context_texture_view()?,
                    LoadOp::Clear,
                    StoreOp::Store,
                )
                .with_clear_color(&self._clear_color)],
                ..Default::default()
            }
            .into(),
        )?;
        render_pass.end();
        self.gpu.submit_commands(&command_encoder.finish());
        Ok(())
    }

    /// Times the app's own GPU passes, next to the renderer's: `None` while
    /// GPU timing is off (`logging.gpu`), unsupported, or not started yet (the
    /// first `render()` with it on starts it).
    ///
    /// For passes in the app's own encoder, submitted BEFORE the
    /// [`Self::render`] call they belong to:
    ///
    /// ```ignore
    /// let timing = renderer.app_gpu_timing();
    /// let pass = encoder.begin_compute_pass(Some(
    ///     &ComputePassDescriptor::new(Some("Sand"))
    ///         .with_timestamp_writes_opt(timing.and_then(|t| t.writes_for_compute("Sand")))
    ///         .into(),
    /// ));
    /// ```
    ///
    /// The name then shows up in `profiling::gpu_timing_stats()`, and the time
    /// counts toward `profiling::gpu_frame_timing()`. Passes with one name are
    /// summed. Inside a render hook use `RenderContext::gpu_timestamps`, which
    /// works the same way.
    pub fn app_gpu_timing(&self) -> Option<&crate::profiling::GpuTimestamps> {
        self.logging
            .gpu
            .enabled()
            .then_some(self.gpu_timestamps.as_ref())
            .flatten()
    }

    /// Draws a committed scene — the full per-frame pass chain. Reached from
    /// `render()` only when `scene_committed`. Contains NO compile preamble: the
    /// `reconcile_material_variants` → `ensure_scene_pipelines` compile that used
    /// to run here every frame now lives ONLY in `commit_load`.
    fn render_all(&mut self, hooks: Option<&RenderHooks>) -> Result<()> {
        // The stretches of this function that are not a pass or a hook, timed
        // as `Prep: …` and `Submit: …` scopes (see `profiling`). Nothing is
        // read unless the CPU tier is `SubFrame`.
        let mut laps = crate::profiling::CpuLaps::start(&self.logging);

        // Propagate any spatial-index mutations that landed since
        // `update_all`'s maintenance pass (out-of-band syncs: material
        // re-bind → geometry re-resolve, load commits, editor flag
        // flips) so the frustum/envelope queries below (collect_renderables,
        // shadow caster caches, light buckets) run on the accelerated
        // tree path instead of the stale-tree linear fallback. No-op
        // when nothing changed.
        self.scene_spatial.maintain();

        // Fat-line pipelines are render pipelines, not compute, so they
        // sit outside the scheduler's `poll_pipeline_scheduler` pump
        // above. Drive their lazy compile here on the same per-frame
        // cadence: `kick_compile` issues the `createRenderPipelineAsync`
        // promises the first frame after a line is registered (sync,
        // non-blocking); `poll_compile` installs them once resolved.
        // Both are ~free no-ops when no line primitive exists, so
        // projects that never use lines pay nothing.
        self.lines.kick_compile(
            &self.gpu,
            &mut self.shaders,
            &mut self.bind_group_layouts,
            &mut self.pipeline_layouts,
            &self.render_textures.formats,
            self.features.depth().compare_strict(),
            self.anti_aliasing.taa.is_some(),
        )?;
        self.lines.poll_compile(&mut self.pipelines.render)?;

        // Content-lazy decal pipelines (axis 1): same kick/poll auto-drive as
        // the lines above. Covers the LIVE `insert_decal` path (editor node
        // observer — no `commit_load` afterwards, §5b pending); the
        // scene-load path compiles at commit via `ensure_config_pipelines`.
        // Both are boolean-check no-ops when no decal exists or everything
        // is compiled, so decal-free projects pay effectively nothing.
        self.kick_decal_pipelines_compile()?;
        self.poll_decal_pipelines_compile()?;

        // Built-in masked (alpha-tested) variants for a material that turned
        // alpha-tested since the last commit: same kick/poll auto-drive. The
        // commit path compiles them for everything loaded through it; this
        // covers a live `update_material` / `set_mesh_material` with no commit
        // after it. An integer check per frame when there is nothing to do.
        self.kick_masked_variants_compile()?;
        self.poll_masked_variants_compile();

        // A kernel for a bucket that came into use since the last commit (a
        // material inserted and assigned live). Installs through the
        // scheduler pump at the top of `render`. One bool check otherwise.
        self.kick_missing_kernels()?;

        // HUD meshes (editor gizmos, in-game HUD primitives) draw
        // through the transparent pipeline, which is per-mesh and
        // texture-pool-shape-coupled. Unlike world transparents — whose
        // keys are resolved on the scene-load path (gltf populate /
        // texture finalize) — HUD overlays are inserted live, *after*
        // boot's one-shot prewarm, so without this they'd reference no
        // (or a stale) pipeline and fall back to the grey error pipeline.
        // `kick_hud_resolve` re-resolves only `mesh.hud` meshes whenever
        // a HUD mesh appears or the texture-pool / MSAA shape changes;
        // `poll_hud_resolve` installs the resolved variants. Both
        // early-out on `!has_seen_hud()`, so non-HUD projects pay nothing.
        self.kick_hud_resolve()?;
        self.poll_hud_resolve()?;

        laps.lap("Prep: Compile Polling");
        if let Some(hook) = hooks.and_then(|h| h.pre_render.as_ref()) {
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "PreRender Hook", true);
                hook(self)?;
            }
        }

        // The hook above has a scope of its own.
        laps.restart();

        self.render_textures.next_frame();

        // Ingest any coverage snapshot that a prior frame's
        // `mapAsync` task resolved into
        // `coverage_readback_state.pending_snapshot`. The producer
        // pass dispatched N frames ago; consumers (skin-skip /
        // material LOD) see this-frame counts on the very next
        // frame this hook runs. No-op when nothing has been
        // resolved — including when `features.coverage_lod` is off,
        // since no producer was scheduled.
        let pending_snapshot = self
            .coverage_readback_state
            .lock()
            .unwrap()
            .pending_snapshot
            .take();
        if let Some(snapshot) = pending_snapshot {
            // (Under TAA upscaling the counts were already scaled to output
            // pixels when the readback was requested: see
            // `coverage_area_scale`.)
            self.coverage.ingest(snapshot, self.frame_index);
        }

        // Ingest any MSAA edge-overflow snapshot resolved on a prior
        // frame's `mapAsync`. When `edge_overflow_count > 0`, the
        // classify pass dropped that many edges past `MAX_EDGE_BUDGET`
        // and those pixels shaded with sample-0 instead of full MSAA.
        // Auto-grow: double the budget so the next frame has headroom.
        // No-op when MSAA is off (no edge buffers, no producer
        // scheduled), or when the prior `mapAsync` returned 0.
        let pending_edge_overflow = self
            .edge_overflow_readback_state
            .lock()
            .unwrap()
            .pending_overflow_count
            .take();
        if let Some((edge_count, overflow_count)) = pending_edge_overflow {
            // Kept for diagnostics: how many pixels the MSAA classify pass
            // shaded per sample. This is the number that decides what MSAA
            // costs in a given view.
            self.last_msaa_edge_pixels = Some(edge_count);
            if overflow_count > 0 {
                let current_budget = self
                    .material_edge_buffers
                    .as_ref()
                    .map(|eb| eb.max_edge_budget)
                    .unwrap_or(0);
                if current_budget > 0 {
                    // Double, clamped at u32::MAX/2 so the *2 in a
                    // future overflow can't wrap. Realistic overflow
                    // counts stay well below this — the clamp is just
                    // for defense.
                    let new_budget = current_budget.saturating_mul(2).min(u32::MAX / 2);
                    if new_budget > current_budget {
                        match self.set_max_edge_budget(new_budget) {
                            Ok(true) => {
                                tracing::info!(
                                    target: "awsm_renderer::edge_resolve",
                                    edge_count,
                                    overflow_count,
                                    new_budget,
                                    "edge-overflow auto-grow: doubled MAX_EDGE_BUDGET \
                                     ({current_budget} -> {new_budget}) to absorb \
                                     {overflow_count} dropped edges from the prior frame",
                                );
                            }
                            Ok(false) => {}
                            Err(e) => {
                                tracing::warn!(
                                    target: "awsm_renderer::edge_resolve",
                                    "edge-overflow auto-grow failed: {e:?}; pathological \
                                     scenes will continue dropping edges (degraded MSAA, not \
                                     a crash)",
                                );
                            }
                        }
                    }
                }
                // Surface the one-shot warn helper too, so
                // tracing-subscribers without the auto-grow info-line
                // filter still see the overflow signal.
                crate::render_passes::material_opaque::edge_buffers::note_edge_overflow_observed(
                    overflow_count,
                    current_budget,
                );
            }
        }

        // Ingest GPU light-culling froxel-overflow readback. Same
        // shape as the edge-overflow ingest above. When the cull
        // shader bumped a froxel's count past
        // `max_per_froxel_capacity` (so subsequent lights for that
        // froxel were dropped), double the budget for next frame.
        let pending_froxel_overflow = self
            .froxel_overflow_readback_state
            .lock()
            .unwrap()
            .pending_overflow_count
            .take();
        if let Some(overflow_count) = pending_froxel_overflow {
            if overflow_count > 0 {
                let current_capacity = self.light_culling_buffers.max_per_froxel_capacity;
                let new_capacity = current_capacity.saturating_mul(2).min(u32::MAX / 2);
                if new_capacity > current_capacity {
                    match self.set_max_per_froxel_capacity(new_capacity) {
                        Ok(true) => {
                            tracing::info!(
                                target: "awsm_renderer::light_culling",
                                overflow_count,
                                new_capacity,
                                "light-culling overflow auto-grow: doubled \
                                 max_per_froxel_capacity ({current_capacity} -> \
                                 {new_capacity}) to absorb {overflow_count} dropped \
                                 light indices from the prior frame",
                            );
                        }
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!(
                                target: "awsm_renderer::light_culling",
                                "light-culling overflow auto-grow failed: {e:?}; \
                                 pathological scenes will continue dropping indices",
                            );
                        }
                    }
                }
            }
        }
        laps.lap("Prep: Readback Ingest");

        // Cheap-material LOD: re-route every mesh-with-a-cheap-variant
        // to the effective material's GPU offset based on the
        // just-ingested coverage. Idempotent — the
        // `last_effective_material` sidecar inside `Meshes` short-
        // circuits unchanged meshes, so steady-state writes are O(0)
        // even when every mesh has a cheap variant authored. Must
        // run BEFORE `meshes.meta.write_gpu` below so the patched
        // offsets land in the same upload as other per-frame meta
        // edits (light slice / shadow gate).
        self.meshes.refresh_cheap_material_routing(
            &self.materials,
            &self.coverage,
            self.default_cheap_material_pixel_threshold,
        )?;
        // TAA prep-pass fallback: flag the meshes deforming now (meta patch,
        // same upload). No-op otherwise.
        self.update_non_rigid_gates();
        // TAA: flag the meshes in their first rendered frame (meta patch,
        // same upload). No-op when TAA or `reactive_new_objects` is off.
        self.update_new_object_flags();

        // (Variant reconcile + scene-pipeline compile used to run here every
        // frame — the reactive `reconcile_material_variants()` →
        // `ensure_scene_pipelines` preamble. It now runs ONLY in `commit_load`,
        // against the load's final content, so `render_all` never compiles and
        // the resolved-variant ids it stamps into the material payload are
        // already settled by the time this draws.)
        // Gap-B dynamic paging: run the per-frame residency update BEFORE the
        // mesh-pool GPU write below — its slot streams go through the pool's
        // CPU MIRROR (dirty ranges), so running here lands them in THIS
        // frame's upload (the direct-writeBuffer path they replaced was
        // reverted wholesale by any pool resize — the nanite-paging holes bug).
        #[cfg(feature = "lod")]
        self.update_cluster_paging();
        laps.lap("Prep: Material Routing");

        self.transforms
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        laps.lap("Prep: Transforms Upload");
        self.materials
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        laps.lap("Prep: Materials Upload");
        self.instances
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        laps.lap("Prep: Instances Upload");
        self.meshes
            .skins
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        self.meshes
            .morphs
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        self.meshes
            .write_deform_data_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        // TAA: place the previous transforms / joint matrices / morph weights
        // in their shared previous-frame buffer for this frame's sizes (no-op
        // when TAA is off).
        {
            let skins = self.meshes.skins.motion_history_mut();
            let morphs = self.meshes.morphs.geometry.motion_history_mut();
            self.transforms
                .sync_motion_buffer(&self.gpu, &mut self.bind_groups, skins, morphs)?;
        }
        laps.lap("Prep: Skins + Morphs Upload");
        // ── Light culling per-frame setup ────────────────────────
        //
        // `ensure_viewport` may recreate `light_culling_buffers.storage_buffer`
        // (the froxel storage), so it must land before the cull dispatch
        // writes the per-froxel slices into it for this frame.
        let (viewport_w_for_cull, viewport_h_for_cull) = self.render_size()?;
        if self.light_culling_buffers.ensure_viewport(
            &self.gpu,
            viewport_w_for_cull,
            viewport_h_for_cull,
        )? {
            self.bind_groups
                .mark_create(BindGroupCreate::LightCullingFroxelsResize);
        }
        // Grow the per-2D-tile candidate capacity toward the live
        // punctual-light count. A tile column can't hold more candidates
        // than there are punctual lights, so this is a safe
        // non-overflowing bound — and it keeps the `tile_lights` buffer
        // small for low-light scenes (the common case). MUST run before
        // `write_params` so the `tile_light_capacity` written into
        // `cull_params` matches the (possibly resized) buffer.
        let live_punctual_for_cull = self.lights.iter_active_punctual().count() as u32;
        if self
            .light_culling_buffers
            .ensure_tile_light_capacity(&self.gpu, live_punctual_for_cull)?
        {
            self.bind_groups
                .mark_create(BindGroupCreate::LightCullingFroxelsResize);
        }
        // 003 stage 5: read the EXPLICIT near/far carried on the matrices —
        // matrix recovery breaks under reverse-Z / infinite-far. Clamp an
        // infinite far to a large finite bound for the exponential froxel
        // slicing (lights beyond it land in the last slice, still correct).
        let (z_near_for_cull, z_far_for_cull) = match &self.camera.last_matrices {
            Some(m) => {
                let near = m.near.max(1e-4);
                let far = if m.far.is_finite() {
                    m.far.max(near + 1e-3)
                } else {
                    (near * 100_000.0).max(10_000.0)
                };
                (near, far)
            }
            None => (0.1, 1000.0),
        };
        self.light_culling_buffers.write_params(
            &self.gpu,
            z_near_for_cull,
            z_far_for_cull,
            self.light_culling_debug_heatmap,
            self.debug_view_mode,
            self.debug_wireframe,
            // 0 with sorted transparency: no shader reads it.
            match self.transparency() {
                Transparency::Sorted => 0.0,
                Transparency::WeightedBlended => {
                    self.weighted_blend_near.unwrap_or(0.0).max(z_near_for_cull)
                }
            },
        )?;
        self.light_culling_buffers.reset_overflow(&self.gpu)?;
        laps.lap("Prep: Light Culling Buffers");

        // (Removed: the per-mesh light-slice GPU upload. All opaque
        // shading now reads the per-pixel froxel light list, so the
        // per-mesh slices in the storage-buffer head are no longer
        // consumed. `LightMeshBuckets` is still rebuilt elsewhere — it
        // feeds the shadow-receiver gate — but its slices aren't uploaded.)

        // Decals — upload per-decal data if anything changed since last
        // frame. Skipped entirely when the decals feature is off.
        if let Some(decals) = self.decals.as_mut() {
            decals.write_gpu(&self.gpu, &mut self.bind_groups)?;
        }
        self.meshes
            .meta
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        self.textures.write_texture_transforms_gpu(
            &self.logging,
            &self.gpu,
            &mut self.bind_groups,
        )?;
        self.meshes
            .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups)?;
        laps.lap("Prep: Meshes Upload");
        // Surface / render / post sizes — read once per frame (one
        // `getCurrentTexture().getSize()` wasm↔JS hop) and threaded through
        // `RenderContext.{surface_size, render_size, post_size}` and the
        // render-texture views. Fixed for the duration of the frame (set by
        // the surface configuration). Scene-side work reads `render`,
        // bloom / SMAA / effects / display read `post` (equal without TAA).
        let frame_sizes = self.frame_sizes()?;
        // TAA: apply this frame's camera jitter (when one applies) and latch
        // the camera this frame renders with as next frame's "previous".
        // Without jitter this leaves the uniform exactly as `set_camera`
        // packed it. The phase count follows post / render (03 §1.1: O / R).
        {
            let (render_w, render_h) = frame_sizes.render;
            let temporal = self.taa_jitter_enabled();
            // A camera jump nobody flagged (03 §8) resets the history. It is
            // decided before the jitter is chosen, so the cycle restarts on
            // this frame.
            if temporal {
                // Scale of the translation test: the distance from the camera
                // to the scene bounds centre, floored by their radius (O(1):
                // the spatial index's root box). No bounds: rotation only.
                let view_distance = match (
                    self.scene_spatial.root_bounds(),
                    self.camera.last_matrices.as_ref(),
                ) {
                    (Some((center, radius)), Some(m)) => {
                        Some(m.position_world.distance(center).max(radius))
                    }
                    _ => None,
                };
                if self.camera.detect_jump(view_distance) {
                    self.reset_temporal_history();
                }
            }
            // A history this frame is about to (re)create (first frame, post
            // size change; `prepare_taa_frame` does the allocation) starts
            // empty: reset here, before the jitter, so the cycle restarts on
            // the frame that fills it.
            if temporal
                && !self
                    .render_passes
                    .taa
                    .as_ref()
                    .is_some_and(|taa| taa.history_matches(frame_sizes.post))
            {
                self.reset_temporal_history();
            }
            let jitter = self.frame_jitter(render_w, frame_sizes.post.0);
            if temporal {
                // The jitter phase advances once per rendered frame.
                self.taa.frame_index = self.taa.frame_index.wrapping_add(1);
            }
            let taa_factors =
                self.anti_aliasing
                    .taa
                    .as_ref()
                    .map(|taa| crate::camera::TaaCameraFactors {
                        reactive_transparent: taa.tuning.reactive_transparent,
                        reactive_material: taa.tuning.reactive_material,
                        reactive_particles: if self.taa.particles_alpha_scaled {
                            -taa.tuning.reactive_particles.abs()
                        } else {
                            taa.tuning.reactive_particles.abs()
                        },
                        mip_bias: crate::taa::texture_lod_bias(
                            frame_sizes.render,
                            frame_sizes.post,
                            taa.tuning.mip_bias_extra,
                        ),
                    });
            // TAA with a HUD: the HUD geometry pass rasterises with an
            // unjittered twin of the camera (03 §5.4). Requested while a HUD
            // has ever existed (sticky, like `hud_depth`); never without TAA.
            let hud_camera = temporal && self.meshes.has_seen_hud();
            if self.camera.sync_hud_buffer(&self.gpu, hud_camera)? {
                self.bind_groups
                    .mark_create(crate::bind_groups::BindGroupCreate::CameraHud);
            }
            self.camera.prepare_frame(
                jitter,
                temporal,
                render_w as f32,
                render_h as f32,
                self.features.depth(),
                taa_factors,
                hud_camera,
            );
        }
        self.camera
            .write_gpu(&self.logging, &self.gpu, &self.bind_groups)?;
        laps.lap("Prep: Camera Upload");
        // FrameGlobals — renderer-wide per-frame uniform. Written after
        // Camera so it shares the same upload batch and lands before any
        // pass that reads it. Resolution comes from the live context
        // texture (matches what render_textures wants to be sized to).
        {
            self.frame_globals.write_gpu(
                &self.logging,
                &self.gpu,
                self.render_textures.frame_count(),
                [frame_sizes.render.0, frame_sizes.render.1],
                // TAA: where the joint matrices and morph weights sit in the
                // shared previous-frame buffer (`vec4` units), plus last
                // frame's time. `None` with TAA off: the 0.45 upload.
                self.anti_aliasing.taa.as_ref().map(|_| {
                    let bases = self.transforms.motion_buffer_bases_vec4();
                    [bases[1], bases[2]]
                }),
            )?;
        }
        let hooks_have_previous = self.vertex_hooks_have_previous();
        self.extras_pool
            .sync_history(&self.gpu, hooks_have_previous)?;
        laps.lap("Prep: Frame Globals Upload");
        // §B static-shadow cache: a frame is "static" (periodic shadow re-renders
        // may be suppressed) when the camera didn't move AND no time-driven shadow
        // material is present — combined inside `take_shadow_static` with the
        // caster-moved accumulator + the caster-set signature (mesh count +
        // shadow-flag revision). A FlipBook's time-driven alpha cutout OR any custom
        // material (which could read `time`) keeps shadows re-rendering. Camera
        // movement is also covered for cascades by the view-projection drift check
        // inside `write_gpu`; gating on it here additionally keeps cube faces from
        // caching across a camera move and pins near-cascade caching to a still
        // camera. Forced re-renders (rect/layer/drift/config) always fire.
        let time_driven_shadow =
            !self.dynamic_materials.is_empty() || self.materials.has_flipbook();
        // Deformable geometry (skinned / morph-target meshes) deforms IN the shadow
        // caster pass — its vertex shader runs `apply_position_skin` /
        // `apply_position_morphs` — so an animated deformable caster's shadow changes
        // every frame with NO root-transform move (joint / morph-weight changes don't
        // dirty the mesh transform). We can't cheaply prove a frame's deformation is
        // quiet, so ANY deformable geometry present ⇒ not static. Conservative by
        // design (the §B target — static prop / terrain casters — has none); backstops
        // both mixer-driven animation and direct posing.
        // Only *geometry* (position) morphs deform the shadow silhouette; material
        // morphs don't move vertices, so they're irrelevant here.
        let deformable_present =
            !self.meshes.skins.is_empty() || !self.meshes.morphs.geometry.is_empty();
        let external_static = !self.camera.moved() && !time_driven_shadow && !deformable_present;
        let shadow_static = self
            .shadows
            .take_shadow_static(self.meshes.len(), external_static);
        // Shadows must fit cascades + populate the descriptor buffer
        // *before* the lights buffer is packed — `Lights::write_gpu`
        // queries `shadow_index_for` per-light and bakes the result
        // into `LightPacked.row4.z`.
        self.shadows.write_gpu(
            &self.logging,
            &self.gpu,
            &mut self.bind_groups,
            &self.camera,
            &self.lights,
            &self.scene_spatial,
            shadow_static,
        )?;
        laps.lap("Prep: Shadows Upload");
        {
            let shadows = &self.shadows;
            self.lights
                .write_gpu(&self.logging, &self.gpu, &mut self.bind_groups, |key| {
                    shadows.descriptor_index_for_light(key)
                })?;
        }
        laps.lap("Prep: Lights Upload");

        let render_texture_views = self.render_textures.views(
            &self.gpu,
            self.anti_aliasing.clone(),
            frame_sizes,
            // T2.5: lazy opaque-mip-chain allocation. Once a
            // transmissive material registers, the flag is sticky
            // true and the texture grows to full mip count on the
            // next `views()`.
            self.materials.has_seen_transmission(),
            // T2.6: lazy HUD depth allocation. False until the first
            // HUD-flagged mesh enters the registry.
            self.meshes.has_seen_hud(),
            // Lazy SSR-target allocation: full-res only when SSR is enabled.
            self.post_processing.ssr.enabled,
            // Half-res SSR trace target when resolution_scale < 1.0. Must match
            // the picker's `views()` value to avoid rebuild thrash.
            self.post_processing.ssr.resolution_scale < 1.0,
            // M3 temporal-SSR history pair allocation. Must match the picker's
            // `views()` value to avoid rebuild thrash.
            self.post_processing.ssr.temporal,
            // Software-BVH hit target. Must match the picker's `views()` too.
            self.post_processing.ssr.bvh_reflections,
            // A layer for each UV and color set the meshes have.
            self.meshes.meta.prep_sets(),
        )?;

        if render_texture_views.views_recreated {
            self.bind_groups
                .mark_create(BindGroupCreate::TextureViewRecreate);
        }
        laps.lap("Prep: Render Textures");

        // Resize the HZB texture to match the live viewport. This
        // recreates the per-mip views, so the HZB bind groups must
        // also be rebuilt — the `TextureViewRecreate` event above
        // covers that since a viewport resize implies
        // `views_recreated == true`.
        // Skipped when `features.gpu_culling == false`.
        if let Some(hzb) = self.render_passes.hzb.as_mut() {
            if hzb.ensure_size(
                &self.gpu,
                render_texture_views.render_size.0,
                render_texture_views.render_size.1,
            )? {
                self.bind_groups
                    .mark_create(BindGroupCreate::TextureViewRecreate);
            }
        }

        // SMAA pre-pass upkeep — resize its edges/weights textures to the
        // viewport. Lazy pass: `None` while SMAA is off (zero-cost).
        if self.anti_aliasing.smaa {
            if let Some(smaa) = self.render_passes.smaa.as_mut() {
                if smaa.ensure_size(
                    &self.gpu,
                    render_texture_views.post_size.0,
                    render_texture_views.post_size.1,
                )? {
                    self.bind_groups
                        .mark_create(BindGroupCreate::TextureViewRecreate);
                }
            }
        }

        // TAA upkeep — size its textures (history / out at post size, previous
        // depth at render size), decide this frame's reset (a pending reset,
        // incl. the camera-jump guard above, or a fresh history) and upload
        // its params. Before the bind-group ledger runs, which rebinds what
        // this recreated. No-op while TAA is off (the pass is `None`).
        self.prepare_taa_frame(&render_texture_views)?;

        // Bloom pyramid upkeep — only when bloom is enabled (matches the
        // dispatch gate below), so a disabled bloom costs no memory or work.
        // Both the resize and the live-param upload happen HERE, before the
        // `RenderContext` borrows `&self.render_passes` for the frame (the
        // param upload needs `&mut`). Recreating the pyramid invalidates its
        // per-mip views, so its bind groups rebuild via `TextureViewRecreate`
        // (the Bloom recreate arm rebinds pyramid + composite + full-res bloom
        // target + params uniform).
        // Lazy pass: `None` until the first `bloom: true` (set_post_processing
        // builds it awaited, so enabled ⇒ `Some` by the next frame).
        if let Some(stabilize) = self
            .render_passes
            .bloom
            .as_mut()
            .and_then(|bloom| bloom.stabilize.as_mut())
        {
            // Every frame, bloom on or off: a frame without the stabilised
            // dispatch ends its history, and its textures are released once
            // bloom has been off for a while (nothing binds them then; the
            // groups are rebuilt when `ensure_size` brings them back).
            stabilize.begin_frame(self.post_processing.bloom);
        }
        if self.post_processing.bloom {
            if let Some(bloom) = self.render_passes.bloom.as_mut() {
                if bloom.ensure_size(
                    &self.gpu,
                    render_texture_views.post_size.0,
                    render_texture_views.post_size.1,
                )? {
                    self.bind_groups
                        .mark_create(BindGroupCreate::TextureViewRecreate);
                }
                // The stabilised prefilter (`TaaBloomSource::Stabilized`)
                // keeps no history on a frame whose TAA resolve resets, nor
                // when the last submitted frame did not write it.
                let stabilize = match bloom.stabilize.as_ref() {
                    Some(stabilize) => {
                        let taa_resets = self.taa.reset_pending
                            || self
                                .render_passes
                                .taa
                                .as_ref()
                                .is_none_or(|taa| taa.history_fresh());
                        crate::render_passes::bloom::stabilize::BloomStabilizeParams::new(
                            stabilize.keeps_history(taa_resets),
                            render_texture_views.render_size.0,
                            render_texture_views.post_size.0,
                            self.post_processing.exposure.exp2(),
                            self.post_processing.bloom_threshold,
                        )
                    }
                    None => crate::render_passes::bloom::stabilize::BloomStabilizeParams::OFF,
                };
                bloom.params.write(
                    &self.gpu,
                    self.post_processing.bloom_threshold,
                    self.post_processing.bloom_knee,
                    self.post_processing.bloom_intensity,
                    self.post_processing.bloom_scatter,
                    stabilize,
                )?;
            }
        }

        // Atmospheric-haze live-tuning uniforms. Unlike bloom's, this buffer
        // lives on the always-present effects pass (no lazy Option), so the
        // only guard is the enable — `write` itself no-ops when the bytes
        // haven't moved, so a haze-on scene that never touches the sliders
        // uploads exactly once.
        if self.post_processing.atmosphere.mode != crate::post_process::AtmosphereMode::Off {
            self.render_passes.effects.atmosphere_params.write(
                &self.gpu,
                &self.post_processing.atmosphere,
                self.light_culling_buffers.froxel_depth(),
            )?;
        }

        // Froxel volume: resize, upload the medium, and build it. Runs BEFORE
        // the effects pass, which samples the integrated result — the volume
        // has to describe THIS frame's air, not last frame's.
        // Lazy pass: `None` until the mode is first set to Volumetric
        // (set_post_processing builds it awaited, so Volumetric ⇒ `Some` by the
        // next frame).
        if self.post_processing.atmosphere.mode == crate::post_process::AtmosphereMode::Volumetric {
            if let Some(volumetrics) = self.render_passes.volumetrics.as_mut() {
                if volumetrics.ensure_size(
                    &self.gpu,
                    // Render size: the froxel grid is aligned with the light
                    // culling tiles (scene pixels); effects samples it by UV.
                    render_texture_views.render_size.0,
                    render_texture_views.render_size.1,
                )? {
                    self.bind_groups
                        .mark_create(BindGroupCreate::TextureViewRecreate);
                }
                let (grid_x, grid_y) = (volumetrics.texture.width, volumetrics.texture.height);
                let z_near = self.light_culling_buffers.froxel_depth().z_near;
                // AFTER `ensure_size`, which resets the frame counter on a
                // reallocation — that reset is what marks the brand-new,
                // uninitialised history volume as unusable for this frame.
                let (frame, history_valid) = volumetrics.begin_frame();
                volumetrics.params.write(
                    &self.gpu,
                    &self.post_processing.atmosphere,
                    grid_x,
                    grid_y,
                    z_near,
                    frame,
                    history_valid,
                    self.anti_aliasing.taa.is_some(),
                )?;
            }
        }

        // SSR live-tuning uniforms (no ensure_size — the ssr target lives in
        // RenderTextures and resizes with the rest). Only written when enabled.
        if self.post_processing.ssr.enabled {
            // Software-BVH: flush any BLAS dirt to the GPU + rebuild this
            // frame's TLAS instance array BEFORE borrowing the pass (the
            // BLAS store lives on `meshes`). Buffer reallocation fires the
            // SsrBvhBuffers event so the bvh_trace bind group rebinds.
            let mut bvh_instances: u32 = 0;
            let mut bvh_buffers_recreated = false;
            if self.post_processing.ssr.bvh_reflections {
                self.meshes.bvh.write_gpu(&self.gpu)?;
                bvh_buffers_recreated = self.meshes.bvh.buffers_recreated;
            }
            // Lazy pass: enabled ⇒ `Some` (set_post_processing builds it
            // awaited on the first enable).
            if let Some(ssr) = self.render_passes.ssr.as_mut() {
                if self.post_processing.ssr.bvh_reflections {
                    // Rebuild + upload only when something the TLAS depends
                    // on actually changed (transforms, mesh set, hidden
                    // flips, BLAS store) — a static scene skips ALL of it.
                    if ssr.tlas.built_revision != self.meshes.bvh_tlas_revision {
                        ssr.tlas.instance_count = self.meshes.build_bvh_tlas(
                            &self.transforms,
                            &self.materials,
                            &mut ssr.tlas.scratch,
                        );
                        ssr.tlas.write(&self.gpu)?;
                        ssr.tlas.built_revision = self.meshes.bvh_tlas_revision;
                        bvh_buffers_recreated |= ssr.tlas.recreated;
                    }
                    bvh_instances = ssr.tlas.instance_count;
                }
                let s = &self.post_processing.ssr;
                // The uniform's temporal_weight doubles as the trace's RUNTIME
                // "will a temporal pass average my jitter?" gate — it must be
                // 0 whenever the structural `temporal` axis is off, or the
                // trace rotates its march phase per frame (the glossy IGN
                // rotation AND the mirror supersampling phase) with nothing
                // accumulating it: visible shimmer.
                let temporal_weight = if s.temporal { s.temporal_weight } else { 0.0 };
                ssr.params.write(
                    &self.gpu,
                    s.intensity,
                    s.max_distance,
                    s.thickness,
                    s.max_steps as f32,
                    s.spread_cutoff,
                    s.edge_fade,
                    temporal_weight,
                    // Mirror the lights' reflection probe so the SSR miss
                    // fallback box-projects identically to the IBL path.
                    self.lights.reflection_probe(),
                    bvh_instances,
                    // ...and the environment rotation, for the same reason:
                    // a miss must fall back to the env at the orientation the
                    // IBL path sampled it at.
                    self.lights.env_rotations_inv().specular,
                )?;
            }
            if bvh_buffers_recreated {
                self.bind_groups
                    .mark_create(crate::bind_groups::BindGroupCreate::SsrBvhBuffers);
            }
        }

        // Tile counts are reused by both the opaque classify buckets
        // (here) and the decal classify buckets (below). Calculate
        // once so the two callers can't drift if the workgroup tile
        // size ever changes.
        let tile_x = render_texture_views.render_size.0.div_ceil(8);
        let tile_y = render_texture_views.render_size.1.div_ceil(8);
        let tile_count = tile_x.saturating_mul(tile_y);

        // Classify buckets are sized to fit the current viewport's
        // tile count. The grow-with-2x path keeps the reallocation
        // away from the steady-state per-frame work. Reset the header
        // every frame so the atomic counters start at 0.
        // The forward path has no visibility buffer to classify.
        let forward = self.features.opaque_path.is_forward();
        if !forward
            && self
                .material_classify_buffers
                .ensure_capacity(&self.gpu, tile_count)?
        {
            self.bind_groups
                .mark_create(BindGroupCreate::MaterialClassifyBuffersResize);
        }
        if !forward {
            self.material_classify_buffers.reset_header(&self.gpu)?;
        }

        // (Light-culling per-frame setup runs earlier, before the cull
        // dispatch writes into `light_culling_buffers.storage_buffer`.)

        // Build a snapshot of the active mesh count so we can size the
        // occlusion-cull buffers before bind groups are recreated.
        // Refining this to the actual opaque-renderable count requires
        // `collect_renderables` which runs later; this upper bound is
        // fine for capacity planning. Skipped when
        // `features.gpu_culling == false`.
        let occlusion_needed = self.meshes.len() as u32;
        if let Some(occlusion_buffers) = self.occlusion_buffers.as_mut() {
            if occlusion_buffers.ensure_capacity(&self.gpu, occlusion_needed)? {
                self.bind_groups
                    .mark_create(BindGroupCreate::OcclusionBuffersResize);
            }
        }

        // Decal classify buckets sized to viewport tile count.
        // Reuses the `tile_x` / `tile_y` calculated above.
        // Skipped when `features.decals == false`.
        if let Some(decal_classify_buffers) = self.decal_classify_buffers.as_mut() {
            if decal_classify_buffers.ensure_capacity(&self.gpu, tile_x, tile_y)? {
                self.bind_groups
                    .mark_create(BindGroupCreate::DecalClassifyBuffersResize);
            }
            // Per-tile atomic-count reset moved off the CPU upload path
            // — see `decal_classify_buffers.reset_counts(...)` below,
            // recorded into the command encoder just before the
            // material_decal pass. The original `gpu.write_buffer`
            // re-uploaded the *entire* bucket buffer every frame
            // (~17 MB at 4K, scaled with viewport).
        }

        // Ensure the compaction args buffer covers every mesh SLOT. Sized by
        // the geometry-meta slot CAPACITY, not the live mesh count: the draws
        // index this buffer by `mesh_meta_idx`, and the slot allocator's
        // sparse recycled indices legitimately exceed `meshes.len()` under
        // insert/remove churn — count-based sizing let `DrawIndexedIndirect`
        // run off the end of the buffer (GPUValidationError → invalid submit
        // → a permanently white viewport once churn raised the watermark).
        // Skipped when `features.gpu_culling == false`.
        if let Some(compaction_buffers) = self.compaction_buffers.as_mut() {
            let slot_capacity = self.meshes.meta.geometry_slot_capacity() as u32;
            if compaction_buffers.ensure_capacity(&self.gpu, slot_capacity)? {
                self.bind_groups
                    .mark_create(BindGroupCreate::CompactionBuffersResize);
            }
        }

        // GPU coverage producer: ensure the per-mesh counts buffer
        // covers every slot, then zero it for this frame so the
        // compute pass's atomicAdd starts clean. Sizing follows
        // the same meta-slot-capacity bound as the compaction
        // args buffer (it is indexed by the same sparse
        // `mesh_meta_idx`); gaps stay at zero across frames
        // (harmless — consumers treat zero counts as "not visible
        // last frame"). Skipped entirely when
        // `features.coverage_lod == false`.
        if let Some(coverage_buffers) = self.coverage_buffers.as_mut() {
            let slot_capacity = self.meshes.meta.geometry_slot_capacity() as u32;
            if coverage_buffers.ensure_capacity(&self.gpu, slot_capacity)? {
                self.bind_groups
                    .mark_create(BindGroupCreate::CoverageBuffersResize);
            }
            // Per-frame zero of `counts_buffer` is recorded into the
            // frame's command encoder below (alongside the coverage
            // compute dispatch itself). Capacity sizing lands here so
            // any bind-group recreate event fires before the encoder
            // path consumes the new layout.
        }

        // Opaque-RT mipgen bind-group upkeep — routed through the central
        // ledger like every other pass. The build binds VIEWS of the opaque
        // texture's mip chain, so it depends only on that texture existing
        // with `mip_count >= 2` (the sticky transmission mip chain), NOT on
        // this frame actually using transmission — that gates the DISPATCH in
        // `record` later. Detect staleness here + `mark_create`; the build
        // itself runs in `recreate()` just below (the `OpaqueMipgen` arm).
        // `opaque_mip_info` is an owned clone (GpuTexture handle = refcount
        // bump) so it doesn't hold a `render_textures` borrow into the call.
        let opaque_mip_info = self
            .render_textures
            .inner()
            .map(|inner| (inner.opaque.clone(), inner.opaque_mip_count))
            .filter(|(_, mip_count)| *mip_count >= 2);
        if let Some(mipgen) = self.opaque_mipgen.as_ref() {
            // A rebuilt `inner` (resize / AA flip / mip-grow / HUD-depth grow)
            // changes the opaque texture identity; drop the stale cache so
            // `needs_rebuild` fires even when the dimensions are unchanged
            // (same-size AA flip binds a new texture at old dims).
            if render_texture_views.views_recreated {
                mipgen.invalidate();
            }
            if let Some((tex, mip_count)) = &opaque_mip_info {
                if mipgen.needs_rebuild(tex.width(), tex.height(), *mip_count) {
                    self.bind_groups.mark_create(BindGroupCreate::OpaqueMipgen);
                }
            }
        }
        laps.lap("Prep: Pass Resources");

        self.bind_groups.recreate(
            BindGroupRecreateContext {
                gpu: &self.gpu,
                render_texture_views: &render_texture_views,
                textures: &self.textures,
                materials: &self.materials,
                bind_group_layouts: &mut self.bind_group_layouts,
                meshes: &self.meshes,
                camera: &self.camera,
                frame_globals: &self.frame_globals,
                environment: &self.environment,
                lights: &self.lights,
                transforms: &self.transforms,
                instances: &self.instances,
                anti_aliasing: &self.anti_aliasing,
                shadows: &self.shadows,
                material_classify_buffers: &self.material_classify_buffers,
                material_bucket_lut: &self.material_bucket_lut,
                light_culling_buffers: &self.light_culling_buffers,
                material_edge_buffers: self.material_edge_buffers.as_ref(),
                material_edge_layout_uniform: self.material_edge_layout_uniform.as_ref(),
                extras_pool: &self.extras_pool,
                decals: self.decals.as_ref(),
                occlusion_buffers: self.occlusion_buffers.as_ref(),
                hzb_full_view: self
                    .render_passes
                    .hzb
                    .as_ref()
                    .map(|hzb| hzb.texture.view_all.clone()),
                decal_classify_buffers: self.decal_classify_buffers.as_ref(),
                compaction_buffers: self.compaction_buffers.as_ref(),
                coverage_buffers: self.coverage_buffers.as_ref(),
                features: &self.features,
                // Stage 5b-shadow: clone the prep pass's compact edge-shadow view
                // (owned, not a borrow) so this shared read doesn't conflict with
                // the `&mut self.render_passes` argument below. `None` unless prep
                // + MSAA. Bound at opaque group(0) binding 27 for cs_edge's EDGE read.
                prep_edge_shadow_view: self
                    .render_passes
                    .material_prep
                    .as_ref()
                    .and_then(|p| p.edge_shadow.as_ref())
                    .map(|b| b.sampled_view.clone()),
                opaque_mipgen: self.opaque_mipgen.as_ref(),
                opaque_mip_info,
            },
            &mut self.render_passes,
            self.picker.as_mut(),
        )?;
        // Every bind group that references the render textures is now built
        // against the current ones (and the mipgen cache was invalidated
        // above), so a rebuild reported by `views()` — performed by this
        // frame's call or by an earlier caller such as the picker's compile —
        // has been fully handled. Had anything above returned early, the flag
        // stays set and the next frame handles it again.
        self.render_textures.acknowledge_views_recreated();
        laps.lap("Prep: Bind Groups");

        // Discrete-LOD: pick a level per instance and flip mesh visibility to it
        // BEFORE `collect_renderables` reads the `!hidden` set, so this frame's
        // renderables already reflect the selection. No-op unless the `lod`
        // feature loaded chains.
        #[cfg(feature = "lod")]
        self.update_lod_selection();

        // Populate the pooled renderable lists BEFORE building the
        // RenderContext — `collect_renderables` takes `&mut self` to
        // clear-and-extend the pool's Vecs in place, while ctx holds
        // immutable references into `self`.
        self.collect_renderables()?;
        // The targets of the weighted blended meshes, on the first frame with one.
        if !self.renderables().weighted.is_empty() {
            if let Some(pass) = self.render_passes.weighted_blend.as_mut() {
                pass.ensure_targets(
                    &self.gpu,
                    &self.bind_group_layouts,
                    frame_sizes.render,
                    self.anti_aliasing.msaa_sample_count,
                )?;
            }
        }
        laps.lap("Prep: Collect Renderables");

        // Take the reused per-frame cull-path scratch out of `self` BEFORE the
        // `renderables`/`ctx` borrows below pin `&self` — it's restored at the end
        // of the frame (after those borrows release), so its two Vecs keep their
        // capacity frame-to-frame instead of churning the allocator (GC-jank).
        let mut frame_scratch = std::mem::take(&mut self.render_frame_scratch);
        frame_scratch.opaque_snapshots.clear();
        frame_scratch.occlusion_instance_bytes.clear();

        let renderables = self.renderables();

        let ctx = RenderContext {
            gpu: &self.gpu,
            command_encoder: self.gpu.create_command_encoder(Some("Rendering")),
            render_texture_views,
            logging: &self.logging,
            render_textures: &self.render_textures,
            transforms: &self.transforms,
            meshes: &self.meshes,
            materials: &self.materials,
            dynamic_materials: &self.dynamic_materials,
            extras_pool: &self.extras_pool,
            pipelines: &self.pipelines,
            instances: &self.instances,
            bind_groups: &self.bind_groups,
            render_passes: &self.render_passes,
            anti_aliasing: &self.anti_aliasing,
            post_processing: &self.post_processing,
            clear_color: &self._clear_color,
            time: self.frame_globals.snapshot().time,
            scene_spatial: &self.scene_spatial,
            material_classify_buffers: &self.material_classify_buffers,
            light_culling_buffers: &self.light_culling_buffers,
            live_punctual_count: self.lights.iter_active_punctual().count() as u32,
            live_light_count: self.lights.len() as u32,
            material_edge_buffers: self.material_edge_buffers.as_ref(),
            material_edge_layout_uniform: self.material_edge_layout_uniform.as_ref(),
            bind_group_layouts: &self.bind_group_layouts,
            camera: &self.camera,
            environment: &self.environment,
            shadows: &self.shadows,
            features: &self.features,
            compaction_buffers: self.compaction_buffers.as_ref(),
            coverage_buffers: self.coverage_buffers.as_ref(),
            // Filled in below once `collect_renderables` + the opaque
            // snapshot have produced the stats. Interior mutability
            // (Cell) so the per-pass code reads the final value through
            // an immutable `&RenderContext` without re-creating ctx.
            frame_optimizations: std::cell::Cell::new(
                crate::optimization_policy::FrameOptimizations::default(),
            ),
            render_size: frame_sizes.render,
            post_size: frame_sizes.post,
            surface_size: frame_sizes.surface,
            prep_config: &self.prep_config,
            reactive_written: std::cell::Cell::new(false),
            // GPU timestamp handle — `None` (no slots ever allocated) unless the
            // `gpu` tier is on AND the device supports timestamp queries.
            gpu_timestamps: if self.logging.gpu.enabled() {
                self.gpu_timestamps.as_ref()
            } else {
                None
            },
        };

        if let Some(ts) = ctx.gpu_timestamps {
            ts.begin_frame();
        }

        // TAA previous-frame state, frame start (03 §2.3): new / reused /
        // reset slots get prev = current, a regrown prev keeps last frame's
        // values. Recorded before any pass of the frame encoder (the uploads
        // were submitted ahead of it). Records nothing unless TAA is on.
        Self::record_motion_history(&ctx, true)?;
        // Motion-history self-check (test hook, off by default): snapshot the
        // prev regions as this frame's passes will read them.
        if let Some(check) = self.motion_check.as_ref() {
            let regions = vec![
                {
                    let (h, b) = self.transforms.motion_history_view();
                    ("transforms", crate::transforms::Transforms::BYTE_SIZE, h, b)
                },
                {
                    let (h, b) = self.meshes.skins.motion_history_view();
                    ("joint_matrices", 64, h, b)
                },
                {
                    let (h, b) = self.meshes.morphs.geometry.motion_history_view();
                    ("morph_weights", 4, h, b)
                },
                {
                    let (h, b) = self.instances.motion_history_view();
                    ("instance_transforms", 64, h, b)
                },
            ];
            check.capture(&self.gpu, &ctx.command_encoder, regions)?;
        }

        // Snapshot per-opaque-renderable info that the occlusion + indirect-
        // draw infrastructure needs after `renderables.opaque` is consumed
        // by the material-opaque pass. For each opaque mesh-renderable
        // with a world AABB:
        //   - `aabb`               → cull pass instance bounds
        //   - `mesh_meta_offset`   → compaction shader's slot identifier
        //                            (`mesh_meta_offset / 256 = slot`)
        //   - `index_count`        → drawIndirect args (static field
        //                            populated by CPU; instance_count is
        //                            GPU-populated by the compaction shader)
        //   - `instanced`          → instanced meshes stay on the legacy
        //                            `draw_indexed_with_instance_count`
        //                            path and don't get a `drawIndirect`
        //                            args entry
        // Instanced meshes stay on the legacy
        // `draw_indexed_with_instance_count` path (their `instance_index`
        // ranges would collide across meshes in the shared storage-array
        // meta lookup), so they don't need cull-pass instances or
        // IndirectDrawArgs slots — skip them here. Refilled into the reused
        // scratch (cleared above) instead of a fresh per-frame `Vec`.
        let opaque_snapshots = &mut frame_scratch.opaque_snapshots;
        opaque_snapshots.extend(renderables.opaque.iter().filter_map(|r| {
            if r.instanced {
                return None;
            }
            let aabb = r.world_aabb.clone()?;
            let meta_offset = ctx.meshes.meta.geometry_buffer_offset(r.key).ok()? as u32;
            let buffer_info = ctx.meshes.buffer_info(r.key).ok()?;
            let index_count = buffer_info.triangles.vertex_attribute_indices.count as u32;
            Some(OcclusionSnapshot {
                aabb,
                mesh_meta_offset: meta_offset,
                index_count,
            })
        }));
        let opaque_snapshots = &frame_scratch.opaque_snapshots;

        // Compute this frame's optimization decision now that we have
        // the renderable counts + opaque snapshot. The pure function
        // takes (policy, stats, prev_frame, frames_in_current_mode)
        // and emits the new `FrameOptimizations`. Tests live in
        // `crate::optimization_policy::tests`.
        let frame_opts_stats = crate::optimization_policy::FrameOptimizationStats {
            features_gpu_culling: self.features.gpu_culling,
            features_decals: self.features.decals,
            ssr_enabled: self.post_processing.ssr.enabled && self.render_passes.ssr.is_some(),
            opaque_count: renderables.opaque.len() as u32,
            non_instanced_with_aabb_count: opaque_snapshots.len() as u32,
            decals_count: self.decals.as_ref().map(|d| d.len() as u32).unwrap_or(0),
            args_ready: self
                .compaction_buffers
                .as_ref()
                .map(|cb| cb.args_ready.get())
                .unwrap_or(false),
        };
        let frame_opts = crate::optimization_policy::compute_frame_optimizations(
            &self.optimization_policy,
            &frame_opts_stats,
            &self.frame_optimizations,
            self.frames_in_current_mode,
        );
        ctx.frame_optimizations.set(frame_opts);
        // Cooldown bookkeeping uses `gpu_occlusion` as the flip
        // detector; the other derived flags follow from inputs the
        // policy doesn't gate on. Computed here while we hold the
        // pre-update prev-frame state, then applied at end of
        // `render()` (after `renderables` is dropped) so we can take
        // `&mut self` to write the renderer state.
        let next_frames_in_current_mode = if frame_opts.stable_mode(&self.frame_optimizations) {
            self.frames_in_current_mode.saturating_add(1)
        } else {
            1
        };

        // Args-buffer poisoning rule: when `gpu_occlusion` is false
        // (Off, Auto-disengaged, or capability missing) the compaction
        // pass won't run, so any `args_ready=true` from a prior frame
        // would let `mesh.rs` issue stale `drawIndirect` calls. Clear
        // the flag so a future re-enable warms up through one frame of
        // CPU geometry before drawIndirect resumes.
        if !frame_opts.gpu_occlusion {
            if let Some(compaction_buffers) = self.compaction_buffers.as_ref() {
                compaction_buffers.args_ready.set(false);
            }
        }
        laps.lap("Prep: Frame Setup");

        if let Some(hook) = hooks.and_then(|h| h.first_pass.as_ref()) {
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "FirstPass Hook", true);
                hook(&ctx)?;
            }
        }
        // GPU-written buffers with history: every write of the application's
        // is recorded by now, and nothing has drawn yet.
        self.extras_pool
            .record_history_drawn(&ctx.command_encoder)?;

        // Cluster-LOD per-cluster cut (Phase B GPU; B.2) — MUST run before the
        // geometry pass: the cut compute writes `selected`, the compaction packs
        // the compacted index stream + `drawIndexedIndirect` args, and the
        // geometry pass's cluster draw override (mesh.rs) reads them THIS frame.
        // Gated by `virtual_geometry` + a loaded cluster mesh; independent of
        // `gpu_occlusion`.
        #[cfg(feature = "lod")]
        let mut cluster_cut_kick: Option<Vec<(web_sys::GpuBuffer, u32)>> = None;
        #[cfg(feature = "lod")]
        if let Some(cluster_pass) = self.render_passes.cluster_lod.as_ref() {
            let _maybe_span_guard = crate::profiling::cpu_scope(&self.logging, "Cluster Cut", true);
            if !cluster_pass.states.is_empty() {
                if let Some(cam) = self.camera.last_matrices.as_ref() {
                    let proj_yy = cam.projection.y_axis.y.abs();
                    if proj_yy > 1e-6 {
                        if let Ok(vh) = self.lod_viewport_height() {
                            // Cut + compaction for EVERY resident cluster mesh; returns
                            // the diagnostics readback kick (first resident mesh, on
                            // cadence) for the async consumer further below.
                            cluster_cut_kick = cluster_pass.dispatch_all(
                                &ctx,
                                &self.cluster_cut_readback,
                                cam.position_world,
                                1.0 / proj_yy,
                                vh as f32,
                                self.lod_error_threshold_px,
                            )?;
                        }
                    }
                }
            }
        }

        if !forward {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Geometry RenderPass", true);

            self.render_passes
                .geometry
                .render(&ctx, renderables.opaque, false)?;
        }

        // Skip the HUD geometry pass entirely when nothing's drawn into it.
        // The pass body unconditionally opens a render pass on the same 4
        // MRT visibility targets (+ HUD depth) with `LoadOp::Load`, which
        // on a TBR mobile GPU is the worst-case antipattern: full-screen
        // tile-store of the just-written world MRTs back to off-chip RAM,
        // then immediate tile-load back in, for zero drawn pixels. At a
        // 400×800 mobile viewport the wasted bandwidth is ~40 MB per
        // frame, every frame, when HUD is empty. The same skip applies to
        // the HUD transparent + HUD line passes further below.
        // TAA: HUD meshes shaded by the opaque (visibility) path stay here
        // and are flagged fully reactive by the seed (from `hud_depth`); the
        // forward-shaded (transparent-pipeline) HUD pass moves after the
        // resolve (03 §5.4, below).
        let hud_after_taa = ctx.anti_aliasing.taa.is_some() && self.render_passes.taa.is_some();
        if !forward && !renderables.hud.is_empty() {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "HUD Geometry RenderPass", true);

            self.render_passes
                .geometry
                .render(&ctx, renderables.hud, true)?;
        }

        if let Some(hook) = hooks.and_then(|h| h.after_geometry_pass.as_ref()) {
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "AfterGeometryPass Hook", true);
                hook(&ctx)?;
            }
        }

        // GPU coverage tally — one atomicAdd per pixel into the
        // per-mesh counts buffer. Runs after the geometry passes (so
        // the full visibility buffer is populated). The
        // `copyBufferToBuffer` that primes the readback buffer is
        // recorded *only* when the prior frame's `mapAsync` has
        // resolved (single-buffered readback path — writing to a
        // pending-map buffer is a WebGPU validation error). When the
        // prior readback is still in flight we just drop this frame's
        // coverage signal; downstream consumers fall back to
        // "conservatively visible". Skipped entirely when
        // `features.coverage_lod == false`.
        let kick_coverage_readback = if let (Some(coverage_pass), Some(coverage_buffers)) = (
            self.render_passes.coverage.as_ref(),
            self.coverage_buffers.as_ref(),
        ) {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Coverage RenderPass", true);
            // Zero the per-mesh atomic counts via a recorded
            // `clear_buffer` so it runs in command order strictly before
            // the coverage compute dispatch reads + atomic-adds into
            // them. Previously this was a `queue.writeBuffer` of
            // `capacity * 4` bytes of zeros, every byte shipped across
            // the wasm↔JS boundary — moving to `clear_buffer` zeroes
            // the GPU buffer in-place with no host upload.
            coverage_buffers.reset_counts(&ctx.command_encoder);
            coverage_pass.render(&ctx)?;
            let prior_inflight = self.coverage_readback_state.lock().unwrap().inflight;
            if !prior_inflight {
                let bytes_to_copy = coverage_buffers.capacity.saturating_mul(4);
                ctx.command_encoder.copy_buffer_to_buffer(
                    &coverage_buffers.counts_buffer,
                    0,
                    &coverage_buffers.readback_buffer,
                    0,
                    bytes_to_copy,
                )?;
                true
            } else {
                false
            }
        } else {
            false
        };

        // Shadow generation pass — runs between the geometry passes
        // and light culling so the shading passes downstream sample
        // the freshly-written shadow maps. Short-circuits when there
        // are no active shadow casters.
        if self.shadows.any_active() {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Shadow Generation", true);
            crate::shadows::render_pass::record(&ctx, &self.shadows)?;
        }

        {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Light Culling RenderPass", true);

            self.render_passes.light_culling.render(&ctx)?;
        }

        // Kick the GPU light-culling overflow readback copy. Same
        // discipline as the edge-overflow readback below:
        // `copy_buffer_to_buffer` is recorded INTO the command encoder
        // so it executes strictly after the cull dispatch; the
        // `mapAsync` spawn-local lives below `submit_commands` so the
        // GPU sees the copy before the host requests the map.
        // Single-buffered via the `inflight` gate.
        let kick_froxel_overflow_readback = {
            let inflight = self.froxel_overflow_readback_state.lock().unwrap().inflight;
            if !inflight && ctx.live_punctual_count > 0 {
                ctx.command_encoder.copy_buffer_to_buffer(
                    &self.light_culling_buffers.overflow_buffer,
                    0,
                    &self.light_culling_buffers.overflow_readback_buffer,
                    0,
                    crate::render_passes::light_culling::buffers::OVERFLOW_READBACK_BYTES as u32,
                )?;
                true
            } else {
                false
            }
        };

        // The clear only shows where no opaque kernel writes: HUD pixels,
        // MSAA edge samples, and pixels of a bucket whose pipeline is not
        // built yet. With none of those this frame, every pixel is written
        // and the full-screen clear is skipped.
        let opaque_writes_every_pixel = ctx.anti_aliasing.msaa_sample_count.is_none()
            && renderables.hud.is_empty()
            && self
                .render_passes
                .material_opaque
                .writes_every_pixel(&ctx, renderables.opaque);
        if !forward && !opaque_writes_every_pixel {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Clear opaque", true);

            // Record the opaque-clear copy into the frame's "Rendering"
            // encoder (ordered ahead of the opaque pass below) instead of
            // its own encoder+submit — saves a per-frame create+submit and
            // keeps all uploads batched into a single `upload-shared`
            // flush (the mid-frame Texture-Clearer submit used to split
            // them in two).
            self.render_textures.clear_opaque(&ctx.command_encoder)?;
        }

        // Material classify: per-tile scan of the visibility buffer
        // produces the indirect-dispatch args + tile buckets the
        // opaque pipelines consume below. Runs once per frame; cheap
        // (~few hundred microseconds on a 4K viewport).
        if !forward {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Material Classify RenderPass", true);
            // Priority 3 — reset the edge-buffer header (counters +
            // indirect-args) before classify rebuilds them this frame.
            // Cheap: ~64 bytes per write at typical bucket counts.
            if let Some(edge_buffers) = ctx.material_edge_buffers {
                edge_buffers.reset_header(&self.gpu)?;
            }

            self.render_passes.material_classify.render(&ctx)?;
        }

        // Material prep (Plan B) — shared, material-independent per-pixel
        // resolve. Always `Some` (prep is unconditional); the opaque deferred
        // path reads its outputs. Dispatched between classify and opaque.
        if let Some(prep) = self.render_passes.material_prep.as_ref() {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Material Prep RenderPass", true);
            prep.render(&ctx)?;
            // Stage 5b-shadow: after the full-screen cs_prep, fill the compact
            // per-edge-sample shadow texture (MSAA only — no-op otherwise) so the
            // MSAA `cs_edge` reads it instead of inline-sampling shadow maps.
            // classify already populated edge_to_xy + edge_count this frame
            // (classify → prep → opaque ordering); concurrent edge-buffer READ is
            // safe within the frame encoder.
            prep.render_edge(&ctx)?;
            // Optional shadow-visibility denoise blur (in place on
            // prep_shadow_visibility). Gated on ShadowsConfig::denoise; runs
            // before opaque reads the buffer.
            prep.render_blur(&ctx)?;
        }

        // TAA prep-pass fallback: the deforming meshes' exact vectors over
        // the prep's rigid reconstruction (`render_passes::taa_overlay`).
        // `None` on every other path; no render pass on a frame where no
        // deforming mesh is visible.
        if let Some(overlay) = self.render_passes.taa_overlay.as_ref() {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "TAA Velocity Overlay", true);
            overlay.render(&ctx, &self.render_passes.geometry, renderables.opaque)?;
        }

        if !forward {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Material Opaque RenderPass", true);

            // Unified-edge (U2b, `docs/plans/unified-edge-shading.md`): under MSAA
            // the renderer shades through the merged `cs_shade` path (one kernel:
            // interior sample-0 → opaque_tex + edge per-sample → accumulator) +
            // the unchanged final_blend — the ONLY MSAA shading path now. The
            // legacy cs_opaque + cs_edge + skybox_primary + skybox_edge_resolve +
            // render_edge_resolve dispatch is gone (U1/U2a GPU-verified cs_shade
            // byte-identical max-diff 0). No-MSAA falls through to render()
            // (cs_opaque + skybox_primary; no edges to resolve).
            if ctx.anti_aliasing.msaa_sample_count.is_some() {
                self.render_passes
                    .material_opaque
                    .render_shade(&ctx, renderables.opaque)?;
            } else {
                self.render_passes
                    .material_opaque
                    .render(&ctx, renderables.opaque)?;
            }
        }

        // Kick the edge-overflow readback copy. `copy_buffer_to_buffer`
        // is recorded INTO the command encoder so it executes strictly
        // after the classify dispatch (and after the edge_resolve /
        // final_blend dispatches that also touched edge_data); the
        // `mapAsync` spawn-local lives below the `submit_commands`
        // call so the GPU sees the copy before the host requests the
        // map. Single-buffered (`inflight` gate) per the comment on
        // `EdgeOverflowReadbackState`.
        let kick_edge_overflow_readback = if let Some(edge_buffers) =
            self.material_edge_buffers.as_ref()
        {
            let inflight = self.edge_overflow_readback_state.lock().unwrap().inflight;
            if !inflight {
                ctx.command_encoder.copy_buffer_to_buffer(
                    &edge_buffers.data_buffer,
                    0,
                    &edge_buffers.overflow_readback_buffer,
                    0,
                    crate::render_passes::material_opaque::edge_buffers::EDGE_OVERFLOW_READBACK_BYTES,
                )?;
                true
            } else {
                false
            }
        } else {
            false
        };

        // Build the opaque RT mip chain when any visible transparent
        // material uses transmission. The transparent pass uses these
        // mips for hardware-filtered background sampling at refraction
        // points instead of a multi-tap blur. Skipped entirely on frames
        // with no transmissive material — they pay zero overhead.
        let scene_has_transmission = !forward
            && renderables
                .transparent
                .iter()
                .any(|r| self.materials.has_transmission(r.material_key()));
        if scene_has_transmission {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Opaque Mipgen", true);
            // Dispatch the opaque mip chain. The per-mip bind groups were
            // built ahead of this frame through the
            // `mark_create(OpaqueMipgen)` → `recreate` path (the early phase
            // above), so this is dispatch-only — no resource creation on the
            // per-frame path. No-op until the cache exists (mip chain
            // inactive, or the frame transmission first appears — the cache
            // lands next frame).
            //
            // Deferred-boot: the mipgen (and its cache) may be `None` between
            // a runtime material change to transmission and the next commit's
            // config ensure — that frame samples mip 0 (slightly sharper
            // refraction, never wrong data).
            if let Some(mipgen) = self.opaque_mipgen.as_ref() {
                mipgen.record(&ctx.command_encoder)?;
            }
        }

        // Under MSAA the blit is the first draw of the world transparent pass
        // when nothing has to touch the 4x colour between the two. On its own
        // it stores every sample only for that pass to load every one back,
        // two full-screen round trips to memory at 4 x 8 bytes a pixel. The
        // decal composite and a `before_transparent_pass` hook draw in passes
        // of their own, so they still need it done first.
        let blit_in_world_pass = !forward
            && ctx.anti_aliasing.msaa_sample_count == Some(4)
            && hooks
                .and_then(|h| h.before_transparent_pass.as_ref())
                .is_none()
            && !(self.render_passes.material_decal.is_some()
                && self
                    .decals
                    .as_ref()
                    .is_some_and(|decals| !decals.is_empty()));

        // Forward: there is no opaque image to copy, opaque meshes are drawn into
        // the target directly.
        if !forward && !blit_in_world_pass {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(ctx.logging, "Opaque to Transparent Blit", true);

            blit_tex(
                match &ctx.anti_aliasing.msaa_sample_count {
                    Some(sample_count) if *sample_count == 4 => {
                        &ctx.render_textures
                            .opaque_to_transparent_blit_pipeline_msaa_4
                    }
                    None => {
                        &ctx.render_textures
                            .opaque_to_transparent_blit_pipeline_no_anti_alias
                    }
                    Some(count) => {
                        return Err(AwsmError::UnsupportedMsaaCount(*count));
                    }
                },
                match &ctx.anti_aliasing.msaa_sample_count {
                    Some(sample_count) if *sample_count == 4 => {
                        &ctx.render_texture_views
                            .opaque_to_transparent_blit_bind_group_msaa_4
                    }
                    None => {
                        &ctx.render_texture_views
                            .opaque_to_transparent_blit_bind_group_no_anti_alias
                    }
                    Some(count) => {
                        return Err(AwsmError::UnsupportedMsaaCount(*count));
                    }
                },
                &ctx.render_texture_views.transparent,
                &ctx.command_encoder,
            )?;
        }

        // HZB build. Runs after opaque shading so the depth buffer
        // holds the final scene depth, but BEFORE the decal pass — the
        // decal classify uses the HZB to gate per-tile decal append.
        // Also consumed by the occlusion-cull pass below.
        //
        // Allocation gate is `features.gpu_culling` (the HZB texture
        // lives behind that Option). Per-frame engagement is
        // `frame_optimizations.hzb`, which the policy derives as
        // `gpu_occlusion || decal_hzb_gate` — so we still rebuild HZB
        // when decals are active even if mesh occlusion is disengaged
        // this frame.
        if frame_opts.hzb {
            if let Some(hzb) = self.render_passes.hzb.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "HZB RenderPass", true);
                hzb.render(&ctx)?;
            }
        }

        // Projection decals. Runs after the blit so `transparent_tex`
        // already holds the opaque shading result; the decal pass
        // overwrites the small subset of pixels its volumes cover with
        // the alpha-blended composite, leaving every other pixel as
        // the blit produced it. No-op when no decals are active or
        // MSAA is on (the v1 path doesn't have a multisampled
        // storage-binding target — see
        // `MaterialDecalRenderPass::render`). Skipped entirely when
        // `features.decals == false`.
        //
        // Order constraint: must run AFTER the HZB build above so
        // the per-tile classify reads a populated HZB. The previous
        // arrangement built HZB after the decal pass, leaving the
        // classify reading an empty/stale HZB on every frame.
        if let (Some(material_decal), Some(decals)) = (
            self.render_passes.material_decal.as_ref(),
            self.decals.as_ref(),
        ) {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(ctx.logging, "Material Decal RenderPass", true);
            // Zero the per-tile atomic counts before classify reads
            // them. Recorded into the command encoder so it runs in
            // command order strictly before the classify dispatch
            // (queue.writeBuffer wouldn't — see the matching comment
            // on the args-buffer clear in the occlusion block).
            if let Some(decal_classify_buffers) = self.decal_classify_buffers.as_ref() {
                decal_classify_buffers.reset_counts(&ctx.command_encoder);
            }
            material_decal.render(&ctx, decals)?;
        }

        // Occlusion cull. Pack the active opaque renderables' world
        // AABBs + mesh_meta_offset into the GPU instance buffer,
        // then dispatch a compute shader that frustum + HZB tests
        // each. The compaction step below atomicAdds 1 per visible
        // instance into the matching mesh's
        // `IndirectDrawArgs.instance_count`; the geometry pass under
        // `features.gpu_culling` consumes that via `drawIndirect`.
        // Skipped entirely when `features.gpu_culling == false`
        // (see `RendererFeatures` in features.rs).
        // Gate the entire cull + compaction block on the per-frame
        // policy decision. `features.gpu_culling` allocates the
        // resources; `frame_opts.gpu_occlusion` engages the work.
        // When this is `false`, the args-buffer poison above already
        // flipped `args_ready` so the geometry pass routes through the
        // CPU branch — and the cull/compaction passes are simply
        // skipped, saving the compute dispatches on small scenes.
        // (Cluster-LOD cut/compaction dispatch moved to BEFORE the geometry pass
        // so the indirect draw reads this frame's compacted stream — see above.)

        if frame_opts.gpu_occlusion {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Occlusion Cull", true);
            if let (Some(occlusion_buffers), Some(occlusion_pass)) = (
                self.occlusion_buffers.as_ref(),
                self.render_passes.occlusion.as_ref(),
            ) {
                // Pack the OcclusionInstance buffer. The compaction shader
                // now owns the full `IndirectDrawArgs` slot write — see
                // compaction.wgsl for why the previous CPU
                // `queue.writeBuffer` of args was a race against the
                // already-recorded geometry pass. Instanced meshes are
                // still uploaded (they need to be cull-tested for their
                // own bookkeeping if instancing extensions reuse this
                // buffer) but compaction skips slot writes for slots used
                // by instanced meshes via `mesh_meta_offset` lookup; in
                // the current single-instance path each non-instanced
                // mesh owns its own slot, so there's no contention.
                let occlusion_instance_count = {
                    let stride =
                        crate::render_passes::occlusion::buffers::OCCLUSION_INSTANCE_STRIDE;
                    // Reused scratch (cleared at frame start) instead of a fresh
                    // per-frame `Vec` — the packed buffer is ~48 B/mesh.
                    let bytes = &mut frame_scratch.occlusion_instance_bytes;
                    for snap in opaque_snapshots {
                        bytes.extend_from_slice(&snap.aabb.min.x.to_le_bytes());
                        bytes.extend_from_slice(&snap.aabb.min.y.to_le_bytes());
                        bytes.extend_from_slice(&snap.aabb.min.z.to_le_bytes());
                        bytes.extend_from_slice(&0u32.to_le_bytes()); // _pad0
                        bytes.extend_from_slice(&snap.aabb.max.x.to_le_bytes());
                        bytes.extend_from_slice(&snap.aabb.max.y.to_le_bytes());
                        bytes.extend_from_slice(&snap.aabb.max.z.to_le_bytes());
                        bytes.extend_from_slice(&0u32.to_le_bytes()); // _pad1
                                                                      // mesh_meta_offset — the compaction shader divides
                                                                      // by `MaterialMeshMeta` stride (256 B) to derive
                                                                      // the args-buffer slot; the geometry meta uses
                                                                      // the same alignment so this byte offset works.
                        bytes.extend_from_slice(&snap.mesh_meta_offset.to_le_bytes());
                        bytes.extend_from_slice(&0u32.to_le_bytes()); // instance_attr_base
                                                                      // index_count flows through cull → compaction so
                                                                      // the compaction shader can write the static
                                                                      // `IndirectDrawArgs.index_count` field itself.
                                                                      // (Compaction also synthesises `first_instance =
                                                                      // mesh_slot`; first_index / base_vertex stay at
                                                                      // zero from the `clear_buffer` below.)
                        bytes.extend_from_slice(&snap.index_count.to_le_bytes());
                        bytes.extend_from_slice(&0u32.to_le_bytes()); // _pad2
                    }
                    let count = (bytes.len() / stride) as u32;
                    if count > 0 {
                        occlusion_buffers.write_instances(&self.gpu, bytes.as_slice())?;
                    }
                    count
                };
                // Write the `OcclusionParams` uniform every frame so the
                // cull + compaction shaders bound their per-thread loops
                // by this frame's active count rather than the buffer's
                // capacity. Without this, tail threads in the
                // workgroup-rounded dispatch process stale instance slots
                // and double-count phantom meshes into
                // `IndirectDrawArgs.instance_count`.
                occlusion_buffers.write_params(&self.gpu, occlusion_instance_count)?;

                // Clear the IndirectDrawArgs buffer in COMMAND order so it
                // executes strictly after the geometry pass's earlier
                // `draw_indexed_indirect` reads of this same buffer and
                // strictly before the compaction shader's writes. A CPU-
                // side `queue.writeBuffer` would have raced ahead of the
                // recorded geometry pass (queue order ≠ command order),
                // zeroing the args that an in-flight drawIndirect needed
                // to read. Compaction repopulates the static fields
                // (`index_count`, `first_instance`) and atomicAdds
                // `instance_count` from this zero base; slots not touched
                // by compaction stay zero, which makes their drawIndirect
                // a 0-index, 0-instance no-op (correct for meshes that
                // dropped out of the renderable set this frame).
                if let Some(compaction_buffers) = self.compaction_buffers.as_ref() {
                    ctx.command_encoder
                        .clear_buffer(&compaction_buffers.args_buffer, None, None);
                }

                if occlusion_instance_count > 0 {
                    let _maybe_span_guard = if self.logging.cpu.sub_frame() {
                        Some(
                            tracing::span!(
                                tracing::Level::INFO,
                                "Occlusion Cull RenderPass",
                                instances = occlusion_instance_count
                            )
                            .entered(),
                        )
                    } else {
                        None
                    };
                    occlusion_pass.render(&ctx, occlusion_instance_count)?;

                    // Compact the cull's `visible_this_frame[]` into
                    // per-mesh `IndirectDrawArgs.instance_count` — the
                    // *next* frame's geometry pass `drawIndirect`
                    // consumer reads this. (The geometry pass at the
                    // top of this frame already consumed last frame's
                    // compaction result; that's the one-frame-latent
                    // visibility model documented on
                    // `CompactionBuffers::args_ready`.)
                    if let Some(compaction_pass) = self.render_passes.occlusion_compaction.as_ref()
                    {
                        let _maybe_span_guard = if self.logging.cpu.sub_frame() {
                            Some(
                                tracing::span!(
                                    tracing::Level::INFO,
                                    "Occlusion Compaction",
                                    instances = occlusion_instance_count
                                )
                                .entered(),
                            )
                        } else {
                            None
                        };
                        compaction_pass.render(&ctx, occlusion_instance_count)?;
                        // Mark the args buffer as containing a valid
                        // previous-frame visibility set for the next
                        // frame's geometry pass. The `ensure_capacity`
                        // resize earlier in this function constructs a
                        // fresh zero-initialized `CompactionBuffers`
                        // which resets this back to `false`, so a
                        // grow event correctly flips us back to the
                        // CPU path until the next compaction completes.
                        if let Some(compaction_buffers) = self.compaction_buffers.as_ref() {
                            compaction_buffers.args_ready.set(true);
                        }
                    }
                } else {
                    // Zero-instance frame: the `clear_buffer` above
                    // zeroed args, but no compaction ran to repopulate
                    // them. If `args_ready` carried `true` from a prior
                    // frame, the next frame's geometry pass would
                    // drawIndirect against the cleared (all-zero) buffer
                    // — every non-instanced AABB mesh would vanish for
                    // one frame on the way back in. Poison it now so the
                    // next frame routes through the CPU path until a
                    // real compaction lands.
                    if let Some(compaction_buffers) = self.compaction_buffers.as_ref() {
                        compaction_buffers.args_ready.set(false);
                    }
                }
            }
        }

        // Lines, then transparent meshes — after the opaque->transparent blit
        // (so depth + transparent target are populated).
        //
        // Every render pass over the scene targets is a full round trip of
        // those targets: under MSAA it loads the 4x colour and depth, stores
        // them again and resolves colour to the composite. That is the bulk
        // of what MSAA costs here, and it is paid per PASS, however little
        // the pass draws. So:
        //  - lines and transparent meshes share ONE pass (they used to be two)
        //    unless a `before_transparent_pass` hook has to draw between them;
        //  - a pass with nothing to draw is not begun — except that under
        //    MSAA one pass must run, because its resolve is what fills the
        //    composite;
        //  - the last pass to touch the 4x colour does not store it back
        //    (only its resolve is read afterwards);
        //  - the first one does not load it either, when the opaque blit could
        //    be deferred into it (`blit_in_world_pass` above).
        let msaa_on = ctx.anti_aliasing.msaa_sample_count.is_some();
        let before_hook = hooks.and_then(|h| h.before_transparent_pass.as_ref());
        // Something still draws into the 4x colour after the world pass.
        let color_read_later = hooks
            .and_then(|h| h.after_transparent_pass.as_ref())
            .is_some()
            || !renderables.hud.is_empty();
        let keep_color = !msaa_on || color_read_later;
        let lines_drawable = self.lines.has_drawable();
        // TAA: seed the reactive mask from `temporal: reactive` opaque
        // materials (03 §5.2) and from the HUD drawn with the scene (03
        // §5.4, via `hud_depth`) at the start of the world transparent pass.
        // Only when either exists.
        let hud_in_scene = !renderables.hud.is_empty();
        // 03 §5.3: SSR reflectivity adds reactivity (the seed's `ssr`
        // variant) only while SSR runs and `reactive_ssr > 0`.
        let k_ssr = ctx
            .anti_aliasing
            .taa
            .as_ref()
            .map(|taa| taa.tuning.reactive_ssr)
            // The SSR pass must exist too: `ssr.enabled` flips before the
            // lazy pass (and the opaque variants that write the reflection
            // descriptor) are built, and until then the descriptor holds
            // nothing of this frame.
            .filter(|k| {
                *k > 0.0 && ctx.post_processing.ssr.enabled && self.render_passes.ssr.is_some()
            });
        // TAA new objects (`reactive_new_objects`): `Some` only on a frame
        // where a mesh carries the flag.
        let k_new = ctx
            .anti_aliasing
            .taa
            .as_ref()
            .map(|taa| taa.tuning.reactive_new_objects)
            .filter(|k| *k > 0.0 && self.taa.new_objects_live);
        let reactive_seed = if ctx.anti_aliasing.taa.is_some()
            && (self.materials.has_temporal_reactive()
                || hud_in_scene
                || k_ssr.is_some()
                || k_new.is_some()
                // Prep-pass fallback (03 §2.4): non-rigid meshes are reactive.
                || (ctx.render_textures.formats.taa_prep_velocity(ctx.anti_aliasing) && self.meshes.meta.has_non_rigid()))
        {
            self.render_passes
                .taa
                .as_ref()
                .and_then(|taa| taa.reactive_seed.as_ref())
        } else {
            None
        };
        if forward {
            // One pass for everything: opaque front to back, the sky where
            // nothing covered it, lines, then transparent back to front. A
            // `before_transparent_pass` hook draws in passes of its own
            // between lines and transparents, so it splits the pass in two.
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Forward RenderPass", true);
            // Depth is only stored for whoever reads or tests it afterwards.
            let keep_depth = hooks.is_some()
                || !renderables.weighted.is_empty()
                || ctx.post_processing.dof
                || ctx.post_processing.atmosphere.mode != crate::post_process::AtmosphereMode::Off;
            let render_pass =
                ctx.begin_forward_pass_timed(keep_color || before_hook.is_some(), keep_depth)?;
            self.render_passes
                .material_transparent
                .draw_forward_opaque(&ctx, &render_pass, renderables.opaque)?;
            if let Some(sky) = self.render_passes.forward_sky.as_ref() {
                sky.draw(&ctx, &render_pass)?;
            }
            self.lines.draw(&ctx, &render_pass)?;
            if let Some(hook) = before_hook {
                render_pass.end();
                hook(&ctx)?;
                self.render_passes.material_transparent.render(
                    &ctx,
                    renderables.transparent,
                    false,
                    keep_color,
                )?;
            } else {
                self.render_passes.material_transparent.draw(
                    &ctx,
                    &render_pass,
                    renderables.transparent,
                )?;
                render_pass.end();
            }
        } else if let Some(hook) = before_hook {
            // The hook draws between lines and transparents in passes of its
            // own, so the seed gets a pass of its own too (first: it clears
            // the mask).
            if let Some(seed) = reactive_seed {
                let render_pass = ctx.begin_world_transparent_pass_timed(
                    Some("TAA Reactive Seed"),
                    None,
                    true,
                    false,
                    true,
                )?;
                seed.draw(&ctx, &render_pass, hud_in_scene, k_ssr, k_new)?;
                render_pass.end();
            }
            // Lines first, so the hook's overlays draw on top of them.
            if lines_drawable {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "Line RenderPass", true);
                self.lines.render(&ctx)?;
            }
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "BeforeTransparentPass Hook", true);
                hook(&ctx)?;
            }
            if msaa_on || !renderables.transparent.is_empty() {
                let _maybe_span_guard = crate::profiling::cpu_scope(
                    &self.logging,
                    "Material Transparent RenderPass",
                    true,
                );
                self.render_passes.material_transparent.render(
                    &ctx,
                    renderables.transparent,
                    false,
                    keep_color,
                )?;
            }
        } else if msaa_on
            || lines_drawable
            || !renderables.transparent.is_empty()
            || reactive_seed.is_some()
        {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Material Transparent RenderPass", true);
            let render_pass = ctx.begin_world_transparent_pass_timed(
                Some("Lines + Material Transparent Pass"),
                Some("Material Transparent"),
                keep_color,
                blit_in_world_pass,
                true,
            )?;
            if let Some(seed) = reactive_seed {
                seed.draw(&ctx, &render_pass, hud_in_scene, k_ssr, k_new)?;
            }
            self.lines.draw(&ctx, &render_pass)?;
            self.render_passes.material_transparent.draw(
                &ctx,
                &render_pass,
                renderables.transparent,
            )?;
            render_pass.end();
        }

        if !renderables.weighted.is_empty() {
            if let Some(pass) = self.render_passes.weighted_blend.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "Weighted Blend RenderPass", true);
                pass.render(&ctx, renderables.weighted, color_read_later)?;
            }
        }

        if let Some(hook) = hooks.and_then(|h| h.after_transparent_pass.as_ref()) {
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "AfterTransparentPass Hook", true);
                hook(&ctx)?;
            }
        }

        // TAA: the resolve reads the reactive mask only when a pass wrote it
        // this frame (03 §5); otherwise it holds last frame's (or nothing).
        if ctx.anti_aliasing.taa.is_some() {
            if let Some(taa) = self.render_passes.taa.as_ref() {
                taa.params
                    .set_reactive_valid(&self.gpu, ctx.reactive_written.get())?;
                if let Some(rcas) = taa.rcas.as_ref() {
                    rcas.set_reactive_valid(&self.gpu, ctx.reactive_written.get())?;
                }
            }
        }

        // HUD transparent / lit pass. Same skip-on-empty rationale as the
        // HUD geometry pass above — both attachments are LoadOp::Load on
        // the world-state textures + HUD depth, so emitting the pass
        // descriptor with zero draws still costs a full-screen tile
        // round-trip on TBR mobile GPUs.
        if !renderables.hud.is_empty() && !hud_after_taa {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "HUD RenderPass", true);

            self.render_passes
                .material_transparent
                .render(&ctx, renderables.hud, true, true)?;
        }

        // None: the MSAA resolve in the transparent pass already filled
        // composite, or (no MSAA, no decals) the transparent passes drew
        // into composite directly (render_textures.rs, transparent_is_composite).
        if let Some(bind_group) = &ctx
            .render_texture_views
            .transparent_to_composite_blit_bind_group_no_anti_alias
        {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Non-antialised composite blit", true);

            blit_tex(
                &ctx.render_textures
                    .transparent_to_composite_blit_pipeline_no_anti_alias,
                bind_group,
                &ctx.render_texture_views.composite,
                &ctx.command_encoder,
            )?;
        }

        // Screen-space reflections — runs on the RESOLVED single-sample
        // `composite` HDR (populated above by the AA-off blit, or by the MSAA
        // transparent-pass resolve), reflecting on-screen geometry via depth +
        // normals and compositing back over `composite` before bloom. Placed
        // here (not before the transparent pass) so the color source is always
        // single-sample — a compute pass can't storage-write / single-sample-
        // blit a multisampled `transparent`. Records nothing when disabled.
        if ctx.post_processing.ssr.enabled {
            // Lazy pass: enabled ⇒ `Some` (built awaited on the first enable).
            if let Some(ssr) = self.render_passes.ssr.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "SSR RenderPass", true);
                ssr.render(
                    &ctx,
                    ctx.render_texture_views.render_size.0,
                    ctx.render_texture_views.render_size.1,
                    ctx.post_processing.ssr.resolution_scale < 1.0,
                )?;
            }
        }

        // TAA resolve (03 §6): the lit, SSR-composited render-size image plus
        // history -> `taa_out` at post size, which bloom / effects / display
        // read from here on. Then this frame's depth is saved for the next
        // resolve. Records nothing while TAA is off (the pass is `None`).
        if ctx.anti_aliasing.taa.is_some() {
            if let Some(taa) = self.render_passes.taa.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "TAA RenderPass", true);
                // Depth of field before the resolve (`TaaDofOrder::
                // BeforeResolve`): `composite` blurred into the resolve's input.
                if let Some(dof_pre) = taa.dof_pre.as_ref() {
                    dof_pre.render(&ctx)?;
                }
                taa.render(&ctx)?;
                // RCAS sharpening (only while `sharpen > 0`), before the HUD
                // is drawn over the result.
                if let Some(rcas) = taa.rcas.as_ref() {
                    rcas.render(&ctx)?;
                }
            }
        }

        // Bloom with the stabilised prefilter (`TaaBloomSource::Stabilized`)
        // is recorded here, before the HUD is drawn into `taa_out`: its
        // guide is the resolved image, and a HUD in it would hide or fake
        // change under itself. (This source reads `composite`, where the HUD
        // never is; `Resolved`, which is how a HUD blooms, stays below.)
        let bloom_before_hud = ctx.post_processing.bloom
            && self.render_passes.bloom.as_ref().is_some_and(|bloom| {
                bloom
                    .stabilize
                    .as_ref()
                    .is_some_and(|stabilize| stabilize.active().is_some())
            });
        if bloom_before_hud {
            if let Some(bloom) = self.render_passes.bloom.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "Bloom RenderPass", true);
                bloom.render(
                    &ctx,
                    ctx.render_texture_views.post_size.0,
                    ctx.render_texture_views.post_size.1,
                )?;
            }
        }

        // TAA: the forward-shaded HUD after the resolve (03 §5.4): drawn
        // into `taa_out` at post size with the unjittered camera (`hud_post`
        // pipelines), so it is never accumulated and its edges do not shake.
        // (HUD meshes shaded by the opaque path were drawn with the scene and
        // are fully reactive instead; see the seed.)
        if hud_after_taa && !renderables.hud.is_empty() {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "HUD RenderPass", true);
            self.render_passes
                .material_transparent
                .render_hud_post(&ctx, renderables.hud)?;
        }

        // SMAA pre-pass — edge detection + blend-weight calculation from the
        // composite. The effects pass consumes the weights via its
        // `smaa_anti_alias` shader variant (the neighborhood-blend stage).
        if ctx.anti_aliasing.smaa {
            if let Some(smaa) = self.render_passes.smaa.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "SMAA Pre-Pass", true);
                smaa.render(&ctx)?;
            }
        }

        // Bloom mip-pyramid pass — builds a wide, soft bloom from the composite
        // into `render_texture_views.bloom`, which the effects pass then blends
        // over the scene. Only when bloom is enabled (matches the effects pass
        // gate); skipped otherwise so the pyramid dispatches cost nothing.
        if ctx.post_processing.bloom && !bloom_before_hud {
            // Lazy pass: enabled ⇒ `Some` (built awaited on the first enable).
            if let Some(bloom) = self.render_passes.bloom.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "Bloom RenderPass", true);
                bloom.render(
                    &ctx,
                    ctx.render_texture_views.post_size.0,
                    ctx.render_texture_views.post_size.1,
                )?;
            }
        }

        // Build the froxel volume before the effects pass samples it. Gated on
        // the mode, so the two dispatches cost nothing in Off / Fog.
        if ctx.post_processing.atmosphere.mode == crate::post_process::AtmosphereMode::Volumetric {
            if let Some(volumetrics) = self.render_passes.volumetrics.as_ref() {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "Volumetrics RenderPass", true);
                volumetrics.render(&ctx)?;
            }
        }

        {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Effects RenderPass", true);

            self.render_passes.effects.render(&ctx)?;
        }

        {
            let _maybe_span_guard =
                crate::profiling::cpu_scope(&self.logging, "Display RenderPass", true);

            self.render_passes.display.render(&ctx)?;
        }

        if let Some(hook) = hooks.and_then(|h| h.last_pass.as_ref()) {
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "LastPass Hook", true);
                hook(&ctx)?;
            }
        }

        // The passes and hooks above have scopes of their own.
        laps.restart();

        // Build the slot → MeshKey map now (while we still own
        // `self.meshes`) so the async readback task can route raw
        // `u32` slot counts back into the `MeshCoverage` table
        // without re-borrowing the renderer. Only collected when
        // this frame actually recorded a copy-to-readback — the
        // encoder block above gates the copy on
        // `coverage_readback_state.inflight`, so a missed copy
        // means there's nothing for the spawn_local task to read.
        //
        // Slot indexing uses the *material* meta offset (not the
        // geometry meta) because the visibility-buffer's per-pixel
        // `material_mesh_meta_offset` is what the geometry fragment
        // wrote and what the coverage compute shader divides by
        // `MATERIAL_MESH_META_BYTE_ALIGNMENT` to index the counts
        // buffer. The geometry and material meta SecondaryMaps can
        // assign different slot indices to the same `MeshKey` under
        // fragmentation, so reading `geometry_buffer_offset` here
        // would silently miss.
        let coverage_slot_map: Option<Vec<(crate::meshes::MeshKey, usize)>> =
            if kick_coverage_readback {
                Some(
                    self.meshes
                        .iter()
                        .filter_map(|(mesh_key, _)| {
                            let off = self.meshes.meta.material_buffer_offset(mesh_key).ok()?;
                            let slot = off
                                / crate::meshes::meta::material_meta::MATERIAL_MESH_META_BYTE_ALIGNMENT;
                            Some((mesh_key, slot))
                        })
                        .collect(),
                )
            } else {
                None
            };

        // TAA previous-frame state, frame end (03 §2.3): current -> prev,
        // recorded after every pass that reads either buffer (only the GPU
        // timestamp resolve follows), so next frame `prev` holds this frame's
        // values. Only buffers uploaded since the last submitted copy; nothing
        // unless TAA is on.
        Self::record_motion_history(&ctx, false)?;

        // Record `resolveQuerySet` + copy-to-readback into the frame's encoder
        // BEFORE `finish()`. No-op unless GPU timing is on and slots were used.
        let kick_gpu_timestamps = ctx
            .gpu_timestamps
            .map(|ts| ts.resolve(&ctx.command_encoder))
            .unwrap_or(false);

        self.gpu.submit_commands(&ctx.command_encoder.finish());
        // TAA previous-frame state: the copies recorded above are submitted,
        // so their pending work (fresh slots, regrow, end copy) is done.
        self.transforms.history_frame_submitted();
        self.instances.history_frame_submitted();
        self.meshes.skins.history_frame_submitted();
        self.meshes.morphs.geometry.history_frame_submitted();
        self.extras_pool.history_frame_submitted();
        if let Some(check) = self.motion_check.as_mut() {
            check.frame_submitted();
        }
        // TAA resolve: a submitted resolve flips the history parity and has
        // honoured any pending reset. A frame that failed before this point
        // redoes both.
        if self
            .render_passes
            .taa
            .as_ref()
            .is_some_and(|taa| taa.frame_submitted())
        {
            self.taa.reset_pending = false;
        }
        // Bloom's stabilised prefilter: its history's parity moves only with
        // a submitted dispatch, and a frame without one ends the history.
        if let Some(stabilize) = self
            .render_passes
            .bloom
            .as_ref()
            .and_then(|bloom| bloom.stabilize.as_ref())
        {
            stabilize.frame_submitted();
        }
        // The light-cull counts this frame recorded are now on the GPU.
        self.render_passes.light_culling.commit_submitted();
        laps.lap("Submit: Finish + Queue Submit");

        // Kick the timestamp `mapAsync` readback after submit (results land a
        // few frames later, fold into the GPU aggregator).
        if kick_gpu_timestamps {
            if let Some(ts) = ctx.gpu_timestamps {
                ts.kick_readback();
            }
        }

        // Kick the `mapAsync` readback so next frame's
        // `MeshCoverage::ingest` sees this frame's counts. Skipped
        // when a previous map hasn't yet resolved (single-buffered
        // path — under high mapping latency we lose a frame of
        // coverage rather than ringing the buffer). The
        // `coverage_buffers` here is always `Some` because
        // `kick_coverage_readback` was only set to `true` inside the
        // earlier `if let Some(coverage_buffers)` arm.
        if let (Some(slot_map), Some(coverage_buffers)) =
            (coverage_slot_map, self.coverage_buffers.as_ref())
        {
            let readback_buffer = coverage_buffers.readback_buffer.clone();
            let readback_size_bytes = coverage_buffers.capacity.saturating_mul(4);
            // This frame's render-to-output area factor (TAA upscaling).
            let area_scale = self.coverage_area_scale(&frame_sizes);
            let state = std::sync::Arc::clone(&self.coverage_readback_state);
            state.lock().unwrap().inflight = true;
            wasm_bindgen_futures::spawn_local(async move {
                let result = crate::core::buffers::extract_buffer_vec(
                    &readback_buffer,
                    Some(readback_size_bytes),
                )
                .await;
                let snapshot: Vec<(crate::meshes::MeshKey, u32)> = match result {
                    Ok(bytes) => slot_map
                        .into_iter()
                        .filter_map(|(mesh_key, slot)| {
                            let base = slot * 4;
                            if base + 4 > bytes.len() {
                                return None;
                            }
                            let count = u32::from_le_bytes(bytes[base..base + 4].try_into().ok()?);
                            let count = match area_scale {
                                Some(scale) => (count as f64 * scale).round() as u32,
                                None => count,
                            };
                            Some((mesh_key, count))
                        })
                        .collect(),
                    Err(err) => {
                        tracing::warn!("coverage readback mapAsync failed: {err:?}");
                        Vec::new()
                    }
                };
                let mut state = state.lock().unwrap();
                state.pending_snapshot = Some(snapshot);
                state.inflight = false;
            });
        }

        // One-shot Phase B cluster-cut readback verification (mirrors the
        // coverage readback shape). Logs how many clusters the GPU cut selected —
        // a sanity check vs the tested `select_cut_per_cluster` (expect non-zero
        // and < total at a normal camera distance).
        #[cfg(feature = "lod")]
        if let Some(kicks) = cluster_cut_kick {
            let state = std::sync::Arc::clone(&self.cluster_cut_readback);
            state.lock().unwrap().inflight = true;
            let mesh_count = kicks.len();
            let total_clusters: u32 = kicks.iter().map(|(_, c)| *c).sum();
            wasm_bindgen_futures::spawn_local(async move {
                // Map each resident mesh's draw_args readback and sum the drawn
                // index counts (one map per mesh; the cadence is every 30 frames so
                // the sequential awaits are cheap). A failed map drops that mesh's
                // contribution rather than aborting the whole readback.
                let mut total_index_count: u64 = 0;
                let mut ok = false;
                for (buf, _) in &kicks {
                    match crate::core::buffers::extract_buffer_vec(buf, Some(4)).await {
                        Ok(bytes) if bytes.len() >= 4 => {
                            total_index_count +=
                                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
                            ok = true;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!("cluster compaction readback mapAsync failed: {err:?}");
                        }
                    }
                }
                let mut s = state.lock().unwrap();
                if ok && s.last_value != total_index_count as i64 {
                    s.last_value = total_index_count as i64;
                    tracing::info!(
                        "cluster compaction (GPU): drawn index_count = {total_index_count} \
                         ({} tris) across {mesh_count} mesh(es) over {total_clusters} clusters \
                         [frame {}]",
                        total_index_count / 3,
                        s.frames
                    );
                }
                s.inflight = false;
            });
        }

        // Kick the MSAA edge-overflow `mapAsync` readback. Same shape
        // as the coverage readback above: the copy was recorded into
        // the command encoder before submit; this just hands control
        // to the host to map the resolved buffer when the GPU finishes.
        // Resolves a frame or two later; the next render preamble
        // ingests `pending_overflow_count` and calls
        // `set_max_edge_budget(current * 2)` if overflow > 0. The
        // `material_edge_buffers` here is always `Some` because
        // `kick_edge_overflow_readback` was only set true inside the
        // matching `if let Some(edge_buffers)` arm.
        if kick_edge_overflow_readback {
            if let Some(edge_buffers) = self.material_edge_buffers.as_ref() {
                let readback_buffer = edge_buffers.overflow_readback_buffer.clone();
                let state = std::sync::Arc::clone(&self.edge_overflow_readback_state);
                state.lock().unwrap().inflight = true;
                wasm_bindgen_futures::spawn_local(async move {
                    let result = crate::core::buffers::extract_buffer_vec(
                        &readback_buffer,
                        Some(crate::render_passes::material_opaque::edge_buffers::EDGE_OVERFLOW_READBACK_BYTES),
                    )
                    .await;
                    let snapshot: Option<(u32, u32)> = match result {
                        Ok(bytes) if bytes.len() >= 8 => {
                            let edge_count = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                            let overflow_count =
                                u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                            Some((edge_count, overflow_count))
                        }
                        Ok(_) => None,
                        Err(err) => {
                            tracing::warn!(
                                target: "awsm_renderer::edge_resolve",
                                "edge-overflow readback mapAsync failed: {err:?}",
                            );
                            None
                        }
                    };
                    let mut state = state.lock().unwrap();
                    state.pending_overflow_count = snapshot;
                    state.inflight = false;
                });
            }
        }

        // Kick the GPU light-culling `mapAsync` readback. Same shape
        // as the edge-overflow readback above.
        if kick_froxel_overflow_readback {
            let readback_buffer = self.light_culling_buffers.overflow_readback_buffer.clone();
            let state = std::sync::Arc::clone(&self.froxel_overflow_readback_state);
            state.lock().unwrap().inflight = true;
            wasm_bindgen_futures::spawn_local(async move {
                let result = crate::core::buffers::extract_buffer_vec(
                    &readback_buffer,
                    Some(
                        crate::render_passes::light_culling::buffers::OVERFLOW_READBACK_BYTES
                            as u32,
                    ),
                )
                .await;
                let snapshot: Option<u32> = match result {
                    Ok(bytes) if bytes.len() >= 4 => {
                        Some(u32::from_le_bytes(bytes[0..4].try_into().unwrap()))
                    }
                    Ok(_) => None,
                    Err(err) => {
                        tracing::warn!(
                            target: "awsm_renderer::light_culling",
                            "froxel-overflow readback mapAsync failed: {err:?}",
                        );
                        None
                    }
                };
                let mut state = state.lock().unwrap();
                state.pending_overflow_count = snapshot;
                state.inflight = false;
            });
        }
        laps.lap("Submit: Readback Kicks");

        if let Some(hook) = hooks.and_then(|h| h.post_render.as_ref()) {
            {
                let _maybe_span_guard =
                    crate::profiling::cpu_scope(&self.logging, "PostRender Hook", true);
                hook(self)?;
            }
        }

        // Commit the deferred optimization-policy bookkeeping. We
        // couldn't write these earlier because `renderables` held a
        // borrow on `&self` through the rest of the render flow.
        self.frame_optimizations = frame_opts;
        self.frames_in_current_mode = next_frames_in_current_mode;
        // Restore the cull-path scratch (its Vecs keep their capacity for next
        // frame). The `renderables`/`ctx` borrows have released by here, so `self`
        // is mutable again. On the rare fatal early-returns above (unsupported
        // MSAA) the scratch is dropped instead — harmless, it just re-allocates.
        self.render_frame_scratch = frame_scratch;

        Ok(())
    }

    /// Auto-drive step 1 (sync, non-blocking) for HUD transparent
    /// pipelines. When a HUD mesh exists and the resolve signature
    /// (texture-pool array/sampler counts × MSAA × HUD revision) has
    /// changed since the last completed resolve, (re)resolve every
    /// `mesh.hud` mesh's transparent pipeline variant:
    ///
    ///  1. Issue the per-mesh transparent shaders synchronously
    ///     (skip-validate — errors resurface as pipeline-creation
    ///     rejections), so the cache keys can be built without awaiting.
    ///  2. Build the per-mesh pipeline cache keys (now a sync cache hit
    ///     via `now_or_never`).
    ///  3. Install already-cached variants immediately; for genuine
    ///     misses, issue the `createRenderPipelineAsync` promises and
    ///     stash them for [`Self::poll_hud_resolve`] to install.
    ///
    /// Early-outs to a single bool check when no HUD mesh has ever been
    /// inserted (`has_seen_hud`), so non-HUD builds pay nothing. Skips
    /// while a previous resolve is still in flight (one batch at a time).
    fn kick_hud_resolve(&mut self) -> Result<()> {
        use crate::pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelines};
        use crate::render_passes::material_transparent::pipeline::{
            MaterialTransparentPipelines, MeshPipeline, TransparentMeshPipelineRequest,
        };
        use crate::render_passes::weighted_blend::render_pass::is_weighted;
        use crate::shaders::ShaderCacheKey;
        use futures::FutureExt;
        use std::collections::HashMap;

        if self.hud_resolve.inflight.is_some() {
            return Ok(());
        }

        // World transparents are normally resolved on the scene-load path
        // (`prewarm_pipelines` inside `commit_load`) — but a mesh that
        // BECOMES transparency-pass after the last commit (a custom
        // material's alpha mode flipped to Blend and the mesh
        // re-materialized, a live material-key swap, …) has no pipeline
        // key and used to draw through the fallback stock transparent,
        // silently ignoring a dynamic material's authored WGSL. Count the
        // unkeyed transparent meshes into the resolve signature so this
        // per-frame reconcile picks them up the frame they appear.
        let unkeyed_world = self
            .meshes
            .iter()
            .filter(|(mesh_key, mesh)| {
                !mesh.hud
                    && self.materials.wants_forward_pipeline(mesh.material_key)
                    // Added, and waiting for its commit to give it geometry.
                    && self.meshes.resource_key(*mesh_key).is_ok()
                    && !self.hud_resolve.broken.contains(mesh_key)
                    && self
                        .render_passes
                        .material_transparent
                        .pipelines
                        .wants_pipeline(
                            *mesh_key,
                            self.materials.is_weighted_blended(mesh.material_key),
                        )
            })
            .count();
        if !self.meshes.has_seen_hud() && unkeyed_world == 0 {
            // Nothing is missing: the next mesh that is counts anew, even if it
            // is again a single one.
            self.hud_resolve.last_sig = None;
            return Ok(());
        }

        let bind_groups = &self.render_passes.material_transparent.bind_groups;
        let sig = HudResolveSig {
            // Both counts are the PADDED TIER values (see
            // `pool_binding_tier`) stored on the bind groups, so the
            // fingerprint only changes at tier crossings.
            pool_arrays_len: bind_groups.texture_pool_arrays_len,
            pool_samplers_len: bind_groups.texture_pool_samplers_len as usize,
            msaa: self.anti_aliasing.msaa_sample_count,
            hud_revision: self.meshes.hud_revision(),
            unkeyed_world,
        };
        if self.hud_resolve.last_sig == Some(sig) {
            return Ok(());
        }

        // Collect the HUD meshes + any world transparent still missing its
        // pipeline key (see `unkeyed_world` above).
        let mut requests: Vec<TransparentMeshPipelineRequest> = Vec::new();
        for (mesh_key, mesh) in self.meshes.iter() {
            let unkeyed = self
                .render_passes
                .material_transparent
                .pipelines
                .wants_pipeline(
                    mesh_key,
                    !mesh.hud && self.materials.is_weighted_blended(mesh.material_key),
                );
            if !mesh.hud && !unkeyed {
                continue;
            }
            if self.hud_resolve.broken.contains(&mesh_key) {
                continue;
            }
            requests.extend(TransparentMeshPipelineRequest::new(
                &self.meshes,
                &self.materials,
                &self.dynamic_materials,
                mesh_key,
                mesh,
            )?);
        }
        if requests.is_empty() {
            self.hud_resolve.last_sig = Some(sig);
            return Ok(());
        }

        // Step 1: issue the shaders synchronously (skip validate).
        let shader_cache_keys = MaterialTransparentPipelines::shader_cache_keys_for_requests(
            &requests,
            bind_groups,
            &self.anti_aliasing,
            &self.features,
        );
        self.shaders.ensure_keys_sync_skip_validate(
            &self.gpu,
            shader_cache_keys.into_iter().map(ShaderCacheKey::from),
        )?;

        // Step 2: build per-mesh pipeline cache keys. Every `get_key`
        // inside is a cache hit (shaders just issued above), so the
        // future resolves in a single `now_or_never` poll. If it
        // somehow doesn't (a shader cache miss slipped through), bail
        // without updating `last_sig` so the next frame retries — never
        // block or error on the render path.
        let cache_keys: Vec<RenderPipelineCacheKey> = match self
            .render_passes
            .material_transparent
            .pipelines
            .pipeline_cache_keys_for_requests(
                &self.gpu,
                &requests,
                &mut self.shaders,
                &self.render_passes.material_transparent.bind_groups,
                &self.anti_aliasing,
                &self.render_textures.formats,
                &self.features,
            )
            .now_or_never()
        {
            Some(result) => result?,
            None => return Ok(()),
        };

        let mesh_keys: Vec<crate::meshes::MeshKey> = requests.iter().map(|r| r.mesh_key).collect();
        drop(requests);

        // Step 3: split cache hits (install now) from misses (compile).
        // Misses are deduped by cache key — many HUD meshes share one.
        let mut hit_mesh_keys: Vec<crate::meshes::MeshKey> = Vec::new();
        let mut hit_pipelines: Vec<MeshPipeline> = Vec::new();
        let mut unique_miss_keys: Vec<RenderPipelineCacheKey> = Vec::new();
        let mut miss_mesh_keys: Vec<Vec<crate::meshes::MeshKey>> = Vec::new();
        let mut idx_for_key: HashMap<RenderPipelineCacheKey, usize> = HashMap::new();
        for (mesh_key, cache_key) in mesh_keys.into_iter().zip(cache_keys) {
            if let Some(pipeline_key) = self.pipelines.render.get_cached_key(&cache_key) {
                hit_mesh_keys.push(mesh_key);
                hit_pipelines.push(MeshPipeline {
                    key: pipeline_key,
                    weighted: is_weighted(&cache_key),
                });
            } else if let Some(&u) = idx_for_key.get(&cache_key) {
                miss_mesh_keys[u].push(mesh_key);
            } else {
                let u = unique_miss_keys.len();
                idx_for_key.insert(cache_key.clone(), u);
                unique_miss_keys.push(cache_key);
                miss_mesh_keys.push(vec![mesh_key]);
            }
        }

        if !hit_mesh_keys.is_empty() {
            self.render_passes
                .material_transparent
                .pipelines
                .install_per_mesh_keys(hit_mesh_keys, hit_pipelines);
        }

        if unique_miss_keys.is_empty() {
            // Everything was cache-hit — fully resolved this frame.
            self.hud_resolve.last_sig = Some(sig);
            return Ok(());
        }

        let mut prepped = RenderPipelines::ensure_keys_prepare(
            &self.gpu,
            &self.shaders,
            &self.pipeline_layouts,
            unique_miss_keys,
        )?;
        let promises = std::mem::take(&mut prepped.promises);
        let joined = Box::pin(futures::future::join_all(promises));
        self.hud_resolve.inflight = Some(HudResolveInflight {
            prep: prepped.prep,
            joined,
            miss_mesh_keys,
            sig,
        });
        Ok(())
    }

    /// Auto-drive step 2 (sync, non-blocking) for HUD transparent
    /// pipelines: poll the in-flight compile once with a no-op waker.
    /// Once every `createRenderPipelineAsync` promise resolves, install
    /// the pipelines into the cross-pass pool and fan each resolved key
    /// out to the HUD meshes that requested it. No-op when nothing is in
    /// flight.
    fn poll_hud_resolve(&mut self) -> Result<()> {
        use crate::render_passes::{
            material_transparent::pipeline::MeshPipeline, weighted_blend::render_pass::is_weighted,
        };

        use futures::FutureExt;

        let ready = match self.hud_resolve.inflight.as_mut() {
            Some(inflight) => inflight.joined.as_mut().now_or_never(),
            None => return Ok(()),
        };
        let Some(results) = ready else {
            return Ok(());
        };
        let inflight = self
            .hud_resolve
            .inflight
            .take()
            .expect("inflight present (just polled Some)");

        let HudResolveInflight {
            mut prep,
            mut miss_mesh_keys,
            sig,
            ..
        } = inflight;
        let mut results = results;
        let forward = self.features.opaque_path.is_forward();
        if forward {
            // One broken material (a custom one, usually) costs its own meshes,
            // not the frame and not the rest of the batch. They are not tried
            // again until they change. Every input of this batch was a unique
            // miss, so inputs, results and mesh lists are parallel.
            let failed: Vec<bool> = results.iter().map(|result| result.is_err()).collect();
            if failed.contains(&true) {
                for ((result, mesh_keys), failed) in
                    results.iter().zip(&miss_mesh_keys).zip(&failed)
                {
                    if let (true, Err(err)) = (*failed, result) {
                        tracing::error!(
                            "a material does not compile, its meshes are not drawn: {err:?}"
                        );
                        self.hud_resolve.broken.extend(mesh_keys);
                    }
                }
                fn keep<T>(list: &mut Vec<T>, failed: &[bool]) {
                    let mut failed = failed.iter();
                    list.retain(|_| !failed.next().copied().unwrap_or(false));
                }
                keep(&mut results, &failed);
                keep(&mut miss_mesh_keys, &failed);
                keep(&mut prep.inputs, &failed);
                prep.slot = vec![None; results.len()];
                prep.pending_input_indices = (0..results.len()).collect();
                prep.pending_targets = (0..results.len()).map(|i| vec![i]).collect();
            }
        }

        // Resolved keys come back in `unique_miss_keys` (== prep input)
        // order, which is parallel to `miss_mesh_keys`.
        let weighted: Vec<bool> = prep.inputs.iter().map(is_weighted).collect();
        let resolved = self.pipelines.render.ensure_keys_install(prep, results)?;
        let resolved = resolved
            .into_iter()
            .zip(weighted)
            .map(|(key, weighted)| MeshPipeline { key, weighted });
        for (mesh_keys, pipeline) in miss_mesh_keys.into_iter().zip(resolved) {
            let count = mesh_keys.len();
            self.render_passes
                .material_transparent
                .pipelines
                .install_per_mesh_keys(mesh_keys, std::iter::repeat_n(pipeline, count));
        }
        // Forward path: a mesh added while this batch compiled leaves the same
        // count of missing pipelines behind, so look again.
        self.hud_resolve.last_sig = (!forward).then_some(sig);
        Ok(())
    }
}

/// Resolve-signature for the HUD transparent pipeline auto-drive. A
/// change in any axis means previously-resolved HUD pipeline variants
/// are stale: the texture-pool array/sampler counts and MSAA sample
/// count are baked into the transparent shader + pipeline cache keys,
/// and `hud_revision` bumps when a new HUD mesh appears.
#[derive(Clone, Copy, PartialEq, Eq)]
struct HudResolveSig {
    pool_arrays_len: u32,
    pool_samplers_len: usize,
    msaa: Option<u32>,
    hud_revision: u64,
    /// World (non-HUD) transparency-pass meshes with NO transparent
    /// pipeline key yet — meshes that became transparent after the last
    /// scene-load resolve. Non-zero forces a resolve pass; keying them
    /// drops it back to zero (a new, settled signature).
    unkeyed_world: usize,
}

/// In-flight HUD transparent pipeline compile, held between
/// [`AwsmRenderer::kick_hud_resolve`] issuing the
/// `createRenderPipelineAsync` promises and
/// [`AwsmRenderer::poll_hud_resolve`] installing them. The `joined`
/// future is `'static` (it only awaits the GPU promises), so the
/// borrow-free issue / poll / install split mirrors the line + material
/// schedulers.
struct HudResolveInflight {
    prep: crate::pipelines::render_pipeline::RenderPipelinesPrep,
    #[allow(clippy::type_complexity)]
    joined: std::pin::Pin<
        Box<
            dyn std::future::Future<
                Output = Vec<
                    std::result::Result<web_sys::GpuRenderPipeline, wasm_bindgen::JsValue>,
                >,
            >,
        >,
    >,
    /// Per-unique-miss (parallel to the prep inputs) list of HUD mesh
    /// keys whose pipeline key should be set to that resolved variant.
    miss_mesh_keys: Vec<Vec<crate::meshes::MeshKey>>,
    /// The signature this batch resolves; written to `last_sig` on
    /// install so a sig change *during* the compile re-triggers.
    sig: HudResolveSig,
}

/// Auto-drive state for HUD transparent pipeline resolution. `Default`
/// is the zero-cost idle state held by every renderer (including those
/// that never use HUD).
#[derive(Default)]
pub(crate) struct HudResolveState {
    last_sig: Option<HudResolveSig>,
    inflight: Option<HudResolveInflight>,
    /// Forward path: meshes whose pipeline doesn't compile. Left out until
    /// something about them changes.
    broken: std::collections::HashSet<crate::meshes::MeshKey>,
}

impl HudResolveState {
    /// The pipelines are about to be made again for all meshes (another MSAA
    /// mode, a grown texture pool): whatever is still compiling is for the old
    /// state. It is kept in the cache but given to no mesh.
    pub(crate) fn forget_all(&mut self) {
        if let Some(inflight) = self.inflight.as_mut() {
            inflight.miss_mesh_keys.iter_mut().for_each(Vec::clear);
        }
        self.broken.clear();
        self.last_sig = None;
    }

    /// A mesh's pipeline was dropped (`AwsmRenderer::drop_forward_pipeline`): a
    /// compile that is still running for it is for what it used to be, and it
    /// needs another.
    pub(crate) fn forget(&mut self, mesh_key: crate::meshes::MeshKey) {
        if let Some(inflight) = self.inflight.as_mut() {
            for mesh_keys in &mut inflight.miss_mesh_keys {
                mesh_keys.retain(|key| *key != mesh_key);
            }
        }
        self.broken.remove(&mesh_key);
        self.last_sig = None;
    }
}

impl AwsmRenderer {
    /// TAA test hook: turn the motion-history self-check on or off. While on,
    /// every rendered frame (with TAA on) snapshots the previous-frame regions
    /// its passes read (a GPU copy into a mappable buffer, after the
    /// frame-start fix-ups) and the CPU mirrors of the current buffers; see
    /// [`Self::debug_verify_motion_history`]. Debug only: it allocates and
    /// copies every frame. Off (the default) costs nothing.
    pub fn set_debug_motion_history_check(&mut self, on: bool) {
        self.motion_check = on.then(crate::buffer::history::MotionHistoryDebug::default);
    }

    /// TAA test hook: verify the LAST rendered frame's previous-frame state
    /// byte for byte. Per region (transforms, joint matrices, morph weights,
    /// instance transforms): what the frame's shaders read as "previous" must
    /// equal the previous rendered frame's current contents, except in the
    /// ranges the frame marked fresh (new / reused / reset slots), which must
    /// equal this frame's current contents. Call after `render()` with the
    /// check on; the first frame after enabling has no previous snapshot
    /// (`previous_available == false`, only the fresh ranges are compared).
    /// The comparison runs on the mapped readback, so drop the renderer
    /// borrow before awaiting.
    pub fn debug_verify_motion_history(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<crate::buffer::history::MotionHistoryCheck>>>,
    > {
        let fut = self.motion_check.as_ref().map(|check| check.verify());
        Box::pin(async move {
            let fut = fut.ok_or_else(|| {
                AwsmError::from(
                    crate::render_textures::AwsmRenderTextureError::DebugReadback(
                        "motion-history check is off (set_debug_motion_history_check(true))"
                            .to_string(),
                    ),
                )
            })?;
            fut.await.map_err(|e| {
                AwsmError::from(crate::render_textures::AwsmRenderTextureError::DebugReadback(e))
            })
        })
    }

    /// Records TAA's previous-frame copies into the frame encoder: the
    /// frame-start fix-ups (`start == true`) or the end-of-frame
    /// `current -> prev` copies. Every owner records nothing while its history
    /// is off (TAA off).
    fn record_motion_history(ctx: &RenderContext, start: bool) -> Result<()> {
        let encoder = &ctx.command_encoder;
        if start {
            ctx.transforms.record_history_frame_start(encoder)?;
            ctx.instances.record_history_frame_start(encoder)?;
            ctx.meshes.skins.record_history_frame_start(encoder)?;
            ctx.meshes
                .morphs
                .geometry
                .record_history_frame_start(encoder)?;
        } else {
            ctx.extras_pool.record_history_frame_end(encoder)?;
            ctx.transforms.record_history_frame_end(encoder)?;
            ctx.instances.record_history_frame_end(encoder)?;
            ctx.meshes.skins.record_history_frame_end(encoder)?;
            ctx.meshes
                .morphs
                .geometry
                .record_history_frame_end(encoder)?;
        }
        Ok(())
    }
}

/// Context passed to render passes during a frame.
pub struct RenderContext<'a> {
    pub gpu: &'a AwsmRendererWebGpu,
    pub command_encoder: CommandEncoder,
    pub render_texture_views: RenderTextureViews,
    pub logging: &'a AwsmRendererLogging,
    pub render_textures: &'a RenderTextures,
    pub transforms: &'a Transforms,
    pub meshes: &'a Meshes,
    pub pipelines: &'a Pipelines,
    pub materials: &'a Materials,
    /// Runtime-registered dynamic-material registry. Read by the
    /// material_opaque dispatch loop to iterate the same bucket list
    /// (first-party + dynamic) the classify shader was compiled
    /// against. See [`crate::dynamic_materials`].
    pub dynamic_materials: &'a crate::dynamic_materials::DynamicMaterials,
    pub(crate) extras_pool: &'a crate::dynamic_materials::extras_pool::ExtrasPool,
    pub instances: &'a Instances,
    pub bind_groups: &'a BindGroups,
    pub render_passes: &'a RenderPasses,
    pub anti_aliasing: &'a AntiAliasing,
    pub post_processing: &'a PostProcessing,
    pub clear_color: &'a Color,
    /// This frame's time in seconds, the one materials see in
    /// `frame_globals.time`.
    pub time: f32,
    /// Renderer-owned spatial index. Per-pass culling (camera + shadow)
    /// descends through this instead of walking `meshes` linearly.
    pub scene_spatial: &'a SceneSpatial,
    /// Classify-pass output. The opaque material pass uses this
    /// buffer both as a storage binding (for the per-bucket tile
    /// lookup) and as the indirect-args source for
    /// `dispatchWorkgroupsIndirect`.
    pub material_classify_buffers:
        &'a crate::render_passes::material_classify::buffers::ClassifyBuffers,
    /// GPU light-culling froxel buffers. The cull pass writes the
    /// per-froxel `(count, indices)`; the transparent + opaque-
    /// oversized shaders read it back at shading time.
    pub light_culling_buffers: &'a crate::render_passes::light_culling::LightCullingBuffers,
    /// Number of live punctual lights this frame — same value the
    /// cull and shading shaders see in `lights_info.data.x`. Used to
    /// gate the overflow readback (only punctuals can overflow a froxel).
    pub live_punctual_count: u32,
    /// Total live light count this frame (punctual + directional) —
    /// matches `lights_info.n_lights`. The froxel consumers walk the
    /// per-froxel slices whenever `n_lights > 0`, so the cull pass
    /// (sole writer/clearer of those counts) must run whenever this is
    /// non-zero; it may only skip when there are no lights at all.
    pub live_light_count: u32,
    /// Priority-3 MSAA edge-resolve composite buffer. `Some` only
    /// when MSAA is on (no edges to resolve under single-sample).
    /// Bound read-write by classify (slot 4 of group(0)) and by the
    /// per-shader edge_resolve / skybox_edge / final_blend pipelines.
    pub material_edge_buffers:
        Option<&'a crate::render_passes::material_opaque::edge_buffers::MaterialEdgeBuffers>,
    /// `EdgeBufferLayout` uniform companion. Same `Some` discipline.
    pub material_edge_layout_uniform: Option<&'a web_sys::GpuBuffer>,
    /// Bind-group-layout cache. Used by passes that build their own
    /// runtime bind groups inside `render()` (e.g. material-opaque's
    /// edge-resolve helpers).
    pub bind_group_layouts: &'a crate::bind_group_layout::BindGroupLayouts,
    /// Camera buffer — bound directly by the skybox edge-resolve
    /// pipeline. The primary opaque + main shading binds this through
    /// the opaque bind groups; the edge-resolve flow's standalone
    /// skybox shader needs it on its own group.
    pub camera: &'a crate::camera::CameraBuffer,
    /// Scene environment (skybox texture + sampler). Read by the
    /// skybox edge-resolve pipeline's standalone bind group.
    pub environment: &'a crate::environment::Environment,
    /// Shadow subsystem. Read by the edge-resolve flow to build the
    /// per-frame extended-shadows bind group (the 10 shadow resources
    /// plus the 2 edge-resolve resources, all bound at group(3) of the
    /// edge_resolve pipeline layout). Mirrors `BindGroupRecreateContext`
    /// for parity with the opaque-pass shadow bind-group construction.
    pub shadows: &'a crate::shadows::Shadows,
    /// Active feature gates. Read by the geometry pass to fork
    /// between `drawIndirect` (under `gpu_culling`) and the legacy
    /// CPU-recorded `draw_indexed_*` loop.
    pub features: &'a crate::features::RendererFeatures,
    /// GPU compaction `IndirectDrawArgs` buffer. `Some` only when
    /// `features.gpu_culling` is on. The geometry pass reads it as
    /// the indirect-args source for `drawIndirect`.
    pub compaction_buffers:
        Option<&'a crate::render_passes::occlusion::compaction::CompactionBuffers>,
    /// GPU mesh-pixel-coverage producer buffers. `Some` only when
    /// `features.coverage_lod` is on. The coverage render pass + the
    /// per-frame `copyBufferToBuffer` into the readback buffer both
    /// reach through this field.
    pub coverage_buffers: Option<&'a crate::render_passes::coverage::buffers::CoverageBuffers>,
    /// Per-frame derived flags from
    /// [`crate::optimization_policy::compute_frame_optimizations`].
    /// `Cell` because the values aren't known until after
    /// `collect_renderables` + the opaque snapshot have run, but
    /// `RenderContext` itself is constructed before that — pass-level
    /// code reads via `.get()`. Call sites consult this rather than
    /// `features` for runtime branching: `features.gpu_culling = true`
    /// means "the HZB/cull/compaction infrastructure exists,"
    /// `frame_optimizations.get().gpu_occlusion = true` means "run it
    /// this frame."
    pub frame_optimizations: std::cell::Cell<crate::optimization_policy::FrameOptimizations>,
    /// GPU timestamp handle for this frame. `None` when GPU timing is off or
    /// unsupported — passes then attach no `timestampWrites`. See
    /// [`crate::profiling::GpuTimestamps`].
    pub gpu_timestamps: Option<&'a crate::profiling::GpuTimestamps>,
    /// Scene resolution for this frame (`AwsmRenderer::render_size`), equal
    /// to `render_texture_views.render_size`. The three sizes below are
    /// snapped once at the top of `render()` and stable for the whole frame;
    /// use them instead of `gpu.current_context_texture_size()` (a wasm↔JS
    /// hop per call).
    pub render_size: (u32, u32),
    /// Post-processing resolution for this frame (`AwsmRenderer::post_size`),
    /// equal to `render_texture_views.post_size`. Equal to `render_size`
    /// without TAA.
    pub post_size: (u32, u32),
    /// The raw swap-chain `(width, height)`. Only the display pass
    /// (downsample ratio, colour attachment) should need it.
    pub surface_size: (u32, u32),
    /// Plan B shared-prep config. Inert today — the prep pass is dispatched
    /// only when `render_passes.material_prep` is `Some` (i.e. when this is
    /// enabled). Threaded through so later stages can branch shading on it.
    pub prep_config: &'a crate::render_passes::material_prep::PrepPassConfig,
    /// TAA: a pass this frame attached the reactive mask (the first one
    /// clears it, later ones load). Read after the transparent passes to tell
    /// the resolve whether the mask is valid. Always `false` without TAA.
    pub reactive_written: std::cell::Cell<bool>,
}

impl<'a> RenderContext<'a> {
    /// Where to write a GPU-written buffer from the `first_pass` hook: see
    /// [`AwsmRenderer::gpu_written_buffer`]. Later hooks are too late, part of
    /// the frame has read it already.
    pub fn gpu_written_buffer(
        &self,
        key: awsm_renderer_core::keys::GpuWrittenBufferKey,
    ) -> Option<crate::dynamic_materials::extras_pool::GpuWrittenBuffer<'a>> {
        self.extras_pool.gpu_written(key)
    }

    /// Live punctual-light count this frame. The cull pass + shading
    /// shaders both read this via `lights_info.data.x`; the cull pass's
    /// `render()` consults this CPU mirror to skip the dispatch when
    /// zero (typical for skybox-only / directional-only scenes).
    pub fn live_punctual_light_count(&self) -> u32 {
        self.live_punctual_count
    }

    /// Total live light count this frame (matches `lights_info.n_lights`).
    /// The cull pass uses this to decide whether it may skip entirely:
    /// the froxel consumers only walk per-froxel slices when
    /// `n_lights > 0`, so the cull (sole writer/clearer of those counts)
    /// must run whenever any light exists.
    pub fn live_light_count(&self) -> u32 {
        self.live_light_count
    }

    /// Begins a visibility-buffer extension pass for world-space opaque geometry.
    ///
    /// This pass loads the existing visibility attachments and world depth, allowing custom hooks
    /// to append opaque geometry before light culling/material-opaque shading.
    ///
    /// **TAA:** the pass has the same four visibility attachments in every AA
    /// mode; it does not include TAA's motion-vector target. Geometry a hook
    /// draws here therefore writes no motion vector: its pixels keep the
    /// vector of whatever the main geometry pass drew there (zero over sky).
    /// That is right for geometry that does not move on screen and wrong for
    /// anything that does, which then ghosts under TAA.
    ///
    /// Fails on the forward path, which has no visibility buffer.
    pub fn begin_world_geometry_extension_pass(
        &'a self,
        label: Option<&'a str>,
    ) -> Result<RenderPassEncoder> {
        if self.features.opaque_path.is_forward() {
            return Err(AwsmError::ForwardUnsupported(
                "begin_world_geometry_extension_pass",
            ));
        }
        self.command_encoder
            .begin_render_pass(
                &RenderPassDescriptor {
                    label,
                    color_attachments: vec![
                        ColorAttachment::new(
                            &self.render_texture_views.visibility_data,
                            LoadOp::Load,
                            StoreOp::Store,
                        ),
                        ColorAttachment::new(
                            &self.render_texture_views.barycentric,
                            LoadOp::Load,
                            StoreOp::Store,
                        ),
                        ColorAttachment::new(
                            &self.render_texture_views.normal_tangent,
                            LoadOp::Load,
                            StoreOp::Store,
                        ),
                        ColorAttachment::new(
                            &self.render_texture_views.barycentric_derivatives,
                            LoadOp::Load,
                            StoreOp::Store,
                        ),
                    ],
                    depth_stencil_attachment: Some(
                        DepthStencilAttachment::new(&self.render_texture_views.depth)
                            .with_depth_load_op(LoadOp::Load)
                            .with_depth_store_op(StoreOp::Store),
                    ),
                    ..Default::default()
                }
                .into(),
            )
            .map_err(Into::into)
    }

    /// Begins a world-space transparent effect pass that targets the transparent color buffer and
    /// shared scene depth.
    ///
    /// Under TAA the pass has no reactive-mask attachment: what a hook draws
    /// here is accumulated like opaque colour. A hook drawing content that
    /// moves without motion vectors (particles, overlays) should keep it
    /// small or draw it after the frame.
    pub fn begin_world_transparent_pass(
        &'a self,
        label: Option<&'a str>,
    ) -> Result<RenderPassEncoder> {
        self.begin_world_transparent_pass_timed(label, None, true, false, false)
    }

    /// [`Self::begin_world_transparent_pass`] that also attaches a GPU
    /// timestamp pair named `timing` (when GPU timing is on) — the renderer's
    /// own transparent passes use this so `?gputime` and the frame span see them.
    ///
    /// `keep_color`: store the colour attachment for a later pass to load.
    /// Under MSAA the attachment is the 4x target and every pass resolves it
    /// to the composite; when nothing draws into it afterwards this frame,
    /// pass `false` and the 4x samples are discarded after the resolve
    /// instead of written back — a full-screen 4x store saved. Ignored
    /// without MSAA (there the attachment IS the image: composite itself, or
    /// with decals the `transparent` target a later blit copies to composite).
    ///
    /// `starts_from_opaque` (MSAA 4x only): the opaque image was not blitted
    /// into the colour attachment, so the pass clears it instead of loading it
    /// and draws that blit before anything else.
    ///
    /// `reactive`: attach the TAA reactive mask as colour target 1 (when TAA
    /// is on; ignored otherwise). Every pipeline drawn in the pass must then
    /// write it (the renderer's own transparent and line pipelines do under
    /// TAA). The first such pass of the frame clears it.
    pub(crate) fn begin_world_transparent_pass_timed(
        &'a self,
        label: Option<&'a str>,
        timing: Option<&'static str>,
        keep_color: bool,
        starts_from_opaque: bool,
        reactive: bool,
    ) -> Result<RenderPassEncoder> {
        let msaa_on = self.anti_aliasing.msaa_sample_count.is_some();
        let mut color_attachment = ColorAttachment::new(
            &self.render_texture_views.transparent,
            if starts_from_opaque {
                LoadOp::Clear
            } else {
                LoadOp::Load
            },
            if msaa_on && !keep_color {
                StoreOp::Discard
            } else {
                StoreOp::Store
            },
        );

        if msaa_on {
            color_attachment =
                color_attachment.with_resolve_target(&self.render_texture_views.composite);
        }
        let mut color_attachments = vec![color_attachment];
        if reactive {
            color_attachments.extend(self.reactive_attachment());
        }

        let render_pass = self.command_encoder.begin_render_pass(
            &RenderPassDescriptor {
                label,
                color_attachments,
                depth_stencil_attachment: Some(
                    DepthStencilAttachment::new(&self.render_texture_views.depth)
                        .with_depth_load_op(LoadOp::Load)
                        .with_depth_store_op(StoreOp::Store),
                ),
                timestamp_writes: timing
                    .and_then(|name| self.gpu_timestamps.and_then(|t| t.writes_for(name))),
                ..Default::default()
            }
            .into(),
        )?;
        if starts_from_opaque {
            blit_draw(
                &self
                    .render_textures
                    .opaque_to_transparent_in_pass_blit_pipeline_msaa_4,
                &self
                    .render_texture_views
                    .opaque_to_transparent_blit_bind_group_msaa_4,
                &render_pass,
            )?;
        }
        Ok(render_pass)
    }

    /// The TAA reactive mask as the last colour target of a pass, `None` without
    /// TAA. The first pass of the frame clears it.
    pub(crate) fn reactive_attachment(&self) -> Option<ColorAttachment<'_, '_>> {
        let view = self.render_texture_views.reactive.as_ref()?;
        let load = if self.reactive_written.replace(true) {
            LoadOp::Load
        } else {
            LoadOp::Clear
        };
        Some(ColorAttachment::new(view, load, StoreOp::Store))
    }

    /// Begins the world pass of the forward path: the same targets as
    /// [`Self::begin_world_transparent_pass_timed`], but cleared, because every
    /// opaque mesh and the sky are drawn in it too. `keep_color` as there;
    /// `keep_depth`: something reads or tests the depth afterwards.
    pub(crate) fn begin_forward_pass_timed(
        &'a self,
        keep_color: bool,
        keep_depth: bool,
    ) -> Result<RenderPassEncoder> {
        let msaa_on = self.anti_aliasing.msaa_sample_count.is_some();
        let store = |keep| {
            if keep {
                StoreOp::Store
            } else {
                StoreOp::Discard
            }
        };
        let mut color = ColorAttachment::new(
            &self.render_texture_views.transparent,
            LoadOp::Clear,
            store(!msaa_on || keep_color),
        );
        if msaa_on {
            color = color.with_resolve_target(&self.render_texture_views.composite);
        }
        Ok(self.command_encoder.begin_render_pass(
            &RenderPassDescriptor {
                label: Some("Forward Pass"),
                color_attachments: vec![color],
                depth_stencil_attachment: Some(
                    DepthStencilAttachment::new(&self.render_texture_views.depth)
                        .with_depth_load_op(LoadOp::Clear)
                        .with_depth_clear_value(self.features.depth().clear_value())
                        .with_depth_store_op(store(keep_depth)),
                ),
                timestamp_writes: self.gpu_timestamps.and_then(|t| t.writes_for("Forward")),
                ..Default::default()
            }
            .into(),
        )?)
    }

    /// Begins a HUD transparent pass using the shared transparent color target and HUD depth.
    ///
    /// This matches the renderer's built-in HUD pass behavior:
    /// depth is cleared to `1.0` and then depth-tested/written within HUD space.
    pub fn begin_hud_transparent_pass(
        &'a self,
        label: Option<&'a str>,
    ) -> Result<RenderPassEncoder> {
        self.begin_hud_transparent_pass_timed(label, None)
    }

    /// [`Self::begin_hud_transparent_pass`] with a GPU timestamp pair named
    /// `timing` (see [`Self::begin_world_transparent_pass_timed`]).
    pub(crate) fn begin_hud_transparent_pass_timed(
        &'a self,
        label: Option<&'a str>,
        timing: Option<&'static str>,
    ) -> Result<RenderPassEncoder> {
        let mut color_attachment = ColorAttachment::new(
            &self.render_texture_views.transparent,
            LoadOp::Load,
            StoreOp::Store,
        );

        if self.anti_aliasing.msaa_sample_count.is_some() {
            color_attachment =
                color_attachment.with_resolve_target(&self.render_texture_views.composite);
        }

        // T2.6: `hud_depth` is Optional — built only after the first
        // HUD renderable has registered. This entry point is reachable
        // only from the HUD render-pass call sites, which are now
        // gated on `!renderables.hud.is_empty()` (T1.10) — by the
        // time we get here the HUD render group is non-empty, which
        // means at least one mesh has flipped `Meshes::has_seen_hud`
        // and the texture has been allocated. The expect is the
        // narrowed invariant.
        let hud_depth_view = self.render_texture_views.hud_depth.as_ref().expect(
            "hud_depth view absent at begin_hud_transparent_pass — invariant violated: \
             a HUD renderable must flip Meshes::has_seen_hud before any HUD pass call",
        );
        self.command_encoder
            .begin_render_pass(
                &RenderPassDescriptor {
                    label,
                    color_attachments: vec![color_attachment],
                    depth_stencil_attachment: Some(
                        DepthStencilAttachment::new(hud_depth_view)
                            .with_depth_load_op(LoadOp::Clear)
                            .with_depth_clear_value(self.features.depth().clear_value())
                            .with_depth_store_op(StoreOp::Store),
                    ),
                    timestamp_writes: timing
                        .and_then(|name| self.gpu_timestamps.and_then(|t| t.writes_for(name))),
                    ..Default::default()
                }
                .into(),
            )
            .map_err(Into::into)
    }

    /// TAA: begins the HUD's lit pass after the resolve: the resolved image
    /// (`taa_out`, or RCAS's output while sharpening is on, so the HUD is
    /// never sharpened; post size, loaded) with the post-size HUD depth
    /// (cleared). Only called
    /// under TAA with HUD renderables.
    pub(crate) fn begin_hud_post_pass_timed(
        &'a self,
        label: Option<&'a str>,
        timing: Option<&'static str>,
    ) -> Result<RenderPassEncoder> {
        let taa = self
            .render_passes
            .taa
            .as_ref()
            .expect("begin_hud_post_pass without the TAA pass");
        let hud_depth_view = self.render_texture_views.hud_depth_post.as_ref().expect(
            "hud_depth_post absent at begin_hud_post_pass — invariant violated: allocated \
             under TAA once a HUD renderable exists",
        );
        self.command_encoder
            .begin_render_pass(
                &RenderPassDescriptor {
                    label,
                    color_attachments: vec![ColorAttachment::new(
                        taa.final_view(),
                        LoadOp::Load,
                        StoreOp::Store,
                    )],
                    depth_stencil_attachment: Some(
                        DepthStencilAttachment::new(hud_depth_view)
                            .with_depth_load_op(LoadOp::Clear)
                            .with_depth_clear_value(self.features.depth().clear_value())
                            .with_depth_store_op(StoreOp::Store),
                    ),
                    timestamp_writes: timing
                        .and_then(|name| self.gpu_timestamps.and_then(|t| t.writes_for(name))),
                    ..Default::default()
                }
                .into(),
            )
            .map_err(Into::into)
    }

    /// Begins a pass that loads the already-rendered swapchain image.
    ///
    /// This is intended for `RenderHooks::last_pass` overlays, where you want to draw on top of
    /// the display output without clearing it.
    pub fn begin_display_overlay_pass(
        &'a self,
        label: Option<&'a str>,
    ) -> Result<RenderPassEncoder> {
        self.command_encoder
            .begin_render_pass(
                &RenderPassDescriptor {
                    label,
                    color_attachments: vec![ColorAttachment::new(
                        &self.gpu.current_context_texture_view()?,
                        LoadOp::Load,
                        StoreOp::Store,
                    )],
                    ..Default::default()
                }
                .into(),
            )
            .map_err(Into::into)
    }
}

/// Largest world-space axis scale of an object→world transform — used to project
/// a mesh's object-space LOD error to world (and thence screen) size.
#[cfg(feature = "lod")]
fn lod_max_axis_scale(m: &glam::Mat4) -> f32 {
    let sx = m.x_axis.truncate().length();
    let sy = m.y_axis.truncate().length();
    let sz = m.z_axis.truncate().length();
    sx.max(sy).max(sz)
}

// Coverage readback runs with or without the `lod` feature, so this helper
// lives outside the LOD-gated block below.
impl AwsmRenderer {
    /// `(post area / render area)` of the frame `sizes` describe, under TAA
    /// upscaling: the factor that turns that frame's render-pixel coverage
    /// counts into output pixels (the consumers' thresholds are about what
    /// the viewer sees, so a mesh keeps its coverage, and its LOD, when a
    /// resolution governor changes the render scale). Taken with the readback
    /// REQUEST, so a snapshot that resolves frames later is scaled by its own
    /// frame's sizes, not by the scale in force when it lands. `None` without
    /// TAA or at native resolution (counts unchanged).
    fn coverage_area_scale(&self, sizes: &crate::size::FrameSizes) -> Option<f64> {
        self.anti_aliasing.taa.as_ref()?;
        if sizes.render == sizes.post {
            return None;
        }
        let area = |s: (u32, u32)| s.0.max(1) as f64 * s.1.max(1) as f64;
        Some(area(sizes.post) / area(sizes.render))
    }
}

#[cfg(feature = "lod")]
impl AwsmRenderer {
    /// Geometric-error budget for discrete-LOD level selection, in screen
    /// pixels. Default for [`Self::lod_error_threshold_px`]; tune at runtime
    /// via [`Self::set_lod_error_calibration`].
    pub const LOD_ERROR_THRESHOLD_PX: f32 = 1.0;

    /// Calibration factor applied to the baked per-level error during
    /// selection. Default for [`Self::lod_error_conservatism`]; tune at
    /// runtime via [`Self::set_lod_error_calibration`].
    ///
    /// The bake stores the RAW simplification metric — sqrt of the max
    /// accumulated QEM cost (lod-bake `simplify.rs`), which behaves like an
    /// RMS vertex deviation. Perceptual/silhouette error tracks the MAX
    /// deviation plus interior shading error (normals, UVs, specular), which
    /// is empirically about an order of magnitude larger than the RMS number.
    /// Projecting the raw metric straight against the pixel budget therefore
    /// switched to coarse levels far too early: the DamagedHelmet bake
    /// (radius 1.27u, 15,452 tris, level errors 3.97e-4/1.37e-3/4.61e-3) got
    /// switch distances of 0.29u/1.0u/3.3u at 600px/45° — LOD0/LOD1 were
    /// unreachable from ANY exterior camera and the base mesh never drew.
    ///
    /// Multiplying the baked error by this factor before projection makes the
    /// projected error conservative. 16.0 puts the helmet's switches at
    /// 4.6u/16u/53u ≈ 3.6/12.6/42 object radii — the base mesh owns the
    /// inspect range and coarser levels step outward in sensible bands
    /// (pinned by `lod::tests::helmet_switch_distances_pin_the_calibration`).
    /// Bakes stay raw on disk; recalibrating is a selection-time policy
    /// change, never a rebake.
    pub const LOD_ERROR_CONSERVATISM: f32 = 16.0;

    /// Runtime override of [`Self::LOD_ERROR_THRESHOLD_PX`] /
    /// [`Self::LOD_ERROR_CONSERVATISM`] for calibration passes. The pair is
    /// read once per selection/cut update — no per-frame cost beyond two f32
    /// loads already in the loop.
    pub fn set_lod_error_calibration(&mut self, threshold_px: f32, conservatism: f32) {
        self.lod_error_threshold_px = threshold_px;
        self.lod_error_conservatism = conservatism;
    }

    /// Per-frame Gap-B dynamic-paging update (CPU-driven). No-op unless
    /// `cluster_paging` armed the manager at load. Reads the live camera, then runs
    /// the manager's per-frame cut over the full DAG (pooled scratch ⇒ no per-frame
    /// allocation). Step 20a logs how the desired cut tracks the camera and does NOT
    /// stream geometry, so the render stays byte-identical; later slices act on the
    /// computed desired set to page slots in/out.
    pub(crate) fn update_cluster_paging(&mut self) {
        if !self.features.cluster_paging {
            return;
        }
        let Some(cam) = self.camera.last_matrices.as_ref() else {
            return;
        };
        let cam_pos = cam.position_world;
        let proj_yy = cam.projection.y_axis.y.abs();
        if proj_yy <= 1e-6 {
            return;
        }
        let tan_half_fov_y = 1.0 / proj_yy;
        let viewport_h = match self.lod_viewport_height() {
            Ok(h) => h as f32,
            Err(_) => return,
        };
        // Disjoint inline field borrows: gpu (shared) vs meshes + render_passes (mut).
        let error_threshold_px = self.lod_error_threshold_px;
        let gpu = &self.gpu;
        let meshes = &mut self.meshes;
        if let Some(pass) = self.render_passes.cluster_lod.as_mut() {
            if let Err(e) = pass.stream_paging(
                gpu,
                meshes,
                cam_pos,
                tan_half_fov_y,
                viewport_h,
                error_threshold_px,
            ) {
                tracing::warn!("cluster paging stream_paging failed: {e:?}");
            }
        }
    }

    /// The viewport height the LOD screen-space error is measured in: the
    /// render height without TAA (as always), the OUTPUT (post) height under
    /// TAA. Upscaling renders fewer pixels but the viewer sees the output, so
    /// LOD must not coarsen with the render scale, and a resolution governor
    /// changing the scale must not make LOD pop.
    pub(crate) fn lod_viewport_height(&self) -> Result<u32> {
        let sizes = self.frame_sizes()?;
        Ok(if self.anti_aliasing.taa.is_some() {
            sizes.post.1
        } else {
            sizes.render.1
        })
    }

    /// Per-frame discrete-LOD level selection (visibility-swap). For each
    /// registered chain, pick a level by projected screen-space error and show
    /// it while hiding the previously-shown level — only calling
    /// `set_mesh_hidden` when the choice actually changes, so the steady state is
    /// pure arithmetic with no per-frame allocation. No-op unless the `lod`
    /// feature loaded chains.
    pub(crate) fn update_lod_selection(&mut self) {
        // Runs for discrete LOD (`lod`) AND cluster-cut LOD (`virtual_geometry`):
        // both register their chains in `self.lod` and select the same way.
        if (!self.features.lod && !self.features.virtual_geometry) || self.lod.is_empty() {
            return;
        }
        let Some(cam) = self.camera.last_matrices.as_ref() else {
            return;
        };
        let cam_pos = cam.position_world;
        let proj_yy = cam.projection.y_axis.y.abs();
        if proj_yy <= 1e-6 {
            return;
        }
        let tan_half_fov_y = 1.0 / proj_yy;
        let viewport_h = match self.lod_viewport_height() {
            Ok(h) => h as f32,
            Err(_) => return,
        };

        // The runtime calibration pair (defaults: the consts above).
        let error_threshold_px = self.lod_error_threshold_px;
        let error_conservatism = self.lod_error_conservatism;

        // Move the registry out so the loop can call `&mut self` methods without
        // aliasing `self.lod`. `take` swaps in an empty map — no allocation.
        let mut reg = std::mem::take(&mut self.lod);
        for (base_key, chain) in reg.iter_mut() {
            // Read the base mesh's world placement (immutable borrow, scoped so
            // it ends before the `set_mesh_hidden` mutable borrow below).
            let placement = {
                let Ok(mesh) = self.meshes.get(base_key) else {
                    continue;
                };
                let Some(aabb) = mesh.world_aabb.as_ref() else {
                    continue;
                };
                let center = (aabb.min + aabb.max) * 0.5;
                let scale = self
                    .transforms
                    .get_world(mesh.transform_key)
                    .map(lod_max_axis_scale)
                    .unwrap_or(1.0);
                (center, scale)
            };
            let (center, scale) = placement;
            let distance = (center - cam_pos).length();
            let px_per_unit =
                crate::lod::projected_px_per_unit(distance, tan_half_fov_y, viewport_h);
            let selected = crate::lod::select_level(
                chain,
                px_per_unit,
                scale,
                error_threshold_px,
                error_conservatism,
            );
            if selected != chain.current_level {
                let prev_key = chain.key_for_level(base_key, chain.current_level);
                let sel_key = chain.key_for_level(base_key, selected);
                chain.current_level = selected;
                // A level swap is the same object: not a TAA new object.
                let _ = self.set_mesh_hidden_inner(prev_key, true, false);
                let _ = self.set_mesh_hidden_inner(sel_key, false, false);
            }
        }
        self.lod = reg;
    }
}
