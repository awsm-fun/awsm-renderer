//! Shader template for the material prep compute pass (Plan B). Renders bind
//! groups + compute into one WGSL string. Mirrors the other render-pass templates.

use askama::Template;

use crate::{
    render_passes::material_prep::shader::cache_key::{
        ShaderCacheKeyMaterialPrep, ShaderCacheKeyShadowBlur,
    },
    shaders::{AwsmShaderError, Result},
};

pub struct ShaderTemplateMaterialPrep {
    pub bind_groups: ShaderTemplateMaterialPrepBindGroups,
    pub compute: ShaderTemplateMaterialPrepCompute,
}

/// Bind group declarations — must stay in lockstep with
/// `material_prep/bind_group.rs` (added in the buffer-wiring sub-stage).
#[derive(Template, Debug)]
#[template(path = "material_prep_wgsl/bind_groups.wgsl", whitespace = "minimize")]
pub struct ShaderTemplateMaterialPrepBindGroups {
    /// Visibility texture sample count (true = multisampled binding type).
    pub multisampled_geometry: bool,
    /// Stage 3b: emit the shadow-feature bindings + lighting/shadow includes.
    /// Always `true` for the prep variant (prep is only built when enabled, and
    /// it always computes shadow visibility); the gate keeps the prep-disabled /
    /// no-shadow source byte-identical to the pre-3b scaffold.
    pub shadows: bool,
    /// Compile the shadow-SAMPLING bodies (`{% if needs_shadow_sampling %}` in
    /// `shadow/bind_groups.wgsl`). `true` — prep is a shadow sampler.
    pub needs_shadow_sampling: bool,
    /// Emit the cascade-debug overlay (`debug_cascade_tint`) in
    /// `shadow/bind_groups.wgsl`. `false` — prep computes shadow VISIBILITY,
    /// not colour; the overlay is applied at shading time (opaque/transparent).
    pub needs_cascade_debug: bool,
    /// SSCS effective gate = pass-capability (prep binds `depth_tex` +
    /// `camera_raw`) AND the global `ShadowsConfig::sscs_enabled`. When `false`
    /// the shared `apply_sscs` body is compiled out to `return 1.0` (zero cost).
    pub sscs_available: bool,
    /// SSCS ray-march step count baked as the `apply_sscs` loop bound
    /// (compile-time constant). Only read when `sscs_available`.
    pub sscs_step_count: u32,
    /// Bind-group slot the shadow bindings live at (group 2 for prep).
    pub shadow_group_index: u32,
    /// Collapse shadow filtering to the 1-tap hard path (see the shared
    /// `shadow/bind_groups.wgsl`). Only the volumetrics pass sets this.
    pub shadow_force_hard: bool,
    /// Z-slice count for `froxel_walk.wgsl` (`FROXEL_SLICE_COUNT`).
    pub froxel_slice_count: u32,
    /// Depth convention (003) — read by the shared SSCS body in
    /// `shared_wgsl/shadow/bind_groups.wgsl`.
    pub reverse_z: bool,
    /// TAA prep-pass velocity bindings. See
    /// [`ShaderCacheKeyMaterialPrep::velocity`].
    pub velocity: bool,
    /// The half-resolution shadow bindings (group 3). See
    /// [`ShaderCacheKeyMaterialPrep::half_res_shadows`].
    pub half_res_shadows: bool,
}

