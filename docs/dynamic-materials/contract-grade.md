# Colour-grading shader WGSL contract

What a grading shader gets, returns and may do: WGSL of your own that runs once per pixel on the finished, tonemapped
picture. It is the `shader` of the colour grade (`post_process.grade`), not a material.

If the contract changes, this page changes with it. The code is in
`packages/crates/renderer/src/render_passes/display/shader/display_wgsl/fragment.wgsl`.

## What you write

A piece of a WGSL module that defines `custom_grade`. Functions, structs and constants of your own can stand next to it:

```wgsl
const RED = vec3<f32>(1.0, 0.0, 0.0);

fn grey(color: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(dot(color, vec3<f32>(0.2126, 0.7152, 0.0722)));
}

// Everything grey, except what is red.
fn custom_grade(input: GradeInput) -> vec3<f32> {
    let keep = smoothstep(0.2, 0.5, dot(input.color, RED) - max(input.color.g, input.color.b));
    return mix(grey(input.color), input.color, max(keep, input.params[0].x));
}
```

This is a whole function, unlike the windows of a custom material, which are function bodies.

## Input: `GradeInput`

```wgsl
struct GradeInput {
    color: vec3<f32>,             // the pixel so far, sRGB-encoded
    position: vec2<f32>,          // in pixels from the top left; the first pixel is (0.5, 0.5)
    uv: vec2<f32>,                // position / resolution: (0, 0) top left, (1, 1) bottom right
    resolution: vec2<f32>,        // the canvas in pixels
    time: f32,                    // seconds, the same as frame_globals.time in a material
    params: array<vec4<f32>, 2>,  // eight numbers of yours
}
```

- `color` is **sRGB-encoded**, the space graders work in: 0.5 is a middle grey as you see it. It is 0 or above, and at
  most 1 with one of the tonemappers, unless a LUT has entries above 1. For linear light call `srgb_to_linear(input.color)`, and `linear_to_srgb(...)` on
  what you return.
- `position` and `resolution` are pixels of the canvas, whatever the render scale is.
- `params` are the numbers of `grade.params`. Changing them is free; changing the text of the shader compiles the display
  pass again.

## Output

The new colour, sRGB-encoded like the input. Negative values become 0.

## Order

1. exposure and tonemapping,
2. the grade's CDL (`slope`, `offset`, `power`, `saturation`),
3. its LUT,
4. **your shader**,
5. its vignette and the dither.

HUD meshes are part of the picture, so they are graded too. What an app draws in `RenderHooks::last_pass` comes later and
is not.

## Limits

- One pixel at a time: you don't get the pixels around it, the depth or the scene. An effect that needs them, such as a
  blur or an outline, is for `RenderHooks`.
- No bindings of your own (`@group`, `@binding`): there is no bind group for them.
- Your names share the module with the renderer's. Besides `GradeInput`, a name that is taken is a compile error that says
  so; a prefix of your own avoids it.

## What it costs

Nothing unless you use it. Without a shader the display pass is compiled without any of this. With one, the display pass is
compiled when the scene loads or the text changes, it runs your code once per pixel, and it uploads a small uniform per
frame because `time` moves.

## When it does not compile

- `AwsmRenderer::set_post_processing` returns an error that quotes your lines, and keeps what it had. Before the first
  `commit_load` a problem that only the driver sees comes up in `commit_load`: the shader is then left out with a warning.
- The scene loader shows the scene without the shader, and warns.
- In the editor and over MCP (`set_post_process { grade_shader }`) the command fails, with the line numbers of your text,
  and nothing changes.

## Setting it

```toml
[post_process.grade]
enabled = true
params = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
shader = """
fn custom_grade(input: GradeInput) -> vec3<f32> {
    return input.color.bgr;
}
"""
```

In Rust, `ColorGrade { enabled: true, shader: Some(wgsl.into()), params, ..Default::default() }` with
`set_post_processing`.
