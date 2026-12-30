//! Targets, pipelines and draws of weighted blended transparency.

use std::borrow::Cow;

use awsm_renderer_core::{
    bind_groups::{
        BindGroupDescriptor, BindGroupEntry, BindGroupLayoutResource, BindGroupResource,
        TextureBindingLayout,
    },
    command::{
        color::Color,
        render_pass::{ColorAttachment, DepthStencilAttachment, RenderPassDescriptor},
        LoadOp, StoreOp,
    },
    pipeline::{
        fragment::{BlendComponent, BlendFactor, BlendOperation, BlendState, ColorTargetState},
        multisample::MultisampleState,
        primitive::PrimitiveState,
    },
    renderer::AwsmRendererWebGpu,
    texture::{
        Extent3d, TextureDescriptor, TextureFormat, TextureSampleType, TextureUsage,
        TextureViewDimension,
    },
};

use crate::{
    bind_group_layout::{
        BindGroupLayoutCacheKey, BindGroupLayoutCacheKeyEntry, BindGroupLayoutKey, BindGroupLayouts,
    },
    error::Result,
    pipeline_layouts::{PipelineLayoutCacheKey, PipelineLayoutKey, PipelineLayouts},
    pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelineKey, RenderPipelines},
    render::RenderContext,
    render_passes::weighted_blend::shader::cache_key::ShaderCacheKeyWeightedBlend,
    render_textures::{AwsmRenderTextureError, RenderTextureFormats},
    renderable::Renderable,
    shaders::{ShaderCacheKey, Shaders},
};

/// The sum of the weighted colours, and in the alpha what the layers let through.
const COLOR_FORMAT: TextureFormat = TextureFormat::Rgba16float;
/// The sum of the weighted coverages. No other target of the transparent pass
/// has this format, see [`is_weighted`].
const WEIGHT_FORMAT: TextureFormat = TextureFormat::R16float;

/// The targets a blended mesh writes: neither blending depends on the order.
pub(crate) fn mesh_targets() -> [ColorTargetState; 2] {
    let add = || {
        BlendComponent::new()
            .with_src_factor(BlendFactor::One)
            .with_dst_factor(BlendFactor::One)
            .with_operation(BlendOperation::Add)
    };
    let let_through = BlendComponent::new()
        .with_src_factor(BlendFactor::Zero)
        .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
        .with_operation(BlendOperation::Add);
    [
        ColorTargetState::new(COLOR_FORMAT).with_blend(BlendState {
            color: add(),
            alpha: let_through,
        }),
        ColorTargetState::new(WEIGHT_FORMAT).with_blend(BlendState::new(add(), add())),
    ]
}

/// Whether a pipeline of the transparent pass draws into [`mesh_targets`].
pub(crate) fn is_weighted(key: &RenderPipelineCacheKey) -> bool {
    key.fragment_targets
        .get(1)
        .is_some_and(|target| target.format == WEIGHT_FORMAT)
}

/// The passes of [`Transparency::WeightedBlended`](crate::transparency::Transparency).
pub struct WeightedBlendRenderPass {
    layout_key: BindGroupLayoutKey,
    pipeline_layout_key: PipelineLayoutKey,
    pipelines: Option<CompositePipelines>,
    /// Made on the first frame that draws such a mesh.
    targets: Option<Targets>,
}

struct CompositePipelines {
    /// Into the picture, or under MSAA into what it is resolved to.
    single: RenderPipelineKey,
    /// Under MSAA: into the picture, for whoever draws into it afterwards.
    multisampled: Option<RenderPipelineKey>,
}

struct Targets {
    size: (u32, u32),
    msaa_sample_count: Option<u32>,
    color: Target,
    weight: Target,
    bind_group: web_sys::GpuBindGroup,
}

struct Target {
    /// What the composite reads.
    texture: web_sys::GpuTexture,
    view: web_sys::GpuTextureView,
    /// Under MSAA: what is drawn into, and resolved to `texture`.
    multisampled: Option<(web_sys::GpuTexture, web_sys::GpuTextureView)>,
}

impl Target {
    fn new(
        gpu: &AwsmRendererWebGpu,
        label: &str,
        format: TextureFormat,
        (width, height): (u32, u32),
        msaa_sample_count: Option<u32>,
    ) -> std::result::Result<Self, AwsmRenderTextureError> {
        let create = |usage, sample_count: Option<u32>| {
            let mut descriptor =
                TextureDescriptor::new(format, Extent3d::new(width, Some(height), Some(1)), usage)
                    .with_label(label);
            if let Some(count) = sample_count {
                descriptor = descriptor.with_sample_count(count);
            }
            let texture = gpu
                .create_texture(&descriptor.into())
                .map_err(AwsmRenderTextureError::CreateTexture)?;
            let view = texture.create_view().map_err(|e| {
                AwsmRenderTextureError::CreateTextureView(format!("{label}: {e:?}"))
            })?;
            Ok((texture, view))
        };
        let attachment = TextureUsage::new().with_render_attachment();
        let multisampled = msaa_sample_count
            .map(|count| create(attachment, Some(count)))
            .transpose()?;
        let (texture, view) = create(
            TextureUsage::new()
                .with_render_attachment()
                .with_texture_binding(),
            None,
        )?;
        Ok(Self {
            texture,
            view,
            multisampled,
        })
    }

