//! Material prep render pass execution (Plan B,
//! docs/plans/deferred-shared-prep-pass.md).
//!
//! A static compute pass (mirrors [`crate::render_passes::light_culling`]): runs
//! once per pixel over the visibility buffer, after classify and before
//! per-material shading, materializing the material-INDEPENDENT geometry-pool
//! attributes (UV0 + vertex color) into the prep output storage textures.
//!
//! **Lazy-pool, active-branch-only.** The prep megashader is the single most
//! expensive compile in the renderer (~1s per pipeline on a cold cache), so
//! only the pipelines the LIVE config can dispatch are compiled at boot,
//! through the cross-renderer pool (`describe → from_resolved`, like the
//! geometry/classify passes):
//! - `cs_prep` for the active MSAA-geometry branch only;
//! - `cs_prep_edge` only under MSAA on a device with edge-resolve support;
//! - the denoise blur pair only while `ShadowsConfig::denoise` is on;
//! - under `ShadowMaskResolution::Half`, the half variants INSTEAD of the
//!   three above's `cs_prep` / `cs_prep_edge`, plus `cs_prep_shadow_half`.
//!
//! The other MSAA branch compiles on the first `set_anti_aliasing` flip (which
//! is already a modal-covered, material-recompiling operation); a runtime
//! denoise enable compiles the blur pair through the same config-ensure path.
//!
//! The prep pass itself is unconditional — always constructed and dispatched.
//! The opaque deferred path reads its outputs.

use awsm_renderer_core::command::compute_pass::ComputePassDescriptor;

use crate::{
    bind_groups::BindGroupRecreateContext,
    error::Result,
    pipeline_layouts::PipelineLayoutCacheKey,
    pipelines::compute_pipeline::{ComputePipelineCacheKey, ComputePipelineKey},
    render::RenderContext,
    render_passes::{
        material_opaque::edge_buffers::MaterialEdgeBuffers,
        material_prep::{
            bind_group::{MaterialPrepBindGroups, PrepGroupLayout},
            buffers::EdgeShadowBuffer,
            shader::cache_key::{ShaderCacheKeyMaterialPrep, ShaderCacheKeyShadowBlur},
        },
        RenderPassInitContext,
    },
};

/// Which prep pipeline a pooled cache-key slot resolves to. Parallel to the
/// `pipeline_cache_keys` vec in [`MaterialPrepPrewarmDescriptors`] — the same
/// routing trick the classify/HZB passes use so `merge_resolved` can drop each
/// compiled key into the right [`MaterialPrepPipelines`] field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepPipelineSlot {
    /// `cs_prep` for one MSAA-geometry branch.
    Main { multisampled: bool },
    /// `cs_prep` with TAA's motion-vector reconstruction (the prep-pass
    /// fallback, 03 §2.4; single-sampled: TAA excludes MSAA). Replaces the
    /// plain single-sampled `cs_prep` while that path is active.
    MainVelocity,
    /// `cs_prep_edge` (multisampled main layout + edge group(3)). MSAA-only.
    Edge,
    /// `cs_prep` of the half-resolution shadow variant
    /// (`ShadowMaskResolution::Half`) for one MSAA-geometry branch: fills the
    /// mask from the half-resolution samples.
    HalfMain { multisampled: bool },
    /// [`Self::HalfMain`] with TAA's motion-vector reconstruction.
    HalfMainVelocity,
    /// `cs_prep_shadow_half` for one MSAA-geometry branch: the
    /// half-resolution shadow pass that runs before [`Self::HalfMain`].
    HalfShadow { multisampled: bool },
    /// `cs_prep_shadow_half` against the velocity main layout (the group 0
    /// bound while [`Self::HalfMainVelocity`] is live).
    HalfShadowVelocity,
    /// `cs_prep_edge` from the half variant's MSAA module (the same kernel as
    /// [`Self::Edge`]; keyed apart so the half path compiles one module).
    HalfEdge,
    /// `cs_blur_h` for one MSAA-geometry branch.
    BlurH { multisampled: bool },
    /// `cs_blur_v` for one MSAA-geometry branch.
    BlurV { multisampled: bool },
}

/// Phase-2 output of [`MaterialPrepPipelines::build_descriptors`]: the pooled
/// compute cache keys + the slot each resolves to.
#[derive(Default)]
pub struct MaterialPrepPrewarmDescriptors {
    pub pipeline_cache_keys: Vec<ComputePipelineCacheKey>,
    pub slots: Vec<PrepPipelineSlot>,
    /// The denoise radius the blur slots (if any) were keyed with — recorded
    /// per MSAA branch on merge, so `has_branch_for` can tell a blur pair
    /// compiled for an older radius from a current one.
    pub blur_radius: u32,
}

/// The prep pass's compiled pipelines, branch-keyed. Every field is an
/// `Option`: only the live config's branch is compiled at boot (through the
/// cross-renderer pool); the other MSAA branch fills on the first
/// `set_anti_aliasing` flip, and the blur pair only exists while denoise is
/// configured on. `merge_resolved` preserves already-populated fields, so a
/// flip-back is a cache hit, never a loss.
#[derive(Default)]
pub struct MaterialPrepPipelines {
    multisampled: Option<ComputePipelineKey>,
    singlesampled: Option<ComputePipelineKey>,
    /// `cs_prep` + TAA velocity (`PrepPipelineSlot::MainVelocity`).
    velocity: Option<ComputePipelineKey>,
    edge: Option<ComputePipelineKey>,
    half_main_multisampled: Option<ComputePipelineKey>,
    half_main_singlesampled: Option<ComputePipelineKey>,
    half_main_velocity: Option<ComputePipelineKey>,
    half_shadow_multisampled: Option<ComputePipelineKey>,
    half_shadow_singlesampled: Option<ComputePipelineKey>,
    half_shadow_velocity: Option<ComputePipelineKey>,
    half_edge: Option<ComputePipelineKey>,
    blur_h_multisampled: Option<ComputePipelineKey>,
    blur_h_singlesampled: Option<ComputePipelineKey>,
    blur_v_multisampled: Option<ComputePipelineKey>,
    blur_v_singlesampled: Option<ComputePipelineKey>,
    /// Radius each branch's blur pair was keyed with (`[singlesampled,
    /// multisampled]`). A slot being filled isn't enough for
    /// [`Self::has_branch_for`]: after a `denoise_radius` change the OTHER
    /// branch (or a branch keyed while denoise was off) still holds the old
    /// radius' pipelines, and a later MSAA flip must recompile them.
    blur_radius: [Option<u32>; 2],
}

