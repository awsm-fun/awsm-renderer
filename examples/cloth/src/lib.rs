//! A hanging cloth, simulated in the application's own compute passes
//! (`simulation.rs`, `simulate.wgsl`) and drawn by a custom material whose
//! vertex hook reads positions and normals from a GPU-written buffer. No vertex
//! ever passes through the CPU.
//!
//! What it takes on the renderer's side is all in [`setup`] and [`frame`]:
//!
//! - `add_gpu_written_buffer(words, true)`: the `true` keeps last frame's
//!   contents, so TAA has motion vectors for a surface that only the hook moves;
//! - `set_material_gpu_buffer`: the material's buffer slot reads it;
//! - `set_mesh_local_bounds`: culling cannot see what the hook does;
//! - `gpu_written_buffer`, every frame: where to write.
//!
//! See `docs/dynamic-materials/contract-vertex.md`.

mod simulation;

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{anyhow, Result};
use awsm_renderer::anti_alias::AntiAliasing;
use awsm_renderer::bounds::Aabb;
use awsm_renderer::camera::CameraParams;
use awsm_renderer::dynamic_materials::MaterialRegistration;
use awsm_renderer::lights::Light;
use awsm_renderer::materials::pbr::PbrMaterial;
use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialKey};
use awsm_renderer::meshes::MeshKey;
use awsm_renderer::raw_mesh::{AddMeshOpts, RawMeshData};
use awsm_renderer::shadows::LightShadowParams;
use awsm_renderer::taa::TaaConfig;
use awsm_renderer::transforms::Transform;
use awsm_renderer::{AwsmRenderer, AwsmRendererBuilder};
use awsm_renderer_core::keys::GpuWrittenBufferKey;
use awsm_renderer_core::pipeline::primitive::FrontFace;
use awsm_renderer_core::renderer::{AwsmRendererWebGpuBuilder, DeviceRequestLimits};
use awsm_renderer_materials::dynamic::DynamicMaterial;
use awsm_renderer_materials::dynamic_layout::{BufferSlotRuntime, MaterialLayout};
use awsm_renderer_materials::{FragmentInputs, ShaderIncludes};
use glam::{Mat4, Quat, Vec3};
use wasm_bindgen::prelude::*;

use simulation::{Simulation, COLUMNS, ROWS, SPACING, TOP};

/// Reads the point this vertex belongs to: positions first, then normals.
const VERTEX: &str = "
    var o: VertexDisplaceOutput;
    let at = input.material.cloth_offset + input.vertex_index * 4u;
    o.position = extras_load_vec4_f32(at).xyz;
    o.normal = extras_load_vec4_f32(at + input.material.cloth_length / 2u).xyz;
    o.tangent = input.tangent;
    return o;";

/// Lambert on both sides, with the renderer's lights and shadows.
const FRAGMENT: &str = "
    let uv = material_uv(input, 0u);
    var normal = normalize(input.world_normal);
    if (dot(normal, input.surface_to_camera) < 0.0) { normal = -normal; }
    let stripe = step(0.5, fract(uv.x * 8.0));
    let base = mix(vec3<f32>(0.55, 0.05, 0.07), vec3<f32>(0.75, 0.62, 0.42), stripe);
    var light = vec3<f32>(0.18) * (0.7 + 0.3 * normal.y);
    for (var i = 0u; i < material_pixel_light_count(input); i++) {
        let s = light_sample(material_pixel_light(input, i), normal, input.world_position);
        light += s.radiance * s.n_dot_l * material_pixel_light_shadow(input, i) / 3.14159;
    }
    return OpaqueShadingOutput(base * light, 1.0);";

struct App {
    renderer: AwsmRenderer,
    simulation: Simulation,
    drawn: GpuWrittenBufferKey,
    last_ms: Option<f64>,
    paused: bool,
    restart: bool,
}

#[wasm_bindgen(start)]
pub fn boot() {
    install_tracing();
    wasm_bindgen_futures::spawn_local(async {
        match setup().await.and_then(run) {
            Ok(()) => set_hud("cloth: click to pause, R to hang it again"),
            Err(e) => {
                set_hud(&format!("cloth: FAIL: {e:#}"));
                web_sys::console::error_1(&format!("cloth: {e:#}").into());
            }
        }
    });
}

