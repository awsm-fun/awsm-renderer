//! Bloom's prefilter blended over time (`TaaBloomSource::Stabilized`, the
//! default under TAA; `docs/TAA.md` §1, §3.14).
//!
//! Replaces the prefilter dispatch of the bloom build with
//! `shader/bloom_wgsl/prefilter_stabilized.wgsl`: this frame's prefilter
//! (the plain one, of the jittered HDR render) blended with last frame's,
//! and dropped where the TAA resolve's output says the image really changed.
//! The rest of the pyramid is untouched. The shader's header describes the
//! method; [`mirror`] (tests) is its decision logic on the CPU.
//!
//! Lazy and zero cost when off: this exists only while bloom is on AND TAA
//! is on with that source (`AwsmRenderer::sync_bloom_stabilize`, from
//! `set_anti_aliasing`; a bloom pass built under such a config builds it in
//! `BloomRenderPass::new`). Four mip-0-sized `rgba16float` textures
//! (ping-pong pairs: the stabilised prefilter with its frame count, and
//! per-texel state: two guides, the misses in a row with the longest run
//! seen and the speed class, the level of the recent hits), released again
//! once bloom has been off for [`IDLE_RELEASE_FRAMES`]. Self-contained like the RCAS
//! pass: one shader with its own layout and pipeline.
//!
//! Bookkeeping follows the TAA resolve's (`ResolveBookkeeping`): the
//! ping-pong parity flips when a frame that recorded the dispatch was
//! SUBMITTED, not when it was recorded, and the history counts as last
//! frame's only if the last submitted frame wrote it. Anything else (bloom
//! off for a while, a frame that failed, new textures, new bind groups not
//! built yet) makes the next dispatch start from this frame alone.

use std::{borrow::Cow, cell::Cell};

use askama::Template;
use awsm_renderer_core::{
    bind_groups::{
        BindGroupDescriptor, BindGroupEntry, BindGroupLayoutDescriptor, BindGroupLayoutEntry,
        BindGroupLayoutResource, BindGroupResource, BufferBindingLayout, BufferBindingType,
        SamplerBindingLayout, SamplerBindingType, StorageTextureAccess,
        StorageTextureBindingLayout, TextureBindingLayout,
    },
    buffers::BufferBinding,
    error::AwsmCoreError,
    pipeline::{
        layout::{PipelineLayoutDescriptor, PipelineLayoutKind},
        ComputePipelineDescriptor, ProgrammableStage,
    },
    renderer::AwsmRendererWebGpu,
    shaders::{ShaderModuleDescriptor, ShaderModuleExt},
    texture::{
        Extent3d, TextureDescriptor, TextureFormat, TextureSampleType, TextureUsage,
        TextureViewDimension,
    },
};

use crate::{error::Result, shaders::AwsmShaderError};

/// The shader (`bloom_wgsl/prefilter_stabilized.wgsl`): a template for the
/// camera include and the depth convention only.
#[derive(Template, Debug)]
#[template(path = "bloom_wgsl/prefilter_stabilized.wgsl", whitespace = "minimize")]
pub struct ShaderTemplateBloomPrefilterStabilized {
    pub reverse_z: bool,
}

impl ShaderTemplateBloomPrefilterStabilized {
    pub fn into_source(self) -> std::result::Result<String, AwsmShaderError> {
        self.render().map_err(AwsmShaderError::from)
    }
}

/// The shortest and the longest blend window, frames. The window is TAA's
/// jitter cycle (8 phases at native scale, 18 at 0.67, 32 at 0.5) held to
/// this range, and the range is one value: 8 consecutive phases already
/// spread over a render pixel, and a longer window lengthens what is left of
/// a removed source by as much. Measured on `bloom-post@thinstill` /
/// `@thinflash` at 1536x864 with a cap of 16: the halo's frame-to-frame
/// change at render scale 0.67 / 0.5 is 0.115 / 0.107 against 0.142 / 0.177
/// (the plain prefilter: 0.82 / 1.12), and a removed thin source's glow
/// lasts up to 20 frames against 8 (`docs/TAA.md` 7.8).
pub const WINDOW_MIN: f32 = 8.0;
pub const WINDOW_MAX: f32 = 8.0;

/// The guides are `log2(1 + guide_scale * value)` with `guide_scale` this
/// times the larger of the exposure and `1 / bloom_threshold`: a change is
/// judged by its ratio wherever the value is above a quarter of what is
/// white on screen or of the bloom threshold, whichever is lower.
pub const GUIDE_KNEE_SCALE: f32 = 4.0;

/// Render scale (render / post) below which the guide takes 25 taps.
pub const GUIDE_WIDE_BELOW_SCALE: f32 = 0.8;

/// Frames with bloom off after which the four textures are released.
pub const IDLE_RELEASE_FRAMES: u32 = 120;

/// What the shader's uniform carries besides bloom's own four values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BloomStabilizeParams {
    /// `1 - 1 / window`, or 0 on a frame that keeps no history.
    pub history_weight: f32,
    pub guide_scale: f32,
    /// Misses in a row after which a texel's own history ends: the window.
    pub miss_limit: f32,
    pub guide_wide: f32,
}

impl BloomStabilizeParams {
    /// Nothing stabilised (the pass is absent): the uniform's inert values.
    pub const OFF: Self = Self {
        history_weight: 0.0,
        guide_scale: GUIDE_KNEE_SCALE,
        miss_limit: WINDOW_MIN,
        guide_wide: 0.0,
    };

    /// `keep_history`: false on a reset frame. `exposure` is linear
    /// (`2^EV`), `threshold` the bloom threshold.
    pub fn new(
        keep_history: bool,
        render_width: u32,
        post_width: u32,
        exposure: f32,
        threshold: f32,
    ) -> Self {
        let window = history_window(crate::taa::jitter_phase_count(render_width, post_width));
        let scale = render_width.max(1) as f32 / post_width.max(1) as f32;
        Self {
            history_weight: if keep_history {
                1.0 - 1.0 / window
            } else {
                0.0
            },
            guide_scale: guide_scale(exposure, threshold),
            miss_limit: window,
            guide_wide: if scale < GUIDE_WIDE_BELOW_SCALE {
                1.0
            } else {
                0.0
            },
        }
    }
}

/// The blend window for a jitter cycle of `phase_count` frames.
pub fn history_window(phase_count: u32) -> f32 {
    (phase_count as f32).clamp(WINDOW_MIN, WINDOW_MAX)
}

/// `guide_scale` for a linear exposure and a bloom threshold; always finite
/// and positive, whatever it is given.
pub fn guide_scale(exposure: f32, threshold: f32) -> f32 {
    let exposure = if exposure.is_finite() { exposure } else { 1.0 };
    let per_threshold = if threshold.is_finite() && threshold > 1e-6 {
        1.0 / threshold
    } else {
        0.0
    };
    (GUIDE_KNEE_SCALE * exposure.max(per_threshold)).clamp(1e-3, 1e6)
}

/// What the stabilised prefilter reads besides bloom's own inputs.
pub struct BloomStabilizeInputs<'a> {
    /// TAA's motion vectors (render size).
    pub velocity: &'a web_sys::GpuTextureView,
    /// The resolve's own output (`taa_out`: before RCAS; bloom is recorded
    /// before the HUD is drawn over it).
    pub resolved: &'a web_sys::GpuTextureView,
    /// Scene depth (render size, single-sampled under TAA).
    pub depth: &'a web_sys::GpuTextureView,
    pub camera: &'a web_sys::GpuBuffer,
}

pub struct BloomStabilize {
    pipeline: web_sys::GpuComputePipeline,
    layout: web_sys::GpuBindGroupLayout,
    history: Option<History>,
    /// `[i]` reads pair `i` and writes pair `1 - i`.
    bind_groups: Option<[web_sys::GpuBindGroup; 2]>,
    state: Bookkeeping,
}

