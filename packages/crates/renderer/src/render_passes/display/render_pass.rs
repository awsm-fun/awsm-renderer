//! Display render pass execution.

use std::cell::Cell;
use std::vec;

use awsm_renderer_core::command::{
    render_pass::{ColorAttachment, RenderPassDescriptor},
    LoadOp, StoreOp,
};

use crate::{
    error::Result,
    render::RenderContext,
    render_passes::{
        display::{bind_group::DisplayBindGroups, pipeline::DisplayPipelines},
        RenderPassInitContext,
    },
};

/// Display pass bind groups and pipelines.
pub struct DisplayRenderPass {
    pub bind_groups: DisplayBindGroups,
    pub pipelines: DisplayPipelines,
    /// The uniform as it was last uploaded; `None` until the first frame. It
    /// changes rarely, so on most frames there is nothing to write. Public so
    /// the renderer-internal struct-literal construction (in
    /// `render_passes.rs::from_resolved`) can initialize it.
    pub last_uniform: Cell<Option<[u8; super::bind_group::DISPLAY_UNIFORM_SIZE]>>,
}

impl DisplayRenderPass {
    /// Creates the display render pass resources.
    pub async fn new(ctx: &mut RenderPassInitContext<'_>) -> Result<Self> {
        let bind_groups = DisplayBindGroups::new(ctx).await?;
        let pipelines = DisplayPipelines::new(ctx, &bind_groups).await?;

        Ok(Self {
            bind_groups,
            pipelines,
            last_uniform: Cell::new(None),
        })
    }

    /// Executes the display render pass.
    pub fn render(&self, ctx: &RenderContext) -> Result<()> {
        // exp2(EV) so 0 EV is unity, +1 EV doubles brightness, -1 EV halves.
        let exposure_scale = ctx.post_processing.exposure.exp2();
        // Downsample ratio for the supersample shader variant: the display
        // input (`effects`, post size) over the swap-chain extent. Exactly
        // 1.0 when post size is the surface (no supersampling, or TAA).
        let scale_x = ctx.post_size.0 as f32 / ctx.surface_size.0.max(1) as f32;
        let scale_y = ctx.post_size.1 as f32 / ctx.surface_size.1.max(1) as f32;
        let grade = &ctx.post_processing.grade;
        let [sr, sg, sb] = grade.slope;
        let [or, og, ob] = grade.offset;
        // `pow(0, 0)` is undefined in WGSL, and a negative power turns black
        // into infinity.
        let [pr, pg, pb] = grade.power.map(|p| p.max(1e-3));
        let [p0, p1, p2, p3, p4, p5, p6, p7] = grade.params;
        let ([lr, lg, lb], [kr, kg, kb]) = match grade.active_lut() {
            Some(lut) => {
                let (min, max) = (lut.domain_min(), lut.domain_max());
                let last = (lut.size() - 1) as f32;
                (
                    min,
                    std::array::from_fn(|channel| last / (max[channel] - min[channel])),
                )
            }
            None => ([0.0; 3], [0.0; 3]),
        };
        // Only a shader of the app's own reads the time. Without one it stays
        // 0, so that nothing is uploaded on a frame where nothing changed.
        let time = match grade.active_shader() {
            Some(_) => ctx.time,
            None => 0.0,
        };
        let words: [f32; 32] = [
            exposure_scale,
            scale_x,
            scale_y,
            grade.saturation,
            sr,
            sg,
            sb,
            grade.vignette,
            or,
            og,
            ob,
            0.0,
            pr,
            pg,
            pb,
            0.0,
            lr,
            lg,
            lb,
            grade.lut_strength,
            kr,
            kg,
            kb,
            time,
            p0,
            p1,
            p2,
            p3,
            p4,
            p5,
            p6,
            p7,
        ];
        let mut bytes = [0u8; super::bind_group::DISPLAY_UNIFORM_SIZE];
        for (to, word) in bytes.chunks_exact_mut(4).zip(words) {
            to.copy_from_slice(&word.to_le_bytes());
        }
        if self.last_uniform.get() != Some(bytes) {
            ctx.gpu.write_buffer(
                &self.bind_groups.uniform_buffer,
                None,
                &bytes[..],
                None,
                None,
            )?;
            self.last_uniform.set(Some(bytes));
        }

        let render_pass = ctx.command_encoder.begin_render_pass(
            &RenderPassDescriptor {
                label: Some("Display Render Pass"),
                color_attachments: vec![ColorAttachment::new(
                    &ctx.gpu.current_context_texture_view()?,
                    LoadOp::Clear,
                    StoreOp::Store,
                )
                .with_clear_color(ctx.clear_color)],
                timestamp_writes: ctx.gpu_timestamps.and_then(|t| t.writes_for("Display")),
                ..Default::default()
            }
            .into(),
        )?;

        render_pass.set_bind_group(0, self.bind_groups.get_bind_group()?, None)?;

        if let Some(pipeline_key) = self.pipelines.render_pipeline_key {
            render_pass.set_pipeline(ctx.pipelines.render.get(pipeline_key)?);
            // No vertex buffer needed!
            render_pass.draw(3);
        }

        render_pass.end();

        // TODO!

        Ok(())
    }
}