async fn setup() -> Result<App> {
    let window = web_sys::window().ok_or_else(|| anyhow!("no window"))?;
    let canvas: web_sys::HtmlCanvasElement = window
        .document()
        .and_then(|d| d.get_element_by_id("canvas"))
        .and_then(|c| c.dyn_into().ok())
        .ok_or_else(|| anyhow!("no canvas"))?;
    let gpu = AwsmRendererWebGpuBuilder::new(window.navigator().gpu(), canvas)
        .with_device_request_limits(DeviceRequestLimits::max_all());
    let mut renderer = AwsmRendererBuilder::new(gpu)
        .with_anti_aliasing(if url_has("aa=msaa") {
            AntiAliasing::msaa4()
        } else {
            AntiAliasing::taa(TaaConfig::native())
        })
        .build()
        .await?;

    renderer.begin_load();
    renderer.insert_light(
        Light::Directional {
            color: [1.0, 0.96, 0.9],
            intensity: 3.0,
            direction: [0.45, -0.8, -0.6],
            volumetric_intensity: 0.0,
        },
        Some(LightShadowParams {
            cast: true,
            ..Default::default()
        }),
    )?;
    let mut stone = PbrMaterial::new(MaterialAlphaMode::Opaque, true);
    stone.base_color_factor = [0.35, 0.36, 0.38, 1.0];
    stone.metallic_factor = 0.0;
    stone.roughness_factor = 0.9;
    let stone = insert_material(&mut renderer, Material::Pbr(Box::new(stone)));
    let floor = Transform::IDENTITY;
    let wall = Transform {
        translation: Vec3::new(0.0, 0.0, -1.6),
        rotation: Quat::from_rotation_x(std::f32::consts::FRAC_PI_2),
        ..Transform::IDENTITY
    };
    for transform in [floor, wall] {
        add_mesh(&mut renderer, square(8.0), stone, transform)?;
    }

    // Where the simulation writes and the hook reads.
    let drawn = renderer.add_gpu_written_buffer(Simulation::DRAWN_WORDS, true)?;
    let shader_id = renderer.register_material(MaterialRegistration {
        name: "cloth".into(),
        alpha_mode: MaterialAlphaMode::Opaque,
        double_sided: true,
        layout: MaterialLayout {
            buffers: vec![BufferSlotRuntime {
                name: "cloth".into(),
            }],
            ..Default::default()
        },
        layout_hash: 0,
        wgsl_hash: 0,
        wgsl_fragment: FRAGMENT.into(),
        buffer_defaults: Vec::new(),
        uniform_defaults: Vec::new(),
        shader_includes: ShaderIncludes::all(),
        fragment_inputs: FragmentInputs::all(),
        alpha_wgsl: None,
        wgsl_vertex: Some(VERTEX.into()),
        wgsl_helpers: None,
    })?;
    let material = insert_material(
        &mut renderer,
        Material::Custom(Box::new(DynamicMaterial {
            shader_id,
            alpha_mode: MaterialAlphaMode::Opaque,
            double_sided: true,
            values: Vec::new(),
            uniform_overridden: Vec::new(),
            textures: Vec::new(),
            buffers: vec![None],
        })),
    );
    renderer.set_material_gpu_buffer(material, "cloth", Some(drawn))?;
    let cloth = add_mesh(&mut renderer, sheet(), material, Transform::IDENTITY)?;
    // Everywhere the cloth can swing.
    renderer.set_mesh_local_bounds(
        cloth,
        Some(Aabb::new(
            Vec3::new(-2.2, 0.0, -1.5),
            Vec3::new(2.2, TOP + 0.6, 2.2),
        )),
    )?;
    renderer.commit_load(|_| {}).await?;

    let simulation = Simulation::new(&renderer.gpu)?;
    Ok(App {
        renderer,
        simulation,
        drawn,
        last_ms: None,
        paused: false,
        restart: true,
    })
}

fn frame(app: &mut App, now_ms: f64) -> Result<()> {
    let seconds = app.last_ms.map_or(0.0, |last| (now_ms - last) / 1000.0);
    app.last_ms = Some(now_ms);

    // A frame that writes nothing has no motion, so a pause needs nothing else.
    if !app.paused || app.restart {
        let encoder = app.renderer.gpu.create_command_encoder(Some("Cloth"));
        if app.restart {
            app.restart = false;
            app.simulation.record_reset(&encoder);
            app.renderer.reset_gpu_written_buffer_history(app.drawn);
        }
        let drawn = app
            .renderer
            .gpu_written_buffer(app.drawn)
            .ok_or_else(|| anyhow!("the cloth's buffer is gone"))?;
        app.simulation.record(&encoder, seconds, drawn);
        // Ahead of `render()`, whose vertex hook reads it.
        app.renderer.gpu.submit_commands(&encoder.finish());
    }

    app.renderer.set_camera(
        Mat4::look_at_rh(Vec3::new(1.6, 1.9, 5.2), Vec3::new(0.0, 1.35, 0.0), Vec3::Y),
        CameraParams::perspective(40.0_f32.to_radians(), 0.1, 100.0),
    )?;
    app.renderer.update_transforms();
    app.renderer.render(None)?;
    Ok(())
}

