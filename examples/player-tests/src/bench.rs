//! `?bench=<scene>`: how long a frame takes, on a scene made in code.
//!
//! | Scene | What it stresses |
//! |---|---|
//! | `draws` | 2400 small meshes of their own, 6 shapes, 24 materials, one light: the CPU |
//! | `lights` | 260 large overlapping meshes with normal maps, 64 point lights and a sun with shadows: the GPU |
//! | `blend` | 260 large overlapping blended meshes in front of 65 opaque ones, a sun: transparency |
//!
//! `three-bench.html` draws the first two with three.js, as a reference:
//! change both together. Frames are not drawn one per display refresh but in
//! batches, as fast as they go, so the GPU stays busy at a constant clock and
//! the time per frame doesn't stop at the refresh rate.
//!
//! The result is one `BENCH {…}` line in the console, also in
//! `window.__bench`, in milliseconds per frame:
//!
//! - `cpu`: `render()` and the updates before it, on this thread
//! - `frame`: from the first frame of a batch to the GPU finishing its last
//!   one. It is as long as the slowest of this thread, the browser's GPU
//!   process and the GPU
//! - `gpu`: the GPU's own timestamps (`gpu_frame_timing`), 0 without them
//!
//! Other parameters: `path=forward|visibility`, `prepass=1`, `msaa=0`, `canvas=WxH`,
//! `transparency=weighted_blended`, `seconds=N`, `normals=0` (no normal maps), `mr=1` (a metallic-roughness
//! texture on every material), `detail=1` (detail maps for colour, normal and roughness on every material), `arrays=N`
//! (N more arrays in the texture pool).

use anyhow::{anyhow, Result};
use awsm_renderer::debug::TimingTier;
use awsm_renderer::features::{OpaquePath, RendererFeatures};
use awsm_renderer::lights::Light;
use awsm_renderer::materials::pbr::{PbrMaterial, PbrMaterialSecondaryMaps};
use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialKey, MaterialTexture};
use awsm_renderer::profiling::gpu_frame_timing;
use awsm_renderer::raw_mesh::{AddMeshOpts, RawMeshData};
use awsm_renderer::shadows::LightShadowParams;
use awsm_renderer::textures::{SamplerCacheKey, TextureKey};
use awsm_renderer::transforms::Transform;
use awsm_renderer::transparency::Transparency;
use awsm_renderer::AwsmRenderer;
use awsm_renderer_core::pipeline::primitive::FrontFace;
use awsm_renderer_core::sampler::{AddressMode, FilterMode, MipmapFilterMode};
use awsm_renderer_core::texture::mipmap::MipmapTextureKind;
use awsm_renderer_core::texture::texture_pool::TextureColorInfo;
use glam::{Quat, Vec3};
use std::f32::consts::{PI, TAU};
use wasm_bindgen::JsValue;

use crate::harness::{create_renderer_sized, now_ms, set_camera, url_flag_value};
use crate::report::set_hud;

/// Frames sent to the GPU before waiting for it.
const BATCH: usize = 8;

