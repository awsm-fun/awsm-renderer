// Light culling compute shader (two-level / clustered).
//
// Two @compute entry points run as consecutive dispatches in one compute
// pass:
//
//   cs_tile  (Stage A): one workgroup per 2D screen tile (tile_x, tile_y).
//     Tests each punctual light's bounding sphere against the tile
//     column's four side planes (which are Z-independent) and
//     atomic-appends the survivors into the tile's slice of `tile_lights`.
//     The expensive side-plane test runs once per (tile, light) here
//     instead of once per (froxel, light) — a ~SLICE_COUNT× reduction in
//     side-plane work.
//
//   cs_main  (Stage B): one workgroup per 2D tile, one invocation per
//     Z slice. Each invocation walks its tile's candidate list from
//     `tile_lights`, applies the cheap per-slice Z-test (and, for spot
//     lights, a conservative cone test against the froxel's bounding
//     sphere — see `spot_cone_misses_sphere`), and appends the
//     survivors to its own froxel's slice of `lights_storage`. (It used to
//     be a 64-wide workgroup per froxel: 345k workgroups at 1920x1435 to
//     place a handful of lights, almost every invocation idle. On an M1
//     Max with 17 lights the whole cull went from 0.45 to 0.18 ms.) The
//     lists are those of a single-pass cull, because the side planes don't
//     depend on Z, so the tile candidate set is a superset of every froxel's
//     list in the column. `overflow_counter` + the runtime
//     `max_per_froxel_capacity` auto-grow work as before.
//
// WebGPU inserts a memory barrier between the two dispatches (cs_main
// reads `tile_lights` that cs_tile wrote), so a single compute pass
// suffices.
//
// The per-froxel slice base in `lights_storage` is
// `cull_params.mesh_indices_capacity_u32 + froxel_idx * stride`, where
// `stride = cull_params.max_per_froxel_capacity + 1` (slot 0 = atomic
// count, slots 1.. = light indices). The head region
// `[0..mesh_indices_capacity_u32)` is the CPU-written per-mesh slice and
// is left untouched here.

const TILE_PIXEL_SIZE: u32 = 16u;
// The NEAR plane's NDC z under the active depth convention. Reverse-Z maps
// near to 1.0; unprojecting the forward-Z near (0.0) under infinite-reverse
// is the far plane at infinity (w -> 0), which NaN'd the tile side planes
// and culled every punctual light.
const NEAR_NDC_Z: f32 = {% if reverse_z %}1.0{% else %}0.0{% endif %};
const SLICE_COUNT: u32 = {{ slice_count }}u;
const WORKGROUP_SIZE_LIGHTS: u32 = 64u;
// The per-2D-tile candidate budget is a **runtime** value
// (`cull_params.tile_light_capacity`, per-tile stride = budget + 1). The
// host grows it toward the live punctual-light count and sizes
// `tile_lights` to match — so a tile slice can't overflow and Stage B
// needs no fallback, while staying small for low-light scenes.

// Project an NDC corner (z = near plane) to a normalized view-space
// ray direction emanating from the camera origin. PERSPECTIVE ONLY — for
// orthographic cameras view rays are parallel (not origin-emanating), so
// this direction is meaningless; the ortho path uses `ndc_to_view_pos`
// + an axis-aligned box test instead (see `cs_tile`).
fn ndc_to_view_dir(ndc: vec2<f32>) -> vec3<f32> {
    let clip = vec4<f32>(ndc, NEAR_NDC_Z, 1.0);
    let view = camera_raw.inv_proj * clip;
    return normalize(view.xyz / view.w);
}

// Project an NDC corner (z = near plane) to a view-space POSITION
// (not normalized). For an orthographic projection the x/y of this point
// are the view-space box bounds of the tile column (constant in depth),
// which is exactly what the ortho side cull needs.
fn ndc_to_view_pos(ndc: vec2<f32>) -> vec3<f32> {
    let clip = vec4<f32>(ndc, NEAR_NDC_Z, 1.0);
    let view = camera_raw.inv_proj * clip;
    return view.xyz / view.w;
}

