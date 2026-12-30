//! Checks every render pipeline's shader against the bind group layouts it is
//! created with, natively (no GPU).
//!
//! The WGSL modules and the Rust layouts are written separately. A binding
//! that is missing, of another kind, or not visible to the stage that reads it
//! fails in the browser, at pipeline creation. So does a layout with too many
//! storage buffers, and there the LAYOUT counts, used or not: a check of the
//! shaders alone would miss a buffer no variant reads.

#![cfg(test)]

use awsm_renderer_core::bind_groups::{BindGroupLayoutResource, BufferBindingType};
use awsm_renderer_materials::MaterialShaderId;

use crate::bind_group_layout::BindGroupLayoutCacheKeyEntry;
use crate::dynamic_materials::ShadingBase;
use crate::render_passes::{
    geometry::{
        bind_group::{
            animation_layout_entries, camera_layout_entries, meta_layout_entries,
            transforms_layout_entries,
        },
        masked_bind_group,
        shader::variant_tests::{dynamic_vertex, rendered_variants},
    },
    material_transparent::bind_group::{main_layout_entries, mesh_material_layout_entries},
    shadow_masked::bind_group as shadow_masked_bind_group,
    shared::material::bind_group::shadow_bind_group_layout_entries,
};

/// The most storage buffers any shader stage may bind. Chrome on Apple GPUs
/// allows 10.
pub(crate) const MAX_STORAGE_BUFFERS: u32 = 10;

type Entries = Vec<BindGroupLayoutCacheKeyEntry>;

struct Case {
    label: String,
    /// The pipeline layout's groups. `None` = not checked (the texture pool).
    groups: Vec<Option<Entries>>,
    wgsl: String,
}

fn geometry_family(velocity: bool) -> Vec<Case> {
    rendered_variants(None, velocity)
        .into_iter()
        .map(|(label, wgsl)| {
            let own_group0 = label.starts_with("geometry");
            Case {
                groups: vec![
                    Some(if own_group0 {
                        camera_layout_entries()
                    } else {
                        masked_bind_group::group0_layout_entries(2, 2)
                    }),
                    Some(transforms_layout_entries(velocity)),
                    Some(meta_layout_entries(label.contains("storage=true"))),
                    Some(animation_layout_entries()),
                ],
                label: format!("{label} velocity={velocity}"),
                wgsl,
            }
        })
        .collect()
}

fn overlay() -> Vec<Case> {
    use crate::render_passes::taa_overlay::render_pass::group2_layout;
    crate::wgsl_validation::taa_overlay_variants()
        .into_iter()
        .map(|(label, key, wgsl)| Case {
            label,
            groups: vec![
                Some(if key.custom_vertex.is_some() {
                    masked_bind_group::group0_layout_entries(2, 2)
                } else {
                    camera_layout_entries()
                }),
                Some(transforms_layout_entries(true)),
                Some(group2_layout(key.meta_storage_array, key.debug).entries),
                Some(animation_layout_entries()),
            ],
            wgsl,
        })
        .collect()
}

fn shadows() -> Vec<Case> {
    use crate::shadows::{
        shader::{
            cache_key::ShaderCacheKeyShadow,
            custom_vertex_cache_key::ShaderCacheKeyShadowCustomVertex,
            custom_vertex_template::ShaderTemplateShadowCustomVertex,
            masked_cache_key::ShaderCacheKeyShadowMasked,
            masked_custom_vertex_cache_key::ShaderCacheKeyShadowMaskedCustomVertex,
            masked_custom_vertex_template::ShaderTemplateShadowMaskedCustomVertex,
            masked_template::ShaderTemplateShadowMasked, template::ShaderTemplateShadow,
        },
        state::shadow_view_layout_entries,
    };
    let case = |label: &str, instanced: bool, group0: Entries, wgsl: String| Case {
        label: format!("{label} inst={instanced}"),
        groups: vec![
            Some(group0),
            Some(transforms_layout_entries(false)),
            Some(meta_layout_entries(!instanced)),
            Some(animation_layout_entries()),
        ],
        wgsl,
    };
    let masked = || shadow_masked_bind_group::group0_layout_entries(2, 2);
    let mut out = Vec::new();
    for instancing_transforms in [false, true] {
        for (label, indexed_geometry) in [("shadow", false), ("shadow indexed", true)] {
            let key = ShaderCacheKeyShadow {
                instancing_transforms,
                indexed_geometry,
            };
            let wgsl = ShaderTemplateShadow::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            out.push(case(
                label,
                instancing_transforms,
                shadow_view_layout_entries(),
                wgsl,
            ));
        }
        let key = ShaderCacheKeyShadowMasked {
            texture_pool_arrays_len: 2,
            texture_pool_samplers_len: 2,
            shader_id: MaterialShaderId::PBR,
            base: ShadingBase::Pbr,
            dynamic_alpha: None,
            instancing_transforms,
        };
        let wgsl = ShaderTemplateShadowMasked::try_from(&key)
            .unwrap()
            .into_source()
            .unwrap();
        out.push(case("shadow masked", instancing_transforms, masked(), wgsl));
    }
    for (label, indexed_geometry) in [("shadow hook", false), ("shadow hook indexed", true)] {
        let key = ShaderCacheKeyShadowCustomVertex {
            shader_id: MaterialShaderId::PBR,
            dynamic_vertex: dynamic_vertex(),
            texture_pool_arrays_len: 2,
            texture_pool_samplers_len: 2,
            instancing_transforms: false,
            indexed_geometry,
        };
        let wgsl = ShaderTemplateShadowCustomVertex::try_from(&key)
            .unwrap()
            .into_source()
            .unwrap();
        out.push(case(label, false, masked(), wgsl));
    }
    let key = ShaderCacheKeyShadowMaskedCustomVertex {
        shader_id: MaterialShaderId::PBR,
        base: ShadingBase::Pbr,
        dynamic_vertex: dynamic_vertex(),
        dynamic_alpha: None,
        texture_pool_arrays_len: 2,
        texture_pool_samplers_len: 2,
    };
    let wgsl = ShaderTemplateShadowMaskedCustomVertex::try_from(&key)
        .unwrap()
        .into_source()
        .unwrap();
    out.push(case("shadow masked hook", false, masked(), wgsl));
    out
}