impl MaterialPrepPipelines {
    /// The shader cache keys the ACTIVE config's prep pipelines need — pooled
    /// into the cross-renderer `Shaders::ensure_keys` batch by
    /// `RenderPasses::describe_shaders`. One prep megashader module covers
    /// both `cs_prep` and `cs_prep_edge` (same cache key); the blur module is
    /// separate and only needed while denoise is on.
    ///
    /// `velocity`: TAA's prep-pass fallback is active
    /// (`AntiAliasing::taa_prep_velocity`); its `cs_prep` reconstructs the
    /// motion vectors.
    pub fn shader_cache_keys(
        multisampled_geometry: bool,
        prep_config: &crate::render_passes::material_prep::PrepPassConfig,
        reverse_z: bool,
        velocity: bool,
    ) -> Vec<crate::shaders::ShaderCacheKey> {
        let msaa_sample_count = if multisampled_geometry { Some(4) } else { None };
        let velocity = velocity && !multisampled_geometry;
        let mut keys: Vec<crate::shaders::ShaderCacheKey> = vec![ShaderCacheKeyMaterialPrep {
            msaa_sample_count,
            max_shadow_casters: prep_config.clamped_k(),
            sscs_enabled: prep_config.sscs_enabled,
            sscs_step_count: prep_config.sscs_step_count,
            reverse_z,
            velocity,
            half_res_shadows: prep_config.shadow_mask_half,
        }
        .into()];
        if prep_config.denoise {
            keys.push(
                ShaderCacheKeyShadowBlur {
                    msaa_sample_count,
                    max_shadow_casters: prep_config.clamped_k(),
                    radius: prep_config.clamped_denoise_radius(),
                    reverse_z,
                }
                .into(),
            );
        }
        keys
    }

    /// Build the pooled pipeline cache keys for ONE MSAA-geometry branch of
    /// the current `ctx.prep_config`. Shared by the boot orchestrator (active
    /// branch) and `set_anti_aliasing` (incoming branch). Sync apart from
    /// cache-hit `shaders.get_key` awaits — the shader modules are already
    /// warm from the pooled shader batch.
    ///
    /// `edge_resolve_enabled` gates `cs_prep_edge` (multisampled branch only —
    /// its layout binds the multisampled main BGL); the blur pair is gated on
    /// `prep_config.denoise`.
    pub async fn build_descriptors_for_config(
        ctx: &mut RenderPassInitContext<'_>,
        bind_groups: &MaterialPrepBindGroups,
        multisampled_geometry: bool,
        edge_resolve_enabled: bool,
    ) -> Result<MaterialPrepPrewarmDescriptors> {
        let mut pipeline_cache_keys = Vec::new();
        let mut slots = Vec::new();

        // TAA's prep-pass fallback: the velocity `cs_prep` instead of the
        // plain single-sampled one.
        let velocity = !multisampled_geometry
            && ctx
                .render_texture_formats
                .taa_prep_velocity(ctx.anti_aliasing);
        let half = ctx.prep_config.shadow_mask_half;
        slots.push(match (half, velocity) {
            (false, true) => PrepPipelineSlot::MainVelocity,
            (false, false) => PrepPipelineSlot::Main {
                multisampled: multisampled_geometry,
            },
            (true, true) => PrepPipelineSlot::HalfMainVelocity,
            (true, false) => PrepPipelineSlot::HalfMain {
                multisampled: multisampled_geometry,
            },
        });
        if half {
            slots.push(if velocity {
                PrepPipelineSlot::HalfShadowVelocity
            } else {
                PrepPipelineSlot::HalfShadow {
                    multisampled: multisampled_geometry,
                }
            });
        }

        if multisampled_geometry && edge_resolve_enabled {
            slots.push(if half {
                PrepPipelineSlot::HalfEdge
            } else {
                PrepPipelineSlot::Edge
            });
        }

        if ctx.prep_config.denoise {
            slots.push(PrepPipelineSlot::BlurH {
                multisampled: multisampled_geometry,
            });
            slots.push(PrepPipelineSlot::BlurV {
                multisampled: multisampled_geometry,
            });
        }

        for slot in &slots {
            pipeline_cache_keys.push(slot_cache_key(ctx, bind_groups, *slot).await?);
        }

        Ok(MaterialPrepPrewarmDescriptors {
            pipeline_cache_keys,
            slots,
            blur_radius: ctx.prep_config.clamped_denoise_radius(),
        })
    }

    /// The field a slot routes to.
    fn field_mut(&mut self, slot: PrepPipelineSlot) -> &mut Option<ComputePipelineKey> {
        match slot {
            PrepPipelineSlot::Main { multisampled: true } => &mut self.multisampled,
            PrepPipelineSlot::Main {
                multisampled: false,
            } => &mut self.singlesampled,
            PrepPipelineSlot::MainVelocity => &mut self.velocity,
            PrepPipelineSlot::Edge => &mut self.edge,
            PrepPipelineSlot::HalfMain { multisampled: true } => &mut self.half_main_multisampled,
            PrepPipelineSlot::HalfMain {
                multisampled: false,
            } => &mut self.half_main_singlesampled,
            PrepPipelineSlot::HalfMainVelocity => &mut self.half_main_velocity,
            PrepPipelineSlot::HalfShadow { multisampled: true } => {
                &mut self.half_shadow_multisampled
            }
            PrepPipelineSlot::HalfShadow {
                multisampled: false,
            } => &mut self.half_shadow_singlesampled,
            PrepPipelineSlot::HalfShadowVelocity => &mut self.half_shadow_velocity,
            PrepPipelineSlot::HalfEdge => &mut self.half_edge,
            PrepPipelineSlot::BlurH { multisampled: true } => &mut self.blur_h_multisampled,
            PrepPipelineSlot::BlurH {
                multisampled: false,
            } => &mut self.blur_h_singlesampled,
            PrepPipelineSlot::BlurV { multisampled: true } => &mut self.blur_v_multisampled,
            PrepPipelineSlot::BlurV {
                multisampled: false,
            } => &mut self.blur_v_singlesampled,
        }
    }

