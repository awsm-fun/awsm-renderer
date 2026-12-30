// Weighted blended transparency, second half: the average colour of a pixel's
// layers, over the picture as much as they cover it together, and the light they
// add to it.

// rgb = sum of colour * weight, a = what all layers let through.
@group(0) @binding(0) var color_tex: {% if multisampled %}texture_multisampled_2d<f32>{% else %}texture_2d<f32>{% endif %};
// rgb = sum of the added light, a = sum of coverage * weight.
@group(0) @binding(1) var light_tex: {% if multisampled %}texture_multisampled_2d<f32>{% else %}texture_2d<f32>{% endif %};

// The largest f16: a sum of very many bright layers can have run over.
const MAX_SUM: f32 = 65504.0;

@vertex
fn vert_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0;
    return vec4<f32>(xy, 0.0, 1.0);
}

@fragment
fn frag_main(
    @builtin(position) frag_pos: vec4<f32>,
    {% if multisampled %}
    @builtin(sample_index) sample_index: u32,
    {% endif %}
) -> @location(0) vec4<f32> {
    let texel = vec2<i32>(frag_pos.xy);
    let level_or_sample = {% if multisampled %}sample_index{% else %}0{% endif %};
    let light = min(textureLoad(light_tex, texel, level_or_sample), vec4<f32>(MAX_SUM));
    if (all(light == vec4<f32>(0.0))) {
        discard;
    }
    let sum = textureLoad(color_tex, texel, level_or_sample);
    let coverage = 1.0 - sum.a;
    var color = vec3<f32>(0.0);
    if (light.a > 0.0) {
        color = min(sum.rgb, vec3<f32>(MAX_SUM)) * (coverage / light.a);
    }
    // Added light passes the layers in front of it only. Which those are is not
    // known, so it passes half of all: the root of what they let through. (Each
    // surface took itself out of it, see `weighted_output`.)
    color += light.rgb * sqrt(sum.a);
    // Premultiplied, like every blended surface.
    return vec4<f32>(color, coverage);
}
