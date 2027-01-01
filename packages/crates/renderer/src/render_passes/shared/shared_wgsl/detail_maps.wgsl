// Secondary / detail maps: how each one is blended over the main map. `detail` is
// the sampled texel. The visibility path and the forward path sample it each in
// their own way; the blending is here, so that it is the same on both.

// Base colour: x2 multiply overlay (mid-grey neutral).
fn detail_base_color(base: vec4<f32>, detail: vec4<f32>, strength: f32) -> vec4<f32> {
    return vec4<f32>(base.rgb * mix(vec3<f32>(1.0), detail.rgb * 2.0, strength), base.a);
}

// Photoshop-style scalar overlay: a < 0.5 darkens (2ab), a >= 0.5
// brightens (1 - 2(1-a)(1-b)). Neutral b = 0.5 is the identity, so the
// secondary-roughness strength lerp toward 0.5 makes strength 0 a no-op.
fn _pbr_overlay_scalar(a: f32, b: f32) -> f32 {
    if (a < 0.5) {
        return 2.0 * a * b;
    }
    return 1.0 - 2.0 * (1.0 - a) * (1.0 - b);
}

// Metallic-roughness: roughness (G) overlay-blends (mid-grey neutral), metallic
// (B) multiplies (white neutral).
fn detail_metallic_roughness(metallic_roughness: vec2<f32>, detail: vec4<f32>, strength: f32) -> vec2<f32> {
    return vec2<f32>(
        metallic_roughness.x * mix(1.0, detail.b, strength),
        _pbr_overlay_scalar(metallic_roughness.y, mix(0.5, detail.g, strength)),
    );
}

// Normal: RNM blend (Barré-Brisebois & Hill) in tangent space, before the TBN
// transform. `detail` is unpacked already, its XY scaled by the strength
// (flattening toward (0,0,1), the blend-neutral).
fn detail_normal(tangent_normal: vec3<f32>, detail: vec3<f32>) -> vec3<f32> {
    let t = normalize(tangent_normal) + vec3<f32>(0.0, 0.0, 1.0);
    let u = normalize(detail) * vec3<f32>(-1.0, -1.0, 1.0);
    return t * dot(t, u) / t.z - u;
}

// Occlusion: cavity multiply (white neutral).
fn detail_occlusion(occlusion: f32, detail: vec4<f32>, strength: f32) -> f32 {
    return occlusion * mix(1.0, detail.r, strength);
}

// Emissive: additive (black neutral).
fn detail_emissive(emissive: vec3<f32>, detail: vec4<f32>, strength: f32) -> vec3<f32> {
    return emissive + mix(vec3<f32>(0.0), detail.rgb, strength);
}