// The view-space x/y extent of a screen tile's column. Used by the
// orthographic side cull (the frustum column is an axis-aligned box, not
// a pyramid, so the perspective side-plane construction does not apply).
struct TileViewBox {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
};

fn tile_view_box(tile_x: u32, tile_y: u32) -> TileViewBox {
    let viewport_f = vec2<f32>(f32(cull_params.viewport_w), f32(cull_params.viewport_h));
    let tile_pixel_min = vec2<f32>(f32(tile_x), f32(tile_y)) * f32(TILE_PIXEL_SIZE);
    let tile_pixel_max = min(tile_pixel_min + vec2<f32>(f32(TILE_PIXEL_SIZE)), viewport_f);
    let ndc_x_min = tile_pixel_min.x / viewport_f.x * 2.0 - 1.0;
    let ndc_x_max = tile_pixel_max.x / viewport_f.x * 2.0 - 1.0;
    let ndc_y_min = 1.0 - tile_pixel_max.y / viewport_f.y * 2.0;
    let ndc_y_max = 1.0 - tile_pixel_min.y / viewport_f.y * 2.0;
    let lo = ndc_to_view_pos(vec2<f32>(ndc_x_min, ndc_y_min));
    let hi = ndc_to_view_pos(vec2<f32>(ndc_x_max, ndc_y_max));
    var b: TileViewBox;
    b.min_x = min(lo.x, hi.x);
    b.max_x = max(lo.x, hi.x);
    b.min_y = min(lo.y, hi.y);
    b.max_y = max(lo.y, hi.y);
    return b;
}

// Perspective vs orthographic: a perspective projection has
// `proj[3].w == 0` (the w' = -z perspective divide); orthographic has
// `proj[3].w == 1`. Mirrors `CameraMatrices::is_orthographic` on the CPU.
fn camera_is_orthographic() -> bool {
    return abs(camera_raw.proj[3].w) > 0.5;
}

// Distance from sphere center to the plane `dot(normal, p) = 0` passing
// through the origin. Positive when the center is on the inward side.
fn signed_dist_through_origin(normal: vec3<f32>, p: vec3<f32>) -> f32 {
    return dot(normal, p);
}

// The four inward side-plane normals of a screen tile's view-space
// frustum column. Z-independent, so every froxel in the column shares
// them — which is exactly why Stage A can compute the side test once.
struct SidePlanes {
    left: vec3<f32>,
    right: vec3<f32>,
    top: vec3<f32>,
    bottom: vec3<f32>,
};

fn tile_side_planes(tile_x: u32, tile_y: u32) -> SidePlanes {
    let viewport_f = vec2<f32>(f32(cull_params.viewport_w), f32(cull_params.viewport_h));
    let tile_pixel_min = vec2<f32>(f32(tile_x), f32(tile_y)) * f32(TILE_PIXEL_SIZE);
    let tile_pixel_max = min(tile_pixel_min + vec2<f32>(f32(TILE_PIXEL_SIZE)), viewport_f);

    // WebGPU screen-space: top-left origin, Y down. NDC: +Y up.
    let ndc_x_min = tile_pixel_min.x / viewport_f.x * 2.0 - 1.0;
    let ndc_x_max = tile_pixel_max.x / viewport_f.x * 2.0 - 1.0;
    let ndc_y_min = 1.0 - tile_pixel_max.y / viewport_f.y * 2.0;
    let ndc_y_max = 1.0 - tile_pixel_min.y / viewport_f.y * 2.0;

    let bl = ndc_to_view_dir(vec2<f32>(ndc_x_min, ndc_y_min));
    let br = ndc_to_view_dir(vec2<f32>(ndc_x_max, ndc_y_min));
    let tl = ndc_to_view_dir(vec2<f32>(ndc_x_min, ndc_y_max));
    let tr = ndc_to_view_dir(vec2<f32>(ndc_x_max, ndc_y_max));

    // Right-handed cross products oriented so dot(normal, interior_ray) > 0.
    var planes: SidePlanes;
    planes.left = normalize(cross(tl, bl));
    planes.right = normalize(cross(br, tr));
    planes.top = normalize(cross(tr, tl));
    planes.bottom = normalize(cross(bl, br));
    return planes;
}

