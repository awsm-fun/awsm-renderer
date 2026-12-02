//! Bind group layout + recreation for the material prep compute pass
//! (Plan B, docs/plans/deferred-shared-prep-pass.md).
//!
//! Three bind groups; layouts must stay in lockstep with the WGSL emitted by
//! [`super::shader::template::ShaderTemplateMaterialPrepBindGroups`]:
//!
//! group(0) — main:
//!   0 visibility_data_tex   — uint texture (triangle id + meta offset). MSAA
//!     variant is multisampled.
//!   1 barycentric_tex       — uint texture (bary weights + instance id). MSAA
//!     variant is multisampled.
//!   2 visibility_data       — storage RO, the merged geometry pool.
//!   3 material_mesh_metas   — storage RO, per-mesh metadata table.
//!   4 uv_out                — storage texture array (rg32float, write).
//!   5 vcolor_out            — storage texture array (rgba32float, write).
//!   6 depth_tex             — depth texture (Stage 3b — world-pos from depth).
//!   7 normal_tangent_tex    — float texture (Stage 3b — surface normal).
//!   8 camera_raw            — uniform (Stage 3b — unproject + view_z + sscs).
//!   9 shadow_visibility_out — storage texture array (rgba8unorm, write) — the
//!     packed per-pixel shadow-visibility output.
//!   TAA prep-pass fallback only (the `velocity` layout, single-sampled):
//!   10 prep_transforms      — storage RO, the node transforms.
//!   11 prep_prev_state      — storage RO, last frame's (shared previous-frame
//!     buffer; transforms region at 0).
//!   12 velocity_out         — storage texture (rg32float, write).
//!
//! group(1) — lights (mirror material_opaque's light group):
//!   0 lights_info (Uniform), 1 lights (Uniform), 2 lights_storage
//!   (ReadOnlyStorage), 3 cull_params (Uniform).
//!
//! group(2) — shadows (`shadow_bind_group_layout_entries(true)` — the 10 shadow
//!   sampling bindings prep needs as a shadow sampler).
//!
//! group(3) — half-resolution shadow targets (`ShadowMaskResolution::Half`
//!   only; two layouts, one per direction — a texture cannot be written and
//!   read in one dispatch):
//!   "out" (`cs_prep_shadow_half`): 0 half_shadow_out (storage texture array,
//!     rgba8unorm, write), 1 half_guide_out (storage texture, rgba32uint,
//!     write).
//!   "in" (the half variant's `cs_prep`): 0 half_shadow_in (texture array),
//!     1 half_guide_in (uint texture).
//!   Under MSAA group(3) is also `cs_prep_edge`'s edge group; each entry point
//!   uses one of the three.
//!   `cs_prep_shadow_half` has its own group(0) without the main group's
//!   storage-texture outputs ([`half_main_layout_entries`]): no prep pipeline
//!   layout may hold more than
//!   [`crate::bind_group_layout::MAX_STORAGE_TEXTURES_PER_STAGE`].
//!
//! Mirrors [`crate::render_passes::material_classify::bind_group`] for the dual
//! MSAA layout (single- vs multi-sampled geometry textures).

use std::borrow::Cow;

use awsm_renderer_core::bind_groups::{
    BindGroupDescriptor, BindGroupEntry, BindGroupLayoutResource, BindGroupResource,
    BufferBindingLayout, BufferBindingType, StorageTextureAccess, StorageTextureBindingLayout,
    TextureBindingLayout,
};
use awsm_renderer_core::buffers::BufferBinding;
use awsm_renderer_core::texture::{TextureFormat, TextureSampleType, TextureViewDimension};

use crate::bind_group_layout::{
    BindGroupLayoutCacheKey, BindGroupLayoutCacheKeyEntry, BindGroupLayoutKey,
};
use crate::bind_groups::{AwsmBindGroupError, BindGroupRecreateContext};
use crate::error::Result;
use crate::render_passes::material_prep::buffers::{
    half_shadow_size, HalfShadowTargets, HALF_SHADOW_GUIDE_FORMAT,
};
use crate::render_passes::shared::material::bind_group::{
    build_shadow_bind_group_entries, shadow_bind_group_layout_entries,
};
use crate::render_passes::RenderPassInitContext;

/// One bind group layout of the prep pass, by what it is. The pipelines'
/// layouts are lists of these ([`PrepPipelineSlot::group_layouts`]), so the
/// storage-texture budget can be checked without a device.
///
/// [`PrepPipelineSlot::group_layouts`]: super::render_pass::PrepPipelineSlot::group_layouts
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepGroupLayout {
    /// group(0) of `cs_prep` / `cs_prep_edge`.
    Main {
        multisampled: bool,
        velocity: bool,
    },
    /// group(0) of `cs_prep_shadow_half`.
    HalfMain {
        multisampled: bool,
    },
    Lights,
    Shadows,
    /// group(3) of `cs_prep_edge`.
    Edge,
    /// group(3) of `cs_prep_shadow_half`.
    HalfOut,
    /// group(3) of the half variant's `cs_prep`.
    HalfIn,
    /// group(0) of the denoise blur.
    Blur {
        multisampled: bool,
    },
}

