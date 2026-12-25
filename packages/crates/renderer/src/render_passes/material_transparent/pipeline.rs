//! Transparent material pass pipeline setup.

use awsm_renderer_core::compare::CompareFunction;
use awsm_renderer_core::pipeline::depth_stencil::DepthStencilState;
use awsm_renderer_core::pipeline::fragment::{
    BlendComponent, BlendFactor, BlendOperation, BlendState, ColorTargetState,
};
use awsm_renderer_core::pipeline::multisample::MultisampleState;
use awsm_renderer_core::pipeline::primitive::{
    CullMode, FrontFace, PrimitiveState, PrimitiveTopology,
};
use awsm_renderer_core::pipeline::vertex::{
    VertexAttribute, VertexBufferLayout, VertexFormat, VertexStepMode,
};
use awsm_renderer_core::renderer::AwsmRendererWebGpu;
use awsm_renderer_core::texture::TextureFormat;
use awsm_renderer_materials::MaterialShaderId;
use slotmap::SecondaryMap;

use crate::anti_alias::AntiAliasing;
use crate::error::Result;
use crate::meshes::buffer_info::{
    MeshBufferCustomVertexAttributeInfo, MeshBufferInfo, MeshBufferInfoKey, MeshBufferInfos,
    MeshBufferVertexAttributeInfo, MeshBufferVertexInfo,
};
use crate::meshes::mesh::Mesh;
use crate::meshes::MeshKey;
use crate::pipeline_layouts::{PipelineLayoutCacheKey, PipelineLayoutKey, PipelineLayouts};
use crate::pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelineKey};
use crate::pipelines::Pipelines;
use crate::render_passes::{
    material_transparent::{
        bind_group::MaterialTransparentBindGroups,
        shader::cache_key::ShaderCacheKeyMaterialTransparent,
    },
    shared::material::cache_key::ShaderMaterialVertexAttributes,
    RenderPassInitContext,
};
use crate::render_textures::RenderTextureFormats;
use crate::shaders::{ShaderKey, Shaders};
use crate::textures::Textures;

/// Render pipeline cache for transparent materials.
pub struct MaterialTransparentPipelines {
    pipeline_layout_key: PipelineLayoutKey,
    render_pipeline_keys: SecondaryMap<MeshKey, RenderPipelineKey>,
}

impl MaterialTransparentPipelines {
    /// Creates pipeline layout state for transparent materials.
    pub async fn new(
        ctx: &mut RenderPassInitContext<'_>,
        bind_groups: &MaterialTransparentBindGroups,
    ) -> Result<Self> {
        // Note: this adapter exposes only `maxBindGroups=4` so the
        // transparent pipeline cannot also bind the shared shadow
        // 16.B layout: `lights` folded into `main`, freeing slot 1
        // for `shadows`. Slot order is `main / shadows / texture_pool
        // / mesh_material` — matches `get_bind_groups`'s return order.
        let pipeline_layout_cache_key = PipelineLayoutCacheKey::new(vec![
            bind_groups.main_bind_group_layout_key,
            bind_groups.shadows_bind_group_layout_key,
            bind_groups.texture_pool_textures_bind_group_layout_key,
            bind_groups.mesh_material_bind_group_layout_key,
        ]);

        let pipeline_layout_key = ctx.pipeline_layouts.get_key(
            ctx.gpu,
            ctx.bind_group_layouts,
            pipeline_layout_cache_key,
        )?;

        Ok(Self {
            pipeline_layout_key,
            render_pipeline_keys: SecondaryMap::new(),
        })
    }

