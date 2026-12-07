//! Bloom build render pass execution.
//!
//! One compute pass, four step kinds (COD/Jimenez mip-pyramid bloom):
//! 1. **Prefilter** — composite (full-res) → pyramid mip 0, half-res, with a
//!    soft-knee threshold. Dispatched at mip-0 dims / 8.
//! 2. **Downsample** — pyramid mip N-1 → mip N for `N = 1..mip_count`, each a
//!    plain 13-tap Jimenez step. Dispatched at each destination mip dims / 8.
//! 3. **Upsample** — progressive 9-tap tent accumulation, coarsest → finest:
//!    `up[N-1] = down[N-1] + scatter · tent9(mip N)` into the ping-pong up
//!    pyramid. Dispatched at each destination mip dims / 8 (all tiny).
//! 4. **Combine** — one tent tap of the accumulated up-pyramid mip 0 into the
//!    full-res `bloom` target (this IS the wide glow), normalized by the
//!    total scatter weight. Dispatched at viewport dims / 8.
//!
//! All four coalesce into a single `begin_compute_pass`, mirroring the HZB
//! build; WebGPU inserts the storage-write→sample barriers between dispatches.

use awsm_renderer_core::{
    buffers::{BufferDescriptor, BufferUsage},
    command::compute_pass::ComputePassDescriptor,
    renderer::AwsmRendererWebGpu,
};

use crate::{
    buffer::mapped_uploader::MappedUploader,
    error::Result,
    render::RenderContext,
    render_passes::{
        bloom::{
            bind_group::BloomBindGroups,
            pipeline::BloomPipelines,
            stabilize::{BloomStabilize, BloomStabilizeParams},
            texture::BloomTexture,
        },
        RenderPassInitContext,
    },
};

/// `BloomParams` — 32-byte uniform: `threshold`, `knee`, `intensity`,
/// `scatter`, then [`BloomStabilizeParams`]' four (read only by the
/// stabilised prefilter, `stabilize.rs`; the other shaders declare the first
/// four). Seeded with sane defaults so bloom renders before any config is
/// wired.
pub struct BloomParams {
    pub gpu_buffer: web_sys::GpuBuffer,
    raw_data: [u8; Self::BYTE_SIZE],
    /// `raw_data` is on the GPU. False until the first [`Self::write`]: the
    /// buffer is created zeroed, and the seed below is only in `raw_data`.
    uploaded: bool,
    uploader: MappedUploader,
}

impl BloomParams {
    pub const BYTE_SIZE: usize = 32;

    pub fn new(gpu: &AwsmRendererWebGpu) -> Result<Self> {
        let gpu_buffer = gpu.create_buffer(
            &BufferDescriptor::new(
                Some("BloomParams"),
                Self::BYTE_SIZE,
                BufferUsage::new().with_uniform().with_copy_dst(),
            )
            .into(),
        )?;

        let mut params = Self {
            gpu_buffer,
            raw_data: [0; Self::BYTE_SIZE],
            uploaded: false,
            uploader: MappedUploader::new("BloomParams"),
        };
        // Seed with defaults so the pass renders sanely before config is wired.
        params.pack(1.0, 0.5, 1.0, 1.0, BloomStabilizeParams::OFF);
        Ok(params)
    }

    fn pack(
        &mut self,
        threshold: f32,
        knee: f32,
        intensity: f32,
        scatter: f32,
        stabilize: BloomStabilizeParams,
    ) {
        self.raw_data[0..4].copy_from_slice(&threshold.to_ne_bytes());
        self.raw_data[4..8].copy_from_slice(&knee.to_ne_bytes());
        self.raw_data[8..12].copy_from_slice(&intensity.to_ne_bytes());
        self.raw_data[12..16].copy_from_slice(&scatter.to_ne_bytes());
        self.raw_data[16..20].copy_from_slice(&stabilize.history_weight.to_ne_bytes());
        self.raw_data[20..24].copy_from_slice(&stabilize.guide_scale.to_ne_bytes());
        self.raw_data[24..28].copy_from_slice(&stabilize.miss_limit.to_ne_bytes());
        self.raw_data[28..32].copy_from_slice(&stabilize.guide_wide.to_ne_bytes());
    }

