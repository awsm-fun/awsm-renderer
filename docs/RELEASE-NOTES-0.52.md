# Release notes 0.52

0.52 is a minor version because blended custom materials can look different, and in rare cases stop compiling (see
the first section).

## 0.52.0

### Custom materials that blend are lit like opaque ones

A custom material with `alpha_mode = Blend` and the `light_access` include can now walk the lights that reach its pixel, with
their shadows: `material_pixel_light_count`, `material_pixel_light` and `material_pixel_light_shadow`, the helpers opaque and
masked custom materials already had. Soft-edged hair, fur and smoke no longer have to ignore shadows, and one lighting loop
fits both alpha modes.

`TransparentShadingInput` has two new fields at its end: `frag_coord` and `receive_shadows`.

Every such light and shadow is sampled per layer, so many overlapping lit layers cost accordingly. Materials without
`light_access` get neither the helpers nor the shadow sampling.

`input.world_normal` is now normalized for these materials, as it already was for opaque ones. On coarse, curved meshes a
blended custom material that didn't normalize it itself can look slightly different.

In exported scenes, a mesh with a blended custom material now keeps its node's `receive` shadow flag. The scene loader used
to switch it off for everything that blends; for the built-in materials it still does.

With `light_access`, `wgsl_helpers` can't use the names of the new helpers or of the shadow code that comes with them, such
as `material_pixel_light` or `CASCADE_BLEND`.

### Fixes

- When the last light of a scene was removed, custom materials and volumetric fog were still lit by the point and spot
  lights that had been there. Built-in materials were not.
