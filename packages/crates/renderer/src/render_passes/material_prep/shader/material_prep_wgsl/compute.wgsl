// Material prep compute pass (Plan B). Runs once per pixel over the visibility
// buffer, after classify and before per-material shading, materializing the
// material-INDEPENDENT geometry-pool attributes (UV0 + vertex color) so the slim
// per-material kernel reads them instead of recomputing. World position is NOT
// written here (the slim shader keeps the cheap depth-unprojection); shadow
// visibility (stage 3) + the compact edge buffer (stage 5) land later.
//
// `join32` / `U32_MAX` come from math.wgsl; `MaterialMeshMeta` /
// `META_SIZE_IN_BYTES` come from material_mesh_meta.wgsl (included by
// bind_groups.wgsl, concatenated before this).
{% include "shared_wgsl/math.wgsl" %}

{% if shadows %}
// ── Shared per-pixel shadow-visibility computation (Plan B Stages 3b + 5b) ───
// The SINGLE source for the froxel-walk + sample_shadow + slot-pack logic, called
// by BOTH `cs_prep` (sample 0, pixel coords → full-screen prep_shadow_visibility)
// AND `cs_prep_edge` (per edge sample, per-sample normal → compact edge buffer).
// Returns the K shadow factors packed into `ceil(K/4)` vec4 layers (slot j ->
// layer j/4, channel j%4) — the caller textureStores each layer to its own
// target. Walks the canonical froxel order (froxel_walk.wgsl SSOT) and samples
// EXACTLY as `apply_lighting_per_froxel` does: directional incl. `* apply_sscs`
// (0.35 cap), punctual incl. `* apply_sscs` (0.9 cap — fills the cube map's
// contact "Peter Pan" donut). `receive_shadows` is NOT applied here (the lighting loop
// applies it at read time so the slot model stays material-independent). The
// caller passes the world position (sample-0 depth reconstruction in both kernels
// — see shade_sample's NOTE) + view_z + the per-pixel/per-sample surface normal.
//
// `MAX_PREP_SHADOW_LAYERS` = ceil(K/4) sized at the K ceiling so the return-array
// length is a compile constant; only the first `shadow_visibility_layers` are
// meaningful (the caller writes exactly that many).
const MAX_PREP_SHADOW_LAYERS: u32 = {{ shadow_visibility_layers }}u;

fn compute_shadow_visibility_packed(
    pixel_xy: vec2<f32>,
    world_pos: vec3<f32>,
    view_z: f32,
    normal: vec3<f32>,
) -> array<vec4<f32>, MAX_PREP_SHADOW_LAYERS> {
    var layers: array<vec4<f32>, MAX_PREP_SHADOW_LAYERS>;
    for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
        layers[l] = vec4<f32>(1.0, 1.0, 1.0, 1.0);
    }

    var slot: u32 = 0u;
    let k = {{ max_shadow_casters }}u;

    // Directional prefix.
    let n_dir = get_n_directional();
    for (var d = 0u; d < n_dir; d = d + 1u) {
        if (slot >= k) { break; }
        let light = get_light(get_directional_light_index(d));
        if (light.shadow_index != SHADOW_INDEX_NONE) {
            let ls = light_sample(light, normal, world_pos);
            var v = sample_shadow_directional(
                light.shadow_index,
                world_pos,
                shadow_normal_toward_light(normal, ls.light_dir),
                view_z,
            );
            v = v * apply_sscs(world_pos, -light.direction, shadow_globals.sscs_params.z);
            layers[slot / 4u][slot % 4u] = v;
            slot = slot + 1u;
        }
    }

    // Per-froxel punctual.
    let froxel_base = froxel_base_for_pixel(pixel_xy, view_z);
    let froxel_count = froxel_light_count(froxel_base);
    for (var i = 0u; i < froxel_count; i = i + 1u) {
        if (slot >= k) { break; }
        let li = lights_storage[froxel_base + 1u + i];
        let light = get_light(li);
        if (light.kind == 1u) { continue; }
        if (light.shadow_index != SHADOW_INDEX_NONE) {
            let ls = light_sample(light, normal, world_pos);
            var v = sample_shadow_directional(
                light.shadow_index,
                world_pos,
                shadow_normal_toward_light(normal, ls.light_dir),
                view_z,
            );
            // Punctual SSCS: bake the contact-shadow refinement into the prep
            // buffer so PRIMARY/EDGE reads include it, matching the inline
            // RECOMPUTE / no-prep paths in apply_lighting. Higher cap (0.9) than
            // directional's 0.35 — the cube map leaves a fully-lit "Peter Pan"
            // donut at ball-on-floor contacts that SSCS must fill, not just nudge.
            v = v * apply_sscs(world_pos, normalize(light.position - world_pos), shadow_globals.sscs_params.w);
            layers[slot / 4u][slot % 4u] = v;
            slot = slot + 1u;
        }
    }

    return layers;
}{% if half_res_shadows %}

