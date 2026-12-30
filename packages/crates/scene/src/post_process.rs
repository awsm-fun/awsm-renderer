//! Renderer-wide post-processing settings serialized into the project +
//! player bundle.
//!
//! Mirrors the runtime `awsm_renderer::post_process::PostProcessing` (the
//! schema stays renderer-independent, like [`crate::shadows::ShadowsConfig`]).
//! The editor renders it in the Settings drawer's Post-processing section and
//! syncs it live via `settings_sync`; the player applies it at scene load in
//! `scene-loader::populate_awsm_scene` via `AwsmRenderer::set_post_processing`.
//!
//! Every field has a `#[serde(default)]` initialiser matching the RENDERER
//! defaults, so projects authored before the schema gained a `post_process`
//! block round-trip cleanly and apply as a no-op.
//!
//! Depth of field's focus distance / aperture are PER-CAMERA renderer state
//! (`CameraMatrices`), not part of this global block — `dof` here only gates
//! the effect pass. Per-camera focus knobs are a follow-on.

use crate::assets::AssetId;

/// Mirrors `awsm_renderer::post_process::PostProcessing`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct PostProcessConfig {
    /// Tonemapping operator applied in the display pass.
    #[serde(default)]
    pub tonemapping: ToneMappingConfig,
    /// Bloom (bright-pass blur composited pre-tonemap). Toggling recompiles
    /// the effects pipelines.
    #[serde(default)]
    pub bloom: bool,
    /// Depth of field. Uses the active camera's `focus_distance` / `aperture`.
    /// Toggling recompiles the effects pipelines.
    #[serde(default)]
    pub dof: bool,
    /// Pre-tonemap scene exposure in EV (stops). 0 = unity, +1 = 2× brighter,
    /// -1 = half. Live uniform (no recompile).
    #[serde(default)]
    pub exposure: f32,
    /// Bloom bright-pass threshold in pre-exposure HDR luminance — pixels
    /// brighter than this glow. Live uniform (no recompile).
    #[serde(default = "default_bloom_threshold")]
    pub bloom_threshold: f32,
    /// Bloom soft-knee width below the threshold (smooth fade-in). Live uniform.
    #[serde(default = "default_bloom_knee")]
    pub bloom_knee: f32,
    /// Bloom mix strength over the scene. Live uniform.
    #[serde(default = "default_bloom_intensity")]
    pub bloom_intensity: f32,
    /// Bloom scatter — biases the glow toward wider/softer mips. Live uniform.
    #[serde(default = "default_bloom_scatter")]
    pub bloom_scatter: f32,
    /// Screen-space reflections. Nested so it round-trips through
    /// project.toml ⇄ scene.toml automatically; off by default (zero cost).
    #[serde(default)]
    pub ssr: SsrConfig,
    /// Atmospheric haze. Nested like [`SsrConfig`]; off by default (the fog
    /// term isn't even compiled into the effects shader).
    #[serde(default)]
    pub atmosphere: AtmosphereConfig,
    /// Colour grade of the finished picture (nested block). `enabled` is
    /// structural, the rest is live. Scenes without it look as they did.
    #[serde(default)]
    pub grade: ColorGradeConfig,
    /// The anti-aliasing the scene is meant to be seen with. Saved with the
    /// project and carried in the bundle, so the look the author judged the
    /// scene by is the one a player starts with; a host is free to override it
    /// after load (a quality setting, a low-end device).
    #[serde(default)]
    pub anti_aliasing: AntiAliasingConfig,
    /// How blended surfaces that cover each other are combined. Changing it
    /// compiles their shaders.
    #[serde(default, deserialize_with = "lenient_option")]
    pub transparency: TransparencyConfig,
}

/// Authored anti-aliasing choice. Nested in [`PostProcessConfig`].
///
/// Three modes: MSAA (optionally with SMAA on top, as before TAA existed),
/// SMAA alone, or TAA. `taa: Some(..)` selects TAA and takes precedence: the
/// loader then ignores `msaa` / `smaa` (the renderer rejects TAA combined
/// with either), and the editor saves them `false` alongside it. A file
/// without a `taa` field loads exactly as before.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct AntiAliasingConfig {
    /// 4× multisampling. On by default (the renderer's own default).
    #[serde(default = "default_true")]
    pub msaa: bool,
    /// SMAA post-process anti-aliasing. Off by default; independent of MSAA.
    #[serde(default)]
    pub smaa: bool,
    /// Temporal anti-aliasing (and temporal upscaling below render scale 1).
    /// `None` (absent from the file) = not TAA. (No `skip_serializing_if`:
    /// the editor's bitcode project format cannot skip fields; TOML omits a
    /// `None` on its own, so scene files stay unchanged.)
    #[serde(default)]
    pub taa: Option<TaaSettings>,
}

impl Default for AntiAliasingConfig {
    fn default() -> Self {
        Self {
            msaa: true,
            smaa: false,
            taa: None,
        }
    }
}

/// Authored TAA settings. Mirrors `awsm_renderer::taa::TaaConfig` (the schema
/// stays renderer-independent); every field defaults to the renderer's
/// shipped value, so a file may carry only what it changes.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TaaSettings {
    /// Render size / output size, 0.5..=1.0. 1.0 = TAA at native resolution;
    /// below it the scene renders smaller and TAA reconstructs the output
    /// (presets: Quality 0.67, Balanced 0.58, Performance 0.5).
    pub render_scale: f32,
    /// Sharpening strength after the resolve (0 = off).
    pub sharpen: f32,
    /// Which tests decide that a pixel's history no longer belongs to it
    /// (`"depth"` | `"depth_and_motion"` | `"depth_motion_and_id"`). Each
    /// level costs more than the one before; changing it rebuilds the TAA
    /// pass and restarts history. Costs and the recommendation: docs/TAA.md.
    #[serde(deserialize_with = "lenient_option")]
    pub disocclusion: TaaDisocclusionSetting,
    /// What bloom reads under TAA (`"stabilized"` | `"current_frame"` |
    /// `"resolved"`): this frame's HDR render keeps the glow of thin and
    /// small very bright sources, and stabilised (the default) that glow
    /// also holds still in a still image; the resolved image loses most of
    /// it. See docs/TAA.md.
    #[serde(deserialize_with = "lenient_option")]
    pub bloom_source: TaaBloomSourceSetting,
    /// Where depth of field runs under TAA (`"before_resolve"` |
    /// `"after_resolve"`), while DoF is on: on this frame's HDR render before
    /// the resolve (the default: bright out-of-focus highlights keep their
    /// energy), or on the resolved image. See docs/TAA.md.
    #[serde(deserialize_with = "lenient_option")]
    pub dof_order: TaaDofOrderSetting,
    /// Resolve tuning. Default = the shipped tuning.
    pub tuning: TaaTuningSettings,
}

