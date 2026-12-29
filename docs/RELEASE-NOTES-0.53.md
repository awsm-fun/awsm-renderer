# Release notes 0.53

## 0.53.0

### Screen-space reflections on custom materials

A custom opaque or masked material can now take part in SSR: call `material_reflect(reflectivity, spread)` in its fragment.
Until now every custom material opted out, so wet floors and polished stone had to be built-in PBR. It returns how much of
the material's own environment reflection to keep, and 1 when SSR is off, on the forward path and in a blended material.
[How to use it](dynamic-materials/contract-opaque.md#screen-space-reflections-material_reflect).

`material_reflect` is a new name in custom materials: `wgsl_helpers` can't declare a function of that name.
