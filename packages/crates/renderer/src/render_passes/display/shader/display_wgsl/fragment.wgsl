/*************** START tonemap.wgsl ******************/
{% include "display_wgsl/helpers/tonemap.wgsl" %}
/*************** END tonemap.wgsl ******************/

/*************** START color_space.wgsl ******************/
{% include "shared_wgsl/color_space.wgsl" %}
/*************** END color_space.wgsl ******************/

// Every tonemapper here turns a non-finite input black (Khronos neutral:
// `result *= newPeak / peak` is Inf * 0), so a single overflowed or NaN
// pixel reaching this pass would punch a hole in the frame. An Inf is an
// over-bright value — saturate it so it tonemaps to white; a NaN carries no
// radiance at all — show nothing.
fn finite_exposed(c: vec3<f32>) -> vec3<f32> {
    let bits = bitcast<vec3<u32>>(c);
    let exp_all_ones = (bits & vec3<u32>(0x7f800000u)) == vec3<u32>(0x7f800000u);
    let is_nan = exp_all_ones & ((bits & vec3<u32>(0x007fffffu)) != vec3<u32>(0u));
    return select(clamp(c, vec3<f32>(-65504.0), vec3<f32>(65504.0)), vec3<f32>(0.0), is_nan);
}

{% if lut %}
fn lut_texel(at: vec3<i32>) -> vec3<f32> {
    return textureLoad(lut_texture, at, 0).rgb;
}

// Tetrahedral interpolation, as grading tools do it: a grey is made of greys
// only, where the eight corners of a trilinear cell would tint it. The input
// is clamped to the LUT's domain.
fn grade_lut(color: vec3<f32>) -> vec3<f32> {
    let g = display_uniform;
    let last = f32(textureDimensions(lut_texture).x - 1u);
    let p = clamp((color - g.lut_domain_min) * g.lut_scale, vec3<f32>(0.0), vec3<f32>(last));
    let base = min(floor(p), vec3<f32>(last - 1.0));
    let f = p - base;
    let cell = vec3<i32>(base);
    // From the cell's first corner to its last one along the axes, the one with
    // the largest fraction first.
    var first = vec3<i32>(1, 0, 0);
    var second = vec3<i32>(1, 1, 0);
    var s = f.xyz;
    if (f.x >= f.y) {
        if (f.y < f.z) {
            if (f.x >= f.z) {
                second = vec3<i32>(1, 0, 1);
                s = f.xzy;
            } else {
                first = vec3<i32>(0, 0, 1);
                second = vec3<i32>(1, 0, 1);
                s = f.zxy;
            }
        }
    } else if (f.z >= f.y) {
        first = vec3<i32>(0, 0, 1);
        second = vec3<i32>(0, 1, 1);
        s = f.zyx;
    } else if (f.z >= f.x) {
        first = vec3<i32>(0, 1, 0);
        second = vec3<i32>(0, 1, 1);
        s = f.yzx;
    } else {
        first = vec3<i32>(0, 1, 0);
        s = f.yxz;
    }
    return lut_texel(cell) * (1.0 - s.x)
        + lut_texel(cell + first) * (s.x - s.y)
        + lut_texel(cell + second) * (s.y - s.z)
        + lut_texel(cell + vec3<i32>(1)) * s.z;
}
{% endif %}

{% if grade_shader %}
// What `custom_grade` gets. docs/dynamic-materials/contract-grade.md describes
// it: change them together.
struct GradeInput {
    color: vec3<f32>,
    position: vec2<f32>,
    uv: vec2<f32>,
    resolution: vec2<f32>,
    time: f32,
    params: array<vec4<f32>, 2>,
}
{% endif %}