fn transparent() -> Vec<Case> {
    crate::wgsl_validation::transparent_layout_variants()
        .into_iter()
        .map(|(label, wgsl)| Case {
            label,
            groups: vec![
                Some(main_layout_entries()),
                Some(shadow_bind_group_layout_entries(false)),
                None,
                Some(mesh_material_layout_entries()),
            ],
            wgsl,
        })
        .collect()
}

fn cases() -> Vec<Case> {
    let mut cases = geometry_family(false);
    cases.extend(geometry_family(true));
    cases.extend(overlay());
    cases.extend(shadows());
    cases.extend(transparent());
    cases
}

fn is_storage_buffer(entry: &BindGroupLayoutCacheKeyEntry) -> bool {
    matches!(
        &entry.resource,
        BindGroupLayoutResource::Buffer(b) if matches!(
            b.binding_type,
            Some(BufferBindingType::Storage | BufferBindingType::ReadOnlyStorage)
        )
    )
}

/// Whether a WGSL global can be bound to this layout entry (kind only).
fn same_kind(
    module: &naga::Module,
    global: &naga::GlobalVariable,
    entry: &BindGroupLayoutCacheKeyEntry,
) -> bool {
    use naga::{AddressSpace, ImageClass, TypeInner};
    match global.space {
        AddressSpace::Storage { .. } => is_storage_buffer(entry),
        AddressSpace::Uniform => {
            matches!(entry.resource, BindGroupLayoutResource::Buffer(_))
                && !is_storage_buffer(entry)
        }
        _ => match &module.types[global.ty].inner {
            TypeInner::Sampler { .. } => {
                matches!(entry.resource, BindGroupLayoutResource::Sampler(_))
            }
            TypeInner::Image {
                class: ImageClass::Storage { .. },
                ..
            } => matches!(entry.resource, BindGroupLayoutResource::StorageTexture(_)),
            TypeInner::Image { .. } => {
                matches!(entry.resource, BindGroupLayoutResource::Texture(_))
            }
            _ => false,
        },
    }
}

#[test]
fn render_pipeline_layouts_match_their_shaders_and_fit_the_storage_limit() {
    let mut largest = (0, String::new());
    for Case {
        label,
        groups,
        wgsl,
    } in cases()
    {
        for (stage, visible) in [
            (
                "vertex",
                (|e| e.visibility_vertex) as fn(&BindGroupLayoutCacheKeyEntry) -> bool,
            ),
            ("fragment", |e| e.visibility_fragment),
        ] {
            let count = groups
                .iter()
                .flatten()
                .flatten()
                .filter(|e| is_storage_buffer(e) && visible(e))
                .count() as u32;
            assert!(
                count <= MAX_STORAGE_BUFFERS,
                "{label}: the {stage} stage binds {count} storage buffers"
            );
            if stage == "vertex" && count > largest.0 {
                largest = (count, label.clone());
            }
        }

        let module = naga::front::wgsl::parse_str(&wgsl).unwrap_or_else(|e| panic!("{label}: {e}"));
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        for (handle, global) in module.global_variables.iter() {
            let Some(binding) = global.binding else {
                continue;
            };
            let name = global.name.as_deref().unwrap_or("?");
            let group = groups
                .get(binding.group as usize)
                .unwrap_or_else(|| panic!("{label}: `{name}` is in group {}", binding.group));
            let Some(group) = group else {
                continue;
            };
            let entry = group.get(binding.binding as usize).unwrap_or_else(|| {
                panic!("{label}: the layout has no entry for `{name}` ({binding:?})")
            });
            assert!(
                same_kind(&module, global, entry),
                "{label}: `{name}` ({binding:?}) is bound as {:?}",
                entry.resource
            );
            for (i, entry_point) in module.entry_points.iter().enumerate() {
                if info.get_entry_point(i)[handle].is_empty() {
                    continue;
                }
                let visible = match entry_point.stage {
                    naga::ShaderStage::Vertex => entry.visibility_vertex,
                    naga::ShaderStage::Fragment => entry.visibility_fragment,
                    _ => entry.visibility_compute,
                };
                assert!(
                    visible,
                    "{label}: {:?} reads `{name}`, but the layout hides it from that stage",
                    entry_point.stage
                );
            }
        }
    }
    // Room to spare here means the limit above is out of date.
    assert_eq!(largest.0, MAX_STORAGE_BUFFERS, "largest: {}", largest.1);
}
