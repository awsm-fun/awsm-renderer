// --- constants & helpers -------------------------------------
const PI      : f32 = 3.1415926535897932384626433832795;
const TAU     : f32 = 6.283185307179586476925286766559; // 2*PI
const EPSILON : f32 = 1e-4;
const F32_MAX = 2139095039u;
const U32_MAX = 4294967295u;

fn saturate(x: f32) -> f32 { return clamp(x, 0.0, 1.0); }
fn saturate3(v: vec3<f32>) -> vec3<f32> { return clamp(v, vec3<f32>(0.0), vec3<f32>(1.0)); }

// attenuation for a point/spot light per KHR_lights_punctual:
//   attenuation = max(min(1 - (dist/range)^4, 1), 0) / dist^2
// When range == 0, falloff is omitted (light has unlimited range).
fn inverse_square(range: f32, dist: f32) -> f32 {
    let inv_sq = 1.0 / max(dist * dist, 1e-4);
    if (range <= 0.0) {
        return inv_sq;
    }
    let ratio = dist / range;
    let ratio4 = ratio * ratio * ratio * ratio;
    return saturate(1.0 - ratio4) * inv_sq;
}

fn safe_normalize(normal: vec3<f32>) -> vec3<f32> {
    let len_sq = dot(normal, normal);
    if (len_sq > 0.0) {
        return normal * inverseSqrt(len_sq);
    }
    // fallback: up vector to avoid NaNs; scene lighting expects unit normal
    return vec3<f32>(0.0, 0.0, 1.0);
}

fn join32(lo: u32, hi: u32) -> u32 {
  return (hi << 16u) | (lo & 0xFFFFu);
}

fn split16(x: u32) -> vec2<u32> {
  let lo = x & 0xFFFFu;
  let hi = x >> 16u;
  return vec2<u32>(lo, hi);
}

// ------------------------------------------------------------
// Octahedral normal encoding (unit normal <-> vec2)
// Encodes a unit normal into 2 channels with minimal distortion
// ------------------------------------------------------------
fn encode_octahedral(n_in: vec3<f32>) -> vec2<f32> {
    var n = n_in / (abs(n_in.x) + abs(n_in.y) + abs(n_in.z));
    if (n.z < 0.0) {
        let one = vec2<f32>(1.0, 1.0);
        // Not sign(): it is 0 for 0, which would fold -Z onto +Z. Matches the
        // `>= 0.0` tests in decode_octahedral.
        let sgn = select(vec2<f32>(-1.0), vec2<f32>(1.0), n.xy >= vec2<f32>(0.0));
        let wrapped = (one - abs(n.yx)) * sgn;
        n = vec3<f32>(wrapped.x, wrapped.y, n.z);
    }
    return n.xy * 0.5 + vec2<f32>(0.5, 0.5);
}

fn decode_octahedral(e: vec2<f32>) -> vec3<f32> {
    let f = e * 2.0 - vec2<f32>(1.0, 1.0);
    var n = vec3<f32>(f.x, f.y, 1.0 - abs(f.x) - abs(f.y));
    let t = clamp(-n.z, 0.0, 1.0);

    // Add -t where n.xy >= 0, else +t (per component)
    let vx = select(t, -t, n.x >= 0.0);
    let vy = select(t, -t, n.y >= 0.0);
    n = vec3<f32>(n.x + vx, n.y + vy, n.z);

    return normalize(n);
}

// ------------------------------------------------------------
// Stable canonical tangent/bitangent basis (Frisvad-style)
// Generates an orthonormal basis from a normal vector
// ------------------------------------------------------------
struct TB { t: vec3<f32>, b: vec3<f32> };

fn canonical_tb(n: vec3<f32>) -> TB {
    let d = dot(n.xy, n.xy);
    if (n.z < 0.0 && d < 1e-20) {
        return TB(vec3<f32>(0.0, -1.0, 0.0), vec3<f32>(-1.0,  0.0, 0.0));
    }
    // 1 / (1 + z) = (1 - z) / (x^2 + y^2) for a unit normal. The second form
    // keeps its precision close to -Z, where 1 + z cancels out.
    var a: f32;
    if (n.z < 0.0) {
        a = (1.0 - n.z) / d;
    } else {
        a = 1.0 / (1.0 + n.z);
    }
    let bb = -n.x * n.y * a;
    let t  = vec3<f32>(1.0 - n.x * n.x * a, bb, -n.x);
    let b  = vec3<f32>(bb, 1.0 - n.y * n.y * a, -n.y);
    return TB(t, b);
}

// ------------------------------------------------------------
// TBN packing/unpacking
// Pack: N (unit), T (unit), s (+1 right-handed, -1 left-handed)
// -> vec4<f32> : [octN.xy, angleU, signU]
// angleU = theta in [0,1] where theta is rotation of T in N's plane
// signU  = 1 for s>0, 0 for s<=0
// ------------------------------------------------------------
fn pack_normal_tangent(N: vec3<f32>, T: vec3<f32>, s: f32) -> vec4<f32> {
    // Round to the target's half floats here, and measure the tangent against
    // the normal the reader will decode: close to -Z the basis turns by many
    // degrees within one rounding step. Subnormals go to 0, as the target may
    // flush them.
    var octN   = unpack2x16float(pack2x16float(encode_octahedral(N)));
    octN       = select(octN, vec2<f32>(0.0), octN < vec2<f32>(6.103515625e-5));
    let tb     = canonical_tb(decode_octahedral(octN));
    let x      = dot(T, tb.t);
    let y      = dot(T, tb.b);
    let theta  = atan2(y, x);                 // [-PI, PI]
    let angleU = (theta + PI) / TAU;          // [0,1]
    let signU  = select(0.0, 1.0, s > 0.0);   // 0 or 1
    return vec4<f32>(octN.x, octN.y, angleU, signU);
}