// ── Half-resolution shadow mask (ShadowMaskResolution::Half) ────────────────
// `cs_prep_shadow_half` runs `compute_shadow_visibility_packed` once per 2x2
// pixel quad, at one pixel of the quad (the "sample pixel"), and records what
// surface that pixel is. `cs_prep` then fills each full-resolution pixel from
// the samples of the four nearest quads that are on the pixel's OWN surface,
// and runs `compute_shadow_visibility_packed` itself where there is none.
//
// "Own surface" is all of:
//  - same mesh and instance (a sample never crosses to another object);
//  - same froxel (the visibility slots are assigned in froxel light-list
//    order, so only then does slot j mean the same light);
//  - normals within HALF_NORMAL_COS_MIN;
//  - the sample lies in the pixel's plane, within HALF_PLANE_TOL_PIXELS pixel
//    footprints (an absolute distance, so a surface behind at any distance or
//    grazing angle fails it; measured along the mean of the two normals, which
//    is exact across a curved surface).
// A pixel that IS a sample pixel passes all four with itself and gets its own
// value. So a value only ever moves along one surface, between pixels at most
// two apart, and a pixel no sample qualifies for (a thin object, a silhouette
// corner, a crease) costs exactly what it costs at full resolution.

// Cosine of the largest normal difference a sample may have.
const HALF_NORMAL_COS_MIN: f32 = 0.9;
// Largest distance of a sample from the pixel's plane, in pixel footprints.
const HALF_PLANE_TOL_PIXELS: f32 = 1.5;
// Weight of a sample two pixels away on an axis where the pixel has one at
// distance zero: it only counts when that one is on another surface.
const HALF_BACKUP_WEIGHT: f32 = 0.001;

// Which pixel of each 2x2 quad is sampled: always the top-left one, with or
// without TAA. (0.46.4 moved it with TAA's jitter quadrant, meaning every pixel
// to be a sample pixel in some frames for the resolve to accumulate. It
// flickered instead: a pixel took its own sharp value in one frame and an
// interpolated one in the next, so shadow edges swung up to two pixels in a
// four-frame cycle, and the resolve's variance clip keeps both values as
// plausible history, so a still frame never settled. Under TAA the sample
// still moves by the sub-pixel jitter itself, which the resolve converges.)
fn half_res_offset() -> vec2<i32> {
    return vec2<i32>(0, 0);
}

// The pixel half-resolution texel `h` samples (clamped: with an odd size or
// an offset the last quad's pixel can lie outside the image).
fn half_sample_pixel(h: vec2<i32>, offset: vec2<i32>, dims: vec2<i32>) -> vec2<i32> {
    return min(h * 2 + offset, dims - vec2<i32>(1, 1));
}

// Mesh + instance identity of a pixel, from its visibility and barycentric
// texels. Not U32_MAX-safe by construction; a sky sample (U32_MAX) that
// collides still fails the normal and plane tests.
fn half_surface_id(material_meta_offset: u32, bary_raw: vec4<u32>) -> u32 {
    return material_meta_offset ^ (join32(bary_raw.z, bary_raw.w) * 0x9E3779B1u);
}

