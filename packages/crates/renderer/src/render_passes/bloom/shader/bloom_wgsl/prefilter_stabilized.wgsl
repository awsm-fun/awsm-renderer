// Bloom prefilter, stabilised over time (`TaaBloomSource::Stabilized`).
//
// The plain prefilter (`downsample.wgsl`, prefilter variant) of this frame's
// jittered HDR render, blended in linear HDR with last frame's result. Under
// TAA a bright source thinner than a pixel is hit on some jitter phases and
// missed on others, so the plain prefilter's output (and the whole glow built
// from it) changes every frame of a still image; its average over the jitter
// cycle is the reference's. The blend keeps that average and removes the
// change.
//
// Per texel, one of two histories:
// - HIT (this frame holds a source above the bloom threshold, and not far
//   less than the texel's own history): last frame's result is fetched along
//   the motion vector of the pixel most of the texel's energy comes from (the
//   sky's vector where that pixel is sky), and its weight fades out with that
//   pixel's speed: a moving source thinner than a pixel is missed on some
//   frames, and on those nothing carries its history along.
// - MISS (nothing above the threshold this frame, or far less than the
//   texel's own history: the jitter missed the source, or it is gone): the
//   texel's own history, in place, whatever moves behind it. Its weight is
//   the speed class stored with it (so the history of a source that was
//   moving is not held where it no longer is), and it ends after
//   `miss_limit` misses in a row: a source the jitter can see is hit at
//   least once in that many frames, so by then it is gone. Sooner for a
//   texel whose source was hit more often: two misses more than the longest
//   run it has seen.
// A hit LEVEL_RATIO times brighter or dimmer than the texel's recent hits
// starts over from this frame.
// Either history is dropped where the TAA resolve's output changed. The
// resolve is steady under the jitter and follows real change; each texel
// stores two guides from it (the brightest and the mean value under its
// footprint, as log2 so that a change counts by its ratio at any brightness),
// as a running average: around a thin source the resolve's own output moves
// by 20% and more from frame to frame.
// A texel with nothing above the threshold now and nothing in its history
// (most of a dark frame) takes no guide and costs the 13 taps and two loads.
//
// Askama template for the camera include and the depth convention only. The
// 13 taps, `soft_threshold` and `finite_hdr` are `downsample.wgsl`'s: keep
// them in step (pinned by `stabilized_prefilter_matches_the_plain_one`). The
// decision logic is mirrored on the CPU in `stabilize.rs` (`mirror`): keep
// the two in step by hand.

{% include "shared_wgsl/camera.wgsl" %}
{% include "shared_wgsl/taa/sky_velocity.wgsl" %}

struct BloomParams {
    threshold: f32,
    knee: f32,
    intensity: f32,
    scatter: f32,
    // Weight of the history in the blend, 1 - 1 / window: 0 on a reset frame.
    history_weight: f32,
    // The guides are log2(1 + guide_scale * value).
    guide_scale: f32,
    // Misses in a row after which a texel's own history ends.
    miss_limit: f32,
    // > 0.5: 25 guide taps instead of 9 (render scale below 1).
    guide_wide: f32,
};

// This frame's HDR render (`composite`, render size, jittered).
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> params: BloomParams;
@group(0) @binding(3) var dst_mip: texture_storage_2d<rgba16float, write>;
// Last frame's stabilised prefilter (rgb) and the number of frames it is
// the average of (a), mip-0 size.
@group(0) @binding(4) var history_tex: texture_2d<f32>;
// This frame's, for the next.
@group(0) @binding(5) var history_out: texture_storage_2d<rgba16float, write>;
// TAA's motion vectors (render size, UV units, `uv_prev = uv - v`).
@group(0) @binding(6) var velocity_tex: texture_2d<f32>;
// The TAA resolve's output (post size, linear HDR, before sharpening and
// before the HUD is drawn over it): the guide.
@group(0) @binding(7) var resolved_tex: texture_2d<f32>;
// Last frame's per-texel state, mip-0 size: x = guide (brightest), y = guide
// (mean), z = 1 + misses in a row + 16 x the longest run of misses the
// texel has seen between two hits (each 0..15), negative when the speed
// class is "moving", w = the level of the texel's recent hits.
@group(0) @binding(8) var aux_tex: texture_2d<f32>;
@group(0) @binding(9) var aux_out: texture_storage_2d<rgba16float, write>;
@group(0) @binding(10) var<uniform> camera_raw: CameraRaw;
// Scene depth (render size): which pixels are sky.
@group(0) @binding(11) var depth_tex: texture_depth_2d;