    /// Packs + uploads the params via the mapped-ring path. Skips the GPU
    /// write entirely when the packed bytes are unchanged — these values
    /// only move on user edits (and the stabilised prefilter's on a reset
    /// frame or a render-scale change), and an every-frame upload while
    /// bloom is merely ENABLED is pure idle work (house standard).
    pub fn write(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        threshold: f32,
        knee: f32,
        intensity: f32,
        scatter: f32,
        stabilize: BloomStabilizeParams,
    ) -> Result<()> {
        let prev = self.raw_data;
        self.pack(threshold, knee, intensity, scatter, stabilize);
        // The first write always uploads. (It used to be skipped when the
        // config equalled the seed, i.e. bloom at its default threshold 1,
        // knee 0.5, intensity 1, scatter 1: the buffer stayed zeroed, the
        // combine multiplied by an intensity of 0, and bloom was on and
        // invisible.) A failed upload is tried again: `buffer::params_upload`.
        let (uploader, gpu_buffer) = (&mut self.uploader, &self.gpu_buffer);
        crate::buffer::params_upload::upload_if_changed(
            &mut self.raw_data,
            &mut self.uploaded,
            prev,
            |bytes| {
                uploader.write_dirty_ranges(
                    gpu,
                    gpu_buffer,
                    Self::BYTE_SIZE,
                    bytes,
                    &[(0, Self::BYTE_SIZE)],
                )
            },
        )?;
        Ok(())
    }
}

pub struct BloomRenderPass {
    pub bind_groups: BloomBindGroups,
    pub pipelines: BloomPipelines,
    /// The bloom pyramid texture. Owned by the pass so resize logic stays
    /// local; `bind_groups.recreate` rebuilds against this.
    pub texture: BloomTexture,
    /// Live `BloomParams` uniform (threshold / knee / intensity / scatter).
    pub params: BloomParams,
    /// The prefilter blended over time: only while TAA is on with
    /// `TaaBloomSource::Stabilized` (built here or by
    /// `AwsmRenderer::sync_bloom_stabilize`). `None` otherwise: no shader,
    /// no texture, and the plain prefilter dispatches.
    pub stabilize: Option<BloomStabilize>,
    /// The stabilised prefilter did not compile on this device (logged
    /// once): the plain prefilter runs, i.e. `CurrentFrame`, and it is not
    /// tried again.
    pub stabilize_failed: bool,
}

impl BloomRenderPass {
    pub async fn new(ctx: &mut RenderPassInitContext<'_>) -> Result<Self> {
        let bind_groups = BloomBindGroups::new(ctx).await?;
        let pipelines = BloomPipelines::new(ctx, &bind_groups).await?;
        // Tiny initial allocation; the per-frame resize hook recreates against
        // the live viewport before the first dispatch.
        let texture = BloomTexture::new(ctx.gpu, 1, 1)?;
        let params = BloomParams::new(ctx.gpu)?;
        let (stabilize, stabilize_failed) = if wants_stabilize(ctx.anti_aliasing) {
            build_stabilize(ctx.gpu, ctx.features.reverse_z).await
        } else {
            (None, false)
        };
        Ok(Self {
            bind_groups,
            pipelines,
            texture,
            params,
            stabilize,
            stabilize_failed,
        })
    }