// ── Stage A: per-2D-tile side-plane cull ──────────────────────────────
@compute @workgroup_size(WORKGROUP_SIZE_LIGHTS)
fn cs_tile(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let tile_x = wid.x;
    let tile_y = wid.y;
    if (tile_x >= cull_params.tiles_x || tile_y >= cull_params.tiles_y) {
        return;
    }

    let tile_cap = cull_params.tile_light_capacity;
    let tile_idx = tile_y * cull_params.tiles_x + tile_x;
    let tile_base = tile_idx * (tile_cap + 1u);

    // Thread 0 resets the per-tile candidate count.
    if (lid.x == 0u) {
        atomicStore(&tile_lights[tile_base], 0u);
    }

    // Tile column geometry. Perspective uses 4 side planes through the
    // camera origin; orthographic uses an axis-aligned view-space box
    // (parallel rays — the pyramid plane construction does not apply).
    let is_ortho = camera_is_orthographic();
    let planes = tile_side_planes(tile_x, tile_y);
    let vbox = tile_view_box(tile_x, tile_y);

    // Sync so all threads see the zeroed count before appending.
    workgroupBarrier();

    let total_lights = lights_info.data.x;  // n_lights
    var li = lid.x;
    loop {
        if (li >= total_lights) { break; }

        let p = lights[li];
        let kind = u32(p.kind_outer_pad.x);
        // Skip directional lights — infinite extent; they live in the
        // shading shaders' global-prefix loop.
        // A light with no radiance (switched off: intensity or colour 0)
        // lights nothing, so it is never a candidate. Every froxel walk
        // (prep, opaque, transparent) reads these lists, so they all skip it
        // alike and the prep shadow slots stay aligned.
        let radiance = p.color_intensity.w * max(p.color_intensity.x, max(p.color_intensity.y, p.color_intensity.z));
        if (kind != 1u && radiance > 0.0) {
            let pos_world = p.pos_range.xyz;
            let range = p.pos_range.w;
            let pos_view = (camera_raw.view * vec4<f32>(pos_world, 1.0)).xyz;

            // Side test only (no Z): a sphere straddling or inside the
            // tile column is a candidate for some froxel in it. Stage B
            // applies the Z-slice test.
            var side_ok: bool;
            if (is_ortho) {
                // Orthographic: view-space column is a box; the sphere
                // overlaps it iff its center is within `range` of the
                // box in x and y.
                side_ok = pos_view.x >= vbox.min_x - range
                    && pos_view.x <= vbox.max_x + range
                    && pos_view.y >= vbox.min_y - range
                    && pos_view.y <= vbox.max_y + range;
            } else {
                let l_ok = signed_dist_through_origin(planes.left, pos_view) >= -range;
                let r_ok = signed_dist_through_origin(planes.right, pos_view) >= -range;
                let t_ok = signed_dist_through_origin(planes.top, pos_view) >= -range;
                let b_ok = signed_dist_through_origin(planes.bottom, pos_view) >= -range;
                side_ok = l_ok && r_ok && t_ok && b_ok;
            }

            if (side_ok) {
                let slot = atomicAdd(&tile_lights[tile_base], 1u);
                // `tile_cap` tracks the live punctual-light count, which
                // bounds candidates-per-tile, so `slot` is always in
                // range; the guard is defense-in-depth.
                if (slot < tile_cap) {
                    atomicStore(&tile_lights[tile_base + 1u + slot], li);
                }
            }
        }

        li = li + WORKGROUP_SIZE_LIGHTS;
    }
}