    /// Every slot, in a fixed order.
    pub(crate) const ALL_SLOTS: [PrepPipelineSlot; 15] = [
        PrepPipelineSlot::Main { multisampled: true },
        PrepPipelineSlot::Main {
            multisampled: false,
        },
        PrepPipelineSlot::MainVelocity,
        PrepPipelineSlot::Edge,
        PrepPipelineSlot::HalfMain { multisampled: true },
        PrepPipelineSlot::HalfMain {
            multisampled: false,
        },
        PrepPipelineSlot::HalfMainVelocity,
        PrepPipelineSlot::HalfShadow { multisampled: true },
        PrepPipelineSlot::HalfShadow {
            multisampled: false,
        },
        PrepPipelineSlot::HalfShadowVelocity,
        PrepPipelineSlot::HalfEdge,
        PrepPipelineSlot::BlurH { multisampled: true },
        PrepPipelineSlot::BlurH {
            multisampled: false,
        },
        PrepPipelineSlot::BlurV { multisampled: true },
        PrepPipelineSlot::BlurV {
            multisampled: false,
        },
    ];

    /// Route resolved pipeline keys into their branch fields. Preserves
    /// already-populated fields not mentioned in `slots` (the lazy-branch
    /// merge contract, mirroring `GeometryPipelines::merge_resolved`).
    ///
    /// Returns the keys this DISPLACED — a slot that held a different key
    /// before (the config re-keyed it). The caller hands them to
    /// `ComputePipelines::release_reserved`, so a displaced key that was only
    /// ever reserved doesn't get compiled for nothing.
    pub fn merge_resolved(
        &mut self,
        descs: &MaterialPrepPrewarmDescriptors,
        keys: Vec<ComputePipelineKey>,
    ) -> Vec<ComputePipelineKey> {
        let slots = &descs.slots;
        debug_assert_eq!(slots.len(), keys.len());
        let mut displaced = Vec::new();
        for slot in slots {
            if let PrepPipelineSlot::BlurH { multisampled }
            | PrepPipelineSlot::BlurV { multisampled } = *slot
            {
                self.blur_radius[multisampled as usize] = Some(descs.blur_radius);
            }
        }
        for (slot, key) in slots.iter().zip(keys) {
            if let Some(old) = self.field_mut(*slot).replace(key) {
                if old != key {
                    displaced.push(old);
                }
            }
        }
        displaced
    }

    /// Drop every slot the live config does NOT use (`wanted` = the slots its
    /// descriptors named) whose key `is_reserved` — allocated at boot for the
    /// boot-time config, never compiled, and not part of the live config (the
    /// blur pair after denoise was switched off, say). Returns the dropped
    /// keys for `ComputePipelines::release_reserved`. A COMPILED key in an
    /// unused slot is kept: that is the flip-back cache `merge_resolved`
    /// preserves.
    pub fn take_unwanted_reserved(
        &mut self,
        wanted: &[PrepPipelineSlot],
        is_reserved: impl Fn(ComputePipelineKey) -> bool,
    ) -> Vec<ComputePipelineKey> {
        let mut dropped = Vec::new();
        for slot in Self::ALL_SLOTS {
            if wanted.contains(&slot) {
                continue;
            }
            let field = self.field_mut(slot);
            if field.is_some_and(&is_reserved) {
                dropped.extend(field.take());
            }
        }
        dropped
    }

    /// Whether everything the given config needs is already compiled — the
    /// `set_anti_aliasing` / config-ensure guard that makes a flip-back a
    /// no-op (mirrors `GeometryPipelines::has_branch_for`).
    pub fn has_branch_for(
        &self,
        multisampled_geometry: bool,
        edge_resolve_enabled: bool,
        denoise: bool,
        denoise_radius: u32,
        velocity: bool,
        half: bool,
    ) -> bool {
        let velocity = velocity && !multisampled_geometry;
        let main = if half {
            self.half_keys(multisampled_geometry, velocity).is_some()
        } else {
            self.full_key(multisampled_geometry, velocity).is_some()
        };
        let edge = !(multisampled_geometry && edge_resolve_enabled)
            || if half {
                self.half_edge.is_some()
            } else {
                self.edge.is_some()
            };
        let blur = !denoise
            || (self.blur_radius[multisampled_geometry as usize] == Some(denoise_radius)
                && if multisampled_geometry {
                    self.blur_h_multisampled.is_some() && self.blur_v_multisampled.is_some()
                } else {
                    self.blur_h_singlesampled.is_some() && self.blur_v_singlesampled.is_some()
                });
        main && edge && blur
    }

    /// The full-resolution `cs_prep` of one branch.
    fn full_key(&self, multisampled_geometry: bool, velocity: bool) -> Option<ComputePipelineKey> {
        if multisampled_geometry {
            self.multisampled
        } else if velocity {
            self.velocity
        } else {
            self.singlesampled
        }
    }

    /// The half-resolution path of one branch: `(cs_prep_shadow_half,
    /// cs_prep)`, when both exist.
    fn half_keys(
        &self,
        multisampled_geometry: bool,
        velocity: bool,
    ) -> Option<(ComputePipelineKey, ComputePipelineKey)> {
        let (shadow, main) = if multisampled_geometry {
            (self.half_shadow_multisampled, self.half_main_multisampled)
        } else if velocity {
            (self.half_shadow_velocity, self.half_main_velocity)
        } else {
            (self.half_shadow_singlesampled, self.half_main_singlesampled)
        };
        shadow.zip(main)
    }
}

/// Material prep pass bind groups + the branch-keyed compiled pipelines.
pub struct MaterialPrepRenderPass {
    pub bind_groups: MaterialPrepBindGroups,
    pub pipelines: MaterialPrepPipelines,
    /// Stage 5b-shadow: the compact per-edge-sample shadow texture cs_prep_edge
    /// writes + cs_edge reads. `Some` only under MSAA on a device with
    /// edge-resolve support (~8 MB — allocated on the MSAA-on flip, dropped on
    /// MSAA-off, mirroring `material_edge_buffers`).
    pub edge_shadow: Option<EdgeShadowBuffer>,
    /// One-shot "blur pipelines not compiled yet" warning latch (mirrors the
    /// shadow pass's `warn_pipeline_not_compiled` discipline): a runtime
    /// denoise enable is only picked up by the next config-ensure/commit, so
    /// the frames in between skip the blur with a single warn instead of
    /// erroring the whole frame.
    blur_warned: std::cell::Cell<bool>,
    /// `cs_prep` dispatches per frame (`AwsmRenderer::set_debug_prep_repeat`):
    /// 1 normally, N > 1 only to measure the pass by repetition.
    debug_repeat: std::cell::Cell<u32>,
    /// One-shot "rendering the other shadow-mask resolution" warning latch:
    /// a runtime `ShadowsConfig::mask_resolution` change is only picked up by
    /// the next config-ensure/commit, and the frames in between render the
    /// path that is compiled.
    mask_resolution_warned: std::cell::Cell<bool>,
}

