# Opaque dynamic-material WGSL contract

This is the load-bearing surface for authoring a runtime-registered **opaque**
custom material (`alpha_mode = Opaque` or `alpha_mode = Mask { cutoff }`).
For transparent materials (`alpha_mode = Blend`) see
[contract-transparent.md](contract-transparent.md).

> Single source of truth. This document — together with
> [contract-transparent.md](contract-transparent.md) — is the published
> author contract. The renderer's template substitution emits exactly the
> shape described here; the `material-editor` "Contract" pane renders this
> file inline. If the contract changes, this file changes first and the
> renderer follows.

---

## Specialization & the bucket cap

The renderer is **specialize-only**: every shader is gated at compile time
to the features it needs (there is no shared "uber" shader). Each
registered custom material compiles into its **own pipeline** — a "bucket",
keyed by its registry-assigned `shader_id`. (First-party PBR materials
instead share a bucket per *feature-set*; custom materials are never
deduped — one registration is always one bucket.)

A PBR "feature-set" here is the set the KERNEL is compiled for. By default
(`PbrSpecialization::ExpensiveFeatures`) vertex colour, emissive strength and
IOR — the features that cost nothing to carry unused — are in every opaque PBR
kernel and do not split buckets; the other ten features do. A scene's PBR
materials occupy one bucket per combination of those ten they use.
`AwsmRendererBuilder::with_pbr_specialization` takes `LobesOnly` (specular,
transmission, volume and dispersion share too: fewer buckets, slower frames)
or `EveryFeature` (one bucket per exact feature set, as up to 0.40; uses up
the cap faster).

The total number of buckets across the whole renderer (first-party PBR
feature-sets + every custom registration) is capped at
`MAX_BUCKET_ENTRIES` = `MAX_BUCKET_WORDS × 32` (default **32** — the
classify pass packs one bucket bit per `u32` of its tile mask). Registering
a material that would push past the cap is a **hard error**
(`AwsmDynamicMaterialError::BucketCapExceeded`) — there is no silent
fallback. To allow more, raise `MAX_BUCKET_WORDS` in
`packages/crates/renderer/src/dynamic_materials/mod.rs` and rebuild.

Registration is **transactional**: you submit a batch, and if any entry is
invalid (duplicate name, reserved field name, WGSL compile failure, or cap
overflow) the whole batch is rejected and nothing is registered.

---

## How your fragment is injected

Your `shader.wgsl` is wrapped at template-emission time into:

```wgsl
fn custom_shade_dynamic(input: OpaqueShadingInput) -> OpaqueShadingOutput {
    // <your shader.wgsl body, verbatim>
}
```

The wrapper is named `custom_shade_dynamic` literally — not parameterized
by the registry-assigned shader id. Each dynamic material's WGSL is
template-instantiated as its own pipeline (the `shader_id` lives in the
`ComputePipelineCacheKey`), so collisions on the function name aren't a
concern: every pipeline has its own copy of the wrapper. The opaque
compute kernel dispatches one workgroup per tile containing your
material's `shader_id` (driven by the classify pass) and, per pixel,
calls `custom_shade_dynamic(input)` then writes its output to
`opaque_tex`.

Your fragment **must end with `return OpaqueShadingOutput(...)`**. It is a
function body, so it cannot declare functions, structs or module-scope
constants: WGSL has no nested functions.

The same fragment also runs on the [forward path](../FORWARD.md), minus the
inputs that name a triangle of the visibility buffer (listed there).

### Helper functions — `wgsl_helpers`

Put those in `MaterialRegistration::wgsl_helpers`. It is module-scope WGSL,
shared by all of the material's windows (fragment, alpha, vertex):

```wgsl
const RIPPLE_SCALE: f32 = 4.0;
fn ripple(m: MaterialData, uv: vec2<f32>) -> f32 {
    return material_sample_height(m, uv).r * sin(uv.x * RIPPLE_SCALE);
}
```

