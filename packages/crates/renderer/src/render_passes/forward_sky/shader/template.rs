//! Shader template of the forward sky.

use askama::Template;

use crate::{
    render_passes::forward_sky::shader::cache_key::ShaderCacheKeyForwardSky,
    shaders::{AwsmShaderError, Result},
};

/// The forward sky's shader.
#[derive(Template, Debug, Default)]
#[template(path = "forward_sky_wgsl/forward_sky.wgsl", whitespace = "minimize")]
pub struct ShaderTemplateForwardSky {
    /// See [`ShaderCacheKeyForwardSky::reverse_z`].
    pub reverse_z: bool,
}

impl TryFrom<&ShaderCacheKeyForwardSky> for ShaderTemplateForwardSky {
    type Error = AwsmShaderError;

    fn try_from(value: &ShaderCacheKeyForwardSky) -> Result<Self> {
        Ok(Self {
            reverse_z: value.reverse_z,
        })
    }
}

impl ShaderTemplateForwardSky {
    pub fn into_source(self) -> Result<String> {
        self.render().map_err(AwsmShaderError::from)
    }

    pub fn debug_label(&self) -> Option<&str> {
        Some("Forward Sky")
    }
}
