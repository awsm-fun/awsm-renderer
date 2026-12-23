//! Check 28: buffers the application writes in its own compute passes and a
//! custom material's vertex hook reads.

use anyhow::{anyhow, Result};
use awsm_renderer::anti_alias::{AntiAliasing, TaaVelocityPath};
use awsm_renderer::bounds::Aabb;
use awsm_renderer::dynamic_materials::MaterialRegistration;
use awsm_renderer::lights::Light;
use awsm_renderer::materials::pbr::PbrMaterial;
use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialKey};
use awsm_renderer::meshes::MeshKey;
use awsm_renderer::raw_mesh::{AddMeshOpts, RawMeshData};
use awsm_renderer::render::RenderHooks;
use awsm_renderer::shadows::LightShadowParams;
use awsm_renderer::taa::TaaConfig;
use awsm_renderer::transforms::Transform;
use awsm_renderer::AwsmRenderer;
use awsm_renderer_core::buffers::{extract_buffer_vec, BufferDescriptor, BufferUsage};
use awsm_renderer_core::command::CommandEncoder;
use awsm_renderer_core::keys::GpuWrittenBufferKey;
use awsm_renderer_core::pipeline::primitive::FrontFace;
use awsm_renderer_materials::dynamic::{DynamicBufferBinding, DynamicMaterial};
use awsm_renderer_materials::dynamic_layout::{
    BufferSlotRuntime, FieldType, MaterialLayout, UniformFieldRuntime, UniformValue,
};
use awsm_renderer_materials::{FragmentInputs, MaterialShaderId, ShaderIncludes};
use glam::{Mat4, Vec3};

use crate::checks::{
    base_features, pop_validation_scope, push_validation_scope, read_canvas_pixel,
    with_validated_renderer,
};
use crate::harness::{create_renderer_with_msaa, destroy_renderer, next_frame, set_camera};

/// The pass a hook-displaced surface is drawn in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alpha {
    Opaque,
    Mask,
    Blend,
}

impl Alpha {
    pub const ALL: [Self; 3] = [Self::Opaque, Self::Mask, Self::Blend];

    pub fn name(self) -> &'static str {
        match self {
            Self::Opaque => "opaque",
            Self::Mask => "mask",
            Self::Blend => "blend",
        }
    }

    fn mode(self) -> MaterialAlphaMode {
        match self {
            Self::Opaque => MaterialAlphaMode::Opaque,
            Self::Mask => MaterialAlphaMode::Mask { cutoff: 0.5 },
            Self::Blend => MaterialAlphaMode::Blend,
        }
    }
}

/// Half the side of the displaced quads.
const HALF: f32 = 0.4;

/// A compute pass that sets the four `vec4`s of a quad's offsets (or any
/// buffer's first words) from a WGSL expression of the word index `i`.
#[derive(Clone)]
struct Writer {
    device: web_sys::GpuDevice,
    pipeline: web_sys::GpuComputePipeline,
}

impl Writer {
    /// `value` gives the word `i` as a `u32`; `words` of them are written.
    fn new(renderer: &AwsmRenderer, words: u32, value: &str) -> Self {
        let code = format!(
            "@group(0) @binding(0) var<storage, read_write> out: array<u32>;
             @compute @workgroup_size(64)
             fn main(@builtin(global_invocation_id) id: vec3<u32>) {{
                 let i = id.x;
                 if (i < {words}u && i < arrayLength(&out)) {{ out[i] = {value}; }}
             }}"
        );
        let device = renderer.gpu.device.clone();
        let module = device.create_shader_module(&web_sys::GpuShaderModuleDescriptor::new(&code));
        let pipeline = device.create_compute_pipeline(&web_sys::GpuComputePipelineDescriptor::new(
            &wasm_bindgen::JsValue::from_str("auto").into(),
            &web_sys::GpuProgrammableStage::new(&module),
        ));
        Self { device, pipeline }
    }

