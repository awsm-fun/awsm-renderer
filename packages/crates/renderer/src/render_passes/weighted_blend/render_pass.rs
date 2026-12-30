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
    pipeline_layouts::{PipelineLayoutCacheKey, PipelineLayouts},
    pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelineKey, RenderPipelines},
    render::RenderContext,
    render_passes::weighted_blend::shader::cache_key::ShaderCacheKeyWeightedBlend,
    render_textures::{AwsmRenderTextureError, RenderTextureFormats},
    renderable::Renderable,
    shaders::{ShaderCacheKey, Shaders},
};

/// The format of both targets: the light needs the range of a half float.
const FORMAT: TextureFormat = TextureFormat::Rgba16float;

/// The targets a blended mesh writes: neither blending depends on the order.
///
/// 0. The sum of the weighted colours, and in the alpha what the layers let through.
/// 1. The sum of the light the layers add, and in the alpha of the weighted coverages.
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
        ColorTargetState::new(FORMAT).with_blend(BlendState {
            color: add(),
            alpha: let_through,
        }),
        ColorTargetState::new(FORMAT).with_blend(BlendState {
            color: add(),
            alpha: add(),
        }),
    ]
}

/// Whether a pipeline of the transparent pass draws into [`mesh_targets`]. The
/// blending of the first one is like no other's.
pub(crate) fn is_weighted(key: &RenderPipelineCacheKey) -> bool {
    key.fragment_targets.first() == Some(&mesh_targets()[0])
}

/// The passes of [`Transparency::WeightedBlended`](crate::transparency::Transparency).
pub struct WeightedBlendRenderPass {
    pipelines: Vec<CompositePipeline>,
    /// Made on the first frame that draws such a mesh.
    targets: Option<Targets>,
}

/// The composite for one MSAA mode.
struct CompositePipeline {
    msaa_sample_count: Option<u32>,
    bind_group_layout: BindGroupLayoutKey,
    key: RenderPipelineKey,
}

struct Targets {
    size: (u32, u32),
    msaa_sample_count: Option<u32>,
    color: Target,
    light: Target,
    bind_group: web_sys::GpuBindGroup,
}

struct Target {
    texture: web_sys::GpuTexture,
    view: web_sys::GpuTextureView,
}

impl Target {
    fn new(
        gpu: &AwsmRendererWebGpu,
        label: &str,
        (width, height): (u32, u32),
        msaa_sample_count: Option<u32>,
    ) -> std::result::Result<Self, AwsmRenderTextureError> {
        let mut descriptor = TextureDescriptor::new(
            FORMAT,
            Extent3d::new(width, Some(height), Some(1)),
            TextureUsage::new()
                .with_render_attachment()
                .with_texture_binding(),
        )
        .with_label(label);
        if let Some(count) = msaa_sample_count {
            descriptor = descriptor.with_sample_count(count);
        }
        let texture = gpu
            .create_texture(&descriptor.into())
            .map_err(AwsmRenderTextureError::CreateTexture)?;
        let view = texture
            .create_view()
            .map_err(|e| AwsmRenderTextureError::CreateTextureView(format!("{label}: {e:?}")))?;
        Ok(Self { texture, view })
    }

    fn attachment<'a, 'b>(&'a self, clear: &'b Color) -> ColorAttachment<'a, 'b> {
        ColorAttachment::new(&self.view, LoadOp::Clear, StoreOp::Store).with_clear_color(clear)
    }
}

impl Default for WeightedBlendRenderPass {
    fn default() -> Self {
        Self::new()
    }
}

impl WeightedBlendRenderPass {
    pub fn new() -> Self {
        Self {
            pipelines: Vec::new(),
            targets: None,
        }
    }

