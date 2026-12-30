//! Shader cache key for shadow generation shaders.

use crate::shaders::ShaderCacheKey;

/// Cache key identifying a unique shadow-generation shader variant.
///
/// Depth-only; differs by instancing mode and by the geometry it reads.
#[derive(Hash, Debug, Clone, PartialEq, Eq)]
pub struct ShaderCacheKeyShadow {
    /// Whether the pipeline reads the per-instance transform vertex
    /// buffer at vertex-buffer slot 1. Must match the pipeline's
    /// vertex-buffer layout.
    pub instancing_transforms: bool,
    /// Whether the caster is drawn from the transparency geometry (one vertex
    /// per vertex, indexed) instead of the visibility geometry (three per
    /// triangle): the forward path, which has no other use for the latter.
    /// Must match the pipeline's vertex-buffer layout.
    pub indexed_geometry: bool,
}

impl From<ShaderCacheKeyShadow> for ShaderCacheKey {
    fn from(value: ShaderCacheKeyShadow) -> Self {
        ShaderCacheKey::Shadow(value)
    }
}
