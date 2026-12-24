//! Check 30: the G-buffer gives a surface back the normal and tangent it was
//! drawn with, for the directions its encoding treats specially and for
//! small scales.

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

const HALF: f32 = 0.2;
/// The mesh is authored so that its scale brings it to the same quad, normal and
/// tangent as the others.
fn scale_of(name: &str) -> Vec3 {
    match name {
        "small, scaled unevenly" => Vec3::new(0.001, 0.001, 0.005),
        "tiny" => Vec3::splat(1.0e-5),
        _ => Vec3::ONE,
    }
}

/// `degrees` away from -Z, towards `azimuth` degrees around it.
fn near_minus_z(degrees: f32, azimuth: f32) -> Vec3 {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (y, x) = azimuth.to_radians().sin_cos();
    Vec3::new(sin * x, sin * y, -cos)
}

/// One quad per direction, all facing the camera: only their vertex normals
/// and tangents differ. The material compares what it is given with what the
/// quad was authored with, which it reads from the vertex colour and the UVs:
/// red = the normal is right, green = the tangent is, blue = drawn at all.
pub async fn survive_the_gbuffer() -> Result<String> {
    let directions: [(&str, Vec3); 14] = [
        ("+X", Vec3::X),
        ("-X", Vec3::NEG_X),
        ("+Y", Vec3::Y),
        ("-Y", Vec3::NEG_Y),
        ("+Z", Vec3::Z),
        ("-Z", Vec3::NEG_Z),
        ("x = 0", Vec3::new(0.0, 0.6, -0.8)),
        ("y = 0", Vec3::new(-0.6, 0.0, -0.8)),
        ("0.03 deg off -Z", near_minus_z(0.03, 20.0)),
        ("0.05 deg off -Z", near_minus_z(0.05, 200.0)),
        ("0.1 deg off -Z", near_minus_z(0.1, 65.0)),
        ("10 deg off -Z", near_minus_z(10.0, 130.0)),
        (
            "small, scaled unevenly",
            Vec3::new(0.0, 1.0, 1.0).normalize(),
        ),
        ("tiny", Vec3::new(0.0, 1.0, 1.0).normalize()),
    ];
    let centers: [Vec3; 14] = std::array::from_fn(|i| {
        Vec3::new((i % 5) as f32 * 0.6 - 1.2, 0.0, (i / 5) as f32 * 0.7 - 0.7)
    });

    with_validated_renderer(async |renderer, canvas| {
        renderer.begin_load();
        let shader_id = renderer
            .register_material(MaterialRegistration {
                name: "normals".to_string(),
                alpha_mode: MaterialAlphaMode::Opaque,
                double_sided: true,
                layout: MaterialLayout {
                    uniforms: Vec::new(),
                    textures: Vec::new(),
                    buffers: Vec::new(),
                },
                layout_hash: 1,
                wgsl_hash: 1,
                wgsl_fragment: "
                    let normal = material_vertex_color(input, 0u).rgb * 2.0 - vec3<f32>(1.0);
                    let tangent = vec3<f32>(material_uv(input, 0u), material_uv(input, 1u).x);
                    let c = vec3<f32>(
                        select(0.0, 1.0, distance(input.world_normal, normal) < 0.02),
                        select(0.0, 1.0, distance(input.world_tangent, tangent) < 0.02),
                        1.0);
                    return OpaqueShadingOutput(c, 1.0);"
                    .to_string(),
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
                alpha_mode: MaterialAlphaMode::Opaque,
                double_sided: true,
                values: Vec::new(),
                uniform_overridden: Vec::new(),
                textures: Vec::new(),
                buffers: Vec::new(),
            })),
        );
        for ((name, normal), center) in directions.iter().zip(centers) {
            let tangent = normal.cross(Vec3::new(0.3, 0.5, 0.2)).normalize();
            let color = *normal * 0.5 + Vec3::splat(0.5);
            let scale = scale_of(name);
            let local_normal = (*normal * scale).normalize();
            let local_tangent = (tangent / scale).normalize();
            let transform = renderer.transforms.insert(
                Transform {
                    translation: center,
                    scale,
                    ..Transform::IDENTITY
                },
                None,
            );
            let quad = RawMeshData {
                positions: [(-HALF, HALF), (HALF, HALF), (HALF, -HALF), (-HALF, -HALF)]
                    .map(|(x, z)| (Vec3::new(x, 0.0, z) / scale).to_array())
                    .to_vec(),
                normals: Some(vec![local_normal.to_array(); 4]),
                tangents: Some(vec![local_tangent.extend(1.0).to_array(); 4]),
                uv_sets: vec![vec![[tangent.x, tangent.y]; 4], vec![[tangent.z, 0.0]; 4]],
                colors: Some(vec![color.extend(1.0).to_array(); 4]),
                indices: vec![0, 1, 2, 0, 2, 3],
                ..Default::default()
            };
            let geometry = renderer.register_geometry(quad.into_geometry_source(FrontFace::Ccw));
            renderer
                .add_mesh(geometry, material, transform, AddMeshOpts::default())
                .map_err(|e| anyhow!("add_mesh: {e}"))?;
        }
        commit(renderer).await?;

        let mut wrong = Vec::new();
        for ((name, _), [normal, tangent, drawn, _]) in directions
            .iter()
            .zip(colors(renderer, canvas, centers).await?)
        {
            if drawn < 128 {
                wrong.push(format!("{name}: not drawn"));
                continue;
            }
            if normal < 128 {
                wrong.push(format!("{name}: normal"));
            }
            if tangent < 128 {
                wrong.push(format!("{name}: tangent"));
            }
        }
        if !wrong.is_empty() {
            return Err(anyhow!("came back wrong: {}", wrong.join(", ")));
        }
        Ok(format!("{} directions", directions.len()))
    })
    .await
}