struct History {
    /// `[pair][0]` the stabilised prefilter, `[pair][1]` the per-texel state.
    textures: [[web_sys::GpuTexture; 2]; 2],
    views: [[web_sys::GpuTextureView; 2]; 2],
    size: (u32, u32),
}

/// When the history may be read, and which pair holds it. No GPU state, so
/// the rules are unit-tested.
#[derive(Debug, Default)]
pub(crate) struct Bookkeeping {
    /// The pair the next dispatch reads.
    parity: Cell<usize>,
    /// This frame recorded the dispatch.
    recorded: Cell<bool>,
    /// The last submitted frame wrote the pair `parity` names.
    live: Cell<bool>,
    /// Frames in a row with bloom off.
    idle_frames: Cell<u32>,
}

impl Bookkeeping {
    /// Start of a frame's upkeep. A recording that was never submitted (the
    /// frame failed) is forgotten, and with it the history: the pair it
    /// wrote is the one the next dispatch writes again.
    pub(crate) fn begin_frame(&self, bloom_on: bool) {
        if self.recorded.replace(false) {
            self.live.set(false);
        }
        if bloom_on {
            self.idle_frames.set(0);
        } else {
            self.live.set(false);
            self.idle_frames
                .set(self.idle_frames.get().saturating_add(1));
        }
    }

    pub(crate) fn recorded(&self) {
        self.recorded.set(true);
    }

    /// The frame was submitted. A frame without the dispatch leaves the
    /// history a frame old: not last frame's any more.
    pub(crate) fn submitted(&self) {
        if self.recorded.replace(false) {
            self.parity.set(1 - self.parity.get());
            self.live.set(true);
        } else {
            self.live.set(false);
        }
    }

    /// New textures or new bind groups: nothing to read.
    pub(crate) fn invalidate(&self) {
        self.live.set(false);
    }

    pub(crate) fn live(&self) -> bool {
        self.live.get()
    }

    pub(crate) fn parity(&self) -> usize {
        self.parity.get()
    }

    pub(crate) fn idle_frames(&self) -> u32 {
        self.idle_frames.get()
    }
}

impl BloomStabilize {
    /// Renders and compiles the shader and builds the pipeline. The textures
    /// are created by the first [`Self::ensure_size`].
    pub async fn new(gpu: &AwsmRendererWebGpu, reverse_z: bool) -> Result<Self> {
        let source = ShaderTemplateBloomPrefilterStabilized { reverse_z }.into_source()?;
        let shader = gpu.compile_shader(
            &ShaderModuleDescriptor::new(&source, Some("Bloom Prefilter Stabilized shader")).into(),
        );
        shader.validate_shader().await?;
        let compute_only = |binding: u32, resource| {
            BindGroupLayoutEntry::new(binding, resource).with_visibility_compute()
        };
        let texture = |sample_type| {
            BindGroupLayoutResource::Texture(
                TextureBindingLayout::new()
                    .with_sample_type(sample_type)
                    .with_view_dimension(TextureViewDimension::N2d)
                    .with_multisampled(false),
            )
        };
        let storage = || {
            BindGroupLayoutResource::StorageTexture(
                StorageTextureBindingLayout::new(TextureFormat::Rgba16float)
                    .with_view_dimension(TextureViewDimension::N2d)
                    .with_access(StorageTextureAccess::WriteOnly),
            )
        };
        let uniform = || {
            BindGroupLayoutResource::Buffer(
                BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
            )
        };
        let layout = gpu.create_bind_group_layout(
            &BindGroupLayoutDescriptor::new(Some("Bloom Prefilter Stabilized layout"))
                .with_entries(vec![
                    // 0 this frame's HDR render
                    compute_only(0, texture(TextureSampleType::Float)),
                    compute_only(
                        1,
                        BindGroupLayoutResource::Sampler(
                            SamplerBindingLayout::new()
                                .with_binding_type(SamplerBindingType::Filtering),
                        ),
                    ),
                    compute_only(2, uniform()),
                    // 3 pyramid mip 0
                    compute_only(3, storage()),
                    // 4 last frame's history (loaded), 5 this frame's
                    compute_only(4, texture(TextureSampleType::UnfilterableFloat)),
                    compute_only(5, storage()),
                    // 6 velocity (rg16float, or rg32float on the prep
                    // fallback: loaded, never filtered)
                    compute_only(6, texture(TextureSampleType::UnfilterableFloat)),
                    // 7 the resolve's output
                    compute_only(7, texture(TextureSampleType::Float)),
                    // 8 last frame's per-texel state (loaded), 9 this frame's
                    compute_only(8, texture(TextureSampleType::UnfilterableFloat)),
                    compute_only(9, storage()),
                    // 10 camera, 11 depth
                    compute_only(10, uniform()),
                    compute_only(11, texture(TextureSampleType::Depth)),
                ])
                .into(),
        )?;
        let pipeline_layout = gpu.create_pipeline_layout(
            &PipelineLayoutDescriptor::new(
                Some("Bloom Prefilter Stabilized pipeline layout"),
                vec![layout.clone()],
            )
            .into(),
        );
        let pipeline = gpu
            .create_compute_pipeline(
                &ComputePipelineDescriptor::new(
                    ProgrammableStage::new(&shader, None),
                    PipelineLayoutKind::Custom(&pipeline_layout),
                    Some("Bloom Prefilter Stabilized"),
                )
                .into(),
            )
            .await?;
        Ok(Self {
            pipeline,
            layout,
            history: None,
            bind_groups: None,
            state: Bookkeeping::default(),
        })
    }

    /// Once per frame, before anything else here, bloom on or off. Returns
    /// `true` when the textures were released (bloom off for
    /// [`IDLE_RELEASE_FRAMES`]): nothing binds them any more, but the caller
    /// rebuilds bloom's bind groups all the same when they come back.
    pub fn begin_frame(&mut self, bloom_on: bool) -> bool {
        self.state.begin_frame(bloom_on);
        if self.state.idle_frames() >= IDLE_RELEASE_FRAMES && self.history.is_some() {
            self.release();
            return true;
        }
        false
    }

    fn release(&mut self) {
        self.bind_groups = None;
        self.state.invalidate();
        if let Some(history) = self.history.take() {
            for texture in history.textures.into_iter().flatten() {
                texture.destroy();
            }
        }
    }

    /// (Re)creates the textures for pyramid mip 0 of `size`. Returns `true`
    /// when they are new: the bind groups must be rebuilt.
    pub fn ensure_size(&mut self, gpu: &AwsmRendererWebGpu, size: (u32, u32)) -> Result<bool> {
        let size = (size.0.max(1), size.1.max(1));
        if self.history.as_ref().is_some_and(|h| h.size == size) {
            return Ok(false);
        }
        let create = |label: &str| -> Result<(web_sys::GpuTexture, web_sys::GpuTextureView)> {
            let texture = gpu.create_texture(
                &TextureDescriptor::new(
                    TextureFormat::Rgba16float,
                    Extent3d::new(size.0, Some(size.1), Some(1)),
                    TextureUsage::new()
                        .with_storage_binding()
                        .with_texture_binding(),
                )
                .with_label(label)
                .into(),
            )?;
            let view = texture.create_view().map_err(|e| {
                AwsmCoreError::create_texture_view(format!("{label}: {e:?}").into())
            })?;
            Ok((texture, view))
        };
        let (h0, hv0) = create("Bloom History 0")?;
        let (a0, av0) = create("Bloom History State 0")?;
        let (h1, hv1) = create("Bloom History 1")?;
        let (a1, av1) = create("Bloom History State 1")?;
        self.release();
        self.history = Some(History {
            textures: [[h0, a0], [h1, a1]],
            views: [[hv0, av0], [hv1, av1]],
            size,
        });
        Ok(true)
    }