- **It is compiled into every module the material has** (opaque kernels, or
  the transparent shader; plus geometry and shadow for a vertex hook or a
  cutout). So name only what all of those have: `MaterialData`,
  `material_sample_<name>`, and WGSL's own functions. Pass the rest in as
  arguments: a helper that names `OpaqueShadingInput` or `apply_lighting`
  works only while the material has no vertex or alpha window.
- **Names** are private to the material. A name the renderer already declares
  in one of the modules is a compile error, so prefix generic ones.
- Fold the text into `wgsl_hash`, as for the other windows.
- The editor and the scene format do not carry this window yet: it is for
  materials registered from code.

### Dual-context invariant — primary opaque AND edge_resolve

Your fragment is wrapped into **two** compute kernels per `shader_id`,
not one: the **primary opaque** kernel (full-pixel shading across the
tile) and the per-shader-id **edge_resolve** kernel (single-sample
shading at MSAA boundary pixels — see
`packages/crates/renderer/src/render_passes/material_opaque/edge_pipeline.rs`
and `…/shader/edge_template.rs`). The same `custom_shade_dynamic` body is
emitted into both; the wrapper supplies the right `OpaqueShadingInput`
in each context (full pixel vs. masked sub-sample). There is no PBR
`msaa_resolve_samples` fallback — cross-material MSAA edges render with
your exact shading code, not a generic substitute. Write one fragment;
keep it free of state that assumes a particular call-site, and both
contexts work without any extra opt-in.

---

## Input — `OpaqueShadingInput`

```wgsl
struct OpaqueShadingInput {
    // Per-pixel data ----------------------------------------------------
    coords: vec2<i32>,              // pixel coordinate (output texture space)
    screen_dims: vec2<u32>,         // output texture dimensions
    triangle_index: u32,            // visibility buffer triangle index
    barycentric: vec3<f32>,         // interpolated barycentric (sums to 1)
    main_instance_id: u32,          // INSTANCE_ATTR_NONE if no per-instance tint
    // Shading-frame data ------------------------------------------------
    world_normal: vec3<f32>,        // world-space normal
    world_position: vec3<f32>,      // world-space surface position
    surface_to_camera: vec3<f32>,   // normalized vector from surface to camera
    // Per-vertex attribute access ---------------------------------------
    triangle_indices: vec3<u32>,    // the 3 vertex indices of this pixel's triangle
    attribute_data_offset: u32,     // base offset into the packed per-vertex attr stream
    vertex_attribute_stride: u32,   // floats per vertex in that stream
    color_sets_index: u32,          // float offset to COLOR_0 within that stream
    uv_sets_index: u32,             // float offset to TEXCOORD_0 within that stream
    // Per-material data -------------------------------------------------
    material_offset: u32,           // byte offset for material_load_* calls
    material: MaterialData,         // your auto-generated struct (see below)
}
```

Field order mirrors the emitted struct exactly (see
`material_opaque_wgsl/compute.wgsl::OpaqueShadingInput`). The
wrapper exposes the world-space normal but does NOT pre-compute a
tangent / bitangent frame — authors that need one reconstruct it
themselves from `world_normal` + the per-pixel UV derivatives.
Most dynamic materials (overlay effects, scanlines, simple PBR
tints) don't need a TBN, so the wrapper trades flexibility for
keeping the per-pixel cost low.

### Per-vertex colours + UVs (and other named attributes)

A custom material can read any interpolated per-vertex `COLOR_n` **or
`TEXCOORD_n`** the same way built-in PBR does. Each accessor is emitted only when
you declare its **shader-include** (`set_material_includes`), NOT a fragment-input:

| Accessor | Required include (`set_material_includes`) |
|---|---|
| `material_vertex_color(input, n)` | `"vertex_color"` |
| `material_uv(input, n)` | `"textures"` |
| `material_uv_derivs(input)` | `"textures"` |