impl Default for TaaSettings {
    fn default() -> Self {
        Self {
            render_scale: 1.0,
            sharpen: 0.0,
            disocclusion: TaaDisocclusionSetting::default(),
            bloom_source: TaaBloomSourceSetting::default(),
            dof_order: TaaDofOrderSetting::default(),
            tuning: TaaTuningSettings::default(),
        }
    }
}

/// Where depth of field runs while TAA is on. Mirrors
/// `awsm_renderer::taa::TaaDofOrder` (same default; a scene-loader test pins
/// the two together). With DoF on, a change recompiles the effects pass and
/// builds or drops the pre-resolve DoF pass (no history reset); with DoF
/// off it changes nothing.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum TaaDofOrderSetting {
    /// On this frame's HDR render, at render size, before the resolve: the
    /// out-of-focus discs of small bright sources keep their energy, slight
    /// defocus is steadier and the blur costs less. One extra render-size
    /// target. A transparent-pipeline HUD stays sharp. The default.
    #[default]
    BeforeResolve,
    /// On the resolved image, at output size, as with no AA or MSAA. Small
    /// very bright sources out of focus come out dimmer than without TAA,
    /// and slight defocus flickers more.
    AfterResolve,
}

impl TaaDofOrderSetting {
    /// Both orders.
    pub const ALL: [TaaDofOrderSetting; 2] = [Self::BeforeResolve, Self::AfterResolve];

    /// The schema / wire name (`"before_resolve"`, `"after_resolve"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AfterResolve => "after_resolve",
            Self::BeforeResolve => "before_resolve",
        }
    }

    /// The order with that schema / wire name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == name)
    }
}

/// An option that has a schema / wire name.
pub trait NamedOption: Sized + Default {
    /// The option with that name, if this version knows it.
    fn from_option_name(name: &str) -> Option<Self>;
    /// What the option is, for the warning.
    const WHAT: &'static str;
}

/// Deserialises a [`NamedOption`] field, and in a text format (`scene.toml`,
/// JSON) takes a name this version does not know as the default, with a
/// warning: a file written by a newer version that added an option still
/// loads. Binary formats (the editor's bitcode project) hold a variant index
/// and are read as derived.
fn lenient_option<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: NamedOption + serde::Deserialize<'de>,
{
    if !deserializer.is_human_readable() {
        return T::deserialize(deserializer);
    }
    let name = <String as serde::Deserialize>::deserialize(deserializer)?;
    Ok(T::from_option_name(&name).unwrap_or_else(|| {
        tracing::warn!(
            "scene: unknown {} \"{name}\" (written by a newer version?); using the default",
            T::WHAT
        );
        T::default()
    }))
}

impl NamedOption for TaaBloomSourceSetting {
    fn from_option_name(name: &str) -> Option<Self> {
        Self::from_name(name)
    }
    const WHAT: &'static str = "anti_aliasing.taa.bloom_source";
}

impl NamedOption for TaaDisocclusionSetting {
    fn from_option_name(name: &str) -> Option<Self> {
        Self::from_name(name)
    }
    const WHAT: &'static str = "anti_aliasing.taa.disocclusion";
}

impl NamedOption for TaaDofOrderSetting {
    fn from_option_name(name: &str) -> Option<Self> {
        Self::from_name(name)
    }
    const WHAT: &'static str = "anti_aliasing.taa.dof_order";
}

/// What bloom reads while TAA is on. Mirrors
/// `awsm_renderer::taa::TaaBloomSource` (same default; a scene-loader test
/// pins the two together). Live: no recompile, no history reset.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum TaaBloomSourceSetting {
    // Variant ORDER is the editor project's binary format (bitcode writes a
    // variant by its index): `CurrentFrame` is 0 and `Resolved` 1 in every
    // project saved by 0.46. New variants go last.
    /// This frame's HDR render as it is, as with no AA or MSAA: thin and
    /// small very bright sources keep their glow, but around a source
    /// thinner than a pixel it changes with every jitter phase, which shows
    /// as shimmer in a still image.
    CurrentFrame,
    /// The resolved image: thin and small very bright sources lose most of
    /// their glow.
    Resolved,
    /// This frame's HDR render, blended over time where the image holds
    /// still: thin and small very bright sources keep their glow, and it
    /// does not shimmer in a still image. The default.
    #[default]
    Stabilized,
}

impl TaaBloomSourceSetting {
    /// Every source, the default first.
    pub const ALL: [TaaBloomSourceSetting; 3] =
        [Self::Stabilized, Self::CurrentFrame, Self::Resolved];

    /// The schema / wire name (`"stabilized"`, `"current_frame"`,
    /// `"resolved"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stabilized => "stabilized",
            Self::CurrentFrame => "current_frame",
            Self::Resolved => "resolved",
        }
    }

    /// The source with that schema / wire name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == name)
    }
}

