// Fragment input from vertex shader
struct FragmentInput {
    @builtin(position) frag_pos: vec4<f32>,
    @builtin(front_facing) front_facing: bool,
    @location(0) world_position: vec3<f32>,     // World position
    @location(1) world_normal: vec3<f32>,     // Transformed world-space normal
    {% if tangents %}
    @location(2) world_tangent: vec4<f32>,    // Transformed world-space tangent (w = handedness)
    {% endif %}
    @location(3) @interpolate(flat) instance_id: u32,
    {% for i in 0..color_sets %}
        @location({{ in_color_set_start + i }}) color_{{ i }}: vec4<f32>,
    {% endfor %}

    {% for i in 0..uv_sets %}
        @location({{ in_uv_set_start + i }}) uv_{{ i }}: vec2<f32>,
    {% endfor %}
}

{% if depth_only %}
// The depth prepass: no output (the pipeline masks the colour).
@fragment
fn fs_main() {}
{% else %}
{% if reactive %}
// TAA's reactive value for a transparent fragment of coverage `alpha`:
// `alpha * k_transparent` (camera `dof_params.z`) for glass, water, lines and
// the like; for a particle mesh (`Mesh::taa_particles`, bit 1 of mesh-meta
// word 22) `k_particles` (camera `position.w`) on every covered pixel, since
// nothing reprojects a particle and a soft sprite's low-alpha skirt would
// otherwise keep a stale colour (a negative `position.w` is the harness's
// alpha-scaled comparison). Below 1.0 always.
fn taa_reactive(alpha: f32) -> f32 {
    if ((material_mesh_meta._reserved2 & 2u) != 0u) {
        let k = camera_raw.position.w;
        let covered = select(0.0, 1.0, alpha > 1.0 / 255.0);
        return min(select(abs(k) * alpha, k * covered, k >= 0.0), 0.99);
    }
    return min(alpha * camera_raw.dof_params.z, 0.99);
}
{% endif %}

struct FragmentOutput {
    // Rgba16float
    @location(0) color: vec4<f32>,{% if weighted %}
    // Weighted blended transparency: added light and weight (Rgba16float, summed).
    @location(1) light: vec4<f32>,{% if reactive %}
    // TAA reactive mask, as below.
    @location(2) reactive: f32,
{% endif %}{% else if reactive %}
    // TAA reactive mask (R8unorm, MAX blended): how much to distrust the
    // history here (03 §5.1).
    @location(1) reactive: f32,
{% endif +%}
}
{% if weighted %}
// What one layer counts for in the average colour of its pixel: less with the
// distance, by a power of the depth. So only the ratio of two depths matters, not
// the scale of the scene, and `weighted_blend_near` (about the nearest blended
// surface) cancels out: it only puts the weights in the range of the half floats
// they are added up in, 18 powers of two of it. The exponent 1.5 comes closest
// to sorted layers over all kinds of stacks; a steeper one hides far layers
// behind thin near ones.
fn blend_weight(world_position: vec3<f32>, brightest: f32) -> f32 {
    let depth = -(camera_raw.view * vec4<f32>(world_position, 1.0)).z;
    let near = cull_params.weighted_blend_near;
    let nearness = clamp(near / max(depth, near), 1.0 / 4096.0, 1.0);
    let weight = 64.0 * nearness * sqrt(nearness);
    // Many very bright layers must not run over.
    return min(weight, 2048.0 / max(brightest, 1.0));
}

// The sums for a surface with this premultiplied colour. What it has more than a
// white surface of its coverage would have is light that it adds, such as a glow or
// a flame. An average by coverage makes that many times brighter as soon as
// something else covers the pixel, so the less the surface covers, the more of it
// goes into a sum of its own.
fn weighted_output(color: vec4<f32>, world_position: vec3<f32>) -> FragmentOutput {
    var out: FragmentOutput;
    let coverage = clamp(color.a, 0.0, 1.0);
    let light = max(color.rgb - coverage, vec3<f32>(0.0));
    let surface = color.rgb - light * (1.0 - coverage);
    let weight = blend_weight(world_position, max(surface.r, max(surface.g, surface.b)));
    out.color = vec4<f32>(surface * weight, coverage);
    // The composite dims it by the root of what all layers let through. This one
    // must not dim its own: (1 - coverage) / sqrt(1 - coverage).
    out.light = vec4<f32>(
        min(light * sqrt(1.0 - coverage), vec3<f32>(2048.0)),
        coverage * weight,
    );
    return out;
}
{% endif %}

