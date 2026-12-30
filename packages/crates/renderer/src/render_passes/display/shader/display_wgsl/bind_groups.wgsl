@group(0) @binding(0) var composite_texture: texture_2d<f32>;

// Display uniform, uploaded when it changes.
//   exposure_scale: linear pre-tonemap multiplier (exp2(EV)).
//   scale_x/scale_y: composite_size / swap-chain_size — the supersample
//                    variant's downsample ratio (1.0 when scale is off).
//   saturation, slope, vignette, offset, power: the colour grade
//                    (`ColorGrade`); not read without it.
//   lut_*, time, params: the grade's LUT and its own shader; only declared
//                    with one of them.
struct DisplayUniform {
    exposure_scale: f32,
    scale_x: f32,
    scale_y: f32,
    saturation: f32,
    slope: vec3<f32>,
    vignette: f32,
    offset: vec3<f32>,
    _pad_0: f32,
    power: vec3<f32>,
    _pad_1: f32,
    {% if lut || grade_shader %}
    lut_domain_min: vec3<f32>,
    lut_strength: f32,
    // Up to the last texel: (size - 1) / (domain_max - domain_min).
    lut_scale: vec3<f32>,
    time: f32,
    params: array<vec4<f32>, 2>,
    {% endif %}
};
@group(0) @binding(1) var<uniform> display_uniform: DisplayUniform;
{% if lut %}
// The colour LUT: red along x, green along y, blue along z.
@group(0) @binding(2) var lut_texture: texture_3d<f32>;
{% endif %}