    /// Creates and caches a render pipeline for a single mesh.
    ///
    /// `material_writes_depth` is supplied by the caller (computed
    /// from `Materials::transparent_writes_depth(mesh.material_key)`)
    /// because this function lives in a sub-module that doesn't carry a
    /// `&Materials` of its own. It drives the depth-write state — see
    /// `build_transparent_pipeline_cache_key` for the rationale.
    ///
    /// Thin wrapper over [`Self::set_render_pipeline_keys_batched`].
    /// Hot-path one-mesh callers (procedural meshes inserted live,
    /// instancing-promotion) keep their existing single-await API;
    /// bulk callers (gltf populate, texture-pool finalize) should use
    /// the batched form so Dawn parallelises the compiles.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_render_pipeline_key(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        mesh: &Mesh,
        mesh_key: MeshKey,
        buffer_info_key: MeshBufferInfoKey,
        shaders: &mut Shaders,
        pipelines: &mut Pipelines,
        material_bind_groups: &MaterialTransparentBindGroups,
        pipeline_layouts: &PipelineLayouts,
        mesh_buffer_infos: &MeshBufferInfos,
        anti_aliasing: &AntiAliasing,
        textures: &Textures,
        render_texture_formats: &RenderTextureFormats,
        depth_compare: CompareFunction,
        reverse_z: bool,
        material_writes_depth: bool,
        material_opaque: bool,
        material_base: crate::dynamic_materials::ShadingBase,
        material_pbr_features: u32,
        dynamic_shader_id: Option<MaterialShaderId>,
        dynamic_shader: Option<
            crate::render_passes::material_opaque::shader::cache_key::DynamicShaderInfo,
        >,
        dynamic_vertex_shader: Option<
            crate::render_passes::geometry::shader::cache_key::DynamicVertexShaderInfo,
        >,
    ) -> Result<RenderPipelineKey> {
        let keys = self
            .set_render_pipeline_keys_batched(
                gpu,
                std::iter::once(TransparentMeshPipelineRequest {
                    mesh,
                    mesh_key,
                    buffer_info_key,
                    writes_depth: material_writes_depth,
                    opaque: material_opaque,
                    base: material_base,
                    pbr_features: material_pbr_features,
                    dynamic_shader_id,
                    dynamic_shader,
                    dynamic_vertex_shader,
                }),
                shaders,
                pipelines,
                material_bind_groups,
                pipeline_layouts,
                mesh_buffer_infos,
                anti_aliasing,
                textures,
                render_texture_formats,
                depth_compare,
                reverse_z,
            )
            .await?;
        Ok(keys[0])
    }

    /// Updates the per-pass pipeline layout key after a
    /// texture-pool layout change. Sync; just rebuilds the
    /// `PipelineLayouts` cache entry against the new bind-group
    /// layouts.
    pub fn refresh_pipeline_layout(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        bind_group_layouts: &mut crate::bind_group_layout::BindGroupLayouts,
        pipeline_layouts: &mut PipelineLayouts,
        bind_groups: &MaterialTransparentBindGroups,
    ) -> Result<()> {
        let pipeline_layout_cache_key = PipelineLayoutCacheKey::new(vec![
            bind_groups.main_bind_group_layout_key,
            bind_groups.shadows_bind_group_layout_key,
            bind_groups.texture_pool_textures_bind_group_layout_key,
            bind_groups.mesh_material_bind_group_layout_key,
        ]);
        self.pipeline_layout_key =
            pipeline_layouts.get_key(gpu, bind_group_layouts, pipeline_layout_cache_key)?;
        Ok(())
    }

    /// Returns the shader cache keys this batch would compile.
    /// Sync; the pooled `finalize_gpu_textures` path uses this to
    /// merge per-mesh transparent shader-warm into a single
    /// cross-pass `Shaders::ensure_keys`.
    pub fn shader_cache_keys_for_requests<'a, I>(
        requests: I,
        material_bind_groups: &MaterialTransparentBindGroups,
        mesh_buffer_infos: &MeshBufferInfos,
        anti_aliasing: &AntiAliasing,
        reverse_z: bool,
    ) -> Result<Vec<ShaderCacheKeyMaterialTransparent>>
    where
        I: IntoIterator<Item = &'a TransparentMeshPipelineRequest<'a>>,
    {
        let texture_pool_arrays_len = material_bind_groups.texture_pool_arrays_len;
        let texture_pool_samplers_len = material_bind_groups.texture_pool_samplers_len;
        let mut out = Vec::new();
        for req in requests {
            let mesh_buffer_info = mesh_buffer_infos.get(req.buffer_info_key)?;
            out.push(ShaderCacheKeyMaterialTransparent {
                attributes: mesh_buffer_info.into(),
                texture_pool_arrays_len,
                texture_pool_samplers_len,
                msaa_sample_count: anti_aliasing.msaa_sample_count,
                reactive: writes_reactive(anti_aliasing, req.mesh),
                hud_post: hud_post(anti_aliasing, req.mesh),
                mipmaps: anti_aliasing.mipmap,
                reverse_z,
                base: req.base,
                forward_opaque: req.opaque,
                pbr_features: req.pbr_features,
                dispatch_hash: 0,
                dynamic_shader_id: req.dynamic_shader_id,
                dynamic_shader: req.dynamic_shader.clone(),
                dynamic_vertex_shader: req.dynamic_vertex_shader.clone(),
                instancing_transforms: req.mesh.instanced,
                // GPU light-culling consumer-side cache key field
                // (froxel slice count baked into the z-slice math).
                froxel_slice_count: crate::render_passes::light_culling::DEFAULT_SLICE_COUNT,
            });
        }
        Ok(out)
    }

    /// Builds the per-mesh render pipeline cache keys. Requires that
    /// `shaders` has already warmed every cache key returned by
    /// [`Self::shader_cache_keys_for_requests`]. Sync apart from the
    /// `Shaders::get_key` hash hits.
    #[allow(clippy::too_many_arguments)]
    pub async fn pipeline_cache_keys_for_requests<'a, I>(
        &self,
        gpu: &AwsmRendererWebGpu,
        requests: I,
        shaders: &mut Shaders,
        material_bind_groups: &MaterialTransparentBindGroups,
        mesh_buffer_infos: &MeshBufferInfos,
        anti_aliasing: &AntiAliasing,
        render_texture_formats: &RenderTextureFormats,
        depth_compare: CompareFunction,
        reverse_z: bool,
    ) -> Result<Vec<RenderPipelineCacheKey>>
    where
        I: IntoIterator<Item = &'a TransparentMeshPipelineRequest<'a>>,
    {
        let texture_pool_arrays_len = material_bind_groups.texture_pool_arrays_len;
        let texture_pool_samplers_len = material_bind_groups.texture_pool_samplers_len;

        let mut out = Vec::new();
        for req in requests {
            let mesh_buffer_info = mesh_buffer_infos.get(req.buffer_info_key)?;
            let shader_cache_key = ShaderCacheKeyMaterialTransparent {
                attributes: mesh_buffer_info.into(),
                texture_pool_arrays_len,
                texture_pool_samplers_len,
                msaa_sample_count: anti_aliasing.msaa_sample_count,
                reactive: writes_reactive(anti_aliasing, req.mesh),
                hud_post: hud_post(anti_aliasing, req.mesh),
                mipmaps: anti_aliasing.mipmap,
                reverse_z,
                base: req.base,
                forward_opaque: req.opaque,
                pbr_features: req.pbr_features,
                dispatch_hash: 0,
                dynamic_shader_id: req.dynamic_shader_id,
                dynamic_shader: req.dynamic_shader.clone(),
                dynamic_vertex_shader: req.dynamic_vertex_shader.clone(),
                instancing_transforms: req.mesh.instanced,
                froxel_slice_count: crate::render_passes::light_culling::DEFAULT_SLICE_COUNT,
            };
            let reactive = shader_cache_key.reactive;
            let shader_key = shaders.get_key(gpu, shader_cache_key).await?;
            let vbo_layouts = vertex_buffer_layouts(req.mesh.instanced, mesh_buffer_info);
            let cull_mode = if req.mesh.double_sided {
                CullMode::None
            } else {
                CullMode::Back
            };
            out.push(build_transparent_pipeline_cache_key(
                render_texture_formats.depth,
                self.pipeline_layout_key,
                shader_key,
                vbo_layouts,
                &color_targets(render_texture_formats, reactive, req.opaque),
                anti_aliasing.msaa_sample_count,
                cull_mode,
                req.writes_depth,
                depth_compare,
            ));
        }
        Ok(out)
    }

    /// Installs pre-resolved render pipeline keys against the given
    /// mesh keys. Sync; the caller is responsible for running
    /// `RenderPipelines::ensure_keys` with the corresponding cache
    /// keys first.
    pub fn install_per_mesh_keys(
        &mut self,
        mesh_keys: impl IntoIterator<Item = MeshKey>,
        pipeline_keys: impl IntoIterator<Item = RenderPipelineKey>,
    ) {
        for (mesh_key, pipeline_key) in mesh_keys.into_iter().zip(pipeline_keys) {
            self.render_pipeline_keys.insert(mesh_key, pipeline_key);
        }
    }

    /// Batched form of [`Self::set_render_pipeline_key`] — issues one
    /// `Shaders::ensure_keys` + one `RenderPipelines::ensure_keys` for
    /// the entire request list, then folds the results into the
    /// per-mesh `render_pipeline_keys` map.
    ///
    /// On a cold PSO disk cache this turns "N meshes × per-mesh wall
    /// clock for shader + pipeline compile" into max(shader_compile) +
    /// max(pipeline_compile) bounded by Dawn's compile pool. Returns
    /// the resolved keys in request order so the caller can pair them
    /// with their inputs (e.g. for follow-up bookkeeping).
    #[allow(clippy::too_many_arguments)]
    pub async fn set_render_pipeline_keys_batched<'a, I>(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        requests: I,
        shaders: &mut Shaders,
        pipelines: &mut Pipelines,
        material_bind_groups: &MaterialTransparentBindGroups,
        pipeline_layouts: &PipelineLayouts,
        mesh_buffer_infos: &MeshBufferInfos,
        anti_aliasing: &AntiAliasing,
        _textures: &Textures,
        render_texture_formats: &RenderTextureFormats,
        depth_compare: CompareFunction,
        reverse_z: bool,
    ) -> Result<Vec<RenderPipelineKey>>
    where
        I: IntoIterator<Item = TransparentMeshPipelineRequest<'a>>,
    {
        // Collect inputs into a vec so we can iterate twice.
        let requests: Vec<TransparentMeshPipelineRequest<'a>> = requests.into_iter().collect();
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let texture_pool_arrays_len = material_bind_groups.texture_pool_arrays_len;
        let texture_pool_samplers_len = material_bind_groups.texture_pool_samplers_len;

        // Build all shader cache keys first.
        let mut shader_cache_keys: Vec<ShaderCacheKeyMaterialTransparent> =
            Vec::with_capacity(requests.len());
        for req in &requests {
            let mesh_buffer_info = mesh_buffer_infos.get(req.buffer_info_key)?;
            shader_cache_keys.push(ShaderCacheKeyMaterialTransparent {
                attributes: mesh_buffer_info.into(),
                texture_pool_arrays_len,
                texture_pool_samplers_len,
                msaa_sample_count: anti_aliasing.msaa_sample_count,
                reactive: writes_reactive(anti_aliasing, req.mesh),
                hud_post: hud_post(anti_aliasing, req.mesh),
                mipmaps: anti_aliasing.mipmap,
                reverse_z,
                base: req.base,
                forward_opaque: req.opaque,
                pbr_features: req.pbr_features,
                dispatch_hash: 0,
                dynamic_shader_id: req.dynamic_shader_id,
                dynamic_shader: req.dynamic_shader.clone(),
                dynamic_vertex_shader: req.dynamic_vertex_shader.clone(),
                instancing_transforms: req.mesh.instanced,
                froxel_slice_count: crate::render_passes::light_culling::DEFAULT_SLICE_COUNT,
            });
        }

        // Batch 1: shader compiles in parallel.
        shaders
            .ensure_keys(
                gpu,
                shader_cache_keys
                    .iter()
                    .cloned()
                    .map(crate::shaders::ShaderCacheKey::from),
            )
            .await?;

        // Build per-mesh pipeline cache keys (shaders now warm).
        let mut pipeline_cache_keys: Vec<RenderPipelineCacheKey> =
            Vec::with_capacity(requests.len());
        for (req, shader_cache_key) in requests.iter().zip(shader_cache_keys.iter()) {
            let mesh_buffer_info = mesh_buffer_infos.get(req.buffer_info_key)?;
            let shader_key = shaders.get_key(gpu, shader_cache_key.clone()).await?;
            let vbo_layouts = vertex_buffer_layouts(req.mesh.instanced, mesh_buffer_info);
            let cull_mode = if req.mesh.double_sided {
                CullMode::None
            } else {
                CullMode::Back
            };
            pipeline_cache_keys.push(build_transparent_pipeline_cache_key(
                render_texture_formats.depth,
                self.pipeline_layout_key,
                shader_key,
                vbo_layouts,
                &color_targets(
                    render_texture_formats,
                    shader_cache_key.reactive,
                    req.opaque,
                ),
                anti_aliasing.msaa_sample_count,
                cull_mode,
                req.writes_depth,
                depth_compare,
            ));
        }

        // Batch 2: render pipeline creates in parallel.
        let pipeline_keys = pipelines
            .render
            .ensure_keys(gpu, shaders, pipeline_layouts, pipeline_cache_keys)
            .await?;

        // Fold per-mesh map.
        for (req, &pipeline_key) in requests.iter().zip(pipeline_keys.iter()) {
            self.render_pipeline_keys.insert(req.mesh_key, pipeline_key);
        }

        Ok(pipeline_keys)
    }

    /// Returns the cached render pipeline key for a mesh, if present.
    pub fn get_render_pipeline_key(&self, mesh_key: MeshKey) -> Option<RenderPipelineKey> {
        self.render_pipeline_keys.get(mesh_key).cloned()
    }

    /// Copies a cached pipeline key from one mesh to another.
    pub fn clone_render_pipeline_key(&mut self, from: MeshKey, to: MeshKey) {
        if let Some(key) = self.render_pipeline_keys.get(from).cloned() {
            self.render_pipeline_keys.insert(to, key);
        }
    }

    /// Removes the cached render pipeline key for a mesh, if present.
    pub fn remove_render_pipeline_key(&mut self, mesh_key: MeshKey) -> Option<RenderPipelineKey> {
        self.render_pipeline_keys.remove(mesh_key)
    }

    /// Drop every cached per-mesh render-pipeline-key reference. The transparent
    /// shader is keyed on the dynamic-material set (`dispatch_hash`), so a
    /// bucket-SET change makes the cached keys stale. Called from
    /// `relayout_bucket_buffers` BEFORE the pipeline-pool sweep so evicted pool
    /// entries aren't left dangling here — each transparent mesh recompiles its
    /// pipeline on the next transparent pass (normal cache-miss path). Part of
    /// the dynamic-material pipeline-leak fix.
    pub fn clear_dynamic_pipelines(&mut self) {
        self.render_pipeline_keys.clear();
    }
}