pub async fn run(name: &str) -> Result<()> {
    let forward = url_flag_value("path").as_deref() != Some("visibility");
    let msaa = url_flag_value("msaa").as_deref() != Some("0");
    let seconds: f64 = url_flag_value("seconds")
        .and_then(|v| v.parse().ok())
        .unwrap_or(8.0);
    let size = url_flag_value("canvas")
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((1280, 720));
    let features = RendererFeatures {
        opaque_path: if forward {
            OpaquePath::Forward
        } else {
            OpaquePath::Visibility
        },
        forward_depth_prepass: url_flag_value("prepass").as_deref() == Some("1"),
        ..Default::default()
    };
    let (mut renderer, _canvas) =
        create_renderer_sized(features, msaa, Default::default(), size).await?;
    let radius = match name {
        "draws" => draws(&mut renderer).await?,
        "lights" => lights(&mut renderer).await?,
        "blend" => blend(&mut renderer).await?,
        other => return Err(anyhow!("no bench scene {other:?}: draws, lights or blend")),
    };
    let weighted = url_flag_value("transparency").as_deref() == Some("weighted_blended");
    if weighted {
        renderer
            .set_transparency(Transparency::WeightedBlended)
            .await
            .map_err(|e| anyhow!("set_transparency: {e}"))?;
    }
    renderer.logging.gpu = TimingTier::Frame;
    batches(&mut renderer, radius, 1500.0).await?; // warm up

    let gpu_before = gpu_frame_timing();
    let (cpu, frame, frames) = batches(&mut renderer, radius, seconds * 1000.0).await?;
    let gpu = match (gpu_before, gpu_frame_timing()) {
        (Some(a), Some(b)) if b.count > a.count => {
            (b.total_ms - a.total_ms) / (b.count - a.count) as f64
        }
        _ => 0.0,
    };
    // Always end on the same picture, to compare two builds by.
    set_camera(
        &mut renderer,
        Vec3::new(0.0, 0.35, 1.0) * radius,
        Vec3::ZERO,
        radius,
    )?;
    renderer.update_transforms();
    renderer.render(None).map_err(|e| anyhow!("render: {e}"))?;
    let line = format!(
        "{{\"engine\":\"awsm\",\"scene\":\"{name}\",\"forward\":{forward},\"msaa\":{msaa},\"weighted\":{weighted},\
         \"canvas\":\"{}x{}\",\"frames\":{frames},\"cpu\":{cpu:.3},\"frame\":{frame:.3},\"gpu\":{gpu:.3}}}",
        size.0, size.1
    );
    web_sys::console::log_1(&format!("BENCH {line}").into());
    set_hud(&line);
    if let Some(window) = web_sys::window() {
        let _ = js_sys::Reflect::set(&window, &"__bench".into(), &line.into());
    }
    Ok(())
}

/// Batches for `ms`. Returns the median over the batches of the CPU and the
/// whole time per frame, and the number of frames.
async fn batches(renderer: &mut AwsmRenderer, radius: f32, ms: f64) -> Result<(f64, f64, usize)> {
    let (mut cpu, mut whole) = (Vec::new(), Vec::new());
    let start = now_ms();
    let mut frame = 0;
    while now_ms() - start < ms {
        let begin = now_ms();
        for _ in 0..BATCH {
            // A slow sway: the draw order changes a little, as in a game.
            let yaw = (frame as f32 * 0.01).sin() * 0.3;
            let eye = Vec3::new(yaw.sin(), 0.35, yaw.cos()) * radius;
            set_camera(renderer, eye, Vec3::ZERO, radius)?;
            renderer.update_transforms();
            renderer.render(None).map_err(|e| anyhow!("render: {e}"))?;
            frame += 1;
        }
        cpu.push((now_ms() - begin) / BATCH as f64);
        wasm_bindgen_futures::JsFuture::from(renderer.gpu.device.queue().on_submitted_work_done())
            .await
            .map_err(|e: JsValue| anyhow!("on_submitted_work_done: {e:?}"))?;
        whole.push((now_ms() - begin) / BATCH as f64);
    }
    let median = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v.get(v.len() / 2).copied().unwrap_or(0.0)
    };
    Ok((median(&mut cpu), median(&mut whole), frame))
}