    /// Makes the composite's pipeline for this MSAA mode (reserves it before the
    /// first commit, like every pipeline).
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_pipeline(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        bind_group_layouts: &mut BindGroupLayouts,
        pipeline_layouts: &mut PipelineLayouts,
        shaders: &mut Shaders,
        pipelines: &mut RenderPipelines,
        formats: &RenderTextureFormats,
        msaa_sample_count: Option<u32>,
    ) -> Result<()> {
        // One reserved for another mode was never made: it isn't needed.
        self.pipelines.retain(|pipeline| {
            pipeline.msaa_sample_count == msaa_sample_count
                || pipelines.release_reserved([pipeline.key]) == 0
        });
        if self.pipeline(msaa_sample_count).is_some() {
            return Ok(());
        }
        let texture = || BindGroupLayoutCacheKeyEntry {
            resource: BindGroupLayoutResource::Texture(
                TextureBindingLayout::new()
                    .with_view_dimension(TextureViewDimension::N2d)
                    .with_sample_type(TextureSampleType::UnfilterableFloat)
                    .with_multisampled(msaa_sample_count.is_some()),
            ),
            visibility_vertex: false,
            visibility_fragment: true,
            visibility_compute: false,
        };
        let bind_group_layout = bind_group_layouts.get_key(
            gpu,
            BindGroupLayoutCacheKey {
                entries: vec![texture(), texture()],
            },
        )?;
        let pipeline_layout = pipeline_layouts.get_key(
            gpu,
            bind_group_layouts,
            PipelineLayoutCacheKey::new(vec![bind_group_layout]),
        )?;
        let shader = ShaderCacheKey::from(ShaderCacheKeyWeightedBlend {
            multisampled: msaa_sample_count.is_some(),
        });
        shaders.ensure_keys(gpu, [shader.clone()]).await?;
        let shader = shaders.get_key(gpu, shader).await?;
        let over = || {
            BlendComponent::new()
                .with_src_factor(BlendFactor::One)
                .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
                .with_operation(BlendOperation::Add)
        };
        let mut key = RenderPipelineCacheKey::new(shader, pipeline_layout)
            .with_primitive(PrimitiveState::new())
            .with_push_fragment_targets(vec![
                ColorTargetState::new(formats.color).with_blend(BlendState::new(over(), over()))
            ]);
        if let Some(count) = msaa_sample_count {
            key = key.with_multisample(MultisampleState::new().with_count(count));
        }
        let keys = pipelines
            .ensure_keys(gpu, shaders, pipeline_layouts, vec![key])
            .await?;
        self.pipelines.push(CompositePipeline {
            msaa_sample_count,
            bind_group_layout,
            key: keys[0],
        });
        Ok(())
    }

    fn pipeline(&self, msaa_sample_count: Option<u32>) -> Option<&CompositePipeline> {
        self.pipelines
            .iter()
            .find(|pipeline| pipeline.msaa_sample_count == msaa_sample_count)
    }

    pub(crate) fn pipeline_keys(&self) -> impl Iterator<Item = RenderPipelineKey> + '_ {
        self.pipelines.iter().map(|pipeline| pipeline.key)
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
        let Some(layout) = self
            .pipeline(msaa_sample_count)
            .map(|pipeline| pipeline.bind_group_layout)
        else {
            return Ok(());
        };
        let color = Target::new(gpu, "Weighted Blend Color", size, msaa_sample_count)?;
        let light = Target::new(gpu, "Weighted Blend Light", size, msaa_sample_count)?;
        let entry = |binding, target: &Target| {
            BindGroupEntry::new(
                binding,
                BindGroupResource::TextureView(Cow::Owned(target.view.clone())),
            )
        };
        let descriptor = BindGroupDescriptor::new(
            bind_group_layouts.get(layout)?,
            Some("Weighted Blend"),
            vec![entry(0, &color), entry(1, &light)],
        );
        let bind_group = gpu.create_bind_group(&descriptor.into());
        self.targets = Some(Targets {
            size,
            msaa_sample_count,
            color,
            light,
            bind_group,
        });
        Ok(())
    }

    pub(crate) fn retire_targets(&mut self, gpu: &AwsmRendererWebGpu) {
        if let Some(targets) = self.targets.take() {
            gpu.retire_texture(targets.color.texture);
            gpu.retire_texture(targets.light.texture);
        }
    }

    /// Draws `renderables` and lays them over the picture, under MSAA sample by
    /// sample: the edge of something opaque in front of them stays clean. The
    /// depth is tested and stays as it is.
    ///
    /// `keep_color`: under MSAA, something is drawn into the 4x picture
    /// afterwards, so store it.
    pub fn render(
        &self,
        ctx: &RenderContext,
        renderables: &[Renderable],
        keep_color: bool,
    ) -> Result<()> {
        let Some(targets) = &self.targets else {
            return Ok(());
        };
        let Some(pipeline) = self.pipeline(targets.msaa_sample_count) else {
            return Ok(());
        };
        let views = &ctx.render_texture_views;
        let no_color = Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let no_light = Color {
            a: 0.0,
            ..no_color.clone()
        };
        let mut color_attachments = vec![
            targets.color.attachment(&no_color),
            targets.light.attachment(&no_light),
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

        let msaa_on = targets.msaa_sample_count.is_some();
        let mut attachment = ColorAttachment::new(
            &views.transparent,
            LoadOp::Load,
            if msaa_on && !keep_color {
                StoreOp::Discard
            } else {
                StoreOp::Store
            },
        );
        if msaa_on {
            attachment = attachment.with_resolve_target(&views.composite);
        }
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
        render_pass.set_pipeline(ctx.pipelines.render.get(pipeline.key)?);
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
