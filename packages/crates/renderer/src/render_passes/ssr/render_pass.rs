//! SSR pass execution.
//!
//! One compute dispatch reads depth + `normal_tangent` + the resolved
//! single-sample `composite` HDR, marches the reflection ray (linear DDA), and
//! writes reflection-ONLY premultiplied color into the (half-res by default)
//! `ssr` target. [`SsrComposite`] then ADDITIVELY blends that over `composite`
//! with an edge-aware upsample, so bloom + the display pass see reflections in
//! the HDR. Writing to a separate target avoids a read-modify-write hazard, and
//! running post-resolve keeps the color source single-sample under MSAA.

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
        ssr::{bind_group::SsrBindGroups, composite::SsrComposite, pipeline::SsrPipelines},
        RenderPassInitContext,
    },
};

/// `SsrParams` — 128-byte uniform (32×f32): the live-tuning knobs (§5a) plus
/// the mirrored reflection-probe box (bytes 32..64 — copied from
/// `Lights::reflection_probe` each frame so the SSR miss fallback projects
/// identically to the material IBL path) and the mirrored world→cube
/// environment rotation (bytes 80..128 — copied from
/// `Lights::env_rotation_inv` for the same reason: a rotated environment must
/// look the same in an SSR miss as it does in the IBL fetch beside it).
/// Layout must match `struct SsrParams` in `ssr_wgsl/trace.wgsl`.
pub struct SsrParams {
    pub gpu_buffer: web_sys::GpuBuffer,
    raw_data: [u8; Self::BYTE_SIZE],
    /// `raw_data` is on the GPU: false until the first successful upload.
    uploaded: bool,
    uploader: MappedUploader,
    /// Monotonic write counter, packed into the last uniform slot. When
    /// temporal accumulation is on (`temporal_weight > 0`, a RUNTIME gate in
    /// the trace shader) the trace rotates its ray-march jitter by this so the
    /// per-pixel noise VARIES frame to frame and the history accumulation
    /// averages it out (a static jitter pattern would survive any amount of
    /// temporal blending).
    frame: u32,
    /// Added to `frame` in the uniform. Zero unless TAA is on (then
    /// [`crate::render_passes::taa::render_pass::TAA_JITTER_DECORRELATION_OFFSET`]):
    /// an AA change rebuilds this pass (`frame` restarts at 0) in the same call
    /// that resets the TAA camera jitter to phase 0, so without an offset the
    /// march rotation and the camera jitter would advance in lock-step and
    /// their patterns would correlate (03 §1.4). With TAA off the sequence is
    /// exactly what it was.
    frame_offset: u32,
}

impl SsrParams {
    pub const BYTE_SIZE: usize = 128;

    pub fn new(gpu: &AwsmRendererWebGpu, frame_offset: u32) -> Result<Self> {
        let gpu_buffer = gpu.create_buffer(
            &BufferDescriptor::new(
                Some("SsrParams"),
                Self::BYTE_SIZE,
                BufferUsage::new().with_uniform().with_copy_dst(),
            )
            .into(),
        )?;
        let mut params = Self {
            gpu_buffer,
            raw_data: [0; Self::BYTE_SIZE],
            uploaded: false,
            uploader: MappedUploader::new("SsrParams"),
            frame: 0,
            frame_offset,
        };
        params.pack(
            1.0,
            100.0,
            1.0,
            96.0,
            0.6,
            0.1,
            0.9,
            None,
            0,
            glam::Mat3::IDENTITY,
        );
        Ok(params)
    }