/// 60 x 40 small meshes in one plane, turned towards the camera.
async fn draws(renderer: &mut AwsmRenderer) -> Result<f32> {
    let textures = textures(renderer)?;
    let shapes: Vec<_> = (0..6)
        .map(|i| {
            renderer.register_geometry(
                shape(i % 2 == 0, 8 + 2 * i, 0.32).into_geometry_source(FrontFace::Ccw),
            )
        })
        .collect();
    let materials: Vec<_> = (0..24)
        .map(|i| {
            material(
                renderer,
                i,
                (i % 3 >= 1).then_some(&textures[i % 2]),
                (i % 3 == 2).then_some(&textures[2]),
            )
        })
        .collect();
    sun(renderer, false)?;
    for i in 0..2400usize {
        let (x, y) = (i % 60, i / 60);
        let transform = renderer.transforms.insert(
            Transform {
                translation: Vec3::new(x as f32 - 29.5, y as f32 - 19.5, (i * 7 % 13) as f32 * 0.2),
                rotation: Quat::from_rotation_y(i as f32),
                ..Transform::IDENTITY
            },
            None,
        );
        renderer
            .add_mesh(
                shapes[i % 6],
                materials[i * 5 % 24],
                transform,
                AddMeshOpts::default(),
            )
            .map_err(|e| anyhow!("add_mesh: {e}"))?;
    }
    commit(renderer).await?;
    Ok(46.0)
}

/// Four layers of large blended shapes, and a wall of opaque ones behind them.
async fn blend(renderer: &mut AwsmRenderer) -> Result<f32> {
    let shapes: Vec<_> = (0..2)
        .map(|i| {
            renderer.register_geometry(shape(i == 0, 32, 1.3).into_geometry_source(FrontFace::Ccw))
        })
        .collect();
    let mut materials = |alpha: MaterialAlphaMode, opacity: f32| -> Vec<MaterialKey> {
        (0..8)
            .map(|i| {
                let mut pbr = PbrMaterial::new(alpha, false);
                let [r, g, b] = colour(i);
                pbr.base_color_factor = [r, g, b, opacity];
                pbr.metallic_factor = 0.0;
                pbr.roughness_factor = 0.5;
                renderer.materials.insert(
                    Material::Pbr(Box::new(pbr)),
                    &renderer.textures,
                    &renderer.dynamic_materials,
                    &renderer.extras_pool,
                )
            })
            .collect()
    };
    let glass = materials(MaterialAlphaMode::Blend, 0.4);
    let solid = materials(MaterialAlphaMode::Opaque, 1.0);
    sun(renderer, false)?;
    for i in 0..325usize {
        let (x, y, z) = (i % 13, i / 13 % 5, i / 65);
        let transform = renderer.transforms.insert(
            Transform {
                translation: Vec3::new(
                    (x as f32 - 6.0) * 1.8 + z as f32 * 0.45,
                    (y as f32 - 2.0) * 1.8,
                    (z as f32 - 2.5) * 2.5,
                ),
                rotation: Quat::from_rotation_y(i as f32),
                ..Transform::IDENTITY
            },
            None,
        );
        let looks = if z == 0 { &solid } else { &glass };
        renderer
            .add_mesh(
                shapes[i % 2],
                looks[i * 5 % 8],
                transform,
                AddMeshOpts::default(),
            )
            .map_err(|e| anyhow!("add_mesh: {e}"))?;
    }
    commit(renderer).await?;
    Ok(16.0)
}