// Sample transmission background from the opaque render with screen-space refraction
// Falls back to IBL environment when refracted ray goes outside screen bounds
// Uses the physically-based approach from glTF sample renderer:
// 1. Compute refracted ray exit point in world space
// 2. Project to screen space using view/projection matrices
fn sample_transmission_background(
    frag_pos: vec4<f32>,
    world_position: vec3<f32>,
    normal: vec3<f32>,
    view_dir: vec3<f32>,
    ior: f32,
    roughness: f32,
    thickness: f32,
    dispersion: f32,
    camera: Camera,
) -> vec3<f32> {
    if (dispersion > 0.0 && thickness > 0.0) {
        // KHR_materials_dispersion: refract per RGB channel against three
        // slightly-shifted IORs and recombine. The helper handles the
        // shared ray/projection/blur work, so this stays a thin wrapper.
        // Half-spread matches the glTF Sample Renderer formula.
        let dstrength = (ior - 1.0) * 0.025 * dispersion;
        let ior_r = max(ior - dstrength, 1.0001);
        let ior_b = ior + dstrength;
        let bg_r = sample_transmission_background_for_ior(
            frag_pos, world_position, normal, view_dir, ior_r, roughness, thickness, camera,
        );
        let bg_g = sample_transmission_background_for_ior(
            frag_pos, world_position, normal, view_dir, ior, roughness, thickness, camera,
        );
        let bg_b = sample_transmission_background_for_ior(
            frag_pos, world_position, normal, view_dir, ior_b, roughness, thickness, camera,
        );
        return vec3<f32>(bg_r.r, bg_g.g, bg_b.b);
    }
    return sample_transmission_background_for_ior(
        frag_pos, world_position, normal, view_dir, ior, roughness, thickness, camera,
    );
}

fn sample_transmission_background_for_ior(
    frag_pos: vec4<f32>,
    world_position: vec3<f32>,
    normal: vec3<f32>,
    view_dir: vec3<f32>,
    ior: f32,
    roughness: f32,
    thickness: f32,
    camera: Camera,
) -> vec3<f32> {
    let screen_dims = vec2<f32>(textureDimensions(opaque_tex));
    var screen_uv = frag_pos.xy / screen_dims;
    var sample_dir = view_dir;  // Direction for IBL fallback

    // Calculate refraction for volumetric materials (KHR_materials_volume)
    let ior_val = effective_ior(ior);
    if (thickness > 0.0 && ior_val != 1.0) {
        // Snell's law: eta = n_outside / n_inside (air=1.0 -> material)
        let eta = 1.0 / ior_val;
        let refracted = refract_direction(view_dir, normal, eta);

        // Use dot product instead of length to avoid sqrt (checking for non-zero)
        if (dot(refracted, refracted) > 1e-6) {
            sample_dir = refracted;  // Use refracted direction for IBL fallback

            // Compute world-space exit point of refracted ray
            // The ray travels through the material for 'thickness' distance
            let transmission_ray = normalize(refracted) * thickness;
            let refracted_exit = world_position + transmission_ray;

            // Project exit point to clip space
            let clip_pos = camera.view_proj * vec4<f32>(refracted_exit, 1.0);

            // Perspective divide to get NDC [-1, 1]
            let ndc = clip_pos.xy / clip_pos.w;

            // Convert NDC to UV [0, 1], flip Y for texture coordinates
            screen_uv = vec2<f32>(ndc.x + 1.0, 1.0 - ndc.y) * 0.5;
        }
    }

    // The forward path has no opaque image to refract (the binding is a 1x1
    // placeholder): always the environment.
    if (screen_dims.x <= 1.0) {
        screen_uv = vec2<f32>(-1.0);
    }

    // Check if UV is outside screen bounds
    // If so, fall back to IBL environment sampling instead of clamping
    if (screen_uv.x < 0.0 || screen_uv.x > 1.0 || screen_uv.y < 0.0 || screen_uv.y > 1.0) {
        // Sample environment in the refracted direction with roughness-based blur
        {% if has_lighting_ibl() %}
            let ibl_info = get_lights_info().ibl;
            let max_mip = f32(ibl_info.prefiltered_env_mip_count - 1u);
            let mip_level = roughness * max_mip;
            return textureSampleLevel(ibl_filtered_env_tex, ibl_filtered_env_sampler, ibl_info.spec_rot * sample_dir, mip_level).rgb;
        {% else %}
            // No IBL available, return black
            return vec3<f32>(0.0);
        {% endif %}
    }

    // Pick a mip level from the IOR-adjusted roughness. This matches the
    // glTF Sample Renderer formula: `mip = log2(width) * roughness * clamp(ior*2 - 2, 0, 1)`.
    // The opaque RT now carries a real mip chain (built by `OpaqueMipgen`
    // after the opaque pass), so we get a properly pre-filtered fetch in
    // one hardware sample instead of the multi-tap Gaussian we used to
    // approximate it.
    let ior_roughness_factor = clamp(ior * 2.0 - 2.0, 0.0, 1.0);
    let blur_roughness = roughness * ior_roughness_factor;
    let max_mip = f32(textureNumLevels(opaque_tex) - 1u);
    let mip_level = clamp(log2(screen_dims.x) * blur_roughness, 0.0, max_mip);
    let mip_i = i32(mip_level + 0.5);
    let mip_size = vec2<f32>(textureDimensions(opaque_tex, u32(mip_i)));
    let mip_max = vec2<i32>(mip_size) - vec2<i32>(1);
    let mip_coord = clamp(vec2<i32>(screen_uv * mip_size), vec2<i32>(0), mip_max);
    return textureLoad(opaque_tex, mip_coord, mip_i).rgb;
}

