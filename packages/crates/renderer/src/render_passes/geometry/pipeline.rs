//! Geometry pass pipeline setup.

use std::collections::HashMap;
use std::sync::LazyLock;

use awsm_renderer_core::compare::CompareFunction;
use awsm_renderer_core::pipeline::depth_stencil::DepthStencilState;
use awsm_renderer_core::pipeline::fragment::ColorTargetState;
use awsm_renderer_core::pipeline::multisample::MultisampleState;
use awsm_renderer_core::pipeline::primitive::{
    CullMode, FrontFace, PrimitiveState, PrimitiveTopology,
};
use awsm_renderer_core::pipeline::vertex::{
    VertexAttribute, VertexBufferLayout, VertexFormat, VertexStepMode,
};

use crate::anti_alias::AntiAliasing;
use crate::error::{AwsmError, Result};
use crate::meshes::buffer_info::MeshBufferVertexInfo;
use crate::pipeline_layouts::{PipelineLayoutCacheKey, PipelineLayoutKey};
use crate::pipelines::render_pipeline::{RenderPipelineCacheKey, RenderPipelineKey};
use crate::render_passes::geometry::shader::cache_key::ShaderCacheKeyGeometry;
use crate::render_passes::{geometry::bind_group::GeometryBindGroups, RenderPassInitContext};

pub static VERTEX_BUFFER_LAYOUT: LazyLock<VertexBufferLayout> = LazyLock::new(|| {
    VertexBufferLayout {
        // this is the stride across all of the attributes
        // position (12) + triangle_index (4) + barycentric (8) + normal (12) + tangent (16) + original_vertex_index (4) = 56 bytes
        array_stride: MeshBufferVertexInfo::VISIBILITY_GEOMETRY_BYTE_SIZE as u64,
        step_mode: None,
        attributes: vec![
            VertexAttribute {
                format: VertexFormat::Float32x3,
                offset: 0,
                shader_location: 0,
            },
            VertexAttribute {
                format: VertexFormat::Uint32,
                offset: 12,
                shader_location: 1,
            },
            VertexAttribute {
                format: VertexFormat::Float32x2,
                offset: 16,
                shader_location: 2,
            },
            VertexAttribute {
                format: VertexFormat::Float32x3,
                offset: 24,
                shader_location: 3,
            },
            VertexAttribute {
                format: VertexFormat::Float32x4,
                offset: 36,
                shader_location: 4,
            },
            VertexAttribute {
                format: VertexFormat::Uint32,
                offset: 52,
                shader_location: 5,
            },
        ],
    }
});

pub static VERTEX_BUFFER_LAYOUT_INSTANCING: LazyLock<VertexBufferLayout> = LazyLock::new(|| {
    let mut vertex_buffer_layout_instancing = VertexBufferLayout {
        array_stride: MeshBufferVertexInfo::INSTANCING_BYTE_SIZE as u64,
        step_mode: Some(VertexStepMode::Instance),
        attributes: Vec::new(),
    };

    let start_location = VERTEX_BUFFER_LAYOUT.attributes.len() as u32;

    for i in 0..4 {
        vertex_buffer_layout_instancing
            .attributes
            .push(VertexAttribute {
                format: VertexFormat::Float32x4,
                offset: i * 16,
                shader_location: start_location + i as u32,
            });
    }

    vertex_buffer_layout_instancing
});

/// TAA's previous-instance-transform buffer: the instancer's prev mirror,
/// bound at vertex slot 2 with the same offset as the current one, read as
/// `@location(11..14)` (`prev_instance_transform_row_*`).
pub static VERTEX_BUFFER_LAYOUT_PREV_INSTANCING: LazyLock<VertexBufferLayout> =
    LazyLock::new(|| {
        let mut layout = VertexBufferLayout {
            array_stride: MeshBufferVertexInfo::INSTANCING_BYTE_SIZE as u64,
            step_mode: Some(VertexStepMode::Instance),
            attributes: Vec::new(),
        };
        for i in 0..4u32 {
            layout.attributes.push(VertexAttribute {
                format: VertexFormat::Float32x4,
                offset: (i * 16) as u64,
                shader_location: PREV_INSTANCE_FIRST_LOCATION + i,
            });
        }
        layout
    });