/// Four layers of large shapes behind each other.
async fn lights(renderer: &mut AwsmRenderer) -> Result<f32> {
    let textures = textures(renderer)?;
    let shapes: Vec<_> = (0..2)
        .map(|i| {
            renderer.register_geometry(shape(i == 0, 32, 1.3).into_geometry_source(FrontFace::Ccw))
        })
        .collect();
    let materials: Vec<_> = (0..8)
        .map(|i| material(renderer, i, Some(&textures[i % 2]), Some(&textures[2])))
        .collect();
    sun(renderer, true)?;
    for i in 0..260usize {
        let (x, y, z) = (i % 13, i / 13 % 5, i / 65);
        let transform = renderer.transforms.insert(
            Transform {
                translation: Vec3::new(
                    (x as f32 - 6.0) * 1.8 + z as f32 * 0.45,
                    (y as f32 - 2.0) * 1.8,
                    (z as f32 - 1.5) * 3.0,
                ),
                rotation: Quat::from_rotation_y(i as f32),
                ..Transform::IDENTITY
            },
            None,
        );
        renderer
            .add_mesh(
                shapes[i % 2],
                materials[i * 5 % 8],
                transform,
                AddMeshOpts::default(),
            )
            .map_err(|e| anyhow!("add_mesh: {e}"))?;
    }
    for i in 0..64usize {
        renderer
            .insert_light(
                Light::Point {
                    color: colour(i * 3),
                    intensity: 8.0,
                    position: [
                        (i % 8) as f32 * 3.0 - 10.5,
                        (i / 8 % 4) as f32 * 2.6 - 3.9,
                        (i / 32) as f32 * 6.0 - 1.5,
                    ],
                    range: 7.0,
                    volumetric_intensity: 0.0,
                },
                None,
            )
            .map_err(|e| anyhow!("insert_light: {e}"))?;
    }
    commit(renderer).await?;
    Ok(16.0)
}

async fn commit(renderer: &mut AwsmRenderer) -> Result<()> {
    renderer
        .commit_load(|_| {})
        .await
        .map_err(|e| anyhow!("commit_load: {e}"))
        .map(|_| ())
}

fn sun(renderer: &mut AwsmRenderer, cast: bool) -> Result<()> {
    renderer
        .insert_light(
            Light::Directional {
                color: [1.0, 0.96, 0.9],
                intensity: 2.0,
                direction: [-0.4, -0.7, -0.6],
                volumetric_intensity: 0.0,
            },
            Some(LightShadowParams {
                cast,
                cascade_count: 1,
                max_distance: 40.0,
                ..Default::default()
            }),
        )
        .map_err(|e| anyhow!("insert_light: {e}"))
        .map(|_| ())
}

/// A colour of its own for each index, the same in both benches.
fn colour(i: usize) -> [f32; 3] {
    let channel = |step: usize| 0.25 + 0.65 * ((i * step % 11) as f32 / 10.0);
    [channel(3), channel(5), channel(7)]
}

fn material(
    renderer: &mut AwsmRenderer,
    i: usize,
    base: Option<&MaterialTexture>,
    normal: Option<&MaterialTexture>,
) -> MaterialKey {
    let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
    let [r, g, b] = colour(i);
    pbr.base_color_factor = [r, g, b, 1.0];
    pbr.metallic_factor = 0.0;
    pbr.roughness_factor = 0.4 + (i % 4) as f32 * 0.15;
    pbr.base_color_tex = base.cloned();
    pbr.normal_tex = normal
        .filter(|_| url_flag_value("normals").as_deref() != Some("0"))
        .cloned();
    if url_flag_value("mr").as_deref() == Some("1") {
        pbr.metallic_roughness_tex = base.cloned();
    }
    if url_flag_value("detail").as_deref() == Some("1") {
        pbr.secondary_maps = Some(PbrMaterialSecondaryMaps {
            base_color_tex: base.cloned(),
            base_color_strength: 0.5,
            normal_tex: normal.cloned(),
            normal_strength: 0.5,
            metallic_roughness_tex: base.cloned(),
            metallic_roughness_strength: 0.5,
            ..Default::default()
        });
    }
    renderer.materials.insert(
        Material::Pbr(Box::new(pbr)),
        &renderer.textures,
        &renderer.dynamic_materials,
        &renderer.extras_pool,
    )
}