    /// Re-allocates the bloom pyramid to match the current viewport. Returns
    /// `true` when a new texture was created — the caller marks the dependent
    /// bind groups dirty in that case.
    pub fn ensure_size(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        view_width: u32,
        view_height: u32,
    ) -> Result<bool> {
        // BloomTexture stores mip 0 at HALF the viewport (`BloomTexture::new`
        // derives it via `size::half_extent`). Reconstructing the viewport as
        // `base * 2` would lose the low bit for any ODD viewport dimension —
        // e.g. 705 → base 353 → 353*2 = 706 ≠ 705 — leaving this check
        // perpetually false at odd sizes, rebuilding the pyramid AND marking
        // `TextureViewRecreate` (which rebuilds every texture-view-dependent
        // bind group in the renderer) EVERY frame. Instead halve the incoming
        // viewport through the SAME helper `new` uses and compare the bases, so
        // the round-trip is exact.
        let expected_base_w = crate::size::half_extent(view_width);
        let expected_base_h = crate::size::half_extent(view_height);
        // The stabilised prefilter's history is mip 0's size.
        let history_new = match self.stabilize.as_mut() {
            Some(stabilize) => stabilize.ensure_size(gpu, (expected_base_w, expected_base_h))?,
            None => false,
        };
        if self.texture.base_width == expected_base_w && self.texture.base_height == expected_base_h
        {
            return Ok(history_new);
        }
        // Explicitly release the old pyramid pair (two RGBA16F half-res mip
        // chains) — matching render_textures' destroy discipline instead of
        // waiting on JS GC to notice, which leaks VRAM across resizes.
        let old = std::mem::replace(
            &mut self.texture,
            BloomTexture::new(gpu, view_width, view_height)?,
        );
        old.destroy();
        Ok(true)
    }

    /// Builds the bloom pyramid + wide glow for the current frame:
    /// 1. Prefilter composite → pyramid mip 0.
    /// 2. Downsample mip 0 → 1, 1 → 2, …, mip_count-2 → mip_count-1.
    /// 3. Upsample (tent-accumulate) mip_count-1 → mip_count-2, …, 1 → 0 into
    ///    the ping-pong up pyramid.
    /// 4. Combine the accumulated up-pyramid mip 0 into the full-res bloom
    ///    target.
    ///
    /// `view_width` / `view_height` size the final combine dispatch (full-res).
    pub fn render(&self, ctx: &RenderContext, view_width: u32, view_height: u32) -> Result<()> {
        let compute_pass = ctx.command_encoder.begin_compute_pass(Some(
            &ComputePassDescriptor::new(Some("Bloom Build"))
                .with_timestamp_writes_opt(
                    ctx.gpu_timestamps
                        .and_then(|t| t.writes_for_compute("Bloom")),
                )
                .into(),
        ));

        // Prefilter — composite → pyramid mip 0 (half-res). Blended with
        // last frame's while the stabilised variant is on and bound.
        let stabilized = self.stabilize.as_ref().and_then(|s| s.active());
        match stabilized {
            Some((pipeline, bind_group)) => {
                compute_pass.set_pipeline(pipeline);
                compute_pass.set_bind_group(0, bind_group, None)?;
            }
            None => {
                compute_pass.set_pipeline(ctx.pipelines.compute.get(self.pipelines.prefilter)?);
                compute_pass.set_bind_group(0, self.bind_groups.prefilter()?, None)?;
            }
        }
        let (mip0_w, mip0_h) = self.texture.mip_dims(0);
        compute_pass.dispatch_workgroups(mip0_w.div_ceil(8), Some(mip0_h.div_ceil(8)), Some(1));

        // Downsample — mip 0→1, 1→2, …, N-2→N-1, all in the same pass.
        compute_pass.set_pipeline(ctx.pipelines.compute.get(self.pipelines.downsample)?);
        for transition in 0..(self.texture.mip_count.saturating_sub(1)) as usize {
            compute_pass.set_bind_group(0, self.bind_groups.downsample_at(transition)?, None)?;
            let (dst_w, dst_h) = self.texture.mip_dims((transition + 1) as u32);
            compute_pass.dispatch_workgroups(dst_w.div_ceil(8), Some(dst_h.div_ceil(8)), Some(1));
        }

        // Upsample — progressive tent accumulation, coarsest → finest:
        // up[d] = down[d] + scatter · tent9(source at d+1) for
        // d = mip_count-2 .. 0. ~5 extra dispatches over tiny mips; skipped
        // entirely when the pyramid has a single level.
        compute_pass.set_pipeline(ctx.pipelines.compute.get(self.pipelines.upsample)?);
        for d in (0..self.texture.mip_count.saturating_sub(1) as usize).rev() {
            compute_pass.set_bind_group(0, self.bind_groups.upsample_at(d)?, None)?;
            let (dst_w, dst_h) = self.texture.mip_dims(d as u32);
            compute_pass.dispatch_workgroups(dst_w.div_ceil(8), Some(dst_h.div_ceil(8)), Some(1));
        }

        // Combine — tent tap of the accumulated up-pyramid mip 0 into the
        // full-res bloom target.
        compute_pass.set_pipeline(ctx.pipelines.compute.get(self.pipelines.combine)?);
        compute_pass.set_bind_group(0, self.bind_groups.combine()?, None)?;
        let full_w = view_width.max(1);
        let full_h = view_height.max(1);
        compute_pass.dispatch_workgroups(full_w.div_ceil(8), Some(full_h.div_ceil(8)), Some(1));

        compute_pass.end();
        if stabilized.is_some() {
            if let Some(stabilize) = self.stabilize.as_ref() {
                // Recorded, not yet submitted: the history's parity moves in
                // `BloomStabilize::frame_submitted`.
                stabilize.recorded();
            }
        }
        Ok(())
    }
}

