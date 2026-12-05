//! Bloom's prefilter blended over time (`TaaBloomSource::Stabilized`, the
//! default under TAA; `docs/TAA.md` §1, §3.14).
//!
//! Replaces the prefilter dispatch of the bloom build with
//! `shader/bloom_wgsl/prefilter_stabilized.wgsl`: this frame's prefilter
//! (the plain one, of the jittered HDR render) blended with last frame's,
//! fetched along TAA's motion vector and dropped where the TAA resolve's
//! output says the image really changed. The rest of the pyramid is
//! untouched.
//!
//! Lazy and zero cost when off: this exists only while bloom is on AND TAA
//! is on with that source (`AwsmRenderer::sync_bloom_stabilize`, from
//! `set_anti_aliasing`; a bloom pass built under such a config builds it in
//! `BloomRenderPass::new`). Two mip-0-sized `rgba16float` history textures
//! (ping-pong: rgb the stabilised prefilter, a the guide). Self-contained
//! like the RCAS pass: one static shader with its own layout and pipeline.

use std::{borrow::Cow, cell::Cell};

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

use crate::error::Result;

/// The shader (plain WGSL, no template).
pub const PREFILTER_STABILIZED_SHADER_SOURCE: &str =
    include_str!("shader/bloom_wgsl/prefilter_stabilized.wgsl");

/// The history's weight in the blend on a frame that keeps it: an
/// exponential average over about 8 frames, the length of TAA's jitter cycle
/// at native scale. `BloomParams::history_weight` is this or 0 (a reset).
pub const HISTORY_WEIGHT: f32 = 0.875;

/// What the stabilised prefilter reads besides bloom's own inputs: TAA's
/// motion vectors and the resolve's output (`TaaRenderPass::final_view`).
pub struct BloomStabilizeInputs<'a> {
    pub velocity: &'a web_sys::GpuTextureView,
    pub resolved: &'a web_sys::GpuTextureView,
}

pub struct BloomStabilize {
    pipeline: web_sys::GpuComputePipeline,
    layout: web_sys::GpuBindGroupLayout,
    history: Option<History>,
    /// `[i]` reads `history[i]` and writes `history[1 - i]`.
    bind_groups: Option<[web_sys::GpuBindGroup; 2]>,
    /// The history texture the next dispatch reads.
    parity: Cell<usize>,
    /// The history holds nothing yet (created or resized): the next dispatch
    /// must not read it.
    fresh: Cell<bool>,
}

struct History {
    textures: [web_sys::GpuTexture; 2],
    views: [web_sys::GpuTextureView; 2],
    size: (u32, u32),
}

