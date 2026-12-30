//! Shader cache key for the display pass.

use std::sync::Arc;

use crate::{
    post_process::{PostProcessing, ToneMapping},
    render_passes::shader_cache_key::ShaderCacheKeyRenderPass,
    shaders::ShaderCacheKey,
};

/// Cache key for display pass shaders.
#[derive(Hash, Debug, Clone, PartialEq, Eq)]
pub struct ShaderCacheKeyDisplay {
    pub tonemapping: ToneMapping,
    /// True when `render_scale != 1.0`: the fragment resamples the
    /// (larger) composite down to the swap-chain with a manual bilinear
    /// instead of the 1:1 `textureLoad` (which stays byte-identical for
    /// the default scale).
    pub supersample: bool,
    /// Compiles the colour grade ([`crate::post_process::ColorGrade`]).
    pub grade: bool,
    /// The grade has a LUT. Never without `grade`.
    pub lut: bool,
    /// The grade's own WGSL. Never without `grade`.
    pub grade_shader: Option<Arc<str>>,
}

impl ShaderCacheKeyDisplay {
    /// The variant `post_processing` needs.
    pub fn new(post_processing: &PostProcessing, supersample: bool) -> Self {
        let grade = &post_processing.grade;
        Self {
            tonemapping: post_processing.tonemapping,
            supersample,
            grade: grade.enabled,
            lut: grade.active_lut().is_some(),
            grade_shader: grade.active_shader().cloned(),
        }
    }
}

impl From<ShaderCacheKeyDisplay> for ShaderCacheKey {
    fn from(key: ShaderCacheKeyDisplay) -> Self {
        ShaderCacheKey::RenderPass(ShaderCacheKeyRenderPass::Display(key))
    }
}