/// Whether `mesh`'s transparent pipeline writes the TAA reactive mask
/// (`@location(1)`): under TAA, for every world mesh. HUD meshes do not draw
/// into the world pass (they have no reactive attachment).
pub fn writes_reactive(anti_aliasing: &AntiAliasing, mesh: &Mesh) -> bool {
    anti_aliasing.taa.is_some() && !mesh.hud
}

/// Whether `mesh` is drawn after the TAA resolve (a HUD mesh under TAA),
/// with the unjittered camera.
pub fn hud_post(anti_aliasing: &AntiAliasing, mesh: &Mesh) -> bool {
    anti_aliasing.taa.is_some() && mesh.hud
}

/// The transparent pass's colour targets: premultiplied-alpha colour, plus
/// under TAA the reactive mask blended with MAX (03 §5.1: the strongest
/// distrust of any layer wins, independent of draw order).
/// `opaque`: an opaque mesh on the forward path, written without blending.
fn color_targets(
    formats: &RenderTextureFormats,
    reactive: bool,
    opaque: bool,
) -> Vec<ColorTargetState> {
    let mut targets = vec![if opaque {
        ColorTargetState::new(formats.color)
    } else {
        ColorTargetState::new(formats.color).with_blend(BlendState::new(
            BlendComponent::new()
                .with_src_factor(BlendFactor::One)
                .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
                .with_operation(BlendOperation::Add),
            BlendComponent::new()
                .with_src_factor(BlendFactor::One)
                .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
                .with_operation(BlendOperation::Add),
        ))
    }];
    if reactive {
        targets.push(reactive_target(formats));
    }
    targets
}

