//! Material **prep** pass — the shared, material-independent per-pixel resolve
//! that Plan B introduces (`docs/plans/deferred-shared-prep-pass.md`).
//!
//! It runs once over the visibility buffer (after classify, before per-material
//! shading) and materializes everything that is the *same regardless of
//! material*: world position, interpolated UV sets + vertex colors, and the
//! per-pixel shadow-visibility terms. Per-material kernels then read those
//! buffers instead of recomputing them, so the per-material module shrinks.
//!
//! Stage 0 lands [`PrepPassConfig`] — the build-time knobs every later stage
//! keys on. The pass shader scaffold lives in [`shader`]; its buffers, bind
//! groups, and dispatch wiring arrive in the subsequent stages (see the spec's
//! "Implementation stages").

pub mod bind_group;
pub mod buffers;
pub mod render_pass;
pub mod shader;

/// Max UV sets materialized by the prep pass (Stage 2a). `prep_uv` is a
/// `texture_2d_array` with a layer for each set any mesh has ([`PrepSets`]), up
/// to this many; `cs_prep` writes layers `0..uv_set_count`. glTF content almost
/// never exceeds 2 UV sets, so 4 is generous; a material referencing a set
/// without a layer clamps to the last one on read (slim shader, Stage 2b) —
/// bounded + benign.
pub const MAX_PREP_UV_SETS: u32 = 4;

/// Max vertex-color sets materialized by the prep pass (Stage 2a). `prep_vcolor`
/// is sized like `prep_uv`, up to this many layers. Vertex colors beyond set 0 are
/// vanishingly rare; 2 is generous.
pub const MAX_PREP_COLOR_SETS: u32 = 2;

/// How many UV and vertex color sets the meshes have, which decides the size of
/// `prep_uv` and `prep_vcolor`: a layer of either is 8 or 16 bytes for every
/// pixel, and most scenes need one of each at most.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrepSets {
    pub uv: u32,
    pub color: u32,
}

impl PrepSets {
    /// Takes a mesh with that many sets into account.
    pub fn include(&mut self, uv_sets: u32, color_sets: u32) {
        self.uv = self.uv.max(uv_sets.min(MAX_PREP_UV_SETS));
        self.color = self.color.max(color_sets.min(MAX_PREP_COLOR_SETS));
    }

    /// Whether textures made for these sets have a layer for each of `other`'s.
    pub fn covers(&self, other: Self) -> bool {
        self.uv >= other.uv && self.color >= other.color
    }

    /// The size of `prep_uv` at `(width, height)`: never without a layer,
    /// because almost every scene has UVs soon.
    pub fn uv_extent(&self, (width, height): (u32, u32)) -> (u32, u32, u32) {
        (width, height, self.uv.max(1))
    }

    /// The size of `prep_vcolor`: a single texel while no mesh has colors. The
    /// shader that reads it clamps the coordinates.
    pub fn color_extent(&self, (width, height): (u32, u32)) -> (u32, u32, u32) {
        match self.color {
            0 => (1, 1, 1),
            layers => (width, height, layers),
        }
    }
}

/// Format of the TAA velocity texture when the prep pass reconstructs it
/// (`TaaVelocityPath::PrepReconstruction`, 03 §2.4). `rg32float`: the
/// geometry path's `rg16float` is not a core storage format. Same UV-unit
/// convention (`uv_now - uv_prev`); the resolve reads either.
pub const PREP_VELOCITY_FORMAT: awsm_renderer_core::texture::TextureFormat =
    awsm_renderer_core::texture::TextureFormat::Rg32float;

/// Build-time configuration for the shared prep + deferred-shadow path.
///
/// Stored on the renderer at construction (mirrors `AntiAliasing` /
/// `BucketConfig`). The shared prep pass is now unconditional; this config
/// only carries the `K` sizing knob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrepPassConfig {
    /// `K` — the maximum shadow casters that can overlap a *single pixel* (NOT
    /// total scene casters). Sizes the per-pixel shadow-visibility buffer to `K`
    /// layers; the j-th shadowed light in a pixel's froxel, in froxel-list
    /// order, writes layer `j`. Overflow (>K shadowed lights over one pixel) is
    /// clamped + logged. Default 4.
    pub max_shadow_casters_per_pixel: u32,
    // NOTE (decision #2): world position is NEVER materialized — the slim shader
    // always reconstructs it from depth (`get_standard_coordinates`). The former
    // `reconstruct_world_pos` tunable was therefore obsolete and removed (Stage 6
    // cleanup).
    /// SSCS shader-variant inputs, mirrored from `ShadowsConfig` (kept in sync by
    /// `AwsmRenderer::set_shadows_config`). They live here — not read from the
    /// shadow uniform — because both drive the shadow module's COMPILE-TIME
    /// template: `sscs_enabled` folds into the `apply_sscs` capability gate
    /// (`sscs_available`) so a disabled config emits zero SSCS code, and
    /// `sscs_step_count` is baked as the ray-march loop bound (unroll-friendly,
    /// no per-fragment counter). `PrepPassConfig` is already the shadow-shader
    /// config threaded to every shadow-consuming pipeline build (opaque, prep,
    /// edge-resolve), so co-locating them here reaches all cache-key sites
    /// without new plumbing. Changing either re-keys + recompiles those pipelines
    /// (via `mark_variants_dirty` + `commit_load`); the SSCS *scalar* tuning
    /// params stay live uniforms in `ShadowsConfig` / `ShadowGlobals`.
    pub sscs_enabled: bool,
    pub sscs_step_count: u32,
    /// `ShadowsConfig::denoise`, mirrored here (kept in sync by
    /// `AwsmRenderer::set_shadows_config`) because it gates which prep
    /// pipelines exist at all: the `cs_blur_h`/`cs_blur_v` pair is only
    /// compiled while denoise is on. A runtime enable flags the same
    /// "re-ensure on next commit" path the SSCS fields use; until that runs,
    /// `render_blur` warn-skips.
    pub denoise: bool,
    /// `ShadowsConfig::denoise_radius`, mirrored for the same reason as
    /// `denoise`: it is baked into the blur shader (kernel width + shared-memory
    /// tile size), so it is part of the blur's cache key and a change re-keys
    /// the pair on the next config-ensure.
    pub denoise_radius: u32,
    /// `ShadowsConfig::mask_resolution == Half`, mirrored (kept in sync by
    /// `AwsmRenderer::set_shadows_config` and the builder): it selects the
    /// prep shader variant and adds the half-resolution shadow pass, so it is
    /// part of the prep cache keys.
    pub shadow_mask_half: bool,
}

