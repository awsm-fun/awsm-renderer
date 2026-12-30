//! The optional depth prepass of the forward path
//! ([`RendererFeatures::forward_depth_prepass`]): the opaque meshes drawn once
//! for their depth, at the start of the same render pass, so that the depth
//! test then rejects everything that is not the nearest surface.
//!
//! Its pipelines know nothing of the materials: there are at most four,
//! whatever the scene. They share the layout of the pass, so no bind group is
//! set twice.

use awsm_renderer_core::{pipeline::fragment::ColorTargetState, renderer::AwsmRendererWebGpu};

use crate::{
    anti_alias::AntiAliasing,
    dynamic_materials::ShadingBase,
    error::Result,
    features::RendererFeatures,
    meshes::mesh::Mesh,
    pipeline_layouts::{PipelineLayoutKey, PipelineLayouts},
    pipelines::render_pipeline::{RenderPipelineKey, RenderPipelines},
    render::RenderContext,
    render_passes::material_transparent::{
        bind_group::MaterialTransparentBindGroups,
        pipeline::{build_transparent_pipeline_cache_key, cull_mode, geometry_buffer_layouts},
        shader::cache_key::{PrepassRole, ShaderCacheKeyMaterialTransparent},
    },
    render_textures::RenderTextureFormats,
    shaders::{ShaderCacheKey, Shaders},
};

/// What the pipelines were made for.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    /// A new one after the texture pool grew.
    pipeline_layout_key: PipelineLayoutKey,
    msaa_sample_count: Option<u32>,
}

/// The pipelines of the prepass.
#[derive(Default)]
pub struct ForwardDepthPrepass {
    /// `[instanced][double_sided]`
    pipelines: Option<(Target, [[RenderPipelineKey; 2]; 2])>,
}

impl ForwardDepthPrepass {
    /// Makes the pipelines (reserves them before the first commit, like every
    /// pipeline).
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_pipelines(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shaders: &mut Shaders,
        pipelines: &mut RenderPipelines,
        pipeline_layouts: &PipelineLayouts,
        bind_groups: &MaterialTransparentBindGroups,
        pipeline_layout_key: PipelineLayoutKey,
        formats: &RenderTextureFormats,
        anti_aliasing: &AntiAliasing,
        features: &RendererFeatures,
    ) -> Result<()> {
        let target = Target {
            pipeline_layout_key,
            msaa_sample_count: anti_aliasing.msaa_sample_count,
        };
        let shader_cache_keys = [false, true].map(|instanced| {
            ShaderCacheKey::from(shader_cache_key(
                instanced,
                bind_groups.texture_pool_arrays_len,
                bind_groups.texture_pool_samplers_len,
                features.reverse_z,
            ))
        });
        shaders.ensure_keys(gpu, shader_cache_keys.clone()).await?;

        let mut color = ColorTargetState::new(formats.color);
        color.write_mask_all = false;
        let color = [color];
        let mut cache_keys = Vec::with_capacity(4);
        for (instanced, shader_cache_key) in [false, true].into_iter().zip(shader_cache_keys) {
            let shader_key = shaders.get_key(gpu, shader_cache_key).await?;
            for double_sided in [false, true] {
                cache_keys.push(build_transparent_pipeline_cache_key(
                    formats.depth,
                    pipeline_layout_key,
                    shader_key,
                    geometry_buffer_layouts(instanced, false),
                    &color,
                    target.msaa_sample_count,
                    cull_mode(double_sided),
                    true,
                    features.depth().compare(),
                ));
            }
        }
        let keys = pipelines
            .ensure_keys(gpu, shaders, pipeline_layouts, cache_keys)
            .await?;
        let new = [[keys[0], keys[1]], [keys[2], keys[3]]];
        if let Some((_, old)) = self.pipelines.replace((target, new)) {
            // Reserved for a texture pool that has grown since: nothing would
            // draw with them.
            let stale = old.into_iter().flatten().filter(|key| !keys.contains(key));
            pipelines.release_reserved(stale);
        }
        Ok(())
    }

    /// The pipeline that draws the depth of `mesh`. `None` when the mesh is not
    /// in the prepass, or when the pipelines are not (or no longer) the right
    /// ones: then it is only shaded, which gives the same picture.
    pub fn pipeline<'a>(
        &self,
        ctx: &'a RenderContext,
        mesh: &Mesh,
    ) -> Option<&'a web_sys::GpuRenderPipeline> {
        let (target, keys) = self.pipelines.as_ref()?;
        let current = Target {
            pipeline_layout_key: ctx
                .render_passes
                .material_transparent
                .pipelines
                .pipeline_layout_key(),
            msaa_sample_count: ctx.anti_aliasing.msaa_sample_count,
        };
        // A cutout decides in its shading what it covers, and a vertex hook
        // where its surface is.
        let moves_or_cuts = ctx.materials.alpha_cutoff(mesh.material_key).is_some()
            || ctx
                .dynamic_materials
                .has_vertex_shader(ctx.materials.canonical_shader_id(mesh.material_key));
        if *target != current || moves_or_cuts {
            return None;
        }
        let key = keys[mesh.instanced as usize][mesh.double_sided as usize];
        ctx.pipelines.render.get(key).ok()
    }
}

/// The shader of the prepass: the vertex stage of the pass without a material,
/// and no output.
pub(crate) fn shader_cache_key(
    instanced: bool,
    texture_pool_arrays_len: u32,
    texture_pool_samplers_len: u32,
    reverse_z: bool,
) -> ShaderCacheKeyMaterialTransparent {
    ShaderCacheKeyMaterialTransparent {
        instancing_transforms: instanced,
        attributes: Default::default(),
        texture_pool_arrays_len,
        texture_pool_samplers_len,
        msaa_sample_count: None,
        reactive: false,
        hud_post: false,
        weighted: false,
        mipmaps: false,
        reverse_z,
        base: ShadingBase::Unlit,
        forward_opaque: true,
        pbr_features: 0,
        tangents: false,
        prepass: PrepassRole::DepthOnly,
        dispatch_hash: 0,
        dynamic_shader_id: None,
        dynamic_shader: None,
        dynamic_vertex_shader: None,
        froxel_slice_count: crate::render_passes::light_culling::DEFAULT_SLICE_COUNT,
    }
}