impl PrepGroupLayout {
    /// The layout's entries (binding = index).
    pub fn entries(self) -> Vec<BindGroupLayoutCacheKeyEntry> {
        match self {
            Self::Main {
                multisampled,
                velocity,
            } => main_layout_entries(multisampled, velocity),
            Self::HalfMain { multisampled } => half_main_layout_entries(multisampled),
            Self::Lights => lights_layout_entries(),
            Self::Shadows => shadow_bind_group_layout_entries(true),
            Self::Edge => edge_layout_entries(),
            Self::HalfOut => half_out_layout_entries(),
            Self::HalfIn => half_in_layout_entries(),
            Self::Blur { multisampled } => blur_layout_entries(multisampled),
        }
    }
}

/// Bind group layout(s) + cached bind groups for the prep pass.
pub struct MaterialPrepBindGroups {
    pub multisampled_bind_group_layout_key: BindGroupLayoutKey,
    pub singlesampled_bind_group_layout_key: BindGroupLayoutKey,
    /// Single-sampled group(0) plus the TAA velocity bindings (10-12): the
    /// prep-pass fallback's `cs_prep`.
    pub velocity_bind_group_layout_key: BindGroupLayoutKey,
    pub lights_bind_group_layout_key: BindGroupLayoutKey,
    pub shadows_bind_group_layout_key: BindGroupLayoutKey,
    /// group(3) for `cs_prep_edge` (MSAA only): edge_data (RO storage) +
    /// edge_layout (uniform) + edge_shadow_out (storage texture array, write).
    /// `None` when the renderer is not MSAA (no edges, no cs_prep_edge pipeline).
    pub edge_bind_group_layout_key: Option<BindGroupLayoutKey>,
    /// Layouts for the optional shadow-denoise blur (`cs_blur_h` / `cs_blur_v`).
    /// Two MSAA variants (the depth binding type follows the geometry pass).
    pub blur_multisampled_bind_group_layout_key: BindGroupLayoutKey,
    pub blur_singlesampled_bind_group_layout_key: BindGroupLayoutKey,
    bind_group: Option<web_sys::GpuBindGroup>,
    lights_bind_group: Option<web_sys::GpuBindGroup>,
    shadows_bind_group: Option<web_sys::GpuBindGroup>,
    /// Blur ping-pong bind groups: H reads `prep_shadow_visibility` → writes
    /// the temp; V reads the temp → writes back into `prep_shadow_visibility`.
    blur_h_bind_group: Option<web_sys::GpuBindGroup>,
    blur_v_bind_group: Option<web_sys::GpuBindGroup>,
    /// group(3) for `cs_prep_edge`: edge_data (RO) + edge_layout (uniform) +
    /// edge_shadow_out (storage-write). Cached + rebuilt via
    /// [`Self::recreate_edge`] on `MaterialEdgeResize` / `TextureViewRecreate` /
    /// `AntiAliasingChange` (was rebuilt inline every frame before). `None` when
    /// MSAA is off (no edge buffers) — `render_edge` never fetches it then.
    edge_bind_group: Option<web_sys::GpuBindGroup>,
    /// group(3) layouts of the half-resolution shadow path: "out" for
    /// `cs_prep_shadow_half` (storage writes), "in" for the half variant's
    /// `cs_prep` (reads).
    pub half_out_bind_group_layout_key: BindGroupLayoutKey,
    pub half_in_bind_group_layout_key: BindGroupLayoutKey,
    /// group(0) layouts of `cs_prep_shadow_half` (see
    /// [`half_main_layout_entries`]), one per MSAA-geometry branch.
    pub half_main_multisampled_bind_group_layout_key: BindGroupLayoutKey,
    pub half_main_singlesampled_bind_group_layout_key: BindGroupLayoutKey,
    /// `ceil(K/4)`: layers of the packed shadow-visibility targets.
    shadow_layers: u32,
    /// The half-resolution targets and their two group(3) bind groups.
    /// `Some` while `ShadowMaskResolution::Half` is configured (and after,
    /// until the full path's pipelines are compiled: see
    /// [`Self::drop_half_shadow`]).
    half_shadow: Option<HalfShadowBindings>,
}

/// The half-resolution shadow targets with the bind groups over them.
pub struct HalfShadowBindings {
    pub targets: HalfShadowTargets,
    /// group(0) of `cs_prep_shadow_half`, for the MSAA branch live when it
    /// was built (`multisampled`).
    pub main_bind_group: web_sys::GpuBindGroup,
    pub multisampled: bool,
    pub out_bind_group: web_sys::GpuBindGroup,
    pub in_bind_group: web_sys::GpuBindGroup,
}

