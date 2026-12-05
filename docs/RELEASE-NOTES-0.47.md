# Release notes 0.47

## 0.47.0

0.47 is a minor version because it changes source compatibility: three
enums became `#[non_exhaustive]` and one gained a variant (see Breaking).
What it changes on screen is bloom under TAA.

**Status of the numbers.** The GPU measurements below were taken with the
first version of the new prefilter. A review found cases it got wrong, and
it was rewritten; the rewrite is covered by a CPU mirror of its logic
(`docs/TAA.md` §3.14) and is still to be measured on the GPU (§7.8 lists
what). Do not release before that.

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
    at the scene's exposure, so a change between two bright levels counts
    like one between two dim ones; when a hit is 4 times brighter or dimmer
    than the texel's recent ones; and after a jitter cycle of misses.
- **A removed source's glow is gone within 12 frames at native scale** (20
  below it) in the worst case, a source the resolved image cannot show at
  all; in one frame otherwise.
- First version, measured on `bloom-post@thinstill` (a 1-px line and a 2-px
  glint at 50x white, camera still), frame-to-frame change inside the halo,
  0-255: at 1536x864 mean 1.49, p99 7 → mean 0.19, p99 1; at 3024x1964
  mean 0.77, p99 3 → mean 0.13, p99 1, with the halo's energy the
  reference's as before (99.6-100.0%). The harness's dark arena
  (`ssr-arena`), whole frame at 960x720: 0.526, p99 6 → 0.233, p99 4. Cost
  on an M1 Max: +0.05 ms a frame at 1536x864, +0.25 ms at 3024x1964. The
  rewrite reads and writes two more half-size textures and is not yet
  timed.
- In motion it is the old behaviour: a texel that holds a moving source
  keeps less of its history from 0.15 px a frame and none from 0.75.
- Memory: four half-size `rgba16float` textures (8 bytes per output pixel)
  while bloom is on and TAA is on with this source; released after 120
  frames with bloom off. Nothing with TAA off or another source selected.
  With no AA, MSAA and SMAA, and with TAA without bloom, frames are
  bit-identical to 0.46.11 (first version; to be checked again).
- If the new shader does not build on a device, a warning is logged and
  bloom runs as with `CurrentFrame`; `set_anti_aliasing` does not fail.
- `Resolved` was described as "a steady but dimmer glow (12-25%)".
  Measured as the glow above the floor, a 1-px line keeps 16% of its halo
  at 1536x864 and 51% at 3024x1964, and at 3024x1964 that halo is less
  steady than `CurrentFrame`'s. It stays for a transparent-pipeline HUD
  that must bloom.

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
`CurrentFrame`; a source thinner than a pixel that dims while the resolved
image shows no change keeps its old glow for up to 12 frames (20 below
native scale); a thin source in front of a moving background that is itself
above the bloom threshold loses the benefit; not yet checked in Dreidel
Derby.