/// What [`MaterialPrepRenderPass::render`] dispatches.
enum PrepDispatch<'a> {
    Full(&'a web_sys::GpuComputePipeline),
    Half {
        shadow: &'a web_sys::GpuComputePipeline,
        main: &'a web_sys::GpuComputePipeline,
        bindings: &'a crate::render_passes::material_prep::bind_group::HalfShadowBindings,
    },
}

impl MaterialPrepRenderPass {
    /// Assemble the pass from staged parts (bind groups from
    /// `describe_shaders`, pipelines merged from the cross-renderer pool,
    /// edge-shadow texture allocated by `describe_pipelines` when gated in).
    pub fn from_resolved(
        bind_groups: MaterialPrepBindGroups,
        pipelines: MaterialPrepPipelines,
        edge_shadow: Option<EdgeShadowBuffer>,
    ) -> Self {
        Self {
            bind_groups,
            pipelines,
            edge_shadow,
            blur_warned: std::cell::Cell::new(false),
            debug_repeat: std::cell::Cell::new(1),
            mask_resolution_warned: std::cell::Cell::new(false),
        }
    }

    /// Frees the half-resolution shadow targets once nothing renders with
    /// them: `ShadowMaskResolution::Full` is configured and the live branch's
    /// full-resolution `cs_prep` is compiled (`is_compiled`; a key that is
    /// only reserved cannot render yet). Called after a config-ensure merged
    /// that branch's pipelines.
    pub fn drop_unused_half_shadow(
        &mut self,
        half: bool,
        multisampled: bool,
        velocity: bool,
        is_compiled: impl Fn(ComputePipelineKey) -> bool,
    ) {
        if !half
            && self
                .pipelines
                .full_key(multisampled, velocity && !multisampled)
                .is_some_and(is_compiled)
        {
            self.bind_groups.drop_half_shadow();
        }
    }

    /// Picks the path `render` dispatches: the configured shadow-mask
    /// resolution when its pipelines (and, for half, its targets at the
    /// current size) are ready, else the other one. A runtime resolution
    /// change compiles on the next config-ensure, so until then the frames
    /// keep the path they had. `None`: neither is ready.
    fn dispatch_for<'a>(&'a self, ctx: &'a RenderContext) -> Option<PrepDispatch<'a>> {
        let multisampled = ctx.anti_aliasing.msaa_sample_count.is_some();
        let velocity = !multisampled && ctx.render_texture_views.prep_velocity;
        let want_half =
            ctx.shadows.config().mask_resolution == crate::shadows::ShadowMaskResolution::Half;

        let full = || {
            let key = self.pipelines.full_key(multisampled, velocity)?;
            Some(PrepDispatch::Full(ctx.pipelines.compute.get(key).ok()?))
        };
        let half = || {
            let (shadow, main) = self.pipelines.half_keys(multisampled, velocity)?;
            let bindings = self.bind_groups.half_shadow().filter(|h| {
                h.multisampled == multisampled
                    && h.targets.size
                        == crate::render_passes::material_prep::buffers::half_shadow_size(
                            ctx.render_texture_views.render_size,
                        )
            })?;
            Some(PrepDispatch::Half {
                shadow: ctx.pipelines.compute.get(shadow).ok()?,
                main: ctx.pipelines.compute.get(main).ok()?,
                bindings,
            })
        };
        let wanted = if want_half { half() } else { full() };
        if wanted.is_some() {
            self.mask_resolution_warned.set(false);
            return wanted;
        }
        let other = if want_half { full() } else { half() };
        if other.is_some() && !self.mask_resolution_warned.replace(true) {
            tracing::warn!(
                "shadow mask resolution {:?} is not compiled for the live MSAA branch — \
                 rendering the other resolution until the next commit_load / config ensure",
                ctx.shadows.config().mask_resolution
            );
        }
        other
    }

    /// Stage 5b-shadow: allocate the compact edge-shadow texture if absent
    /// (the MSAA-on flip path). No-op when already allocated.
    pub fn ensure_edge_shadow(
        &mut self,
        gpu: &awsm_renderer_core::renderer::AwsmRendererWebGpu,
        max_edge_budget: u32,
        layers: u32,
    ) -> Result<()> {
        if self.edge_shadow.is_none() {
            self.edge_shadow = Some(EdgeShadowBuffer::new(gpu, max_edge_budget, layers)?);
        }
        Ok(())
    }

    /// Stage 5b-shadow: drop the compact edge-shadow texture (the MSAA-off
    /// flip path — mirrors `material_edge_buffers` teardown; the ~8 MB
    /// texture is pure waste while single-sampled).
    pub fn drop_edge_shadow(&mut self, gpu: &awsm_renderer_core::renderer::AwsmRendererWebGpu) {
        if let Some(edge_shadow) = self.edge_shadow.take() {
            gpu.retire_texture(edge_shadow.texture);
        }
    }

