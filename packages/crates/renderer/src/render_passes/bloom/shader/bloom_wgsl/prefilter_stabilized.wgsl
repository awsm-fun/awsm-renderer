// Bloom prefilter, stabilised over time (`TaaBloomSource::Stabilized`).
//
// The plain prefilter (`downsample.wgsl`, prefilter variant) of this frame's
// jittered HDR render, blended in linear HDR with last frame's result fetched
// along the motion vector. Under TAA a bright source thinner than a pixel is
// hit on some jitter phases and missed on others, so the plain prefilter's
// output (and the whole glow built from it) changes every frame of a still
// image; its average over the jitter cycle is the reference's. The blend
// keeps that average and removes the change.
//
// What keeps the blend from lagging:
// - Motion: the history is fetched at `uv - v`, with `v` the motion vector of
//   the pixel most of this texel's energy comes from: the brightest pixel
//   under the tap that contributes most. (A glow extends past its source's
//   silhouette, where the texel's own vector is the background's; fetched
//   with that one, the part of the glow outside the source would lag or be
//   lost whenever the two move differently.)
// - Real change (a light switching on, an object leaving, a disocclusion):
//   the TAA resolve's output is steady under the jitter and follows real
//   change, so it is the guide. Each texel stores the brightest resolved
//   value under its footprint; where that differs from the stored one at the
//   fetched position, the history is dropped and the texel is this frame's.
//
// Plain WGSL (no template). The 13 taps, `soft_threshold` and `finite_hdr`
// are `downsample.wgsl`'s: keep them in step (pinned by
// `stabilized_prefilter_matches_the_plain_one`).

struct BloomParams {
    threshold: f32,
    knee: f32,
    intensity: f32,
    scatter: f32,
    // Weight of the history in the blend: 0 on a reset frame.
    history_weight: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
};

// This frame's HDR render (`composite`, render size, jittered).
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> params: BloomParams;
@group(0) @binding(3) var dst_mip: texture_storage_2d<rgba16float, write>;
// Last frame's stabilised prefilter (rgb) and guide (a), mip-0 size.
@group(0) @binding(4) var history_tex: texture_2d<f32>;
// This frame's, for the next.
@group(0) @binding(5) var history_out: texture_storage_2d<rgba16float, write>;
// TAA's motion vectors (render size, UV units, `uv_prev = uv - v`).
@group(0) @binding(6) var velocity_tex: texture_2d<f32>;
// The TAA resolve's output (post size, linear HDR): the guide.
@group(0) @binding(7) var resolved_tex: texture_2d<f32>;

// A guide difference below GUIDE_LO keeps the whole history (the flicker
// gate holds the resolve's own shimmer in a still image to a 99th percentile
// of 4/255); above GUIDE_HI none of it. Units: the guide's, c / (1 + c).
const GUIDE_LO: f32 = 0.02;
const GUIDE_HI: f32 = 0.08;
// The history's weight falls from all of it at SPEED_LO source pixels a
// frame to none at SPEED_HI.
const SPEED_LO: f32 = 0.15;
const SPEED_HI: f32 = 0.75;
// A stored guide counts in the range test when its texel's bilinear weight
// in the history fetch is above this.
const GUIDE_MIN_WEIGHT: f32 = 0.05;

fn soft_threshold(color: vec3<f32>) -> vec3<f32> {
    let br = max(color.r, max(color.g, color.b));
    let knee = max(params.knee, 1e-4);
    var soft = clamp(br - params.threshold + knee, 0.0, 2.0 * knee);
    soft = (soft * soft) / (4.0 * knee + 1e-5);
    let contribution = max(soft, br - params.threshold) / max(br, 1e-5);
    return color * contribution;
}

const F16_MAX: f32 = 65504.0;

fn finite_hdr(c: vec3<f32>) -> vec3<f32> {
    let bits = bitcast<vec3<u32>>(c);
    let exp_all_ones = (bits & vec3<u32>(0x7f800000u)) == vec3<u32>(0x7f800000u);
    let is_nan = exp_all_ones & ((bits & vec3<u32>(0x007fffffu)) != vec3<u32>(0u));
    return select(clamp(c, vec3<f32>(0.0), vec3<f32>(F16_MAX)), vec3<f32>(0.0), is_nan);
}

fn sample_src(uv: vec2<f32>) -> vec3<f32> {
    return finite_hdr(textureSampleLevel(src_tex, samp, uv, 0.0).rgb);
}

// The guide at one tap: the resolved image's brightest channel, compressed
// to 0..1.
fn guide_at(uv: vec2<f32>) -> f32 {
    let c = finite_hdr(textureSampleLevel(resolved_tex, samp, uv, 0.0).rgb);
    let m = max(c.r, max(c.g, c.b));
    return m / (1.0 + m);
}

fn max3(c: vec3<f32>) -> f32 {
    return max(c.r, max(c.g, c.b));
}