> ⚠️ These are **shader-includes**, not `fragment_inputs`. Declaring
> `fragment_inputs:["uv"]` does **not** bring `material_uv` into scope (it only
> affects the vertex-attribute layout) — you'll get
> `no definition in scope for identifier: material_uv` at compile time. Use the
> `textures` include. (`material_uv` rides the `textures` include because it shares
> the per-vertex UV-fetch helper with texture sampling; reading UVs costs you no
> actual texture binding.)

```wgsl
// shader.wgsl — an unlit vertex-colour material (one tiny opaque bucket).
// set_material_includes ["vertex_color"]
let c = material_vertex_color(input, 0u);   // interpolated COLOR_0 at this pixel
return OpaqueShadingOutput(c.rgb, 1.0);
```

```wgsl
// …and the UV companion — read any TEXCOORD set directly (set 1 here), the same
// multi-set data built-in PBR's per-texture `uv_index` samples.
// set_material_includes ["textures"]
let uv1 = material_uv(input, 1u);           // interpolated TEXCOORD_1 at this pixel
```

This is the building block for **texture splatting** — paint per-vertex weights
(`paint_vertex_colors` over MCP) and blend texture slots by them, e.g.
`mix(material_sample_rock(...), material_sample_grass(...), c.r)`. Unlike a
built-in PBR tint this is a non-lit, single-bucket material — exactly the
"lots of small opaque materials" case the specialize-only renderer is built for.

Both helpers barycentric-blend the requested set across the triangle using
`input.{triangle_indices, attribute_data_offset, vertex_attribute_stride}` +
`input.color_sets_index` / `input.uv_sets_index` (all exposed above). A set is
only meaningful when the mesh actually carries it — there is no presence guard on
the custom path, so author against a mesh that has the set (paint it with
`paint_vertex_colors`, or import geometry with `TEXCOORD_1`). Any set index works
(`COLOR_1+`, `TEXCOORD_1+`); future named per-vertex streams beyond the glTF
vocabulary land on this same machinery once the runtime mesh format owns its
attribute table. (Both helpers exist on the transparent path too — see the
transparent contract — so the same custom fragment compiles either way.)

`MaterialData` is **auto-generated** from your `material.json` layout — see
"Per-material data" below.

---

## Output — `OpaqueShadingOutput`

```wgsl
struct OpaqueShadingOutput {
    // Linear HDR color (the kernel writes it directly to `opaque_tex`;
    // tonemap + display-encode is the post-processing pass's job).
    color: vec3<f32>,
    // Final alpha — return `1.0`. The value is stored to `opaque_tex`
    // but does NOT composite or cut: returning `< 1.0` here just writes
    // a dimmer/black pixel over whatever the tile already holds. Cutouts
    // come from the Mask alpha-only window (below); real translucency is
    // `alpha_mode: Blend` (the transparent contract).
    alpha: f32,
}
```

There is no `discard` on the compute side, and the kernel **always**
`textureStore`s whatever your wrapper returns — a material cannot skip the
write by early-returning (the returned value is written regardless), and
returning a low alpha does **not** remove the fragment (the pixel was
already claimed at raster time). Cut-out fragments are removed EARLIER,
in the masked visibility raster, via the alpha-only WGSL window
(`set_custom_material_alpha_wgsl` — see "Alpha mode" below); by the time
your fragment runs, every pixel it is asked to shade is a keeper. (Under MSAA
a cut-out's edge pixel is kept when ANY of its samples passes the alpha test,
and is shaded at the pixel centre — so the fragment can run where the centre
itself would have failed. Keep the shaded colour sensible a little outside
the cutout, e.g. do not multiply it by the same falloff the alpha uses.) Skybox
/ uncovered pixels (`triangle_index == U32_MAX`) are not your concern — a
dedicated skybox pipeline (`skybox_primary.wgsl`) writes them in a
separate pass.

---

## Per-material data — `MaterialData`

The renderer emits a `struct MaterialData { ... }` declaration above your
fragment, derived from your `material.json` layout. Field order:

1. **Uniforms** in declaration order, WGSL alignment-respecting:
   - `F32` → `f32`
   - `Vec2` → `vec2<f32>`
   - `Vec3` → `vec3<f32>` (16-byte aligned; 12 bytes payload + 4 padding)
   - `Vec4` → `vec4<f32>`
   - `U32` → `u32`
   - `IVec2` / `IVec3` / `IVec4` → `vec2<i32>` / `vec3<i32>` / `vec4<i32>`
   - `Mat3` → `mat3x3<f32>` (16-byte aligned; 48 bytes payload)
   - `Mat4` → `mat4x4<f32>`
   - `Color3` → `vec3<f32>` (UI-only distinction)
   - `Color4` → `vec4<f32>` (UI-only distinction)
   - `Bool` → `u32` (0 / 1)
2. **Texture slots** in declaration order, one `<name>_index: u32` per
   slot.
3. **Buffer slots** in declaration order, one `<name>_offset: u32` and
   one `<name>_length: u32` per slot.

Example: a layout with uniforms `[tint: Color3, scan_freq: F32]`,
textures `[base]`, and no buffers emits:

```wgsl
struct MaterialData {
    tint: vec3<f32>,        // 12 bytes
    _pad0: u32,             // align next field to 16 (vec3 padding)
    scan_freq: f32,
    base_index: u32,        // <name>_index      (array_index | layer<<12)
    base_uv_sampler: u32,   // <name>_uv_sampler (uv_set | sampler<<8)
}
```

Inside `custom_shade_dynamic`, the wrapper has already populated `input.material`
for you — read fields directly: `let tint = input.material.tint;`.

---

## Helpers in scope

Every symbol declared in the renderer's `shared_wgsl/` directory is in
scope for your fragment. The most useful:

### Image-based lighting — `shared_wgsl/lighting/ibl.wgsl` (declare `ibl`)

Declare the `ibl` shader-include (`set_material_includes [..., "ibl"]`), then:

```wgsl
// The full environment ambient + reflection — exactly what first-party PBR
// gets. Add your punctual/emissive terms on top.
let ambient = sample_ibl(albedo, input.world_normal, input.surface_to_camera, roughness, metallic);
// Or the split pieces:
let irradiance  = sample_ibl_diffuse(input.world_normal);              // diffuse env
let prefiltered = sample_ibl_specular(reflect_dir, roughness);        // specular env
```

This is the fix for custom materials rendering **black** in an IBL-only scene
(no punctual lights): instead of hand-faking a sky gradient, sample the same IBL
the built-in PBR meshes do, so your material stays consistent with them. Pair
with the `normals` + `view_dir` fragment-inputs for `input.world_normal` +
`input.surface_to_camera`. (Punctual scene lights: declare `light_access` and
loop them yourself — `get_lights_info()` / `light_sample(...)`.)

### `shared_wgsl/frame_globals.wgsl`

```wgsl
struct FrameGlobals {
    time: f32,            // seconds since renderer construction (monotonic)
    delta_time: f32,      // seconds since previous render() call
    frame_count: u32,
    resolution: vec2<u32>,
}
```

Read via `let fg = frame_globals_from_raw(frame_globals_raw);`. See
[`docs/TEMPORAL_SHADERS.md`](../TEMPORAL_SHADERS.md) for the wall-clock /
fixed-step / paused semantics of `time` and `delta_time`.

### `shared_wgsl/camera.wgsl`

```wgsl
let camera = camera_from_raw(camera_raw);
// camera.view, camera.projection, camera.position, ...
```

### `shared_wgsl/textures.wgsl`

For each texture slot `<name>` you declare, the renderer **generates two
helper functions** for you — use these instead of decoding the raw slot
words by hand:

