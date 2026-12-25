//! Pipeline, bind group and draw of the forward sky.

use std::borrow::Cow;

use awsm_renderer_core::{
    bind_groups::{
        BindGroupDescriptor, BindGroupEntry, BindGroupLayoutResource, BindGroupResource,
        BufferBindingLayout, BufferBindingType, SamplerBindingLayout, TextureBindingLayout,
    },
    buffers::BufferBinding,
    command::render_pass::RenderPassEncoder,
    pipeline::{
        depth_stencil::DepthStencilState, fragment::ColorTargetState,
        multisample::MultisampleState, primitive::PrimitiveState,
    },
    renderer::AwsmRendererWebGpu,
    texture::{TextureSampleType, TextureViewDimension},
};

use crate::{
    bind_group_layout::{
        BindGroupLayoutCacheKey, BindGroupLayoutCacheKeyEntry, BindGroupLayoutKey, BindGroupLayouts,
    },
    bind_groups::{AwsmBindGroupError, BindGroupRecreateContext},
    error::Result,
    pipeline_layouts::{PipelineLayoutCacheKey, PipelineLayoutKey, PipelineLayouts},
    pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelineKey, RenderPipelines},
    render::RenderContext,
    render_passes::forward_sky::shader::cache_key::ShaderCacheKeyForwardSky,
    render_textures::RenderTextureFormats,
    shaders::{ShaderCacheKey, Shaders},
};

/// The forward sky.
pub struct ForwardSkyRenderPass {
    layout_key: BindGroupLayoutKey,
    pipeline_layout_key: PipelineLayoutKey,
    /// For the MSAA mode of the last [`Self::ensure_pipeline`].
    pipeline: Option<RenderPipelineKey>,
    bind_group: Option<web_sys::GpuBindGroup>,
}

impl ForwardSkyRenderPass {
    pub fn new(
        gpu: &AwsmRendererWebGpu,
        bind_group_layouts: &mut BindGroupLayouts,
        pipeline_layouts: &mut PipelineLayouts,
    ) -> Result<Self> {
        let fragment = |resource| BindGroupLayoutCacheKeyEntry {
            resource,
            visibility_vertex: false,
            visibility_fragment: true,
            visibility_compute: false,
        };
        let uniform = || {
            fragment(BindGroupLayoutResource::Buffer(
                BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
            ))
        };
        let layout_key = bind_group_layouts.get_key(
            gpu,
            BindGroupLayoutCacheKey {
                entries: vec![
                    uniform(),
                    uniform(),
                    fragment(BindGroupLayoutResource::Texture(
                        TextureBindingLayout::new()
                            .with_view_dimension(TextureViewDimension::Cube)
                            .with_sample_type(TextureSampleType::Float),
                    )),
                    fragment(BindGroupLayoutResource::Sampler(SamplerBindingLayout::new())),
                ],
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
            pipeline: None,
            bind_group: None,
        })
    }

    /// Makes the pipeline for this MSAA mode (reserves it before the first
    /// commit, like every pipeline).
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_pipeline(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shaders: &mut Shaders,
        pipelines: &mut RenderPipelines,
        pipeline_layouts: &PipelineLayouts,
        formats: &RenderTextureFormats,
        depth: crate::depth_convention::DepthConvention,
        msaa_sample_count: Option<u32>,
    ) -> Result<()> {
        let shader = ShaderCacheKey::from(ShaderCacheKeyForwardSky {
            reverse_z: depth.reverse_z,
        });
        shaders.ensure_keys(gpu, [shader.clone()]).await?;
        let shader = shaders.get_key(gpu, shader).await?;
        let mut key = RenderPipelineCacheKey::new(shader, self.pipeline_layout_key)
            .with_primitive(PrimitiveState::new())
            .with_depth_stencil(
                DepthStencilState::new(formats.depth)
                    .with_depth_write_enabled(false)
                    .with_depth_compare(depth.compare()),
            )
            .with_push_fragment_targets(vec![ColorTargetState::new(formats.color)]);
        if let Some(count) = msaa_sample_count {
            key = key.with_multisample(MultisampleState::new().with_count(count));
        }
        let keys = pipelines
            .ensure_keys(gpu, shaders, pipeline_layouts, vec![key])
            .await?;
        self.pipeline = Some(keys[0]);
        Ok(())
    }

    pub fn recreate(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let skybox = &ctx.environment.skybox;
        let entries = vec![
            BindGroupEntry::new(
                0,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.camera.gpu_buffer)),
            ),
            BindGroupEntry::new(
                1,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.lights.gpu_info_buffer)),
            ),
            BindGroupEntry::new(
                2,
                BindGroupResource::TextureView(Cow::Borrowed(&skybox.texture_view)),
            ),
            BindGroupEntry::new(3, BindGroupResource::Sampler(&skybox.sampler)),
        ];
        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts.get(self.layout_key)?,
            Some("Forward Sky"),
            entries,
        );
        self.bind_group = Some(ctx.gpu.create_bind_group(&descriptor.into()));
        Ok(())
    }

    /// Draws the sky behind what is already in `render_pass`.
    pub fn draw(&self, ctx: &RenderContext, render_pass: &RenderPassEncoder) -> Result<()> {
        // No pipeline before the first commit: the clear colour stays.
        let Some(pipeline) = self.pipeline else {
            return Ok(());
        };
        let bind_group = self
            .bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Forward Sky".to_string()))?;
        render_pass.set_pipeline(ctx.pipelines.render.get(pipeline)?);
        render_pass.set_bind_group(0, bind_group, None)?;
        render_pass.draw(3);
        Ok(())
    }
}