    /// Rebuild both bind groups (`None` inputs: TAA's views are not there,
    /// so the plain prefilter runs).
    pub fn recreate(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        sampler: &web_sys::GpuSampler,
        params_buffer: &web_sys::GpuBuffer,
        composite: &web_sys::GpuTextureView,
        mip0: &web_sys::GpuTextureView,
        inputs: Option<BloomStabilizeInputs<'_>>,
    ) {
        self.bind_groups = None;
        let (Some(history), Some(inputs)) = (self.history.as_ref(), inputs) else {
            self.state.invalidate();
            return;
        };
        let view =
            |v: &web_sys::GpuTextureView| BindGroupResource::TextureView(Cow::Owned(v.clone()));
        let group = |read: usize| {
            let write = 1 - read;
            let entries = vec![
                BindGroupEntry::new(0, view(composite)),
                BindGroupEntry::new(1, BindGroupResource::Sampler(sampler)),
                BindGroupEntry::new(
                    2,
                    BindGroupResource::Buffer(BufferBinding::new(params_buffer)),
                ),
                BindGroupEntry::new(3, view(mip0)),
                BindGroupEntry::new(4, view(&history.views[read][0])),
                BindGroupEntry::new(5, view(&history.views[write][0])),
                BindGroupEntry::new(6, view(inputs.velocity)),
                BindGroupEntry::new(7, view(inputs.resolved)),
                BindGroupEntry::new(8, view(&history.views[read][1])),
                BindGroupEntry::new(9, view(&history.views[write][1])),
                BindGroupEntry::new(
                    10,
                    BindGroupResource::Buffer(BufferBinding::new(inputs.camera)),
                ),
                BindGroupEntry::new(11, view(inputs.depth)),
            ];
            gpu.create_bind_group(
                &BindGroupDescriptor::new(
                    &self.layout,
                    Some("Bloom Prefilter Stabilized"),
                    entries,
                )
                .into(),
            )
        };
        self.bind_groups = Some([group(0), group(1)]);
    }

    /// Whether this frame's dispatch may read the history: the last
    /// submitted frame wrote it, and TAA's own resolve does not reset.
    pub fn keeps_history(&self, taa_resets: bool) -> bool {
        !taa_resets && self.state.live() && self.bind_groups.is_some()
    }

    /// The pipeline and this frame's bind group, once the groups exist.
    pub fn active(&self) -> Option<(&web_sys::GpuComputePipeline, &web_sys::GpuBindGroup)> {
        self.bind_groups
            .as_ref()
            .map(|groups| (&self.pipeline, &groups[self.state.parity()]))
    }

    /// This frame recorded [`Self::active`]'s dispatch.
    pub fn recorded(&self) {
        self.state.recorded();
    }

    /// The frame was submitted (every frame, with or without the dispatch).
    pub fn frame_submitted(&self) {
        self.state.submitted();
    }

    pub fn destroy(mut self) {
        self.release();
    }
}

/// The shader's decision logic on the CPU, in one dimension: a row of render
/// pixels sampled once a frame at the jitter's x offset, the prefilter's
/// kernel projected onto that row, and the two histories. `Logic::V1` is the
/// first version of this pass (one fetch along the brightest pixel's vector,
/// a guide of `m / (1 + m)`), kept to show what each rule changed.
///
/// Keep `Logic::Current` in step with `prefilter_stabilized.wgsl` by hand;
/// the constants are pinned by `mirror_constants_are_the_shaders`.
#[cfg(test)]
pub(crate) mod mirror {
    pub const GUIDE_LO: f32 = 0.25;
    pub const GUIDE_HI: f32 = 1.0;
    pub const GUIDE_BLEND: f32 = 0.25;
    pub const GUIDE_BROAD: f32 = 0.95;
    pub const GUIDE_BROAD_LO: f32 = 0.02;
    pub const FLAT_LO: f32 = 0.02;
    pub const FLAT_HI: f32 = 0.1;
    pub const SPEED_LO: f32 = 0.15;
    pub const SPEED_HI: f32 = 0.75;
    pub const GUIDE_MIN_WEIGHT: f32 = 0.05;
    pub const MISS_RATIO: f32 = 0.5;
    pub const MISS_FADE: f32 = 2.0;
    pub const LEVEL_RATIO: f32 = 4.0;
    pub const MISS_SLACK: f32 = 2.0;
    pub const MISS_MAX: f32 = 15.0;

    /// What one jittered sample of the scene returns.
    #[derive(Clone, Copy)]
    pub struct Sample {
        pub radiance: f32,
        /// The velocity target's value, render pixels a frame (0 for sky).
        pub velocity: f32,
        pub sky: bool,
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    pub enum Logic {
        /// No blend: `CurrentFrame`.
        Plain,
        V1,
        Current,
    }

    pub struct Sim {
        pub logic: Logic,
        /// Render pixels (the row); mip 0 has half as many texels.
        pub pixels: usize,
        pub threshold: f32,
        pub knee: f32,
        pub params: super::BloomStabilizeParams,
        /// The sky's vector (camera rotation), render pixels a frame.
        pub sky_velocity: f32,
        /// The guide cannot see the scene (the resolved image is the
        /// background's): the worst case for a removed source.
        pub guide_blind: Option<f32>,
        history: Vec<f32>,
        /// Current: the number of frames each texel's history averages.
        counts: Vec<f32>,
        /// Current: guide (brightest), guide (mean), misses, class. V1: guide.
        aux: Vec<[f32; 4]>,
        /// Current: the level of each texel's recent hits.
        levels: Vec<f32>,
        /// Current: the longest run of misses each texel has seen.
        gaps: Vec<f32>,
    }

    fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
        let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }

    /// Halton base 2 of `(frame % phases) + 1`, minus 0.5: the jitter's x.
    pub fn jitter(frame: u32, phases: u32) -> f32 {
        let mut i = (frame % phases) + 1;
        let (mut f, mut r) = (0.5f32, 0.0f32);
        while i > 0 {
            if i & 1 == 1 {
                r += f;
            }
            f *= 0.5;
            i >>= 1;
        }
        r - 0.5
    }

    impl Sim {
        pub fn new(logic: Logic, pixels: usize) -> Self {
            Self {
                logic,
                pixels,
                threshold: 1.0,
                knee: 0.5,
                params: super::BloomStabilizeParams::new(true, 1920, 1920, 1.0, 1.0),
                sky_velocity: 0.0,
                guide_blind: None,
                history: vec![0.0; pixels / 2],
                counts: vec![0.0; pixels / 2],
                aux: vec![[0.0, 0.0, 0.0, 1.0]; pixels / 2],
                levels: vec![0.0; pixels / 2],
                gaps: vec![0.0; pixels / 2],
            }
        }

        fn soft_threshold(&self, v: f32) -> f32 {
            let knee = self.knee.max(1e-4);
            let mut soft = (v - self.threshold + knee).clamp(0.0, 2.0 * knee);
            soft = soft * soft / (4.0 * knee + 1e-5);
            v * soft.max(v - self.threshold) / v.max(1e-5)
        }