/// How the TAA resolve detects disocclusion: when a pixel's history shows a
/// surface other than the one now at that pixel and must be dropped.
/// Mirrors `awsm_renderer::taa::TaaDisocclusion` variant for variant (same
/// default; a scene-loader test pins the two together). Structural: a change
/// rebuilds the TAA pass and restarts history.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum TaaDisocclusionSetting {
    /// Depth only: this frame's surface against last frame's depth (keeps
    /// last frame's depth, 4 B per render pixel). The cheapest level; misses
    /// the contact line under a moving object, where the two depths touch.
    Depth,
    /// Depth, plus last frame's motion where depth cannot tell two surfaces
    /// apart (adds a copy of last frame's motion vectors, 4 B per render
    /// pixel, 8 on the fallback path). Catches the contact line under an
    /// object moving over a static surface.
    DepthAndMotion,
    /// Depth and motion, plus last frame's object id (adds a copy of the
    /// visibility target, 8 B per render pixel): a different object at a
    /// pixel last frame drops its history, also on a moving surface and
    /// wherever two objects touch in depth. The recommended level.
    #[default]
    DepthMotionAndId,
}

impl TaaDisocclusionSetting {
    /// Every level, cheapest first.
    pub const ALL: [TaaDisocclusionSetting; 3] =
        [Self::Depth, Self::DepthAndMotion, Self::DepthMotionAndId];

    /// The schema / wire name (`"depth"`, `"depth_and_motion"`,
    /// `"depth_motion_and_id"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Depth => "depth",
            Self::DepthAndMotion => "depth_and_motion",
            Self::DepthMotionAndId => "depth_motion_and_id",
        }
    }

    /// The level with that schema / wire name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == name)
    }
}

/// TAA resolve tuning. Mirrors `awsm_renderer::taa::TaaTuning` field for
/// field (same defaults; a scene-loader test pins the two together). Every
/// value is a live uniform: changing one never recompiles or resets history.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TaaTuningSettings {
    /// Variance-clip half-width (standard deviations) when still.
    pub gamma_still: f32,
    /// Variance-clip half-width when moving.
    pub gamma_moving: f32,
    /// Speed (output px / frame) at which the clip box reaches `gamma_moving`.
    pub gamma_moving_speed: f32,
    /// Relative depth slack of the disocclusion test.
    pub disocclusion_threshold: f32,
    /// History-length cap at native resolution.
    pub max_history_native: f32,
    /// History-length cap when upscaling.
    pub max_history_upscaling: f32,
    /// Minimum current-frame weight at `motion_alpha_speed` px / frame.
    pub motion_alpha: f32,
    /// Speed (output px / frame) at which `motion_alpha` is reached.
    pub motion_alpha_speed: f32,
    /// Reactive value written by transparents per unit of alpha.
    pub reactive_transparent: f32,
    /// Reactive value for materials flagged `temporal: reactive`.
    pub reactive_material: f32,
    /// Reactive value on every pixel a particle emitter covers (particles are
    /// fully reactive by default: they move and change too fast for history).
    pub reactive_particles: f32,
    /// Reactive value written by lines per unit of alpha (lines have no
    /// motion vectors; raise it to 1.0 when lines are animated).
    pub reactive_lines: f32,
    /// Extra reactivity from SSR reflectivity.
    pub reactive_ssr: f32,
    /// Added to `log2(render_scale)` for the texture LOD bias.
    pub mip_bias_extra: f32,
    /// History-length cap for a pixel moving at `max_history_moving_speed`
    /// or faster (a short memory keeps resampling blur from building up).
    pub max_history_moving: f32,
    /// Speed (output px / frame) at which the cap has dropped from the still
    /// value to `max_history_moving`.
    pub max_history_moving_speed: f32,
    /// Minimum current-frame weight on a motion boundary (a 3×3 holding
    /// surfaces that move differently, e.g. a moving silhouette).
    pub motion_edge_alpha: f32,
    /// Relative speed (output px / frame) between the nearest and farthest
    /// surface of the 3×3 at which `motion_edge_alpha` is reached.
    pub motion_edge_speed: f32,
    /// At the `depth_motion_and_id` disocclusion level: current-frame weight
    /// of a pixel whose history held an object now absent from its 3×3 (a
    /// resting edge released by a sub-pixel move). 0 = off; 1.0 removes that
    /// last ghost at some still-image flicker on thin wires.
    pub edge_release: f32,
    /// Current-frame weight on every pixel of a mesh in its first rendered
    /// frame (inserted, or shown again after being hidden): a new object
    /// starts from a history of itself, not of what was behind it. 1.0
    /// (default); 0 = off.
    pub reactive_new_objects: f32,
    /// Current-frame weight per unit of clip amount, and the share of the
    /// history's length a clip takes away. 1.0 (default); ~0.3 lets moving,
    /// turning surfaces accumulate (a flat surface's tiny clip box reads any
    /// shading change as a full clip).
    pub clip_alpha: f32,
    /// How far a pixel whose history is rejected displays a softer
    /// reconstruction of the current frame (0 = off, default; 1 = fully at
    /// alpha 1). Removes the blocky single-frame upsample on moving
    /// silhouettes when upscaling; the stored history stays sharp.
    pub reject_soften: f32,
    /// Current-frame weight of a pixel beside a moving silhouette (on the
    /// side of what is behind it) whose own surface was covered last frame.
    /// 1.0 (default): rejected, as before. Below 1 it keeps the silhouette's
    /// accumulated edge (smoother moving outlines on rigid objects; trails
    /// on skinned or deforming ones); 0 leaves its weight to
    /// `motion_edge_alpha`.
    pub motion_ring_alpha: f32,
}