    /// Dispatches the prep shader: one workgroup per 8×8 tile of the
    /// visibility buffer. Picks the pipeline variant matching the live MSAA
    /// state — which MUST be compiled (boot compiles the active branch;
    /// `set_anti_aliasing` compiles the incoming one before flipping).
    ///
    /// Under `ShadowMaskResolution::Half` the same compute pass first
    /// dispatches `cs_prep_shadow_half` over the half-resolution targets
    /// (one workgroup per 8×8 half-resolution texels), then the half
    /// variant's `cs_prep`, which reads them. One pass, so the "Material
    /// Prep" timestamp is the whole prep cost in either mode.
    pub fn render(&self, ctx: &RenderContext) -> Result<()> {
        let dispatch = self.dispatch_for(ctx).ok_or(crate::error::AwsmError::PipelineVariantNotCompiled(
            "material prep pipeline for the live MSAA branch (set_anti_aliasing must compile the incoming branch before flipping)",
        ))?;
        let bind_group = self.bind_groups.get_bind_group()?;
        let lights_bind_group = self.bind_groups.get_lights_bind_group()?;
        let shadows_bind_group = self.bind_groups.get_shadows_bind_group()?;

        let compute_pass = ctx.command_encoder.begin_compute_pass(Some(
            &ComputePassDescriptor::new(Some("Material Prep Pass"))
                .with_timestamp_writes_opt(
                    ctx.gpu_timestamps
                        .and_then(|t| t.writes_for_compute("Material Prep")),
                )
                .into(),
        ));
        compute_pass.set_bind_group(1, lights_bind_group, None)?;
        compute_pass.set_bind_group(2, shadows_bind_group, None)?;

        let workgroups_x = ctx.render_texture_views.render_size.0.div_ceil(8);
        let workgroups_y = ctx.render_texture_views.render_size.1.div_ceil(8);
        // `repeat > 1`: cost measurement only (same work, same output).
        for _ in 0..self.debug_repeat.get().max(1) {
            match &dispatch {
                PrepDispatch::Full(pipeline) => {
                    compute_pass.set_pipeline(pipeline);
                }
                PrepDispatch::Half {
                    shadow,
                    main,
                    bindings,
                } => {
                    // Nothing casts: no light reads the mask, so the
                    // half-resolution samples are not needed (`cs_prep`
                    // then fills it from whatever the targets hold).
                    if ctx.shadows.any_active() {
                        // Its own group 0 (the inputs only): see
                        // `PrepPipelineSlot::group_layouts`.
                        compute_pass.set_pipeline(shadow);
                        compute_pass.set_bind_group(0, &bindings.main_bind_group, None)?;
                        compute_pass.set_bind_group(3, &bindings.out_bind_group, None)?;
                        compute_pass.dispatch_workgroups(
                            bindings.targets.size.0.div_ceil(8),
                            Some(bindings.targets.size.1.div_ceil(8)),
                            Some(1),
                        );
                    }
                    compute_pass.set_pipeline(main);
                    compute_pass.set_bind_group(3, &bindings.in_bind_group, None)?;
                }
            }
            compute_pass.set_bind_group(0, bind_group, None)?;
            compute_pass.dispatch_workgroups(workgroups_x, Some(workgroups_y), Some(1));
        }

        compute_pass.end();
        Ok(())
    }

    /// Stage 5b-shadow: resize the compact edge-shadow texture to a new edge
    /// budget (mirrors `MaterialEdgeBuffers::set_max_edge_budget`). No-op when the
    /// budget is unchanged or this prep pass has no edge texture (non-MSAA).
    /// Caller marks the dependent bind groups (opaque main binding 27) dirty.
    pub fn set_max_edge_budget(
        &mut self,
        gpu: &awsm_renderer_core::renderer::AwsmRendererWebGpu,
        new_budget: u32,
    ) -> Result<bool> {
        let Some(existing) = self.edge_shadow.as_ref() else {
            return Ok(false);
        };
        if existing.max_edge_budget == new_budget.max(1) {
            return Ok(false);
        }
        let layers = existing.layers;
        let new = EdgeShadowBuffer::new(gpu, new_budget, layers)?;
        if let Some(old) = self.edge_shadow.replace(new) {
            gpu.retire_texture(old.texture);
        }
        Ok(true)
    }

    /// Stage 5b-shadow: dispatch `cs_prep_edge` — fills the compact per-edge-
    /// sample shadow texture so the MSAA `cs_edge` can read it instead of inline
    /// sampling shadow maps. Indirect over `edge_count` (reuses the
    /// `final_blend_args` DispatchIndirectArgs cell, already sized for all
    /// edges). Inserted between `cs_prep` and the opaque pass; only effective
    /// under MSAA (the pipeline + texture are `None` otherwise). No-op when the
    /// edge buffers / layout uniform aren't allocated (non-MSAA).
    /// (Re)builds the cached group(3) edge bind group. Called by the central
    /// [`crate::bind_groups::BindGroups`] dispatcher (via
    /// `FunctionToCall::MaterialPrepEdge`) on the edge-group triggers
    /// (`MaterialEdgeResize` / `TextureViewRecreate` / `AntiAliasingChange`) —
    /// NOT every frame. Forwards the pass-owned `edge_shadow` storage view into
    /// [`MaterialPrepBindGroups::recreate_edge`] (the edge buffers + layout come
    /// from `ctx`). Disjoint field borrows: `edge_shadow` (shared) + `bind_groups`
    /// (mut).
    pub fn recreate_edge_bind_group(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let storage_view = self.edge_shadow.as_ref().map(|e| &e.storage_view);
        self.bind_groups.recreate_edge(ctx, storage_view)
    }

    pub fn render_edge(&self, ctx: &RenderContext) -> Result<()> {
        // cs_prep_edge is MSAA-only: its pipeline layout binds the *multisampled*
        // prep main BGL at group(0), so it must never run while the live prep main
        // bind group is single-sampled (that mismatch invalidates the whole frame's
        // command buffer). `set_anti_aliasing` now tears `material_edge_buffers`
        // down on an MSAA on→off flip, so the buffer-presence guard below already
        // no-ops when MSAA is off — but this pass keys off the live MSAA state
        // directly rather than trusting that invariant, mirroring the classify
        // pass's `if msaa` discipline. Defense-in-depth: an MSAA-only pass enforces
        // its own contract regardless of edge-buffer lifecycle.
        if ctx.anti_aliasing.msaa_sample_count.is_none() {
            return Ok(());
        }
        // Edge buffers exist ⟺ MSAA-on AND the device supports edge resolve
        // (see `set_anti_aliasing`) — absent means this frame legitimately has
        // no edge-resolve path, so skip.
        // Both must be live for the edge path; the edge bind group (built by
        // `recreate_edge`) binds the layout uniform, so we only need the buffers
        // handle here (for the indirect args_buffer at dispatch).
        let edge_buffers = match (ctx.material_edge_buffers, ctx.material_edge_layout_uniform) {
            (Some(b), Some(_)) => b,
            _ => return Ok(()),
        };
        // Past this point the edge path IS live — a missing pipeline/texture is
        // a broken invariant (cs_edge reads the compact texture this dispatch
        // fills; skipping silently would shade edges with garbage shadows).
        // `cs_prep_edge` is the same kernel in the full and the half module
        // (edge samples are always sampled at full resolution), so either
        // serves; prefer the configured resolution's.
        let half =
            ctx.shadows.config().mask_resolution == crate::shadows::ShadowMaskResolution::Half;
        let (preferred, other) = if half {
            (self.pipelines.half_edge, self.pipelines.edge)
        } else {
            (self.pipelines.edge, self.pipelines.half_edge)
        };
        let compiled = |key: ComputePipelineKey| ctx.pipelines.compute.get(key).is_ok();
        let edge_pipeline_key = preferred
            .filter(|k| compiled(*k))
            .or(other.filter(|k| compiled(*k)))
            .or(preferred)
            .ok_or(crate::error::AwsmError::PipelineVariantNotCompiled(
                "cs_prep_edge (edge buffers live but the edge prep pipeline never compiled)",
            ))?;
        let pipeline = ctx.pipelines.compute.get(edge_pipeline_key)?;
        let bind_group = self.bind_groups.get_bind_group()?;
        let lights_bind_group = self.bind_groups.get_lights_bind_group()?;
        let shadows_bind_group = self.bind_groups.get_shadows_bind_group()?;

        // group(3): edge_data (RO) + edge_layout + edge_shadow_out (storage
        // write). Cached + rebuilt only on edge-buffer / view / MSAA events via
        // `MaterialPrepBindGroups::recreate_edge` (was rebuilt inline every
        // frame). A missing group here would mean an edge dispatch was reached
        // without a recreate — the getter surfaces that as an error.
        let edge_bind_group = self.bind_groups.get_edge_bind_group()?;

        let compute_pass = ctx.command_encoder.begin_compute_pass(Some(
            &ComputePassDescriptor::new(Some("Material Prep Edge Pass"))
                .with_timestamp_writes_opt(
                    ctx.gpu_timestamps
                        .and_then(|t| t.writes_for_compute("Material Prep Edge")),
                )
                .into(),
        ));
        compute_pass.set_pipeline(pipeline);
        compute_pass.set_bind_group(0, bind_group, None)?;
        compute_pass.set_bind_group(1, lights_bind_group, None)?;
        compute_pass.set_bind_group(2, shadows_bind_group, None)?;
        compute_pass.set_bind_group(3, edge_bind_group, None)?;
        // Indirect over edge_count via the final_blend_args cell (workgroup_size
        // 64; the cell's workgroup_count_x = ceil(edge_count / 64), set by
        // classify — already sized for all edges).
        compute_pass.dispatch_workgroups_indirect_with_u32(
            &edge_buffers.args_buffer,
            MaterialEdgeBuffers::final_blend_args_offset(),
        );
        compute_pass.end();
        Ok(())
    }