impl MaterialPrepBindGroups {
    /// Creates the bind group layouts for the prep pass (both MSAA-geometry
    /// variants for group 0, plus the shared lights + shadows layouts). The
    /// bind groups themselves are built lazily via [`Self::recreate`] when the
    /// renderer's recreate events fire.
    pub async fn new(ctx: &mut RenderPassInitContext<'_>) -> Result<Self> {
        let multisampled_bind_group_layout_key =
            create_main_bind_group_layout_key(ctx, true, false)?;
        let singlesampled_bind_group_layout_key =
            create_main_bind_group_layout_key(ctx, false, false)?;
        let velocity_bind_group_layout_key = create_main_bind_group_layout_key(ctx, false, true)?;
        let lights_bind_group_layout_key = create_lights_bind_group_layout_key(ctx)?;
        let shadows_bind_group_layout_key = ctx.bind_group_layouts.get_key(
            ctx.gpu,
            BindGroupLayoutCacheKey {
                entries: shadow_bind_group_layout_entries(true),
            },
        )?;

        // Stage 5b-shadow: the cs_prep_edge group(3) layout. Built eagerly
        // whenever the prep pass exists (= prep enabled), NOT gated on the
        // build-time MSAA state — the multisampled main layout is always built
        // too, and edges can appear after an MSAA flip
        // (`set_anti_aliasing(off → on)`). cs_prep_edge / the edge texture are
        // dispatched/bound only when edges actually exist (render_edge no-ops
        // without the edge buffers), so the unconditional build just guarantees
        // the pipeline + texture are ready for the MSAA-on path.
        let edge_bind_group_layout_key = Some(create_edge_bind_group_layout_key(ctx)?);

        let blur_multisampled_bind_group_layout_key = create_blur_bind_group_layout_key(ctx, true)?;
        let blur_singlesampled_bind_group_layout_key =
            create_blur_bind_group_layout_key(ctx, false)?;

        let half_out_bind_group_layout_key = layout_key(ctx, half_out_layout_entries())?;
        let half_in_bind_group_layout_key = layout_key(ctx, half_in_layout_entries())?;
        let half_main_multisampled_bind_group_layout_key =
            layout_key(ctx, half_main_layout_entries(true))?;
        let half_main_singlesampled_bind_group_layout_key =
            layout_key(ctx, half_main_layout_entries(false))?;

        Ok(Self {
            multisampled_bind_group_layout_key,
            singlesampled_bind_group_layout_key,
            velocity_bind_group_layout_key,
            lights_bind_group_layout_key,
            shadows_bind_group_layout_key,
            edge_bind_group_layout_key,
            blur_multisampled_bind_group_layout_key,
            blur_singlesampled_bind_group_layout_key,
            bind_group: None,
            lights_bind_group: None,
            shadows_bind_group: None,
            blur_h_bind_group: None,
            blur_v_bind_group: None,
            edge_bind_group: None,
            half_out_bind_group_layout_key,
            half_in_bind_group_layout_key,
            half_main_multisampled_bind_group_layout_key,
            half_main_singlesampled_bind_group_layout_key,
            shadow_layers: ctx.prep_config.shadow_visibility_layers(),
            half_shadow: None,
        })
    }

    /// The created layout for a [`PrepGroupLayout`].
    pub fn layout_key_for(&self, layout: PrepGroupLayout) -> BindGroupLayoutKey {
        match layout {
            PrepGroupLayout::Main {
                multisampled: true, ..
            } => self.multisampled_bind_group_layout_key,
            PrepGroupLayout::Main {
                multisampled: false,
                velocity: true,
            } => self.velocity_bind_group_layout_key,
            PrepGroupLayout::Main {
                multisampled: false,
                velocity: false,
            } => self.singlesampled_bind_group_layout_key,
            PrepGroupLayout::HalfMain { multisampled: true } => {
                self.half_main_multisampled_bind_group_layout_key
            }
            PrepGroupLayout::HalfMain {
                multisampled: false,
            } => self.half_main_singlesampled_bind_group_layout_key,
            PrepGroupLayout::Lights => self.lights_bind_group_layout_key,
            PrepGroupLayout::Shadows => self.shadows_bind_group_layout_key,
            PrepGroupLayout::Edge => self
                .edge_bind_group_layout_key
                .expect("the edge bind group layout is always built"),
            PrepGroupLayout::HalfOut => self.half_out_bind_group_layout_key,
            PrepGroupLayout::HalfIn => self.half_in_bind_group_layout_key,
            PrepGroupLayout::Blur { multisampled: true } => {
                self.blur_multisampled_bind_group_layout_key
            }
            PrepGroupLayout::Blur {
                multisampled: false,
            } => self.blur_singlesampled_bind_group_layout_key,
        }
    }

    /// The half-resolution shadow targets and bind groups, if allocated.
    pub fn half_shadow(&self) -> Option<&HalfShadowBindings> {
        self.half_shadow.as_ref()
    }

    /// Frees the half-resolution shadow targets. For the caller that knows
    /// the full path's pipelines are compiled: until then the pass keeps
    /// rendering the half path, which reads them.
    pub fn drop_half_shadow(&mut self) {
        self.half_shadow = None;
    }