    /// Writes `offset` for each of a quad's four vertices.
    fn offsets(renderer: &AwsmRenderer, offset: Vec3) -> Self {
        let [x, y, z] = offset.to_array();
        Self::new(
            renderer,
            16,
            &format!("bitcast<u32>(vec4<f32>({x:?}, {y:?}, {z:?}, 0.0)[i % 4u])"),
        )
    }

    /// Writes `offset` plus `spread` metres outwards along x and z, which is
    /// a different offset for each corner of [`add_quad`]'s quad.
    fn spread(renderer: &AwsmRenderer, offset: Vec3, spread: f32) -> Self {
        let [x, y, z] = offset.to_array();
        Self::new(
            renderer,
            16,
            &format!(
                "bitcast<u32>(vec4<f32>(
                    {x:?} + select(-{spread:?}, {spread:?}, i / 4u == 1u || i / 4u == 2u),
                    {y:?},
                    {z:?} + select(-{spread:?}, {spread:?}, i / 4u < 2u),
                    0.0)[i % 4u])"
            ),
        )
    }

    fn record(
        &self,
        encoder: &CommandEncoder,
        target: awsm_renderer::dynamic_materials::extras_pool::GpuWrittenBuffer,
    ) {
        let binding = web_sys::GpuBufferBinding::new(target.buffer);
        binding.set_offset(target.offset as u32);
        binding.set_size(target.size as u32);
        let entry = web_sys::GpuBindGroupEntry::new_with_gpu_buffer_binding(0, &binding);
        let bind_group = self
            .device
            .create_bind_group(&web_sys::GpuBindGroupDescriptor::new(
                &[entry],
                &self.pipeline.get_bind_group_layout(0),
            ));
        let pass = encoder.begin_compute_pass(None);
        pass.set_pipeline(&self.pipeline);
        let _ = pass.set_bind_group(0, &bind_group, None);
        pass.dispatch_workgroups(4, None, None);
        pass.end();
    }

    /// Records and submits the pass on its own, ahead of the next `render()`.
    fn submit(&self, renderer: &AwsmRenderer, key: GpuWrittenBufferKey) -> Result<()> {
        let target = renderer
            .gpu_written_buffer(key)
            .ok_or_else(|| anyhow!("no buffer behind the key"))?;
        let encoder = renderer.gpu.create_command_encoder(Some("simulation"));
        self.record(&encoder, target);
        renderer.gpu.submit_commands(&encoder.finish());
        Ok(())
    }
}

/// `words` words of `buffer` from byte `offset`.
async fn read_words(
    renderer: &AwsmRenderer,
    buffer: &web_sys::GpuBuffer,
    offset: usize,
    words: usize,
) -> Result<Vec<u32>> {
    let readback = renderer
        .gpu
        .create_buffer(
            &BufferDescriptor::new(
                Some("gpu-buffers readback"),
                words * 4,
                BufferUsage::new().with_copy_dst().with_map_read(),
            )
            .into(),
        )
        .map_err(|e| anyhow!("create_buffer: {e}"))?;
    let encoder = renderer.gpu.create_command_encoder(None);
    encoder
        .copy_buffer_to_buffer(buffer, offset as u32, &readback, 0, words as u32 * 4)
        .map_err(|e| anyhow!("copy_buffer_to_buffer: {e}"))?;
    renderer.gpu.submit_commands(&encoder.finish());
    let bytes = extract_buffer_vec(&readback, Some(words as u32 * 4))
        .await
        .map_err(|e| anyhow!("readback: {e}"))?;
    readback.destroy();
    Ok(bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect())
}