    /// Optional shadow-visibility denoise blur. A single separable, edge-aware
    /// (depth-stopped) screen-space pass over `prep_shadow_visibility`: H writes
    /// the temp, V writes back, so the opaque reader's binding never changes.
    /// Smooths the residual soft/PCSS penumbra speckle for ALL shadowed lights
    /// at once (cost independent of light count). Skipped entirely when the
    /// runtime `ShadowsConfig::denoise` toggle is off. Inserted between
    /// `cs_prep`/`cs_prep_edge` and the opaque pass (compute passes in one
    /// encoder are ordered, so the write→read is safe with no explicit barrier).
    pub fn render_blur(&self, ctx: &RenderContext) -> Result<()> {
        if !ctx.shadows.config().denoise {
            return Ok(());
        }
        // Nothing casts → `prep_shadow_visibility` is all-1.0; blurring it is a
        // no-op. Skip the two full-screen dispatches (matches how the shadow
        // generation pass itself short-circuits on `any_active()`).
        if !ctx.shadows.any_active() {
            return Ok(());
        }
        let msaa = ctx.anti_aliasing.msaa_sample_count.is_some();
        let keys = if msaa {
            (
                self.pipelines.blur_h_multisampled,
                self.pipelines.blur_v_multisampled,
            )
        } else {
            (
                self.pipelines.blur_h_singlesampled,
                self.pipelines.blur_v_singlesampled,
            )
        };
        let (h_key, v_key) = match keys {
            (Some(h), Some(v)) => (h, v),
            _ => {
                // Denoise was enabled at runtime and the config-ensure that
                // compiles the blur pair hasn't run yet — skip the blur (the
                // un-denoised visibility is still correct) with a one-shot
                // warn, mirroring the shadow pass's not-compiled discipline.
                if !self.blur_warned.replace(true) {
                    tracing::warn!(
                        "shadow denoise blur pipelines not compiled for the live MSAA branch — \
                         skipping the blur until the next commit_load / config ensure"
                    );
                }
                return Ok(());
            }
        };
        self.blur_warned.set(false);
        let h_pipeline = ctx.pipelines.compute.get(h_key)?;
        let v_pipeline = ctx.pipelines.compute.get(v_key)?;
        let h_bind_group = self.bind_groups.get_blur_h_bind_group()?;
        let v_bind_group = self.bind_groups.get_blur_v_bind_group()?;

        // 16×16 workgroups (shared-memory tiles — see the blur shader).
        let workgroups_x = ctx.render_texture_views.render_size.0.div_ceil(16);
        let workgroups_y = ctx.render_texture_views.render_size.1.div_ceil(16);

        // Horizontal: prep_shadow_visibility → temp.
        {
            let compute_pass = ctx.command_encoder.begin_compute_pass(Some(
                &ComputePassDescriptor::new(Some("Shadow Denoise Blur H"))
                    .with_timestamp_writes_opt(
                        ctx.gpu_timestamps
                            .and_then(|t| t.writes_for_compute("Shadow Denoise Blur H")),
                    )
                    .into(),
            ));
            compute_pass.set_pipeline(h_pipeline);
            compute_pass.set_bind_group(0, h_bind_group, None)?;
            compute_pass.dispatch_workgroups(workgroups_x, Some(workgroups_y), Some(1));
            compute_pass.end();
        }
        // Vertical: temp → prep_shadow_visibility (back in place).
        {
            let compute_pass = ctx.command_encoder.begin_compute_pass(Some(
                &ComputePassDescriptor::new(Some("Shadow Denoise Blur V"))
                    .with_timestamp_writes_opt(
                        ctx.gpu_timestamps
                            .and_then(|t| t.writes_for_compute("Shadow Denoise Blur V")),
                    )
                    .into(),
            ));
            compute_pass.set_pipeline(v_pipeline);
            compute_pass.set_bind_group(0, v_bind_group, None)?;
            compute_pass.dispatch_workgroups(workgroups_x, Some(workgroups_y), Some(1));
            compute_pass.end();
        }
        Ok(())
    }
}

