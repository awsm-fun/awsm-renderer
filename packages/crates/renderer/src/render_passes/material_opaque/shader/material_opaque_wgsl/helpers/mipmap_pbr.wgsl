// mipmap_pbr.wgsl — Tier B (PBR-internal) gradient builder, split out of
// mipmap.wgsl (Phase 2). Returns PbrMaterialGradients from a PbrMaterial; gated
// by inc.material_color_calc. The generic UV-derivative machinery it builds on
// stays in mipmap.wgsl (Tier A). See taxonomy in awsm-materials::shader_includes.
// Computes UV derivatives for each texture type, which are used with textureSampleGrad
// This enables hardware anisotropic filtering in compute shaders
{# Skinny materials: PBR-only (returns PbrMaterialGradients, gated in
   material_color_calc.wgsl). Only compute_material_color calls it. #}
{% if inc.material_color_calc %}
// It takes only what the derivatives read. The material, the normal and the
// view matrix it used to take were not read, and a by-value PbrMaterial or
// mat4 argument is live state the caller has to keep for nothing.
fn pbr_get_gradients(
    bary_derivs: vec4<f32>,         // (db1dx, db1dy, db2dx, db2dy)
    triangle_indices: vec3<u32>,
    attribute_data_offset: u32,
    vertex_attribute_stride: u32,
    uv_sets_index: u32,
) -> PbrMaterialGradients {
    // UV set 0's derivatives, once: every texture on set 0 shares them (see
    // PbrMaterialGradients); any other set is worked out at its sample.
    return PbrMaterialGradients(
        bary_derivs,
        uv_set_derivatives(
            bary_derivs, triangle_indices, attribute_data_offset, vertex_attribute_stride,
            uv_sets_index, 0u,
        ),
    );
}
{% endif %}{# end inc.material_color_calc (pbr_get_gradients) #}