/// Registers the material whose hook adds the `vec4` at `vertex_index` of its
/// `offsets` buffer to the position.
fn register(renderer: &mut AwsmRenderer, alpha: Alpha) -> Result<MaterialShaderId> {
    let name = format!("gpu_moved_{}", alpha.name());
    let fragment = match alpha {
        Alpha::Blend => "return TransparentShadingOutput(vec4<f32>(input.material.tint, 1.0));",
        _ => "return OpaqueShadingOutput(input.material.tint, 1.0);",
    };
    renderer
        .register_material(MaterialRegistration {
            name,
            alpha_mode: alpha.mode(),
            double_sided: true,
            layout: MaterialLayout {
                uniforms: vec![UniformFieldRuntime {
                    name: "tint".into(),
                    ty: FieldType::Color3,
                }],
                textures: Vec::new(),
                buffers: vec![BufferSlotRuntime {
                    name: "offsets".into(),
                }],
            },
            layout_hash: 1,
            wgsl_hash: 1,
            wgsl_fragment: fragment.into(),
            buffer_defaults: Vec::new(),
            uniform_defaults: Vec::new(),
            shader_includes: ShaderIncludes::all(),
            fragment_inputs: FragmentInputs::all(),
            alpha_wgsl: (alpha == Alpha::Mask).then(|| {
                // Always 1, but only if the slot can be read here too.
                "let word = extras_load_f32(input.material.offsets_offset + 3u);
                     return select(0.0, 1.0, word == 0.0);"
                    .into()
            }),
            wgsl_vertex: Some(
                "var o: VertexDisplaceOutput;
                 o.position = input.position;
                 if (input.material.offsets_length > 0u) {
                     o.position += extras_load_vec4_f32(
                         input.material.offsets_offset + input.vertex_index * 4u).xyz;
                 }
                 o.normal = input.normal;
                 o.tangent = input.tangent;
                 return o;"
                    .into(),
            ),
            wgsl_helpers: None,
        })
        .map_err(|e| anyhow!("register_material: {e}"))
}

fn custom(shader_id: MaterialShaderId, alpha: Alpha, tint: [f32; 3]) -> Material {
    Material::Custom(Box::new(DynamicMaterial {
        shader_id,
        alpha_mode: alpha.mode(),
        double_sided: true,
        values: vec![UniformValue::Color3(tint)],
        uniform_overridden: vec![true],
        textures: Vec::new(),
        buffers: vec![None],
    }))
}

pub(crate) fn insert_material(renderer: &mut AwsmRenderer, material: Material) -> MaterialKey {
    renderer.upload_dynamic_material_buffers(&material);
    renderer.materials.insert(
        material,
        &renderer.textures,
        &renderer.dynamic_materials,
        &renderer.extras_pool,
    )
}

/// A quad facing up around `center`.
fn add_quad(
    renderer: &mut AwsmRenderer,
    material: MaterialKey,
    center: Vec3,
    half: f32,
) -> Result<MeshKey> {
    let transform = renderer.transforms.insert(
        Transform {
            translation: center,
            ..Transform::IDENTITY
        },
        None,
    );
    let quad = RawMeshData {
        positions: vec![
            [-half, 0.0, half],
            [half, 0.0, half],
            [half, 0.0, -half],
            [-half, 0.0, -half],
        ],
        normals: Some(vec![[0.0, 1.0, 0.0]; 4]),
        uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
        indices: vec![0, 1, 2, 0, 2, 3],
        ..Default::default()
    };
    let geometry = renderer.register_geometry(quad.into_geometry_source(FrontFace::Ccw));
    renderer
        .add_mesh(geometry, material, transform, AddMeshOpts::default())
        .map_err(|e| anyhow!("add_mesh: {e}"))
}

/// A hook-displaced quad with its own material and buffer.
fn add_moved_quad(
    renderer: &mut AwsmRenderer,
    shader_id: MaterialShaderId,
    alpha: Alpha,
    tint: [f32; 3],
    center: Vec3,
    history: bool,
) -> Result<(MeshKey, GpuWrittenBufferKey)> {
    let material = insert_material(renderer, custom(shader_id, alpha, tint));
    let mesh = add_quad(renderer, material, center, HALF)?;
    let buffer = renderer
        .add_gpu_written_buffer(16, history)
        .map_err(|e| anyhow!("add_gpu_written_buffer: {e}"))?;
    renderer
        .set_material_gpu_buffer(material, "offsets", Some(buffer))
        .map_err(|e| anyhow!("set_material_gpu_buffer: {e}"))?;
    Ok((mesh, buffer))
}