impl PrepPipelineSlot {
    /// The bind group layouts of this slot's pipeline layout, in group order.
    /// The one place a prep pipeline layout is composed: `slot_cache_key`
    /// builds from it, and the storage-texture budget test checks it.
    pub fn group_layouts(self) -> Vec<PrepGroupLayout> {
        use PrepGroupLayout as G;
        let main = |multisampled: bool, velocity: bool| {
            vec![
                G::Main {
                    multisampled,
                    velocity,
                },
                G::Lights,
                G::Shadows,
            ]
        };
        let with = |mut groups: Vec<G>, last: G| {
            groups.push(last);
            groups
        };
        match self {
            Self::Main { multisampled } => main(multisampled, false),
            Self::MainVelocity => main(false, true),
            Self::Edge | Self::HalfEdge => with(main(true, false), G::Edge),
            Self::HalfMain { multisampled } => with(main(multisampled, false), G::HalfIn),
            Self::HalfMainVelocity => with(main(false, true), G::HalfIn),
            // Its own group 0: the main group's storage-texture outputs plus
            // its two would exceed the per-stage storage-texture limit.
            Self::HalfShadow { multisampled } => vec![
                G::HalfMain { multisampled },
                G::Lights,
                G::Shadows,
                G::HalfOut,
            ],
            Self::HalfShadowVelocity => vec![
                G::HalfMain {
                    multisampled: false,
                },
                G::Lights,
                G::Shadows,
                G::HalfOut,
            ],
            Self::BlurH { multisampled } | Self::BlurV { multisampled } => {
                vec![G::Blur { multisampled }]
            }
        }
    }

    /// `(entry point, multisampled, velocity, half)`: the entry point and,
    /// for the prep megashader's slots, its module. The blur slots' module
    /// is the blur shader (`multisampled` only).
    fn shader(self) -> (&'static str, bool, bool, bool) {
        match self {
            Self::Main { multisampled } => ("cs_prep", multisampled, false, false),
            Self::MainVelocity => ("cs_prep", false, true, false),
            Self::Edge => ("cs_prep_edge", true, false, false),
            Self::HalfMain { multisampled } => ("cs_prep", multisampled, false, true),
            Self::HalfMainVelocity => ("cs_prep", false, true, true),
            // The module `cs_prep` of the same branch uses, so the half path
            // compiles one megashader module.
            Self::HalfShadow { multisampled } => ("cs_prep_shadow_half", multisampled, false, true),
            Self::HalfShadowVelocity => ("cs_prep_shadow_half", false, true, true),
            Self::HalfEdge => ("cs_prep_edge", true, false, true),
            Self::BlurH { multisampled } => ("cs_blur_h", multisampled, false, false),
            Self::BlurV { multisampled } => ("cs_blur_v", multisampled, false, false),
        }
    }
}

/// Derives one prep pipeline's CACHE KEY — no compile; the key joins the
/// cross-renderer pool. The `shaders.get_key` await is a cache hit (the
/// pooled shader batch ran first). Layout: [`PrepPipelineSlot::group_layouts`].
async fn slot_cache_key(
    ctx: &mut RenderPassInitContext<'_>,
    bind_groups: &MaterialPrepBindGroups,
    slot: PrepPipelineSlot,
) -> Result<ComputePipelineCacheKey> {
    let pipeline_layout_key = ctx.pipeline_layouts.get_key(
        ctx.gpu,
        ctx.bind_group_layouts,
        PipelineLayoutCacheKey::new(
            slot.group_layouts()
                .into_iter()
                .map(|layout| bind_groups.layout_key_for(layout))
                .collect(),
        ),
    )?;
    let (entry_point, multisampled, velocity, half_res_shadows) = slot.shader();
    let msaa_sample_count = if multisampled { Some(4) } else { None };
    let shader_key = match slot {
        PrepPipelineSlot::BlurH { .. } | PrepPipelineSlot::BlurV { .. } => {
            ctx.shaders
                .get_key(
                    ctx.gpu,
                    ShaderCacheKeyShadowBlur {
                        msaa_sample_count,
                        max_shadow_casters: ctx.prep_config.clamped_k(),
                        radius: ctx.prep_config.clamped_denoise_radius(),
                        reverse_z: ctx.features.reverse_z,
                    },
                )
                .await?
        }
        _ => {
            ctx.shaders
                .get_key(
                    ctx.gpu,
                    ShaderCacheKeyMaterialPrep {
                        msaa_sample_count,
                        max_shadow_casters: ctx.prep_config.clamped_k(),
                        sscs_enabled: ctx.prep_config.sscs_enabled,
                        sscs_step_count: ctx.prep_config.sscs_step_count,
                        reverse_z: ctx.features.reverse_z,
                        velocity,
                        half_res_shadows,
                    },
                )
                .await?
        }
    };
    Ok(ComputePipelineCacheKey::new(shader_key, pipeline_layout_key).with_entry_point(entry_point))
}

impl crate::AwsmRenderer {
    /// TAA prep-pass fallback (03 §2.4), once per frame before the meta
    /// upload: pick the deforming meshes the velocity overlay redraws this
    /// frame (`render_passes::taa_overlay`), flag the non-rigid meshes it
    /// does not cover that deform now (their prep vector is the node's rigid
    /// motion only), and unflag the ones at rest (their vector is exact).
    /// No-op on every other path.
    pub(crate) fn update_non_rigid_gates(&mut self) {
        if !self
            .render_textures
            .formats
            .taa_prep_velocity(&self.anti_aliasing)
        {
            self.meshes.meta.clear_overlay_draws();
            return;
        }
        let deformed = crate::meshes::meta::DeformedThisFrame {
            skins: self.meshes.skins.take_deformed(),
            morphs: self.meshes.morphs.geometry.take_deformed(),
            instances: self.instances.take_deformed(),
        };
        // What the overlay covers: nothing without the pass; vertex hooks
        // only on a device with the storage buffers for them, and only once
        // the hook material's overlay variant is compiled (until then the
        // mesh stays reactive, as without the overlay).
        let overlay_pass = self.render_passes.taa_overlay.as_ref();
        let mut vertex_hooks = std::collections::HashSet::new();
        if let Some(pass) = overlay_pass.filter(|p| p.tier().vertex_hooks()) {
            for mesh_key in self.meshes.meta.non_rigid_vertex_hook_meshes() {
                let Ok(mesh) = self.meshes.get(mesh_key) else {
                    continue;
                };
                if pass.has_custom_vertex_variant(
                    self.materials.canonical_shader_id(mesh.material_key),
                ) {
                    vertex_hooks.insert(mesh_key);
                }
            }
        }
        let coverage = crate::meshes::meta::OverlayCoverage {
            plain: overlay_pass.is_some(),
            vertex_hooks: &vertex_hooks,
        };
        self.meshes
            .meta
            .update_non_rigid_gates(&deformed, &coverage);
    }