/// Vertex-buffer slot of the previous instance transforms in every TAA
/// geometry pipeline that is instanced (slot 0 = geometry, 1 = instances).
pub const PREV_INSTANCE_VERTEX_SLOT: u32 = 2;

/// First vertex location of the previous instance transform rows (after the
/// custom-vertex `uv0` at 10).
pub const PREV_INSTANCE_FIRST_LOCATION: u32 = 11;

/// Format of the TAA motion-vector target (03 §2.2): `uv_now - uv_prev`.
pub const VELOCITY_FORMAT: awsm_renderer_core::texture::TextureFormat =
    awsm_renderer_core::texture::TextureFormat::Rg16float;

/// Which set of geometry targets a pipeline writes, from the AA mode. Every
/// geometry-family pipeline pool keys on this.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum GeometryTargets {
    /// Four single-sampled targets (no AA, SMAA).
    Single,
    /// Four 4x multisampled targets.
    Msaa4,
    /// TAA: four single-sampled targets plus the `rg16float` motion vector,
    /// and the previous-frame vertex evaluation.
    Velocity,
    /// TAA with the prep-pass fallback (03 §2.4): the four single-sampled
    /// targets (the prep pass writes the vectors), plus the texture LOD bias.
    TaaPrep,
}

impl GeometryTargets {
    /// The targets the given AA mode renders the geometry pass into. TAA with
    /// the prep-pass fallback (03 §2.4) keeps the plain 4-target layout: the
    /// prep pass writes the vectors.
    ///
    /// `formats` carries the renderer's motion-vector path
    /// ([`RenderTextureFormats::taa_prep_velocity`]).
    pub fn from_aa(
        anti_aliasing: &AntiAliasing,
        formats: &crate::render_textures::RenderTextureFormats,
    ) -> Self {
        if formats.taa_prep_velocity(anti_aliasing) {
            Self::TaaPrep
        } else if anti_aliasing.taa.is_some() {
            Self::Velocity
        } else if anti_aliasing.msaa_sample_count == Some(4) {
            Self::Msaa4
        } else {
            Self::Single
        }
    }

    /// Multisample count of the targets (`None` = single-sampled).
    pub fn msaa_samples(self) -> Option<u32> {
        match self {
            Self::Msaa4 => Some(4),
            Self::Single | Self::Velocity | Self::TaaPrep => None,
        }
    }

    /// Whether the pipelines write the motion-vector target.
    pub fn velocity(self) -> bool {
        matches!(self, Self::Velocity)
    }

    /// Whether the pipelines apply TAA's texture LOD bias (TAA on, either
    /// velocity path).
    pub fn mip_bias(self) -> bool {
        matches!(self, Self::Velocity | Self::TaaPrep)
    }

    /// The colour targets of the geometry pass, in attachment order.
    pub fn color_targets(
        self,
        formats: &crate::render_textures::RenderTextureFormats,
    ) -> Vec<ColorTargetState> {
        let mut targets = vec![
            ColorTargetState::new(formats.visiblity_data),
            ColorTargetState::new(formats.barycentric),
            ColorTargetState::new(formats.normal_tangent),
            ColorTargetState::new(formats.barycentric_derivatives),
        ];
        if self.velocity() {
            targets.push(ColorTargetState::new(VELOCITY_FORMAT));
        }
        targets
    }
}

