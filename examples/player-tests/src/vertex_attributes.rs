//! Check 29: a raw mesh with UVs and vertex colours gives a material the same
//! values in the opaque and the transparent pass.

use anyhow::{anyhow, Result};
use awsm_renderer::dynamic_materials::MaterialRegistration;
use awsm_renderer::materials::{Material, MaterialAlphaMode};
use awsm_renderer::raw_mesh::{AddMeshOpts, RawMeshData};
use awsm_renderer::transforms::Transform;
use awsm_renderer_core::pipeline::primitive::FrontFace;
use awsm_renderer_materials::dynamic::DynamicMaterial;
use awsm_renderer_materials::dynamic_layout::MaterialLayout;
use awsm_renderer_materials::{FragmentInputs, ShaderIncludes};
use glam::Vec3;

use crate::checks::with_validated_renderer;
use crate::gpu_buffers::{colors, commit, insert_material};

const HALF: f32 = 0.8;

/// Two quads show `(uv 0).x`, `(uv 1).y` and the colour's blue, one per pass.
/// Each goes from 0 to 1 across the quad in a direction of its own, and the
/// colour's other channels are constant, so a mix-up can't look right.
///
/// `late`: the quads come when the empty scene has been on screen for a while. The
/// prep pass has made its textures for meshes without UVs and colours by then, and
/// has to replace them.
pub async fn raw_mesh_uvs_and_colors(late: bool) -> Result<String> {
    with_validated_renderer(async |renderer, canvas| {
        let centers = [Vec3::new(-1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0)];
        renderer.begin_load();
        if late {
            commit(renderer).await?;
            colors(renderer, canvas, centers).await?;
            renderer.begin_load();
        }
        for (center, alpha_mode, output) in [
            (
                centers[0],
                MaterialAlphaMode::Opaque,
                "OpaqueShadingOutput(c, 1.0)",
            ),
            (
                centers[1],
                MaterialAlphaMode::Blend,
                "TransparentShadingOutput(vec4<f32>(c, 1.0))",
            ),
        ] {
            let shader_id = renderer
                .register_material(MaterialRegistration {
                    name: format!("attributes_{alpha_mode:?}"),
                    alpha_mode,
                    double_sided: true,
                    layout: MaterialLayout {
                        uniforms: Vec::new(),
                        textures: Vec::new(),
                        buffers: Vec::new(),
                    },
                    layout_hash: 1,
                    wgsl_hash: 1,
                    wgsl_fragment: format!(
                        "let c = vec3<f32>(
                             material_uv(input, 0u).x,
                             material_uv(input, 1u).y,
                             material_vertex_color(input, 0u).b);
                         return {output};"
                    ),
                    buffer_defaults: Vec::new(),
                    uniform_defaults: Vec::new(),
                    shader_includes: ShaderIncludes::all(),
                    fragment_inputs: FragmentInputs::all(),
                    alpha_wgsl: None,
                    wgsl_vertex: None,
                    wgsl_helpers: None,
                })
                .map_err(|e| anyhow!("register_material: {e}"))?;
            let material = insert_material(
                renderer,
                Material::Custom(Box::new(DynamicMaterial {
                    shader_id,
                    alpha_mode,
                    double_sided: true,
                    values: Vec::new(),
                    uniform_overridden: Vec::new(),
                    textures: Vec::new(),
                    buffers: Vec::new(),
                })),
            );
            let transform = renderer.transforms.insert(
                Transform {
                    translation: center,
                    ..Transform::IDENTITY
                },
                None,
            );
            let quad = RawMeshData {
                positions: vec![
                    [-HALF, 0.0, HALF],
                    [HALF, 0.0, HALF],
                    [HALF, 0.0, -HALF],
                    [-HALF, 0.0, -HALF],
                ],
                normals: Some(vec![[0.0, 1.0, 0.0]; 4]),
                uv_sets: vec![
                    // x grows to the right, y is constant.
                    vec![[0.0, 0.5], [1.0, 0.5], [1.0, 0.5], [0.0, 0.5]],
                    // y grows to the back, x is constant.
                    vec![[0.5, 0.0], [0.5, 0.0], [0.5, 1.0], [0.5, 1.0]],
                ],
                // Blue grows to the left.
                colors: Some(vec![
                    [0.5, 0.5, 1.0, 1.0],
                    [0.5, 0.5, 0.0, 1.0],
                    [0.5, 0.5, 0.0, 1.0],
                    [0.5, 0.5, 1.0, 1.0],
                ]),
                indices: vec![0, 1, 2, 0, 2, 3],
                ..Default::default()
            };
            let geometry = renderer.register_geometry(quad.into_geometry_source(FrontFace::Ccw));
            renderer
                .add_mesh(geometry, material, transform, AddMeshOpts::default())
                .map_err(|e| anyhow!("add_mesh: {e}"))?;
        }
        commit(renderer).await?;

        // Front left, front right, back left.
        let at = |center: Vec3| {
            [(-0.6, 0.6), (0.6, 0.6), (-0.6, -0.6)].map(|(x, z)| center + Vec3::new(x, 0.0, z))
        };
        let opaque = colors(renderer, canvas, at(centers[0])).await?;
        let blend = colors(renderer, canvas, at(centers[1])).await?;
        let detail = format!("opaque {opaque:?}, blend {blend:?}");

        for (pass, [front_left, front_right, back_left]) in [("opaque", opaque), ("blend", blend)] {
            let grows = |from: [u8; 4], to: [u8; 4], channel: usize| {
                from[channel] as i32 + 60 < to[channel] as i32
            };
            let same =
                |a: [u8; 4], b: [u8; 4], channel: usize| a[channel].abs_diff(b[channel]) <= 4;
            let ok = grows(front_left, front_right, 0)
                && same(front_left, back_left, 0)
                && grows(front_left, back_left, 1)
                && same(front_left, front_right, 1)
                && grows(front_right, front_left, 2)
                && same(front_left, back_left, 2);
            if !ok {
                return Err(anyhow!("{pass} shows other attributes: {detail}"));
            }
        }
        let largest = opaque
            .iter()
            .flatten()
            .zip(blend.iter().flatten())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or_default();
        if largest > 4 {
            return Err(anyhow!("the passes differ by {largest}: {detail}"));
        }
        Ok(format!("largest difference {largest}; {detail}"))
    })
    .await
}
