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

1. opaque and alpha-tested meshes, front to back, writing depth, not blended
2. the sky, at the far plane, where nothing covered it
3. lines
4. transparent meshes, back to front

Bloom, effects and the display pass follow as usual. A `before_transparent_pass` hook splits the pass
in two before step 4, because it draws in passes of its own.

The visibility, barycentric, normal and derivative targets, the opaque image and the prep targets
are 1x1 placeholders. The edge buffers don't exist, the geometry buffers start small and grow, and no
geometry, classify, prep or opaque pipeline is made.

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
| Turning on `cast_shadows` after the load | No shadow, with a warning: the mesh needs geometry that is only made while loading |
| Contact shadows, soft shadow masks | Shadow maps work, the screen-space parts don't |
| Smooth cutout edges | Alpha is tested once per pixel, not per MSAA sample, so the edge of a cutout is harder. Geometry edges are as smooth as on the other path |
| Transmission | Refracts the environment, not the opaque meshes behind it |
| Custom materials with `AlphaMode::Mask` whose alpha WGSL reads the triangle (`barycentric`, `triangle_indices`, the attribute offsets) | Drawn without their cutout, with a warning. With only `uv` and `material` they cut out as usual |

Meshes that cast shadows keep a second copy of their geometry, because the shadow passes draw from
the visibility geometry.

## Keeping both the same

A material feature has to look the same on both paths. `examples/bundle-player` draws any test scene
on either: add `?opaque=forward`. `examples/player-tests` checks that changes to a running scene show
(`?scenes=forward-live-changes`).