```wgsl
// Sample the bound texture at `uv`, mip-filtered: in the opaque/edge kernels by
// UV set 0's screen-space derivatives at this pixel (the same gradients
// built-in PBR uses; LOD 0 only when mipmaps are off), in the transparent
// kernel by hardware derivatives. Returns transparent black when the slot is
// unbound.
fn material_sample_<name>(m: MaterialData, uv: vec2<f32>) -> vec4<f32>

// UV set 0's screen-space derivatives at this pixel, (du/dx, dv/dx, du/dy,
// dv/dy): how many uv units one pixel spans. For filtering procedural detail
// (fade a pattern as it gets finer than a pixel) and specular anti-aliasing.
// Zero where unknown (mipmaps off, no UV set, the transparent kernel).
fn material_uv_derivs(input: OpaqueShadingInput) -> vec4<f32>

// The reconstructed descriptor, if you need array/layer/sampler directly.
fn material_<name>_texture_info(m: MaterialData) -> TextureInfo
```

The opaque kernels have no automatic derivatives, so the gradients are UV set
0's. A uv derived from set 0 by a scale (`uv * 4.0`) gets the mip chosen for
set 0 itself: a little sharper than the true footprint, never blurrier.
(Before 0.46.5 the opaque kernels sampled LOD 0 always, so a texture on a
small or distant custom-material object was point-sampled from its full size
and aliased.)

So sampling is a one-liner:

```wgsl
let base = material_sample_base(input.material, uv).rgb;
```