    /// Allocates the half-resolution shadow targets while
    /// `ShadowMaskResolution::Half` is configured, and keeps existing ones at
    /// half the render size. Never frees them (see [`Self::drop_half_shadow`]).
    fn recreate_half_shadow(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let wanted =
            ctx.shadows.config().mask_resolution == crate::shadows::ShadowMaskResolution::Half;
        if !wanted && self.half_shadow.is_none() {
            return Ok(());
        }
        let size = half_shadow_size(ctx.render_texture_views.render_size);
        if self
            .half_shadow
            .as_ref()
            .is_some_and(|h| h.targets.size == size && h.targets.layers == self.shadow_layers)
        {
            // The targets stand; group(0) binds the geometry views and the
            // camera, which this call may be here for.
            let (main_bind_group, multisampled) = self.build_half_main_bind_group(ctx)?;
            if let Some(h) = self.half_shadow.as_mut() {
                h.main_bind_group = main_bind_group;
                h.multisampled = multisampled;
            }
            return Ok(());
        }
        // Free the old pair before allocating the new one.
        self.half_shadow = None;
        let (main_bind_group, multisampled) = self.build_half_main_bind_group(ctx)?;
        let targets = HalfShadowTargets::new(
            ctx.gpu,
            ctx.render_texture_views.render_size,
            self.shadow_layers,
        )?;
        let build =
            |layout_key: BindGroupLayoutKey, label: &str| -> Result<web_sys::GpuBindGroup> {
                let entries = vec![
                    BindGroupEntry::new(
                        0,
                        BindGroupResource::TextureView(Cow::Borrowed(&targets.visibility_view)),
                    ),
                    BindGroupEntry::new(
                        1,
                        BindGroupResource::TextureView(Cow::Borrowed(&targets.guide_view)),
                    ),
                ];
                let descriptor = BindGroupDescriptor::new(
                    ctx.bind_group_layouts.get(layout_key)?,
                    Some(label),
                    entries,
                );
                Ok(ctx.gpu.create_bind_group(&descriptor.into()))
            };
        let out_bind_group = build(
            self.half_out_bind_group_layout_key,
            "Material Prep - Half Shadow Out",
        )?;
        let in_bind_group = build(
            self.half_in_bind_group_layout_key,
            "Material Prep - Half Shadow In",
        )?;
        self.half_shadow = Some(HalfShadowBindings {
            targets,
            main_bind_group,
            multisampled,
            out_bind_group,
            in_bind_group,
        });
        Ok(())
    }