// ── Spot cone vs froxel ───────────────────────────────────────────────
//
// A spot light is zero outside its outer cone: every consumer of these lists
// goes through `light_sample`, whose `spot_falloff(inner_cos, outer_cos,
// cos_l)` is `saturate((cos_l - outer_cos) / (inner_cos - outer_cos))^2` —
// exactly 0 once `cos_l <= outer_cos` (given `inner_cos > outer_cos`). So a
// froxel that lies ENTIRELY outside the outer cone can drop the light and no
// pixel changes. With long-range spots in a small room the bounding-sphere
// test alone puts every spot in every froxel.
//
// The test is sphere-vs-cone on a bounding sphere of the froxel, and it only
// ever errs toward keeping the light:
//
//   * The froxel's bound is a union of `CONE_SUB_SPHERES` spheres, one per
//     depth sub-slab, each the sphere around the view-space AABB of that
//     slab's 8 corners, with the tile grown by `CONE_TILE_PAD_PIXELS` on
//     every side (TAA jitter moves a pixel's reconstructed position by up to
//     half a pixel off the unjittered tile; the pad also absorbs boundary
//     rounding). The light is dropped only if EVERY sub-sphere misses.
//   * Each sphere is inflated again per light (`CONE_PAD_*`) so a point whose
//     shaded `cos_l` rounds a hair inside the cone is still covered.
//   * The test is skipped (light kept) for anything the argument above does
//     not cover: outer angle >= 90 deg, a cone too narrow for the angular
//     margin to mean anything, `inner_cos <= outer_cos` (the falloff is then
//     inverted or 0/0, not zero outside), a zero direction, the LAST slice
//     (consumers clamp every depth beyond `z_far` into it, so it is unbounded)
//     and slice 0 of an orthographic camera (unbounded toward the eye; under
//     perspective slice 0 is bounded by the eye itself and is extended to it).

// Depth sub-slabs (one bounding sphere each) a froxel is cut into for the
// cone test.
const CONE_SUB_SPHERES: u32 = 4u;
// Tile growth, in pixels per side, for the cone test's froxel bound only.
const CONE_TILE_PAD_PIXELS: f32 = 1.0;
// Per-light inflation of the froxel sphere: a fraction of its radius, plus a
// fraction of the distances involved (an angular margin of ~1e-3 rad as seen
// from the apex, orders above f32 error in the shaded `cos_l`), plus a term
// for the absolute precision of world-space positions far from the origin.
const CONE_PAD_RADIUS_SCALE: f32 = 1.02;
const CONE_PAD_PER_DISTANCE: f32 = 1e-3;
const CONE_PAD_PER_WORLD_UNIT: f32 = 4e-6;
const CONE_PAD_ABS: f32 = 1e-4;
// Outer cosines the cone test is run for: (0, 0.9999), i.e. half-angles from
// ~0.8 deg up to (not including) 90 deg.
const CONE_MAX_OUTER_COS: f32 = 0.9999;

// Sentinel `cos` for "no cone test for this candidate".
const CONE_NONE: f32 = -2.0;

// xyz = unit cone axis in view space, w = outer-cone cosine — or
// `CONE_NONE` in w when the light must not be cone-tested.
fn light_view_cone(p: LightPacked) -> vec4<f32> {
    let outer_cos = p.kind_outer_pad.y;
    let inner_cos = p.dir_inner.w;
    let dir_view = (camera_raw.view * vec4<f32>(p.dir_inner.xyz, 0.0)).xyz;
    let len_sq = dot(dir_view, dir_view);
    // Every comparison is written so a NaN fails it.
    let testable = u32(p.kind_outer_pad.x) == 3u
        && outer_cos > 0.0
        && outer_cos < CONE_MAX_OUTER_COS
        && inner_cos > outer_cos
        && dot(p.dir_inner.xyz, p.dir_inner.xyz) > 0.25
        && len_sq > 1e-12;
    if (!testable) {
        return vec4<f32>(0.0, 0.0, -1.0, CONE_NONE);
    }
    return vec4<f32>(dir_view * inverseSqrt(len_sq), outer_cos);
}

