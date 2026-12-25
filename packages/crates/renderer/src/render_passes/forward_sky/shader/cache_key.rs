//! Shader cache key of the forward sky.

use crate::{render_passes::shader_cache_key::ShaderCacheKeyRenderPass, shaders::ShaderCacheKey};

/// Cache key of the forward sky's shader.
#[derive(Hash, Debug, Clone, PartialEq, Eq, Default)]
pub struct ShaderCacheKeyForwardSky {
    /// Depth convention: which NDC z the far plane has.
    pub reverse_z: bool,
}

impl From<ShaderCacheKeyForwardSky> for ShaderCacheKey {
    fn from(key: ShaderCacheKeyForwardSky) -> Self {
        ShaderCacheKey::RenderPass(ShaderCacheKeyRenderPass::ForwardSky(key))
    }
}