/// Bounds that hold a quad wherever the checks move it.
fn wide_bounds() -> Option<Aabb> {
    Some(Aabb::new(Vec3::splat(-4.0), Vec3::splat(4.0)))
}

pub(crate) async fn commit(renderer: &mut AwsmRenderer) -> Result<()> {
    renderer
        .commit_load(|_| {})
        .await
        .map(|_| ())
        .map_err(|e| anyhow!("commit_load: {e}"))
}

const EYE: Vec3 = Vec3::new(0.0, 5.0, 4.0);

fn view_projection(canvas: &web_sys::HtmlCanvasElement) -> Mat4 {
    let aspect = canvas.width() as f32 / canvas.height() as f32;
    Mat4::perspective_rh(45.0_f32.to_radians(), aspect, 0.1, 100.0)
        * Mat4::look_at_rh(EYE, Vec3::ZERO, Vec3::Y)
}

/// Where a world point lands, in UV units.
fn uv(canvas: &web_sys::HtmlCanvasElement, at: Vec3) -> (f32, f32) {
    let ndc = view_projection(canvas).project_point3(at);
    (ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5)
}

fn draw(renderer: &mut AwsmRenderer, hooks: Option<&RenderHooks>) -> Result<()> {
    set_camera(renderer, EYE, Vec3::ZERO, 1.0)?;
    renderer.update_transforms();
    renderer.render(hooks).map_err(|e| anyhow!("render: {e}"))
}

/// The colour of world points after a few still frames, read in the task of
/// the render that drew them.
pub(crate) async fn colors<const N: usize>(
    renderer: &mut AwsmRenderer,
    canvas: &web_sys::HtmlCanvasElement,
    points: [Vec3; N],
) -> Result<[[u8; 4]; N]> {
    for _ in 0..8 {
        draw(renderer, None)?;
        next_frame().await;
    }
    draw(renderer, None)?;
    let mut out = [[0; 4]; N];
    for (color, at) in out.iter_mut().zip(points) {
        let (u, v) = uv(canvas, at);
        let x = (u * canvas.width() as f32) as i32;
        let y = (v * canvas.height() as f32) as i32;
        *color = read_canvas_pixel(canvas, x, y)?;
    }
    Ok(out)
}