// True when the sphere (`center`, `radius`) lies entirely outside the
// infinite cone (`apex`, unit `axis`, half-angle acos(`cos_a`), 0 < cos_a < 1).
//
// `lateral = cos_a * perp - sin_a * along` is the signed distance to the
// cone's side as a function of the point; it is <= 0 exactly on the cone and
// 1-Lipschitz, so `lateral(center) > radius` puts every point of the sphere
// strictly outside. `along < -radius` is the sphere wholly behind the apex
// plane, where `cos_l < 0 < cos_a`. The light's RANGE is not tested here —
// Stage A's side planes and Stage B's Z test already bound it.
fn spot_cone_misses_sphere(
    apex: vec3<f32>,
    axis: vec3<f32>,
    cos_a: f32,
    center: vec3<f32>,
    radius: f32,
) -> bool {
    let v = center - apex;
    let along = dot(v, axis);
    // Not sqrt(|v|^2 - along^2): that cancels when v is near the axis.
    let perp = length(v - axis * along);
    let sin_a = sqrt(max(1.0 - cos_a * cos_a, 0.0));
    let lateral = cos_a * perp - sin_a * along;
    return lateral > radius || along < -radius;
}

// The x/y extent of a tile column (the tile grown by `CONE_TILE_PAD_PIXELS`)
// as a function of view depth z >= 0: a point of the column at depth z has
//     base_lo + slope_lo * z  <=  xy  <=  base_hi + slope_hi * z
// (component-wise). Perspective: base = 0 and slope = the per-unit-depth rays
// through the tile's corners (corner at depth z = near-plane corner * z /
// near). Orthographic: slope = 0 and base = the near-plane corners' x/y.
// `ok` is false when no finite bound could be built (cone test skipped).
struct ConeColumn {
    base_lo: vec2<f32>,
    base_hi: vec2<f32>,
    slope_lo: vec2<f32>,
    slope_hi: vec2<f32>,
    ok: bool,
};

fn cone_column(tile_x: u32, tile_y: u32, is_ortho: bool) -> ConeColumn {
    let viewport_f = vec2<f32>(f32(cull_params.viewport_w), f32(cull_params.viewport_h));
    let tile_pixel_min = vec2<f32>(f32(tile_x), f32(tile_y)) * f32(TILE_PIXEL_SIZE);
    let tile_pixel_max = min(tile_pixel_min + vec2<f32>(f32(TILE_PIXEL_SIZE)), viewport_f);
    let px_min = tile_pixel_min - vec2<f32>(CONE_TILE_PAD_PIXELS);
    let px_max = tile_pixel_max + vec2<f32>(CONE_TILE_PAD_PIXELS);
    let ndc_x = vec2<f32>(px_min.x, px_max.x) / viewport_f.x * 2.0 - 1.0;
    let ndc_y = 1.0 - vec2<f32>(px_max.y, px_min.y) / viewport_f.y * 2.0;

    var lo = vec2<f32>(3.0e38);
    var hi = vec2<f32>(-3.0e38);
    var ok = true;
    for (var c: u32 = 0u; c < 4u; c = c + 1u) {
        let near_pos = ndc_to_view_pos(vec2<f32>(ndc_x[c & 1u], ndc_y[c >> 1u]));
        var xy = near_pos.xy;
        if (!is_ortho) {
            // The near plane sits at view z = -near < 0.
            let depth = -near_pos.z;
            ok = ok && depth > 1e-12;
            xy = near_pos.xy / depth;
        }
        lo = min(lo, xy);
        hi = max(hi, xy);
    }
    // A NaN/inf corner fails this.
    ok = ok && lo.x <= hi.x && lo.y <= hi.y
        && max(max(abs(lo.x), abs(lo.y)), max(abs(hi.x), abs(hi.y))) < 1.0e15;

    var col: ConeColumn;
    col.ok = ok;
    if (is_ortho) {
        col.base_lo = lo;
        col.base_hi = hi;
        col.slope_lo = vec2<f32>(0.0);
        col.slope_hi = vec2<f32>(0.0);
    } else {
        col.base_lo = vec2<f32>(0.0);
        col.base_hi = vec2<f32>(0.0);
        col.slope_lo = lo;
        col.slope_hi = hi;
    }
    return col;
}