/// The MAX-blended reactive mask target (shared with the line pass).
pub(crate) fn reactive_target(formats: &RenderTextureFormats) -> ColorTargetState {
    let max = BlendComponent::new()
        .with_src_factor(BlendFactor::One)
        .with_dst_factor(BlendFactor::One)
        .with_operation(BlendOperation::Max);
    ColorTargetState::new(formats.reactive).with_blend(BlendState::new(max.clone(), max))
}

/// Build (do not create) a transparent-pipeline cache key. The
/// per-mesh depth-write flag is documented inline below — that flag
/// is part of the cache key so transmissive and non-transmissive
/// transparents get distinct pipelines.
///
/// Pure-sync; the batched caller hands the resulting keys to
/// `RenderPipelines::ensure_keys` to compile them in parallel.
fn build_transparent_pipeline_cache_key(
    depth_texture_format: TextureFormat,
    pipeline_layout_key: PipelineLayoutKey,
    shader_key: ShaderKey,
    vertex_buffer_layouts: Vec<VertexBufferLayout>,
    color_targets: &[ColorTargetState],
    msaa_sample_count: Option<u32>,
    cull_mode: CullMode,
    writes_depth: bool,
    depth_compare: CompareFunction,
) -> RenderPipelineCacheKey {
    let primitive_state = PrimitiveState::new()
        .with_topology(PrimitiveTopology::TriangleList)
        .with_front_face(FrontFace::Ccw)
        .with_cull_mode(cull_mode);

    // Depth-write is *per-material* (`writes_depth`, computed by
    // `Materials::transparent_writes_depth`):
    //
    //   - Transmissive (`KHR_materials_transmission`) surfaces want
    //     depth_write ON so a double-sided glass bowl draws only the
    //     near-facing fragment per pixel; without it the back face
    //     also draws and its refraction composites over the front
    //     face's, doubling the transmission and wiping the
    //     silhouette.
    //
    //   - Alpha-masked / cutout (`alphaMode = MASK`) surfaces want
    //     depth_write ON too: each fragment is either fully opaque or
    //     discarded, so masked surfaces must occlude each other via the
    //     depth buffer. With depth_write OFF, interpenetrating cutout
    //     geometry (double-sided foliage) relies only on the per-
    //     primitive back-to-front sort and the leaves "pop" through one
    //     another as the camera orbits.
    //
    //   - Pure alpha-blend surfaces (smoke, dome panes, sprites)
    //     want depth_write OFF so layered transparents can compose
    //     correctly under the back-to-front sort in
    //     `collect_renderables`. With depth_write on, the first-
    //     drawn (farthest) transparent fragment writes depth and
    //     any closer transparent at the same screen pixel still
    //     passes the LessEqual test fine — but two transparents at
    //     overlapping depths in the SAME emitter or an emitter +
    //     dome combo end up culled instead of composited.
    let depth_stencil = DepthStencilState::new(depth_texture_format)
        .with_depth_write_enabled(writes_depth)
        // Main-camera depth convention (003).
        .with_depth_compare(depth_compare);

    let mut pipeline_cache_key = RenderPipelineCacheKey::new(shader_key, pipeline_layout_key)
        .with_primitive(primitive_state)
        .with_depth_stencil(depth_stencil);

    for layout in vertex_buffer_layouts {
        pipeline_cache_key = pipeline_cache_key.with_push_vertex_buffer_layout(layout);
    }

    if let Some(sample_count) = msaa_sample_count {
        pipeline_cache_key =
            pipeline_cache_key.with_multisample(MultisampleState::new().with_count(sample_count));
    }

    for target in color_targets {
        pipeline_cache_key = pipeline_cache_key.with_push_fragment_targets(vec![target.clone()]);
    }

    pipeline_cache_key
}