    /// Returns the live group(0) prep bind group.
    pub fn get_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self.bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep".to_string()))
    }

    /// Returns the live group(1) lights bind group.
    pub fn get_lights_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self.lights_bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep - Lights".to_string()))
    }

    /// Returns the live group(2) shadows bind group.
    pub fn get_shadows_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self.shadows_bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep - Shadows".to_string()))
    }

    /// Returns the live group(3) edge bind group. Only fetched by
    /// `render_edge`, which runs only under MSAA — where `recreate_edge` has
    /// built it. An error here means an edge dispatch was reached without the
    /// group having been (re)built, i.e. a missing recreate trigger.
    pub fn get_edge_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self.edge_bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep Edge - Group 3".to_string()))
    }

    /// (Re)builds the group(3) edge bind group: edge_data (RO) + edge_layout
    /// (uniform) + edge_shadow_out (storage-write view). Event-driven (see the
    /// field doc); replaces the old per-frame inline build in `render_edge`.
    /// No-ops to `None` when any input is absent (MSAA off / edge resources not
    /// yet allocated) — the caller (`render_edge`) bails out in that state
    /// before it would fetch the group.
    pub fn recreate_edge(
        &mut self,
        ctx: &BindGroupRecreateContext<'_>,
        edge_shadow_storage_view: Option<&web_sys::GpuTextureView>,
    ) -> Result<()> {
        let (Some(edge_buffers), Some(edge_layout_uniform), Some(storage_view), Some(bgl_key)) = (
            ctx.material_edge_buffers,
            ctx.material_edge_layout_uniform,
            edge_shadow_storage_view,
            self.edge_bind_group_layout_key,
        ) else {
            self.edge_bind_group = None;
            return Ok(());
        };

        let entries = vec![
            BindGroupEntry::new(
                0,
                BindGroupResource::Buffer(BufferBinding::new(&edge_buffers.data_buffer)),
            ),
            BindGroupEntry::new(
                1,
                BindGroupResource::Buffer(BufferBinding::new(edge_layout_uniform)),
            ),
            BindGroupEntry::new(
                2,
                BindGroupResource::TextureView(Cow::Borrowed(storage_view)),
            ),
        ];
        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts.get(bgl_key)?,
            Some("Material Prep Edge - Group 3"),
            entries,
        );
        self.edge_bind_group = Some(ctx.gpu.create_bind_group(&descriptor.into()));
        Ok(())
    }

    /// Blur H bind group (src = `prep_shadow_visibility`, dst = temp).
    pub fn get_blur_h_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self.blur_h_bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep - Blur H".to_string()))
    }

    /// Blur V bind group (src = temp, dst = `prep_shadow_visibility`).
    pub fn get_blur_v_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self.blur_v_bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep - Blur V".to_string()))
    }

    /// (Re)builds all three prep bind groups. Called from
    /// [`crate::bind_groups::BindGroups`] in response to any of prep's recreate
    /// events (texture-view recreate, mesh-meta / geometry-pool resize, lights /
    /// shadows / froxel-buffer recreate). Rebuilding all three on every trigger
    /// keeps the wiring simple and is cheap (bind-group creation only).
    pub fn recreate(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        self.recreate_main(ctx)?;
        self.recreate_lights(ctx)?;
        self.recreate_shadows(ctx)?;
        self.recreate_blur(ctx)?;
        self.recreate_half_shadow(ctx)?;
        Ok(())
    }

    /// Rebuilds the two blur ping-pong bind groups (H + V) against the live
    /// MSAA layout. Built unconditionally (cheap) so the denoise toggle can flip
    /// at runtime without a bind-group rebuild — `render_blur` skips the
    /// dispatch when the config disables it.
    fn recreate_blur(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let msaa = ctx.anti_aliasing.msaa_sample_count.is_some();
        let layout_key = if msaa {
            self.blur_multisampled_bind_group_layout_key
        } else {
            self.blur_singlesampled_bind_group_layout_key
        };

        let visibility = ctx
            .render_texture_views
            .prep_shadow_visibility
            .as_ref()
            .ok_or_else(|| {
                AwsmBindGroupError::NotFound("Material Prep - Blur visibility".to_string())
            })?;
        let tmp = ctx
            .render_texture_views
            .prep_shadow_visibility_blur_tmp
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Material Prep - Blur temp".to_string()))?;

        // H: src = visibility → dst = temp. V: src = temp → dst = visibility.
        self.blur_h_bind_group = Some(self.build_blur_bind_group(
            ctx,
            layout_key,
            visibility,
            tmp,
            "Material Prep - Blur H",
        )?);
        self.blur_v_bind_group = Some(self.build_blur_bind_group(
            ctx,
            layout_key,
            tmp,
            visibility,
            "Material Prep - Blur V",
        )?);
        Ok(())
    }

    fn build_blur_bind_group(
        &self,
        ctx: &BindGroupRecreateContext<'_>,
        layout_key: BindGroupLayoutKey,
        src: &web_sys::GpuTextureView,
        dst: &web_sys::GpuTextureView,
        label: &str,
    ) -> Result<web_sys::GpuBindGroup> {
        let entries = vec![
            // 0 depth_tex (edge-stopping).
            BindGroupEntry::new(
                0,
                BindGroupResource::TextureView(Cow::Borrowed(&ctx.render_texture_views.depth)),
            ),
            // 1 camera_raw (uniform — depth → linear view-z).
            BindGroupEntry::new(
                1,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.camera.gpu_buffer)),
            ),
            // 2 src visibility (sampled).
            BindGroupEntry::new(2, BindGroupResource::TextureView(Cow::Borrowed(src))),
            // 3 dst visibility (storage write).
            BindGroupEntry::new(3, BindGroupResource::TextureView(Cow::Borrowed(dst))),
        ];
        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts.get(layout_key)?,
            Some(label),
            entries,
        );
        Ok(ctx.gpu.create_bind_group(&descriptor.into()))
    }

    /// group(0) of `cs_prep_shadow_half` against the live MSAA branch, and
    /// that branch (see [`half_main_layout_entries`]).
    fn build_half_main_bind_group(
        &self,
        ctx: &BindGroupRecreateContext<'_>,
    ) -> Result<(web_sys::GpuBindGroup, bool)> {
        let multisampled = ctx.anti_aliasing.msaa_sample_count.is_some();
        let layout_key = if multisampled {
            self.half_main_multisampled_bind_group_layout_key
        } else {
            self.half_main_singlesampled_bind_group_layout_key
        };
        let views = ctx.render_texture_views;
        let texture = |binding: u32, view: &web_sys::GpuTextureView| {
            BindGroupEntry::new(
                binding,
                BindGroupResource::TextureView(Cow::Owned(view.clone())),
            )
        };
        let camera = |binding: u32| {
            BindGroupEntry::new(
                binding,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.camera.gpu_buffer)),
            )
        };
        let entries = vec![
            texture(0, &views.visibility_data),
            texture(1, &views.barycentric),
            // 2-5: placeholders for the main layout's slots this entry
            // point does not use.
            camera(2),
            camera(3),
            camera(4),
            camera(5),
            texture(6, &views.depth),
            texture(7, &views.normal_tangent),
            camera(8),
        ];
        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts.get(layout_key)?,
            Some("Material Prep - Half Shadow Main"),
            entries,
        );
        Ok((ctx.gpu.create_bind_group(&descriptor.into()), multisampled))
    }

    fn recreate_main(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let msaa = ctx.anti_aliasing.msaa_sample_count.is_some();
        let velocity = !msaa && ctx.render_texture_views.prep_velocity;
        let layout_key = if msaa {
            self.multisampled_bind_group_layout_key
        } else if velocity {
            self.velocity_bind_group_layout_key
        } else {
            self.singlesampled_bind_group_layout_key
        };

        // Output storage textures only exist when prep is enabled; if they're
        // absent the prep pass should never have been constructed. Treat a
        // missing view as a hard error (mirrors the opaque pass's Option-view
        // NotFound discipline).
        let uv_out =
            ctx.render_texture_views.prep_uv.as_ref().ok_or_else(|| {
                AwsmBindGroupError::NotFound("Material Prep - uv_out".to_string())
            })?;
        let vcolor_out = ctx
            .render_texture_views
            .prep_vcolor
            .as_ref()
            .ok_or_else(|| {
                AwsmBindGroupError::NotFound("Material Prep - vcolor_out".to_string())
            })?;
        let shadow_visibility_out = ctx
            .render_texture_views
            .prep_shadow_visibility
            .as_ref()
            .ok_or_else(|| {
                AwsmBindGroupError::NotFound("Material Prep - shadow_visibility_out".to_string())
            })?;

        let mut entries = vec![
            // 0 visibility_data_tex.
            BindGroupEntry::new(
                0,
                BindGroupResource::TextureView(Cow::Borrowed(
                    &ctx.render_texture_views.visibility_data,
                )),
            ),
            // 1 barycentric_tex.
            BindGroupEntry::new(
                1,
                BindGroupResource::TextureView(Cow::Borrowed(
                    &ctx.render_texture_views.barycentric,
                )),
            ),
            // 2 visibility_data — merged geometry pool (storage RO).
            BindGroupEntry::new(
                2,
                BindGroupResource::Buffer(BufferBinding::new(
                    ctx.meshes.visibility_geometry_data_gpu_buffer(),
                )),
            ),
            // 3 material_mesh_metas — storage RO.
            BindGroupEntry::new(
                3,
                BindGroupResource::Buffer(BufferBinding::new(
                    ctx.meshes.meta.material_gpu_buffer(),
                )),
            ),
            // 4 uv_out — storage texture (write).
            BindGroupEntry::new(4, BindGroupResource::TextureView(Cow::Borrowed(uv_out))),
            // 5 vcolor_out — storage texture (write).
            BindGroupEntry::new(5, BindGroupResource::TextureView(Cow::Borrowed(vcolor_out))),
            // 6 depth_tex.
            BindGroupEntry::new(
                6,
                BindGroupResource::TextureView(Cow::Borrowed(&ctx.render_texture_views.depth)),
            ),
            // 7 normal_tangent_tex.
            BindGroupEntry::new(
                7,
                BindGroupResource::TextureView(Cow::Borrowed(
                    &ctx.render_texture_views.normal_tangent,
                )),
            ),
            // 8 camera_raw — uniform.
            BindGroupEntry::new(
                8,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.camera.gpu_buffer)),
            ),
            // 9 shadow_visibility_out — storage texture array (write).
            BindGroupEntry::new(
                9,
                BindGroupResource::TextureView(Cow::Borrowed(shadow_visibility_out)),
            ),
        ];
        if velocity {
            let velocity_out = ctx.render_texture_views.velocity.as_ref().ok_or_else(|| {
                AwsmBindGroupError::NotFound("Material Prep - velocity_out".to_string())
            })?;
            entries.push(BindGroupEntry::new(
                10,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.transforms.gpu_buffer)),
            ));
            // Before the first frame allocates the previous-frame buffer the
            // current one stands in (that frame's vectors are not used: the
            // history starts fresh). `MotionHistoryBuffers` rebinds it.
            entries.push(BindGroupEntry::new(
                11,
                BindGroupResource::Buffer(BufferBinding::new(
                    ctx.transforms
                        .prev_gpu_buffer()
                        .unwrap_or(&ctx.transforms.gpu_buffer),
                )),
            ));
            entries.push(BindGroupEntry::new(
                12,
                BindGroupResource::TextureView(Cow::Borrowed(velocity_out)),
            ));
        }

        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts.get(layout_key)?,
            Some("Material Prep"),
            entries,
        );
        self.bind_group = Some(ctx.gpu.create_bind_group(&descriptor.into()));
        Ok(())
    }

    fn recreate_lights(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let entries = vec![
            // 0 lights_info.
            BindGroupEntry::new(
                0,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.lights.gpu_info_buffer)),
            ),
            // 1 lights (punctual uniform array).
            BindGroupEntry::new(
                1,
                BindGroupResource::Buffer(BufferBinding::new(&ctx.lights.gpu_punctual_buffer)),
            ),
            // 2 lights_storage (merged mesh + froxel slices).
            BindGroupEntry::new(
                2,
                BindGroupResource::Buffer(BufferBinding::new(
                    &ctx.light_culling_buffers.storage_buffer,
                )),
            ),
            // 3 cull_params uniform.
            BindGroupEntry::new(
                3,
                BindGroupResource::Buffer(BufferBinding::new(
                    &ctx.light_culling_buffers.params_buffer,
                )),
            ),
        ];

        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts
                .get(self.lights_bind_group_layout_key)?,
            Some("Material Prep - Lights"),
            entries,
        );
        self.lights_bind_group = Some(ctx.gpu.create_bind_group(&descriptor.into()));
        Ok(())
    }

    fn recreate_shadows(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let entries = build_shadow_bind_group_entries(ctx.shadows);

        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts
                .get(self.shadows_bind_group_layout_key)?,
            Some("Material Prep - Shadows"),
            entries,
        );
        self.shadows_bind_group = Some(ctx.gpu.create_bind_group(&descriptor.into()));
        Ok(())
    }
}

