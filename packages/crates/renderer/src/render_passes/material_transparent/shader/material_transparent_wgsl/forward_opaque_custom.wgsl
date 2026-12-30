/*************** START dynamic-material wrapper (forward, opaque) ******************/
// An OPAQUE custom material drawn in the forward pass (`OpaquePath::Forward`).
//
// The author's fragment is the one written for the opaque compute kernel
// (docs/dynamic-materials/contract-opaque.md), unchanged: same input and output
// types, same accessors. Only where the values come from differs: the
// interpolated varyings instead of the visibility buffer.
//
// `OpaqueShadingInput` has no `triangle_index`, `barycentric`,
// `triangle_indices`, `*_offset`, `*_stride` or `*_sets_index` here. Nothing
// could fill them in, and a material that names one should fail to compile
// rather than read a made-up value.

{{ dynamic_struct_decl|safe }}
{{ dynamic_loader_decl|safe }}

struct OpaqueShadingInput {
    coords: vec2<i32>,
    screen_dims: vec2<u32>,
    main_instance_id: u32,
    world_normal: vec3<f32>,
    world_position: vec3<f32>,
    surface_to_camera: vec3<f32>,
    world_tangent: vec3<f32>,
    world_bitangent: vec3<f32>,
    color_set_count: u32,
    uv_set_count: u32,
    material_offset: u32,
    material: MaterialData,
    receive_shadows: u32,
    // Not part of the contract: what the accessors below read.
    {% for i in 0..color_sets %}
    _color_{{ i }}: vec4<f32>,
    {% endfor %}
    {% for i in 0..uv_sets %}
    _uv_{{ i }}: vec2<f32>,
    {% endfor %}
};
struct OpaqueShadingOutput {
    color: vec3<f32>,
    alpha: f32,
};

{% if inc.vertex_color %}
fn material_vertex_color(input: OpaqueShadingInput, set_index: u32) -> vec4<f32> {
    {% for i in 0..color_sets %}
    if (set_index == {{ i }}u) { return input._color_{{ i }}; }
    {% endfor %}
    return vec4<f32>(1.0);
}
{% endif %}
{% if inc.textures %}
fn material_uv(input: OpaqueShadingInput, set_index: u32) -> vec2<f32> {
    {% for i in 0..uv_sets %}
    if (set_index == {{ i }}u) { return input._uv_{{ i }}; }
    {% endfor %}
    return vec2<f32>(0.0);
}
fn material_uv_derivs(input: OpaqueShadingInput) -> vec4<f32> {
    return g_material_uv_derivs;
}
{% endif %}
{% if inc.normal_map %}
fn material_tbn(input: OpaqueShadingInput) -> mat3x3<f32> {
    return mat3x3<f32>(input.world_tangent, input.world_bitangent, input.world_normal);
}
fn apply_normal_map(input: OpaqueShadingInput, sampled_rgb: vec3<f32>) -> vec3<f32> {
    let n_tangent = normalize(sampled_rgb * 2.0 - vec3<f32>(1.0));
    return normalize(material_tbn(input) * n_tangent);
}
{% endif %}
{% if inc.light_access %}
fn _material_froxel_base(input: OpaqueShadingInput) -> u32 {
    let view_z = -(camera_raw.view * vec4<f32>(input.world_position, 1.0)).z;
    return froxel_base_for_pixel(vec2<f32>(input.coords), view_z);
}
fn material_pixel_light_count(input: OpaqueShadingInput) -> u32 {
    return get_n_directional() + froxel_light_count(_material_froxel_base(input));
}
fn material_pixel_light(input: OpaqueShadingInput, i: u32) -> Light {
    let n_dir = get_n_directional();
    if (i < n_dir) {
        return get_light(get_directional_light_index(i));
    }
    let base = _material_froxel_base(input);
    return get_light(lights_storage[base + 1u + (i - n_dir)]);
}
// Samples the shadow map (there is no prep pass to read it from).
fn material_pixel_light_shadow(input: OpaqueShadingInput, i: u32) -> f32 {
    if (input.receive_shadows == 0u) {
        return 1.0;
    }
    let light = material_pixel_light(input, i);
    if (light.shadow_index == SHADOW_INDEX_NONE) {
        return 1.0;
    }
    let s = light_sample(light, input.world_normal, input.world_position);
    return sample_shadow_directional(
        light.shadow_index,
        input.world_position,
        shadow_normal_toward_light(input.world_normal, s.light_dir),
        -(camera_raw.view * vec4<f32>(input.world_position, 1.0)).z,
    );
}
{% endif %}

// There are no screen-space reflections on this path: the material keeps all of
// its environment reflection.
fn material_reflect(reflectivity: vec3<f32>, spread: f32) -> f32 {
    return 1.0;
}

fn custom_shade_dynamic(input: OpaqueShadingInput) -> OpaqueShadingOutput {
{{ dynamic_wgsl_fragment|safe }}
}

{% if let Some(alpha) = dynamic_wgsl_alpha %}
// What a MASK material's alpha WGSL gets here. On the visibility path it can
// read the triangle too (masked_alpha.wgsl); one that does is not cut out here.
struct MaskAlphaInput {
    uv: vec2<f32>,
    material_offset: u32,
    material: MaterialData,
};

fn custom_alpha_dynamic(input: MaskAlphaInput) -> f32 {
{{ alpha|safe }}
}
{% endif %}

fn shade_forward_opaque_custom(
    input: FragmentInput,
    world_normal: vec3<f32>,
    world_tangent: vec4<f32>,
    surface_to_camera: vec3<f32>,
) -> OpaqueShadingOutput {
    {% if inc.textures && uv_sets > 0 %}
    // Here, in uniform control flow, so that the material may sample anywhere.
    g_material_uv_derivs = vec4<f32>(dpdx(input.uv_0), dpdy(input.uv_0));
    {% endif %}
    {% if dynamic_wgsl_alpha.is_some() %}
    // Cut out where the masked raster of the visibility path does, except that a
    // texture is sampled with its mips, as built-in cutouts are here.
    let alpha = custom_alpha_dynamic(MaskAlphaInput(
        {%+ if uv_sets > 0 %}input.uv_0{% else %}vec2<f32>(0.0){% endif %},
        material_mesh_meta.material_offset,
        material_data_load(material_mesh_meta.material_offset),
    ));
    if (alpha < material_mesh_meta.alpha_cutoff) {
        discard;
    }
    {% endif %}
    let n = normalize(world_normal);
    let t = normalize(world_tangent.xyz - n * dot(n, world_tangent.xyz));
    return custom_shade_dynamic(OpaqueShadingInput(
        vec2<i32>(input.frag_pos.xy),
        vec2<u32>(camera_raw.viewport.zw),
        input.instance_id,
        n,
        input.world_position,
        surface_to_camera,
        t,
        cross(n, t) * world_tangent.w,
        {{ color_sets }}u,
        {{ uv_sets }}u,
        material_mesh_meta.material_offset,
        material_data_load(material_mesh_meta.material_offset),
        (material_mesh_meta.receive_shadows & material_mesh_meta.shadow_receiver_gate),
        {% for i in 0..color_sets %}
        input.color_{{ i }},
        {% endfor %}
        {% for i in 0..uv_sets %}
        input.uv_{{ i }},
        {% endfor %}
    ));
}
/*************** END dynamic-material wrapper ******************/
