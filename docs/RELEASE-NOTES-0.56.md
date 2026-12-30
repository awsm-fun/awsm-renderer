# Release notes 0.56

## 0.56.0

### A LUT and a shader of your own in the colour grade

`post_process.grade` has two more ways to make a look, after the CDL and before the vignette:

- **A 3D LUT**: a `.cube` file as DaVinci Resolve, Photoshop and most other tools export it, with `lut_strength` to mix it
  in. It has to be made for a display-referred sRGB picture. 1D LUTs are not supported.
- **WGSL**: `fn custom_grade(input: GradeInput) -> vec3<f32>` gets the colour, the position, the resolution, the time and
  eight live numbers (`params`). See [contract-grade.md](dynamic-materials/contract-grade.md).

```toml
[post_process.grade]
enabled = true
lut = "3f0c1b9e-5d0e-4b43-9d3e-0a5a6c1f7d21" # assets/<id>.cube
lut_strength = 0.8
```

Each part costs nothing when it is not there: no shader code, no texture, no upload per frame. Scenes look as they did.
`lut_strength` and `params` are live, and so is another LUT in the place of the first one.

- **Renderer**: `ColorGrade::{lut, lut_strength, shader, params}`, with `color_lut::ColorLut::from_cube` for the file. When
  `set_post_processing` fails, because of a shader that does not compile or anything else, the config from before the call
  stays in use.
- **Scenes**: the LUT is in the bundle as `assets/<id>.cube`, and the scene loader applies it. When it is missing, or the
  shader does not compile, the scene is shown without that part and there is a warning. Code that calls
  `post_process_to_renderer` itself gets no LUT from it: `load_color_lut` reads it.
- **Editor**: the post-processing drawer imports a `.cube` file and has the strength, the shader and its numbers.
- **MCP**: `import_color_lut`, `grade_lut`, `grade_lut_strength`, `grade_shader` and `grade_params` of `set_post_process`,
  and `get_material_contract { grade: true }`.

`ColorGrade` and `ColorGradeConfig` are no longer `Copy`. They have the new fields, and so has
`EditorCommand::SetPostProcess`: code that builds one of them without `..Default::default()` has to name them.

Only for code that reaches into the display pass itself: `ShaderCacheKeyDisplay` has the fields `lut` and `grade_shader`,
`DISPLAY_UNIFORM_SIZE` is 128, and `RenderContext` has `time`.

### The forward path

- **Faster with many draws**: 26% less time per frame with 2400 meshes on an M1 Max, and the same with few meshes and many
  lights. The draw order groups meshes at about the same distance by pipeline and geometry, and what is already set is not
  set again. [FORWARD.md](FORWARD.md#what-a-frame-costs) has the numbers, a comparison with three.js, and what an app can do.
- **Materials without a normal map don't pay for one**: 4% less time per frame with many lights. Pipelines are made for one or
  the other, so the first normal map of a
  scene that had none is one more pipeline. A mesh whose material gets one while running is drawn without it until then.
- **Shadows need no second copy of the geometry**: 180 bytes less per triangle that casts one. A mesh can now begin to cast
  shadows after the load. Cutouts still have the copy, for the holes in their shadow.
- **Mirrored glTF meshes** (a node with a negative scale) were drawn inside out. So were blended ones on the default path.
- **`RendererFeatures::forward_depth_prepass`**, off by default: draws the depth first, so that hidden surfaces are not shaded.
  8% faster in the scene with many lights and four layers, 40% slower in the one with many draws. Measure before you use it.
- **Custom materials with `AlphaMode::Mask` are cut out.** They were drawn solid there, with a warning. It works for alpha
  WGSL that reads only `input.uv`, `input.material` and `input.material_offset`. One that reads the triangle itself
  (`barycentric`, `triangle_indices`, the attribute offsets) is still drawn solid, and the warning says why.
- **`set_mesh_material` keeps the mesh on screen** when both materials are drawn by the same pipeline: two looks of one custom
  material, or of one built-in family with the same features. The mesh used to disappear until its pipeline had been
  looked up again. Between materials that need different pipelines it still does.

`RendererFeatures` has the field `forward_depth_prepass`: code that lists every field adds it, or ends with
`..Default::default()`.

Only for code that builds one itself: `DynamicShaderInfo` has the new field `wgsl_alpha`,
`ShaderCacheKeyMaterialTransparent` has `tangents` and `prepass`, and `ShaderCacheKeyShadow` and
`ShaderCacheKeyShadowCustomVertex` have `indexed_geometry`. The pipeline keys of the visibility path in `Renderable` are in
`visibility_keys`, and it can no longer be built outside of the renderer. `push_material_transparent_pass_commands` takes a
`DrawState`, `MaterialTransparentRenderPass` has `prepass`, `TransparentMeshPipelineRequest::new` replaces building one by
hand, and `set_render_pipeline_key` is gone (use `set_render_pipeline_keys_batched`). In renderer-core, a `ColorTargetState` whose write mask is empty now writes nothing instead of everything.

### Transparency without sorting

`Transparency::WeightedBlended` combines blended surfaces without an order. Meshes that intersect or sit inside one another no
longer show in the wrong order, and the picture no longer jumps when two of them swap places. It is an estimate: several strongly covering
layers mix. [TRANSPARENCY.md](TRANSPARENCY.md) says when to use it. It works on both paths, with MSAA and with TAA.

It is off by default, and then costs nothing and changes nothing.

- **Renderer**: `with_transparency` of the builder, and `set_transparency` while running.
- **Scenes**: `transparency = "weighted_blended"` in `[post_process]`. The scene loader applies it.
- **Editor**: "Transparency" in the post-processing drawer.
- **MCP**: `transparency` of `set_post_process`.

`PostProcessConfig` and `EditorCommand::SetPostProcess` have the field `transparency`: code that lists every field adds it, or
ends with `..Default::default()`. Only for code that builds one itself: `ShaderCacheKeyMaterialTransparent` has `weighted`,
and `Materials::new` takes the mode. Code that walks `renderables()` finds these meshes in the new list `weighted`.