/// Pipeline layout and render pipelines for the geometry pass.
pub struct GeometryPipelines {
    pub pipeline_layout_key_storage: PipelineLayoutKey,
    pub pipeline_layout_key_uniform: PipelineLayoutKey,
    render_pipeline_keys: GeometryRenderPipelineKeys,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum GeometryPipelineShape {
    NoInstancingStorageMeta,
    NoInstancingUniformMeta,
    Instancing,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum GeometryCullKey {
    None,
    Back,
    Front,
}

impl GeometryCullKey {
    pub fn from_cull_mode(mode: CullMode) -> Result<Self> {
        match mode {
            CullMode::None => Ok(Self::None),
            CullMode::Back => Ok(Self::Back),
            CullMode::Front => Ok(Self::Front),
            other => Err(AwsmError::UnsupportedCullMode(other)),
        }
    }
}

/// Per-leaf identity used by [`GeometryPipelines::from_resolved`] to
/// fold a flat result vec into the nested struct.
#[derive(Clone, Copy, Debug)]
pub struct GeometryLeafSlot {
    pub targets: GeometryTargets,
    pub shape: GeometryPipelineShape,
    pub cull: GeometryCullKey,
}

/// Output of [`GeometryPipelines::build_descriptors`]: pipeline
/// layout keys, the 18 render-pipeline cache keys (in input order),
/// and matching slot identifiers. Consumed by `RenderPasses::new`
/// (which pools the cache keys with every other pass's into one
/// `RenderPipelines::ensure_keys` call) and then handed back to
/// [`GeometryPipelines::from_resolved`].
pub struct GeometryPrewarmDescriptors {
    pub pipeline_layout_key_storage: PipelineLayoutKey,
    pub pipeline_layout_key_uniform: PipelineLayoutKey,
    pub pipeline_cache_keys: Vec<RenderPipelineCacheKey>,
    pub slots: Vec<GeometryLeafSlot>,
}

impl GeometryPipelines {
    /// Creates geometry pipeline layouts and cached keys for the
    /// **active MSAA branch only**. Per the lazy-pool architecture
    /// in `https://github.com/dakom/awsm-renderer/pull/99` § Lessons D, the
    /// inactive branch is populated on first `set_anti_aliasing`
    /// flip via [`crate::AwsmRenderer::set_anti_aliasing`]'s recompile
    /// path.
    pub async fn new(
        ctx: &mut RenderPassInitContext<'_>,
        bind_groups: &GeometryBindGroups,
        targets: GeometryTargets,
    ) -> Result<Self> {
        ctx.shaders
            .ensure_keys(ctx.gpu, Self::shader_cache_keys(targets))
            .await?;
        let descs = Self::build_descriptors(ctx, bind_groups, targets).await?;
        let pipeline_keys = ctx
            .pipelines
            .render
            .ensure_keys(
                ctx.gpu,
                ctx.shaders,
                ctx.pipeline_layouts,
                descs.pipeline_cache_keys.clone(),
            )
            .await?;
        let mut empty = Self {
            pipeline_layout_key_storage: descs.pipeline_layout_key_storage,
            pipeline_layout_key_uniform: descs.pipeline_layout_key_uniform,
            render_pipeline_keys: GeometryRenderPipelineKeys {
                no_anti_alias: None,
                msaa_4_anti_alias: None,
                velocity: None,
                taa_prep: None,
            },
        };
        empty.merge_resolved(&descs, pipeline_keys)?;
        Ok(empty)
    }

    /// Shader cache keys for **one MSAA branch** — 3 variants:
    /// `(instancing × meta_storage)`, collapsed across cull mode
    /// (cull has no shader effect).
    pub fn shader_cache_keys(targets: GeometryTargets) -> Vec<crate::shaders::ShaderCacheKey> {
        let msaa_samples = targets.msaa_samples();
        let mut keys = Vec::with_capacity(3);
        for (instancing, meta_storage_array) in [(false, true), (false, false), (true, false)] {
            keys.push(
                ShaderCacheKeyGeometry {
                    instancing_transforms: instancing,
                    meta_storage_array,
                    msaa_samples,
                    velocity: targets.velocity(),
                    mip_bias: targets.mip_bias(),
                    // The shared fast geometry pipelines — never custom-vertex.
                    dynamic_vertex_shader: None,
                }
                .into(),
            );
        }
        keys
    }

    /// Returns `true` iff the lookup tree already has a populated
    /// Level1 for the requested anti-aliasing state. Used by
    /// `set_anti_aliasing` to skip the recompile when toggling back
    /// to a previously-active branch.
    pub fn has_branch_for(
        &self,
        anti_aliasing: &AntiAliasing,
        formats: &crate::render_textures::RenderTextureFormats,
    ) -> bool {
        if anti_aliasing.has_msaa_checked().is_err() {
            return false;
        }
        self.render_pipeline_keys
            .branch(GeometryTargets::from_aa(anti_aliasing, formats))
            .is_some()
    }

    /// Forgets one MSAA branch and returns its nine pipeline keys (empty if
    /// the branch was never built). For a branch the renderer is leaving
    /// before anything was drawn with it: the caller releases whichever of
    /// the keys were only reserved. A later flip back rebuilds the branch
    /// (a cache hit for anything that did compile).
    pub(crate) fn take_branch(&mut self, targets: GeometryTargets) -> Vec<RenderPipelineKey> {
        let branch = self.render_pipeline_keys.branch_mut(targets).take();
        let Some(branch) = branch else {
            return Vec::new();
        };
        [
            branch.no_instancing_storage_meta,
            branch.no_instancing_uniform_meta,
            branch.instancing,
        ]
        .into_iter()
        .flat_map(|shape| {
            [
                shape.no_cull.render_pipeline_key,
                shape.back_cull.render_pipeline_key,
                shape.front_cull.render_pipeline_key,
            ]
        })
        .collect()
    }

    /// Resolves the bind-group-derived pipeline layouts + builds the
    /// **9 leaf render-pipeline cache keys for the requested MSAA
    /// branch** (instancing × meta_storage × cull_mode = 9 leaves).
    /// Requires that [`Self::shader_cache_keys`] has already been
    /// `Shaders::ensure_keys`'d.
    pub async fn build_descriptors(
        ctx: &mut RenderPassInitContext<'_>,
        bind_groups: &GeometryBindGroups,
        targets: GeometryTargets,
    ) -> Result<GeometryPrewarmDescriptors> {
        let msaa_samples = targets.msaa_samples();
        // The TAA variant binds the previous-state buffers next to the
        // current ones (groups 1 and 3 gain entries); every other variant
        // uses the pre-TAA layouts.
        let (transforms_layout, animation_layout) = bind_groups.layout_keys(ctx, targets)?;
        let pipeline_layout_key_storage = ctx.pipeline_layouts.get_key(
            ctx.gpu,
            ctx.bind_group_layouts,
            PipelineLayoutCacheKey::new(vec![
                bind_groups.camera.bind_group_layout_key,
                transforms_layout,
                bind_groups.meta.storage_layout_key,
                animation_layout,
            ]),
        )?;
        let pipeline_layout_key_uniform = ctx.pipeline_layouts.get_key(
            ctx.gpu,
            ctx.bind_group_layouts,
            PipelineLayoutCacheKey::new(vec![
                bind_groups.camera.bind_group_layout_key,
                transforms_layout,
                bind_groups.meta.uniform_layout_key,
                animation_layout,
            ]),
        )?;

        // The forward path has no geometry pass, only the layouts (which the
        // shadow passes share).
        if ctx.features.opaque_path.is_forward() {
            return Ok(GeometryPrewarmDescriptors {
                pipeline_layout_key_storage,
                pipeline_layout_key_uniform,
                pipeline_cache_keys: Vec::new(),
                slots: Vec::new(),
            });
        }

        let color_targets = targets.color_targets(ctx.render_texture_formats);
        let depth_format = ctx.render_texture_formats.depth;

        const CULL_MODES: &[CullMode] = &[CullMode::None, CullMode::Back, CullMode::Front];

        let mut pipeline_cache_keys = Vec::with_capacity(9);
        let mut slots = Vec::with_capacity(9);

        for &shape in &[
            GeometryPipelineShape::NoInstancingStorageMeta,
            GeometryPipelineShape::NoInstancingUniformMeta,
            GeometryPipelineShape::Instancing,
        ] {
            let (instancing, meta_storage_array, layout_key) = match shape {
                GeometryPipelineShape::NoInstancingStorageMeta => {
                    (false, true, pipeline_layout_key_storage)
                }
                GeometryPipelineShape::NoInstancingUniformMeta => {
                    (false, false, pipeline_layout_key_uniform)
                }
                GeometryPipelineShape::Instancing => (true, false, pipeline_layout_key_uniform),
            };
            let shader_cache = ShaderCacheKeyGeometry {
                instancing_transforms: instancing,
                meta_storage_array,
                msaa_samples,
                velocity: targets.velocity(),
                mip_bias: targets.mip_bias(),
                // The shared fast geometry pipelines — never custom-vertex.
                dynamic_vertex_shader: None,
            };
            let shader_key = ctx.shaders.get_key(ctx.gpu, shader_cache).await?;
            for &cull_mode in CULL_MODES {
                pipeline_cache_keys.push(build_geometry_cache_key(
                    shader_key,
                    layout_key,
                    depth_format,
                    ctx.features.depth().compare(),
                    &color_targets,
                    msaa_samples,
                    instancing,
                    targets.velocity(),
                    cull_mode,
                ));
                slots.push(GeometryLeafSlot {
                    targets,
                    shape,
                    cull: GeometryCullKey::from_cull_mode(cull_mode)?,
                });
            }
        }

        Ok(GeometryPrewarmDescriptors {
            pipeline_layout_key_storage,
            pipeline_layout_key_uniform,
            pipeline_cache_keys,
            slots,
        })
    }

    /// Folds the resolved pipeline keys for **one MSAA branch** into
    /// the existing struct's slot tree. Used both at cold-boot
    /// (active-branch population) and during `set_anti_aliasing`
    /// recompile (the inactive-branch fill).
    pub fn merge_resolved(
        &mut self,
        descs: &GeometryPrewarmDescriptors,
        pipeline_keys: Vec<RenderPipelineKey>,
    ) -> Result<()> {
        if descs.slots.len() != pipeline_keys.len() {
            panic!(
                "geometry merge_resolved: slot count mismatch (slots={}, keys={})",
                descs.slots.len(),
                pipeline_keys.len()
            );
        }

        // Group keys by target branch. Within a single submitted batch,
        // every slot will share the same targets (we only build
        // descriptors for one branch at a time), but we tolerate
        // mixed input for forward-compat.
        let mut by_targets: HashMap<GeometryTargets, Vec<(GeometryLeafSlot, RenderPipelineKey)>> =
            HashMap::new();
        for (slot, key) in descs.slots.iter().zip(pipeline_keys) {
            by_targets
                .entry(slot.targets)
                .or_default()
                .push((*slot, key));
        }

        for (targets, entries) in by_targets {
            *self.render_pipeline_keys.branch_mut(targets) = Some(build_level1(&entries));
        }

        // Refresh layout keys if they weren't set yet (cold-boot calls
        // `new()` which constructs the struct with these; recompile
        // paths re-use the already-set values).
        if descs.pipeline_layout_key_storage != self.pipeline_layout_key_storage
            || descs.pipeline_layout_key_uniform != self.pipeline_layout_key_uniform
        {
            // Layouts are stable across MSAA branches (MSAA only
            // affects the multisample state on the pipeline, not the
            // bind-group layouts). Mismatch here would indicate a
            // logic bug. Leave the existing values in place.
        }

        Ok(())
    }

    /// Folds resolved pipeline keys for **both** MSAA branches back
    /// into the nested level-1/2/3 struct shape that
    /// [`Self::get_render_pipeline_key`] walks. Retained for callers
    /// that still want to build both branches eagerly in one pass —
    /// new call sites should prefer [`Self::new`] +
    /// [`Self::merge_resolved`] which compile just the active branch
    /// at cold-boot.
    ///
    /// Panics if the input `pipeline_keys` doesn't supply every
    /// `(msaa_4, shape, cull)` slot the lookup tree expects.
    pub fn from_resolved(
        descs: &GeometryPrewarmDescriptors,
        pipeline_keys: Vec<RenderPipelineKey>,
    ) -> Result<Self> {
        let mut by_targets: HashMap<GeometryTargets, Vec<(GeometryLeafSlot, RenderPipelineKey)>> =
            HashMap::new();
        for (slot, key) in descs.slots.iter().zip(pipeline_keys) {
            by_targets
                .entry(slot.targets)
                .or_default()
                .push((*slot, key));
        }
        let no_anti_alias = by_targets
            .remove(&GeometryTargets::Single)
            .map(|e| build_level1(&e));
        let msaa_4_anti_alias = by_targets
            .remove(&GeometryTargets::Msaa4)
            .map(|e| build_level1(&e));
        let velocity = by_targets
            .remove(&GeometryTargets::Velocity)
            .map(|e| build_level1(&e));
        let taa_prep = by_targets
            .remove(&GeometryTargets::TaaPrep)
            .map(|e| build_level1(&e));

        Ok(Self {
            pipeline_layout_key_storage: descs.pipeline_layout_key_storage,
            pipeline_layout_key_uniform: descs.pipeline_layout_key_uniform,
            render_pipeline_keys: GeometryRenderPipelineKeys {
                no_anti_alias,
                msaa_4_anti_alias,
                velocity,
                taa_prep,
            },
        })
    }

    /// Returns the render pipeline key for the requested options.
    ///
    /// Returns `Err(AwsmError::PipelineVariantNotCompiled(...))` when
    /// the requested MSAA branch isn't yet populated — the
    /// render-frame preamble's warn-and-skip path translates this
    /// into a `tracing::warn!` + dispatch skip. Per the lazy-pool
    /// architecture in `https://github.com/dakom/awsm-renderer/pull/99`.
    pub fn get_render_pipeline_key(
        &self,
        opts: GeometryRenderPipelineKeyOpts<'_>,
    ) -> Result<RenderPipelineKey> {
        opts.anti_aliasing.has_msaa_checked()?;
        let targets = GeometryTargets::from_aa(opts.anti_aliasing, opts.formats);
        let level = self.render_pipeline_keys.branch(targets).as_ref().ok_or(
            AwsmError::PipelineVariantNotCompiled(match targets {
                GeometryTargets::Single => "geometry: no_anti_alias branch not yet compiled",
                GeometryTargets::Msaa4 => "geometry: msaa_4 branch not yet compiled",
                GeometryTargets::Velocity => "geometry: TAA velocity branch not yet compiled",
                GeometryTargets::TaaPrep => "geometry: TAA (prep velocity) branch not yet compiled",
            }),
        )?;
        let level = if opts.instancing {
            &level.instancing
        } else if opts.meta_storage_array {
            &level.no_instancing_storage_meta
        } else {
            &level.no_instancing_uniform_meta
        };
        let level = match opts.cull_mode {
            CullMode::None => &level.no_cull,
            CullMode::Back => &level.back_cull,
            CullMode::Front => &level.front_cull,
            _ => {
                return Err(AwsmError::UnsupportedCullMode(opts.cull_mode));
            }
        };
        Ok(level.render_pipeline_key)
    }
}

/// Helper for `merge_resolved` / `from_resolved`: turns 9 leaf slots
/// (shape × cull = 9 entries) into the nested Level1 struct.
fn build_level1(
    entries: &[(GeometryLeafSlot, RenderPipelineKey)],
) -> GeometryRenderPipelineKeysLevel1 {
    let mut by_shape: HashMap<(GeometryPipelineShape, GeometryCullKey), RenderPipelineKey> =
        HashMap::with_capacity(entries.len());
    for (slot, key) in entries {
        by_shape.insert((slot.shape, slot.cull), *key);
    }
    let take = |shape: GeometryPipelineShape, cull: GeometryCullKey| -> RenderPipelineKey {
        *by_shape.get(&(shape, cull)).unwrap_or_else(|| {
            panic!("geometry pipeline slot missing: shape={shape:?} cull={cull:?}");
        })
    };
    let level2 = |shape: GeometryPipelineShape| -> GeometryRenderPipelineKeysLevel2 {
        GeometryRenderPipelineKeysLevel2 {
            no_cull: GeometryRenderPipelineKeysLevel3 {
                render_pipeline_key: take(shape, GeometryCullKey::None),
            },
            back_cull: GeometryRenderPipelineKeysLevel3 {
                render_pipeline_key: take(shape, GeometryCullKey::Back),
            },
            front_cull: GeometryRenderPipelineKeysLevel3 {
                render_pipeline_key: take(shape, GeometryCullKey::Front),
            },
        }
    };
    GeometryRenderPipelineKeysLevel1 {
        no_instancing_storage_meta: level2(GeometryPipelineShape::NoInstancingStorageMeta),
        no_instancing_uniform_meta: level2(GeometryPipelineShape::NoInstancingUniformMeta),
        instancing: level2(GeometryPipelineShape::Instancing),
    }
}

pub struct GeometryRenderPipelineKeyOpts<'a> {
    pub anti_aliasing: &'a AntiAliasing,
    /// The renderer's motion-vector path (see [`GeometryTargets::from_aa`]).
    pub formats: &'a crate::render_textures::RenderTextureFormats,
    pub instancing: bool,
    pub cull_mode: CullMode,
    pub meta_storage_array: bool,
}

pub struct GeometryRenderPipelineKeys {
    /// `None` when this MSAA branch hasn't been compiled yet. Per the
    /// lazy-pool architecture, only the active branch is populated at
    /// cold-boot; the inactive branch fills on first
    /// `set_anti_aliasing` flip.
    pub no_anti_alias: Option<GeometryRenderPipelineKeysLevel1>,
    pub msaa_4_anti_alias: Option<GeometryRenderPipelineKeysLevel1>,
    /// TAA branch (single-sampled + motion-vector target). `None` until TAA
    /// is first switched on.
    pub velocity: Option<GeometryRenderPipelineKeysLevel1>,
    /// TAA with the prep-pass fallback (single-sampled, texture LOD bias, no
    /// motion-vector target). `None` until used.
    pub taa_prep: Option<GeometryRenderPipelineKeysLevel1>,
}

impl GeometryRenderPipelineKeys {
    fn branch(&self, targets: GeometryTargets) -> &Option<GeometryRenderPipelineKeysLevel1> {
        match targets {
            GeometryTargets::Single => &self.no_anti_alias,
            GeometryTargets::Msaa4 => &self.msaa_4_anti_alias,
            GeometryTargets::Velocity => &self.velocity,
            GeometryTargets::TaaPrep => &self.taa_prep,
        }
    }