// World position of a pixel from its depth: the same reconstruction `cs_prep`
// does inline.
fn half_world_pos(cam: Camera, coords: vec2<i32>, depth: f32, dims: vec2<f32>) -> vec3<f32> {
    let pix_uv = (vec2<f32>(coords) + vec2<f32>(0.5, 0.5)) / dims;
    let ndc = vec3<f32>(pix_uv.x * 2.0 - 1.0, 1.0 - pix_uv.y * 2.0, depth);
    let view_h = cam.inv_proj * vec4<f32>(ndc, 1.0);
    return (cam.inv_view * vec4<f32>(view_h.xyz / max(view_h.w, 1e-8), 1.0)).xyz;
}

// The full-resolution pixel's packed shadow visibility, from the
// half-resolution samples on its surface (see the block comment above).
fn half_res_shadow_visibility(
    cam: Camera,
    coords: vec2<i32>,
    dims: vec2<u32>,
    world_pos: vec3<f32>,
    view_z: f32,
    normal: vec3<f32>,
    surface_id: u32,
) -> array<vec4<f32>, MAX_PREP_SHADOW_LAYERS> {
    let pixel_xy = vec2<f32>(f32(coords.x), f32(coords.y));
    let dims_i = vec2<i32>(dims);
    let dims_f = vec2<f32>(dims);
    let half_dims = vec2<i32>(textureDimensions(half_guide_in));
    let offset = half_res_offset();
    let froxel = froxel_base_for_pixel(pixel_xy, view_z);

    // World size of one pixel at this depth (clip w = view z under a
    // perspective projection, 1 under an orthographic one).
    let clip_w = abs(cam.proj[3][3] - cam.proj[2][3] * view_z);
    let footprint = 2.0 * clip_w / (abs(cam.proj[1][1]) * dims_f.y);
    // Compared against dot(normal + sample normal, delta), hence the 2.
    let plane_tol = 2.0 * HALF_PLANE_TOL_PIXELS * footprint;

    // The 2x2 quads around the pixel: `h0` is the one whose sample pixel is
    // at or before it on each axis (floor((coords - offset) / 2), written for
    // the -1 the offset can produce), `odd` whether the pixel sits between
    // two sample pixels on that axis (1) or on one (0).
    let rel = coords - offset;
    let h0 = (rel + vec2<i32>(2, 2)) / 2 - vec2<i32>(1, 1);
    let odd = rel - h0 * 2;

    var sums: array<vec4<f32>, MAX_PREP_SHADOW_LAYERS>;
    for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
        sums[l] = vec4<f32>(0.0);
    }
    var wsum = 0.0;
    for (var j: i32 = 0; j < 2; j = j + 1) {
        for (var i: i32 = 0; i < 2; i = i + 1) {
            let h = h0 + vec2<i32>(i, j);
            if (any(h < vec2<i32>(0, 0)) || any(h >= half_dims)) {
                continue;
            }
            let guide = textureLoad(half_guide_in, h, 0);
            if (guide.z != surface_id || guide.w != froxel) {
                continue;
            }
            let sample_normal = decode_octahedral(unpack2x16float(guide.y));
            if (dot(sample_normal, normal) < HALF_NORMAL_COS_MIN) {
                continue;
            }
            let sample_pos = half_world_pos(
                cam,
                half_sample_pixel(h, offset, dims_i),
                bitcast<f32>(guide.x),
                dims_f,
            );
            if (abs(dot(normal + sample_normal, sample_pos - world_pos)) > plane_tol) {
                continue;
            }
            // Bilinear over the sample pixels: 1/2 each between two, all on
            // the one the pixel sits on (the other is the backup).
            let wx = select(select(1.0, HALF_BACKUP_WEIGHT, i == 1), 0.5, odd.x == 1);
            let wy = select(select(1.0, HALF_BACKUP_WEIGHT, j == 1), 0.5, odd.y == 1);
            let w = wx * wy;
            for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
                sums[l] = sums[l] + textureLoad(half_shadow_in, h, i32(l), 0) * w;
            }
            wsum = wsum + w;
        }
    }

    if (wsum <= 0.0) {
        // No sample on this pixel's surface: full resolution, as without the
        // half-resolution path.
        return compute_shadow_visibility_packed(pixel_xy, world_pos, view_z, normal);
    }
    let inv_wsum = 1.0 / wsum;
    for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
        sums[l] = sums[l] * inv_wsum;
    }
    return sums;
}
{% endif %}
{% endif %}