// `top` = (contribution, tap offset x, y): the heavier of it and a tap of
// this value, kernel weight and offset (source texels). Strictly heavier
// only, so the taps tried first win a tie.
fn heavier(top: vec3<f32>, value: vec3<f32>, weight: f32, offset: vec2<f32>) -> vec3<f32> {
    let s = max3(value) * weight;
    return select(top, vec3<f32>(s, offset), s > top.x);
}

// `best` = (brightness, pixel x, pixel y): the brighter of it and pixel `p`.
// Strictly brighter only, so the pixels tried first win a tie.
fn brighter(best: vec3<f32>, p: vec2<i32>, hi: vec2<i32>) -> vec3<f32> {
    let q = clamp(p, vec2<i32>(0), hi);
    let c = finite_hdr(textureLoad(src_tex, q, 0).rgb);
    let l = max(c.r, max(c.g, c.b));
    return select(best, vec3<f32>(l, vec2<f32>(q)), l > best.x);
}

// The velocity target's "behind last frame's camera" marker
// (shared_wgsl/motion_vector.wgsl): no usable vector.
fn is_marker(v: vec2<f32>) -> bool {
    return all(abs(v - vec2<f32>(2.0)) < vec2<f32>(1.0e-3));
}

@compute @workgroup_size(8, 8, 1)
fn cs_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dst_coords = vec2<i32>(gid.xy);
    let dst_dims = textureDimensions(dst_mip);
    if dst_coords.x >= i32(dst_dims.x) || dst_coords.y >= i32(dst_dims.y) {
        return;
    }

    let uv = (vec2<f32>(dst_coords) + vec2<f32>(0.5)) / vec2<f32>(dst_dims);
    let src_dims = textureDimensions(src_tex, 0);
    let texel = vec2<f32>(1.0) / vec2<f32>(src_dims);

    // ---- This frame's prefilter: exactly the plain one ------------------
    let a = sample_src(uv + texel * vec2<f32>(-2.0, -2.0));
    let b = sample_src(uv + texel * vec2<f32>( 0.0, -2.0));
    let c = sample_src(uv + texel * vec2<f32>( 2.0, -2.0));
    let d = sample_src(uv + texel * vec2<f32>(-2.0,  0.0));
    let e = sample_src(uv + texel * vec2<f32>( 0.0,  0.0));
    let f = sample_src(uv + texel * vec2<f32>( 2.0,  0.0));
    let g = sample_src(uv + texel * vec2<f32>(-2.0,  2.0));
    let h = sample_src(uv + texel * vec2<f32>( 0.0,  2.0));
    let i = sample_src(uv + texel * vec2<f32>( 2.0,  2.0));
    let j = sample_src(uv + texel * vec2<f32>(-1.0, -1.0));
    let k = sample_src(uv + texel * vec2<f32>( 1.0, -1.0));
    let l = sample_src(uv + texel * vec2<f32>(-1.0,  1.0));
    let m = sample_src(uv + texel * vec2<f32>( 1.0,  1.0));

    var result = e * 0.125;
    result += (a + c + g + i) * 0.03125;
    result += (b + d + f + h) * 0.0625;
    result += (j + k + l + m) * 0.125;
    let current = soft_threshold(result);

    // ---- The guide: the brightest resolved value under the footprint ----
    // Nine bilinear taps two source texels apart, the footprint of a..i.
    var guide = guide_at(uv);
    guide = max(guide, guide_at(uv + texel * vec2<f32>(-2.0, -2.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>( 0.0, -2.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>( 2.0, -2.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>(-2.0,  0.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>( 2.0,  0.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>(-2.0,  2.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>( 0.0,  2.0)));
    guide = max(guide, guide_at(uv + texel * vec2<f32>( 2.0,  2.0)));

    var history_weight = params.history_weight;
    var history = vec4<f32>(0.0);
    if (history_weight > 0.0) {
        // ---- The motion vector of the pixel this texel's energy is from --
        // The tap that contributes most (value times kernel weight; the
        // centre tap wins a tie, i.e. a flat region), then the brightest of
        // the four pixels under that tap.
        var top = vec3<f32>(max3(e) * 0.125, 0.0, 0.0);
        top = heavier(top, j, 0.125, vec2<f32>(-1.0, -1.0));
        top = heavier(top, k, 0.125, vec2<f32>( 1.0, -1.0));
        top = heavier(top, l, 0.125, vec2<f32>(-1.0,  1.0));
        top = heavier(top, m, 0.125, vec2<f32>( 1.0,  1.0));
        top = heavier(top, b, 0.0625, vec2<f32>( 0.0, -2.0));
        top = heavier(top, d, 0.0625, vec2<f32>(-2.0,  0.0));
        top = heavier(top, f, 0.0625, vec2<f32>( 2.0,  0.0));
        top = heavier(top, h, 0.0625, vec2<f32>( 0.0,  2.0));
        top = heavier(top, a, 0.03125, vec2<f32>(-2.0, -2.0));
        top = heavier(top, c, 0.03125, vec2<f32>( 2.0, -2.0));
        top = heavier(top, g, 0.03125, vec2<f32>(-2.0,  2.0));
        top = heavier(top, i, 0.03125, vec2<f32>( 2.0,  2.0));
        let hi = vec2<i32>(src_dims) - vec2<i32>(1);
        let p0 = vec2<i32>(floor((uv + texel * top.yz) * vec2<f32>(src_dims) - vec2<f32>(0.5)));
        var best = vec3<f32>(-1.0, 0.0, 0.0);
        best = brighter(best, p0 + vec2<i32>(0, 0), hi);
        best = brighter(best, p0 + vec2<i32>(1, 0), hi);
        best = brighter(best, p0 + vec2<i32>(0, 1), hi);
        best = brighter(best, p0 + vec2<i32>(1, 1), hi);

        let vel_dims = vec2<f32>(textureDimensions(velocity_tex, 0));
        let vel_p = clamp(
            vec2<i32>((best.yz + vec2<f32>(0.5)) * texel * vel_dims),
            vec2<i32>(0),
            vec2<i32>(vel_dims) - vec2<i32>(1),
        );
        let v = textureLoad(velocity_tex, vel_p, 0).xy;
        let uv_hist = uv - v;
        // Fast motion keeps no history. A moving source smaller than a pixel
        // is missed by the raster on some frames; on those there is no
        // vector to carry its history along with, so what it had gathered is
        // dropped, and a blend would show a fraction of the glow (about a
        // third of a 2-px glint's at 2.3 px a frame). Below SPEED_LO a
        // missed frame's fetch is off by a tenth of a texel at most.
        let speed = length(v * vec2<f32>(src_dims));
        history_weight *= 1.0 - smoothstep(SPEED_LO, SPEED_HI, speed);
        if (is_marker(v) || any(uv_hist < vec2<f32>(0.0)) || any(uv_hist > vec2<f32>(1.0))) {
            history_weight = 0.0;
        }
        if (history_weight > 0.0) {
            // Bilinear by hand: the four texels are needed one by one.
            let hist_dims = vec2<i32>(textureDimensions(history_tex, 0));
            let hp = uv_hist * vec2<f32>(hist_dims) - vec2<f32>(0.5);
            let h0 = vec2<i32>(floor(hp));
            let fr = hp - floor(hp);
            let h_hi = hist_dims - vec2<i32>(1);
            let t00 = textureLoad(history_tex, clamp(h0, vec2<i32>(0), h_hi), 0);
            let t10 = textureLoad(history_tex, clamp(h0 + vec2<i32>(1, 0), vec2<i32>(0), h_hi), 0);
            let t01 = textureLoad(history_tex, clamp(h0 + vec2<i32>(0, 1), vec2<i32>(0), h_hi), 0);
            let t11 = textureLoad(history_tex, clamp(h0 + vec2<i32>(1, 1), vec2<i32>(0), h_hi), 0);
            let w00 = (1.0 - fr.x) * (1.0 - fr.y);
            let w10 = fr.x * (1.0 - fr.y);
            let w01 = (1.0 - fr.x) * fr.y;
            let w11 = fr.x * fr.y;
            history = t00 * w00 + t10 * w10 + t01 * w01 + t11 * w11;
            // The guide against the range of the stored ones the fetch
            // blends, not their blend: at the edge of a bright source's
            // footprint the blend differs from every texel's own value on
            // any sub-texel motion, and dropping the history there every
            // frame loses the glow that the fetch's filtering spread into
            // those texels (5% of a thin line's halo in a slow orbit). Only
            // the texels that take part (weight above GUIDE_MIN_WEIGHT): in a
            // still image that is one, and the test is exact.
            let g00 = select(history.a, t00.a, w00 > GUIDE_MIN_WEIGHT);
            let g10 = select(history.a, t10.a, w10 > GUIDE_MIN_WEIGHT);
            let g01 = select(history.a, t01.a, w01 > GUIDE_MIN_WEIGHT);
            let g11 = select(history.a, t11.a, w11 > GUIDE_MIN_WEIGHT);
            let lo = min(min(g00, g10), min(g01, g11));
            let hi_g = max(max(g00, g10), max(g01, g11));
            let off = max(max(lo - guide, guide - hi_g), 0.0);
            history_weight *= 1.0 - smoothstep(GUIDE_LO, GUIDE_HI, off);
        }
    }

    let stabilized = min(
        mix(current, max(history.rgb, vec3<f32>(0.0)), history_weight),
        vec3<f32>(F16_MAX),
    );
    textureStore(dst_mip, dst_coords, vec4<f32>(stabilized, 1.0));
    textureStore(history_out, dst_coords, vec4<f32>(stabilized, guide));
}