    fn branch_mut(
        &mut self,
        targets: GeometryTargets,
    ) -> &mut Option<GeometryRenderPipelineKeysLevel1> {
        match targets {
            GeometryTargets::Single => &mut self.no_anti_alias,
            GeometryTargets::Msaa4 => &mut self.msaa_4_anti_alias,
            GeometryTargets::Velocity => &mut self.velocity,
            GeometryTargets::TaaPrep => &mut self.taa_prep,
        }
    }
}

pub struct GeometryRenderPipelineKeysLevel1 {
    pub no_instancing_storage_meta: GeometryRenderPipelineKeysLevel2,
    pub no_instancing_uniform_meta: GeometryRenderPipelineKeysLevel2,
    pub instancing: GeometryRenderPipelineKeysLevel2,
}

pub struct GeometryRenderPipelineKeysLevel2 {
    pub no_cull: GeometryRenderPipelineKeysLevel3,
    pub back_cull: GeometryRenderPipelineKeysLevel3,
    pub front_cull: GeometryRenderPipelineKeysLevel3,
}

pub struct GeometryRenderPipelineKeysLevel3 {
    pub render_pipeline_key: RenderPipelineKey,
}

fn build_geometry_cache_key(
    shader_key: crate::shaders::ShaderKey,
    pipeline_layout_key: PipelineLayoutKey,
    depth_format: awsm_renderer_core::texture::TextureFormat,
    depth_compare: CompareFunction,
    color_targets: &[ColorTargetState],
    msaa_samples: Option<u32>,
    instancing: bool,
    velocity: bool,
    cull_mode: CullMode,
) -> RenderPipelineCacheKey {
    let primitive_state = PrimitiveState::new()
        .with_topology(PrimitiveTopology::TriangleList)
        .with_front_face(FrontFace::Ccw)
        .with_cull_mode(cull_mode);

    let depth_stencil = DepthStencilState::new(depth_format)
        .with_depth_write_enabled(true)
        // Main-camera depth convention (003): LessEqual forward-Z /
        // GreaterEqual reverse-Z.
        .with_depth_compare(depth_compare);

    let mut vertex_buffer_layouts = vec![VERTEX_BUFFER_LAYOUT.clone()];
    if instancing {
        vertex_buffer_layouts.push(VERTEX_BUFFER_LAYOUT_INSTANCING.clone());
        if velocity {
            debug_assert_eq!(
                vertex_buffer_layouts.len() as u32,
                PREV_INSTANCE_VERTEX_SLOT
            );
            vertex_buffer_layouts.push(VERTEX_BUFFER_LAYOUT_PREV_INSTANCING.clone());
        }
    }

    let mut key = RenderPipelineCacheKey::new(shader_key, pipeline_layout_key)
        .with_primitive(primitive_state)
        .with_depth_stencil(depth_stencil);
    for layout in vertex_buffer_layouts {
        key = key.with_push_vertex_buffer_layout(layout);
    }
    if let Some(sample_count) = msaa_samples {
        key = key.with_multisample(MultisampleState::new().with_count(sample_count));
    }
    for target in color_targets {
        key = key.with_push_fragment_targets(vec![target.clone()]);
    }
    key
}
