//! Shader template of the weighted blended composite.

use askama::Template;

use crate::{
    render_passes::weighted_blend::shader::cache_key::ShaderCacheKeyWeightedBlend,
    shaders::{AwsmShaderError, Result},
};

/// The composite's shader.
#[derive(Template, Debug, Default)]
#[template(
    path = "weighted_blend_wgsl/weighted_blend.wgsl",
    whitespace = "minimize"
)]
pub struct ShaderTemplateWeightedBlend {
    pub multisampled: bool,
}

impl TryFrom<&ShaderCacheKeyWeightedBlend> for ShaderTemplateWeightedBlend {
    type Error = AwsmShaderError;

    fn try_from(key: &ShaderCacheKeyWeightedBlend) -> Result<Self> {
        Ok(Self {
            multisampled: key.multisampled,
        })
    }
}

impl ShaderTemplateWeightedBlend {
    pub fn into_source(self) -> Result<String> {
        self.render().map_err(AwsmShaderError::from)
    }

    pub fn debug_label(&self) -> Option<&str> {
        Some("Weighted Blend Composite")
    }
}