/// What the buffers hold: zeros at first, then what compute wrote, whatever
/// happens to the pool and to the CPU slots around them.
pub async fn contents() -> Result<String> {
    const WORDS: usize = 64;
    const CPU_WORDS: usize = 200;

    async fn read(renderer: &AwsmRenderer, key: GpuWrittenBufferKey) -> Result<Vec<u32>> {
        let slice = renderer
            .gpu_written_buffer(key)
            .ok_or_else(|| anyhow!("no buffer behind the key"))?;
        read_words(renderer, slice.buffer, slice.offset, WORDS).await
    }

    with_validated_renderer(async |renderer, _| {
        let shader_id = register(renderer, Alpha::Opaque)?;
        let with_words = |words: &[u32]| {
            let mut material = custom(shader_id, Alpha::Opaque, [1.0; 3]);
            if let Material::Custom(dm) = &mut material {
                dm.buffers = vec![Some(DynamicBufferBinding::Words(words.to_vec()))];
            }
            material
        };
        let mut words: Vec<u32> = (0..CPU_WORDS as u32).collect();
        let cpu_material = insert_material(renderer, with_words(&words));

        let a = renderer
            .add_gpu_written_buffer(WORDS as u32, true)
            .map_err(|e| anyhow!("add_gpu_written_buffer: {e}"))?;
        if read(renderer, a).await? != vec![0; WORDS] {
            return Err(anyhow!("a new buffer is not zeroed"));
        }
        let pattern: Vec<u32> = (0..WORDS as u32).map(|i| 0xA000_0000 + i * 3).collect();
        Writer::new(renderer, WORDS as u32, "0xA0000000u + i * 3u").submit(renderer, a)?;
        if read(renderer, a).await? != pattern {
            return Err(anyhow!("compute wrote something else"));
        }

        // Growth: the contents move to a new buffer, the old one is dead.
        let old = renderer.gpu_written_buffer(a).unwrap().buffer.clone();
        let b = renderer
            .add_gpu_written_buffer(renderer.extras_pool.capacity_words() + 1, false)
            .map_err(|e| anyhow!("growing: {e}"))?;
        let slice = renderer.gpu_written_buffer(a).unwrap();
        if *slice.buffer == old {
            return Err(anyhow!("the pool did not grow"));
        }
        let stale = awsm_renderer::dynamic_materials::extras_pool::GpuWrittenBuffer {
            buffer: &old,
            ..slice
        };
        push_validation_scope(renderer)?;
        let encoder = renderer.gpu.create_command_encoder(None);
        Writer::new(renderer, WORDS as u32, "7u").record(&encoder, stale);
        renderer.gpu.submit_commands(&encoder.finish());
        if pop_validation_scope(renderer).await?.is_none() {
            return Err(anyhow!("a write to the replaced buffer went unnoticed"));
        }
        if read(renderer, b).await? != vec![0; WORDS] {
            return Err(anyhow!("the buffer that grew the pool is not zeroed"));
        }

        // Edits of the CPU slot next to it.
        let mut edits: Vec<(&str, Vec<u32>)> = vec![("no edit", words.clone())];
        words[150] = 9_999;
        edits.push(("one word at a nonzero offset", words.clone()));
        for i in 0..33 {
            words[i * 6] ^= 0x5555;
        }
        edits.push(("33 disjoint words", words.clone()));
        words.iter_mut().for_each(|w| *w = w.wrapping_mul(31) + 7);
        edits.push(("every word", words.clone()));
        words.extend(0..5_000);
        edits.push(("a longer array", words.clone()));
        for (what, words) in &edits {
            renderer.upload_dynamic_material_buffers(&with_words(words));
            let (offset, length) = renderer
                .extras_pool
                .slice_for(shader_id, 0)
                .ok_or_else(|| anyhow!("{what}: no CPU slice"))?;
            let pool = renderer.gpu_written_buffer(a).unwrap().buffer.clone();
            let got = read_words(renderer, &pool, offset as usize * 4, length as usize).await?;
            if got != *words {
                return Err(anyhow!("{what}: the CPU slot holds something else"));
            }
            if read(renderer, a).await? != pattern {
                return Err(anyhow!("{what}: the GPU-written words changed"));
            }
        }

        // Handles.
        let unknown_slot = renderer.set_material_gpu_buffer(cpu_material, "nope", Some(a));
        let removed = renderer.remove_gpu_written_buffer(a);
        let again = renderer.remove_gpu_written_buffer(a);
        let stale_key = renderer.set_material_gpu_buffer(cpu_material, "offsets", Some(a));
        let empty = renderer.add_gpu_written_buffer(0, false);
        if unknown_slot.is_ok() || stale_key.is_ok() || empty.is_ok() || !removed || again {
            return Err(anyhow!(
                "accepted: unknown slot {}, removed key {}, no words {}; removed {removed}, twice {again}",
                unknown_slot.is_ok(),
                stale_key.is_ok(),
                empty.is_ok()
            ));
        }
        let recycled = renderer
            .add_gpu_written_buffer(WORDS as u32, false)
            .map_err(|e| anyhow!("add after a removal: {e}"))?;
        if read(renderer, recycled).await? != vec![0; WORDS] {
            return Err(anyhow!("a recycled buffer is not zeroed"));
        }
        Ok(format!(
            "kept through growth to {} words and {} CPU edits; replaced buffer refused",
            renderer.extras_pool.capacity_words(),
            edits.len()
        ))
    })
    .await
}

