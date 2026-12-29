@group(0) @binding(0) var composite_texture: texture_2d<f32>;

// Display uniform, uploaded when it changes.
//   exposure_scale: linear pre-tonemap multiplier (exp2(EV)).
//   scale_x/scale_y: composite_size / swap-chain_size — the supersample
//                    variant's downsample ratio (1.0 when scale is off).
//   saturation, slope, vignette, offset, power: the colour grade
//                    (`ColorGrade`); not read without it.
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
};
@group(0) @binding(1) var<uniform> display_uniform: DisplayUniform;