impl Default for TaaTuningSettings {
    fn default() -> Self {
        Self {
            gamma_still: 1.25,
            gamma_moving: 0.75,
            gamma_moving_speed: 2.0,
            disocclusion_threshold: 0.05,
            max_history_native: 16.0,
            max_history_upscaling: 64.0,
            motion_alpha: 0.2,
            motion_alpha_speed: 8.0,
            reactive_transparent: 0.3,
            reactive_material: 0.2,
            reactive_particles: 1.0,
            reactive_lines: 0.3,
            reactive_ssr: 0.0,
            mip_bias_extra: 0.0,
            max_history_moving: 1.0,
            max_history_moving_speed: 1.0,
            motion_edge_alpha: 1.0,
            motion_edge_speed: 0.5,
            edge_release: 0.0,
            reactive_new_objects: 1.0,
            clip_alpha: 1.0,
            reject_soften: 0.0,
            motion_ring_alpha: 1.0,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_bloom_threshold() -> f32 {
    1.0
}
fn default_bloom_knee() -> f32 {
    0.5
}
fn default_bloom_intensity() -> f32 {
    1.0
}
fn default_bloom_scatter() -> f32 {
    1.0
}

impl Default for PostProcessConfig {
    fn default() -> Self {
        Self {
            tonemapping: ToneMappingConfig::default(),
            bloom: false,
            dof: false,
            exposure: 0.0,
            bloom_threshold: default_bloom_threshold(),
            bloom_knee: default_bloom_knee(),
            bloom_intensity: default_bloom_intensity(),
            bloom_scatter: default_bloom_scatter(),
            ssr: SsrConfig::default(),
            atmosphere: AtmosphereConfig::default(),
            grade: ColorGradeConfig::default(),
            anti_aliasing: AntiAliasingConfig::default(),
            transparency: TransparencyConfig::default(),
        }
    }
}

/// Colour grade of the finished picture. Nested in [`PostProcessConfig`].
///
/// On the tonemapped, sRGB-encoded colour, in this order: an ASC CDL as grading
/// tools export it (`(in * slope + offset) ^ power` per channel, then
/// saturation), a 3D LUT, WGSL of your own, a vignette. While it is on, the
/// picture is also dithered against banding.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ColorGradeConfig {
    /// STRUCTURAL: off compiles nothing.
    #[serde(default)]
    pub enabled: bool,
    /// Gain per channel: moves the highlights most. `1` is neutral. Live.
    #[serde(default = "default_grade_ones")]
    pub slope: [f32; 3],
    /// Added per channel: moves the shadows most. `0` is neutral. Live.
    #[serde(default)]
    pub offset: [f32; 3],
    /// Exponent per channel: above `1` darkens the midtones, below `1` lifts
    /// them. Must be above `0`. Live.
    #[serde(default = "default_grade_ones")]
    pub power: [f32; 3],
    /// `1` is neutral, `0` greyscale. Live.
    #[serde(default = "default_grade_saturation")]
    pub saturation: f32,
    /// How much darker the corners are: `0` none, `1` black. Live.
    #[serde(default)]
    pub vignette: f32,
    /// A 3D LUT for a display-referred picture (sRGB in, sRGB out): the asset
    /// whose `.cube` file is at [`color_lut_path`](crate::color_lut_path).
    /// STRUCTURAL: without one no texture is made. (No `skip_serializing_if`,
    /// like [`AntiAliasingConfig::taa`].)
    #[serde(default)]
    pub lut: Option<AssetId>,
    /// How much of the LUT is used: `0` nothing, `1` all of it. Live.
    #[serde(default = "default_grade_lut_strength")]
    pub lut_strength: f32,
    /// WGSL that defines `fn custom_grade(input: GradeInput) -> vec3<f32>`; see
    /// `docs/dynamic-materials/contract-grade.md`. STRUCTURAL: without it
    /// nothing is compiled.
    #[serde(default)]
    pub shader: Option<String>,
    /// Numbers for the shader: `input.params[0]` is the first four of them,
    /// `input.params[1]` the others. Live.
    #[serde(default)]
    pub params: [f32; 8],
}

impl ColorGradeConfig {
    /// The LUT, if the grade is on and has one. Only then does a bundle carry
    /// its file, and a player fetch it.
    pub fn active_lut(&self) -> Option<AssetId> {
        self.lut.filter(|_| self.enabled)
    }
}

fn default_grade_ones() -> [f32; 3] {
    [1.0; 3]
}
fn default_grade_saturation() -> f32 {
    1.0
}
fn default_grade_lut_strength() -> f32 {
    1.0
}

impl Default for ColorGradeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            slope: default_grade_ones(),
            offset: [0.0; 3],
            power: default_grade_ones(),
            saturation: default_grade_saturation(),
            vignette: 0.0,
            lut: None,
            lut_strength: default_grade_lut_strength(),
            shader: None,
            params: [0.0; 8],
        }
    }
}

/// Atmospheric haze configuration. Nested in [`PostProcessConfig`].
///
/// A stylized exponential medium — not a physically-derived Rayleigh/Mie sky.
/// Distant geometry fades toward [`color`](Self::color) at a rate set by
/// [`density`](Self::density), optionally thinning with height so a scene can
/// have haze pooling low and clear air above it.
///
/// How the medium is integrated is [`mode`](Self::mode) — a three-way choice,
/// **not** an on/off plus a style flag, because the volumetric path REPLACES
/// the analytic one rather than adding to it (same air; running both would
/// extinguish it twice). `mode` and
/// [`volumetric_temporal`](Self::volumetric_temporal) are the **structural**
/// fields; everything else is a live uniform.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct AtmosphereConfig {
    /// Off / analytic fog / froxel volumetrics. STRUCTURAL — `Off` compiles no
    /// haze term at all.
    #[serde(default)]
    pub mode: AtmosphereMode,
    /// Linear radiance of fully-saturated haze — what an infinitely distant
    /// surface fades to. Live uniform.
    #[serde(default = "default_atmosphere_color")]
    pub color: [f32; 3],
    /// Extinction per meter; the 1/e distance is `1 / density`. Live uniform.
    #[serde(default = "default_atmosphere_density")]
    pub density: f32,
    /// World Y at which density is full. Live uniform.
    #[serde(default)]
    pub base_height: f32,
    /// Exponential thinning per meter above `base_height`. `0` = uniform
    /// medium (no height falloff at all). Live uniform.
    #[serde(default = "default_atmosphere_height_falloff")]
    pub height_falloff: f32,
    /// Henyey-Greenstein phase anisotropy: `0` isotropic, `> 0` forward
    /// scattering (bright halo around a light you look toward), `< 0` back
    /// scattering. Live uniform; only read on the volumetric path.
    #[serde(default = "default_scattering_anisotropy")]
    pub scattering_anisotropy: f32,
    /// How far the froxel volume extends, in meters. The light-culling grid
    /// this volume borrows its slicing from runs to ~10 km so it can bin
    /// distant lights — marching a 32-slice volume over THAT range gives
    /// kilometre-thick far slices that saturate to solid haze and wash the
    /// whole frame out. So the volume gets its own, much nearer far plane and
    /// simply doesn't simulate the medium past it. Live uniform; volumetric
    /// mode only.
    #[serde(default = "default_volumetric_distance")]
    pub volumetric_distance: f32,
    /// Temporally reproject + blend the froxel volume across frames. The volume
    /// is heavily undersampled, so this is what turns banding into smooth haze
    /// — at the cost of ghosting behind fast movers. STRUCTURAL; only
    /// meaningful in [`AtmosphereMode::Volumetric`].
    #[serde(default)]
    pub volumetric_temporal: bool,
}