/// One mesh's worth of transparent-pipeline build input, used by
/// [`MaterialTransparentPipelines::set_render_pipeline_keys_batched`].
pub struct TransparentMeshPipelineRequest<'a> {
    pub mesh: &'a Mesh,
    pub mesh_key: MeshKey,
    pub buffer_info_key: MeshBufferInfoKey,
    /// Whether this material writes depth in the transparent pass. ON for
    /// transmissive and alpha-masked (cutout) materials, OFF for pure
    /// alpha-blend. Derive via `Materials::transparent_writes_depth`. Part
    /// of the pipeline cache key so depth-writing and non-depth-writing
    /// transparents get distinct pipelines.
    pub writes_depth: bool,
    /// An opaque material on the forward path (`Materials::is_forward_opaque`):
    /// drawn without blending, with the opaque author contract.
    pub opaque: bool,
    /// Shading family of this mesh's material — the transparent fragment
    /// specializes its body at compile time on it (no uber runtime
    /// branch). Derive via `Materials::transparent_variant`.
    pub base: crate::dynamic_materials::ShadingBase,
    /// PBR feature mask this transparent PBR pipeline is specialized for
    /// (`PbrFeatures::from_material(..).bits()`); inert for non-PBR.
    pub pbr_features: u32,
    /// For a `Custom`-base (dynamic) mesh: the registered material's
    /// shader id, else `None`. Mirrors the opaque path so the cache key
    /// distinguishes per-registration pipelines.
    pub dynamic_shader_id: Option<MaterialShaderId>,
    /// For a `Custom`-base (dynamic) mesh: the auto-generated `MaterialData`
    /// struct decl + loader + author fragment. MUST be `Some` whenever
    /// `base == Custom` — the transparent fragment references `MaterialData`
    /// inside the `{% if base == Custom %}` wrapper, so a missing decl is a
    /// WGSL "unresolved type". Build via `DynamicMaterials::shader_info_for`.
    pub dynamic_shader:
        Option<crate::render_passes::material_opaque::shader::cache_key::DynamicShaderInfo>,
    /// For a mesh whose material declared a `custom_displace_vertex` hook: the
    /// auto-generated `MaterialData` struct decl + loader + author vertex body
    /// (byte-identical to the fragment hook's). `None` for every transparent
    /// mesh without a custom-vertex body → the shared fast vertex path. Build
    /// via `DynamicMaterials::vertex_shader_info_for`. Independent of
    /// `dynamic_shader` (the fragment hook).
    pub dynamic_vertex_shader:
        Option<crate::render_passes::geometry::shader::cache_key::DynamicVertexShaderInfo>,
}

