# Release notes 0.47

## 0.47.0

0.47 is a minor version because it changes source compatibility: three
enums became `#[non_exhaustive]` and one gained a variant (see Breaking).
What it changes on screen is bloom under TAA, and bloom at its default
parameters, which was invisible.

Measured on an M1 Max in Chrome, at 1536x864 (device pixel ratio 1) and
3024x1964 (a 1512x982 viewport at ratio 2); every number is in
`docs/TAA.md` §7.8. Not yet checked in Dreidel Derby.

## Bloom under TAA

- **Bloom no longer shimmers under TAA in a still image.**
  `TaaConfig::bloom_source` has a third value, `TaaBloomSource::Stabilized`,
  and it is the new default (`CurrentFrame` before). Bloom still reads this
  frame's HDR render from before the resolve, which is what keeps the glow
  of thin and small very bright sources; but that render is one jittered
  sample per pixel, so around a bright line or glint thinner than a pixel
  (a thin emissive strip, a specular edge) the glow was different on every
  frame of a still image. On a dark scene that was most of the image's
  flicker. Bloom's prefilter now keeps a running average per texel
  (`docs/TAA.md` §3.14):
  - a texel that holds a source this frame takes last frame's result along
    that source's motion vector (the camera's rotation where it is sky);
  - a texel the jitter missed this frame keeps its own, whatever moves
    behind it (a still thin light over a moving background, a cockpit, the
    trim of a car under a chase camera);
  - either is dropped where the resolved image changed, judged by ratio and
    at the scene's exposure; when a hit is 4 times brighter or dimmer than
    the texel's recent ones; and when the texel has been missed for two
    frames longer than it ever was between two hits.
- **Still image** (`bloom-post@thinstill`: a 1-px line and a 2-px glint at
  50x white), frame-to-frame change inside the halo ring, 0-255: at
  1536x864 mean 1.49 / 1.45, p99 7 / 7 → mean 0.18 / 0.35, p99 1 / 2; at
  3024x1964 mean 0.77 / 0.63, p99 3 / 4 → mean 0.13 / 0.10, p99 1 / 1. The
  halo's energy is the reference's as before (99.7-100.0%). At render scale
  0.67 / 0.5: 0.82 / 1.12 → 0.14 / 0.18. The harness's dark arena
  (`ssr-arena`), whole frame at 960x720: 0.526, p99 6 → 0.232, p99 4.
- **A still source thinner than a pixel over a moving background**
  (`bloom-post@thinback`): 103% of the reference's halo with no frame under
  101% (`CurrentFrame`: 102%, lowest frame 83%), changing by 0.28 a frame,
  p99 3, against 1.88, p99 30.
- **In motion** it is the old behaviour: a texel that holds a moving source
  keeps less of its history from 0.15 px a frame and none from 0.75. In
  that band a source shows 96-99% of its glow. Nothing more is left behind
  a source moving at 8 px a frame than before, and under a camera turning
  5 px a frame over an HDR sky the frames are bit-identical to
  `CurrentFrame`'s.