// A guide off by less than GUIDE_LO keeps the whole history; by GUIDE_HI or
// more, none. log2 units: a change of 19% and of 2 times in the resolved
// value, at any brightness above the guide's knee (1 / guide_scale). Tuned
// on the GPU: around a still 2-px glint the resolve's own output moves by
// more than 6% from frame to frame, and at 0.08 / 0.32 the glint's halo kept
// half of its frame-to-frame change (docs/TAA.md 7.8).
const GUIDE_LO: f32 = 0.25;
const GUIDE_HI: f32 = 1.0;
// Where the brightest thing under the footprint is broad in the resolved
// image (a 2 x 2 block of the 9 taps within 5% of the brightest), the
// resolve is steady and the brightest guide is held to 1.4% / 5.7%: a wide
// emitter that flickers, breathes or fades by less than a factor of 2 is
// followed on its frame instead of over the window.
const GUIDE_BROAD: f32 = 0.95;
const GUIDE_BROAD_LO: f32 = 0.02;
// (GUIDE_BROAD_HI is GUIDE_HI * GUIDE_BROAD_LO / GUIDE_LO = 0.08.)
// A footprint of this frame whose dimmest tap is within FLAT_LO of its
// brightest keeps no history; from FLAT_HI on, all of it.
const FLAT_LO: f32 = 0.02;
const FLAT_HI: f32 = 0.1;
// The stored guides are a running average of the recent ones (this share of
// each new one), so that the resolve's own frame-to-frame shimmer around a
// thin source is compared with its mean and not with its last value.
const GUIDE_BLEND: f32 = 0.25;
// The history's weight falls from all of it at SPEED_LO source pixels a
// frame to none at SPEED_HI.
const SPEED_LO: f32 = 0.15;
const SPEED_HI: f32 = 0.75;
// A stored guide counts in the range test when its texel's bilinear weight
// in the history fetch is above this.
const GUIDE_MIN_WEIGHT: f32 = 0.05;
// A frame is a MISS for a texel when it holds less than this share of the
// texel's own history. (A source one pixel wide or more is in every frame,
// at 0.6 to 1.4 of its average; one thinner is in a frame or not.)
const MISS_RATIO: f32 = 0.5;
// The frames over which a texel's own history ends once its limit of misses
// is reached (a fade, not a step).
const MISS_FADE: f32 = 2.0;
const MISS_MAX: f32 = 15.0;
// Misses beyond the texel's longest run so far before its history fades.
const MISS_SLACK: f32 = 2.0;
// A hit this many times brighter or dimmer than the texel's recent hits is a
// source that changed (the guide cannot see a source thinner than a pixel
// change brightness: the resolve leaves it near white at any level). A
// source's hits differ from phase to phase by where it falls under the
// kernel, and the stored level fades by 0.71 over a window: 4 is clear of
// both (the CPU mirror's still lines of 0.1 to 2.5 px never trip it).
const LEVEL_RATIO: f32 = 4.0;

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

fn max3(c: vec3<f32>) -> f32 {
    return max(c.r, max(c.g, c.b));
}

// Both components finite (the bit test of `finite_hdr`).
fn finite2(v: vec2<f32>) -> bool {
    let bits = bitcast<vec2<u32>>(v);
    return all((bits & vec2<u32>(0x7f800000u)) != vec2<u32>(0x7f800000u));
}

fn finite1(x: f32) -> bool {
    return (bitcast<u32>(x) & 0x7f800000u) != 0x7f800000u;
}

