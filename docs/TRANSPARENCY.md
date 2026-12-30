# Transparency

Surfaces with alpha mode `Blend` show what is behind them, so it matters in which order they are laid over each other.
There are two ways to do it, for the whole scene:

| | `Sorted` (the default) | `WeightedBlended` |
| --- | --- | --- |
| Order | Mesh by mesh, back to front, by the nearest point of the bounding box | None is needed |
| Exact | While the meshes don't overlap in depth | Only with a single layer over the background |
| Goes wrong with | Meshes that intersect, one inside another, and the triangles within one mesh. The picture jumps when two meshes swap places | Several strongly covering layers: they mix, instead of the nearest hiding the others |
| Good for | A few windows, bottles and signs | Smoke, dust, hair, foliage, intersecting glass, crowds of soft things |

If nothing looks wrong with `Sorted`, stay with it.

## Turning it on

```rust
let renderer = AwsmRendererBuilder::new(gpu).with_transparency(Transparency::WeightedBlended).build().await?;
// or while running; it compiles the shaders of the blended meshes first
renderer.set_transparency(Transparency::WeightedBlended).await?;
```

A scene has it as `transparency = "weighted_blended"` in `[post_process]`, and the scene loader applies it. The editor has it
in the post-processing drawer, MCP in `set_post_process { transparency }`. To compare both on a scene:
`examples/bundle-player` with `?transparency=weighted_blended` or `sorted`.

When a switch fails, it returns the error and everything stays as it was.

## What it applies to

| | |
| --- | --- |
| Blended meshes, sprites and particles, built-in and custom materials | Yes. A custom material returns the same [premultiplied colour](dynamic-materials/contract-transparent.md) either way |
| Cutouts (`Mask`), and glass with transmission | No, they are drawn as before. They write depth, so they hide the blended surfaces behind them |
| Lines | No. They are drawn before, so a blended surface lies over a line that is in front of it |
| HUD meshes | No, they stay sorted: a HUD is made in layers, and the order is meant |

It works on the default and the [forward path](FORWARD.md), with and without MSAA, and with TAA.

## How it works

The method is McGuire and Bavoil's *Weighted Blended Order-Independent Transparency* (2013). The blended meshes are drawn after
the rest of the world into two `rgba16float` targets that start empty, with the depth test on and depth writes off:

- the sum of `colour · weight` in RGB, and in its alpha how much of the background is left: the product of all `1 - alpha`
- the sum of the added light in RGB, and in its alpha the sum of `alpha · weight`

Neither depends on the order. A fullscreen pass then divides the first sum by the sum of the weights, which is the average
colour of the layers, and lays it over the scene, with MSAA sample by sample. How much of the background shows is exact. Which
layer dominates is an estimate.

**Added light** is what a surface has beyond a white one of the same alpha: a glow with alpha 0, a flame with a little. In an
average by coverage it would get several times too bright as soon as smoke is in the same pixel. The less a surface covers, the
more of this light goes into the sum of its own. It is dimmed by the square root of what all other layers let through, because nobody
knows how many of them are in front.

The weight is `(near / depth)^1.5`, where `near` is the distance of the nearest blended mesh, rounded down to a power of two.
The papers' weights fall much faster and are made for a fixed range of distances. We compared powers from 0 to 6 and one
of those weights with exact blending, on random layers. The error is the root mean square, of 255:

| 4 layers, alpha | farthest / nearest | Power 1.5 | No weight | Weight of the paper | Drawn in a random order |
| --- | --: | --: | --: | --: | --: |
| 0.05 to 0.3 | 1.3 | 5.7 | 8.4 | 9.8 | 11.8 |
| 0.05 to 0.3 | 30 | 27.6 | 8.3 | 32.0 | 11.7 |
| 0.3 to 0.7 | 3 | 26.8 | 44.6 | 24.0 | 63.1 |
| 0.7 to 0.98 | 3 | 69.5 | 88.6 | 64.0 | 124.9 |

## Limits

- **Strongly covering layers mix.** With alpha near 1 the layers behind should be gone, and here they still colour the
  average. A blended surface with alpha 1 does that too: give it alpha mode `Opaque`.
- **Faint layers far behind a near one get too little weight**, as in the second row of the table: smoke far behind a pane that is right
  at the camera.
- **Added light** (sparks, flames) is a bit too dark in front of smoke, and too bright behind it.
- **Extremely faint layers get lost**: one with an alpha below about 0.0003 covers nothing, however many there are.
- **The edge of something opaque in front of dense smoke** can be bright with MSAA on the default path. That is the same when sorted, and
  not so on the forward path.
- **SSR, bloom and depth of field** treat the result like sorted transparency: there is no depth of its own.

## What it costs

Off: nothing. There are no targets, no pass and no pipeline, and the shaders are the same as before.

On, a frame without a blended mesh in view skips both passes. Otherwise the shading is the same work as before, and the meshes
no longer have to be drawn in the order of their distance. On an M1 Max at 1280x720, with 260 large blended meshes over 65 opaque ones
(`?bench=blend` of [player-tests](../examples/player-tests/README.md)), GPU time per frame:

| | Sorted | Weighted blended |
| --- | --: | --: |
| Default path, MSAA 4x | 5.76 ms | 6.13 ms |
| Default path, no MSAA | 3.19 ms | 3.34 ms |
| Forward path, MSAA 4x | 4.65 ms | 4.76 ms |
| Forward path, no MSAA | 2.84 ms | 2.82 ms |

Memory: 16 bytes per pixel, and 64 with MSAA 4x (15 MB and 59 MB at 1280x720), from the first frame with a blended mesh until it is turned off.

## Why not another method

They would all look better with strongly covering layers. What spoke against them, for the browser:

| | |
| --- | --- |
| Moment-based | Shades or at least draws every blended mesh twice, and wants additive blending into 32-bit float targets for good quality, which is an optional WebGPU feature (`float32-blendable`) |
| Per-pixel linked lists | A storage buffer with room for all layers of all pixels, and a limit after which layers are missing. With MSAA it has to be kept per sample. A fragment shader that writes storage also loses the early depth test in WebGPU unless it asks for it |
| Depth peeling | Draws all blended meshes once per layer |

`Transparency` is an enum, so that one of them can be added.