// One vertex's UV set, read from the geometry pool at the given float offset
// (= uv_sets_index + set * 2). Mirrors texture_uvs.wgsl::_texture_uv_per_vertex.
// TODO(parity): factor the per-vertex attr fetch into a shared include consumed
// by both kernels.
fn prep_uv_at(data_off: u32, vert: u32, stride: u32, set_float_offset: u32) -> vec2<f32> {
    let o = data_off + vert * stride + set_float_offset;
    return vec2<f32>(visibility_data[o], visibility_data[o + 1u]);
}

// One vertex's COLOR set, at float offset (= color_sets_index + set * 4).
// Mirrors vertex_color_attrib.wgsl::_vertex_color_per_vertex.
fn prep_vcolor_at(data_off: u32, vert: u32, stride: u32, set_float_offset: u32) -> vec4<f32> {
    let o = data_off + vert * stride + set_float_offset;
    return vec4<f32>(visibility_data[o], visibility_data[o + 1u], visibility_data[o + 2u], visibility_data[o + 3u]);
}

@compute @workgroup_size(8, 8)
fn cs_prep(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = textureDimensions(uv_out);
    if (gid.x >= dims.x || gid.y >= dims.y) {
        return;
    }
    let coords = vec2<i32>(i32(gid.x), i32(gid.y));

    // Visibility: triangle id + per-mesh meta offset (split u32 via join32).
    let vis = textureLoad(visibility_data_tex, coords, 0);
    let triangle_index = join32(vis.x, vis.y);
    let material_meta_offset = join32(vis.z, vis.w);
    if (triangle_index == U32_MAX) {
        // Sky / no geometry — clear layer 0 (the slim shader never reads prep
        // for sky pixels, so the higher layers can be left untouched).
        textureStore(uv_out, coords, 0, vec4<f32>(0.0));
        textureStore(vcolor_out, coords, 0, vec4<f32>(0.0));{% if velocity %}
        // No surface: the resolve derives the sky's vector itself.
        textureStore(velocity_out, coords, vec4<f32>(0.0));
{% endif +%}
        return;
    }

    let mesh_meta = material_mesh_metas[material_meta_offset / META_SIZE_IN_BYTES];
    let stride = mesh_meta.vertex_attribute_stride / 4u;
    let idx_off = mesh_meta.vertex_attribute_indices_offset / 4u;
    let data_off = mesh_meta.vertex_attribute_data_offset / 4u;
    let uv_sets_index = mesh_meta.uv_sets_index;
    let color_sets_index = mesh_meta.color_sets_index;

    // Triangle vertex indices (bitcast f32 words → u32).
    let base_tri = idx_off + triangle_index * 3u;
    let ti = vec3<u32>(
        bitcast<u32>(visibility_data[base_tri]),
        bitcast<u32>(visibility_data[base_tri + 1u]),
        bitcast<u32>(visibility_data[base_tri + 2u]),
    );

    // Barycentric weights (same unpack as cs_opaque).
    let bary_raw = textureLoad(barycentric_tex, coords, 0);
    let bary_xy = vec2<f32>(f32(bary_raw.x), f32(bary_raw.y)) / 65535.0;
    let bary = vec3<f32>(bary_xy.x, bary_xy.y, 1.0 - bary_xy.x - bary_xy.y);

    // UV sets — materialize every present set into its own array layer (the
    // texture has one for each set any mesh has, up to `MAX_PREP_UV_SETS`; sets
    // beyond are never written and clamp to the last layer on read). `set * 2` floats per UV set within the packed
    // per-vertex block, starting at `uv_sets_index`.
    let uv_count = min(mesh_meta.uv_set_count, textureNumLayers(uv_out));
    for (var s: u32 = 0u; s < uv_count; s = s + 1u) {
        let off = uv_sets_index + s * 2u;
        let a = prep_uv_at(data_off, ti.x, stride, off);
        let b = prep_uv_at(data_off, ti.y, stride, off);
        let c = prep_uv_at(data_off, ti.z, stride, off);
        let uv = bary.x * a + bary.y * b + bary.z * c;
        textureStore(uv_out, coords, i32(s), vec4<f32>(uv, 0.0, 0.0));
    }

    // Vertex color sets — same per-layer materialization (`set * 4` floats per
    // color set, starting at `color_sets_index`).
    let color_count = min(mesh_meta.color_set_count, textureNumLayers(vcolor_out));
    for (var s: u32 = 0u; s < color_count; s = s + 1u) {
        let off = color_sets_index + s * 4u;
        let a = prep_vcolor_at(data_off, ti.x, stride, off);
        let b = prep_vcolor_at(data_off, ti.y, stride, off);
        let c = prep_vcolor_at(data_off, ti.z, stride, off);
        let vc = bary.x * a + bary.y * b + bary.z * c;
        textureStore(vcolor_out, coords, i32(s), vc);
    }

{% if shadows %}
    // ── Per-pixel shadow visibility (Plan B Stage 3b) ───────────────────────
    // Sample-0 world pos + normal; the SHARED helper does the froxel-walk +
    // sample_shadow + slot-pack. `receive_shadows` is NOT applied here (Stage 4
    // applies it at read time so the slot model stays material-independent).

    // World position reconstructed from depth (NOT materialized — decision #2).
    let cam = camera_from_raw(camera_raw);
    let depth = textureLoad(depth_tex, coords, 0);
    let pix_uv = (vec2<f32>(coords) + vec2<f32>(0.5, 0.5))
        / vec2<f32>(f32(dims.x), f32(dims.y));
    let ndc = vec3<f32>(pix_uv.x * 2.0 - 1.0, 1.0 - pix_uv.y * 2.0, depth);
    let view_h = cam.inv_proj * vec4<f32>(ndc, 1.0);
    let world_pos = (cam.inv_view * vec4<f32>(view_h.xyz / max(view_h.w, 1e-8), 1.0)).xyz;
    let view_z = -(cam.view * vec4<f32>(world_pos, 1.0)).z;

    let nt = unpack_normal_tangent(textureLoad(normal_tangent_tex, coords, 0));
    let normal = nt.N;
    let pixel_xy = vec2<f32>(f32(coords.x), f32(coords.y));

    {%+ if half_res_shadows +%}let packed = half_res_shadow_visibility(cam, coords, dims, world_pos, view_z, normal, half_surface_id(material_meta_offset, bary_raw));{%+ else +%}let packed = compute_shadow_visibility_packed(pixel_xy, world_pos, view_z, normal);{%+ endif +%}
    for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
        textureStore(shadow_visibility_out, coords, i32(l), packed[l]);
    }{% if velocity %}

    // ── TAA motion vector, reconstructed (prep-pass fallback, 03 §2.4) ──────
    // P = `world_pos` above: the depth unprojected with the JITTERED inverse,
    // i.e. the surface point this pixel sampled. P_prev = M_prev * inverse(M)
    // * P with M / M_prev = the mesh's node world matrix now / last frame:
    // exact for camera and rigid motion. Skinned, morphed, instanced and
    // vertex-hook meshes get their node's rigid motion only (the reactive
    // seed marks them). v = uv_now - uv_prev, both unjittered (G2): the
    // geometry path's convention, so the resolve does not know which path
    // filled the texture.
    // Must stay inside the shadow block: it reuses `cam` / `world_pos`, and
    // the prep variant always has shadows (the velocity tests pin that the
    // surface branch writes the vector).
    {
        let t = mesh_meta.transform_offset / 16u;
        let d = world_pos - prep_transforms[t + 3u].xyz;
        // inverse(M): the stored inverse-transpose normal matrix N gives
        // inverse(M3) = transpose(N) without a per-pixel inversion. (Measured
        // against a per-pixel cofactor inverse by repetition: no difference
        // within noise at 1920x1435, so the cheaper-in-ALU stored form.)
        let p_obj = vec3<f32>(
            dot(prep_transforms[t + 4u].xyz, d),
            dot(prep_transforms[t + 5u].xyz, d),
            dot(prep_transforms[t + 6u].xyz, d),
        );
        let m_prev = mat4x4<f32>(
            prep_prev_state[t],
            prep_prev_state[t + 1u],
            prep_prev_state[t + 2u],
            prep_prev_state[t + 3u],
        );
        // An opaque-path HUD pixel: the visibility is the HUD mesh's, but the
        // depth is the SCENE's (the HUD has its own depth), so P is the world
        // behind the HUD and the HUD's matrix does not move it: the static
        // world's vector. (The resolve passes HUD pixels through anyway and
        // keeps them out of its dilation.)
        var world_prev = (m_prev * vec4<f32>(p_obj, 1.0)).xyz;
        if (mesh_meta.is_hud == 1u) {
            world_prev = world_pos;
        }
        let clip_now = cam.view_proj_unjittered * vec4<f32>(world_pos, 1.0);
        let clip_prev = cam.prev_view_proj * vec4<f32>(world_prev, 1.0);
        let v = taa_motion_vector(clip_now, clip_prev);
        // A singular world matrix (a zero scale) makes the stored normal
        // matrix non-finite: no vector rather than NaN.
        let finite = all(v == v) && all(abs(v) < vec2<f32>(1.0e6));
        textureStore(
            velocity_out,
            coords,
            vec4<f32>(select(vec2<f32>(0.0), v, finite), 0.0, 0.0),
        );
    }
{% endif +%}
{% endif %}
}