// Unpack: vec4<f32> -> N, T, B (orthonormal)
struct TBN { N: vec3<f32>, T: vec3<f32>, B: vec3<f32> };

fn unpack_normal_tangent(rgba: vec4<f32>) -> TBN {
    let N     = decode_octahedral(rgba.xy);
    let theta = rgba.z * TAU - PI;           // [-PI, PI]
    let s     = select(-1.0, 1.0, rgba.w >= 0.5);

    let tb0 = canonical_tb(N);
    let T   = normalize(cos(theta) * tb0.t + sin(theta) * tb0.b);
    let B   = s * normalize(cross(N, T));
    return TBN(N, T, B);
}

// Convert relative indices to absolute indices (0 stays 0)
fn abs_index(base_index: u32, relative_index: u32) -> u32 {
    return select(0u, base_index + relative_index, relative_index != 0u);
}

// -------------------------------------------------------------
// IOR and Refraction Utilities
// -------------------------------------------------------------
// Moved here from brdf.wgsl so they're always available: the transparent pass's
// transmission helpers (sample_transmission_background_for_ior) use them even on
// non-PBR pipelines where brdf.wgsl is gated out. They're generic utilities, not
// BRDF lobes.

// Box-projected (parallax-corrected) environment sampling direction.
// Intersects the world-space ray (world_pos, dir_w) with the reflection
// probe's AABB (center_enabled.xyz ± half) and returns the direction from
// the box CENTER to the intersection point — so a cubemap authored/captured
// at the center reflects with correct parallax anywhere inside the box,
// instead of behaving like an infinitely-distant sky. center_enabled.w is
// the runtime enable gate (1.0 / 0.0): disabled (or a ray that can't hit
// the box — degenerate extents) returns dir_w unchanged.
//
// Standard slab exit-distance: the surface point is assumed inside (or
// near) the box, so the FURTHEST slab crossing along +dir is the exit.
fn box_project_env_dir(
    dir_w: vec3<f32>,
    world_pos: vec3<f32>,
    center_enabled: vec4<f32>,
    half_extents: vec3<f32>,
) -> vec3<f32> {
    if (center_enabled.w < 0.5) {
        return dir_w;
    }
    let center = center_enabled.xyz;
    // Clamp near-zero components away from 0 (sign-preserving; sign(0)=0
    // would divide by zero). A 1e-6 component puts that slab's crossing at
    // a huge |t| where it can never win the min() — the right limit.
    let safe_dir = select(
        sign(dir_w) * max(abs(dir_w), vec3<f32>(1e-6)),
        vec3<f32>(1e-6),
        abs(dir_w) < vec3<f32>(1e-12),
    );
    let inv_dir = vec3<f32>(1.0) / safe_dir;
    let t_a = (center + half_extents - world_pos) * inv_dir;
    let t_b = (center - half_extents - world_pos) * inv_dir;
    let t_max = max(t_a, t_b);
    let t_exit = min(min(t_max.x, t_max.y), t_max.z);
    // Outside-the-box surfaces (t_exit <= 0) keep the uncorrected direction:
    // the probe only describes the interior.
    if (t_exit <= 0.0) {
        return dir_w;
    }
    return (world_pos + dir_w * t_exit) - center;
}

// Get effective IOR value, defaulting to 1.5 when invalid (< 1.0).
// IOR = 1.0 is valid (air, no refraction), IOR < 1.0 is physically invalid.
fn effective_ior(ior: f32) -> f32 {
    return select(ior, 1.5, ior < 1.0);
}

// Convert index of refraction to F0 (reflectance at normal incidence).
// Default IOR of 1.5 yields F0 = 0.04 (standard dielectric).
fn ior_to_f0(ior: f32) -> f32 {
    let ior_val = effective_ior(ior);
    let ratio = (ior_val - 1.0) / (ior_val + 1.0);
    return ratio * ratio;
}

// Calculate refracted direction using Snell's law.
// Returns vec3(0) if total internal reflection occurs.
fn refract_direction(incident: vec3<f32>, normal: vec3<f32>, eta: f32) -> vec3<f32> {
    // Optimization: no refraction when eta ≈ 1.0 (same medium)
    if (abs(eta - 1.0) < 0.001) {
        return incident;
    }
    let cos_i = -dot(incident, normal);
    let sin_t2 = eta * eta * (1.0 - cos_i * cos_i);
    if (sin_t2 > 1.0) {
        return vec3<f32>(0.0);  // Signal TIR to caller
    }
    let cos_t = sqrt(1.0 - sin_t2);
    return eta * incident + (eta * cos_i - cos_t) * normal;
}