/// Compute body (`cs_prep`).
#[derive(Template, Debug)]
#[template(path = "material_prep_wgsl/compute.wgsl", whitespace = "minimize")]
pub struct ShaderTemplateMaterialPrepCompute {
    pub multisampled_geometry: bool,
    /// UV / color set layer caps — kept in lockstep with the array-texture
    /// allocation (`render_textures.rs`) so the write loop never exceeds the
    /// texture's layer count.
    pub max_prep_uv_sets: u32,
    pub max_prep_color_sets: u32,
    /// Stage 3b: emit the shadow-loop body in `cs_prep`. See the BindGroups
    /// `shadows` field — always `true` for the prep variant.
    pub shadows: bool,
    /// `K` — the clamped per-pixel shadow-caster cap. The loop stops storing
    /// once `slot >= K` (and the packed-layer count is `ceil(K/4)`).
    pub max_shadow_casters: u32,
    /// `ceil(K/4)` — the packed shadow-visibility layer count; the shared
    /// `compute_shadow_visibility_packed` returns this many vec4 layers.
    pub shadow_visibility_layers: u32,
    /// MSAA sample count (4 under MSAA, 0 otherwise). cs_prep_edge loops
    /// `0..msaa_sample_count` (only emitted on the MSAA module).
    pub msaa_sample_count: u32,
    /// Fixed width of the compact edge-shadow texture (Stage 5b-shadow). The
    /// flat edge-sample index maps to `(idx % W, idx / W)`. Must match the
    /// Rust-side allocation (`material_prep::buffers::EDGE_SHADOW_TEX_WIDTH`).
    pub edge_shadow_tex_width: u32,
    /// TAA prep-pass velocity reconstruction. See
    /// [`ShaderCacheKeyMaterialPrep::velocity`].
    pub velocity: bool,
    /// `cs_prep_shadow_half` and the upsampling `cs_prep`. See
    /// [`ShaderCacheKeyMaterialPrep::half_res_shadows`].
    pub half_res_shadows: bool,
}

impl TryFrom<&ShaderCacheKeyMaterialPrep> for ShaderTemplateMaterialPrep {
    type Error = AwsmShaderError;
    fn try_from(key: &ShaderCacheKeyMaterialPrep) -> Result<Self> {
        let multisampled_geometry = key.msaa_sample_count.is_some();
        let froxel_slice_count = crate::render_passes::light_culling::DEFAULT_SLICE_COUNT;
        Ok(ShaderTemplateMaterialPrep {
            bind_groups: ShaderTemplateMaterialPrepBindGroups {
                multisampled_geometry,
                shadows: true,
                needs_shadow_sampling: true,
                needs_cascade_debug: false,
                // Prep is SSCS-capable (binds depth_tex + camera_raw); the
                // effective gate is the global enable. `sscs_step_count` is
                // clamped ≥1 so the loop bound and `f32(steps)` divisor are safe.
                sscs_available: key.sscs_enabled,
                sscs_step_count: key.sscs_step_count.max(1),
                shadow_group_index: 2,
                shadow_force_hard: false,
                froxel_slice_count,
                reverse_z: key.reverse_z,
                velocity: key.velocity,
                half_res_shadows: key.half_res_shadows,
            },
            compute: ShaderTemplateMaterialPrepCompute {
                multisampled_geometry,
                max_prep_uv_sets: crate::render_passes::material_prep::MAX_PREP_UV_SETS,
                max_prep_color_sets: crate::render_passes::material_prep::MAX_PREP_COLOR_SETS,
                shadows: true,
                max_shadow_casters: key.max_shadow_casters,
                shadow_visibility_layers: key.max_shadow_casters.div_ceil(4).max(1),
                msaa_sample_count: key.msaa_sample_count.unwrap_or(0),
                edge_shadow_tex_width:
                    crate::render_passes::material_prep::buffers::EDGE_SHADOW_TEX_WIDTH,
                velocity: key.velocity,
                half_res_shadows: key.half_res_shadows,
            },
        })
    }
}

impl ShaderTemplateMaterialPrep {
    /// Renders the prep shader into a WGSL source string.
    pub fn into_source(self) -> Result<String> {
        let bind_groups_source = self.bind_groups.render()?;
        let compute_source = self.compute.render()?;
        Ok(format!("{}\n{}", bind_groups_source, compute_source))
    }

    /// Returns an optional debug label for shader compilation.
    pub fn debug_label(&self) -> Option<&str> {
        Some("Material Prep")
    }
}

// ── Optional shadow-visibility denoise blur (`cs_blur_h` / `cs_blur_v`) ───────

pub struct ShaderTemplateShadowBlur {
    pub bind_groups: ShaderTemplateShadowBlurBindGroups,
    pub compute: ShaderTemplateShadowBlurCompute,
}