/// Two base colour textures and a normal map, 256x256.
fn textures(renderer: &mut AwsmRenderer) -> Result<[MaterialTexture; 3]> {
    const SIZE: u32 = 256;
    let sampler = renderer
        .textures
        .get_sampler_key(
            &renderer.gpu,
            SamplerCacheKey {
                address_mode_u: Some(AddressMode::Repeat),
                address_mode_v: Some(AddressMode::Repeat),
                mag_filter: Some(FilterMode::Linear),
                min_filter: Some(FilterMode::Linear),
                mipmap_filter: Some(MipmapFilterMode::Linear),
                ..Default::default()
            },
        )
        .map_err(|e| anyhow!("sampler: {e}"))?;
    let color = |srgb_to_linear, mipmap_kind| TextureColorInfo {
        mipmap_kind,
        srgb_to_linear,
        premultiplied_alpha: Some(false),
    };
    // Each size is an array of its own in the texture pool.
    let arrays: u32 = url_flag_value("arrays")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    for size in 4..4 + arrays {
        renderer
            .textures
            .add_image_rgba_raw(
                &vec![200u8; (size * size * 4) as usize],
                size,
                size,
                sampler,
                color(false, MipmapTextureKind::Albedo),
            )
            .map_err(|e| anyhow!("texture: {e}"))?;
    }
    let mut keys: Vec<TextureKey> = Vec::new();
    for kind in 0..3u32 {
        let texels: Vec<u8> = (0..SIZE * SIZE)
            .flat_map(|i| texel(kind, i % SIZE, i / SIZE))
            .collect();
        let (srgb, mipmap_kind) = if kind == 2 {
            (false, MipmapTextureKind::Normal)
        } else {
            (true, MipmapTextureKind::Albedo)
        };
        keys.push(
            renderer
                .textures
                .add_image_rgba_raw(&texels, SIZE, SIZE, sampler, color(srgb, mipmap_kind))
                .map_err(|e| anyhow!("texture: {e}"))?,
        );
    }
    Ok([0, 1, 2].map(|i| MaterialTexture {
        key: keys[i],
        sampler_key: Some(sampler),
        uv_index: Some(0),
        transform_key: None,
    }))
}

/// Kind 0: checks. Kind 1: stripes. Kind 2: a normal map of bumps.
fn texel(kind: u32, x: u32, y: u32) -> [u8; 4] {
    let shade = |on: bool| if on { 255 } else { 150 };
    match kind {
        0 => [shade((x / 32 + y / 32) % 2 == 0), 230, 230, 255],
        1 => [230, shade((x + y) / 16 % 2 == 0), 230, 255],
        _ => {
            let slope = |v: u32| (v as f32 / 32.0 * TAU).sin() * 0.35;
            let n = Vec3::new(slope(x), slope(y), 1.0).normalize() * 0.5 + 0.5;
            [
                (n.x * 255.0) as u8,
                (n.y * 255.0) as u8,
                (n.z * 255.0) as u8,
                255,
            ]
        }
    }
}

/// A sphere or a torus with `n` x `n` quads.
fn shape(sphere: bool, n: u32, radius: f32) -> RawMeshData {
    let mut data = RawMeshData::default();
    let (mut normals, mut uvs) = (Vec::new(), Vec::new());
    for j in 0..=n {
        for i in 0..=n {
            let (u, v) = (i as f32 / n as f32, j as f32 / n as f32);
            let around = u * TAU;
            let (position, normal) = if sphere {
                let up = v * PI;
                let normal = Vec3::new(up.sin() * around.sin(), up.cos(), up.sin() * around.cos());
                (normal * radius, normal)
            } else {
                let tube = -v * TAU;
                let out = Vec3::new(around.sin(), 0.0, around.cos());
                let normal = out * tube.cos() + Vec3::Y * tube.sin();
                (out * radius * 0.7 + normal * radius * 0.3, normal)
            };
            data.positions.push(position.to_array());
            normals.push(normal.to_array());
            uvs.push([u * 2.0, v * 2.0]);
        }
    }
    for j in 0..n {
        for i in 0..n {
            let a = j * (n + 1) + i;
            let b = a + n + 1;
            data.indices.extend([a, b, a + 1, a + 1, b, b + 1]);
        }
    }
    data.normals = Some(normals);
    data.uv_sets = vec![uvs];
    data
}
