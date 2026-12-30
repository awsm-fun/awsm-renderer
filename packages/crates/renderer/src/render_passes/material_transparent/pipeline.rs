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
use crate::dynamic_materials::{DynamicMaterials, ShadingBase};
use crate::error::Result;
use crate::features::RendererFeatures;
use crate::materials::Materials;
use crate::meshes::buffer_info::{
    MeshBufferCustomVertexAttributeInfo, MeshBufferInfo, MeshBufferVertexAttributeInfo,
    MeshBufferVertexInfo,
};
use crate::meshes::mesh::Mesh;
use crate::meshes::{MeshKey, Meshes};
use crate::pipeline_layouts::{PipelineLayoutCacheKey, PipelineLayoutKey, PipelineLayouts};
use crate::pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelineKey};
use crate::pipelines::Pipelines;
use crate::render_passes::{
    geometry::shader::cache_key::DynamicVertexShaderInfo,
    material_opaque::shader::cache_key::DynamicShaderInfo,
    material_transparent::{
        bind_group::MaterialTransparentBindGroups,
        shader::cache_key::{PrepassRole, ShaderCacheKeyMaterialTransparent},
    },
    shared::material::cache_key::ShaderMaterialVertexAttributes,
    weighted_blend, RenderPassInitContext,
};
use crate::render_textures::RenderTextureFormats;
use crate::shaders::{ShaderKey, Shaders};

/// Render pipeline cache for transparent materials.
pub struct MaterialTransparentPipelines {
    pipeline_layout_key: PipelineLayoutKey,
    render_pipeline_keys: SecondaryMap<MeshKey, MeshPipeline>,
    /// Meshes that are drawn with their pipeline while a better one is made.
    outdated: SecondaryMap<MeshKey, ()>,
}