/// Bloom's prefilter is blended over time under this AA configuration.
pub(crate) fn wants_stabilize(anti_aliasing: &crate::anti_alias::AntiAliasing) -> bool {
    anti_aliasing
        .taa
        .as_ref()
        .is_some_and(|taa| taa.bloom_source == crate::taa::TaaBloomSource::Stabilized)
}

/// Build the stabilised prefilter. A shader or pipeline that does not
/// compile on this driver is not an error of the caller's
/// (`set_anti_aliasing`, `set_post_processing`): it is logged and bloom keeps
/// the plain prefilter (`CurrentFrame`'s result). Returns the pass and
/// whether it failed.
async fn build_stabilize(
    gpu: &AwsmRendererWebGpu,
    reverse_z: bool,
) -> (Option<BloomStabilize>, bool) {
    match BloomStabilize::new(gpu, reverse_z).await {
        Ok(stabilize) => (Some(stabilize), false),
        Err(err) => {
            tracing::warn!(
                "bloom: the stabilised prefilter (TaaBloomSource::Stabilized) failed to \
                 build; bloom reads this frame as with CurrentFrame: {err:?}"
            );
            (None, true)
        }
    }
}

impl crate::AwsmRenderer {
    /// Build the stabilised prefilter when bloom's pass exists and TAA is on
    /// with `TaaBloomSource::Stabilized`, and drop it otherwise. Called by
    /// `set_anti_aliasing`; a bloom pass built later builds its own
    /// (`BloomRenderPass::new`). Either change moves the prefilter between
    /// two bind groups, so the view-dependent groups are rebuilt.
    pub(crate) async fn sync_bloom_stabilize(&mut self) -> Result<()> {
        let want = wants_stabilize(&self.anti_aliasing);
        let Some(bloom) = self.render_passes.bloom.as_mut() else {
            return Ok(());
        };
        match (want, bloom.stabilize.is_some()) {
            (true, false) if !bloom.stabilize_failed => {
                let (stabilize, failed) = build_stabilize(&self.gpu, self.features.reverse_z).await;
                bloom.stabilize = stabilize;
                bloom.stabilize_failed = failed;
                self.bind_groups
                    .mark_create(crate::bind_groups::BindGroupCreate::TextureViewRecreate);
            }
            (false, true) => {
                if let Some(stabilize) = bloom.stabilize.take() {
                    stabilize.destroy();
                }
                self.bind_groups
                    .mark_create(crate::bind_groups::BindGroupCreate::TextureViewRecreate);
            }
            _ => {}
        }
        Ok(())
    }
}