{% if base == ShadingBase::Custom && forward_opaque %}
{% include "material_transparent_wgsl/forward_opaque_custom.wgsl" %}
{% else if base == ShadingBase::Custom %}
/*************** START dynamic-material wrapper ******************/
// Auto-generated per the registered transparent material's layout,
// implementing the
// TransparentShadingInput / TransparentShadingOutput / MaterialData
// contract.

// MaterialData struct — auto-generated from the registered layout.
{{ dynamic_struct_decl|safe }}

// MaterialData accessor — auto-generated to walk the layout's byte
// offsets. The wrapper calls this once per pixel using
// `input.material_offset` and populates `input.material`.
{{ dynamic_loader_decl|safe }}

struct TransparentShadingInput {
    world_position: vec3<f32>,
    world_normal: vec3<f32>,
    world_tangent: vec4<f32>,
    surface_to_camera: vec3<f32>,
    front_facing: bool,
    material_offset: u32,
    // Per-vertex attribute sets, forwarded from the interpolated FragmentInput so
    // a custom material can read any COLOR_n / TEXCOORD_n via the accessors below
    // (the transparent forward path interpolates these as varyings — there is no
    // visibility-buffer fetch here, unlike the opaque kernels).
    {% for i in 0..color_sets %}
    color_{{ i }}: vec4<f32>,
    {% endfor %}
    {% for i in 0..uv_sets %}
    uv_{{ i }}: vec2<f32>,
    {% endfor %}
    material: MaterialData,
    // The pixel, and whether the mesh receives shadows (0 or 1).
    frag_coord: vec2<f32>,
    receive_shadows: u32,
};
struct TransparentShadingOutput {
    color: vec4<f32>,
};

// Author accessors — the transparent-path counterparts of the opaque kernels'
// material_uv / material_vertex_color, so the SAME custom fragment compiles
// whether the material is opaque or transparent. A templated switch selects the
// requested interpolated set (mirrors `texture_uv` / `vertex_color`). An absent
// set returns a benign default (no presence guard on the custom path).
fn material_vertex_color(input: TransparentShadingInput, set_index: u32) -> vec4<f32> {
    {% for i in 0..color_sets %}
    if (set_index == {{ i }}u) { return input.color_{{ i }}; }
    {% endfor %}
    return vec4<f32>(1.0);
}
fn material_uv(input: TransparentShadingInput, set_index: u32) -> vec2<f32> {
    {% for i in 0..uv_sets %}
    if (set_index == {{ i }}u) { return input.uv_{{ i }}; }
    {% endfor %}
    return vec2<f32>(0.0);
}

