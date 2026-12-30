//! Transparent material render pass execution.

use awsm_renderer_core::command::render_pass::RenderPassEncoder;

use crate::{
    error::Result,
    meshes::mesh::DrawState,
    render::RenderContext,
    render_passes::material_transparent::{
        bind_group::MaterialTransparentBindGroups, pipeline::MaterialTransparentPipelines,
        prepass::ForwardDepthPrepass,
    },
    renderable::Renderable,
};

/// Transparent material pass bind groups and pipelines.
pub struct MaterialTransparentRenderPass {
    pub bind_groups: MaterialTransparentBindGroups,
    pub pipelines: MaterialTransparentPipelines,
    /// `Some` with [`RendererFeatures::forward_depth_prepass`](crate::features::RendererFeatures::forward_depth_prepass)
    /// on the forward path.
    pub prepass: Option<ForwardDepthPrepass>,
}

impl MaterialTransparentRenderPass {
    /// Executes the transparent material pass in a render pass of its own.
    /// `keep_color` — see [`RenderContext::begin_world_transparent_pass_timed`].
    pub fn render(
        &self,
        ctx: &RenderContext,
        renderables: &[Renderable],
        is_hud: bool,
        keep_color: bool,
    ) -> Result<()> {
        let render_pass = if is_hud {
            ctx.begin_hud_transparent_pass_timed(
                Some("Material Transparent Pass (HUD)"),
                Some("Material Transparent (HUD)"),
            )?
        } else {
            ctx.begin_world_transparent_pass_timed(
                Some("Material Transparent Pass"),
                Some("Material Transparent"),
                keep_color,
                false,
                true,
            )?
        };
        self.draw(ctx, &render_pass, renderables)?;
        render_pass.end();
        Ok(())
    }

    /// TAA: the HUD's lit pass after the resolve, into `taa_out` (see
    /// [`RenderContext::begin_hud_post_pass_timed`]). The HUD meshes carry
    /// `hud_post` pipelines under TAA.
    pub fn render_hud_post(&self, ctx: &RenderContext, renderables: &[Renderable]) -> Result<()> {
        let render_pass = ctx.begin_hud_post_pass_timed(
            Some("Material Transparent Pass (HUD, after TAA)"),
            Some("Material Transparent (HUD)"),
        )?;
        self.draw(ctx, &render_pass, renderables)?;
        render_pass.end();
        Ok(())
    }

    /// Record the draws of `renderables` into an already-open pass (the
    /// renderer shares one world pass between lines and transparent meshes).
    pub fn draw(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        renderables: &[Renderable],
    ) -> Result<()> {
        if renderables.is_empty() {
            return Ok(());
        }
        self.set_pass_bind_groups(render_pass)?;
        self.shade(ctx, render_pass, renderables, &mut DrawState::default())
    }

    /// The opaque meshes of the forward path: [`Self::draw`], after their depth
    /// when the prepass is on.
    pub fn draw_forward_opaque(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        renderables: &[Renderable],
    ) -> Result<()> {
        if renderables.is_empty() {
            return Ok(());
        }
        self.set_pass_bind_groups(render_pass)?;
        let mut state = DrawState::default();
        if let Some(prepass) = &self.prepass {
            let mut last_pipeline: Option<&web_sys::GpuRenderPipeline> = None;
            for renderable in renderables {
                // Without its own pipeline (still compiling, or broken) the
                // mesh isn't drawn, and must not hide what is behind it.
                if renderable
                    .material_transparent_render_pipeline_key()
                    .is_none()
                {
                    continue;
                }
                let Some(pipeline) = prepass.pipeline(ctx, ctx.meshes.get(renderable.key)?) else {
                    continue;
                };
                if !last_pipeline.is_some_and(|last| std::ptr::eq(last, pipeline)) {
                    render_pass.set_pipeline(pipeline);
                    last_pipeline = Some(pipeline);
                }
                self.draw_mesh(ctx, render_pass, renderable, &mut state)?;
            }
        }
        self.shade(ctx, render_pass, renderables, &mut state)
    }

    /// Group 3 (mesh and material) comes with each draw.
    fn set_pass_bind_groups(&self, render_pass: &RenderPassEncoder) -> Result<()> {
        let (main_bind_group, shadows_bind_group, texture_bind_group, _) =
            self.bind_groups.get_bind_groups()?;
        render_pass.set_bind_group(0u32, main_bind_group, None)?;
        render_pass.set_bind_group(1u32, shadows_bind_group, None)?;
        render_pass.set_bind_group(2u32, texture_bind_group, None)?;
        Ok(())
    }

    fn shade(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        renderables: &[Renderable],
        state: &mut DrawState,
    ) -> Result<()> {
        let mut last_render_pipeline_key = None;
        for renderable in renderables {
            if let Some(render_pipeline_key) = renderable.material_transparent_render_pipeline_key()
            {
                if last_render_pipeline_key != Some(render_pipeline_key) {
                    render_pass.set_pipeline(ctx.pipelines.render.get(render_pipeline_key)?);
                    last_render_pipeline_key = Some(render_pipeline_key);
                }
                self.draw_mesh(ctx, render_pass, renderable, state)?;
            }
        }
        Ok(())
    }

    fn draw_mesh(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        renderable: &Renderable,
        state: &mut DrawState,
    ) -> Result<()> {
        let (.., mesh_material_bind_group) = self.bind_groups.get_bind_groups()?;
        renderable.push_material_transparent_pass_commands(
            ctx,
            render_pass,
            mesh_material_bind_group,
            state,
        )
    }
}