fn vertex_buffer_layouts(instanced: bool, buffer_info: &MeshBufferInfo) -> Vec<VertexBufferLayout> {
    let mut out = vec![VertexBufferLayout {
        // this is the stride across all of the attributes
        // position (12) + normal (12) + tangent (16) = 40 bytes
        array_stride: MeshBufferVertexInfo::TRANSPARENCY_GEOMETRY_BYTE_SIZE as u64,
        step_mode: None,
        attributes: vec![
            // Position (vec3<f32>)
            VertexAttribute {
                format: VertexFormat::Float32x3,
                offset: 0,
                shader_location: 0,
            },
            // Normal (vec3<f32>)
            VertexAttribute {
                format: VertexFormat::Float32x3,
                offset: 12,
                shader_location: 1,
            },
            // Tangent (vec4<f32>)
            VertexAttribute {
                format: VertexFormat::Float32x4,
                offset: 24,
                shader_location: 2,
            },
        ],
    }];

    if instanced {
        let mut vertex_buffer_layout_instancing = VertexBufferLayout {
            // this is the stride across all of the attributes
            array_stride: MeshBufferVertexInfo::INSTANCING_BYTE_SIZE as u64,
            step_mode: Some(VertexStepMode::Instance),
            attributes: Vec::new(),
        };

        let start_location = out[0].attributes.len() as u32;

        for i in 0..4 {
            vertex_buffer_layout_instancing
                .attributes
                .push(VertexAttribute {
                    format: VertexFormat::Float32x4,
                    offset: i * 16,
                    shader_location: start_location + i as u32,
                });
        }

        out.push(vertex_buffer_layout_instancing);
    }

    let mut attributes = vec![];

    let mut offset = 0;

    let start_shader_location = out
        .last()
        .unwrap()
        .attributes
        .last()
        .unwrap()
        .shader_location
        + 1;

    // The location says which attribute it is: the shader has the colour sets
    // first, then the UV sets (`in_color_set_start`, `in_uv_set_start` in
    // `shader/template.rs`). The offset follows the list, which is the order
    // the bytes are packed in.
    let color_sets = ShaderMaterialVertexAttributes::from(buffer_info)
        .color_sets
        .unwrap_or_default();

    for attribute_info in &buffer_info.triangles.vertex_attributes {
        let MeshBufferVertexAttributeInfo::Custom(custom_attribute_info) = attribute_info else {
            continue;
        };

        attributes.push(VertexAttribute {
            format: custom_attribute_info.vertex_format(),
            offset,
            shader_location: start_shader_location
                + match custom_attribute_info {
                    MeshBufferCustomVertexAttributeInfo::Colors { index, .. } => *index,
                    MeshBufferCustomVertexAttributeInfo::TexCoords { index, .. } => {
                        color_sets + index
                    }
                },
        });

        offset += attribute_info.vertex_size() as u64;
    }

    out.push(VertexBufferLayout {
        array_stride: offset,
        step_mode: None,
        attributes,
    });

    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::dynamic_materials::ShadingBase;
    use crate::meshes::buffer_info::{
        MeshBufferAttributeIndexInfo, MeshBufferTriangleDataInfo, MeshBufferTriangleInfo,
    };
    use crate::render_passes::material_transparent::shader::template::ShaderTemplateMaterialTransparent;

    fn color(index: u32) -> MeshBufferVertexAttributeInfo {
        MeshBufferVertexAttributeInfo::Custom(MeshBufferCustomVertexAttributeInfo::Colors {
            index,
            data_size: 4,
            component_len: 4,
        })
    }

    fn uv(index: u32) -> MeshBufferVertexAttributeInfo {
        MeshBufferVertexAttributeInfo::Custom(MeshBufferCustomVertexAttributeInfo::TexCoords {
            index,
            data_size: 4,
            component_len: 2,
        })
    }

    fn buffer_info(vertex_attributes: &[MeshBufferVertexAttributeInfo]) -> MeshBufferInfo {
        MeshBufferInfo {
            visibility_geometry_vertex: None,
            transparency_geometry_vertex: None,
            triangles: MeshBufferTriangleInfo {
                count: 0,
                vertex_attribute_indices: MeshBufferAttributeIndexInfo { count: 0 },
                vertex_attributes: vertex_attributes.to_vec(),
                vertex_attributes_size: 0,
                triangle_data: MeshBufferTriangleDataInfo {
                    size_per_triangle: 12,
                    total_size: 0,
                },
            },
            geometry_morph: None,
            material_morph: None,
            skin: None,
        }
    }

    /// The vertex inputs of the generated shader, by name.
    fn shader_locations(info: &MeshBufferInfo, instanced: bool) -> BTreeMap<String, u32> {
        let mut key = crate::wgsl_validation::transparent_first_party_key(ShadingBase::Pbr, None);
        key.instancing_transforms = instanced;
        key.attributes = info.into();
        let source = ShaderTemplateMaterialTransparent::try_from(&key)
            .unwrap()
            .into_source()
            .unwrap();
        let module = naga::front::wgsl::parse_str(&source).unwrap();
        let entry = module
            .entry_points
            .iter()
            .find(|e| e.stage == naga::ShaderStage::Vertex)
            .unwrap();
        let naga::TypeInner::Struct { members, .. } =
            &module.types[entry.function.arguments[0].ty].inner
        else {
            panic!("the vertex input is not a struct");
        };
        members
            .iter()
            .filter_map(|member| match member.binding {
                Some(naga::Binding::Location { location, .. }) => {
                    Some((member.name.clone().unwrap(), location))
                }
                _ => None,
            })
            .collect()
    }

    /// Whatever order the attributes are packed in, the shader's `color_n` and
    /// `uv_n` get the format and the bytes of colour set and UV set `n`.
    #[test]
    fn custom_attributes_reach_the_shader_inputs_of_their_name() {
        let orders: [&[MeshBufferVertexAttributeInfo]; 6] = [
            &[uv(0), color(0)],
            &[color(0), uv(0)],
            &[uv(0), uv(1), color(0)],
            &[color(0), uv(0), uv(1)],
            &[uv(1), color(1), uv(0), color(0)],
            &[uv(0)],
        ];
        for attributes in orders {
            for instanced in [false, true] {
                let label = format!("{attributes:?} instanced={instanced}");
                let info = buffer_info(attributes);
                let locations = shader_locations(&info, instanced);
                let layouts = vertex_buffer_layouts(instanced, &info);

                let mut bound: Vec<u32> = layouts
                    .iter()
                    .flat_map(|layout| &layout.attributes)
                    .map(|attribute| attribute.shader_location)
                    .collect();
                bound.sort_unstable();
                let mut declared: Vec<u32> = locations.values().copied().collect();
                declared.sort_unstable();
                assert_eq!(bound, declared, "{label}");

                let custom = layouts.last().unwrap();
                let mut offset = 0;
                for attribute in attributes {
                    let (name, format) = match attribute {
                        MeshBufferVertexAttributeInfo::Custom(
                            MeshBufferCustomVertexAttributeInfo::Colors { index, .. },
                        ) => (format!("color_{index}"), VertexFormat::Float32x4),
                        MeshBufferVertexAttributeInfo::Custom(
                            MeshBufferCustomVertexAttributeInfo::TexCoords { index, .. },
                        ) => (format!("uv_{index}"), VertexFormat::Float32x2),
                        _ => unreachable!(),
                    };
                    let expected = VertexAttribute {
                        format,
                        offset,
                        shader_location: locations[&name],
                    };
                    assert!(
                        custom.attributes.contains(&expected),
                        "{label}: {name} should be {expected:?}, bound: {:?}",
                        custom.attributes
                    );
                    offset += attribute.vertex_size() as u64;
                }
                assert_eq!(custom.array_stride, offset, "{label}");
            }
        }
    }
}