// The opaque kernel's `material_uv_derivs` (UV set 0's screen-space
// derivatives, for filtering procedural detail), so one material compiles in
// both passes. Zero here: derivatives in the fragment stage need uniform
// control flow, which a material's own code cannot promise.
fn material_uv_derivs(input: TransparentShadingInput) -> vec4<f32> {
    return vec4<f32>(0.0);
}
{% if inc.light_access %}
// The lights that reach this pixel, with their shadows: the same helpers an
// opaque custom material has.
fn _material_froxel_base(input: TransparentShadingInput) -> u32 {
    let view_z = -(camera_raw.view * vec4<f32>(input.world_position, 1.0)).z;
    return froxel_base_for_pixel(input.frag_coord, view_z);
}
fn material_pixel_light_count(input: TransparentShadingInput) -> u32 {
    return get_n_directional() + froxel_light_count(_material_froxel_base(input));
}
fn material_pixel_light(input: TransparentShadingInput, i: u32) -> Light {
    let n_dir = get_n_directional();
    if (i < n_dir) {
        return get_light(get_directional_light_index(i));
    }
    let base = _material_froxel_base(input);
    return get_light(lights_storage[base + 1u + (i - n_dir)]);
}
fn material_pixel_light_shadow(input: TransparentShadingInput, i: u32) -> f32 {
    if (input.receive_shadows == 0u) {
        return 1.0;
    }
    let light = material_pixel_light(input, i);
    if (light.shadow_index == SHADOW_INDEX_NONE) {
        return 1.0;
    }
    let s = light_sample(light, input.world_normal, input.world_position);
    return sample_shadow_directional(
        light.shadow_index,
        input.world_position,
        shadow_normal_toward_light(input.world_normal, s.light_dir),
        -(camera_raw.view * vec4<f32>(input.world_position, 1.0)).z,
    );
}
{% endif %}

// A blended surface has no screen-space reflections: it keeps all of its own
// environment reflection.
fn material_reflect(reflectivity: vec3<f32>, spread: f32) -> f32 {
    return 1.0;
}

fn custom_shade_transparent_dynamic(input: TransparentShadingInput) -> TransparentShadingOutput {
{{ dynamic_wgsl_fragment|safe }}
}
/*************** END dynamic-material wrapper ******************/
{% endif %}

