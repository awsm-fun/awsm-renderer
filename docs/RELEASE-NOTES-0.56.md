# Release notes 0.56

## Unreleased

- **The forward path cuts out custom materials with `AlphaMode::Mask`.** They were drawn solid there, with a warning. It works for
  alpha WGSL that reads only `input.uv`, `input.material` and `input.material_offset`. One that reads the triangle itself
  (`barycentric`, `triangle_indices`, the attribute offsets) is still drawn solid, and the warning says why.
- **On the forward path, `set_mesh_material` keeps the mesh on screen** when both materials are drawn by the same pipeline: two
  looks of one custom material, or of one built-in family with the same features. The mesh used to disappear until its pipeline
  had been looked up again. Between materials that need different pipelines it still does.