pub(crate) fn main_layout_entries(
    multisampled_geometry: bool,
    velocity: bool,
) -> Vec<BindGroupLayoutCacheKeyEntry> {
    let compute = |resource: BindGroupLayoutResource| BindGroupLayoutCacheKeyEntry {
        resource,
        visibility_vertex: false,
        visibility_fragment: false,
        visibility_compute: true,
    };

    let mut entries = vec![
        // 0 visibility_data_tex — uint texture; MSAA variant is multisampled.
        compute(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(TextureSampleType::Uint)
                .with_multisampled(multisampled_geometry),
        )),
        // 1 barycentric_tex — uint texture; MSAA variant is multisampled.
        compute(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(TextureSampleType::Uint)
                .with_multisampled(multisampled_geometry),
        )),
        // 2 visibility_data — merged geometry pool (storage RO).
        compute(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::ReadOnlyStorage),
        )),
        // 3 material_mesh_metas — storage RO.
        compute(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::ReadOnlyStorage),
        )),
        // 4 uv_out — storage texture ARRAY (rg32float, write).
        compute(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(TextureFormat::Rg32float)
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
        // 5 vcolor_out — storage texture ARRAY (rgba32float, write).
        compute(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(TextureFormat::Rgba32float)
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
        // 6 depth_tex — depth texture; MSAA variant is multisampled (matches the
        // geometry pass's depth target). Prep reads sample 0 either way.
        compute(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(TextureSampleType::Depth)
                .with_multisampled(multisampled_geometry),
        )),
        // 7 normal_tangent_tex — float texture; MSAA variant is multisampled.
        compute(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(TextureSampleType::UnfilterableFloat)
                .with_multisampled(multisampled_geometry),
        )),
        // 8 camera_raw — uniform.
        compute(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
        )),
        // 9 shadow_visibility_out — storage texture ARRAY (rgba8unorm, write).
        compute(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(TextureFormat::Rgba8unorm)
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
    ];
    if velocity {
        // 10 prep_transforms, 11 prep_prev_state — storage RO.
        for _ in 0..2 {
            entries.push(compute(BindGroupLayoutResource::Buffer(
                BufferBindingLayout::new().with_binding_type(BufferBindingType::ReadOnlyStorage),
            )));
        }
        // 12 velocity_out — storage texture (rg32float, write).
        entries.push(compute(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(
                crate::render_passes::material_prep::PREP_VELOCITY_FORMAT,
            )
            .with_view_dimension(TextureViewDimension::N2d)
            .with_access(StorageTextureAccess::WriteOnly),
        )));
    }

    entries
}

