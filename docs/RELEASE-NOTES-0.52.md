# 0.52

## Custom materials that blend are lit like opaque ones

A custom material with `alpha_mode = Blend` and the `light_access` include can now walk the lights that reach its pixel, with
their shadows: `material_pixel_light_count`, `material_pixel_light` and `material_pixel_light_shadow`, the helpers opaque and
masked custom materials already had. Soft-edged hair, fur and smoke no longer have to ignore shadows, and one lighting loop
fits both alpha modes.

`TransparentShadingInput` has two new fields at its end: `frag_coord` and `receive_shadows`.

Materials without `light_access` compile to the same shader as before.