    /// Cleared to `clear`; only the resolved one is kept.
    fn attachment<'a, 'b>(&'a self, clear: &'b Color) -> ColorAttachment<'a, 'b> {
        match &self.multisampled {
            Some((_, view)) => ColorAttachment::new(view, LoadOp::Clear, StoreOp::Discard)
                .with_resolve_target(&self.view),
            None => ColorAttachment::new(&self.view, LoadOp::Clear, StoreOp::Store),
        }
        .with_clear_color(clear)
    }

    fn retire(self, gpu: &AwsmRendererWebGpu) {
        gpu.retire_texture(self.texture);
        if let Some((texture, _)) = self.multisampled {
            gpu.retire_texture(texture);
        }
    }
}

impl WeightedBlendRenderPass {
    pub fn new(
        gpu: &AwsmRendererWebGpu,
        bind_group_layouts: &mut BindGroupLayouts,
        pipeline_layouts: &mut PipelineLayouts,
    ) -> Result<Self> {
        let texture = || BindGroupLayoutCacheKeyEntry {
            resource: BindGroupLayoutResource::Texture(
                TextureBindingLayout::new()
                    .with_view_dimension(TextureViewDimension::N2d)
                    .with_sample_type(TextureSampleType::UnfilterableFloat),
            ),
            visibility_vertex: false,
            visibility_fragment: true,
            visibility_compute: false,
        };
        let layout_key = bind_group_layouts.get_key(
            gpu,
            BindGroupLayoutCacheKey {
                entries: vec![texture(), texture()],
            },
        )?;
        let pipeline_layout_key = pipeline_layouts.get_key(
            gpu,
            bind_group_layouts,
            PipelineLayoutCacheKey::new(vec![layout_key]),
        )?;
        Ok(Self {
            layout_key,
            pipeline_layout_key,
            pipelines: None,
            targets: None,
        })
    }

    /// Makes the composite's pipelines for this MSAA mode (reserves them before
    /// the first commit, like every pipeline).
    pub async fn ensure_pipelines(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shaders: &mut Shaders,
        pipelines: &mut RenderPipelines,
        pipeline_layouts: &PipelineLayouts,
        formats: &RenderTextureFormats,
        msaa_sample_count: Option<u32>,
    ) -> Result<()> {
        let shader = ShaderCacheKey::from(ShaderCacheKeyWeightedBlend {});
        shaders.ensure_keys(gpu, [shader.clone()]).await?;
        let shader = shaders.get_key(gpu, shader).await?;
        let over = || {
            BlendComponent::new()
                .with_src_factor(BlendFactor::One)
                .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
                .with_operation(BlendOperation::Add)
        };
        let single = RenderPipelineCacheKey::new(shader, self.pipeline_layout_key)
            .with_primitive(PrimitiveState::new())
            .with_push_fragment_targets(vec![
                ColorTargetState::new(formats.color).with_blend(BlendState::new(over(), over()))
            ]);
        let mut keys = vec![single.clone()];
        keys.extend(
            msaa_sample_count
                .map(|count| single.with_multisample(MultisampleState::new().with_count(count))),
        );
        let keys = pipelines
            .ensure_keys(gpu, shaders, pipeline_layouts, keys)
            .await?;
        self.pipelines = Some(CompositePipelines {
            single: keys[0],
            multisampled: keys.get(1).copied(),
        });
        Ok(())
    }

    pub(crate) fn pipeline_keys(&self) -> Vec<RenderPipelineKey> {
        self.pipelines
            .iter()
            .flat_map(|pipelines| [Some(pipelines.single), pipelines.multisampled])
            .flatten()
            .collect()
    }

