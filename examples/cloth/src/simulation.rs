//! The cloth's compute passes. Nothing here belongs to the renderer: it has
//! its own buffers and pipelines, and writes the result where it is told to.

use anyhow::{anyhow, Result};
use awsm_renderer::dynamic_materials::extras_pool::GpuWrittenBuffer;
use awsm_renderer_core::buffers::{BufferDescriptor, BufferUsage};
use awsm_renderer_core::command::CommandEncoder;
use awsm_renderer_core::renderer::AwsmRendererWebGpu;

pub const COLUMNS: u32 = 49;
pub const ROWS: u32 = 41;
/// Distance between neighbouring points, in metres.
pub const SPACING: f32 = 0.05;
/// Height of the rail over the origin of the mesh.
pub const TOP: f32 = 2.6;
/// Seconds per simulation step. Short steps are what keeps the cloth stiff.
const STEP: f64 = 1.0 / 1200.0;
/// The most steps a frame catches up on; past that the cloth slows down.
const MAX_STEPS: u32 = 40;

/// `vec3 + f32` and a padded `vec3`.
const POINT_BYTES: u32 = 32;

pub struct Simulation {
    device: web_sys::GpuDevice,
    /// The state before and after a step, swapped by every step. The renderer's
    /// buffer cannot hold them: one dispatch may not read and write one buffer.
    state: [web_sys::GpuBuffer; 2],
    step: web_sys::GpuComputePipeline,
    reset: web_sys::GpuComputePipeline,
    publish: web_sys::GpuComputePipeline,
    /// Which of `state` is the latest.
    latest: usize,
    /// Time not simulated yet, less than a step.
    left_over: f64,
}

impl Simulation {
    /// Words of the buffer [`Self::record`] writes: a position and a normal
    /// per point, four words each.
    pub const DRAWN_WORDS: u32 = COLUMNS * ROWS * 8;

    pub fn new(gpu: &AwsmRendererWebGpu) -> Result<Self> {
        let device = gpu.device.clone();
        let code = format!(
            "const COLUMNS: i32 = {COLUMNS};\nconst ROWS: i32 = {ROWS};\n\
             const SPACING: f32 = {SPACING:?};\nconst TOP: f32 = {TOP:?};\n\
             const STEP: f32 = {STEP:?};\n{}",
            include_str!("simulate.wgsl")
        );
        let module = device.create_shader_module(&web_sys::GpuShaderModuleDescriptor::new(&code));
        let pipeline = |entry: &str| {
            let stage = web_sys::GpuProgrammableStage::new(&module);
            stage.set_entry_point(entry);
            device.create_compute_pipeline(&web_sys::GpuComputePipelineDescriptor::new(
                &wasm_bindgen::JsValue::from_str("auto").into(),
                &stage,
            ))
        };
        let state = || {
            gpu.create_buffer(
                &BufferDescriptor::new(
                    Some("Cloth state"),
                    (COLUMNS * ROWS * POINT_BYTES) as usize,
                    BufferUsage::new().with_storage(),
                )
                .into(),
            )
            .map_err(|e| anyhow!("create_buffer: {e}"))
        };
        Ok(Self {
            state: [state()?, state()?],
            step: pipeline("step_cloth"),
            reset: pipeline("reset"),
            publish: pipeline("publish"),
            device,
            latest: 0,
            left_over: 0.0,
        })
    }

    /// Hangs the cloth flat again.
    pub fn record_reset(&mut self, encoder: &CommandEncoder) {
        self.left_over = 0.0;
        self.dispatch(encoder, &self.reset, &[(1, &self.state[self.latest])], None);
    }

    /// Advances the cloth by `seconds` and writes it to `drawn`.
    pub fn record(&mut self, encoder: &CommandEncoder, seconds: f64, drawn: GpuWrittenBuffer) {
        let time = self.left_over + seconds;
        let steps = ((time / STEP) as u32).min(MAX_STEPS);
        self.left_over = (time - steps as f64 * STEP).clamp(0.0, STEP);
        for _ in 0..steps {
            let (before, after) = (&self.state[self.latest], &self.state[1 - self.latest]);
            self.dispatch(encoder, &self.step, &[(0, before), (1, after)], None);
            self.latest = 1 - self.latest;
        }
        self.dispatch(
            encoder,
            &self.publish,
            &[(0, &self.state[self.latest])],
            Some((2, drawn)),
        );
    }

    fn dispatch(
        &self,
        encoder: &CommandEncoder,
        pipeline: &web_sys::GpuComputePipeline,
        whole: &[(u32, &web_sys::GpuBuffer)],
        slice: Option<(u32, GpuWrittenBuffer)>,
    ) {
        let mut entries: Vec<web_sys::GpuBindGroupEntry> = whole
            .iter()
            .map(|(binding, buffer)| {
                web_sys::GpuBindGroupEntry::new_with_gpu_buffer_binding(
                    *binding,
                    &web_sys::GpuBufferBinding::new(buffer),
                )
            })
            .collect();
        if let Some((binding, slice)) = slice {
            let buffer = web_sys::GpuBufferBinding::new(slice.buffer);
            buffer.set_offset(slice.offset as u32);
            buffer.set_size(slice.size as u32);
            entries.push(web_sys::GpuBindGroupEntry::new_with_gpu_buffer_binding(
                binding, &buffer,
            ));
        }
        let bind_group = self
            .device
            .create_bind_group(&web_sys::GpuBindGroupDescriptor::new(
                &entries,
                &pipeline.get_bind_group_layout(0),
            ));
        let pass = encoder.begin_compute_pass(None);
        pass.set_pipeline(pipeline);
        // Only fails for dynamic offsets, which there are none of.
        let _ = pass.set_bind_group(0, &bind_group, None);
        pass.dispatch_workgroups(COLUMNS.div_ceil(8), Some(ROWS.div_ceil(8)), None);
        pass.end();
    }
}