        /// One frame: mip 0 after the prefilter. `scene(x, frame)` is the
        /// scene at render-pixel coordinate `x`.
        pub fn step(&mut self, frame: u32, scene: &dyn Fn(f32, u32) -> Sample) -> Vec<f32> {
            let n = self.pixels;
            let j = jitter(frame, 8);
            let cur: Vec<Sample> = (0..n).map(|i| scene(i as f32 + 0.5 + j, frame)).collect();
            // The resolved image: the pixel's average in display space, as
            // the resolve builds it (so a thin bright source is compressed).
            let resolved: Vec<f32> = (0..n)
                .map(|i| {
                    if let Some(bg) = self.guide_blind {
                        return bg;
                    }
                    let t = (0..16)
                        .map(|k| {
                            let c = scene(i as f32 + (k as f32 + 0.5) / 16.0, frame).radiance;
                            c / (1.0 + c)
                        })
                        .sum::<f32>()
                        / 16.0;
                    t / (1.0 - t.min(0.9995))
                })
                .collect();
            let px = |i: isize| i.clamp(0, n as isize - 1) as usize;
            // The kernel's five columns: offset (source texels) and weight;
            // the centre first, as the shader tries its taps.
            const TAPS: [(isize, f32); 5] =
                [(0, 0.25), (-1, 0.25), (1, 0.25), (-2, 0.125), (2, 0.125)];
            let texels = n / 2;
            let (old_history, old_aux) = (self.history.clone(), self.aux.clone());
            let old_counts = self.counts.clone();
            let old_levels = self.levels.clone();
            let old_gaps = self.gaps.clone();
            let mut out = vec![0.0; texels];
            for k in 0..texels {
                let base = 2 * k as isize;
                let tap =
                    |o: isize| 0.5 * (cur[px(base + o)].radiance + cur[px(base + o + 1)].radiance);
                let current =
                    self.soft_threshold(TAPS.iter().map(|(o, w)| tap(*o) * w).sum::<f32>());
                let res_tap =
                    |o: isize| 0.5 * (resolved[px(base + o)] + resolved[px(base + o + 1)]);
                let brightest = |o: isize| {
                    let (a, b) = (px(base + o), px(base + o + 1));
                    if cur[b].radiance > cur[a].radiance {
                        cur[b]
                    } else {
                        cur[a]
                    }
                };
                // Linear fetch of texel position `k - v / 2`.
                let fetch = |v: f32| {
                    let pos = k as f32 - v / 2.0;
                    if !(0.0..=(texels - 1) as f32).contains(&pos) {
                        return None;
                    }
                    let i0 = pos.floor() as usize;
                    let i1 = (i0 + 1).min(texels - 1);
                    let f = pos - pos.floor();
                    Some((i0, i1, 1.0 - f, f))
                };
                let outside = |g: f32, blended: f32, s0: f32, s1: f32, w0: f32, w1: f32| {
                    let a = if w0 > GUIDE_MIN_WEIGHT { s0 } else { blended };
                    let b = if w1 > GUIDE_MIN_WEIGHT { s1 } else { blended };
                    (a.min(b) - g).max(g - a.max(b)).max(0.0)
                };
                match self.logic {
                    Logic::Plain => out[k] = current,
                    Logic::V1 => {
                        let m = res_tap(-2).max(res_tap(0)).max(res_tap(2));
                        let guide = m / (1.0 + m);
                        let mut top = (f32::MIN, 0isize);
                        for (o, w) in TAPS {
                            if tap(o) * w > top.0 {
                                top = (tap(o) * w, o);
                            }
                        }
                        // Sky: the cleared target's zero.
                        let v = brightest(top.1).velocity;
                        let mut weight = 0.875 * (1.0 - smoothstep(0.15, 0.75, v.abs()));
                        let mut history = 0.0;
                        match fetch(v) {
                            Some((i0, i1, w0, w1)) if weight > 0.0 => {
                                history = old_history[i0] * w0 + old_history[i1] * w1;
                                let blended = old_aux[i0][0] * w0 + old_aux[i1][0] * w1;
                                let off =
                                    outside(guide, blended, old_aux[i0][0], old_aux[i1][0], w0, w1);
                                weight *= 1.0 - smoothstep(0.02, 0.08, off);
                            }
                            _ => weight = 0.0,
                        }
                        out[k] = current + (history - current) * weight;
                        self.aux[k][0] = guide;
                    }
                    Logic::Current => {
                        let taps = [res_tap(-2), res_tap(0), res_tap(2)];
                        let log = |v: f32| (1.0 + self.params.guide_scale * v).log2();
                        // Two neighbouring guide taps at the brightest one's
                        // level: broad in the resolved image (the shader's
                        // 2 x 2 block, in one dimension).
                        let top_tap = taps.iter().cloned().fold(0.0, f32::max);
                        let block = taps[0].min(taps[1]).max(taps[1].min(taps[2]));
                        let broad = block >= GUIDE_BROAD * top_tap
                            && block > self.threshold - self.knee.max(1e-4);
                        let broad_gain = if broad {
                            GUIDE_LO / GUIDE_BROAD_LO
                        } else {
                            1.0
                        };
                        let own_now = if self.params.history_weight > 0.0 {
                            old_history[k]
                        } else {
                            0.0
                        };
                        let idle = current <= 0.0 && own_now <= 0.0;
                        let guide = if idle {
                            [0.0, 0.0]
                        } else {
                            [
                                log(taps.iter().cloned().fold(0.0, f32::max)),
                                log(taps.iter().sum::<f32>() / 3.0),
                            ]
                        };
                        let above = |v: f32| (v - (self.threshold - self.knee.max(1e-4))).max(0.0);
                        let (mut keep, mut history, mut misses, mut class) = (0.0, 0.0, 0.0, 1.0);
                        let mut stored = 0.0;
                        let mut gap = 0.0f32;
                        // The brightest tap, without its kernel weight.
                        let level_now = TAPS.iter().map(|(o, _)| tap(*o)).fold(0.0, f32::max);
                        let level_min = TAPS.iter().map(|(o, _)| tap(*o)).fold(f32::MAX, f32::min);
                        let mut level = level_now;
                        let mut guide_store = guide;
                        let fade = 0.707_106_77f32.powf(1.0 / self.params.miss_limit.max(1.0));
                        if idle {
                            misses = (old_aux[k][2] + 1.0).min(MISS_MAX);
                            gap = old_gaps[k];
                        } else if self.params.history_weight > 0.0 {
                            let own = old_history[k];
                            let own_aux = old_aux[k];
                            let mut top = (above(tap(0)) * 0.25, 0isize);
                            for (o, w) in &TAPS[1..] {
                                if above(tap(*o)) * w > top.0 {
                                    top = (above(tap(*o)) * w, *o);
                                }
                            }
                            let miss = current < MISS_RATIO * own;
                            if top.0 > 0.0 && !miss {
                                gap = if own_aux[2] >= MISS_MAX {
                                    0.0
                                } else {
                                    own_aux[2].max(old_gaps[k])
                                };
                                let best = brightest(top.1);
                                let v = if best.sky {
                                    self.sky_velocity
                                } else {
                                    best.velocity
                                };
                                let mut speed_keep = 0.0;
                                let mut fetched = None;
                                if v.is_finite() {
                                    speed_keep = 1.0 - smoothstep(SPEED_LO, SPEED_HI, v.abs());
                                    if v.abs() < SPEED_HI {
                                        fetched = fetch(v);
                                    }
                                }
                                class = if speed_keep >= 0.5 { 1.0 } else { 0.0 };
                                if let Some((i0, i1, w0, w1)) = fetched {
                                    history = old_history[i0] * w0 + old_history[i1] * w1;
                                    stored = old_counts[i0] * w0 + old_counts[i1] * w1;
                                    let off = (0..2)
                                        .map(|c| {
                                            let (s0, s1) = (old_aux[i0][c], old_aux[i1][c]);
                                            outside(guide[c], s0 * w0 + s1 * w1, s0, s1, w0, w1)
                                                * if c == 0 { broad_gain } else { 1.0 }
                                        })
                                        .fold(0.0, f32::max);
                                    let guide_keep = 1.0 - smoothstep(GUIDE_LO, GUIDE_HI, off);
                                    let flat_keep = smoothstep(
                                        FLAT_LO,
                                        FLAT_HI,
                                        1.0 - level_min / level_now.max(1e-6),
                                    );
                                    keep = speed_keep * guide_keep * flat_keep;
                                    for c in 0..2 {
                                        let blended = old_aux[i0][c] * w0 + old_aux[i1][c] * w1;
                                        let averaged = blended + (guide[c] - blended) * GUIDE_BLEND;
                                        guide_store[c] =
                                            guide[c] + (averaged - guide[c]) * guide_keep;
                                    }
                                    let was = old_levels[i0] * w0 + old_levels[i1] * w1;
                                    if was > 0.0
                                        && (level_now > LEVEL_RATIO * was
                                            || level_now * LEVEL_RATIO < was)
                                    {
                                        keep = 0.0;
                                    } else {
                                        level = level_now.max(was * fade);
                                    }
                                }
                            } else {
                                let off = ((guide[0] - own_aux[0]).abs() * broad_gain)
                                    .max((guide[1] - own_aux[1]).abs());
                                // A frame that holds a source, dimmer than
                                // half the history: a source that dimmed.
                                let present = top.0 > 0.0;
                                misses = (own_aux[2] + 1.0).min(MISS_MAX);
                                gap = old_gaps[k];
                                class = own_aux[3];
                                history = own;
                                stored = old_counts[k];
                                let dimmed = present && level_now * LEVEL_RATIO < old_levels[k];
                                level = if dimmed {
                                    level_now
                                } else {
                                    level_now.max(old_levels[k] * fade)
                                };
                                let limit = self.params.miss_limit.min(old_gaps[k] + MISS_SLACK);
                                let guide_keep = 1.0 - smoothstep(GUIDE_LO, GUIDE_HI, off);
                                for c in 0..2 {
                                    let averaged =
                                        own_aux[c] + (guide[c] - own_aux[c]) * GUIDE_BLEND;
                                    guide_store[c] = guide[c] + (averaged - guide[c]) * guide_keep;
                                }
                                keep = if dimmed { 0.0 } else { 1.0 }
                                    * class
                                    * guide_keep
                                    * (1.0 - smoothstep(limit, limit + MISS_FADE, misses));
                            }
                        }
                        let mut count =
                            stored.clamp(0.0, (self.params.miss_limit - 1.0).max(0.0)) * keep;
                        if !count.is_finite() || self.params.history_weight <= 0.0 {
                            count = 0.0;
                        }
                        let w = count / (count + 1.0);
                        self.counts[k] = count + 1.0;
                        self.levels[k] = if level.is_finite() { level } else { 0.0 };
                        self.gaps[k] = gap.clamp(0.0, MISS_MAX);
                        let value = current + (history - current) * w;
                        out[k] = if value.is_finite() {
                            value.max(0.0)
                        } else {
                            0.0
                        };
                        self.aux[k] = [guide_store[0], guide_store[1], misses, class];
                    }
                }
            }
            self.history.clone_from(&out);
            out
        }
    }