fn default_atmosphere_color() -> [f32; 3] {
    [0.5, 0.6, 0.7]
}
fn default_atmosphere_density() -> f32 {
    0.02
}
fn default_atmosphere_height_falloff() -> f32 {
    0.0
}
fn default_volumetric_distance() -> f32 {
    // ~80 m covers an arena or a club interior, which is what beams are for.
    // Every engine ships a knob like this (Unreal's default is 60 m).
    80.0
}
fn default_scattering_anisotropy() -> f32 {
    // Mild forward scatter. Real haze and smoke are strongly forward-scattering,
    // and it's what makes a beam pointed toward the camera flare instead of
    // reading as a flat grey cone.
    0.3
}

/// How atmospheric haze is integrated. Mirrors the renderer's
/// `AtmospherePhase`; a three-way type so the meaningless fourth state of
/// "volumetric but disabled" can't be spelled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum AtmosphereMode {
    /// No haze. The term isn't compiled into the effects shader at all, so
    /// pre-atmosphere projects round-trip and cost nothing.
    #[default]
    Off,
    /// Closed-form fog along the view ray: cheap aerial perspective, and the
    /// right choice for most scenes. No light shafts — it never asks which
    /// lights reach a point in the air.
    Fog,
    /// Froxel scattering volume with per-light in-scatter: beams, shafts, a
    /// pool of lit haze under a fixture. Substantially more expensive; wants
    /// [`AtmosphereConfig::volumetric_temporal`] to look smooth.
    Volumetric,
}

impl Default for AtmosphereConfig {
    fn default() -> Self {
        Self {
            mode: AtmosphereMode::Off,
            color: default_atmosphere_color(),
            density: default_atmosphere_density(),
            base_height: 0.0,
            height_falloff: default_atmosphere_height_falloff(),
            scattering_anisotropy: default_scattering_anisotropy(),
            volumetric_distance: default_volumetric_distance(),
            volumetric_temporal: false,
        }
    }
}

/// Screen-space reflections configuration. Nested in [`PostProcessConfig`].
///
/// SSR reflects the actual on-screen (opaque) geometry off glossy surfaces,
/// falling back to IBL specular where a ray misses. Reflectance is
/// **material-owned** (each material writes a `{mask, spread, tint}` descriptor
/// into its shading output) — this config only carries the global/pass-level
/// knobs, never a per-material "roughness".
///
/// `enabled = false` (the default) records no pass and allocates no targets, so
/// pre-SSR projects round-trip and cost nothing.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SsrConfig {
    /// Master toggle. `false` ⇒ SSR pass not recorded, targets not allocated.
    #[serde(default)]
    pub enabled: bool,
    /// How strongly the traced scene replaces the environment in a reflection
    /// (~0..2): 0 leaves the environment, 1 is what is there. Live uniform.
    #[serde(default = "default_ssr_intensity")]
    pub intensity: f32,
    /// Maximum ray length in world units. Live uniform.
    #[serde(default = "default_ssr_max_distance")]
    pub max_distance: f32,
    /// View-space depth band (world units) a ray must cross to register a hit —
    /// prevents reflecting through thin geometry. Live uniform.
    #[serde(default = "default_ssr_thickness")]
    pub thickness: f32,
    /// Linear-march step budget (the fallback trace / short rays). Live uniform.
    #[serde(default = "default_ssr_max_steps")]
    pub max_steps: u32,
    /// Don't trace above this reflection spread (0 mirror … 1 diffuse): such a
    /// pixel reflects the environment. From 0.6 nothing is traced. Live uniform.
    #[serde(default = "default_ssr_spread_cutoff")]
    pub spread_cutoff: f32,
    /// Screen-border fade width (0..1) hiding the screen-space seam. Live uniform.
    #[serde(default = "default_ssr_edge_fade")]
    pub edge_fade: f32,
    /// Trace resolution scale: 0.5 = half-res + upsample, 1.0 = full. Structural
    /// (selects a compiled variant → recompiles).
    #[serde(default = "default_ssr_resolution_scale")]
    pub resolution_scale: f32,
    /// Temporal accumulation (reproject + neighbourhood-clamp). Structural
    /// (recompiles). Off until the temporal milestone lands.
    #[serde(default)]
    pub temporal: bool,
    /// History blend weight (0..1) when `temporal` is on. Live uniform.
    #[serde(default = "default_ssr_temporal_weight")]
    pub temporal_weight: f32,
    /// Debug visualization (0 off, 1 confidence, 2 travel, 3 source,
    /// 4 traversal steps). DEV-ONLY and transient — never persisted.
    #[serde(skip)]
    pub debug: u32,
    /// Software-BVH reflections: real off-screen hits replace the probe/env
    /// fallback for SSR misses on near-mirror pixels. Structural
    /// (recompiles + builds the bvh_trace pass). A HIGH-END tier — default
    /// off; persisted like `temporal`.
    #[serde(default)]
    pub bvh_reflections: bool,
}

fn default_ssr_intensity() -> f32 {
    1.0
}
fn default_ssr_max_distance() -> f32 {
    100.0
}
fn default_ssr_thickness() -> f32 {
    1.0
}
fn default_ssr_max_steps() -> u32 {
    96
}
fn default_ssr_spread_cutoff() -> f32 {
    0.6
}
fn default_ssr_edge_fade() -> f32 {
    // 0.04, matching the RENDERER default (renderer/src/post_process.rs) —
    // these diverged when the "reclaim the periphery" retune changed only
    // the renderer side, so every authored scene silently pinned the old
    // 0.1 dead-band and the tuned default never shipped.
    0.04
}
fn default_ssr_resolution_scale() -> f32 {
    0.5
}
fn default_ssr_temporal_weight() -> f32 {
    0.9
}