impl BloomStabilize {
    /// Compiles the shader and builds the pipeline. The history is created
    /// by the first [`Self::ensure_size`].
    pub async fn new(gpu: &AwsmRendererWebGpu) -> Result<Self> {
        let shader = gpu.compile_shader(
            &ShaderModuleDescriptor::new(
                PREFILTER_STABILIZED_SHADER_SOURCE,
                Some("Bloom Prefilter Stabilized shader"),
            )
            .into(),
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
                    compute_only(
                        2,
                        BindGroupLayoutResource::Buffer(
                            BufferBindingLayout::new()
                                .with_binding_type(BufferBindingType::Uniform),
                        ),
                    ),
                    // 3 pyramid mip 0
                    compute_only(3, storage()),
                    // 4 last frame's history, 5 this frame's
                    compute_only(4, texture(TextureSampleType::Float)),
                    compute_only(5, storage()),
                    // 6 velocity (rg16float, or rg32float on the prep
                    // fallback: loaded, never filtered)
                    compute_only(6, texture(TextureSampleType::UnfilterableFloat)),
                    // 7 the resolve's output
                    compute_only(7, texture(TextureSampleType::Float)),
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
            parity: Cell::new(0),
            fresh: Cell::new(true),
        })
    }

    /// (Re)creates the history pair for pyramid mip 0 of `size`. Returns
    /// `true` when it is new: the bind groups must be rebuilt.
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
        let (t0, v0) = create("Bloom History 0")?;
        let (t1, v1) = create("Bloom History 1")?;
        if let Some(old) = self.history.replace(History {
            textures: [t0, t1],
            views: [v0, v1],
            size,
        }) {
            for texture in old.textures {
                texture.destroy();
            }
        }
        self.bind_groups = None;
        self.fresh.set(true);
        Ok(true)
    }

    /// Rebuild both bind groups (`None` inputs: TAA's views are not there,
    /// so the plain prefilter runs).
    #[allow(clippy::too_many_arguments)]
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
            return;
        };
        let group = |read: usize| {
            let entries = vec![
                BindGroupEntry::new(0, BindGroupResource::TextureView(Cow::Borrowed(composite))),
                BindGroupEntry::new(1, BindGroupResource::Sampler(sampler)),
                BindGroupEntry::new(
                    2,
                    BindGroupResource::Buffer(BufferBinding::new(params_buffer)),
                ),
                BindGroupEntry::new(3, BindGroupResource::TextureView(Cow::Borrowed(mip0))),
                BindGroupEntry::new(
                    4,
                    BindGroupResource::TextureView(Cow::Borrowed(&history.views[read])),
                ),
                BindGroupEntry::new(
                    5,
                    BindGroupResource::TextureView(Cow::Borrowed(&history.views[1 - read])),
                ),
                BindGroupEntry::new(
                    6,
                    BindGroupResource::TextureView(Cow::Borrowed(inputs.velocity)),
                ),
                BindGroupEntry::new(
                    7,
                    BindGroupResource::TextureView(Cow::Borrowed(inputs.resolved)),
                ),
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

    /// The history's weight for this frame's params: 0 when the frame resets
    /// (TAA's own reset, or a history that holds nothing yet).
    pub fn history_weight(&self, taa_resets: bool) -> f32 {
        if taa_resets || self.fresh.get() {
            0.0
        } else {
            HISTORY_WEIGHT
        }
    }

    /// The pipeline and this frame's bind group, once the groups exist.
    pub fn active(&self) -> Option<(&web_sys::GpuComputePipeline, &web_sys::GpuBindGroup)> {
        self.bind_groups
            .as_ref()
            .map(|groups| (&self.pipeline, &groups[self.parity.get()]))
    }

    /// A frame dispatched [`Self::active`]: the other texture now holds the
    /// history.
    pub fn dispatched(&self) {
        self.parity.set(1 - self.parity.get());
        self.fresh.set(false);
    }

    pub fn destroy(self) {
        if let Some(history) = self.history {
            for texture in history.textures {
                texture.destroy();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HISTORY_WEIGHT, PREFILTER_STABILIZED_SHADER_SOURCE as SRC};

    fn code(src: &str) -> String {
        src.lines()
            .map(|l| l.split("//").next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn stabilized_prefilter_validates_and_keeps_the_apple_rules() {
        let module = match naga::front::wgsl::parse_str(SRC) {
            Ok(m) => m,
            Err(e) => panic!("parse failed:\n{}", e.emit_to_string(SRC)),
        };
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        if let Err(e) = validator.validate(&module) {
            panic!("validation failed:\n{}", e.emit_to_string(SRC));
        }
        assert!(module.entry_points.iter().any(|ep| ep.name == "cs_main"));
        let code = code(SRC);
        for banned in ["switch", "for (", "for(", "loop {", "while ("] {
            assert!(!code.contains(banned), "must not contain `{banned}`");
        }
        // 13 prefilter taps, 9 guide taps, the heaviest of the 13 and the
        // brightest of its 4 pixels.
        assert_eq!(code.matches("= sample_src(uv").count(), 13);
        assert_eq!(code.matches("guide_at(uv + texel").count(), 8);
        assert_eq!(code.matches("top = heavier(top, ").count(), 12);
        assert_eq!(code.matches("best = brighter(best, p0").count(), 4);
    }

    /// This frame's part is the plain prefilter's: same taps, weights,
    /// threshold and non-finite guard as `downsample.wgsl`.
    #[test]
    fn stabilized_prefilter_matches_the_plain_one() {
        let plain = code(include_str!("shader/bloom_wgsl/downsample.wgsl"));
        let ours = code(SRC);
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

    /// CPU mirror of the blend for a source that the jitter hits on one
    /// phase in eight: the output's swing is a fraction of the input's, and
    /// its mean is the input's (the energy is kept).
    #[test]
    fn the_blend_keeps_the_mean_and_cuts_the_pulse() {
        let input = |k: usize| if k % 8 == 0 { 8.0f32 } else { 0.0 };
        let mut y = 0.0f32;
        let mut tail = Vec::new();
        for k in 0..400 {
            y = input(k) * (1.0 - HISTORY_WEIGHT) + y * HISTORY_WEIGHT;
            if k >= 320 {
                tail.push(y);
            }
        }
        let mean = tail.iter().sum::<f32>() / tail.len() as f32;
        let (lo, hi) = tail
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
        assert!((mean - 1.0).abs() < 1e-3, "mean {mean}");
        // The input swings 0..8 around a mean of 1.
        assert!(hi - lo < 1.0, "swing {}", hi - lo);
    }
}