// Bounding sphere (xyz = view-space centre, w = radius) of the part of
// `col` with view depth in [z_a, z_b] (0 <= z_a <= z_b): the sphere around
// the view-space AABB of that slab. The slab is the convex hull of its 8
// corners (a frustum slab under perspective, a box under orthographic), and
// the AABB below contains all 8.
fn cone_column_sphere(col: ConeColumn, z_a: f32, z_b: f32) -> vec4<f32> {
    let xy_lo = col.base_lo + min(col.slope_lo * z_a, col.slope_lo * z_b);
    let xy_hi = col.base_hi + max(col.slope_hi * z_a, col.slope_hi * z_b);
    let lo = vec3<f32>(xy_lo, -z_b);
    let hi = vec3<f32>(xy_hi, -z_a);
    return vec4<f32>((lo + hi) * 0.5, length(hi - lo) * 0.5);
}

// ── Stage B: per-froxel Z-slice refine ────────────────────────────────
// One workgroup per 2D tile; invocation `z` owns froxel (tile, z) outright,
// so its slice is written with plain stores. The tile's candidates are read
// once per workgroup, SLICE_COUNT at a time, into workgroup memory (index,
// view-space position + range, view-space spot cone), and every invocation
// tests its slice against them there instead of each re-reading
// `tile_lights` and `lights` itself.
var<workgroup> cand_count_shared: u32;
var<workgroup> cand_index: array<u32, SLICE_COUNT>;
// xyz = view-space position, w = range.
var<workgroup> cand_pos_range: array<vec4<f32>, SLICE_COUNT>;
// See `light_view_cone`.
var<workgroup> cand_cone: array<vec4<f32>, SLICE_COUNT>;

