// Weighted blended transparency, second half: the average colour of a pixel's
// layers, over the picture as much as they cover it together.

// rgb = sum of premultiplied colour * weight, a = what all layers let through.
@group(0) @binding(0) var color_tex: texture_2d<f32>;
// Sum of coverage * weight.
@group(0) @binding(1) var weight_tex: texture_2d<f32>;

// The largest f16: a sum of very many bright layers can have run over.
const MAX_SUM: f32 = 65504.0;

@vertex
fn vert_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0;
    return vec4<f32>(xy, 0.0, 1.0);
}

@fragment
fn frag_main(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let texel = vec2<i32>(frag_pos.xy);
    let weight = min(textureLoad(weight_tex, texel, 0).r, MAX_SUM);
    if (weight <= 0.0) {
        discard;
    }
    let sum = textureLoad(color_tex, texel, 0);
    let coverage = 1.0 - sum.a;
    let color = min(sum.rgb, vec3<f32>(MAX_SUM)) / weight;
    // Premultiplied, like every blended surface.
    return vec4<f32>(color * coverage, coverage);
}