    /// Mean and relative swing (max - min over mean) of the row's summed
    /// glow over `frames`, after `warm` frames.
    pub fn glow(
        logic: Logic,
        scene: &dyn Fn(f32, u32) -> Sample,
        setup: &dyn Fn(&mut Sim),
        warm: u32,
        frames: u32,
    ) -> (f32, f32) {
        let mut sim = Sim::new(logic, 64);
        setup(&mut sim);
        let mut sums = Vec::new();
        for frame in 0..warm + frames {
            let total: f32 = sim.step(frame, scene).iter().sum();
            if frame >= warm {
                sums.push(total);
            }
        }
        let mean = sums.iter().sum::<f32>() / sums.len() as f32;
        let (lo, hi) = sums
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
        (mean, (hi - lo) / mean.max(1e-6))
    }
}

#[cfg(test)]
mod tests {
    use super::mirror::{self, Logic, Sample, Sim};
    use super::*;

    fn source(reverse_z: bool) -> String {
        ShaderTemplateBloomPrefilterStabilized { reverse_z }
            .into_source()
            .expect("the template renders")
    }

    fn code(src: &str) -> String {
        src.lines()
            .map(|l| l.split("//").next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn stabilized_prefilter_validates_and_keeps_the_apple_rules() {
        for reverse_z in [false, true] {
            let src = source(reverse_z);
            let module = match naga::front::wgsl::parse_str(&src) {
                Ok(m) => m,
                Err(e) => panic!("parse failed:\n{}", e.emit_to_string(&src)),
            };
            let mut validator = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            );
            if let Err(e) = validator.validate(&module) {
                panic!("validation failed:\n{}", e.emit_to_string(&src));
            }
            assert!(module.entry_points.iter().any(|ep| ep.name == "cs_main"));
        }
        // The pass's own code (the camera include above it has its own tests).
        let src = source(true);
        let own = code(&src[src.find("struct BloomParams").unwrap()..]);
        for banned in ["switch", "for (", "for(", "loop {", "while ("] {
            assert!(!own.contains(banned), "must not contain `{banned}`");
        }
        // The plain prefilter's 13 taps; a guide of 9 or of 25 taps; the 12
        // taps the centre one is compared with; the 4 pixels under the top
        // tap.
        assert_eq!(own.matches("= sample_src(uv").count(), 13);
        // 9 guide taps, or 16 + 9 below render scale 0.8.
        assert_eq!(own.matches("acc = guide_tap(acc, uv").count(), 16);
        assert_eq!(own.matches(" = guide_value(uv").count(), 9 + 9);
        // A texel with nothing now and nothing before takes none of them.
        assert!(own.contains("let idle = max3(current) <= 0.0 && max3(own) <= 0.0;"));
        assert_eq!(own.matches("top = heavier(top, ").count(), 12);
        assert_eq!(own.matches("best = brighter(best, p0").count(), 4);
        // Nothing that is not finite is stored: the colour goes through
        // `finite_hdr`, the weight and the state through the bit test.
        assert!(own.contains("let stabilized = finite_hdr(mix(current, history.rgb, w));"));
        assert!(own.contains(
            "count = select(0.0, count, finite1(count) && params.history_weight > 0.0);"
        ));
        assert!(own.contains("if (finite2(v)) {"));
        assert!(own.contains("usable = speed < SPEED_HI"));
        // Sky pixels take the camera's rotation, as in the resolve.
        assert!(own.contains("v = taa_sky_velocity(best_uv);"));
        assert!(src.contains("return depth <= 0.0;"));
        assert!(source(false).contains("return depth >= 1.0;"));
    }

    /// This frame's part is the plain prefilter's: same taps, weights,
    /// threshold and non-finite guard as `downsample.wgsl`.
    #[test]
    fn stabilized_prefilter_matches_the_plain_one() {
        let plain = code(include_str!("shader/bloom_wgsl/downsample.wgsl"));
        let ours = code(&source(true));
        let body = |s: &str, from: &str, to: &str| -> String {
            let a = s.find(from).unwrap_or_else(|| panic!("`{from}` missing"));
            let b = a + s[a..].find(to).unwrap_or_else(|| panic!("`{to}` missing"));
            s[a..b].to_string()
        };
        for (from, to) in [
            ("fn soft_threshold", "return color * contribution;"),
            ("fn finite_hdr", "is_nan);"),
            ("let a = sample_src", "let m = sample_src"),
            (
                "var result = e * 0.125;",
                "result += (j + k + l + m) * 0.125;",
            ),
        ] {
            assert_eq!(body(&plain, from, to), body(&ours, from, to), "{from}");
        }
    }

    #[test]
    fn mirror_constants_are_the_shaders() {
        let src = source(true);
        for (name, value) in [
            ("GUIDE_LO", mirror::GUIDE_LO),
            ("GUIDE_HI", mirror::GUIDE_HI),
            ("GUIDE_BLEND", mirror::GUIDE_BLEND),
            ("GUIDE_BROAD", mirror::GUIDE_BROAD),
            ("GUIDE_BROAD_LO", mirror::GUIDE_BROAD_LO),
            ("FLAT_LO", mirror::FLAT_LO),
            ("FLAT_HI", mirror::FLAT_HI),
            ("SPEED_LO", mirror::SPEED_LO),
            ("SPEED_HI", mirror::SPEED_HI),
            ("GUIDE_MIN_WEIGHT", mirror::GUIDE_MIN_WEIGHT),
            ("MISS_RATIO", mirror::MISS_RATIO),
            ("MISS_FADE", mirror::MISS_FADE),
            ("LEVEL_RATIO", mirror::LEVEL_RATIO),
            ("MISS_SLACK", mirror::MISS_SLACK),
            ("MISS_MAX", mirror::MISS_MAX),
        ] {
            let line = format!("const {name}: f32 = ");
            let at = src.find(&line).unwrap_or_else(|| panic!("{name} missing")) + line.len();
            let text = &src[at..at + src[at..].find(';').unwrap()];
            assert_eq!(text.parse::<f32>().unwrap(), value, "{name}");
        }
    }

    #[test]
    fn params_follow_the_jitter_cycle_the_scale_and_the_exposure() {
        let p =
            |scale: f32| BloomStabilizeParams::new(true, (1920.0 * scale) as u32, 1920, 1.0, 1.0);
        // 8 phases at native: a window of 8. 18 at 0.67 and 32 at 0.5:
        // held to WINDOW_MAX. Below scale 0.8 the guide takes 25 taps.
        assert_eq!(p(1.0).history_weight, 0.875);
        assert_eq!(p(1.0).miss_limit, 8.0);
        assert_eq!(p(1.0).guide_wide, 0.0);
        for scale in [0.67, 0.5] {
            assert_eq!(p(scale).history_weight, 1.0 - 1.0 / WINDOW_MAX);
            assert_eq!(p(scale).miss_limit, WINDOW_MAX);
            assert_eq!(p(scale).guide_wide, 1.0);
        }
        assert_eq!(history_window(3), WINDOW_MIN);
        assert_eq!(
            BloomStabilizeParams::new(false, 1920, 1920, 1.0, 1.0).history_weight,
            0.0
        );
        // The knee follows the exposure and the threshold, whichever asks
        // for the lower one, and is finite whatever it is given.
        assert_eq!(guide_scale(1.0, 1.0), 4.0);
        assert_eq!(guide_scale(1.0 / 16.0, 16.0), 0.25);
        assert_eq!(guide_scale(16.0, 2.0), 64.0);
        assert_eq!(guide_scale(1.0 / 16.0, 1.0), 4.0);
        for (e, t) in [
            (f32::NAN, 1.0),
            (1.0, f32::NAN),
            (f32::INFINITY, 0.0),
            (0.0, 0.0),
        ] {
            let s = guide_scale(e, t);
            assert!(s.is_finite() && s > 0.0, "{e} {t} -> {s}");
        }
    }

    #[test]
    fn history_is_read_only_after_a_submitted_dispatch() {
        let b = Bookkeeping::default();
        // Nothing written yet.
        b.begin_frame(true);
        assert!(!b.live());
        b.recorded();
        b.submitted();
        assert!(b.live());
        assert_eq!(b.parity(), 1);
        // A frame that recorded the dispatch and was never submitted: the
        // parity stays (the pair is written again) and the history is gone.
        b.begin_frame(true);
        b.recorded();
        b.begin_frame(true);
        assert_eq!(b.parity(), 1);
        assert!(!b.live());
        b.recorded();
        b.submitted();
        assert!(b.live());
        assert_eq!(b.parity(), 0);
        // A submitted frame without the dispatch (groups not built yet).
        b.begin_frame(true);
        b.submitted();
        assert!(!b.live());
        assert_eq!(b.parity(), 0);
        // Bloom off: no history when it comes back, however short the gap.
        b.begin_frame(true);
        b.recorded();
        b.submitted();
        assert!(b.live());
        b.begin_frame(false);
        b.submitted();
        assert_eq!(b.idle_frames(), 1);
        b.begin_frame(true);
        assert!(!b.live());
        assert_eq!(b.idle_frames(), 0);
        b.invalidate();
        assert!(!b.live());
    }

    // ---- The CPU mirror --------------------------------------------------

    const FLOOR: f32 = 0.3;

    fn flat(radiance: f32, velocity: f32) -> Sample {
        Sample {
            radiance,
            velocity,
            sky: false,
        }
    }

    /// Glow of `logic` as a share of the reference's (the plain prefilter
    /// averaged over the jitter cycle), and its swing.
    fn share(logic: Logic, scene: &dyn Fn(f32, u32) -> Sample) -> (f32, f32) {
        let (reference, _) = mirror::glow(Logic::Plain, scene, &|_| {}, 64, 64);
        let (mean, swing) = mirror::glow(logic, scene, &|_| {}, 64, 64);
        (mean / reference, swing)
    }

    /// Item 1 of the review: a source that is still on screen, thinner than
    /// a pixel, over a background moving 2 px a frame. V1 took the vector of
    /// the background on the frames the jitter missed the source, and wrote
    /// nothing into its history there.
    #[test]
    fn a_still_thin_source_over_a_moving_background_keeps_its_glow() {
        for width in [0.25f32, 0.5, 0.75] {
            let scene = move |x: f32, _: u32| {
                if (20.3..20.3 + width).contains(&x) {
                    flat(50.0, 0.0)
                } else {
                    flat(FLOOR, 2.0)
                }
            };
            let (v1, v1_swing) = share(Logic::V1, &scene);
            let (now, swing) = share(Logic::Current, &scene);
            let (_, plain_swing) = share(Logic::Plain, &scene);
            println!(
                "MIRROR still {width} px line over a 2 px/frame background: glow V1 {:.0}% (swing {:.0}%), now {:.0}% (swing {:.0}%), plain swing {:.0}%",
                v1 * 100.0, v1_swing * 100.0, now * 100.0, swing * 100.0, plain_swing * 100.0
            );
            assert!(v1 < 0.6, "V1 loses it: {v1}");
            assert!((0.97..=1.03).contains(&now), "{width}: {now}");
            assert!(
                swing < 0.5 * plain_swing,
                "{width}: {swing} vs {plain_swing}"
            );
        }
        // The same over a still background: unchanged.
        let scene = |x: f32, _: u32| {
            if (20.3..20.8).contains(&x) {
                flat(50.0, 0.0)
            } else {
                flat(FLOOR, 0.0)
            }
        };
        let (now, _) = share(Logic::Current, &scene);
        assert!((0.97..=1.03).contains(&now), "{now}");
    }

    /// A source thinner than a pixel that MOVES is not held where it was:
    /// the class stored with a texel's own history is "moving", so a missed
    /// frame keeps nothing and the result is the plain prefilter's.
    #[test]
    fn a_moving_thin_source_is_not_held_in_place() {
        for speed in [0.1f32, 0.3, 0.6, 1.0, 2.3, 4.0] {
            let scene = move |x: f32, frame: u32| {
                let at = 8.3 + speed * (frame % 12) as f32;
                if (at..at + 0.5).contains(&x) {
                    flat(50.0, speed)
                } else {
                    flat(FLOOR, 0.0)
                }
            };
            let (now, _) = share(Logic::Current, &scene);
            println!(
                "MIRROR 0.5 px line moving {speed} px/frame: glow {:.0}% of the plain prefilter's",
                now * 100.0
            );
            assert!((0.88..=1.1).contains(&now), "{speed}: {now}");
        }
    }

    /// The value of texel `k` on each of `frames` frames.
    fn series(
        logic: Logic,
        scene: &dyn Fn(f32, u32) -> Sample,
        setup: &dyn Fn(&mut Sim),
        k: usize,
        frames: u32,
    ) -> Vec<f32> {
        let mut sim = Sim::new(logic, 96);
        setup(&mut sim);
        (0..frames).map(|f| sim.step(f, scene)[k]).collect()
    }

    /// Item 2: the camera turns 3 px a frame over a sky of brightness 20, 30
    /// or 50 with a sun at 1000. Sky has no vector in the velocity target.
    /// V1 fetched the sky's history in place and its guide could not tell
    /// 1000 from 50; what a texel kept of the sun on the frame after the sun
    /// left it was 0.50 / 0.79 / 0.875.
    #[test]
    fn nothing_of_the_sun_stays_behind_while_the_camera_turns() {
        for sky in [20.0f32, 30.0, 50.0] {
            let scene = move |x: f32, frame: u32| {
                let at = 10.0 + 3.0 * frame as f32;
                Sample {
                    radiance: if (at..at + 8.0).contains(&x) {
                        1000.0
                    } else {
                        sky
                    },
                    velocity: 0.0,
                    sky: true,
                }
            };
            let k = 20;
            let kept = |logic: Logic| {
                let s = series(logic, &scene, &|sim| sim.sky_velocity = 3.0, k, 40);
                let plain = series(Logic::Plain, &scene, &|_| {}, k, 40);
                let background = plain[39];
                // The first frame the sun is out of the texel's footprint.
                let gone = (1..40)
                    .find(|f| plain[*f] == background && plain[*f - 1] > background * 1.5)
                    .expect("the sun passes the texel");
                (s[gone] - background) / (s[gone - 1] - background)
            };
            let (v1, now) = (kept(Logic::V1), kept(Logic::Current));
            println!("MIRROR sun at 1000 leaving sky at {sky}: kept on the next frame V1 {v1:.3}, now {now:.3}");
            assert!(v1 > 0.4, "{sky}: {v1}");
            assert!(now.abs() < 0.01, "{sky}: {now}");
        }
    }

    /// Item 3: bright to bright. A wide emitter steps 50 -> 5000 -> 50. V1's
    /// guide saturates (0.980 against 0.9998), so the glow followed the
    /// blend's average.
    #[test]
    fn a_bright_emitter_changing_brightness_is_followed_at_once() {
        let scene = |x: f32, frame: u32| {
            let level = if (40..80).contains(&frame) {
                5000.0
            } else {
                50.0
            };
            if (40.0..52.0).contains(&x) {
                flat(level, 0.0)
            } else {
                flat(FLOOR, 0.0)
            }
        };
        let k = 23;
        let plain = series(Logic::Plain, &scene, &|_| {}, k, 200);
        let frames_to = |logic: Logic, from: usize| {
            let s = series(logic, &scene, &|_| {}, k, 200);
            (from..200)
                .position(|f| (s[f] / plain[f] - 1.0).abs() < 0.1)
                .expect("settles") as u32
                + 1
        };
        let (v1_up, v1_down) = (frames_to(Logic::V1, 40), frames_to(Logic::V1, 80));
        let (up, down) = (frames_to(Logic::Current, 40), frames_to(Logic::Current, 80));
        println!("MIRROR emitter 50 -> 5000 -> 50, frames to within 10%: V1 up {v1_up} down {v1_down}, now up {up} down {down}");
        assert!(v1_up > 8 && v1_down > 8);
        assert_eq!((up, down), (1, 1));
    }

    /// A wide emitter whose brightness changes by less than a factor of 2:
    /// a 10 Hz flicker of +-20%, a 1 Hz breathe of +-20%, a fade-in over 30
    /// frames. The guides' tolerance (19%) ignored all three and the glow
    /// was the window's average: late, and with a fifth of the flicker's
    /// swing. A flat footprint keeps no history, and where the brightest
    /// thing under the footprint is broad in the resolved image the guide
    /// is held to 1.4%.
    #[test]
    fn a_wide_emitter_flickering_breathing_or_fading_is_followed() {
        let cases: [(&str, fn(u32) -> f32); 3] = [
            ("10 Hz flicker of 20%", |f| {
                1.0 + 0.2 * (std::f32::consts::TAU * f as f32 / 6.0).sin()
            }),
            ("1 Hz breathe of 20%", |f| {
                1.0 + 0.2 * (std::f32::consts::TAU * f as f32 / 60.0).sin()
            }),
            ("fade-in over 30 frames", |f| {
                (f.saturating_sub(70) as f32 / 30.0).clamp(0.02, 1.0)
            }),
        ];
        for (name, gain) in cases {
            let scene = move |x: f32, frame: u32| {
                if (40.0..52.0).contains(&x) {
                    flat(50.0 * gain(frame), 0.0)
                } else {
                    flat(FLOOR, 0.0)
                }
            };
            let total = |logic: Logic| -> Vec<f32> {
                let mut sim = Sim::new(logic, 96);
                (0..160).map(|f| sim.step(f, &scene).iter().sum()).collect()
            };
            let (plain, v1, now) = (total(Logic::Plain), total(Logic::V1), total(Logic::Current));
            let swing = plain[64..].iter().cloned().fold(f32::MIN, f32::max)
                - plain[64..].iter().cloned().fold(f32::MAX, f32::min);
            // The glow's worst distance from the frame's own, as a share of
            // the glow's swing.
            let worst = |s: &[f32]| {
                (64..160)
                    .map(|f| (s[f] - plain[f]).abs() / swing)
                    .fold(0.0, f32::max)
            };
            println!(
                "MIRROR wide emitter, {name}: glow off the frame's own by at most {:.0}% of its swing with V1, {:.1}% now",
                worst(&v1) * 100.0,
                worst(&now) * 100.0
            );
            assert!(worst(&v1) > 0.15, "{name}: {}", worst(&v1));
            // (What is left is the emitter's outermost texels, where only a
            // corner of the footprint is inside it.)
            assert!(worst(&now) < 0.06, "{name}: {}", worst(&now));
        }
    }

    /// Item 3: exposure. A scene 16 times brighter shown at EV -4: a light at
    /// 3x white (48) over white (16) switches off. V1's guide moved by 0.038
    /// and rejected 22% of the history.
    #[test]
    fn a_light_switching_off_is_seen_at_any_exposure() {
        for (ev, scale) in [(-4.0f32, 16.0f32), (0.0, 1.0), (4.0, 1.0 / 16.0)] {
            let scene = move |x: f32, frame: u32| {
                if (40.0..52.0).contains(&x) && frame < 40 {
                    flat(3.0 * scale, 0.0)
                } else {
                    flat(scale, 0.0)
                }
            };
            let k = 23;
            let setup = move |sim: &mut Sim| {
                sim.threshold = scale;
                sim.knee = 0.5 * scale;
                sim.params = BloomStabilizeParams::new(true, 1920, 1920, ev.exp2(), scale);
            };
            let plain = series(Logic::Plain, &scene, &setup, k, 60);
            let kept = |logic: Logic| {
                let s = series(logic, &scene, &setup, k, 60);
                (s[40] - plain[40]) / (s[39] - plain[40])
            };
            let (v1, now) = (kept(Logic::V1), kept(Logic::Current));
            println!("MIRROR 3x-white light off at EV {ev}: glow kept on the next frame V1 {v1:.2}, now {now:.2}");
            assert!(now.abs() < 0.01, "EV {ev}: {now}");
        }
    }

    /// Item 3: one of two sources under a footprint switches off. V1's guide
    /// was the brightest value under the footprint and did not move. The
    /// mean guide sees it when the source carried enough of the footprint's
    /// light to move the mean by the guides' tolerance (19%): an equal
    /// neighbour is seen at once, one of 20 beside one of 50 is not and
    /// fades over the window.
    #[test]
    fn a_neighbour_switching_off_is_seen_when_it_carried_enough() {
        let kept = |neighbour: f32, logic: Logic| {
            let scene = move |x: f32, frame: u32| {
                if (40.0..42.0).contains(&x) {
                    flat(50.0, 0.0)
                } else if (43.0..45.0).contains(&x) && frame < 40 {
                    flat(neighbour, 0.0)
                } else {
                    flat(FLOOR, 0.0)
                }
            };
            let k = 21;
            let plain = series(Logic::Plain, &scene, &|_| {}, k, 60);
            let s = series(logic, &scene, &|_| {}, k, 60);
            (s[40] - plain[40]) / (s[39] - plain[40])
        };
        for neighbour in [50.0f32, 20.0] {
            let (v1, now) = (kept(neighbour, Logic::V1), kept(neighbour, Logic::Current));
            println!("MIRROR neighbour at {neighbour} beside a source at 50 switching off: its glow kept on the next frame V1 {v1:.2}, now {now:.2}");
            assert!(v1 > 0.8);
        }
        assert!(kept(50.0, Logic::Current) < 0.3);
    }

    /// Item 3, the bound: a source is removed and the guide cannot see it at
    /// all (the worst case; here the resolved image is the floor's
    /// throughout). Its glow is gone within `miss_limit + MISS_FADE` frames,
    /// 10 at any scale, and sooner for a texel whose source was hit more
    /// often (this one: every other frame). V1's decayed by 0.875 a frame.
    #[test]
    fn a_removed_source_is_gone_within_the_bound_even_unseen() {
        for (scale, bound) in [(1.0f32, 10usize), (0.5, 10)] {
            for level in [100.0f32, 5000.0] {
                let scene = move |x: f32, frame: u32| {
                    if (40.3..40.8).contains(&x) && frame < 64 {
                        flat(level, 0.0)
                    } else {
                        flat(FLOOR, 0.0)
                    }
                };
                let frames = |logic: Logic| {
                    let mut sim = Sim::new(logic, 96);
                    sim.guide_blind = Some(FLOOR);
                    sim.params =
                        BloomStabilizeParams::new(true, (1920.0 * scale) as u32, 1920, 1.0, 1.0);
                    let mut last = 0;
                    for f in 0..400 {
                        let total: f32 = sim.step(f, &scene).iter().sum();
                        if f >= 64 && total > 0.0 {
                            last = f - 64 + 1;
                        }
                    }
                    last as usize
                };
                // V1 (native only): frames until under 0.05 in total.
                let v1 = {
                    let mut sim = Sim::new(Logic::V1, 96);
                    sim.guide_blind = Some(FLOOR);
                    (0..400)
                        .filter(|f| sim.step(*f, &scene).iter().sum::<f32>() > 0.05 && *f >= 64)
                        .count()
                };
                let now = frames(Logic::Current);
                println!("MIRROR source at {level} removed, unseen by the guide, scale {scale}: glow above zero for {now} frames (bound {bound}); V1 above 0.05 for {v1} frames");
                assert!(now <= bound, "{scale} {level}: {now}");
                if scale == 1.0 {
                    assert!(v1 > 2 * bound);
                }
            }
        }
    }

    /// A source thinner than a pixel whose brightness changes while the
    /// resolved image shows none of it (the resolve leaves such a source
    /// near white at any brightness). Ten times brighter: the next hit is
    /// far above the texel's recent hits and starts the average over (the
    /// first cycle is 25% over: it starts from a frame that hit). Ten times
    /// dimmer: its hits count as misses against the old history, which ends
    /// within the bound above (so the first 8 frames still average 5.7 times
    /// the new level).
    #[test]
    fn a_thin_source_changing_unseen_follows_within_the_window() {
        let scene = |x: f32, frame: u32| {
            let level = if (64..160).contains(&frame) {
                1000.0
            } else {
                100.0
            };
            if (40.3..40.8).contains(&x) {
                flat(level, 0.0)
            } else {
                flat(FLOOR, 0.0)
            }
        };
        let run = |logic: Logic| -> Vec<f32> {
            let mut sim = Sim::new(logic, 96);
            sim.guide_blind = Some(FLOOR);
            (0..260).map(|f| sim.step(f, &scene).iter().sum()).collect()
        };
        let now = run(Logic::Current);
        // Averages over one jitter cycle, against the settled levels.
        let cycle = |s: &[f32], at: usize| s[at..at + 8].iter().sum::<f32>() / 8.0;
        let (low, high) = (cycle(&now, 48), cycle(&now, 144));
        let up = (0..12)
            .map(|c| cycle(&now, 64 + 8 * c) / high)
            .collect::<Vec<_>>();
        let down = (0..4)
            .map(|c| cycle(&now, 160 + 8 * c) / low)
            .collect::<Vec<_>>();
        println!("MIRROR 0.5 px line 100 -> 1000 unseen by the guide, glow per 8 frames against the new level: {up:.2?}");
        println!("MIRROR 0.5 px line 1000 -> 100 unseen by the guide, glow per 8 frames against the new level: {down:.2?}");
        assert!(up[2] > 0.9, "within 3 windows: {up:?}");
        assert!(down[1] < 1.3, "within the bound and one cycle: {down:?}");
    }

    /// A source the jitter hits on one phase in eight keeps its history
    /// between hits (7 misses in a row, under `miss_limit`): the mean is the
    /// plain prefilter's and the swing a fraction of it.
    #[test]
    fn the_blend_keeps_the_mean_and_cuts_the_pulse() {
        // 0.1 px: hit on one phase in eight (7 misses in a row, under
        // `miss_limit`). 1 px and wider: in every frame, at a different
        // place under the kernel each phase (LEVEL_RATIO must not trip).
        for (width, level) in [
            (0.1f32, 400.0f32),
            (0.4, 100.0),
            (1.0, 50.0),
            (1.5, 50.0),
            (2.5, 50.0),
        ] {
            let scene = move |x: f32, _: u32| {
                if (20.45..20.45 + width).contains(&x) {
                    flat(level, 0.0)
                } else {
                    flat(FLOOR, 0.0)
                }
            };
            let (now, swing) = share(Logic::Current, &scene);
            let (_, plain_swing) = share(Logic::Plain, &scene);
            println!(
                "MIRROR still {width} px line: glow {:.0}%, swing {:.1}% (plain {:.0}%)",
                now * 100.0,
                swing * 100.0,
                plain_swing * 100.0
            );
            assert!((0.97..=1.03).contains(&now), "{width}: {now}");
            // (The row's total does not swing at all for a source a pixel
            // wide or more: the kernel's weights sum to one.)
            assert!(
                swing <= 0.25 * plain_swing + 1e-3,
                "{width}: {swing} vs {plain_swing}"
            );
        }
    }

    /// Vectors and values that are not finite never reach the history.
    #[test]
    fn nothing_that_is_not_finite_is_stored() {
        let scene = |x: f32, frame: u32| {
            if (20.0..24.0).contains(&x) {
                Sample {
                    radiance: 50.0,
                    velocity: if frame % 3 == 0 {
                        f32::NAN
                    } else {
                        f32::INFINITY
                    },
                    sky: false,
                }
            } else {
                flat(FLOOR, 0.0)
            }
        };
        let mut sim = Sim::new(Logic::Current, 64);
        for f in 0..40 {
            assert!(sim.step(f, &scene).iter().all(|v| v.is_finite()));
        }
        let (now, _) = share(Logic::Current, &scene);
        assert!((0.97..=1.03).contains(&now), "this frame's alone: {now}");
    }
}