impl Default for SsrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            intensity: default_ssr_intensity(),
            max_distance: default_ssr_max_distance(),
            thickness: default_ssr_thickness(),
            max_steps: default_ssr_max_steps(),
            spread_cutoff: default_ssr_spread_cutoff(),
            edge_fade: default_ssr_edge_fade(),
            resolution_scale: default_ssr_resolution_scale(),
            temporal: false,
            temporal_weight: default_ssr_temporal_weight(),
            debug: 0,
            bvh_reflections: false,
        }
    }
}

/// Mirrors `awsm_renderer::post_process::ToneMapping`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ToneMappingConfig {
    /// No tonemapping (linear → output). HDR values clip.
    None,
    /// The Khronos PBR-neutral operator — the renderer default.
    #[default]
    KhronosNeutralPbr,
    /// ACES filmic.
    Aces,
}

/// Mirrors `awsm_renderer::transparency::Transparency`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum TransparencyConfig {
    /// Whole meshes, back to front. Exact unless they overlap in depth.
    #[default]
    Sorted,
    /// Weighted blended order-independent transparency: no order, so meshes may
    /// intersect and nothing jumps, but strongly covering layers mix instead of
    /// hiding one another.
    WeightedBlended,
}

impl TransparencyConfig {
    /// Every mode, for a picker.
    pub const ALL: [Self; 2] = [Self::Sorted, Self::WeightedBlended];

    /// The schema / wire name (serde snake_case).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sorted => "sorted",
            Self::WeightedBlended => "weighted_blended",
        }
    }

    /// The mode with this name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == name)
    }
}

impl NamedOption for TransparencyConfig {
    fn from_option_name(name: &str) -> Option<Self> {
        Self::from_name(name)
    }
    const WHAT: &'static str = "transparency";
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file without the field is sorted, a mode of a newer version too, and
    /// the names are the ones serde writes.
    #[test]
    fn transparency_round_trips_and_is_sorted_without_the_field() {
        let read = |text: &str| {
            toml::from_str::<PostProcessConfig>(text)
                .unwrap()
                .transparency
        };
        assert_eq!(read("bloom = true"), TransparencyConfig::Sorted);
        assert_eq!(read("transparency = \"exact\""), TransparencyConfig::Sorted);
        for mode in TransparencyConfig::ALL {
            let written = toml::to_string(&PostProcessConfig {
                transparency: mode,
                ..Default::default()
            })
            .unwrap();
            assert!(written.contains(&format!("transparency = \"{}\"", mode.as_str())));
            assert_eq!(read(&written), mode);
        }
    }

    /// A `[post_process]` block authored before atmosphere existed must parse
    /// with haze OFF and the renderer defaults on every other field — the
    /// "pre-atmosphere projects round-trip and cost nothing" claim in
    /// [`AtmosphereConfig`]'s docs, held to by a test rather than by hope.
    #[test]
    fn pre_atmosphere_post_process_parses_with_haze_off() {
        let toml_src = r#"
bloom = true
exposure = 1.5
"#;
        let parsed: PostProcessConfig = toml::from_str(toml_src).unwrap();
        assert!(parsed.bloom);
        assert_eq!(parsed.atmosphere, AtmosphereConfig::default());
        assert_eq!(parsed.atmosphere.mode, AtmosphereMode::Off);
    }

    /// `mode` is the on-disk tag for the haze integration, so these names are a
    /// persistence contract exactly like `LightParamKind`'s: rename a variant
    /// and every scene that authored it silently reverts to clear air on the
    /// next load rather than failing loudly.
    #[test]
    fn atmosphere_mode_wire_names_are_stable() {
        for (mode, wire) in [
            (AtmosphereMode::Off, "\"off\""),
            (AtmosphereMode::Fog, "\"fog\""),
            (AtmosphereMode::Volumetric, "\"volumetric\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<AtmosphereMode>(wire).unwrap(),
                mode,
                "{wire} must parse back to the variant that wrote it"
            );
        }
    }

    /// An authored haze block survives a project.toml round-trip field for
    /// field. `density`/`height_falloff` in particular are the ones a
    /// serialize-then-reparse gap would silently reset to the defaults,
    /// turning a tuned scene back into clear air.
    #[test]
    fn authored_atmosphere_roundtrips_through_toml() {
        let authored = PostProcessConfig {
            atmosphere: AtmosphereConfig {
                mode: AtmosphereMode::Volumetric,
                color: [0.016, 0.019, 0.028],
                density: 0.008,
                base_height: -1.25,
                height_falloff: 0.05,
                scattering_anisotropy: 0.65,
                volumetric_distance: 45.0,
                volumetric_temporal: true,
            },
            ..PostProcessConfig::default()
        };
        let round_tripped: PostProcessConfig =
            toml::from_str(&toml::to_string(&authored).unwrap()).unwrap();
        assert_eq!(round_tripped.atmosphere, authored.atmosphere);
    }