@fragment
fn fs_main(input: FragmentInput) -> FragmentOutput {
    var out: FragmentOutput;

    // Convert raw camera uniform to friendly structure
    let camera = camera_from_raw(camera_raw);{% if hud_post %}
    // TAA HUD after the resolve: drawn at OUTPUT size, so `frag_pos` is in
    // output pixels, while the opaque image (transmission) and the light-cull
    // tiles are render size. Re-derive the render-pixel position from the
    // world position through the same unjittered projection the vertex used.
    let hud_clip = camera.view_proj_unjittered * vec4<f32>(input.world_position, 1.0);
    let hud_ndc = hud_clip.xy / hud_clip.w;
    let hud_frag_pos = vec4<f32>(
        vec2<f32>(hud_ndc.x * 0.5 + 0.5, 0.5 - hud_ndc.y * 0.5) * camera.viewport_size,
        input.frag_pos.z,
        input.frag_pos.w,
    );{% endif +%}
    let frame_globals = frame_globals_from_raw(frame_globals_raw);

    // Handle double-sided materials: flip normal and tangent handedness for back faces
    // This must be done BEFORE material color computation so normal mapping uses the correct orientation
    var world_normal = input.world_normal;
    var world_tangent = {% if tangents %}input.world_tangent{% else %}vec4<f32>(1.0, 0.0, 0.0, 1.0){% endif %};
    if (!input.front_facing) {
        world_normal = -world_normal;
        // Flip tangent handedness to maintain correct TBN orientation
        world_tangent.w = -world_tangent.w;
    }

    // Calculate surface to camera vector for lighting
    // For orthographic cameras, use camera forward direction (parallel rays)
    // For perspective cameras, compute per-fragment from camera position
    // Detect orthographic: proj[3][3] == 1.0 for orthographic, 0.0 for perspective
    let is_orthographic = abs(camera.proj[3][3] - 1.0) < 0.001;
    let camera_forward = normalize(camera.inv_view[2].xyz);
    let surface_to_camera = select(
        normalize(camera.position - input.world_position),  // perspective
        camera_forward,                                      // orthographic
        is_orthographic
    );

    let material_offset = material_mesh_meta.material_offset;

    var color: vec3<f32>;
    var base_alpha: f32;

    // Specialize-only: the transparent body is selected at COMPILE time on
    // `base` (each transparent material gets its own pipeline — transparent
    // is drawn per-mesh, one material per draw), NOT a runtime `shader_id ==`
    // uber branch. The shared brdf / material_color_calc includes are gated
    // to exactly this material's `pbr_features`.
    {% if base == ShadingBase::Unlit %}
        // Unlit material path
        let unlit_material = unlit_get_material(material_offset);
        let unlit_color = unlit_get_material_color(unlit_material, input);
        color = compute_unlit_output(unlit_color);
        base_alpha = unlit_color.base.a;
    {% else if base == ShadingBase::Flipbook %}
        // FlipBook (sprite-sheet) material — samples a single cell from
        // a grid-uniform atlas based on `frame_globals.time + time_offset`.
        let fb = flipbook_get_material(material_offset);
        var fb_sampled: vec4<f32> = vec4<f32>(1.0);
        if fb.atlas_tex_info.exists {
            let fb_uv = texture_uv(fb.atlas_tex_info, input);
            let fb_cell_uv = flipbook_compute_cell_uv(fb, fb_uv, frame_globals.time);
            fb_sampled = texture_pool_sample(fb.atlas_tex_info, fb_cell_uv);
        }
        // Alpha-mask handling: transparent path uses `discard`. The
        // shared `flipbook_finalize_color` zeros the alpha on cutoff —
        // we discard explicitly here first so we don't shade past the
        // cutoff threshold.
        if (fb.alpha_mode == ALPHA_MODE_MASK) {
            let cutoff_alpha = fb_sampled.a * fb.tint.a;
            if (cutoff_alpha < fb.alpha_cutoff) {
                discard;
            }
        }
        let fb_result = flipbook_finalize_color(fb, fb_sampled, frame_globals.time);
        {% if forward_opaque %}
        // A sprite that has played to its end.
        if (fb.alpha_mode == ALPHA_MODE_MASK && fb_result.a <= 0.0) {
            discard;
        }
        {% endif %}
        color = fb_result.rgb;
        // For mask materials past the cutoff, force alpha = 1 (we
        // already passed the discard above).
        base_alpha = select(fb_result.a, 1.0, fb.alpha_mode == ALPHA_MODE_MASK);
    {% else if base == ShadingBase::Toon %}
        // Toon material path
        let toon_material = toon_get_material(material_offset);
        {% if forward_opaque %}
        // Cut out like the masked raster of the visibility path does.
        if (toon_material.alpha_mode == ALPHA_MODE_MASK) {
            var toon_alpha = toon_material.base_color_factor.a;
            if (toon_material.base_color_tex_info.exists) {
                toon_alpha *= texture_pool_sample(
                    toon_material.base_color_tex_info,
                    texture_uv(toon_material.base_color_tex_info, input),
                ).a;
            }
            if (toon_alpha < toon_material.alpha_cutoff) {
                discard;
            }
        }
        {% endif %}
        let lights_info = get_lights_info();
        color = compute_toon_lit_color(
            toon_material,
            world_normal,
            surface_to_camera,
            input.world_position,
            lights_info,
        );
        base_alpha = toon_material.base_color_factor.a;
    {% else if base == ShadingBase::Custom && forward_opaque %}
        // Opaque custom material on the forward path: the author's OPAQUE
        // fragment, fed from the varyings (forward_opaque_custom.wgsl).
        let dyn_out = shade_forward_opaque_custom(input, world_normal, world_tangent, surface_to_camera);
        color = dyn_out.color;
        base_alpha = 1.0;
    {% else if base == ShadingBase::Custom %}
        // Dynamic custom transparent material — wrapped fragment lives above.
        let dyn_material = material_data_load(material_offset);
        // Interpolation shortens a normal; an opaque custom material gets a unit
        // one too.
        let dyn_input = TransparentShadingInput(
            input.world_position,
            normalize(world_normal),
            world_tangent,
            surface_to_camera,
            input.front_facing,
            material_offset,
            {% for i in 0..color_sets %}
            input.color_{{ i }},
            {% endfor %}
            {% for i in 0..uv_sets %}
            input.uv_{{ i }},
            {% endfor %}
            dyn_material,
            {%+ if hud_post %}hud_frag_pos{% else %}input.frag_pos{% endif %}.xy,
            (material_mesh_meta.receive_shadows & material_mesh_meta.shadow_receiver_gate),
        );
        let dyn_out = custom_shade_transparent_dynamic(dyn_input);
{% if weighted %}
        out = weighted_output(dyn_out.color, input.world_position);{% else %}
        out.color = dyn_out.color;{% endif %}{% if reactive %}
        // TAA: see `taa_reactive` (below 1.0: exactly 1.0 means "HUD
        // pixel, pass through" to the resolve).
        out.reactive = taa_reactive(dyn_out.color.a);
{% endif +%}
        return out;
    {% else %}
        // PBR material path (default)
        let material = pbr_get_material(material_offset);

        // Sample all PBR material textures and compute material properties
        let material_color = pbr_get_material_color(
            material,
            world_normal,
            world_tangent,
            input
        );

        // Get lighting info
        let lights_info = get_lights_info();

        // Check if we need screen-space transmission
        let metallic = clamp(material_color.metallic_roughness.x, 0.0, 1.0);
        let effective_transmission = material_color.transmission * (1.0 - metallic);

        if(material.debug_bitmask != 0u) {
            color = pbr_debug_material_color(material, material_color);
        } else  if (effective_transmission > 0.0) {
            // Sample transmission background from opaque render
            let roughness = max(clamp(material_color.metallic_roughness.y, 0.0, 1.0), 0.04);
            let transmission_background = sample_transmission_background(
                {%+ if hud_post %}hud_frag_pos{% else %}input.frag_pos{% endif %},
                input.world_position,
                material_color.normal,
                -surface_to_camera,  // view direction (towards surface)
                material_color.ior,
                roughness,
                material_color.volume_thickness,
                material_color.dispersion,
                camera,
            );

            // Apply lighting with screen-space transmission.
            // Transparent always takes the per-froxel punctual walk —
            // the cull pass populated the per-froxel tail of
            // `lights_storage`; directional lights still walk the small
            // global prefix inside the function.
            color = apply_lighting_per_froxel_with_transmission(
                material_color,
                surface_to_camera,
                input.world_position,
                lights_info,
                transmission_background,
                (material_mesh_meta.receive_shadows & material_mesh_meta.shadow_receiver_gate),
                {%+ if hud_post %}hud_frag_pos{% else %}input.frag_pos{% endif %}.xy,
            );
        } else {
            // Standard lighting without transmission.
            color = apply_lighting_per_froxel(
                material_color,
                surface_to_camera,
                input.world_position,
                lights_info,
                (material_mesh_meta.receive_shadows & material_mesh_meta.shadow_receiver_gate),
                {%+ if hud_post %}hud_frag_pos{% else %}input.frag_pos{% endif %}.xy,
            );
        }

        base_alpha = material_color.base.a;
    {% endif %}

    // Apply per-instance tint (mirrors the opaque non-MSAA path).
    if (input.instance_id != INSTANCE_ATTR_NONE) {
        let attr = instance_attrs[input.instance_id];
        let tint = unpack4x8unorm(attr.color_packed);
        color = color * tint.rgb;
        base_alpha = base_alpha * tint.a * attr.alpha;
    }

    // Output final color with alpha
    {% if forward_opaque %}
    // An opaque surface: its alpha is not coverage (glTF says to ignore it).
    base_alpha = 1.0;
    {% endif %}
    let premult_rgb = color * base_alpha;
{% if weighted %}
    out = weighted_output(vec4<f32>(premult_rgb, base_alpha), input.world_position);{% else %}
    out.color = vec4<f32>(premult_rgb, base_alpha);{% endif %}{% if reactive %}
    // TAA: see `taa_reactive` (below 1.0: exactly 1.0 means "HUD pixel,
    // pass through" to the resolve).
    out.reactive = taa_reactive(base_alpha);
{% endif +%}

    return out;
}
{% endif %}
