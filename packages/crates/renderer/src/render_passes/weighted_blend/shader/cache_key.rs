//! Shader cache key of the weighted blended composite.

use crate::{render_passes::shader_cache_key::ShaderCacheKeyRenderPass, shaders::ShaderCacheKey};

/// Cache key of the composite's shader. It has no variants.
#[derive(Hash, Debug, Clone, PartialEq, Eq, Default)]
pub struct ShaderCacheKeyWeightedBlend {}

impl From<ShaderCacheKeyWeightedBlend> for ShaderCacheKey {
    fn from(key: ShaderCacheKeyWeightedBlend) -> Self {
        ShaderCacheKey::RenderPass(ShaderCacheKeyRenderPass::WeightedBlend(key))
    }
}