fn create_main_bind_group_layout_key(
    ctx: &mut RenderPassInitContext<'_>,
    multisampled_geometry: bool,
    velocity: bool,
) -> Result<BindGroupLayoutKey> {
    Ok(ctx.bind_group_layouts.get_key(
        ctx.gpu,
        BindGroupLayoutCacheKey {
            entries: main_layout_entries(multisampled_geometry, velocity),
        },
    )?)
}

/// group(3) layout for `cs_prep_edge` (Stage 5b-shadow, MSAA only):
///   0 edge_data        — RO storage (edge_to_xy + edge_count mirror).
///   1 edge_layout      — uniform (EdgeBufferLayout offsets).
///   2 edge_shadow_out  — storage texture array (rgba8unorm, write).
pub(crate) fn edge_layout_entries() -> Vec<BindGroupLayoutCacheKeyEntry> {
    let compute = |resource: BindGroupLayoutResource| BindGroupLayoutCacheKeyEntry {
        resource,
        visibility_vertex: false,
        visibility_fragment: false,
        visibility_compute: true,
    };

    let entries = vec![
        // 0 edge_data — RO storage.
        compute(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::ReadOnlyStorage),
        )),
        // 1 edge_layout — uniform.
        compute(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
        )),
        // 2 edge_shadow_out — storage texture array (rgba8unorm, write).
        compute(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(TextureFormat::Rgba8unorm)
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
    ];

    entries
}

fn create_edge_bind_group_layout_key(
    ctx: &mut RenderPassInitContext<'_>,
) -> Result<BindGroupLayoutKey> {
    Ok(ctx.bind_group_layouts.get_key(
        ctx.gpu,
        BindGroupLayoutCacheKey {
            entries: edge_layout_entries(),
        },
    )?)
}

/// group(3) "out" layout of the half-resolution shadow path
/// (`cs_prep_shadow_half`): 0 half_shadow_out (storage texture array,
/// rgba8unorm, write), 1 half_guide_out (storage texture, rgba32uint, write).
pub(crate) fn half_out_layout_entries() -> Vec<BindGroupLayoutCacheKeyEntry> {
    vec![
        compute_entry(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(TextureFormat::Rgba8unorm)
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
        compute_entry(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(HALF_SHADOW_GUIDE_FORMAT)
                .with_view_dimension(TextureViewDimension::N2d)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
    ]
}

/// group(3) "in" layout of the half-resolution shadow path (the half
/// variant's `cs_prep`): 0 half_shadow_in (texture array, float),
/// 1 half_guide_in (uint texture). Sampled, not storage.
pub(crate) fn half_in_layout_entries() -> Vec<BindGroupLayoutCacheKeyEntry> {
    vec![
        compute_entry(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_sample_type(TextureSampleType::Float),
        )),
        compute_entry(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(TextureSampleType::Uint),
        )),
    ]
}