/// Two quads float over a lit ground, drawn by two materials of one shader
/// with a buffer each. Compute moves them and the pictures and shadows of
/// both must be where it put them, and no longer where they were.
pub async fn moves_surface(alpha: Alpha) -> Result<String> {
    // The light slants along +X: a quad 1 m up shades the ground 1 m over.
    const SHADOW: Vec3 = Vec3::new(1.0, -1.0, 0.0);
    const RED: Vec3 = Vec3::new(-1.0, 1.0, 1.0);
    const GREEN: Vec3 = Vec3::new(1.0, 1.0, -1.0);
    const MOVE: Vec3 = Vec3::new(0.0, 0.0, 2.0);

    with_validated_renderer(async |renderer, canvas| {
        renderer.begin_load();
        renderer
            .insert_light(
                Light::Directional {
                    color: [1.0; 3],
                    intensity: 3.0,
                    direction: [1.0, -1.0, 0.0],
                    volumetric_intensity: 0.0,
                },
                Some(LightShadowParams {
                    cast: true,
                    ..Default::default()
                }),
            )
            .map_err(|e| anyhow!("insert_light: {e}"))?;
        let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, true);
        pbr.base_color_factor = [0.5, 0.5, 0.5, 1.0];
        pbr.metallic_factor = 0.0;
        pbr.roughness_factor = 1.0;
        let ground = insert_material(renderer, Material::Pbr(Box::new(pbr)));
        add_quad(renderer, ground, Vec3::ZERO, 6.0)?;

        let shader_id = register(renderer, alpha)?;
        let (red_mesh, red) =
            add_moved_quad(renderer, shader_id, alpha, [1.0, 0.0, 0.0], RED, false)?;
        let (green_mesh, green) =
            add_moved_quad(renderer, shader_id, alpha, [0.0, 1.0, 0.0], GREEN, false)?;
        for mesh in [red_mesh, green_mesh] {
            renderer
                .set_mesh_local_bounds(mesh, wide_bounds())
                .map_err(|e| anyhow!("set_mesh_local_bounds: {e}"))?;
        }
        commit(renderer).await?;

        let red_at = |c: [u8; 4]| c[0] > 150 && c[1] < 60;
        let green_at = |c: [u8; 4]| c[1] > 150 && c[0] < 60;
        // Red moves by -z, green by +z: each has read its own buffer.
        let points = [
            RED,
            RED - MOVE,
            GREEN,
            GREEN + MOVE,
            RED + SHADOW,
            RED - MOVE + SHADOW,
            GREEN + SHADOW,
            GREEN + MOVE + SHADOW,
        ];
        let check = |stage: &str, c: [[u8; 4]; 8], moved: bool| -> Result<String> {
            let (here, there) = if moved { (1, 0) } else { (0, 1) };
            // Shadows are judged against the same ground point without one.
            let [red_shade, red_lit, green_shade, green_lit] =
                [c[4 + here], c[4 + there], c[6 + here], c[6 + there]].map(|c| c[1] as i32);
            let detail =
                format!("{stage}: shaded/lit {red_shade}/{red_lit} and {green_shade}/{green_lit}");
            let pictures = red_at(c[here])
                && !red_at(c[there])
                && green_at(c[2 + here])
                && !green_at(c[2 + there]);
            let shadows = red_shade + 25 < red_lit && green_shade + 25 < green_lit;
            // Blended surfaces cast no shadow in this renderer.
            if !pictures || shadows != (alpha != Alpha::Blend) {
                return Err(anyhow!("{detail}; {c:?}"));
            }
            Ok(detail)
        };
        let still = check("still", colors(renderer, canvas, points).await?, false)?;
        // Red also grows, by an offset of its own for each corner.
        Writer::spread(renderer, -MOVE, 0.2).submit(renderer, red)?;
        Writer::offsets(renderer, MOVE).submit(renderer, green)?;
        let moved = check("moved", colors(renderer, canvas, points).await?, true)?;
        let corner = |x, z| RED - MOVE + Vec3::new(x, 0.0, z);
        let corners = [
            corner(0.5, 0.5),
            corner(-0.5, 0.5),
            corner(0.5, -0.5),
            corner(-0.5, -0.5),
        ];
        let corners = colors(renderer, canvas, corners).await?;
        if !corners.into_iter().all(red_at) {
            return Err(anyhow!(
                "{moved}; but not each corner by its own offset: {corners:?}"
            ));
        }
        Ok(format!("{still}; {moved}"))
    })
    .await
}

