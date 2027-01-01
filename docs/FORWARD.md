# The forward path

The renderer can draw opaque meshes in two ways. You choose when you build it:

```rust
AwsmRendererBuilder::new(gpu).with_features(RendererFeatures {
    opaque_path: OpaquePath::Forward,
    ..Default::default()
})
```

| | `OpaquePath::Visibility` (default) | `OpaquePath::Forward` |
| --- | --- | --- |
| Opaque meshes | visibility buffer, then compute shading | drawn and shaded directly |
| MSAA | edges found and shaded in compute | the GPU's own |
| Good for | many lights, shadows, dense geometry, overlap | few draws, few lights, little overlap, above all on phones |
| Fixed cost per pixel | several full-screen passes and targets | one pass |
| Cost of overlap | small: every pixel is shaded once | every covered layer that is drawn first is shaded too |

It can't be switched while running. Keeping both ready would cost the memory and the pipelines
of both.

## A frame

One render pass, into the same HDR target that lines and transparent meshes always used:

1. opaque and alpha-tested meshes, roughly front to back, writing depth, not blended
2. the sky, at the far plane, where nothing covered it
3. lines
4. transparent meshes, back to front

Step 1 sorts by distance in steps of about 2%. Within a step, meshes with the same pipeline and the same geometry come
one after the other, which saves the calls that set them.

Bloom, effects and the display pass follow as usual. A `before_transparent_pass` hook splits the pass
in two before step 4, because it draws in passes of its own.

The visibility, barycentric, normal and derivative targets, the opaque image and the prep targets
are 1x1 placeholders. The edge buffers don't exist, the geometry buffers start small and grow, and no
geometry, classify, prep or opaque pipeline is made.

## Depth prepass

`RendererFeatures::forward_depth_prepass` (off by default) first draws the depth of the opaque meshes, so that only the
nearest surface of a pixel is shaded. The picture is the same. Every mesh is drawn twice, so turn it on only for a scene
where many large meshes with expensive materials cover each other, and measure it there. Cutouts and materials with a
vertex hook are left out and drawn as before.

## What a frame costs

`examples/player-tests` draws two scenes as fast as it can: `?bench=draws` (2400 small meshes, 24 materials, one light) and
`?bench=lights` (four layers of large shapes with normal maps, 64 point lights, a sun with shadows). `three-bench.html`
next to it draws the same scenes with three.js 0.188. Milliseconds per frame on an Apple M1 Max, 1280x720, MSAA 4x:

| | `draws` | `lights` | `lights`, no normal maps (`&normals=0`) |
| --- | --- | --- | --- |
| Forward, before 0.56 | 3.29 | 5.09 | 4.99 |
| **Forward** | **2.44** | **5.09** | **4.79** |
| Forward with a depth prepass | 3.45 | 4.66 | |
| Visibility | 3.92 | 4.51 | |
| three.js, WebGPU | 4.99 | 38.4 | |
| three.js, WebGL 2 | 3.54 | 151 | |

three.js shades every light for every pixel. awsm-renderer sorts them into cells first, and that is most of the difference in
`lights`. No phone has been measured yet. To do it, open the same page on the phone.

What helps, for an app:

- **Share geometry and materials** between meshes. Meshes at about the same distance then need fewer calls.
- **Use few combinations of texture size and format.** Each is a texture array of its own, and a texture is picked from them
  in the shader. 1 more array costs nothing measurable, 7 more cost 6% of a frame in `lights`, 15 more 27% (`&arrays=N`).
- **Mind detail maps on surfaces that cover each other.** Three on every material (`&mr=1&detail=1`) add 1.8 ms to `lights`, where four
  layers are shaded, and 0.5 ms on the visibility path, which shades each pixel once. A material without them pays nothing.
- **Leave out normal maps that do nothing.** Without a normal map or anisotropy, a PBR material gets a shader without them.
  A scene that has both kinds needs one more pipeline.

What was tried and left out:

- **Render bundles**: replaying recorded draws halves the CPU time of `draws`, but the draw order is part of a bundle, and it
  changes when the camera moves. At a slow walk nearly every bundle would have to be recorded again, which costs more
  than drawing.
- **A smaller vertex without the tangent**: no gain on top of not reading it.

## Custom materials

An opaque custom material is written against the [same contract](dynamic-materials/contract-opaque.md) and
compiles unchanged. The renderer wraps it in the forward shader instead of the compute kernel
(`material_transparent_wgsl/forward_opaque_custom.wgsl`). Textures are sampled with the same gradients: those of
UV set 0.

These inputs name a triangle of the visibility buffer, so they don't exist here: `triangle_index`, `barycentric`,
`triangle_indices`, `attribute_data_offset`, `vertex_attribute_stride`, `color_sets_index` and `uv_sets_index`. A material that uses
one fails to compile, and the load that brings it in fails with that error (on the visibility path only
that material would be missing). Assigned to a running scene, it is logged as an error and
only its own meshes are not drawn. Read vertex data through `material_uv` and `material_vertex_color`, which work on both
paths.

With MSAA, a pixel that a thin shape only grazes is shaded at its centre, which may lie outside of the shape. Texture
coordinates and vertex colours are then extrapolated, and a colour can come out far beyond what any vertex has. A custom
material that does more with it than multiply, such as squaring a baked light, should clamp it first, or single pixels flash.

## What it doesn't do

| | |
| --- | --- |
| `gpu_culling`, `decals`, `coverage_lod`, `picking`, `virtual_geometry`, TAA | They need the visibility buffer or motion vectors. Asking for one is an error: `AwsmError::ForwardUnsupported` |
| TAA in the settings menu | An app that uses awsm-renderer-kit starts from `SettingsConfig::forward()` (kit 0.1.15), which leaves TAA out. The kit's default settings pick it on a desktop, and the app wouldn't start |
| SSR | Stays off, with a warning. The rest of the post-processing works |
| Hooks before the world pass | They run, but there is no scene depth yet, and `begin_world_geometry_extension_pass` is an error |
| Turning on `cast_shadows` of a cutout after the load | The shadow has no holes, with a warning: they need geometry that is only made while loading. The same goes, without a warning, for a mesh whose material turns into a cutout later. Other meshes cast as usual |
| Contact shadows, soft shadow masks | Shadow maps work, the screen-space parts don't |
| The smoothing of a highlight across a hard edge | The visibility path compares the normals of neighbouring pixels, this one sees only its own triangle. Round shapes and fine textures are smoothed alike |
| Smooth cutout edges | Alpha is tested once per pixel, not per MSAA sample, so the edge of a cutout is harder. Geometry edges are as smooth as on the other path |
| Transmission | Refracts the environment, not the opaque meshes behind it |
| Custom materials with `AlphaMode::Mask` whose alpha WGSL reads the triangle (`barycentric`, `triangle_indices`, the attribute offsets) | Drawn without their cutout, with a warning. With only `uv` and `material` they cut out as usual |

Shadows are drawn from the geometry that the mesh itself is drawn from. Only a cutout that casts shadows keeps the
visibility geometry too, for the holes.

Blended meshes are sorted here too, or [weighted](TRANSPARENCY.md) if the scene asks for it.

## Keeping both the same

A material feature has to look the same on both paths. `examples/bundle-player` draws any test scene
on either: add `?opaque=forward`, and `&prepass=1` for the depth prepass. `examples/player-tests` checks that changes to
a running scene show (`?scenes=forward-live-changes`), and compares the colours of materials on both paths
(`?scenes=same-on-both-paths`): a material feature that reads the pixel's surroundings or a texture of its own gets a case there.

What both paths compute goes into `shared_wgsl/`: `specular_aa.wgsl` makes small and distant shiny detail rougher, so that it
doesn't sparkle, and `detail_maps.wgsl` blends the detail maps.