    /// A grade survives a round-trip, and one that is only half written is
    /// neutral in the rest.
    #[test]
    fn color_grade_roundtrips_and_defaults_to_neutral() {
        let authored = PostProcessConfig {
            grade: ColorGradeConfig {
                enabled: true,
                slope: [1.05, 1.0, 0.95],
                offset: [-0.01, 0.0, 0.02],
                power: [1.1, 1.1, 1.05],
                saturation: 0.9,
                vignette: 0.2,
                lut: Some(AssetId::new()),
                lut_strength: 0.7,
                shader: Some(
                    "fn custom_grade(input: GradeInput) -> vec3<f32> {\n    \
                     return input.color; // \"as is\"\n}\n"
                        .to_string(),
                ),
                params: [1.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, -2.0],
            },
            ..PostProcessConfig::default()
        };
        let back: PostProcessConfig = toml::from_str(&toml::to_string(&authored).unwrap()).unwrap();
        assert_eq!(back.grade, authored.grade);
        // The editor's project format too.
        let bytes = bitcode::serialize(&authored).unwrap();
        assert_eq!(
            bitcode::deserialize::<PostProcessConfig>(&bytes).unwrap(),
            authored
        );
        assert_eq!(back.grade.active_lut(), authored.grade.lut);
        let off = ColorGradeConfig {
            enabled: false,
            ..authored.grade
        };
        assert_eq!(off.active_lut(), None);
        let half: PostProcessConfig =
            toml::from_str("[grade]\nenabled = true\nvignette = 0.2\n").unwrap();
        assert_eq!(
            half.grade,
            ColorGradeConfig {
                enabled: true,
                vignette: 0.2,
                ..ColorGradeConfig::default()
            }
        );
        let before: PostProcessConfig = toml::from_str("").unwrap();
        assert_eq!(before.grade, ColorGradeConfig::default());
    }

    /// Scenes authored before TAA keep their AA exactly: no `taa` field
    /// parses as `None`, and a non-TAA config writes no `taa` key, so their
    /// files do not change on re-save.
    #[test]
    fn pre_taa_anti_aliasing_is_unchanged() {
        let parsed: PostProcessConfig = toml::from_str(
            r#"
[anti_aliasing]
msaa = false
smaa = true
"#,
        )
        .unwrap();
        assert_eq!(
            parsed.anti_aliasing,
            AntiAliasingConfig {
                msaa: false,
                smaa: true,
                taa: None
            }
        );
        let absent: PostProcessConfig = toml::from_str("bloom = true").unwrap();
        assert_eq!(absent.anti_aliasing, AntiAliasingConfig::default());
        let written = toml::to_string(&PostProcessConfig::default()).unwrap();
        assert!(!written.contains("taa"), "{written}");
    }

    /// A TAA block may carry only what it changes; the rest takes the shipped
    /// defaults, and an authored one round-trips field for field.
    #[test]
    fn taa_settings_default_partially_and_roundtrip() {
        let parsed: PostProcessConfig = toml::from_str(
            r#"
[anti_aliasing]
msaa = false
[anti_aliasing.taa]
render_scale = 0.67
[anti_aliasing.taa.tuning]
gamma_moving = 0.6
"#,
        )
        .unwrap();
        let taa = parsed.anti_aliasing.taa.expect("taa block");
        assert_eq!(taa.render_scale, 0.67);
        assert_eq!(taa.sharpen, 0.0);
        assert_eq!(taa.disocclusion, TaaDisocclusionSetting::default());
        assert_eq!(taa.tuning.gamma_moving, 0.6);
        assert_eq!(
            taa.tuning.gamma_still,
            TaaTuningSettings::default().gamma_still
        );

        let authored = PostProcessConfig {
            anti_aliasing: AntiAliasingConfig {
                msaa: false,
                smaa: false,
                taa: Some(TaaSettings {
                    render_scale: 0.58,
                    sharpen: 0.25,
                    disocclusion: TaaDisocclusionSetting::Depth,
                    bloom_source: TaaBloomSourceSetting::CurrentFrame,
                    dof_order: TaaDofOrderSetting::AfterResolve,
                    tuning: TaaTuningSettings {
                        max_history_native: 12.0,
                        ..TaaTuningSettings::default()
                    },
                }),
            },
            ..PostProcessConfig::default()
        };
        let round_tripped: PostProcessConfig =
            toml::from_str(&toml::to_string(&authored).unwrap()).unwrap();
        assert_eq!(round_tripped.anti_aliasing, authored.anti_aliasing);
    }

    /// The disocclusion level is written by its snake_case name, read back
    /// as itself, and a file without it (written before the option existed)
    /// takes the default.
    #[test]
    fn taa_bloom_source_and_dof_order_names_and_roundtrip() {
        for (src, order) in TaaBloomSourceSetting::ALL
            .into_iter()
            .zip(TaaDofOrderSetting::ALL.into_iter().cycle())
        {
            let authored = PostProcessConfig {
                anti_aliasing: AntiAliasingConfig {
                    msaa: false,
                    smaa: false,
                    taa: Some(TaaSettings {
                        bloom_source: src,
                        dof_order: order,
                        ..TaaSettings::default()
                    }),
                },
                ..PostProcessConfig::default()
            };
            let written = toml::to_string(&authored).unwrap();
            assert!(
                written.contains(&format!("bloom_source = \"{}\"", src.as_str())),
                "{written}"
            );
            assert!(
                written.contains(&format!("dof_order = \"{}\"", order.as_str())),
                "{written}"
            );
            let read: PostProcessConfig = toml::from_str(&written).unwrap();
            assert_eq!(read.anti_aliasing, authored.anti_aliasing);
            assert_eq!(TaaBloomSourceSetting::from_name(src.as_str()), Some(src));
            assert_eq!(TaaDofOrderSetting::from_name(order.as_str()), Some(order));
        }
        // A file written before the two fields existed reads the defaults.
        let older: PostProcessConfig = toml::from_str(
            r#"
[anti_aliasing]
msaa = false
[anti_aliasing.taa]
render_scale = 0.67
disocclusion = "depth"
"#,
        )
        .unwrap();
        let taa = older.anti_aliasing.taa.unwrap();
        assert_eq!(taa.bloom_source, TaaBloomSourceSetting::Stabilized);
        assert_eq!(taa.dof_order, TaaDofOrderSetting::BeforeResolve);
        // A name this version does not know (a file from a newer one) is
        // the default, not an error; a value of the wrong type still is.
        let newer: PostProcessConfig = toml::from_str(
            "[anti_aliasing.taa]\nbloom_source = \"glow\"\ndof_order = \"never\"\ndisocclusion = \"plane\"\nsharpen = 0.5\n",
        )
        .unwrap();
        let taa = newer.anti_aliasing.taa.unwrap();
        assert_eq!(taa.bloom_source, TaaBloomSourceSetting::default());
        assert_eq!(taa.dof_order, TaaDofOrderSetting::default());
        assert_eq!(taa.disocclusion, TaaDisocclusionSetting::default());
        assert_eq!(taa.sharpen, 0.5);
        assert!(
            toml::from_str::<PostProcessConfig>("[anti_aliasing.taa]\nbloom_source = 3\n").is_err()
        );
    }