/// A quad authored far outside the view that compute moves into it: culled by
/// its authored shape, drawn with the bounds the application gives.
pub async fn bounds() -> Result<String> {
    const AWAY: Vec3 = Vec3::new(60.0, 0.0, 0.0);
    with_validated_renderer(async |renderer, canvas| {
        renderer.begin_load();
        let shader_id = register(renderer, Alpha::Opaque)?;
        let (mesh, buffer) = add_moved_quad(
            renderer,
            shader_id,
            Alpha::Opaque,
            [1.0, 0.0, 0.0],
            AWAY,
            false,
        )?;
        commit(renderer).await?;
        Writer::offsets(renderer, -AWAY).submit(renderer, buffer)?;
        let mut seen = Vec::new();
        for bounds in [
            None,
            Some(Aabb::new(
                -AWAY - Vec3::splat(HALF),
                -AWAY + Vec3::splat(HALF),
            )),
            None,
        ] {
            renderer
                .set_mesh_local_bounds(mesh, bounds)
                .map_err(|e| anyhow!("set_mesh_local_bounds: {e}"))?;
            let [color] = colors(renderer, canvas, [Vec3::ZERO]).await?;
            seen.push(color[0] > 150 && color[1] < 60);
        }
        // Without the buffer the hook leaves the quad where it was authored.
        renderer
            .set_mesh_local_bounds(mesh, Some(Aabb::new(Vec3::splat(-61.0), Vec3::splat(61.0))))
            .map_err(|e| anyhow!("set_mesh_local_bounds: {e}"))?;
        for removed in [false, true] {
            if removed {
                renderer.remove_gpu_written_buffer(buffer);
            }
            let [color] = colors(renderer, canvas, [Vec3::ZERO]).await?;
            seen.push(color[0] > 150 && color[1] < 60);
        }
        let detail = format!(
            "drawn without, with and again without bounds: {:?}, with the buffer and once it is removed: {:?}",
            &seen[..3],
            &seen[3..]
        );
        if seen != [false, true, false, true, false] {
            return Err(anyhow!("{detail}"));
        }
        Ok(detail)
    })
    .await
}

/// The motion vectors of a surface that compute moves, under a still camera,
/// for an opaque and a masked material: none in its first frame, then
/// `A -> B`, none while the simulation is skipped, `B -> C`, and none for a
/// jump the application announced.
pub async fn velocity(fallback: bool) -> Result<String> {
    let (mut renderer, canvas) = create_renderer_with_msaa(base_features(), false).await?;
    push_validation_scope(&renderer)?;
    let out = velocity_on(&mut renderer, &canvas, fallback).await;
    let error = pop_validation_scope(&renderer).await;
    destroy_renderer(renderer);
    let out = out?;
    match error? {
        Some(message) => Err(anyhow!("GPU validation error: {message}")),
        None => Ok(out),
    }
}