    #[allow(clippy::too_many_arguments)]
    fn pack(
        &mut self,
        intensity: f32,
        max_distance: f32,
        thickness: f32,
        max_steps: f32,
        spread_cutoff: f32,
        edge_fade: f32,
        temporal_weight: f32,
        probe: Option<crate::lights::ReflectionProbeBox>,
        bvh_instances: u32,
        env_rotation_inv: glam::Mat3,
    ) {
        self.raw_data[0..4].copy_from_slice(&intensity.to_ne_bytes());
        self.raw_data[4..8].copy_from_slice(&max_distance.to_ne_bytes());
        self.raw_data[8..12].copy_from_slice(&thickness.to_ne_bytes());
        self.raw_data[12..16].copy_from_slice(&max_steps.to_ne_bytes());
        self.raw_data[16..20].copy_from_slice(&spread_cutoff.to_ne_bytes());
        self.raw_data[20..24].copy_from_slice(&edge_fade.to_ne_bytes());
        self.raw_data[24..28].copy_from_slice(&temporal_weight.to_ne_bytes());
        // [28..32] = frame counter (as f32) for temporal jitter rotation.
        let frame = self.frame.wrapping_add(self.frame_offset);
        self.raw_data[28..32].copy_from_slice(&(frame as f32).to_ne_bytes());
        // [32..64] = reflection-probe box: center + enabled, half-extents +
        // pad. Zeroed = disabled (same convention as the lights info tail).
        self.raw_data[32..64].fill(0);
        if let Some(probe) = probe {
            for (i, v) in probe.center.iter().enumerate() {
                self.raw_data[32 + i * 4..36 + i * 4].copy_from_slice(&v.to_ne_bytes());
            }
            self.raw_data[44..48].copy_from_slice(&1.0f32.to_ne_bytes());
            for (i, v) in probe.half_extents.iter().enumerate() {
                self.raw_data[48 + i * 4..52 + i * 4].copy_from_slice(&v.to_ne_bytes());
            }
        }
        // [64..80] = bvh_meta: x = TLAS instance count (f32 — exact to 16M).
        self.raw_data[64..80].fill(0);
        self.raw_data[64..68].copy_from_slice(&(bvh_instances as f32).to_ne_bytes());
        // [80..128] = world→cube environment rotation, three vec4 columns
        // (xyz used, w pad), mirrored from `Lights::env_rotation_inv`. NOT
        // zero-filled first: identity is the neutral value here, and zeros
        // would collapse every miss-fallback direction to the origin.
        for c in 0..3usize {
            let col = env_rotation_inv.col(c);
            for r in 0..3usize {
                let off = 80 + c * 16 + r * 4;
                self.raw_data[off..off + 4].copy_from_slice(&col[r].to_ne_bytes());
            }
            // The .w padding lane.
            self.raw_data[80 + c * 16 + 12..80 + c * 16 + 16].fill(0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        intensity: f32,
        max_distance: f32,
        thickness: f32,
        max_steps: f32,
        spread_cutoff: f32,
        edge_fade: f32,
        temporal_weight: f32,
        probe: Option<crate::lights::ReflectionProbeBox>,
        bvh_instances: u32,
        env_rotation_inv: glam::Mat3,
    ) -> Result<()> {
        // The frame counter only rotates the march jitter when a temporal
        // pass accumulates it (temporal_weight > 0). Advancing it with
        // temporal OFF forced an 80-byte upload of otherwise-unchanged
        // params every frame — and the unchanged-bytes skip below then
        // makes a static configuration upload NOTHING per frame.
        if temporal_weight > 0.0 {
            self.frame = self.frame.wrapping_add(1);
        }
        let prev = self.raw_data;
        self.pack(
            intensity,
            max_distance,
            thickness,
            max_steps,
            spread_cutoff,
            edge_fade,
            temporal_weight,
            probe,
            bvh_instances,
            env_rotation_inv,
        );
        // The first write always uploads (the GPU buffer is created zeroed
        // and the seed above is only in the CPU copy), and a failed one is
        // tried again: `buffer::params_upload`.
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

/// The TLAS instance buffer for the software-BVH pass. `scratch` is the
/// pooled CPU staging (capacity kept across rebuilds); the GPU buffer grows
/// by doubling and flags `recreated` so the bind group rebuilds. Rebuild +
/// upload happen ONLY when `Meshes::bvh_tlas_revision` moves past
/// `built_revision` — a static scene does zero TLAS work per frame.
pub struct SsrTlas {
    pub gpu_buffer: web_sys::GpuBuffer,
    capacity: usize,
    pub scratch: Vec<u8>,
    uploader: crate::buffer::mapped_uploader::MappedUploader,
    pub recreated: bool,
    /// The `Meshes::bvh_tlas_revision` the current GPU contents were built
    /// from. 0 = never built.
    pub built_revision: u64,
    /// Instance count matching the current GPU contents (mirrored into
    /// `SsrParams` every frame — a uniform value, not an upload trigger).
    pub instance_count: u32,
}

impl SsrTlas {
    const INITIAL_BYTES: usize = 16 * 1024;

    fn create(gpu: &AwsmRendererWebGpu, size: usize) -> Result<web_sys::GpuBuffer> {
        Ok(gpu.create_buffer(
            &BufferDescriptor::new(
                Some("SsrTlas"),
                size,
                BufferUsage::new().with_storage().with_copy_dst(),
            )
            .into(),
        )?)
    }

    pub fn new(gpu: &AwsmRendererWebGpu) -> Result<Self> {
        Ok(Self {
            gpu_buffer: Self::create(gpu, Self::INITIAL_BYTES)?,
            capacity: Self::INITIAL_BYTES,
            scratch: Vec::new(),
            uploader: crate::buffer::mapped_uploader::MappedUploader::new("SsrTlas"),
            recreated: false,
            built_revision: 0,
            instance_count: 0,
        })
    }

    /// Upload this frame's instance bytes (from `scratch`). Grows by
    /// doubling; sets `recreated` when the buffer handle changed so the
    /// caller can fire `BindGroupCreate::SsrBvhBuffers`.
    pub fn write(&mut self, gpu: &AwsmRendererWebGpu) -> Result<()> {
        self.recreated = false;
        if self.scratch.is_empty() {
            return Ok(());
        }
        if self.scratch.len() > self.capacity {
            let mut new_cap = self.capacity.max(1);
            while new_cap < self.scratch.len() {
                new_cap *= 2;
            }
            gpu.replace_buffer(&mut self.gpu_buffer, Self::create(gpu, new_cap)?);
            self.capacity = new_cap;
            self.recreated = true;
        }
        self.uploader.write_dirty_ranges(
            gpu,
            &self.gpu_buffer,
            self.capacity,
            &self.scratch,
            &[(0, self.scratch.len())],
        )?;
        Ok(())
    }
}

pub struct SsrRenderPass {
    pub bind_groups: SsrBindGroups,
    pub pipelines: SsrPipelines,
    pub params: SsrParams,
    pub composite: SsrComposite,
    /// Per-frame TLAS instances for the software-BVH pass (allocated even
    /// when the axis is off — a 16 KB buffer — so the recreate plumbing
    /// needs no Option dance).
    pub tlas: SsrTlas,
}

impl SsrRenderPass {
    pub async fn new(ctx: &mut RenderPassInitContext<'_>) -> Result<Self> {
        let bind_groups = SsrBindGroups::new(ctx).await?;
        let pipelines = SsrPipelines::new(ctx, &bind_groups).await?;
        // Rebuilt by `set_anti_aliasing` on every AA change, so the TAA
        // state seen here is always the live one.
        let frame_offset = if ctx.anti_aliasing.taa.is_some() {
            crate::render_passes::taa::render_pass::TAA_JITTER_DECORRELATION_OFFSET
        } else {
            0
        };
        let params = SsrParams::new(ctx.gpu, frame_offset)?;
        let composite = SsrComposite::new(ctx).await?;
        let tlas = SsrTlas::new(ctx.gpu)?;
        Ok(Self {
            bind_groups,
            pipelines,
            params,
            composite,
            tlas,
        })
    }

    /// Trace reflections into the `ssr` target, spatially resolve (edge-aware
    /// 9-tap denoise) into `ssr_resolved`, temporally accumulate (history
    /// reproject + neighborhood clamp) into `ssr_final` when temporal is on,
    /// then additively composite the result over `composite`. `view_width` /
    /// `view_height` are the full-res viewport dims; when `half_res` the `ssr`
    /// target is half-res so all three dispatches cover the halved dimensions
    /// (¼ the rays).
    pub fn render(
        &self,
        ctx: &RenderContext,
        view_width: u32,
        view_height: u32,
        half_res: bool,
    ) -> Result<()> {
        self.composite.render_depth_copy(ctx)?;
        {
            let compute_pass = ctx.command_encoder.begin_compute_pass(Some(
                &ComputePassDescriptor::new(Some("SSR Trace + Resolve + Temporal"))
                    .with_timestamp_writes_opt(
                        ctx.gpu_timestamps.and_then(|t| t.writes_for_compute("SSR")),
                    )
                    .into(),
            ));
            // Trace dims match the `ssr` target: halved when half-res, through
            // the SAME `crate::size::half_extent` helper `RenderTexturesInner`
            // sizes the target with, so alloc and dispatch never drift.
            let (w, h) = if half_res {
                (
                    crate::size::half_extent(view_width),
                    crate::size::half_extent(view_height),
                )
            } else {
                (view_width.max(1), view_height.max(1))
            };

            // Software-BVH trace — BEFORE the screen-space trace, which
            // consumes its `ssr_bvh` output as the miss fallback (dispatch
            // ordering makes the storage writes visible, same as
            // trace→resolve below).
            if let Some(bvh) = self.pipelines.bvh_trace {
                compute_pass.set_pipeline(ctx.pipelines.compute.get(bvh)?);
                compute_pass.set_bind_group(0, self.bind_groups.bvh()?, None)?;
                compute_pass.dispatch_workgroups(w.div_ceil(8), Some(h.div_ceil(8)), Some(1));
            }

            compute_pass.set_pipeline(ctx.pipelines.compute.get(self.pipelines.trace)?);
            // Single non-parity trace group — the history ping-pong moved to
            // the temporal pass below.
            compute_pass.set_bind_group(0, self.bind_groups.trace()?, None)?;
            compute_pass.dispatch_workgroups(w.div_ceil(8), Some(h.div_ceil(8)), Some(1));

            // Spatial resolve — the edge-aware denoise between trace and
            // composite: reads the raw trace output + depth, writes the
            // smoothed reflection (rgb AND coverage) into `ssr_resolved` at
            // the same resolution / grid. Same compute-pass scope: WebGPU
            // usage scopes are per-dispatch in compute passes and dispatch
            // ordering makes the trace's storage writes visible here.
            compute_pass.set_pipeline(ctx.pipelines.compute.get(self.pipelines.resolve)?);
            compute_pass.set_bind_group(0, self.bind_groups.resolve()?, None)?;
            compute_pass.dispatch_workgroups(w.div_ceil(8), Some(h.div_ceil(8)), Some(1));

            // Temporal accumulation — history reproject + neighborhood clamp
            // over the RESOLVED reflection, writing `ssr_final` (the
            // composite's source) + this frame's history. Frame-parity bind
            // group selects which history texture is read vs written —
            // `ping_pong()` is reachable via the shared `RenderTextures` on
            // the RenderContext, mirroring the effects pass's selector. Same
            // compute-pass scope: dispatch ordering makes the resolve's
            // storage writes visible here.
            if let Some(temporal) = self.pipelines.temporal {
                compute_pass.set_pipeline(ctx.pipelines.compute.get(temporal)?);
                compute_pass.set_bind_group(
                    0,
                    self.bind_groups.temporal(ctx.render_textures.ping_pong())?,
                    None,
                )?;
                compute_pass.dispatch_workgroups(w.div_ceil(8), Some(h.div_ceil(8)), Some(1));
            }
            compute_pass.end();
        }

        // Composite: ADDITIVELY blend the reflection-only accumulated target
        // (`ssr_final` when temporal is on, else `ssr_resolved`) onto
        // `composite` (single-sample resolved HDR) via a fullscreen triangle.
        // Non-reflective pixels wrote 0 so they are untouched; a half-res
        // target edge-aware-upsamples in the shader.
        self.composite.render(ctx)?;
        Ok(())
    }
}
