// The sky on the forward path: a fullscreen triangle at the far plane, so that
// the depth test leaves only the pixels no opaque mesh covers.

{% include "shared_wgsl/camera.wgsl" %}
{% include "shared_wgsl/lighting/light_access_types.wgsl" %}
{# The same sampling as the visibility path's sky (skybox_primary.wgsl). #}
{% include "material_opaque_wgsl/helpers/skybox.wgsl" %}

@group(0) @binding(0) var<uniform> camera_raw: CameraRaw;
@group(0) @binding(1) var<uniform> lights_info: LightsInfoPacked;
@group(0) @binding(2) var skybox_tex: texture_cube<f32>;
@group(0) @binding(3) var skybox_sampler: sampler;

@vertex
fn vert_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0;
    return vec4<f32>(xy, {% if reverse_z %}0.0{% else %}1.0{% endif %}, 1.0);
}

@fragment
fn frag_main(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let camera = camera_from_raw(camera_raw);
    let color = sample_skybox(
        vec2<i32>(frag_pos.xy),
        camera.viewport_size,
        camera,
        skybox_tex,
        skybox_sampler,
        env_rotation_mat(lights_info),
    );
    return vec4<f32>(color.rgb, 1.0);
}
