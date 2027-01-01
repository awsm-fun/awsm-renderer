// Specular anti-aliasing, for both ways of drawing opaque meshes: the visibility
// path's compute kernels and the forward path's fragment stage. They measure the
// footprint of a pixel each in their own way; what they make of it is here, so that
// a material is equally shiny on both.

// ── Roughness floor by texture LOD ─────────────────────────────────────────
// The floor stays ZERO until the MR texture is minified past
// SPEC_AA_FLOOR_START_LOD mips (close-ups are untouched), then rises
// SPEC_AA_FLOOR_PER_LOD of perceptual roughness per mip, capped at
// SPEC_AA_FLOOR_MAX so intentionally-mirrory distant surfaces still read as
// such. At the jetpack-joust floor's shimmer distance (mr LOD ≈ 3–4) the
// floor lands around 0.25–0.35 — wide enough to stop the dot crawl.
const SPEC_AA_FLOOR_START_LOD: f32 = 1.0;
const SPEC_AA_FLOOR_PER_LOD: f32 = 0.12;
const SPEC_AA_FLOOR_MAX: f32 = 0.45;

fn spec_aa_roughness_floor(perceptual_roughness: f32, mr_lod: f32) -> f32 {
    let rough_floor = min(
        SPEC_AA_FLOOR_PER_LOD * max(mr_lod - SPEC_AA_FLOOR_START_LOD, 0.0),
        SPEC_AA_FLOOR_MAX,
    );
    return max(perceptual_roughness, rough_floor);
}

// The LOD a texture is sampled at, from how far one pixel moves in its texels.
// Major-axis metric ON PURPOSE: even perfect anisotropic COLOR filtering cannot
// integrate a specular RESPONSE across the texels a grazing footprint spans, so
// the glints track the major axis.
fn spec_aa_lod(texels_dx: vec2<f32>, texels_dy: vec2<f32>) -> f32 {
    let rho2 = max(dot(texels_dx, texels_dx), dot(texels_dy, texels_dy));
    return max(0.5 * log2(max(rho2, 1e-12)), 0.0);
}

// ── Widening by the variance of the geometry normal ────────────────────────
// (Kaplanyan '13 / Tokuyoshi '19.) `dx2` and `dy2` are the squared changes of the
// geometry normal over one pixel, across and down.
const SPEC_AA_NORMAL_STRENGTH: f32 = 0.25;
const SPEC_AA_NORMAL_MAX_KERNEL: f32 = 0.18;

fn spec_aa_widen(perceptual_roughness: f32, dx2: f32, dy2: f32) -> f32 {
    let kernel2 = min(
        2.0 * SPEC_AA_NORMAL_STRENGTH * (dx2 + dy2),
        SPEC_AA_NORMAL_MAX_KERNEL,
    );
    let alpha = perceptual_roughness * perceptual_roughness;
    let alpha2 = min(alpha * alpha + kernel2, 1.0);
    // alpha² → alpha → perceptual.
    return sqrt(sqrt(alpha2));
}