{% if shadows && half_res_shadows %}
// ════════════════════════════════════════════════════════════════════════════
// cs_prep_shadow_half — shadow visibility at half resolution
// (ShadowMaskResolution::Half). Dispatched over the half-resolution targets
// BEFORE `cs_prep`, which reads them (`half_res_shadow_visibility`). One
// thread per 2x2 pixel quad: the quad's sample pixel gets exactly the
// visibility `cs_prep` computes for it at full resolution (same position,
// normal and froxel), plus the guide texel describing its surface. Under MSAA
// it reads sample 0, as `cs_prep` does; edge samples stay `cs_prep_edge`'s.
@compute @workgroup_size(8, 8)
fn cs_prep_shadow_half(@builtin(global_invocation_id) gid: vec3<u32>) {
    let half_dims = textureDimensions(half_guide_out);
    if (gid.x >= half_dims.x || gid.y >= half_dims.y) {
        return;
    }
    let h = vec2<i32>(i32(gid.x), i32(gid.y));
    let dims = textureDimensions(depth_tex);
    let coords = half_sample_pixel(h, half_res_offset(), vec2<i32>(dims));

    let vis = textureLoad(visibility_data_tex, coords, 0);
    if (join32(vis.x, vis.y) == U32_MAX) {
        // Sky: no surface takes this sample (and nothing reads its visibility).
        textureStore(half_guide_out, h, vec4<u32>(0u, 0u, U32_MAX, 0u));
        return;
    }
    let bary_raw = textureLoad(barycentric_tex, coords, 0);

    let cam = camera_from_raw(camera_raw);
    let depth = textureLoad(depth_tex, coords, 0);
    let world_pos = half_world_pos(cam, coords, depth, vec2<f32>(dims));
    let view_z = -(cam.view * vec4<f32>(world_pos, 1.0)).z;
    let packed_nt = textureLoad(normal_tangent_tex, coords, 0);
    let normal = unpack_normal_tangent(packed_nt).N;
    let pixel_xy = vec2<f32>(f32(coords.x), f32(coords.y));

    let packed = compute_shadow_visibility_packed(pixel_xy, world_pos, view_z, normal);
    for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
        textureStore(half_shadow_out, h, i32(l), packed[l]);
    }
    textureStore(
        half_guide_out,
        h,
        vec4<u32>(
            bitcast<u32>(depth),
            pack2x16float(packed_nt.xy),
            half_surface_id(join32(vis.z, vis.w), bary_raw),
            froxel_base_for_pixel(pixel_xy, view_z),
        ),
    );
}