/// Blur bind-group declarations — lockstep with the blur layout in
/// `material_prep/bind_group.rs` (`create_blur_bind_group_layout_key`).
#[derive(Template, Debug)]
#[template(path = "shadow_blur_wgsl/bind_groups.wgsl", whitespace = "minimize")]
pub struct ShaderTemplateShadowBlurBindGroups {
    /// Depth binding type (true = `texture_depth_multisampled_2d`).
    pub multisampled_geometry: bool,
}

/// Blur compute body (`cs_blur_h` / `cs_blur_v`).
#[derive(Template, Debug)]
#[template(path = "shadow_blur_wgsl/compute.wgsl", whitespace = "minimize")]
pub struct ShaderTemplateShadowBlurCompute {
    /// `ceil(K/4)` — packed shadow-visibility layers to blur (matches the prep
    /// output this pass reads + writes).
    pub shadow_visibility_layers: u32,
    /// Kernel half-width R (taps per side).
    pub blur_radius: u32,
    /// `R + 1` — length of the Gaussian weight table (distances `0..=R`).
    pub blur_radius_plus_one: u32,
    /// WGSL list of the `R + 1` spatial Gaussian weights.
    pub gaussian_weights: String,
    /// WGSL float literal of the raw depth an empty (sky) texel holds.
    pub sky_depth: &'static str,
    /// Texels in one shared-memory tile: `16 × (16 + 2R)`.
    pub tile_texels: u32,
    /// `tile_texels × layers` — packed visibility entries in the tile.
    pub tile_vis_entries: u32,
}

impl TryFrom<&ShaderCacheKeyShadowBlur> for ShaderTemplateShadowBlur {
    type Error = AwsmShaderError;
    fn try_from(key: &ShaderCacheKeyShadowBlur) -> Result<Self> {
        let layers = key.max_shadow_casters.div_ceil(4).max(1);
        let radius = key.radius.clamp(
            crate::shadows::ShadowsConfig::DENOISE_RADIUS_MIN,
            crate::shadows::ShadowsConfig::DENOISE_RADIUS_MAX,
        );
        let tile_texels = 16 * (16 + 2 * radius);
        Ok(ShaderTemplateShadowBlur {
            bind_groups: ShaderTemplateShadowBlurBindGroups {
                multisampled_geometry: key.msaa_sample_count.is_some(),
            },
            compute: ShaderTemplateShadowBlurCompute {
                shadow_visibility_layers: layers,
                blur_radius: radius,
                blur_radius_plus_one: radius + 1,
                gaussian_weights: shadow_blur_gaussian_weights(radius),
                sky_depth: if key.reverse_z { "0.0" } else { "1.0" },
                tile_texels,
                tile_vis_entries: tile_texels * layers,
            },
        })
    }
}

/// The blur's spatial Gaussian for tap distances `0..=radius`, as a WGSL list:
/// variance `R²/4`, i.e. `w(k) = exp(-2k²/R²)`. R=4 reproduces the original
/// fixed variance-4 kernel exactly, and the outer tap weighs `e^-2` at every
/// radius, so a different R widens or narrows the blur without turning it into
/// a box (small R) or wasting taps on ~0 weights (large R).
fn shadow_blur_gaussian_weights(radius: u32) -> String {
    let r2 = (radius * radius) as f32;
    (0..=radius)
        .map(|k| {
            let w = (-2.0 * (k * k) as f32 / r2).exp();
            format!("{w:.8}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl ShaderTemplateShadowBlur {
    /// Renders the blur shader into a WGSL source string.
    pub fn into_source(self) -> Result<String> {
        let bind_groups_source = self.bind_groups.render()?;
        let compute_source = self.compute.render()?;
        Ok(format!("{}\n{}", bind_groups_source, compute_source))
    }

    /// Returns an optional debug label for shader compilation.
    pub fn debug_label(&self) -> Option<&str> {
        Some("Shadow Denoise Blur")
    }
}