@compute @workgroup_size(SLICE_COUNT)
fn cs_main(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    // Uniform per workgroup (a dispatch never exceeds the grid), so the
    // barriers below are reached by every invocation.
    let tile_x = min(wid.x, cull_params.tiles_x - 1u);
    let tile_y = min(wid.y, cull_params.tiles_y - 1u);
    let z_slice = lid.x;

    let tiles_per_layer = cull_params.tiles_x * cull_params.tiles_y;
    let froxel_idx = z_slice * tiles_per_layer + tile_y * cull_params.tiles_x + tile_x;
    let froxel_stride = cull_params.max_per_froxel_capacity + 1u;
    let froxel_base = cull_params.mesh_indices_capacity_u32 + froxel_idx * froxel_stride;

    // Z range for this slice (exponential mapping). Positive forward.
    let s_lo = f32(z_slice) / f32(SLICE_COUNT);
    let s_hi = f32(z_slice + 1u) / f32(SLICE_COUNT);
    let z_lo = cull_params.z_near * exp(cull_params.log_far_over_near * s_lo);
    let z_hi = cull_params.z_near * exp(cull_params.log_far_over_near * s_hi);

    // This froxel's bound for the spot cone test: CONE_SUB_SPHERES spheres,
    // one per equal-depth sub-slab (a froxel is many times deeper than it is
    // wide, so one sphere around the whole of it would be mostly empty).
    // Slice 0 reaches back to the eye under perspective (consumers clamp
    // nearer depths into it, and nothing is visible behind the eye); the
    // unbounded slices are not cone-tested at all (see the notes above
    // `spot_cone_misses_sphere`).
    let is_ortho = camera_is_orthographic();
    var cone_testable = z_slice + 1u < SLICE_COUNT && !(is_ortho && z_slice == 0u);
    var cone_spheres: array<vec4<f32>, CONE_SUB_SPHERES>;
    if (cone_testable) {
        let col = cone_column(tile_x, tile_y, is_ortho);
        let cone_z_lo = select(z_lo, 0.0, z_slice == 0u);
        // The part of the per-light inflation that doesn't depend on the light.
        let world_pad = CONE_PAD_PER_WORLD_UNIT * length(camera_raw.position.xyz) + CONE_PAD_ABS;
        cone_testable = col.ok && cone_z_lo >= 0.0 && z_hi >= cone_z_lo && z_hi < 1.0e15;
        for (var k: u32 = 0u; k < CONE_SUB_SPHERES; k = k + 1u) {
            // Each sub-slab is cut a little wide so neighbours overlap
            // instead of meeting at a rounded boundary.
            let z_a = mix(cone_z_lo, z_hi, max(f32(k) - 0.01, 0.0) / f32(CONE_SUB_SPHERES));
            let z_b = mix(cone_z_lo, z_hi, min(f32(k) + 1.01, f32(CONE_SUB_SPHERES)) / f32(CONE_SUB_SPHERES));
            let sphere = cone_column_sphere(col, z_a, z_b);
            cone_spheres[k] = vec4<f32>(
                sphere.xyz,
                sphere.w * CONE_PAD_RADIUS_SCALE
                    + CONE_PAD_PER_DISTANCE * length(sphere.xyz)
                    + world_pad,
            );
        }
    }

    // Candidates from this froxel's 2D tile (written by cs_tile). All are
    // non-directional and already passed the side planes.
    let tile_cap = cull_params.tile_light_capacity;
    let tile_idx = tile_y * cull_params.tiles_x + tile_x;
    let tile_base = tile_idx * (tile_cap + 1u);
    if (lid.x == 0u) {
        cand_count_shared = min(atomicLoad(&tile_lights[tile_base]), tile_cap);
    }
    let cand_count = workgroupUniformLoad(&cand_count_shared);

    var count: u32 = 0u;
    var dropped: u32 = 0u;
    for (var chunk: u32 = 0u; chunk < cand_count; chunk = chunk + SLICE_COUNT) {
        let ci = chunk + lid.x;
        if (ci < cand_count) {
            let light_index = atomicLoad(&tile_lights[tile_base + 1u + ci]);
            let p = lights[light_index];
            cand_index[lid.x] = light_index;
            cand_pos_range[lid.x] = vec4<f32>(
                (camera_raw.view * vec4<f32>(p.pos_range.xyz, 1.0)).xyz,
                p.pos_range.w,
            );
            cand_cone[lid.x] = light_view_cone(p);
        }
        workgroupBarrier();
        let n = min(cand_count - chunk, SLICE_COUNT);
        for (var j: u32 = 0u; j < n; j = j + 1u) {
            let pos_range = cand_pos_range[j];
            let view_z = -pos_range.z;
            let range = pos_range.w;
            // Z-plane test: sphere span [view_z - range, view_z + range] must
            // overlap [z_lo, z_hi]. The side planes already passed in Stage A.
            var keep = (view_z + range >= z_lo) && (view_z - range <= z_hi);
            // Spot cone test: drop the light when every (inflated)
            // sub-sphere of the froxel is wholly outside its outer cone.
            let cone = cand_cone[j];
            if (keep && cone_testable && cone.w > 0.0) {
                let light_pad = CONE_PAD_PER_DISTANCE * length(pos_range.xyz);
                // No early `break`: the loop is 4 short iterations, and the
                // barrier below wants plainly uniform control flow.
                var misses_all = true;
                for (var k: u32 = 0u; k < CONE_SUB_SPHERES; k = k + 1u) {
                    let sphere = cone_spheres[k];
                    misses_all = misses_all
                        && spot_cone_misses_sphere(pos_range.xyz, cone.xyz, cone.w, sphere.xyz, sphere.w + light_pad);
                }
                keep = !misses_all;
            }
            if (keep) {
                if (count < cull_params.max_per_froxel_capacity) {
                    lights_storage[froxel_base + 1u + count] = cand_index[j];
                    count = count + 1u;
                } else {
                    dropped = dropped + 1u;
                }
            }
        }
        workgroupBarrier();
    }
    // The stored count is what fit (consumers clamp it to
    // `max_per_froxel_capacity` anyway); the dropped ones raise the budget
    // next frame through the CPU's overflow readback.
    lights_storage[froxel_base] = count;
    if (dropped > 0u) {
        atomicAdd(&overflow_counter, dropped);
    }
}