{% endif %}{% if shadows && multisampled_geometry %}
// ════════════════════════════════════════════════════════════════════════════
// cs_prep_edge — per-edge-sample shadow visibility (Plan B Stage 5b-shadow).
//
// Indirect-dispatched over `edge_count` (reuses the final_blend_args
// DispatchIndirectArgs cell, already sized for all edges). One thread per edge
// pixel from `edge_to_xy`; loops the up-to-MSAA-count samples and, for each
// sample, computes shadow visibility with the PER-SAMPLE normal (shade_sample
// uses sample-0 world-pos but per-sample normal for the shadow bias — so the
// full-screen prep_shadow_visibility can't be reused; a per-edge-sample buffer
// is required for parity). Writes the compact edge-shadow texture, keyed by
// `idx = edge_pixel_id * MAX_EDGE_SHADOW_SAMPLES + sample`, mapped to 2D coords
// via the fixed `EDGE_SHADOW_TEX_WIDTH`; layer `s_group` = slot/4 within
// `shadow_visibility_layers`. cs_edge reads it (apply_lighting EDGE mode).
//
// This fills ONLY shadow visibility — NOT UV/vertex-color. That's deliberate: the
// edge shading arm recomputes UV/vcolor in-register (it already has the per-sample
// triangle + barycentric), which is cheaper than writing them here + reading them
// back + the VRAM, and there's no bulky code to evict the way shadows have. See the
// PREP-VS-RECOMPUTE RULE in buffers.rs.
//
// Edge-data / edge-layout bindings (group 3) + the compact output (group 3) are
// declared in bind_groups.wgsl gated on `multisampled_geometry`.
const MAX_EDGE_SHADOW_SAMPLES: u32 = 4u;
const EDGE_SHADOW_TEX_WIDTH: u32 = {{ edge_shadow_tex_width }}u;