fn run(app: App) -> Result<()> {
    let app = Rc::new(RefCell::new(app));
    let window = web_sys::window().ok_or_else(|| anyhow!("no window"))?;

    let clicked = app.clone();
    let on_click = Closure::<dyn FnMut()>::new(move || {
        let mut app = clicked.borrow_mut();
        app.paused = !app.paused;
    });
    let pressed = app.clone();
    let on_key =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |event: web_sys::KeyboardEvent| {
            if event.key().eq_ignore_ascii_case("r") {
                pressed.borrow_mut().restart = true;
            }
        });
    window.set_onclick(Some(on_click.as_ref().unchecked_ref()));
    window.set_onkeydown(Some(on_key.as_ref().unchecked_ref()));
    on_click.forget();
    on_key.forget();

    // The loop owns the app for as long as the page lives.
    type Frame = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;
    let next: Frame = Rc::default();
    let again = next.clone();
    *next.borrow_mut() = Some(Closure::new(move |now_ms: f64| {
        if let Err(e) = frame(&mut app.borrow_mut(), now_ms) {
            set_hud(&format!("cloth: FAIL: {e:#}"));
            return;
        }
        if let Some(callback) = again.borrow().as_ref() {
            request_frame(callback);
        }
    }));
    if let Some(callback) = next.borrow().as_ref() {
        request_frame(callback);
    }
    Ok(())
}

fn request_frame(callback: &Closure<dyn FnMut(f64)>) {
    let _ = awsm_renderer::web_global::request_animation_frame(callback.as_ref().unchecked_ref());
}

fn insert_material(renderer: &mut AwsmRenderer, material: Material) -> MaterialKey {
    renderer.materials.insert(
        material,
        &renderer.textures,
        &renderer.dynamic_materials,
        &renderer.extras_pool,
    )
}

fn add_mesh(
    renderer: &mut AwsmRenderer,
    mesh: RawMeshData,
    material: MaterialKey,
    transform: Transform,
) -> Result<MeshKey> {
    let transform = renderer.transforms.insert(transform, None);
    let geometry = renderer.register_geometry(mesh.into_geometry_source(FrontFace::Ccw));
    Ok(renderer.add_mesh(geometry, material, transform, AddMeshOpts::default())?)
}

fn square(half: f32) -> RawMeshData {
    RawMeshData {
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
    }
}

/// The flat sheet. The hook replaces its positions and normals; the triangles,
/// the UVs and the order of the vertices are what matters.
fn sheet() -> RawMeshData {
    let mut mesh = RawMeshData {
        normals: Some(vec![[0.0, 0.0, 1.0]; (COLUMNS * ROWS) as usize]),
        ..Default::default()
    };
    let mut uvs = Vec::new();
    for y in 0..ROWS {
        for x in 0..COLUMNS {
            mesh.positions.push([
                (x as f32 - (COLUMNS - 1) as f32 * 0.5) * SPACING,
                TOP - y as f32 * SPACING,
                0.0,
            ]);
            uvs.push([
                x as f32 / (COLUMNS - 1) as f32,
                y as f32 / (ROWS - 1) as f32,
            ]);
            if x + 1 < COLUMNS && y + 1 < ROWS {
                let i = y * COLUMNS + x;
                let below = i + COLUMNS;
                mesh.indices
                    .extend([i, below, i + 1, i + 1, below, below + 1]);
            }
        }
    }
    mesh.uv_sets = vec![uvs];
    mesh
}

fn set_hud(text: &str) {
    if let Some(hud) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("hud"))
    {
        hud.set_text_content(Some(text));
    }
}

fn url_has(flag: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .is_some_and(|search| search.trim_start_matches('?').split('&').any(|p| p == flag))
}

fn install_tracing() {
    use tracing_subscriber::prelude::*;
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .without_time()
        .with_writer(tracing_web::MakeWebConsoleWriter::new())
        .with_target(false);
    let _ = tracing_subscriber::registry().with(fmt_layer).try_init();
}