/// group(0) layout of `cs_prep_shadow_half`: the main layout's INPUTS at the
/// main layout's binding numbers, and none of its storage-texture outputs.
/// The half pass writes two storage textures of its own (group 3), and with
/// the main group's three (four with TAA velocity) its pipeline layout would
/// exceed `maxStorageTexturesPerShaderStage` (4 by default, and all a phone
/// offers). Bindings are positional, so the slots the entry point does not
/// use (2-5: geometry pool, mesh metas, uv_out, vcolor_out) are uniform
/// placeholders, bound to the camera buffer:
///   0 visibility_data_tex, 1 barycentric_tex, 2-5 placeholders,
///   6 depth_tex, 7 normal_tangent_tex, 8 camera_raw.
pub(crate) fn half_main_layout_entries(
    multisampled_geometry: bool,
) -> Vec<BindGroupLayoutCacheKeyEntry> {
    let uniform = || {
        compute_entry(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
        ))
    };
    let geometry_texture = |sample_type: TextureSampleType| {
        compute_entry(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(sample_type)
                .with_multisampled(multisampled_geometry),
        ))
    };
    vec![
        geometry_texture(TextureSampleType::Uint),
        geometry_texture(TextureSampleType::Uint),
        uniform(),
        uniform(),
        uniform(),
        uniform(),
        geometry_texture(TextureSampleType::Depth),
        geometry_texture(TextureSampleType::UnfilterableFloat),
        uniform(),
    ]
}

fn compute_entry(resource: BindGroupLayoutResource) -> BindGroupLayoutCacheKeyEntry {
    BindGroupLayoutCacheKeyEntry {
        resource,
        visibility_vertex: false,
        visibility_fragment: false,
        visibility_compute: true,
    }
}

fn layout_key(
    ctx: &mut RenderPassInitContext<'_>,
    entries: Vec<BindGroupLayoutCacheKeyEntry>,
) -> Result<BindGroupLayoutKey> {
    Ok(ctx
        .bind_group_layouts
        .get_key(ctx.gpu, BindGroupLayoutCacheKey { entries })?)
}

/// Layout for the optional shadow-denoise blur (`cs_blur_h` / `cs_blur_v`):
///   0 blur_depth_tex   — depth texture (edge-stop); MSAA variant multisampled.
///   1 blur_camera_raw  — uniform (depth → linear view-z).
///   2 blur_src         — sampled visibility array (Rgba8unorm read as f32).
///   3 blur_dst         — storage visibility array (Rgba8unorm, write).
pub(crate) fn blur_layout_entries(
    multisampled_geometry: bool,
) -> Vec<BindGroupLayoutCacheKeyEntry> {
    let compute = |resource: BindGroupLayoutResource| BindGroupLayoutCacheKeyEntry {
        resource,
        visibility_vertex: false,
        visibility_fragment: false,
        visibility_compute: true,
    };

    let entries = vec![
        // 0 depth_tex — MSAA variant is multisampled (matches geometry depth).
        compute(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2d)
                .with_sample_type(TextureSampleType::Depth)
                .with_multisampled(multisampled_geometry),
        )),
        // 1 camera_raw — uniform.
        compute(BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
        )),
        // 2 src visibility — sampled texture array (rgba8unorm → filterable f32).
        compute(BindGroupLayoutResource::Texture(
            TextureBindingLayout::new()
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_sample_type(TextureSampleType::Float),
        )),
        // 3 dst visibility — storage texture array (rgba8unorm, write).
        compute(BindGroupLayoutResource::StorageTexture(
            StorageTextureBindingLayout::new(TextureFormat::Rgba8unorm)
                .with_view_dimension(TextureViewDimension::N2dArray)
                .with_access(StorageTextureAccess::WriteOnly),
        )),
    ];

    entries
}

fn create_blur_bind_group_layout_key(
    ctx: &mut RenderPassInitContext<'_>,
    multisampled_geometry: bool,
) -> Result<BindGroupLayoutKey> {
    Ok(ctx.bind_group_layouts.get_key(
        ctx.gpu,
        BindGroupLayoutCacheKey {
            entries: blur_layout_entries(multisampled_geometry),
        },
    )?)
}

pub(crate) fn lights_layout_entries() -> Vec<BindGroupLayoutCacheKeyEntry> {
    let compute = |binding_type: BufferBindingType| BindGroupLayoutCacheKeyEntry {
        resource: BindGroupLayoutResource::Buffer(
            BufferBindingLayout::new().with_binding_type(binding_type),
        ),
        visibility_vertex: false,
        visibility_fragment: false,
        visibility_compute: true,
    };

    let entries = vec![
        // 0 lights_info (Uniform).
        compute(BufferBindingType::Uniform),
        // 1 lights (Uniform array).
        compute(BufferBindingType::Uniform),
        // 2 lights_storage (ReadOnlyStorage).
        compute(BufferBindingType::ReadOnlyStorage),
        // 3 cull_params (Uniform).
        compute(BufferBindingType::Uniform),
    ];

    entries
}

fn create_lights_bind_group_layout_key(
    ctx: &mut RenderPassInitContext<'_>,
) -> Result<BindGroupLayoutKey> {
    Ok(ctx.bind_group_layouts.get_key(
        ctx.gpu,
        BindGroupLayoutCacheKey {
            entries: lights_layout_entries(),
        },
    )?)
}