- **Changes of brightness.** A light switched on has its whole glow on
  that frame. A bright source changing level by a factor of 2 and more (50
  to 500 and back) is followed on that frame at EV -4, 0 and +4. A wide
  emitter changing by less (a 10 Hz flicker or a 1 Hz breathe of 20%, a
  fade-in over half a second) is followed on its frame by its inside: a
  texel whose footprint is flat keeps no history, and where the brightest
  thing under the footprint is broad in the resolved image the guide is
  held to 1.4%. Only its rim still averages over the window. Measured on a
  sphere 60 px across at 1536x864, the glow is off the frame's own by at
  most 10% / 7% / 2% of its swing (flicker / breathe / fade-in; 5% / 4% /
  1% at 3024x1964); averaged over the window it was 54% / 30% / 14%. Bloom
  switched off and on again reads no stale history (the first frame is
  bit-identical to `CurrentFrame`'s).
  What is not immediate:
  - a thin source that is removed leaves 14%, 11%, 8%, 3% of its glow on the
    next four frames at 1536x864 (1% at 3024x1964; 10-17% fading over 8
    frames at render scale 0.67 / 0.5), never longer than 10 frames;
  - a source thinner than a few pixels whose brightness changes by less
    than a factor of 4 while the resolved image shows no change (the
    resolve leaves a thin source near white at any level) follows over the
    window, 8 frames;
  - the rim of a wide emitter changing by less than a factor of 2 (above),
    more of it below render scale 1 (16% / 22% of the swing for the 10 Hz
    flicker at 0.67 / 0.5), and any source at an exposure where the display
    is saturated.
- **Bright content with no motion vectors** (particles, glass, flowing
  water) under a still camera leaves no glow behind: on `taa-transparent`
  with bloom on, the frames differ from `CurrentFrame`'s by 0.08 on average
  (p99 1).
- **Cost**: +0.09 ms a frame at 1536x864 and +0.31 ms at 3024x1964 on a
  scene that is bright all over, +0.03 to +0.05 / +0.11 ms on a dark one; four
  half-size `rgba16float` textures (8 bytes per output pixel), released
  after 120 frames with bloom off. Nothing with TAA off or another source
  selected. With no AA, MSAA and SMAA, and with TAA without bloom, frames
  are bit-identical to 0.46.11.
- If the new shader does not build on a device, a warning is logged and
  bloom runs as with `CurrentFrame`; `set_anti_aliasing` does not fail.
- `Resolved` was described as "a steady but dimmer glow (12-25%)".
  Measured as the glow above the floor, a 1-px line keeps 16% of its halo
  at 1536x864 and 51% at 3024x1964, and at 3024x1964 that halo is less
  steady than `CurrentFrame`'s. It stays for a transparent-pipeline HUD
  that must bloom.

## Fixed

- **Bloom at its default parameters was on and invisible.** The bloom
  uniform's first upload was skipped when the configuration equalled the
  values its CPU copy is seeded with (threshold 1, knee 0.5, intensity 1,
  scatter 1), so the GPU buffer stayed zeroed and the result was multiplied
  by an intensity of 0. In every AA mode. A scene that sets any of the four
  to another value was not affected. A scene that turns bloom on and leaves
  them alone now blooms.
- **Haze at the default atmosphere** had the same defect in the same code
  (the atmosphere uniform's first upload was skipped when the configuration
  equalled its seed: the default `Atmosphere` with the default froxel
  range). Found by reading the code, not seen on a GPU here. The SSR and volumetric uniforms had the same shape and are
  guarded the same way. All four now upload on their first write, and a
  failed upload is tried again on the next frame instead of being taken as
  done.

## What to do

- **An app that builds its `TaaConfig` in code** (`TaaConfig::native()`,
  `preset`, `default()`) gets the new default with no change.
- **A scene, bundle or editor project saved with TAA on carries the old
  default explicitly.** The scene format writes every field of
  `[post_process.anti_aliasing.taa]`, so each such file from 0.46 has
  `bloom_source = "current_frame"`, whether or not anyone chose it, and
  keeps it. In a `scene.toml`, delete the line or write `"stabilized"`; in
  the editor, set "TAA bloom source" to "Stabilized (HDR)" and save. (Files
  with no TAA block, which is every bundled test scene and every scene
  saved with MSAA, SMAA or no AA, are not affected.)
- An app that raised its bloom threshold or dulled its materials to hide
  the shimmer can try its original values again.
- **A scene that has bloom on at the default parameters (threshold 1, knee
  0.5, intensity 1, scatter 1) will now visibly bloom, in every
  anti-aliasing mode.** It rendered without bloom before (see Fixed). The
  same for haze at the default atmosphere. If the look without them was the
  intended one, turn bloom (or the haze) off in the scene.
- Code that matched on `TaaBloomSource`, `TaaDisocclusion` or `TaaDofOrder`
  to build scene settings can call
  `awsm_renderer_scene_loader::anti_aliasing_to_scene` (or
  `taa_settings_from_renderer`) instead and not name the variants at all.

## API additions

- `awsm_renderer::taa::TaaBloomSource::Stabilized` (the default).
- `awsm_renderer_scene::TaaBloomSourceSetting::Stabilized` (the default;
  `"stabilized"`), `NamedOption`.
- `awsm_renderer_scene_loader::{taa_settings_from_renderer,
  anti_aliasing_to_scene}`: a renderer configuration as scene settings, the
  inverse of `taa_settings_to_renderer`.
- MCP `set_anti_aliasing`: `taa_bloom_source: "stabilized"`. Editor: "TAA
  bloom source" has "Stabilized (HDR)".

## Breaking

- `TaaBloomSource`, `TaaDisocclusion` and `TaaDofOrder` are
  `#[non_exhaustive]`: a `match` on one from another crate needs a `_` arm.
  (This release adds a variant to the first; the attribute keeps the next
  one from breaking anything.)
- `TaaBloomSourceSetting` has a third variant and
  `TaaBloomSourceSetting::ALL` three entries. The new variant is last, so
  the indices the editor's binary project format stores are unchanged.
- `BloomParams::write` and `BloomBindGroups::recreate` (renderer internals
  that happen to be `pub`) take one more argument.

## Behaviour notes

- **A scene file with an anti-aliasing option this version does not know
  loads.** An unknown `bloom_source`, `disocclusion` or `dof_order` name in
  a `scene.toml` (a file written by a newer version) is read as the default
  and logged as a warning; it was a parse error. A value of the wrong type
  is still an error.
- Under TAA with `Stabilized`, bloom is recorded before the HUD is drawn
  into the resolved image instead of after (it does not read that image for
  colour; a transparent-pipeline HUD does not bloom with this source, as
  with `CurrentFrame`).

## Known limits

`docs/TAA.md` §6. For bloom under TAA: above 0.75 px of motion a frame the
glow of a source thinner than a pixel changes from frame to frame as with
`CurrentFrame`; a thin source that is removed leaves up to 17% of its glow
fading over 4 to 8 frames; a source that carries less than about a fifth of
the light under a footprint fades over 8 frames when switched off; a thin
source in front of a background that is itself above the bloom threshold,
and one far thinner than a render pixel over a moving background below
render scale 1, get no benefit; not yet checked in Dreidel Derby.