Under the hood the slot is two `u32` words — `<name>_index`
(`array_index | layer<<12`) and `<name>_uv_sampler` (`uv_set | sampler<<8`),
matching `shared_wgsl/textures.wgsl::TextureInfoRaw`. The generated helper
unpacks both, builds a `TextureInfo` (identity UV-transform), and calls the
kernel's variant-agnostic `texture_pool_sample`. You normally never touch
the raw words; `material_<name>_texture_info` is the escape hatch if you do.
```

For convenience, the kernel exposes the per-pixel barycentric UV via
`texture_uv(...)` (see `material_opaque_wgsl/helpers/texture_uvs.wgsl`).

### `shared_wgsl/lighting/`

Lighting is split into three layers so you only pay for what you use:

- **`light_access.wgsl` — ALWAYS present, no include needed, NO PBR cost.**
  The generic light primitive. `get_lights_info() -> LightsInfo` (`.n_lights`),
  `get_light(i) -> Light`, and `light_sample(light, normal, world_position) ->
  LightSample`. `LightSample` is shading-model-agnostic:
  `{ light_dir, radiance (color·intensity·attenuation, spot+range applied),
  n_dot_l }`. Build **any** model directly — Lambert is `radiance * n_dot_l`;
  Phong adds `pow(max(dot(reflect(-light_dir, normal), view_dir), 0), s) *
  radiance`. This is the right tool for simple lit custom materials (see the
  recipes cookbook, "Lit (Lambert + Phong)"). For many punctual lights,
  declare `fragment_inputs:["lights"]` and use the froxel-culled walk.
- **`brdf.wgsl`** (Schlick / Lambert / GGX) and **`apply_lighting.wgsl`** (the
  full punctual + IBL orchestration over `brdf`) — opt in with
  `set_material_includes` only when you want true PBR. `apply_lighting(
  material_color: PbrMaterialColor, surface_to_camera, world_position,
  get_lights_info(), receive_shadows)` is the heavy path.

(`lights.wgsl` was split into these — see the specialize-only notes in
`docs/SHADER_GUIDELINES.md`.) The unlit output helper `compute_unlit_output`
is **not** a shared module — it lives in the unlit material fragment
(`crates/materials/src/wgsl/unlit_material.wgsl`).

### `shared_wgsl/material.wgsl`

`material_load_u32(index)`, `material_load_f32(index)`,
`material_load_shader_id(byte_offset)`. The auto-generated wrapper has
already loaded your `MaterialData` for you, so direct calls to these are
rarely needed.

### Screen-space reflections: `material_reflect`

When [SSR](../../packages/crates/renderer/src/post_process.rs) is on, a custom
material takes part by saying what the pixel reflects (since 0.53). It needs no
include:

```wgsl
// includes: ["ibl"], for sample_ibl_specular
let n_dot_v = saturate(dot(n, v));
let f = 0.04 + 0.96 * pow(1.0 - n_dot_v, 5.0);          // water, wet stone
let keep = material_reflect(vec3<f32>(f), roughness);   // rgb: how much; spread: 0 mirror .. 1 diffuse
col += sample_ibl_specular(reflect(-v, n), roughness) * f * keep;
```

It returns how much of the material's own environment reflection to keep: SSR
adds the rest, with the same environment where a ray hits nothing. Keeping all of your own
as well would count it twice.

- Multiply your environment by the same reflectivity you pass in. Then switching
  SSR on leaves the brightness under an open sky as it was.
- `keep` is 0 up to a spread of 0.15, where SSR does all of it, and 1 from 0.6,
  where SSR does nothing. In between they share it.
- With SSR off, on the forward path and in a blended material, it returns 1.
- The rays follow the mesh's own normal, not one your material bends. Ripples
  change how much is reflected, not where the reflection is.
- Call it from the fragment itself. `wgsl_helpers` are compiled for the alpha,
  vertex and shadow stages too, which don't have it.
- A material that never calls it gets no reflections, as before.

### `shared_wgsl/extras.wgsl`

```wgsl
extras_load_u32(index)         // raw u32 word from the extras pool
extras_load_f32(index)         // bitcast<f32> of the same word
extras_load_vec4_f32(index)    // 4 consecutive f32 words as a vec4
```

For each `BufferSlot`, `MaterialData.<name>_offset` is the index into
the extras pool where your slice starts; `MaterialData.<name>_length` is
its length in u32 words. Example:

```wgsl
// Read the i'th vec4 from a `BufferSlot` named "frames":
let base = input.material.frames_offset + i * 4u;
let cell = extras_load_vec4_f32(base);
```

The vertex hook and the alpha window have the same helpers and fields. The
words of a slot come from one of two places:

- **The CPU**: `BufferSlot` defaults, a node's buffer override, or
  `DynamicBufferBinding::Words`. These are stored per *material definition*:
  instances of one custom material that upload different words overwrite each
  other, the last one wins.
- **The app's own compute passes**: a buffer from
  `AwsmRenderer::add_gpu_written_buffer`, bound with
  `set_material_gpu_buffer`. This binding is per *material instance*, so two
  materials of one definition can read different buffers. See
  [Data the app computes on the GPU](contract-vertex.md#data-the-app-computes-on-the-gpu).

### `shared_wgsl/shadow/bind_groups.wgsl`

Shadow maps are bound on the opaque pass, and a prep pass turns them into a
per-pixel **shadow-visibility buffer** for every opaque pixel, whatever its
material. Built-in PBR / Toon read that buffer inside `apply_lighting*` —
which is welded to the built-in material types and is **not** available to a
custom material. A custom material receives shadows through the light walk
instead:

```wgsl
// includes: ["light_access"]   fragment_inputs: ["normals", "lights"]
var col = vec3<f32>(0.0);
for (var i = 0u; i < material_pixel_light_count(input); i = i + 1u) {
    let light = material_pixel_light(input, i);
    let s = light_sample(light, input.world_normal, input.world_position);
    let lit = material_pixel_light_shadow(input, i);   // 1 = lit … 0 = shadowed
    col += my_brdf(...) * s.radiance * s.n_dot_l * lit;
}
```

`material_pixel_light_shadow(input, i)` returns the visibility of the i-th
light of that same walk — the value built-in PBR multiplies its direct light
by (cascades, spot/point maps and contact shadows included). It is one
texture load, not a shadow-map sample. It returns `1.0` for a light that casts
no shadow and for a mesh whose node has `receive` shadows off;
`input.receive_shadows` (non-zero = receives) is there if you want to branch
on it yourself. Without the call a custom material casts shadows but shows
none on itself.

---

## Reserved names

Your layout cannot use any of these names for a uniform, texture, or
buffer slot — they collide with kernel-provided symbols:

`material`, `texture_pool`, `extras_pool`, `frame_globals`, `camera`,
`frag`, `vert`.

The loader (`load_material_folder`) rejects layouts that violate this
with `MaterialFolderError::ReservedName`.

---

## Skybox

Skybox / uncovered pixels (`triangle_index == U32_MAX`) are written by a
dedicated `skybox_primary.wgsl` pipeline in its own pass — **no** material
pipeline (PBR, built-in, or custom) owns the skybox anymore. Your material
kernel simply early-returns (no write) on skybox pixels; the skybox pass
fills them. A mixed-material tile is therefore safe: your material writes
its covered pixels, the skybox pass writes the uncovered ones, with no
double-write and no per-material skybox cost.

---

## Alpha mode

`alpha_mode = Opaque` routes through the opaque compute kernel
(this contract).

`alpha_mode = Mask { cutoff }` ALSO routes through the opaque compute
kernel — masked customs keep the optimized opaque shading path. The
cutout does **NOT** come from your main fragment's returned alpha: it is
a **second, alpha-only WGSL window** you author via
`set_custom_material_alpha_wgsl` (wrapped into
`fn custom_alpha_dynamic(input: MaskAlphaInput) -> f32`, see
`shared_wgsl/masked_alpha.wgsl`), compiled into the masked visibility
raster so cut fragments never enter the depth/visibility buffer. The
window gets your `MaterialData` + the `material_sample_<name>` texture
helpers and the `extras_load_*` buffer-slot helpers, so a texture-alpha or procedural cutout reads the same
per-instance state as the main fragment. On the
[forward path](../FORWARD.md) the window runs where the mesh is shaded, from
interpolated values: it can read `input.uv`, `input.material` and
`input.material_offset`. A window that reads the triangle itself
(`barycentric`, `triangle_indices`, `attribute_data_offset`,
`vertex_attribute_stride`, `color_sets_index`) works on the visibility path
only; on the forward path that material is drawn solid, with a warning. **A Mask registration with an
EMPTY alpha window is downgraded to plain Opaque with a warning** (both
by the editor bridge at author time and by the player scene-loader at
bundle load) — there is no masked variant to raster through without it,
and the historical behavior was a silent black mesh.

`alpha_mode = Blend` routes through the transparent fragment shader —
see [contract-transparent.md](contract-transparent.md).

Custom materials cannot override the alpha-mode-driven routing
(`is_transparency_pass()` derives from `alpha_mode` directly). If you
need finer routing (e.g. an opaque material that uses the transparency
pass for transmission like PBR does), implement it as a built-in
(first-party) material instead.

---

## Example — scanline

```wgsl
// shader.wgsl for the scanline material
//
// Layout (material.json):
//   uniforms: [tint: Color3 = [0.6, 0.9, 0.6],
//              scan_freq: F32 = 80.0,
//              scan_speed: F32 = 0.5,
//              scan_strength: F32 = 0.3]
//   textures: []
//   buffers:  []
//
// alpha_mode: Opaque, double_sided: false

let coords_f = vec2<f32>(f32(input.coords.x), f32(input.coords.y));
let dims_f = vec2<f32>(f32(input.screen_dims.x), f32(input.screen_dims.y));
let uv = coords_f / dims_f;
let fg = frame_globals_from_raw(frame_globals_raw);

// Animated horizontal scanline pattern.
let scan = sin(uv.y * input.material.scan_freq + fg.time * input.material.scan_speed);
let overlay = mix(vec3<f32>(0.0), input.material.tint, scan * input.material.scan_strength);

let color = vec3<f32>(0.5, 0.5, 0.5) + overlay;
return OpaqueShadingOutput(color, 1.0);
```

(For sampling a declared texture slot in your own material, use the
generated `material_sample_<name>` helper — see
[`shared_wgsl/textures.wgsl`](#shared_wgsltextureswgsl) above.)

This is the dynamic worked example shipped at
[`assets/test-materials/scanline/`](../../assets/test-materials/scanline)
(`material.json` + `shader.wgsl`).