    /// Makes the targets, or new ones after a change of the size or of MSAA.
    pub(crate) fn ensure_targets(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        bind_group_layouts: &BindGroupLayouts,
        size: (u32, u32),
        msaa_sample_count: Option<u32>,
    ) -> Result<()> {
        if self.targets.as_ref().is_some_and(|targets| {
            targets.size == size && targets.msaa_sample_count == msaa_sample_count
        }) {
            return Ok(());
        }
        self.retire_targets(gpu);
        let target = |label, format| Target::new(gpu, label, format, size, msaa_sample_count);
        let color = target("Weighted Blend Color", COLOR_FORMAT)?;
        let weight = target("Weighted Blend Weight", WEIGHT_FORMAT)?;
        let descriptor = BindGroupDescriptor::new(
            bind_group_layouts.get(self.layout_key)?,
            Some("Weighted Blend"),
            vec![
                BindGroupEntry::new(
                    0,
                    BindGroupResource::TextureView(Cow::Borrowed(&color.view)),
                ),
                BindGroupEntry::new(
                    1,
                    BindGroupResource::TextureView(Cow::Borrowed(&weight.view)),
                ),
            ],
        );
        let bind_group = gpu.create_bind_group(&descriptor.into());
        self.targets = Some(Targets {
            size,
            msaa_sample_count,
            color,
            weight,
            bind_group,
        });
        Ok(())
    }

    pub(crate) fn retire_targets(&mut self, gpu: &AwsmRendererWebGpu) {
        if let Some(targets) = self.targets.take() {
            targets.color.retire(gpu);
            targets.weight.retire(gpu);
        }
    }

    /// Draws `renderables` and lays them over the picture. The depth is tested
    /// and stays as it is.
    ///
    /// `keep_color`: under MSAA, something is drawn into the 4x picture
    /// afterwards, so it is not enough to change what it was resolved to.
    pub fn render(
        &self,
        ctx: &RenderContext,
        renderables: &[Renderable],
        keep_color: bool,
    ) -> Result<()> {
        let (Some(pipelines), Some(targets)) = (&self.pipelines, &self.targets) else {
            return Ok(());
        };
        let views = &ctx.render_texture_views;
        let no_color = Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let no_weight = Color {
            a: 0.0,
            ..no_color.clone()
        };
        let mut color_attachments = vec![
            targets.color.attachment(&no_color),
            targets.weight.attachment(&no_weight),
        ];
        color_attachments.extend(ctx.reactive_attachment());
        let render_pass = ctx.command_encoder.begin_render_pass(
            &RenderPassDescriptor {
                label: Some("Weighted Blend Pass"),
                color_attachments,
                depth_stencil_attachment: Some(
                    DepthStencilAttachment::new(&views.depth).with_depth_read_only(true),
                ),
                timestamp_writes: ctx
                    .gpu_timestamps
                    .and_then(|t| t.writes_for("Weighted Blend")),
                ..Default::default()
            }
            .into(),
        )?;
        ctx.render_passes
            .material_transparent
            .draw(ctx, &render_pass, renderables)?;
        render_pass.end();

        let (pipeline, attachment) = match pipelines.multisampled {
            // The world pass has resolved it already.
            Some(_) if !keep_color => (
                pipelines.single,
                ColorAttachment::new(&views.composite, LoadOp::Load, StoreOp::Store),
            ),
            Some(multisampled) => (
                multisampled,
                ColorAttachment::new(&views.transparent, LoadOp::Load, StoreOp::Store)
                    .with_resolve_target(&views.composite),
            ),
            None => (
                pipelines.single,
                ColorAttachment::new(&views.transparent, LoadOp::Load, StoreOp::Store),
            ),
        };
        let render_pass = ctx.command_encoder.begin_render_pass(
            &RenderPassDescriptor {
                label: Some("Weighted Blend Composite"),
                color_attachments: vec![attachment],
                timestamp_writes: ctx
                    .gpu_timestamps
                    .and_then(|t| t.writes_for("Weighted Blend Composite")),
                ..Default::default()
            }
            .into(),
        )?;
        render_pass.set_pipeline(ctx.pipelines.render.get(pipeline)?);
        render_pass.set_bind_group(0, &targets.bind_group, None)?;
        render_pass.draw(3);
        render_pass.end();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use slotmap::KeyData;

    use super::*;

    /// The pass a mesh is drawn in follows from this, so it must tell the
    /// targets apart from every other set of the transparent pass, the one with
    /// the reactive mask above all.
    #[test]
    fn weighted_pipelines_are_told_by_their_targets() {
        let key = |targets: Vec<ColorTargetState>| {
            RenderPipelineCacheKey::new(KeyData::from_ffi(1).into(), KeyData::from_ffi(1).into())
                .with_push_fragment_targets(targets)
        };
        let formats = RenderTextureFormats::defaults();
        let color = || ColorTargetState::new(formats.color);
        let mask =
            || crate::render_passes::material_transparent::pipeline::reactive_target(&formats);
        let weighted = mesh_targets().to_vec();
        assert!(is_weighted(&key(weighted.clone())));
        assert!(is_weighted(&key([weighted, vec![mask()]].concat())));
        assert!(!is_weighted(&key(vec![color()])));
        assert!(!is_weighted(&key(vec![color(), mask()])));
    }
}