// One guide tap: acc = (brightest so far, sum so far) of the resolved
// image's brightest channel.
fn guide_tap(acc: vec2<f32>, uv: vec2<f32>) -> vec2<f32> {
    let m = max3(finite_hdr(textureSampleLevel(resolved_tex, samp, uv, 0.0).rgb));
    return vec2<f32>(max(acc.x, m), acc.y + m);
}

// The resolved image's brightest channel at one tap.
fn guide_value(uv: vec2<f32>) -> f32 {
    return max3(finite_hdr(textureSampleLevel(resolved_tex, samp, uv, 0.0).rgb));
}

fn min4(a: f32, b: f32, c: f32, d: f32) -> f32 {
    return min(min(a, b), min(c, d));
}

fn guide_log(value: f32) -> f32 {
    return log2(1.0 + params.guide_scale * value);
}

// How much of a tap's value is above the bloom threshold's knee: what it can
// add to the glow.
fn above_threshold(value: vec3<f32>) -> f32 {
    return max(max3(value) - (params.threshold - max(params.knee, 1e-4)), 0.0);
}

// `top` = (contribution, tap offset x, y): the heavier of it and a tap of
// this value, kernel weight and offset (source texels). Strictly heavier
// only, so the taps tried first win a tie.
fn heavier(top: vec3<f32>, value: vec3<f32>, weight: f32, offset: vec2<f32>) -> vec3<f32> {
    let s = above_threshold(value) * weight;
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

fn is_sky(depth: f32) -> bool {
    {% if reverse_z %}
    return depth <= 0.0;
    {% else %}
    return depth >= 1.0;
    {% endif %}
}

// How far `guide` is outside the range of the stored guides the fetch blends
// (those with a bilinear weight above GUIDE_MIN_WEIGHT; `blended` stands in
// for the others).
fn outside_range(guide: f32, blended: f32, stored: vec4<f32>, weights: vec4<f32>) -> f32 {
    let g = select(vec4<f32>(blended), stored, weights > vec4<f32>(GUIDE_MIN_WEIGHT));
    let lo = min(min(g.x, g.y), min(g.z, g.w));
    let hi = max(max(g.x, g.y), max(g.z, g.w));
    return max(max(lo - guide, guide - hi), 0.0);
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

    // The texel's own history and state (nothing on a reset frame).
    var own_raw = vec4<f32>(0.0);
    var own_aux = vec4<f32>(0.0, 0.0, 1.0, 0.0);
    if (params.history_weight > 0.0) {
        own_raw = textureLoad(history_tex, dst_coords, 0);
        own_aux = textureLoad(aux_tex, dst_coords, 0);
    }
    let own = finite_hdr(own_raw.rgb);
    // Nothing above the threshold now and nothing in the history: most of
    // a dark frame. No guide is taken (the nine taps of the resolved image
    // are most of this pass's cost) and none is stored; a source arriving
    // next frame finds a stored guide of zero and starts from that frame.
    let idle = max3(current) <= 0.0 && max3(own) <= 0.0;

    // ---- The guides: the resolved image under the footprint -------------
    // Bilinear taps over the footprint of a..i: 3 x 3 two source texels
    // apart, or (render scale below 1, where a tap of the post-size image
    // covers less of a source texel) 5 x 5 at 1.2.
    var acc = vec2<f32>(0.0);
    var taps = 9.0;
    // The brightest thing under the footprint is broad in the resolved
    // image (not a line, not a glint): the resolve is steady there, and the
    // brightest guide is held to GUIDE_BROAD_LO / _HI instead of GUIDE_LO /
    // _HI.
    var broad = false;
    if (idle) {
        // No guide.
    } else if (params.guide_wide > 0.5) {
        taps = 25.0;
        acc = guide_tap(acc, uv + texel * vec2<f32>(-2.4, -2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>(-1.2, -2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 0.0, -2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 1.2, -2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 2.4, -2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>(-2.4, -1.2));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 2.4, -1.2));
        acc = guide_tap(acc, uv + texel * vec2<f32>(-2.4,  0.0));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 2.4,  0.0));
        acc = guide_tap(acc, uv + texel * vec2<f32>(-2.4,  1.2));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 2.4,  1.2));
        acc = guide_tap(acc, uv + texel * vec2<f32>(-2.4,  2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>(-1.2,  2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 0.0,  2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 1.2,  2.4));
        acc = guide_tap(acc, uv + texel * vec2<f32>( 2.4,  2.4));
        // The inner 3 x 3 one by one, for the same 2 x 2 block test.
        let u0 = guide_value(uv + texel * vec2<f32>(-1.2, -1.2));
        let u1 = guide_value(uv + texel * vec2<f32>( 0.0, -1.2));
        let u2 = guide_value(uv + texel * vec2<f32>( 1.2, -1.2));
        let u3 = guide_value(uv + texel * vec2<f32>(-1.2,  0.0));
        let u4 = guide_value(uv);
        let u5 = guide_value(uv + texel * vec2<f32>( 1.2,  0.0));
        let u6 = guide_value(uv + texel * vec2<f32>(-1.2,  1.2));
        let u7 = guide_value(uv + texel * vec2<f32>( 0.0,  1.2));
        let u8 = guide_value(uv + texel * vec2<f32>( 1.2,  1.2));
        acc = vec2<f32>(
            max(
                acc.x,
                max(max(max(u0, u1), max(u2, u3)), max(max(u4, u5), max(max(u6, u7), u8))),
            ),
            acc.y + u0 + u1 + u2 + u3 + u4 + u5 + u6 + u7 + u8,
        );
        let block = max(
            max(min4(u0, u1, u3, u4), min4(u1, u2, u4, u5)),
            max(min4(u3, u4, u6, u7), min4(u4, u5, u7, u8)),
        );
        broad = block >= GUIDE_BROAD * acc.x
            && block > params.threshold - max(params.knee, 1e-4);
    } else {
        let t0 = guide_value(uv + texel * vec2<f32>(-2.0, -2.0));
        let t1 = guide_value(uv + texel * vec2<f32>( 0.0, -2.0));
        let t2 = guide_value(uv + texel * vec2<f32>( 2.0, -2.0));
        let t3 = guide_value(uv + texel * vec2<f32>(-2.0,  0.0));
        let t4 = guide_value(uv);
        let t5 = guide_value(uv + texel * vec2<f32>( 2.0,  0.0));
        let t6 = guide_value(uv + texel * vec2<f32>(-2.0,  2.0));
        let t7 = guide_value(uv + texel * vec2<f32>( 0.0,  2.0));
        let t8 = guide_value(uv + texel * vec2<f32>( 2.0,  2.0));
        acc = vec2<f32>(
            max(max(max(t0, t1), max(t2, t3)), max(max(t4, t5), max(max(t6, t7), t8))),
            t0 + t1 + t2 + t3 + t4 + t5 + t6 + t7 + t8,
        );
        // A 2 x 2 block of the taps at the brightest one's level: the
        // source is 4 px and more across in the resolved image, both ways.
        let block = max(
            max(min4(t0, t1, t3, t4), min4(t1, t2, t4, t5)),
            max(min4(t3, t4, t6, t7), min4(t4, t5, t7, t8)),
        );
        // And bright enough to bloom: a floor too dim for that is broad and
        // flat as well, and the resolve shows a thin source over a MOVING
        // one only on the frames that hit it (`@thinback` fell to 86% of
        // its halo with the tolerance tightened there).
        broad = block >= GUIDE_BROAD * acc.x
            && block > params.threshold - max(params.knee, 1e-4);
    }
    let guide = vec2<f32>(guide_log(acc.x), guide_log(acc.y / taps));
    let broad_gain = select(1.0, GUIDE_LO / GUIDE_BROAD_LO, broad);

    // `keep`: how much of the history survives this frame's tests, 0..1.
    var keep = 0.0;
    var history = vec4<f32>(0.0);
    var misses = 0.0;
    // The longest run of misses between two of the texel's hits: how long
    // a miss may last before it means the source is gone.
    var gap = 0.0;
    var speed_class = 1.0;
    // The guides to store: an average of the recent ones where the history
    // was kept (see GUIDE_BLEND), this frame's where it was not.
    var guide_store = guide;
    // This frame's value, and the level of a hit: the brightest tap, without
    // its kernel weight, so that where under the kernel the jitter put the
    // source this frame does not change it. Of the recent hits the largest
    // is stored, fading by 0.71 a window.
    let value_now = max3(current);
    let level_now = max(
        max(max(max3(e), max(max3(j), max3(k))), max(max3(l), max3(m))),
        max(
            max(max(max3(a), max3(b)), max(max3(c), max3(d))),
            max(max(max3(f), max3(g)), max(max3(h), max3(i))),
        ),
    );
    let level_min = min(
        min(min(max3(e), min(max3(j), max3(k))), min(max3(l), max3(m))),
        min(
            min(min(max3(a), max3(b)), min(max3(c), max3(d))),
            min(min(max3(f), max3(g)), min(max3(h), max3(i))),
        ),
    );
    var level = level_now;
    let own_class = select(0.0, 1.0, own_aux.z >= 0.0);
    let own_packed = max(abs(own_aux.z) - 1.0, 0.0);
    let own_gap = floor(own_packed / 16.0);
    let own_misses = own_packed - 16.0 * own_gap;
    if (idle) {
        // Still counted as a miss: the texel's source may only be between
        // two hits, its history already faded.
        misses = min(own_misses + 1.0, MISS_MAX);
        gap = own_gap;
    } else if (params.history_weight > 0.0) {

        // The tap that can add most to the glow (what it has above the
        // threshold, times its kernel weight; the centre tap wins a tie).
        var top = vec3<f32>(above_threshold(e) * 0.125, 0.0, 0.0);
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

        let level_fade = pow(0.70710678, 1.0 / max(params.miss_limit, 1.0));
        let miss = value_now < MISS_RATIO * max3(own);
        if (top.x > 0.0 && !miss) {
            // ---- HIT: along the source's motion vector ------------------
            // The run of misses that just ended, if it is the longest so
            // far. A texel that sat empty for MISS_MAX frames starts over: a
            // new source's runs are learnt from nothing (the first long one
            // costs it its history once).
            gap = select(max(own_misses, own_gap), 0.0, own_misses >= MISS_MAX);
            // The brightest of the four pixels under the top tap.
            let hi = vec2<i32>(src_dims) - vec2<i32>(1);
            let p0 = vec2<i32>(floor((uv + texel * top.yz) * vec2<f32>(src_dims) - vec2<f32>(0.5)));
            var best = vec3<f32>(-1.0, 0.0, 0.0);
            best = brighter(best, p0 + vec2<i32>(0, 0), hi);
            best = brighter(best, p0 + vec2<i32>(1, 0), hi);
            best = brighter(best, p0 + vec2<i32>(0, 1), hi);
            best = brighter(best, p0 + vec2<i32>(1, 1), hi);
            let best_uv = (best.yz + vec2<f32>(0.5)) * texel;

            let vel_dims = vec2<f32>(textureDimensions(velocity_tex, 0));
            let vel_p = clamp(
                vec2<i32>(best_uv * vel_dims),
                vec2<i32>(0),
                vec2<i32>(vel_dims) - vec2<i32>(1),
            );
            var v = textureLoad(velocity_tex, vel_p, 0).xy;
            // Sky has no geometry and its target is cleared to zero: its
            // vector is the camera's rotation (as in the resolve).
            let depth_dims = vec2<f32>(textureDimensions(depth_tex, 0));
            let depth_p = clamp(
                vec2<i32>(best_uv * depth_dims),
                vec2<i32>(0),
                vec2<i32>(depth_dims) - vec2<i32>(1),
            );
            if (is_sky(textureLoad(depth_tex, depth_p, 0))) {
                v = taa_sky_velocity(best_uv);
            }
            // A vector that is not finite, the marker, or one that leaves
            // the screen: no history. Fast motion: none either.
            var speed_keep = 0.0;
            var usable = false;
            if (finite2(v)) {
                let speed = length(v * vec2<f32>(src_dims));
                let uv_hist = uv - v;
                speed_keep = 1.0 - smoothstep(SPEED_LO, SPEED_HI, speed);
                usable = speed < SPEED_HI
                    && !is_marker(v)
                    && all(uv_hist >= vec2<f32>(0.0))
                    && all(uv_hist <= vec2<f32>(1.0));
            }
            speed_class = select(0.0, 1.0, speed_keep >= 0.5);
            if (usable) {
                // Bilinear by hand: the four texels are needed one by one.
                let uv_hist = uv - v;
                let hist_dims = vec2<i32>(textureDimensions(history_tex, 0));
                let hp = uv_hist * vec2<f32>(hist_dims) - vec2<f32>(0.5);
                let h0 = vec2<i32>(floor(hp));
                let fr = hp - floor(hp);
                let h_hi = hist_dims - vec2<i32>(1);
                let c00 = clamp(h0, vec2<i32>(0), h_hi);
                let c10 = clamp(h0 + vec2<i32>(1, 0), vec2<i32>(0), h_hi);
                let c01 = clamp(h0 + vec2<i32>(0, 1), vec2<i32>(0), h_hi);
                let c11 = clamp(h0 + vec2<i32>(1, 1), vec2<i32>(0), h_hi);
                let weights = vec4<f32>(
                    (1.0 - fr.x) * (1.0 - fr.y),
                    fr.x * (1.0 - fr.y),
                    (1.0 - fr.x) * fr.y,
                    fr.x * fr.y,
                );
                let t00 = textureLoad(history_tex, c00, 0);
                let t10 = textureLoad(history_tex, c10, 0);
                let t01 = textureLoad(history_tex, c01, 0);
                let t11 = textureLoad(history_tex, c11, 0);
                history = vec4<f32>(
                    finite_hdr(t00.rgb) * weights.x + finite_hdr(t10.rgb) * weights.y
                        + finite_hdr(t01.rgb) * weights.z + finite_hdr(t11.rgb) * weights.w,
                    dot(vec4<f32>(t00.a, t10.a, t01.a, t11.a), weights),
                );
                let a00 = textureLoad(aux_tex, c00, 0);
                let a10 = textureLoad(aux_tex, c10, 0);
                let a01 = textureLoad(aux_tex, c01, 0);
                let a11 = textureLoad(aux_tex, c11, 0);
                let blended = a00 * weights.x + a10 * weights.y + a01 * weights.z + a11 * weights.w;
                // Each guide against the range of the stored ones the fetch
                // blends, not their blend: at the edge of a bright source's
                // footprint the blend differs from every texel's own value
                // on any sub-texel motion, and dropping the history there
                // every frame loses the glow the fetch's filtering spread
                // into those texels. In a still image the fetch is one
                // texel and the test is exact.
                let off = max(
                    outside_range(guide.x, blended.x, vec4<f32>(a00.x, a10.x, a01.x, a11.x), weights)
                        * broad_gain,
                    outside_range(guide.y, blended.y, vec4<f32>(a00.y, a10.y, a01.y, a11.y), weights),
                );
                let guide_keep = 1.0 - smoothstep(GUIDE_LO, GUIDE_HI, off);
                // Nothing to average where this frame is flat under the
                // whole footprint (the inside of a wide emitter): the jitter
                // cannot change the prefilter there, and following the frame
                // costs nothing and lags nothing.
                let flat_keep = smoothstep(FLAT_LO, FLAT_HI, 1.0 - level_min / max(level_now, 1e-6));
                keep = speed_keep * guide_keep * flat_keep;
                guide_store = mix(guide, mix(blended.xy, guide, GUIDE_BLEND), guide_keep);
                // The source changed level: start over.
                let was = blended.w;
                if (was > 0.0 && (level_now > LEVEL_RATIO * was || level_now * LEVEL_RATIO < was)) {
                    keep = 0.0;
                } else {
                    level = max(level_now, was * level_fade);
                }
            }
        } else {
            // ---- MISS: the texel's own history, in place ----------------
            let off = max(abs(guide.x - own_aux.x) * broad_gain, abs(guide.y - own_aux.y));
            // A frame that HOLDS a source, at less than half the history and
            // LEVEL_RATIO below the texel's recent hits, is a source that
            // got dimmer, which the guides cannot see where the display is
            // saturated (a light going from 500 to 50 times white at +4 EV
            // is white before and after): it ends the history at once. A
            // smaller fall counts as a miss like any other. (Counting it
            // for more took 8% of a slowly moving line's glow: its dimmer
            // phases then dropped the history that its brighter ones
            // averaged with.)
            let present = top.x > 0.0;
            misses = min(own_misses + 1.0, MISS_MAX);
            gap = own_gap;
            // A source that was in every frame (a pixel wide or more) is
            // gone after MISS_SLACK misses; one the jitter finds every few
            // frames, after that many more than its longest run so far;
            // none later than `miss_limit`.
            let limit = min(params.miss_limit, own_gap + MISS_SLACK);
            speed_class = own_class;
            let dimmed = present && level_now * LEVEL_RATIO < own_aux.w;
            level = select(max(level_now, own_aux.w * level_fade), level_now, dimmed);
            history = vec4<f32>(own, own_raw.a);
            // (A tighter tolerance here, 0.08 / 0.32, ends the glow of a thin
            // source removed at render scale 0.67 / 0.5 on the next frame
            // instead of over 11, but takes 14% of the glow of a still
            // source a tenth of a pixel wide: the resolve's shimmer around
            // it is read as change on the frames that miss it.)
            let guide_keep = 1.0 - smoothstep(GUIDE_LO, GUIDE_HI, off);
            guide_store = mix(guide, mix(own_aux.xy, guide, GUIDE_BLEND), guide_keep);
            keep = select(1.0, 0.0, dimmed)
                * speed_class
                * guide_keep
                * (1.0 - smoothstep(limit, limit + MISS_FADE, misses));
        }
    }

    // The history is the average of `count` frames (at most window - 1, the
    // window being `miss_limit`), less what the tests dropped: its weight is
    // count / (count + 1). So a history that was just dropped is rebuilt as
    // a plain running average (this frame, then the mean of two, of three,
    // ...) and holds the right mean after one jitter cycle; started from one
    // frame at the steady weight, the frame the jitter HIT a thin source
    // would stay in it eight times too long. In the steady state the weight
    // is 1 - 1 / window (`history_weight`, which is 0 on a reset frame).
    // Anything not finite becomes "this frame".
    var count = clamp(history.a, 0.0, max(params.miss_limit - 1.0, 0.0)) * keep;
    count = select(0.0, count, finite1(count) && params.history_weight > 0.0);
    let w = count / (count + 1.0);
    let stabilized = finite_hdr(mix(current, history.rgb, w));
    textureStore(dst_mip, dst_coords, vec4<f32>(stabilized, 1.0));
    textureStore(history_out, dst_coords, vec4<f32>(stabilized, count + 1.0));
    // Finite by construction (logs of finite values above 1, a count capped
    // at MISS_MAX, a level under F16_MAX) except through the uniforms; the
    // tests make it so whatever those hold.
    let misses_out = 1.0
        + clamp(select(0.0, misses, finite1(misses)), 0.0, MISS_MAX)
        + 16.0 * clamp(select(0.0, gap, finite1(gap)), 0.0, MISS_MAX);
    textureStore(
        aux_out,
        dst_coords,
        vec4<f32>(
            select(vec2<f32>(0.0), guide_store, finite2(guide_store)),
            select(-misses_out, misses_out, speed_class >= 0.5),
            select(0.0, min(level, F16_MAX), finite1(level)),
        ),
    );
}