async fn velocity_on(
    renderer: &mut AwsmRenderer,
    canvas: &web_sys::HtmlCanvasElement,
    fallback: bool,
) -> Result<String> {
    const A: Vec3 = Vec3::new(0.0, 0.0, 0.5);
    const B: Vec3 = Vec3::new(0.3, 0.1, 0.4);
    const C: Vec3 = Vec3::new(0.1, 0.3, 0.6);
    const D: Vec3 = Vec3::new(-0.2, 0.0, -0.6);
    /// A quarter of a pixel at 800 wide.
    const TOLERANCE: f32 = 0.0003;

    let path = if fallback {
        TaaVelocityPath::PrepReconstruction
    } else {
        TaaVelocityPath::GeometryTarget
    };
    renderer.set_taa_velocity_path_override(Some(path));
    renderer
        .set_anti_aliasing(AntiAliasing::taa(TaaConfig::native()))
        .await
        .map_err(|e| anyhow!("set_anti_aliasing: {e}"))?;
    if renderer.taa_velocity_path() != path || renderer.anti_aliasing.taa.is_none() {
        return Err(anyhow!(
            "wanted TAA with {path:?}, have {:?}: {:?}",
            renderer.taa_velocity_path(),
            renderer.taa_fallback_reason()
        ));
    }

    renderer.begin_load();
    let mut quads = Vec::new();
    for (alpha, center) in [
        (Alpha::Opaque, Vec3::new(-1.0, 0.0, 0.0)),
        (Alpha::Mask, Vec3::new(1.0, 0.0, 0.0)),
    ] {
        let shader_id = register(renderer, alpha)?;
        let (mesh, buffer) =
            add_moved_quad(renderer, shader_id, alpha, [0.8, 0.4, 0.2], center, true)?;
        renderer
            .set_mesh_local_bounds(mesh, wide_bounds())
            .map_err(|e| anyhow!("set_mesh_local_bounds: {e}"))?;
        quads.push((alpha, center, buffer));
    }
    commit(renderer).await?;
    // Frames before the quads can be judged: the buffers are written at once,
    // so their first drawn contents are the zeros of a new buffer.
    let steps = [
        ("A", Some(A), A, A, true),
        ("B", Some(B), B, A, false),
        ("skip", None, B, B, false),
        ("C", Some(C), C, B, false),
        ("D reset", Some(D), D, D, true),
        ("still", Some(D), D, D, false),
    ];
    let mut worst = 0.0_f32;
    let mut seen = Vec::new();
    for (step, write, now, before, reset) in steps {
        // In the `first_pass` hook, the other place a simulation can live.
        let hooks = write.map(|offset| {
            let writer = Writer::offsets(renderer, offset);
            let buffers: Vec<_> = quads.iter().map(|(_, _, buffer)| *buffer).collect();
            RenderHooks {
                first_pass: Some(Box::new(move |ctx| {
                    for target in buffers.iter().filter_map(|k| ctx.gpu_written_buffer(*k)) {
                        writer.record(&ctx.command_encoder, target);
                    }
                    Ok(())
                })),
                ..Default::default()
            }
        });
        if reset {
            for (_, _, buffer) in &quads {
                renderer.reset_gpu_written_buffer_history(*buffer);
            }
        }
        // The history must survive the pool growing.
        if step == "C" {
            renderer
                .add_gpu_written_buffer(renderer.extras_pool.capacity_words() + 1, false)
                .map_err(|e| anyhow!("growing: {e}"))?;
        }
        draw(renderer, hooks.as_ref())?;
        let (width, height, velocity) = renderer
            .debug_read_velocity()
            .await
            .map_err(|e| anyhow!("debug_read_velocity: {e}"))?;
        for (alpha, center, _) in &quads {
            let (u, v) = uv(canvas, *center + now);
            let (pu, pv) = uv(canvas, *center + before);
            let x = (u * width as f32) as usize;
            let y = (v * height as f32) as usize;
            let i = (y * width as usize + x) * 2;
            let got = (velocity[i], velocity[i + 1]);
            let want = (u - pu, v - pv);
            let error = (got.0 - want.0).abs().max((got.1 - want.1).abs());
            worst = worst.max(error);
            if step == "B" {
                seen.push(format!("{} {:.4},{:.4}", alpha.name(), got.0, got.1));
            }
            if error > TOLERANCE {
                return Err(anyhow!(
                    "{alpha:?} at {step}: velocity {got:?}, want {want:?}"
                ));
            }
        }
        next_frame().await;
    }
    Ok(format!(
        "A->B {}; {} steps, largest error {worst:.5} UV",
        seen.join(" and "),
        steps.len()
    ))
}