// Maps a flat edge-sample index to the compact texture's (x, y) coords.
fn edge_shadow_coords(idx: u32) -> vec2<i32> {
    return vec2<i32>(i32(idx % EDGE_SHADOW_TEX_WIDTH), i32(idx / EDGE_SHADOW_TEX_WIDTH));
}

@compute @workgroup_size(64)
fn cs_prep_edge(@builtin(global_invocation_id) gid: vec3<u32>) {
    let edge_pixel_id = gid.x;
    // `edge_count_index` mirror lives in the edge_data header (classify writes it).
    let edge_count = edge_data[edge_layout.edge_count_index];
    if (edge_pixel_id >= edge_count) {
        return;
    }
    if (edge_pixel_id >= edge_layout.max_edge_budget) {
        return;
    }

    let packed_xy = edge_data[edge_layout.edge_to_xy_base + edge_pixel_id];
    let coords = vec2<i32>(
        i32(packed_xy & 0xFFFFu),
        i32((packed_xy >> 16u) & 0xFFFFu),
    );
    let pixel_xy = vec2<f32>(f32(coords.x), f32(coords.y));

    let cam = camera_from_raw(camera_raw);
    let dims = textureDimensions(normal_tangent_tex);

    let pix_uv = (vec2<f32>(coords) + vec2<f32>(0.5, 0.5))
        / vec2<f32>(f32(dims.x), f32(dims.y));

    // Only texels cs_shade reads are computed. It shades a sample only when no
    // earlier sample of the pixel has equal visibility, barycentric and normal
    // texels (a match reuses that shade, and with it that sample's shadow), and
    // never shades a sky sample. So neither needs the froxel walk, the shadow
    // filter or the SSCS march. Most edge pixels (next to a silhouette, on a
    // crease) are one surface at all four samples: one walk instead of four.
    // The match must stay the same test as cs_shade's `uniq_*` one. A repeat
    // still gets the matched sample's value, so no covered texel is ever stale.
    var seen_packed: array<array<vec4<f32>, MAX_PREP_SHADOW_LAYERS>, 4>;
    var seen_vis: array<vec4<u32>, 4>;
    var seen_bary: array<vec4<u32>, 4>;
    var seen_nt: array<vec4<f32>, 4>;
    var seen_count: u32 = 0u;

    for (var s: u32 = 0u; s < {{ msaa_sample_count }}u; s = s + 1u) {
        // Per-sample normal AND per-sample depth. Multisampled textureLoad needs a
        // CONSTANT sample index, so all come from constant-index switches.
        var vis_s: vec4<u32>;
        var bary_s: vec4<u32>;
        var packed_nt: vec4<f32>;
        switch (s) {
            case 0u: { vis_s = textureLoad(visibility_data_tex, coords, 0); bary_s = textureLoad(barycentric_tex, coords, 0); packed_nt = textureLoad(normal_tangent_tex, coords, 0); }
            case 1u: { vis_s = textureLoad(visibility_data_tex, coords, 1); bary_s = textureLoad(barycentric_tex, coords, 1); packed_nt = textureLoad(normal_tangent_tex, coords, 1); }
            case 2u: { vis_s = textureLoad(visibility_data_tex, coords, 2); bary_s = textureLoad(barycentric_tex, coords, 2); packed_nt = textureLoad(normal_tangent_tex, coords, 2); }
            case 3u, default: { vis_s = textureLoad(visibility_data_tex, coords, 3); bary_s = textureLoad(barycentric_tex, coords, 3); packed_nt = textureLoad(normal_tangent_tex, coords, 3); }
        }
        if (join32(vis_s.x, vis_s.y) == U32_MAX) {
            continue;
        }
        let out_coords = edge_shadow_coords(edge_pixel_id * MAX_EDGE_SHADOW_SAMPLES + s);
        var repeated = false;
        for (var u = 0u; u < seen_count; u = u + 1u) {
            if (all(seen_vis[u] == vis_s) && all(seen_bary[u] == bary_s) && all(seen_nt[u] == packed_nt)) {
                for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
                    textureStore(edge_shadow_out, out_coords, i32(l), seen_packed[u][l]);
                }
                repeated = true;
                break;
            }
        }
        if (repeated) {
            continue;
        }
        seen_vis[seen_count] = vis_s;
        seen_bary[seen_count] = bary_s;
        seen_nt[seen_count] = packed_nt;

        var depth_s: f32;
        switch (s) {
            case 0u: { depth_s = textureLoad(depth_tex, coords, 0); }
            case 1u: { depth_s = textureLoad(depth_tex, coords, 1); }
            case 2u: { depth_s = textureLoad(depth_tex, coords, 2); }
            case 3u, default: { depth_s = textureLoad(depth_tex, coords, 3); }
        }
        let normal = unpack_normal_tangent(packed_nt).N;

        // Per-sample world position — reconstruct from THIS sample's depth so the
        // receiver bias matches the surface the sample actually lies on. Reusing
        // sample-0's world_pos for every sample (the old behaviour) mismatches
        // position vs normal at a silhouette straddling a depth discontinuity (a
        // ball resting on the floor): a floor sub-sample gets the BALL's position
        // with the FLOOR's normal, so the normal-offset + `inc_tan` bias are sized
        // for a surface that doesn't exist and the contact shadow flips lit/
        // shadowed along the edge — the crawling "green fringe" at resting contacts.
        let ndc = vec3<f32>(pix_uv.x * 2.0 - 1.0, 1.0 - pix_uv.y * 2.0, depth_s);
        let view_h = cam.inv_proj * vec4<f32>(ndc, 1.0);
        let world_pos = (cam.inv_view * vec4<f32>(view_h.xyz / max(view_h.w, 1e-8), 1.0)).xyz;
        let view_z = -(cam.view * vec4<f32>(world_pos, 1.0)).z;

        let packed = compute_shadow_visibility_packed(pixel_xy, world_pos, view_z, normal);
        seen_packed[seen_count] = packed;
        seen_count = seen_count + 1u;

        for (var l: u32 = 0u; l < MAX_PREP_SHADOW_LAYERS; l = l + 1u) {
            textureStore(edge_shadow_out, out_coords, i32(l), packed[l]);
        }
    }
}
{% endif %}