impl Default for PrepPassConfig {
    fn default() -> Self {
        Self {
            max_shadow_casters_per_pixel: 4,
            // Match `ShadowsConfig::default()` (SSCS off; 16-step march;
            // denoise on) so the initial pipeline build and the shadow config
            // agree before any `set_shadows_config` sync runs.
            sscs_enabled: false,
            sscs_step_count: 16,
            denoise: true,
            denoise_radius: crate::shadows::ShadowsConfig::DENOISE_RADIUS_DEFAULT,
            shadow_mask_half: false,
        }
    }
}

impl PrepPassConfig {
    /// Hard ceiling for `K` (per-pixel shadow-caster layers). Keeps the
    /// shadow-visibility buffer's VRAM/bandwidth bounded; values above this are
    /// clamped at build time. 16 layers @4K ≈ 133 MB R8 — already generous.
    pub const MAX_SHADOW_CASTERS_PER_PIXEL_CEILING: u32 = 16;

    /// Clamp `max_shadow_casters_per_pixel` into `1..=CEILING`.
    pub fn clamped_k(&self) -> u32 {
        self.max_shadow_casters_per_pixel
            .clamp(1, Self::MAX_SHADOW_CASTERS_PER_PIXEL_CEILING)
    }

    /// Number of `Rgba8unorm` array layers for the shadow-visibility buffer
    /// (Stage 3): 4 shadow slots are packed per texel (one per channel), so the
    /// layer count is `ceil(K / 4)`. Slot `j` → layer `j / 4`, channel `j % 4`.
    /// Packing keeps the buffer at 4 bytes/px for the default K=4 (vs an
    /// `R32float` K-array's 4·K bytes/px), preserving decision #2's 4K-bandwidth
    /// safety. `R8unorm` storage is avoided (it needs the optional
    /// `r8unorm-storage` WebGPU feature; `Rgba8unorm` is core-guaranteed).
    pub fn shadow_visibility_layers(&self) -> u32 {
        self.clamped_k().div_ceil(4)
    }

    /// `denoise_radius` clamped into the supported range.
    pub fn clamped_denoise_radius(&self) -> u32 {
        self.denoise_radius.clamp(
            crate::shadows::ShadowsConfig::DENOISE_RADIUS_MIN,
            crate::shadows::ShadowsConfig::DENOISE_RADIUS_MAX,
        )
    }
}

#[cfg(test)]
mod prep_sets_tests {
    use super::*;

    #[test]
    fn there_is_a_layer_for_each_set_and_no_more() {
        let mut sets = PrepSets::default();
        assert_eq!(sets.uv_extent((800, 600)), (800, 600, 1));
        assert_eq!(sets.color_extent((800, 600)), (1, 1, 1));
        sets.include(1, 1);
        assert_eq!(sets.uv_extent((800, 600)), (800, 600, 1));
        assert_eq!(sets.color_extent((800, 600)), (800, 600, 1));
        sets.include(3, 0);
        assert_eq!(sets, PrepSets { uv: 3, color: 1 });
        // More than the prep pass writes: the last layer stands in.
        sets.include(7, 5);
        assert_eq!(sets.uv_extent((8, 6)), (8, 6, MAX_PREP_UV_SETS));
        assert_eq!(sets.color_extent((8, 6)), (8, 6, MAX_PREP_COLOR_SETS));
    }

    #[test]
    fn textures_are_replaced_only_when_a_layer_is_missing() {
        let made = PrepSets { uv: 2, color: 1 };
        for (uv, color, enough) in [(1, 0, true), (2, 1, true), (3, 0, false), (0, 2, false)] {
            assert_eq!(made.covers(PrepSets { uv, color }), enough);
        }
    }
}