    /// Cost measurement: dispatch `cs_prep` `n` times per frame (1 =
    /// normal). The extra dispatches redo the same work into the same
    /// targets, so `(T(n) - T(1)) / (n - 1)` is one prep pass.
    #[doc(hidden)]
    pub fn set_debug_prep_repeat(&mut self, n: u32) {
        if let Some(prep) = self.render_passes.material_prep.as_ref() {
            prep.debug_repeat.set(n.max(1));
        }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::{MaterialPrepPipelines, PrepPipelineSlot};
    use crate::bind_group_layout::{
        storage_texture_counts, StageCounts, MAX_STORAGE_TEXTURES_PER_STAGE,
    };

    fn storage_textures(slot: PrepPipelineSlot) -> u32 {
        let mut counts = StageCounts::default();
        for layout in slot.group_layouts() {
            counts += storage_texture_counts(&layout.entries());
        }
        counts.max()
    }

    /// Every prep pipeline layout (full and half, MSAA and not, velocity,
    /// edge, blur) fits WebGPU's default `maxStorageTexturesPerShaderStage`.
    /// A layout over it fails `createPipelineLayout` on every device that
    /// offers only the default, and the scene does not load.
    #[test]
    fn prep_pipeline_layouts_fit_the_storage_texture_limit() {
        for slot in MaterialPrepPipelines::ALL_SLOTS {
            let n = storage_textures(slot);
            assert!(
                n <= MAX_STORAGE_TEXTURES_PER_STAGE,
                "{slot:?}: {n} storage textures in the compute stage (limit {MAX_STORAGE_TEXTURES_PER_STAGE})"
            );
        }
    }

    /// Every prep entry point uses only bindings its pipeline layout holds,
    /// with the layout's kind of resource: what `createComputePipeline`
    /// checks, and nothing else does before a device. (`cs_prep_shadow_half`
    /// has placeholders where the main group has bindings it must not use.)
    #[test]
    fn prep_entry_points_match_their_pipeline_layouts() {
        use crate::render_passes::material_prep::shader::{
            cache_key::{ShaderCacheKeyMaterialPrep, ShaderCacheKeyShadowBlur},
            template::{ShaderTemplateMaterialPrep, ShaderTemplateShadowBlur},
        };
        use awsm_renderer_core::bind_groups::{BindGroupLayoutResource, BufferBindingType};

        for slot in MaterialPrepPipelines::ALL_SLOTS {
            let (entry_point, multisampled, velocity, half_res_shadows) = slot.shader();
            let msaa_sample_count = if multisampled { Some(4) } else { None };
            let src = match slot {
                PrepPipelineSlot::BlurH { .. } | PrepPipelineSlot::BlurV { .. } => {
                    ShaderTemplateShadowBlur::try_from(&ShaderCacheKeyShadowBlur {
                        msaa_sample_count,
                        max_shadow_casters: 4,
                        radius: 4,
                        reverse_z: false,
                    })
                    .unwrap()
                    .into_source()
                    .unwrap()
                }
                _ => ShaderTemplateMaterialPrep::try_from(&ShaderCacheKeyMaterialPrep {
                    msaa_sample_count,
                    max_shadow_casters: 4,
                    // On, so the SSCS march's bindings are in use.
                    sscs_enabled: true,
                    sscs_step_count: 16,
                    reverse_z: false,
                    velocity,
                    half_res_shadows,
                })
                .unwrap()
                .into_source()
                .unwrap(),
            };
            let module = naga::front::wgsl::parse_str(&src)
                .unwrap_or_else(|e| panic!("{slot:?}: {}", e.emit_to_string(&src)));
            let info = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{slot:?}: {}", e.emit_to_string(&src)));
            let index = module
                .entry_points
                .iter()
                .position(|e| e.name == entry_point)
                .unwrap_or_else(|| panic!("{slot:?}: no entry point `{entry_point}`"));
            let uses = info.get_entry_point(index);
            let groups: Vec<_> = slot
                .group_layouts()
                .into_iter()
                .map(|layout| layout.entries())
                .collect();

            let mut used = 0;
            for (handle, var) in module.global_variables.iter() {
                let Some(binding) = var.binding.as_ref() else {
                    continue;
                };
                if uses[handle].is_empty() {
                    continue;
                }
                used += 1;
                let name = var.name.as_deref().unwrap_or("?");
                let at = format!(
                    "{slot:?} `{entry_point}`: `{name}` @group({}) @binding({})",
                    binding.group, binding.binding
                );
                let entry = groups
                    .get(binding.group as usize)
                    .and_then(|entries| entries.get(binding.binding as usize))
                    .unwrap_or_else(|| panic!("{at} is not in the pipeline layout"));
                let ok = match (&module.types[var.ty].inner, &entry.resource) {
                    (
                        naga::TypeInner::Image {
                            class: naga::ImageClass::Storage { .. },
                            ..
                        },
                        resource,
                    ) => matches!(resource, BindGroupLayoutResource::StorageTexture(_)),
                    (naga::TypeInner::Image { .. }, resource) => {
                        matches!(resource, BindGroupLayoutResource::Texture(_))
                    }
                    (naga::TypeInner::Sampler { .. }, resource) => {
                        matches!(resource, BindGroupLayoutResource::Sampler(_))
                    }
                    (_, BindGroupLayoutResource::Buffer(buffer)) => {
                        let storage = matches!(
                            buffer.binding_type,
                            Some(BufferBindingType::Storage)
                                | Some(BufferBindingType::ReadOnlyStorage)
                        );
                        storage == matches!(var.space, naga::AddressSpace::Storage { .. })
                    }
                    _ => false,
                };
                assert!(ok, "{at} does not match the layout's {:?}", entry.resource);
            }
            assert!(used > 0, "{slot:?} `{entry_point}` uses no binding");
        }
    }

    /// The half-resolution shadow pass binds its two outputs and no other
    /// storage texture; the half variant's `cs_prep` reads them sampled.
    #[test]
    fn half_shadow_pass_binds_only_its_outputs_as_storage() {
        for slot in [
            PrepPipelineSlot::HalfShadow { multisampled: true },
            PrepPipelineSlot::HalfShadow {
                multisampled: false,
            },
            PrepPipelineSlot::HalfShadowVelocity,
        ] {
            assert_eq!(storage_textures(slot), 2, "{slot:?}");
        }
        assert_eq!(
            storage_textures(PrepPipelineSlot::HalfMain {
                multisampled: false
            }),
            storage_textures(PrepPipelineSlot::Main {
                multisampled: false
            }),
        );
        assert_eq!(
            storage_textures(PrepPipelineSlot::HalfMainVelocity),
            storage_textures(PrepPipelineSlot::MainVelocity),
        );
    }
}
