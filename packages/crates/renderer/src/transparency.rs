//! In which order blended surfaces are combined: [`Transparency`].

use crate::{
    error::{AwsmError, Result},
    render_passes::{
        material_transparent::pipeline::TransparentMeshPipelineRequest,
        weighted_blend::render_pass::WeightedBlendRenderPass,
    },
    AwsmRenderer,
};

/// How blended surfaces (alpha mode `Blend`) that cover each other are combined.
///
/// Cutouts, transmissive surfaces, lines and the HUD are drawn the same either
/// way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Transparency {
    /// The meshes are drawn back to front, by the nearest point of their bounds.
    /// Exact while they don't overlap in depth. Meshes that intersect, one
    /// inside another, and the triangles within one mesh can be blended in the
    /// wrong order, and the picture jumps when two meshes swap places.
    #[default]
    Sorted,
    /// Weighted blended order-independent transparency: the colours of all
    /// layers of a pixel are averaged, nearer ones counting more, and laid over
    /// the background, whose visibility is exact. No order, so nothing jumps
    /// and intersecting surfaces are fine, but several strongly covering layers
    /// mix instead of hiding one another.
    ///
    /// Takes two more render passes and their targets, on frames with
    /// such a surface only (see `docs/TRANSPARENCY.md`).
    WeightedBlended,
}

impl AwsmRenderer {
    /// How blended surfaces are combined.
    pub fn transparency(&self) -> Transparency {
        self.materials.transparency()
    }

    /// Changes how blended surfaces are combined, and compiles their shaders for
    /// it. After an error everything is as before.
    pub async fn set_transparency(&mut self, transparency: Transparency) -> Result<()> {
        if !self.build_complete {
            return Err(AwsmError::NotReady);
        }
        let before = self.transparency();
        if transparency == before {
            return Ok(());
        }
        self.materials.set_transparency(transparency);
        let result = self.compile_transparency().await;
        if result.is_err() {
            // No mesh got a new pipeline yet.
            self.materials.set_transparency(before);
        }
        if self.transparency() == Transparency::Sorted {
            self.drop_weighted_blend();
        }
        result
    }

    async fn compile_transparency(&mut self) -> Result<()> {
        self.ensure_weighted_blend().await?;
        // What is compiling was asked for in the other mode.
        self.hud_resolve.forget_all();
        let requests = TransparentMeshPipelineRequest::for_all_meshes(
            &self.meshes,
            &self.materials,
            &self.dynamic_materials,
        )?;
        self.render_passes
            .material_transparent
            .pipelines
            .set_render_pipeline_keys_batched(
                &self.gpu,
                requests,
                &mut self.shaders,
                &mut self.pipelines,
                &self.render_passes.material_transparent.bind_groups,
                &self.pipeline_layouts,
                &self.anti_aliasing,
                &self.render_textures.formats,
                &self.features,
            )
            .await
    }

    /// With [`Transparency::WeightedBlended`]: makes the pass and its pipelines
    /// for the current MSAA mode.
    pub(crate) async fn ensure_weighted_blend(&mut self) -> Result<()> {
        if self.transparency() == Transparency::Sorted {
            return Ok(());
        }
        if self.render_passes.weighted_blend.is_none() {
            self.render_passes.weighted_blend = Some(WeightedBlendRenderPass::new());
        }
        if let Some(pass) = self.render_passes.weighted_blend.as_mut() {
            pass.ensure_pipeline(
                &self.gpu,
                &mut self.bind_group_layouts,
                &mut self.pipeline_layouts,
                &mut self.shaders,
                &mut self.pipelines.render,
                &self.render_textures.formats,
                self.anti_aliasing.msaa_sample_count,
            )
            .await?;
        }
        Ok(())
    }

    fn drop_weighted_blend(&mut self) {
        if let Some(mut pass) = self.render_passes.weighted_blend.take() {
            pass.retire_targets(&self.gpu);
            self.pipelines.render.release_reserved(pass.pipeline_keys());
        }
        // A mesh that still has such a pipeline would be drawn nowhere.
        self.render_passes
            .material_transparent
            .pipelines
            .forget_weighted();
    }
}
