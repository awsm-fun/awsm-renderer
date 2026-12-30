//! Shader cache key of the weighted blended composite.

use crate::{render_passes::shader_cache_key::ShaderCacheKeyRenderPass, shaders::ShaderCacheKey};

/// Cache key of the composite's shader.
#[derive(Hash, Debug, Clone, PartialEq, Eq, Default)]
pub struct ShaderCacheKeyWeightedBlend {
    /// Under MSAA it runs once per sample.
    pub multisampled: bool,
}

impl From<ShaderCacheKeyWeightedBlend> for ShaderCacheKey {
    fn from(key: ShaderCacheKeyWeightedBlend) -> Self {
        ShaderCacheKey::RenderPass(ShaderCacheKeyRenderPass::WeightedBlend(key))
    }
}