{% if grade %}
// On the encoded colour: ASC CDL, then the LUT, then the app's own shader, then
// the vignette and the dither.
fn color_grade(encoded: vec3<f32>, at: vec2<f32>) -> vec3<f32> {
    let g = display_uniform;
    // A CDL is clamped to 1 before its saturation. A pixel that is brighter
    // already (an extended-range canvas without a tonemapper) keeps its range.
    let ceiling = max(1.0, max(encoded.r, max(encoded.g, encoded.b)));
    let graded = pow(clamp(encoded * g.slope + g.offset, vec3<f32>(0.0), vec3<f32>(ceiling)), g.power);
    // Rec. 709 weights: what the CDL defines its saturation with.
    let luma = dot(graded, vec3<f32>(0.2126, 0.7152, 0.0722));
    var out = max(vec3<f32>(luma) + (graded - luma) * g.saturation, vec3<f32>(0.0));
    {% if lut %}
    // A LUT may have entries below 0, which `pow` in a shader cannot take.
    out = max(mix(out, grade_lut(out), g.lut_strength), vec3<f32>(0.0));
    {% endif %}
    let size = vec2<f32>(textureDimensions(composite_texture)) / vec2<f32>(g.scale_x, g.scale_y);
    {% if grade_shader %}
    out = max(custom_grade(GradeInput(out, at, at / size, size, g.time, g.params)), vec3<f32>(0.0));
    {% endif %}
    // Darker with the fourth power of the distance from the middle, as in a
    // lens; the corners are 1 away.
    let p = at / size * 2.0 - 1.0;
    let r2 = dot(p, p) * 0.5;
    out *= 1.0 - g.vignette * r2 * r2;
    // Interleaved gradient noise, one step of eight bits wide: a dark sky has
    // fewer steps than pixels, and shows them as bands.
    let noise = fract(52.9829189 * fract(dot(floor(at), vec2<f32>(0.06711056, 0.00583715))));
    return out + (noise - 0.5) / 255.0;
}
{% endif %}

struct FragmentInput {
    @builtin(position) full_screen_quad_position: vec4<f32>,
}

@fragment
fn frag_main(in: FragmentInput) -> @location(0) vec4<f32> {
    let coords = vec2<i32>(in.full_screen_quad_position.xy);

    {% if supersample %}
    // Supersampled composite: the render targets are `render_scale` times
    // the swap-chain size — downsample with a manual bilinear at the scaled
    // sample point. At exactly 2.0 the sample point lands on the corner
    // between a 2x2 block, so the bilinear IS the box average; the manual
    // 4-tap (instead of a sampler) keeps the bind-group layout identical to
    // the 1:1 variant. `display_uniform.scale_*` = composite_size / target.
    let dims = vec2<i32>(textureDimensions(composite_texture));
    let src = in.full_screen_quad_position.xy
        * vec2<f32>(display_uniform.scale_x, display_uniform.scale_y);
    let base = src - vec2<f32>(0.5);
    let i0 = vec2<i32>(floor(base));
    let f = base - floor(base);
    let c00 = clamp(i0, vec2<i32>(0), dims - 1);
    let c10 = clamp(i0 + vec2<i32>(1, 0), vec2<i32>(0), dims - 1);
    let c01 = clamp(i0 + vec2<i32>(0, 1), vec2<i32>(0), dims - 1);
    let c11 = clamp(i0 + vec2<i32>(1, 1), vec2<i32>(0), dims - 1);
    let s00 = textureLoad(composite_texture, c00, 0);
    let s10 = textureLoad(composite_texture, c10, 0);
    let s01 = textureLoad(composite_texture, c01, 0);
    let s11 = textureLoad(composite_texture, c11, 0);
    var color: vec4<f32> = mix(mix(s00, s10, f.x), mix(s01, s11, f.x), f.y);
    {% else %}
    var color: vec4<f32> = textureLoad(composite_texture, coords, 0);
    {% endif %}

    // Apply scene exposure BEFORE tonemapping. The renderer treats
    // KHR_lights_punctual intensities as already-radiometric (the spec
    // leaves the lumens→watts conversion implementation-defined), so
    // assets authored at real candela/lux values (e.g. PlaysetLightTest's
    // 1500 cd LED) need to be pulled into the tonemapper's responsive
    // range somewhere. We do it here with a single linear multiplier,
    // exp2(EV), so the UI exposure slider behaves like a photo stop.
    let exposed = finite_exposed(color.rgb * display_uniform.exposure_scale);

    // Apply tone mapping to compress HDR to displayable range
    {% match tonemapping %}
        {% when ToneMapping::KhronosNeutralPbr %}
            let rgb = khronos_pbr_neutral_tonemap(exposed);
        {% when ToneMapping::Aces %}
            let rgb = aces_tonemap(exposed);
        {% when _ %}
            let rgb = exposed;
    {% endmatch %}

    {% if grade %}
    return vec4<f32>(color_grade(linear_to_srgb(rgb), in.full_screen_quad_position.xy), color.a);
    {% else %}
    return vec4<f32>(linear_to_srgb(rgb), color.a);
    {% endif %}
}