/// The pipeline a mesh is drawn with, and in which pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshPipeline {
    pub key: RenderPipelineKey,
    /// It draws into the targets of weighted blended transparency, and fits no
    /// other pass.
    pub weighted: bool,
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
            outdated: SecondaryMap::new(),
        })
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
    pub fn shader_cache_keys_for_requests(
        requests: &[TransparentMeshPipelineRequest<'_>],
        material_bind_groups: &MaterialTransparentBindGroups,
        anti_aliasing: &AntiAliasing,
        features: &RendererFeatures,
    ) -> Vec<ShaderCacheKeyMaterialTransparent> {
        requests
            .iter()
            .map(|req| req.shader_cache_key(material_bind_groups, anti_aliasing, features))
            .collect()
    }

    /// Builds the per-mesh render pipeline cache keys. Requires that
    /// `shaders` has already warmed every cache key returned by
    /// [`Self::shader_cache_keys_for_requests`]. Sync apart from the
    /// `Shaders::get_key` hash hits.
    #[allow(clippy::too_many_arguments)]
    pub async fn pipeline_cache_keys_for_requests(
        &self,
        gpu: &AwsmRendererWebGpu,
        requests: &[TransparentMeshPipelineRequest<'_>],
        shaders: &mut Shaders,
        material_bind_groups: &MaterialTransparentBindGroups,
        anti_aliasing: &AntiAliasing,
        render_texture_formats: &RenderTextureFormats,
        features: &RendererFeatures,
    ) -> Result<Vec<RenderPipelineCacheKey>> {
        let mut out = Vec::with_capacity(requests.len());
        for req in requests {
            let shader_cache_key =
                req.shader_cache_key(material_bind_groups, anti_aliasing, features);
            let reactive = shader_cache_key.reactive;
            let shader_key = shaders.get_key(gpu, shader_cache_key).await?;
            out.push(build_transparent_pipeline_cache_key(
                render_texture_formats.depth,
                self.pipeline_layout_key,
                shader_key,
                vertex_buffer_layouts(req.mesh.instanced, req.tangents, req.buffer_info),
                &color_targets(render_texture_formats, reactive, req.opaque, req.weighted),
                anti_aliasing.msaa_sample_count,
                cull_mode(req.mesh.double_sided),
                req.writes_depth,
                features.depth().compare(),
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
        pipelines: impl IntoIterator<Item = MeshPipeline>,
    ) {
        for (mesh_key, pipeline) in mesh_keys.into_iter().zip(pipelines) {
            self.render_pipeline_keys.insert(mesh_key, pipeline);
            self.outdated.remove(mesh_key);
        }
    }

    /// Whether the mesh has no pipeline, or one that is to be replaced.
    /// `weighted`: it should draw into the targets of weighted blended
    /// transparency.
    pub(crate) fn wants_pipeline(&self, mesh_key: MeshKey, weighted: bool) -> bool {
        self.render_pipeline_keys
            .get(mesh_key)
            .is_none_or(|pipeline| pipeline.weighted != weighted)
            || self.outdated.contains_key(mesh_key)
    }

    /// Asks for another pipeline for the mesh, and draws it with the one it has
    /// until then.
    pub(crate) fn mark_outdated(&mut self, mesh_key: MeshKey) {
        self.outdated.insert(mesh_key, ());
    }

    /// Forgets the pipelines that draw into the targets of weighted blended
    /// transparency. The frames look for new ones for these meshes.
    pub(crate) fn forget_weighted(&mut self) {
        self.render_pipeline_keys
            .retain(|_, pipeline| !pipeline.weighted);
    }

    /// Creates the pipelines of `requests` and files them under their meshes:
    /// one `Shaders::ensure_keys` + one `RenderPipelines::ensure_keys` for the
    /// entire list.
    ///
    /// On a cold PSO disk cache this turns "N meshes × per-mesh wall
    /// clock for shader + pipeline compile" into max(shader_compile) +
    /// max(pipeline_compile) bounded by Dawn's compile pool.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_render_pipeline_keys_batched(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        requests: Vec<TransparentMeshPipelineRequest<'_>>,
        shaders: &mut Shaders,
        pipelines: &mut Pipelines,
        material_bind_groups: &MaterialTransparentBindGroups,
        pipeline_layouts: &PipelineLayouts,
        anti_aliasing: &AntiAliasing,
        render_texture_formats: &RenderTextureFormats,
        features: &RendererFeatures,
    ) -> Result<()> {
        if requests.is_empty() {
            return Ok(());
        }

        // Batch 1: shader compiles in parallel.
        let shader_cache_keys = Self::shader_cache_keys_for_requests(
            &requests,
            material_bind_groups,
            anti_aliasing,
            features,
        );
        shaders
            .ensure_keys(
                gpu,
                shader_cache_keys
                    .into_iter()
                    .map(crate::shaders::ShaderCacheKey::from),
            )
            .await?;

        // Batch 2: render pipeline creates in parallel.
        let pipeline_cache_keys = self
            .pipeline_cache_keys_for_requests(
                gpu,
                &requests,
                shaders,
                material_bind_groups,
                anti_aliasing,
                render_texture_formats,
                features,
            )
            .await?;
        let pipeline_keys = pipelines
            .render
            .ensure_keys(gpu, shaders, pipeline_layouts, pipeline_cache_keys)
            .await?;
        self.install_per_mesh_keys(
            requests.iter().map(|req| req.mesh_key),
            requests
                .iter()
                .zip(pipeline_keys)
                .map(|(req, key)| MeshPipeline {
                    key,
                    weighted: req.weighted,
                }),
        );
        Ok(())
    }

    /// The layout every pipeline of this pass has. A new one after the texture
    /// pool grew.
    pub(crate) fn pipeline_layout_key(&self) -> PipelineLayoutKey {
        self.pipeline_layout_key
    }

    /// Returns the pipeline of a mesh, if present.
    pub fn get_mesh_pipeline(&self, mesh_key: MeshKey) -> Option<MeshPipeline> {
        self.render_pipeline_keys.get(mesh_key).copied()
    }

    /// Returns the cached render pipeline key for a mesh, if present.
    pub fn get_render_pipeline_key(&self, mesh_key: MeshKey) -> Option<RenderPipelineKey> {
        self.get_mesh_pipeline(mesh_key)
            .map(|pipeline| pipeline.key)
    }

    /// Copies a cached pipeline key from one mesh to another.
    pub fn clone_render_pipeline_key(&mut self, from: MeshKey, to: MeshKey) {
        if let Some(key) = self.render_pipeline_keys.get(from).cloned() {
            self.render_pipeline_keys.insert(to, key);
            if self.outdated.contains_key(from) {
                self.outdated.insert(to, ());
            }
        }
    }

    /// Removes the cached render pipeline key for a mesh, if present.
    pub fn remove_render_pipeline_key(&mut self, mesh_key: MeshKey) -> Option<RenderPipelineKey> {
        self.outdated.remove(mesh_key);
        self.render_pipeline_keys
            .remove(mesh_key)
            .map(|pipeline| pipeline.key)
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
        self.outdated.clear();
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

pub(super) fn cull_mode(double_sided: bool) -> CullMode {
    if double_sided {
        CullMode::None
    } else {
        CullMode::Back
    }
}

/// The transparent pass's colour targets: premultiplied-alpha colour, plus
/// under TAA the reactive mask blended with MAX (03 §5.1: the strongest
/// distrust of any layer wins, independent of draw order).
/// `opaque`: an opaque mesh on the forward path, written without blending.
/// `weighted`: a mesh of weighted blended transparency, which has two targets of
/// its own in place of the colour.
fn color_targets(
    formats: &RenderTextureFormats,
    reactive: bool,
    opaque: bool,
    weighted: bool,
) -> Vec<ColorTargetState> {
    let mut targets = if weighted {
        weighted_blend::render_pass::mesh_targets().to_vec()
    } else if opaque {
        vec![ColorTargetState::new(formats.color)]
    } else {
        vec![
            ColorTargetState::new(formats.color).with_blend(BlendState::new(
                BlendComponent::new()
                    .with_src_factor(BlendFactor::One)
                    .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
                    .with_operation(BlendOperation::Add),
                BlendComponent::new()
                    .with_src_factor(BlendFactor::One)
                    .with_dst_factor(BlendFactor::OneMinusSrcAlpha)
                    .with_operation(BlendOperation::Add),
            )),
        ]
    };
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
#[allow(clippy::too_many_arguments)]
pub(super) fn build_transparent_pipeline_cache_key(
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
    pub buffer_info: &'a MeshBufferInfo,
    /// Whether this material writes depth in the transparent pass. ON for
    /// transmissive and alpha-masked (cutout) materials, OFF for pure
    /// alpha-blend (`Materials::transparent_writes_depth`). Part of the
    /// pipeline cache key so depth-writing and non-depth-writing transparents
    /// get distinct pipelines.
    pub writes_depth: bool,
    /// An opaque material on the forward path (`Materials::is_forward_opaque`):
    /// drawn without blending, with the opaque author contract.
    pub opaque: bool,
    /// Drawn in the pass of weighted blended transparency
    /// (`Materials::is_weighted_blended`; never a HUD mesh).
    pub weighted: bool,
    /// Shading family of this mesh's material — the transparent fragment
    /// specializes its body at compile time on it (no uber runtime
    /// branch).
    pub base: ShadingBase,
    /// PBR feature mask this transparent PBR pipeline is specialized for
    /// (`PbrFeatures::from_material(..).bits()`); inert for non-PBR.
    pub pbr_features: u32,
    /// Whether the material reads the tangent (`Materials::reads_tangents`).
    pub tangents: bool,
    /// For a `Custom`-base (dynamic) mesh: the registered material's
    /// shader id, else `None`. Mirrors the opaque path so the cache key
    /// distinguishes per-registration pipelines.
    pub dynamic_shader_id: Option<MaterialShaderId>,
    /// For a `Custom`-base (dynamic) mesh: the auto-generated `MaterialData`
    /// struct decl + loader + author fragment. `Some` whenever
    /// `base == Custom` — the transparent fragment references `MaterialData`
    /// inside the `{% if base == Custom %}` wrapper, so a missing decl is a
    /// WGSL "unresolved type".
    pub dynamic_shader: Option<DynamicShaderInfo>,
    /// For a mesh whose material declared a `custom_displace_vertex` hook: the
    /// auto-generated `MaterialData` struct decl + loader + author vertex body
    /// (byte-identical to the fragment hook's). `None` for every transparent
    /// mesh without a custom-vertex body → the shared fast vertex path.
    /// Independent of `dynamic_shader` (the fragment hook).
    pub dynamic_vertex_shader: Option<DynamicVertexShaderInfo>,
}

impl<'a> TransparentMeshPipelineRequest<'a> {
    /// What `mesh_key` needs. `None` when it gets no pipeline of this pass:
    ///
    /// - its material is drawn elsewhere (an opaque one on the visibility
    ///   path: its author WGSL can't compile against this pass's contract)
    /// - it has no geometry yet (added during an open load: the commit makes
    ///   its geometry and then asks again)
    /// - its custom material is no longer registered (it can outlive that while
    ///   it awaits teardown). Without the registration there is no
    ///   `MaterialData` to emit, and the shader error would fail the whole
    ///   batch, i.e. every other mesh's pipeline too.
    pub fn new(
        meshes: &'a Meshes,
        materials: &Materials,
        dynamic_materials: &DynamicMaterials,
        mesh_key: MeshKey,
        mesh: &'a Mesh,
    ) -> Result<Option<Self>> {
        let material_key = mesh.material_key;
        if !materials.wants_forward_pipeline(material_key) || meshes.resource_key(mesh_key).is_err()
        {
            return Ok(None);
        }
        let (base, pbr_features) = materials.transparent_variant(material_key);
        let dynamic_shader_id =
            (base == ShadingBase::Custom).then(|| materials.shader_id(material_key));
        let dynamic_shader = dynamic_shader_id.and_then(|id| dynamic_materials.shader_info_for(id));
        if dynamic_shader_id.is_some() && dynamic_shader.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            mesh,
            mesh_key,
            buffer_info: meshes.buffer_info(mesh_key)?,
            writes_depth: materials.transparent_writes_depth(material_key),
            opaque: materials.is_forward_opaque(material_key),
            weighted: materials.is_weighted_blended(material_key) && !mesh.hud,
            base,
            pbr_features,
            tangents: materials.reads_tangents(material_key),
            dynamic_shader_id,
            dynamic_shader,
            dynamic_vertex_shader: dynamic_shader_id
                .and_then(|id| dynamic_materials.vertex_shader_info_for(id)),
        }))
    }

    /// The same for every mesh that needs one.
    pub fn for_all_meshes(
        meshes: &'a Meshes,
        materials: &Materials,
        dynamic_materials: &DynamicMaterials,
    ) -> Result<Vec<Self>> {
        meshes
            .iter()
            .filter_map(|(mesh_key, mesh)| {
                Self::new(meshes, materials, dynamic_materials, mesh_key, mesh).transpose()
            })
            .collect()
    }

    fn shader_cache_key(
        &self,
        material_bind_groups: &MaterialTransparentBindGroups,
        anti_aliasing: &AntiAliasing,
        features: &RendererFeatures,
    ) -> ShaderCacheKeyMaterialTransparent {
        ShaderCacheKeyMaterialTransparent {
            attributes: self.buffer_info.into(),
            texture_pool_arrays_len: material_bind_groups.texture_pool_arrays_len,
            texture_pool_samplers_len: material_bind_groups.texture_pool_samplers_len,
            msaa_sample_count: anti_aliasing.msaa_sample_count,
            reactive: writes_reactive(anti_aliasing, self.mesh),
            hud_post: hud_post(anti_aliasing, self.mesh),
            weighted: self.weighted,
            mipmaps: anti_aliasing.mipmap,
            reverse_z: features.reverse_z,
            base: self.base,
            forward_opaque: self.opaque,
            pbr_features: self.pbr_features,
            tangents: self.tangents,
            prepass: if self.opaque && features.forward_depth_prepass {
                PrepassRole::After
            } else {
                PrepassRole::None
            },
            dispatch_hash: 0,
            dynamic_shader_id: self.dynamic_shader_id,
            dynamic_shader: self.dynamic_shader.clone(),
            dynamic_vertex_shader: self.dynamic_vertex_shader.clone(),
            instancing_transforms: self.mesh.instanced,
            // GPU light-culling consumer-side cache key field
            // (froxel slice count baked into the z-slice math).
            froxel_slice_count: crate::render_passes::light_culling::DEFAULT_SLICE_COUNT,
        }
    }
}

/// The first shader location after the geometry's own (position, normal,
/// tangent), which keep theirs also without the tangent.
const FIRST_INSTANCING_LOCATION: u32 = 3;

/// The layouts every draw has: the geometry (slot 0) and the instance
/// transforms (slot 1, instanced only).
pub(super) fn geometry_buffer_layouts(instanced: bool, tangents: bool) -> Vec<VertexBufferLayout> {
    let mut attributes = vec![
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
    ];
    if tangents {
        // Tangent (vec4<f32>)
        attributes.push(VertexAttribute {
            format: VertexFormat::Float32x4,
            offset: 24,
            shader_location: 2,
        });
    }
    let mut out = vec![VertexBufferLayout {
        // this is the stride across all of the attributes
        // position (12) + normal (12) + tangent (16) = 40 bytes
        array_stride: MeshBufferVertexInfo::TRANSPARENCY_GEOMETRY_BYTE_SIZE as u64,
        step_mode: None,
        attributes,
    }];

    if instanced {
        out.push(VertexBufferLayout {
            // this is the stride across all of the attributes
            array_stride: MeshBufferVertexInfo::INSTANCING_BYTE_SIZE as u64,
            step_mode: Some(VertexStepMode::Instance),
            attributes: (0..4)
                .map(|i| VertexAttribute {
                    format: VertexFormat::Float32x4,
                    offset: i as u64 * 16,
                    shader_location: FIRST_INSTANCING_LOCATION + i,
                })
                .collect(),
        });
    }
    out
}

fn vertex_buffer_layouts(
    instanced: bool,
    tangents: bool,
    buffer_info: &MeshBufferInfo,
) -> Vec<VertexBufferLayout> {
    let mut out = geometry_buffer_layouts(instanced, tangents);

    let mut attributes = vec![];

    let mut offset = 0;

    let start_shader_location = FIRST_INSTANCING_LOCATION + if instanced { 4 } else { 0 };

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
    fn shader_locations(
        info: &MeshBufferInfo,
        instanced: bool,
        tangents: bool,
    ) -> BTreeMap<String, u32> {
        let mut key = crate::wgsl_validation::transparent_first_party_key(ShadingBase::Pbr, None);
        key.instancing_transforms = instanced;
        key.tangents = tangents;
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
            for (instanced, tangents) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let label = format!("{attributes:?} instanced={instanced} tangents={tangents}");
                let info = buffer_info(attributes);
                let locations = shader_locations(&info, instanced, tangents);
                let layouts = vertex_buffer_layouts(instanced, tangents, &info);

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