    /// The editor's project file is bitcode, which writes an enum by its
    /// variant index: the indices of 0.46 must keep their meaning, and every
    /// option survives the round trip (the lenient text path is not taken).
    #[test]
    fn taa_options_keep_their_binary_indices() {
        assert_eq!(TaaBloomSourceSetting::CurrentFrame as u8, 0);
        assert_eq!(TaaBloomSourceSetting::Resolved as u8, 1);
        assert_eq!(TaaBloomSourceSetting::Stabilized as u8, 2);
        assert_eq!(TaaDofOrderSetting::BeforeResolve as u8, 0);
        assert_eq!(TaaDofOrderSetting::AfterResolve as u8, 1);
        assert_eq!(TaaDisocclusionSetting::Depth as u8, 0);
        assert_eq!(TaaDisocclusionSetting::DepthAndMotion as u8, 1);
        assert_eq!(TaaDisocclusionSetting::DepthMotionAndId as u8, 2);
        for bloom_source in TaaBloomSourceSetting::ALL {
            for dof_order in TaaDofOrderSetting::ALL {
                for disocclusion in TaaDisocclusionSetting::ALL {
                    let settings = TaaSettings {
                        bloom_source,
                        dof_order,
                        disocclusion,
                        ..TaaSettings::default()
                    };
                    let bytes = bitcode::serialize(&settings).unwrap();
                    let read: TaaSettings = bitcode::deserialize(&bytes).unwrap();
                    assert_eq!(read, settings);
                }
            }
        }
    }

    /// The wire format itself, not only the declaration order: a project
    /// written by 0.46 (whose bloom source had two variants) reads as the
    /// same settings, and the bytes this version writes for the two old
    /// sources are the bytes 0.46 wrote.
    #[test]
    fn taa_settings_written_by_0_46_read_the_same() {
        /// `TaaBloomSourceSetting` as 0.46 declared it.
        #[derive(Clone, Copy, serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        enum BloomSource046 {
            CurrentFrame,
            Resolved,
        }
        /// `TaaSettings` as 0.46 declared it (field order is the format).
        #[derive(serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        struct TaaSettings046 {
            render_scale: f32,
            sharpen: f32,
            disocclusion: TaaDisocclusionSetting,
            bloom_source: BloomSource046,
            dof_order: TaaDofOrderSetting,
            tuning: TaaTuningSettings,
        }
        for (old, now) in [
            (
                BloomSource046::CurrentFrame,
                TaaBloomSourceSetting::CurrentFrame,
            ),
            (BloomSource046::Resolved, TaaBloomSourceSetting::Resolved),
        ] {
            for dof_order in TaaDofOrderSetting::ALL {
                let written = bitcode::serialize(&TaaSettings046 {
                    render_scale: 0.67,
                    sharpen: 0.25,
                    disocclusion: TaaDisocclusionSetting::DepthAndMotion,
                    bloom_source: old,
                    dof_order,
                    tuning: TaaTuningSettings::default(),
                })
                .unwrap();
                let expected = TaaSettings {
                    render_scale: 0.67,
                    sharpen: 0.25,
                    disocclusion: TaaDisocclusionSetting::DepthAndMotion,
                    bloom_source: now,
                    dof_order,
                    tuning: TaaTuningSettings::default(),
                };
                let read: TaaSettings = bitcode::deserialize(&written).unwrap();
                assert_eq!(read, expected);
                assert_eq!(bitcode::serialize(&expected).unwrap(), written);
            }
        }
        // And inside a whole anti-aliasing block, as a project holds it.
        #[derive(serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        struct AntiAliasing046 {
            msaa: bool,
            smaa: bool,
            taa: Option<TaaSettings046>,
        }
        let written = bitcode::serialize(&AntiAliasing046 {
            msaa: false,
            smaa: false,
            taa: Some(TaaSettings046 {
                render_scale: 1.0,
                sharpen: 0.0,
                disocclusion: TaaDisocclusionSetting::DepthMotionAndId,
                bloom_source: BloomSource046::Resolved,
                dof_order: TaaDofOrderSetting::BeforeResolve,
                tuning: TaaTuningSettings::default(),
            }),
        })
        .unwrap();
        let read: AntiAliasingConfig = bitcode::deserialize(&written).unwrap();
        assert_eq!(
            read.taa.unwrap().bloom_source,
            TaaBloomSourceSetting::Resolved
        );
    }

    #[test]
    fn taa_disocclusion_names_and_roundtrip() {
        for level in TaaDisocclusionSetting::ALL {
            let authored = PostProcessConfig {
                anti_aliasing: AntiAliasingConfig {
                    msaa: false,
                    smaa: false,
                    taa: Some(TaaSettings {
                        disocclusion: level,
                        ..TaaSettings::default()
                    }),
                },
                ..PostProcessConfig::default()
            };
            let written = toml::to_string(&authored).unwrap();
            assert!(
                written.contains(&format!("disocclusion = \"{}\"", level.as_str())),
                "{written}"
            );
            let read: PostProcessConfig = toml::from_str(&written).unwrap();
            assert_eq!(read.anti_aliasing, authored.anti_aliasing);
            assert_eq!(
                TaaDisocclusionSetting::from_name(level.as_str()),
                Some(level)
            );
        }
        let older: PostProcessConfig = toml::from_str(
            r#"
[anti_aliasing]
msaa = false
[anti_aliasing.taa]
render_scale = 0.67
"#,
        )
        .unwrap();
        assert_eq!(
            older.anti_aliasing.taa.unwrap().disocclusion,
            TaaDisocclusionSetting::DepthMotionAndId
        );
        assert_eq!(TaaDisocclusionSetting::from_name("plane"), None);
    }
}
