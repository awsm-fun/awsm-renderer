# Release notes 0.55

## 0.55.0

### A colour grade for the finished picture

`post_process.grade` is an ASC CDL, as grading tools export it: `slope`, `offset` and `power` per channel on the
tonemapped, sRGB-encoded colour, then `saturation`. It also has a `vignette`, and while it is on the picture is dithered, so
that a dark sky doesn't show bands. HUD meshes are graded too, because they are part of the picture.

```toml
[post_process.grade]
enabled = true
slope = [1.04, 1.0, 0.96]
offset = [-0.012, -0.004, 0.012]
power = [1.08, 1.06, 1.04]
saturation = 1.05
vignette = 0.18
```

It is off by default and then compiles nothing: scenes look as they did. `enabled` recompiles the display pass; the numbers
are live. Over MCP they are the `grade_*` fields of `set_post_process`, and the editor's post-processing drawer has the
switch, the saturation and the vignette.

`PostProcessing` and `PostProcessConfig` have the new field `grade`, and `EditorCommand::SetPostProcess` has the `grade_*`
fields: code that builds one of them without `..Default::default()` has to name them.

Only for code that reaches into the display pass itself: `DisplayRenderPass::last_exposure_scale` is now `last_uniform`,
and `ShaderCacheKeyDisplay` has the field `grade`.
