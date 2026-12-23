# TAA and temporal upscaling

Temporal anti-aliasing (TAA) jitters the camera by a fraction of a pixel each
frame and blends this frame with the reprojected result of earlier frames.
Below a render scale of 1 the same pass upscales: the scene is rendered
smaller and the resolve rebuilds the output resolution from several frames of
samples.

This document is the reference: when to use which anti-aliasing mode, the
API, how the resolve works, what an app has to do, the known limits, and what
was measured. The original design and phase plan are in git history
(`57a3ef94:docs/plans/taa-upscaling/`). The gates, the reasoning behind each
default, what was tried and rejected, and the remaining work are in
[`docs/plans/taa-final-round/`](plans/taa-final-round/README.md) until that
round ships.

## Contents

1. [Choosing a mode](#1-choosing-a-mode)
2. [API](#2-api)
3. [How it works](#3-how-it-works)
4. [The ghosting rules](#4-the-ghosting-rules)
5. [What an app must do](#5-what-an-app-must-do)
6. [Known limits](#6-known-limits)
7. [Measured](#7-measured)

## 1. Choosing a mode

`AntiAliasing` has three independent modes, plus the combination that existed
before TAA. The renderer default is MSAA 4x.

| Mode | Constructor | What it fixes | What it does not | Cost |
|---|---|---|---|---|
| None | `AntiAliasing::none()` | nothing | | none |
| MSAA 4x | `AntiAliasing::msaa4()` (the default) | geometric edges | shading and specular aliasing, sub-pixel detail between samples | +0.74 to +2.46 ms over no AA on the synthetic scenes, +4.1 ms in Dreidel Derby mid-round (1920x1435, §7.6) |
| SMAA | `AntiAliasing::smaa()` | geometric edges, as a post-process | sub-pixel detail, temporal shimmer | one post pass: +0.22 to +0.46 ms |
| MSAA + SMAA | `AntiAliasing { smaa: true, ..AntiAliasing::msaa4() }` | as MSAA; SMAA on top adds little | | both |
| TAA native | `AntiAliasing::taa(TaaConfig::native())` | geometric edges, shading and specular aliasing, sub-pixel detail, thin geometry | trails on things without motion vectors (§6); one frame of aliasing at every revealed pixel | +1.68 to +2.08 ms over no AA on the synthetic scenes (resolve 1.53-1.83 ms), +1.5 ms in Dreidel Derby mid-round |
| TAA Quality | `TaaConfig::preset(TaaPreset::Quality)`, scale 0.67 | as native, at 45% of the pixels shaded | 4.3% of isolated sub-render-pixel features lost in a still image; softer thin detail; opaque-path HUD soft | +0.29 to +0.76 ms against no AA (sharpening off; RCAS adds 0.17-0.20 ms); Dreidel Derby mid-round 7.30 ms against 10.74 with no AA (unpaced, §7.6) |
| TAA Balanced | `TaaPreset::Balanced`, scale 0.58 | as Quality, at 34% of the pixels | 7.3% of isolated sub-render-pixel features lost | not measured |
| TAA Performance | `TaaPreset::Performance`, scale 0.5 | as Quality, at 25% of the pixels | 14.5% of isolated sub-render-pixel features lost; softer than 0.67 | −0.36 to +0.54 ms against no AA; Dreidel Derby mid-round 6.16 ms (unpaced) |

Measured image error against the reference (§7.1, display-linear;
`taa-thin`, converged, mean absolute error in 0-255 display units, lower is
better):

| | native | 0.67 | 0.58 | 0.5 |
|---|--:|--:|--:|--:|
| TAA | 0.560 | 1.254 | 1.783 | 2.679 |
| MSAA 4x | 5.525 | | | |
| SMAA | 5.268 | | | |
| None | 6.274 | | | |

The same measurement in the real game (Dreidel Derby at 1920x1435, a frozen
frame, final defaults; the 0.67 mid-round figure predates `bloom_source`; §7.7):

| | Title screen | Mid-round |
|---|--:|--:|
| TAA native | 0.311 | 0.337 |
| TAA 0.67 | 1.351 | 0.855 |
| MSAA 4x | 1.322 | 1.918 |
| SMAA | 1.127 | 1.750 |
| None | 1.172 | 2.014 |

So, in short:

- **TAA native** is the best still image by a wide margin (about 10x lower
  error than MSAA on `taa-thin`) and fixes the aliasing MSAA cannot reach. It trails
  on content without a correct motion vector (particles, transparents, a
  moving silhouette's first uncovered pixels); §6.
- **Quality (0.67)** is still far better than native MSAA on the gate scene
  (1.254 against 5.525) while shading 45% of the pixels. It is the preset to use
  when frame time matters.
- **Performance (0.5)** is still below native MSAA on fine detail (2.679
  against 5.525) but loses 14.5% of isolated sub-pixel features and is above
  MSAA on `taa-orbit` (3.555 against 3.184). Use it when frame time decides.
- **Balanced (0.58)** sits between the two: below native MSAA on `taa-thin`
  (1.783 against 5.525), `taa-orbit` (2.637 against 3.184) and `taa-reveal`
  (0.667 against 1.770); 7.3% of isolated sub-pixel features lost. Its frame
  cost was not measured.

### Should TAA be the default?

The facts, as measured (§7):

- **Quality against MSAA 4x.** TAA native has the lower error on `taa-thin`
  (0.560 against 5.525), in Dreidel Derby (title 0.311 against 1.322, mid-round 0.337
  against 1.918, in motion 0.69-0.80 against 1.92-1.94; §7.7) and on 9 of the 10 other converged test scenes. It
  is level on `taa-skin` (0.174 against 0.173).
- **Cost against MSAA 4x.** TAA native is cheaper on two of the four synthetic
  scenes (`instancing-stress` −0.72 ms, `taa-thin` −0.45 ms) and in Dreidel
  Derby (mid-round −1.9 ms, title −3.1 ms; §7.6), and dearer on the other
  two (`kitchen-sink` +0.71 ms, `ssr` +1.03 ms). TAA 0.67 is cheaper than MSAA
  everywhere it was measured (−0.10 to −2.24 ms on the synthetic scenes,
  −6.9 ms in Dreidel Derby mid-round, unpaced).
- **Gates.** Not every verification gate is met: the trail mean on the two
  `taa-motion` frames where even the oracle is above it, the trail maximum
  (as written, and on a few frames as restated), the transparent trails as
  written, the resolve and native-frame cost targets
  (`docs/plans/taa-final-round/verification.md`, Results). The cost targets
  were later replaced by "cheaper than MSAA 4x in Dreidel Derby", which is
  met; the trail gates that no one-sample method can reach were restated
  against the oracle and MSAA (verification.md).

In 0.46 the default stays MSAA 4x: the bloom pulse in still images (§6) had
not been judged by eye (`bloom_source: Stabilized` has since removed it,
§3.14), and the default flip belongs with the final round
(`docs/plans/taa-final-round/`). The recommendation is TAA native as the
default for new scenes, with files that have no AA block keeping MSAA 4x.

TAA needs no particular device feature: devices that cannot take the fifth
geometry target get motion vectors from the prep pass instead (§3.10). If a
TAA pipeline fails to compile on a device, the renderer switches to MSAA 4x
once and says why (`taa_fallback_reason`, §2.9).

### Choosing the TAA options

Each option below fixes one kind of ghost, and each costs nothing when it is
off (a level not selected compiles, allocates, copies and binds nothing; a
tuning value at 0 is a uniform branch). Ghost counts are from
`?mode=ghost-track` (`examples/taa-tests`): a pixel-frame where TAA kept
history (alpha < 0.99) and is more than 16 display units worse than both no
AA and the oracle (MSAA where it moves), counted in the trail band a moving
object leaves and in the still parts of the frame; events are such pixels
followed along their motion. Costs are repeat-N GPU time at 1920x1435 on the
M1, `kitchen-sink` / `taa-thin`. Evidence crops are in `docs/taa/` (panels:
TAA | MSAA 4x | oracle | reference | class map, red = ghost).

| Option | Default | What it fixes | Evidence | Cost when on |
|---|---|---|---|---|
| `disocclusion: Depth` | | reveals where the uncovered surface is farther than what covered it | | resolve 1.23 / 1.30 ms; previous depth 4 B/px |
| `disocclusion: DepthAndMotion` | | + the contact line under an object moving over a static surface, where the two depths touch | | +0.24 / +0.34 ms over `Depth`; previous vectors 4 B/px |
| `disocclusion: DepthMotionAndId` | **on** | + contact lines on moving surfaces and between two objects (limbs crossing, a character on a moving platform); a revealed pixel's new history from its own object only. together with the two rows below and the history-length rule (§3.5 step 7), `taa-motion` trail ghosts 300 → 24 pixel-frames and events longer than one frame 36 → 1 against round 2; `prefab-skinned-morph` / `anim-skinned` trail events longer than one frame 1 → 0, moving-object ghosts 799 → 597 / 139 → 98 against `DepthAndMotion` | `skin-legs-k18-before-after.png`, `skin-morph-k91-before-after.png` (round 2 → round 3) | +0.07 / +0.18 ms over `DepthAndMotion`; previous visibility 8 B/px and its copy |
| `motion_edge_speed` 0.5 | **on** (2.0 before) | slow silhouettes kept part of their history and ghosted for 15-45 frames | | none (a uniform) |
| `reactive_particles` 1.0 | **on** | particle sprites' soft skirts kept a stale colour for up to 32 frames | | none: the reactive value was already written |
| `reactive_lines` 1.0 | off (0.3) | the faint double behind an animated line (lines have no vectors): `taa-transparent` moving-region ghost pixel-frames 184,562 → 15,633 | `lines-k123-before-after.png` (0.3 → 1.0), `leftover-transp-k123.png` | no GPU time; still lines alias: `taa-transparent` still-image flicker 0.291 → 0.372, p99 3 → 4 (fails 05's p99 < 4), hence off by default |
| `edge_release` 1.0 | off (0) | the one stale-history event left at the default: a resting edge released by a sub-pixel move (`taa-motion` k211, 1 px for 4 frames); `taa-motion` trail ghosts 24 → 7, events longer than one frame 1 → 0 | `k211-edge-release.png` | resolve +0.07 / +0.23 ms; still-image flicker `taa-thin` 0.301 → 0.323, `instancing-stress` 0.105 → 0.151 (both still pass, p99 unchanged) |
| `reactive_new_objects` 1.0 | **on** | an opaque new object's silhouette fading in over what was behind it: a mesh inserted or shown again holds the background's history on its rim (no test fires when something nearer appears, and the clip keeps it there because both colours are in the box), as a Dreidel Derby coin did for about 16 frames (pass C). `taa-motion@popin` (the cube appears, still, over the checker floor): pixels more than 16 off the reference 3 frames after the pop 4,817 → 63 (17 frames after: 1,654 → 57), still-area ghost events longer than one frame 135 of 177 (longest 8 frames) → 0, still-area error 0.303 → 0.183 (MSAA 2.021) | `newobj-popin-before-after.png` | two 4-byte meta patches per new mesh (set, then cleared) and one seed draw on such frames: 2,000 meshes shown at once (`?mode=newobj-cost&clones=2000`, `kitchen-sink`, `isaac-robots`) cost no measurable CPU or GPU time at the 0.1 ms timer resolution; with nothing new, frame and resolve time are unchanged (A B × 3: resolve 1.53-1.54 / 1.55 ms `kitchen-sink`, 1.82-1.83 both `taa-thin`); the new object shows one frame without AA; nothing at all on frames where nothing appears |
| `bloom_source: Stabilized` (`TaaConfig`) | **on** (`CurrentFrame` before) | the shimmer of bloom in a still image: under TAA a bright source thinner than a pixel (a thin emissive line, a glint, a specular edge) is in this frame's jittered render on some phases and not on others, so the glow built from that render changes every frame, and on a dark scene that is most of the image's flicker. Bloom's prefilter now keeps a running average per texel: a texel that holds a source takes last frame's result along that source's vector, one the jitter missed keeps its own, and either is dropped where the resolved image or the level of the hits says something changed (§3.14). `bloom-post@thinstill`, frame-to-frame change inside the halo ring of a 1-px line / a 2-px glint at HDR 50 (0-255): 1536x864 mean 1.49 p99 7 / 1.45 p99 7 → 0.18 p99 1 / 0.35 p99 2; 3024x1964 0.77 p99 3 / 0.63 p99 4 → 0.13 p99 1 / 0.10 p99 1; halo energy against the reference 99.7-100.0% (unchanged). Sources well under a pixel, still, over a floor moving 2 px a frame (`@thinback`): halo 103% (lowest frame 101%; `CurrentFrame` 102%, lowest 83%), change 1.88 p99 30 → 0.28 p99 3. Flicker gate at 960x720: `bloom-post@thinstill` 0.086 p99 2 → 0.017 p99 1, `ssr-arena` (a dark arena) 0.526 p99 6 → 0.232 p99 4. A source switched on has its whole glow on that frame; a bright source changing level, at any exposure, is followed on that frame; a thin one switched off leaves 14% of its glow fading over 4 frames at 1536x864 (1% at 3024x1964; 8 frames below render scale 1). Above 0.75 px of motion a frame the result is `CurrentFrame`'s (§7.8) | | GPU frame +0.08 ms at 1536x864 and +0.32 ms at 3024x1964 on a bright scene, +0.05 / +0.11 ms on a dark one (M1 Max, §7.8). Four half-size rgba16float textures (8 B per output pixel together). Nothing while TAA is off or another source is selected; with bloom off no dispatch, and the textures are released after 120 frames |
| `bloom_source: CurrentFrame` (`TaaConfig`) | off (the default before `Stabilized`; `Resolved` before that) | thin and small very bright sources (rims, glints, thin emissive lines) losing their bloom glow: the resolve averages in display space, which leaves such a source near white whatever its HDR value (a 1-pixel feature at 50x white reconstructs to about 0.75), so bloom read from the resolved image finds little to spread. Bloom now reads this frame's HDR render, as with no AA or MSAA. `bloom-post@thinstill`, halo around a 1-px line at HDR 50: resolved 0.3156, this frame 0.4194, reference 0.4196 (display-linear); around a 2-px glint at HDR 50: 0.2897 / 0.3318 / 0.3300. Large emitters (`bloom-post`) lost about 1.3% | `bloom-thin-source-still-k48.png` | none (same pass, another source; frame time equal or about 0.1 ms lower on `bloom-post`, equal on `kitchen-sink`). Whole-frame converged error on `bloom-post@thinstill`: 1.676 → 0.087 native, 1.686 → 0.099 at 0.67, 1.705 → 0.223 at 0.5 (MSAA 0.840, no AA 0.103). In a still image the halo of a source smaller than a pixel pulses with the 8-frame jitter cycle: frame-to-frame change inside its halo mean 1.6-3.4, p99 8-14 (0-255), the halo's brightness swinging 0.6% (1-px line) to 4.5% (2-px glint); whole-frame flicker passes (`bloom-post@thinstill` 0.086 p99 2 native, 0.114 p99 3 at 0.67, 0.161 p99 4 at 0.5). `Resolved` keeps a much dimmer halo, steady only at low resolution (§7.8) |
| `dof_order: BeforeResolve` (`TaaConfig`) | **on** (`AfterResolve` before) | depth of field blurring the resolved image. The resolve has already averaged small bright sources in display space, so their out-of-focus discs came out dimmer and narrower than without TAA (Dreidel Derby's title menorah: 18-20% less local highlight energy, 7-9% over a 128-pixel window around each cup); and the CoC, read through a 2x2 depth footprint that moves with the jitter (`load_depth_post`), changed every frame at depth edges with nothing after it to average the change, so slight defocus flickered. DoF now runs on this frame's HDR render before the resolve, the order Unreal and FidelityFX use with upscaling ("They all plug into the post-processing chain in the same location — between Depth of Field and Motion Blur", Epic, *Temporal Upscalers in Unreal Engine*; "When using Depth of Field with render upscaling, DoF should be applied at render resolution, i.e. before upscaling", AMD, *FidelityFX Depth of Field*; §3.12). Dreidel Derby title, native, fixed jitter phase: whole-frame error 0.717 → 0.311 (0.309 before the pass's store was rounded), menorah 2.48 → 0.85 (MSAA 3.12), highlight energy on three cups against the reference 91 / 93 / 98% → 100 / 101 / 100%, frozen flicker 0.255 p99 4 → 0.199 p99 3 (menorah tile 1.11 p99 16 → 0.79 p99 9), stale pixel-frames in an orbit 11,487 → 2,067 (events of 2+ frames 66 → 18, longest 8 → 5); mid-round unchanged (nothing defocused). `bloom-post@thin@dofstill` (bokeh about 12 px), disc energy: 1-px line at HDR 50 95.5 → 98.9%, 2-px glint 92.7 → 100.8%, sub-pixel glint at HDR 5 74.8 → 97.3%; `taa-thin@dofslight` (CoC 1-2 px) flicker 0.391 p99 6 (fails) → 0.198 p99 1; a defocused foreground over a sharp background (`taa-reveal@dofnear`, `taa-orbit@dofnear`): ghost events longer than one frame 223 / 533 → 0 / 1 in the trail band, 1,031 / 1,590 → 0 / 0 elsewhere (longest 59 → 2 frames). At 0.67 it is a trade: energy (Dreidel cups 96 / 93 / 97% → 105 / 101 / 100%), flicker (0.310 p99 5 → 0.248 p99 4) and cost win, whole-frame error is about 3% higher (title 1.307 → 1.351; the blur is computed at render resolution) | `dof-order-title-menorah.png` (TAA after \| TAA before \| MSAA \| reference), `dof-still-bokeh-k40.png` | cheaper, the blur runs in a pass of its own at render size: GPU frame `kitchen-sink@dof` 17.5 → 14.5 ms native, 16.3 → 8.0 ms at 0.67; Dreidel Derby title 16.18 → 16.32 ms native, 10.84 → 9.24 ms at 0.67 (mid-round equal). One render-size rgba16f target while DoF is on; nothing with DoF off |
| `max_history_moving` 1.0 | **on** (2.0 before) | softness in motion: moving-region error `taa-motion` 2.52 → 2.20, `taa-orbit` 1.20 → 1.06; frame-to-frame change of the error on the `taa-orbit` strafe 1.21 → 1.06 (MSAA 4.00); pan worst mean 1.01 → 0.86 (2.50 → 2.33 at 0.67) | `max-history-moving-orbit-k70-before-after.png` | none (a uniform); still-image flicker unchanged |

**Recommended configurations.**

| Content | AA | `disocclusion` | Tuning |
|---|---|---|---|
| Games and scenes with objects moving over other objects (the default) | TAA native | `DepthMotionAndId` | defaults |
| The same when frame time decides | TAA Quality (0.67), §2.3 | `DepthMotionAndId` | defaults |
| Camera-only motion (walkthroughs, a static world): no object moves over another, so the id test finds nothing | TAA native or Quality | `DepthAndMotion` (saves 0.07-0.18 ms) | defaults |
| Apps that animate lines (gizmos, debug draw that moves) | TAA | default | `reactive_lines: 1.0` |
| A zero-ghost requirement that accepts a little more shimmer on thin wires and small instances | TAA | `DepthMotionAndId` (required) | `edge_release: 1.0` |
| Depth of field (any of the above) | TAA, any scale | default | defaults (`dof_order: BeforeResolve`; `AfterResolve` only to have a transparent-pipeline HUD blurred with the scene, as without TAA, §6) |
| Only geometric edges matter and the content has no thin or specular detail | MSAA 4x | | |

Particle meshes an app builds itself must be flagged (§5).

## 2. API

### 2.1 Turning it on

```rust
use awsm_renderer::anti_alias::AntiAliasing;
use awsm_renderer::taa::{TaaConfig, TaaPreset};

renderer
    .set_anti_aliasing(AntiAliasing::taa(TaaConfig::preset(TaaPreset::Quality)))
    .await?;
renderer.commit_load(|_| {}).await?;
```

`AntiAliasing` has a field `taa: Option<TaaConfig>`. `Some` requires
`msaa_sample_count: None` and `smaa: false`: `AntiAliasing::validate` rejects
the combination (`TaaCombinedWithOtherAa`) rather than picking one. The
builder takes the same value (`with_anti_aliasing`).

Switching into or out of TAA is structural like any AA change: pipelines
recompile at the next `commit_load`, and the history is reset. A change
*inside* `TaaConfig` (render scale, sharpening, tuning) takes a light path:
no pipeline or texture rebuild and no history reset. Sharpening on or off
builds or drops only the sharpening pass.

Supersampling and TAA are exclusive: under TAA, `set_render_scale` with any
value other than 1 is rejected, and turning TAA on while a supersampling scale
is set is rejected too (both `TaaCombinedWithOtherAa`). Under TAA the render
scale is `TaaConfig::render_scale`.

### 2.2 `TaaConfig`

| Field | Default | Meaning |
|---|--:|---|
| `render_scale` | 1.0 | Render size / output size, `0.5..=1.0`. Quantised to 0.01 (`RENDER_SCALE_STEP`); NaN becomes 1.0. |
| `sharpen` | 0.0 | RCAS strength after the resolve, `0..=1`. 0 = no pass. |
| `bloom_source` | `Stabilized` | `TaaBloomSource`: what bloom reads under TAA. `Stabilized`, this frame's HDR render (render size, jittered) with its prefilter blended over time where the image holds still: thin and small very bright sources keep their glow and it does not shimmer in a still image (§3.14). `CurrentFrame`, the same without the blend (the glow of a source thinner than a pixel changes with every jitter phase). `Resolved`, the resolved image: such sources lose most of their glow (§1, §6, §7.8). Live: bloom's prefilter rebinds; switching to or from `Stabilized` builds or drops its one pipeline and four textures (awaited in `set_anti_aliasing`), nothing else recompiles. `#[non_exhaustive]`, as are `TaaDisocclusion` and `TaaDofOrder`. |
| `dof_order` | `BeforeResolve` | `TaaDofOrder`: where depth of field runs while DoF is on. `BeforeResolve`, on this frame's HDR render at render size, before the resolve, which then accumulates the blurred image: out-of-focus bright sources keep their energy, slight defocus is steadier, and it is cheaper; `AfterResolve`, on the resolved image at output size (as with no AA) (§1, §3.12, §6). With DoF on a change recompiles the effects pass and builds or drops the pre-resolve pass (no history reset); with DoF off it changes nothing. |
| `disocclusion` | `DepthMotionAndId` | `TaaDisocclusion`: which tests drop a pixel's history: `Depth`, `DepthAndMotion` (adds last frame's motion vectors), `DepthMotionAndId` (adds last frame's object id). Structural: a change rebuilds the TAA pass and restarts history. A level that is off allocates and binds nothing. |
| `tuning` | `TaaTuning::default()` | The resolve's tuning, §2.4. |

`TaaConfig::native()`, `TaaConfig::preset(p)`, `matching_preset()`,
`clamped_render_scale()`, `upscales()`. `MIN_RENDER_SCALE` is 0.5.

**`TaaDisocclusion`.** Each level adds to the one before; a level that is
not selected compiles, allocates, copies and binds nothing of its own
(pinned by `taa_resolve_shader_validates` over all levels). Resolve cost by
repeat-N at 1920x1435 (`kitchen-sink` / `taa-thin`), and what each level
fixes (ghost counts as in §1, "Choosing the TAA options"):

| Level | Keeps from last frame | Resolve | Fixes |
|---|---|--:|---|
| `Depth` | depth (4 B/px) | 1.23 / 1.30 ms | reveals where the uncovered surface is farther than what covered it |
| `DepthAndMotion` | + motion vectors (4 B/px; 8 on the fallback path) | 1.47 / 1.64 ms | + the contact line under an object moving over a static surface (the two depths touch there): missed first-frame ring pixels on `taa-motion` 7,548 → 1,791 |
| `DepthMotionAndId` (default) | + the visibility target's mesh id (8 B/px) | 1.54 / 1.83 ms | + the contact line on a moving surface and wherever two objects touch in depth; a revealed pixel's new history starts from its own object only (§3.5). `taa-motion` trail-band ghost pixel-frames 300 → 24, events longer than one frame 36 → 1 (with §2.4's `motion_edge_speed`) |

Recommended: `DepthMotionAndId` everywhere. The cheaper levels are for a
device or scene where 0.1-0.2 ms matters more than contact-line ghosts (a
camera-only scene gains nothing from the id test; one with objects moving
over others does).

### 2.3 `TaaPreset`

| Preset | Render scale | Pixels shaded | Sharpen |
|---|--:|--:|--:|
| `Native` | 1.0 | 100% | 0 |
| `Quality` | 0.67 | 45% | 0.25 |
| `Balanced` | 0.58 | 34% | 0.25 |
| `Performance` | 0.5 | 25% | 0.25 |

The presets are exact 0.01 steps. Native does not sharpen: a native resolve
that needed sharpening would be blurring, which is a bug. The 0.25 for the
upscaling presets comes from a sweep (§7.5).

### 2.4 `TaaTuning`

Every field is a uniform of the resolve: changing one never recompiles and
never resets the history. `Default` is the shipped tuning. Speeds are in
output pixels per frame.

| Field | Shipped | What it does | Raise it | Lower it |
|---|--:|---|---|---|
| `gamma_still` | 1.25 | Variance-clip box half-width (standard deviations) for a still pixel. Widened automatically when upscaling (§3.7). | Less flicker on still detail, more history survives (ghosting risk) | Tighter, more shimmer on thin and specular detail |
| `gamma_moving` | 0.75 | The same for a moving pixel | Longer trails | Shorter trails, more flicker under motion |
| `gamma_moving_speed` | 2.0 | Speed at which the box has narrowed from still to moving | Slow motion keeps the still box longer | Narrows sooner |
| `disocclusion_threshold` | 0.05 | Relative depth slack of the disocclusion test | Misses more reveals (ghosts) | More false reveals (one frame of aliasing each, flicker) |
| `max_history_native` | 16 | History-length cap at native resolution (frames) | Smoother still image, slower to forget | Noisier still image |
| `max_history_upscaling` | 64 | Upper bound of the upscaling cap (the cap itself is `max_history_native` times the pixel ratio: 35.6 at 0.67, 64 at 0.5) | | Caps the upscaled history shorter; 0.5 flickers more |
| `motion_alpha` | 0.2 | Minimum current-frame weight at `motion_alpha_speed` (ramps from 0) | Sharper and noisier under motion | Softer under motion |
| `motion_alpha_speed` | 8.0 | The speed at which `motion_alpha` is reached | | |
| `max_history_moving` | 1.0 | History cap for a pixel moving at `max_history_moving_speed` or faster (2.0 before round 3; 1.0 is closer to the reference in motion and steadier frame to frame, §1 "Choosing the TAA options") | Smoother motion, softer, slower to sharpen after stopping | Sharpens again faster after motion stops |
| `max_history_moving_speed` | 1.0 | The speed at which the cap reaches `max_history_moving` | | |
| `motion_edge_alpha` | 1.0 | Minimum current-frame weight on a motion boundary (3x3 with surfaces moving differently) | | Smoother moving silhouettes on rigid objects, more trail on them; ghosts on skinned and deforming edges (below) |
| `motion_edge_speed` | 0.5 | The relative speed at which `motion_edge_alpha` is reached (2.0 before round 3: slow silhouettes kept part of their history and ghosted for 15-45 frames) | Slow silhouettes keep more history (ghosting risk) | Even slow edges show only this frame |
| `clip_alpha` | 1.0 | Current-frame weight per unit of clip amount, and the share of the history's length a clip takes (`n_next *= 1 − clip_alpha · clip_amount`). The clip amount is relative to the box, which on a flat surface sits at its floor, so any small shading change (a turning object's highlight) reads as a full clip: at 1.0 a moving flat surface never keeps more than one frame. Was the constant `CLIP_ALPHA` | | ~0.3 lets moving, turning surfaces accumulate (more lag on a real colour change) |
| `reject_soften` | 0.0 (off) | How far a pixel whose history is (mostly) rejected DISPLAYS a softer reconstruction of the current frame (same 3x3 taps, kernel exponent × 0.4, about 1.6x as wide), eased in from alpha 0.5 to 1; the history stores the sharp one. When upscaling, a rejected pixel otherwise shows the sharp kernel's near-nearest-neighbour upsample: 1.5-px blocks that crawl with the jitter on every moving silhouette | | 1.0: soft, stable edges where history is rejected (cost ~0.05 ms at 3024x1720) |
| `motion_ring_alpha` | 1.0 (off) | Current-frame weight of a RING pixel whose own surface was covered last frame (§3.5 steps 5 and 7). The ring is the one-pixel band around a moving silhouette on the side of what is behind it: the pixel shows the surface behind, beside a nearer surface moving relative to it, and fetches its history with that nearer surface's vector, i.e. the silhouette's accumulated coverage. At 1.0 the own-surface tests (depth footprint, object id) reject it; the footprint beside an edge holds the nearer surface in about half of the jitter phases, so the outer half of every moving outline is one sample on most frames, whatever the other tuning | | Below 1 the pixel keeps the silhouette's history (0 leaves its weight to `motion_edge_alpha`): smooth moving outlines. Risk: a one-pixel fringe of the nearer surface's colour on the far side of the edge, bounded by the variance clip; a pixel the silhouette has left is out of the ring and tested as before |
| `reactive_transparent` | 0.3 | Reactive value per unit of alpha written by transparent surfaces (glass, water; not particles or lines) | Fewer trails behind transparents, more shimmer on still glass and water | More trail, steadier glass |
| `reactive_particles` | 1.0 | Reactive value on every pixel a particle mesh covers, whatever the sprite's alpha (meshes flagged by `set_mesh_taa_particles`; the scene loader flags every emitter). Nothing reprojects a particle (§3.6) | | Particles and their soft skirts keep some history (trails behind them) |
| `reactive_lines` | 0.3 | Reactive value per unit of alpha written by lines (§3.6). Lines have no motion vectors | An app that animates lines raises it to 1.0: no faint double behind a moving line, but aliased line edges | Steadier still lines, longer double behind moving ones |
| `edge_release` | 0.0 (off) | `DepthMotionAndId` only: the current-frame weight of a pixel whose history came from a 2x2 that held an object now absent from its 3x3 (§3.5 step 5, "resting-edge release") | 1.0 removes the last measured trail ghost (a 1-px, 4-frame event on `taa-motion`), but raises still-image flicker where a thin wire or small instance was hit by one jitter phase's sample and by no current one (§6) | |
| `reactive_new_objects` | 1.0 | Reactive value on every pixel of an opaque mesh in its first rendered frame: inserted, or shown again with `set_mesh_hidden(false)` (§3.6). A discrete-LOD swap does not count; transparent meshes and instances appended to an existing instanced mesh are not covered (§6) | | Off (0): a new object's rim fades in over the background's history for about the history length |
| `reactive_material` | 0.2 | Reactive value of materials resolved `Reactive` (§2.6) | Less smearing of animated colour, more aliasing on those surfaces | More smearing |
| `reactive_ssr` | 0.0 | Extra reactivity from SSR reflectivity | For mirrors that trail under camera motion | |
| `mip_bias_extra` | 0.0 | Added to `log2(render_scale)` for the texture LOD bias | Blurrier textures | Sharper textures, more shimmer (−0.5 raised flicker p99 from 4 to 6 at 0.67) |

One value is a constant, not tuning: the reconstruction kernel's exponent
(`RECONSTRUCTION_SHARPNESS`, 2.29 per output pixel squared), which the
reference capture shares. Below scale 1 the resolve scales it to render
pixels (§3.7). (`CLIP_ALPHA`, 1.0, is now `TaaTuning::clip_alpha`'s default.)

**Moving silhouettes, and what tuning cannot do.** The defaults give up
history on every motion boundary (`motion_edge_alpha` 1 at 0.5 px/frame), and
the own-surface tests reject the ring pixels beside it (`motion_ring_alpha`
1), so a moving outline is one jittered sample per pixel: it steps, and the
steps crawl with the jitter. Keeping a short history there was measured on
2026-12-04 (`motion_edge_alpha` 0.25 at `motion_edge_speed` 4,
`motion_ring_alpha` 0.25; `?mode=motion-aa` at native, outline crawl,
defaults → those values, MSAA 4x in brackets):

| Scene | Defaults | 0.25 / 4 / 0.25 | (MSAA 4x) |
|---|---|---|---|
| `taa-motion`, 3.3 px/frame | 8.69 | 6.94 | 8.05 |
| `taa-motion`, 8.7 px/frame | 9.78 | 8.84 | 9.80 |
| `taa-thin` spin | 11.02 | 9.05 | 12.32 |
| thin-wire pan | 7.19 | 5.04 | 6.59 |
| `taa-reveal` | 7.28 | 6.35 | 4.67 |
| a spin at 18.8 rad/s | 7.99 | 9.10 | 8.56 |

Stop, cut and convergence gates were unchanged. It is NOT the default,
because `ghost-track` goes from 19/20 to 11/20: on skinned characters the
edge deforms, its history is not the edge's own coverage, and ghost events
last up to 51 frames (`taa-skin`; 17 on `anim-skinned`, 32 on
`prefab-skinned-morph`), the round-3 ghost again. `motion_edge_alpha` drives
the counts on the object and beside it, `motion_ring_alpha` the ones in the
trail band (`taa-reveal` 2 → 2573 pixel-frames); `motion_edge_speed` makes no
difference. An app whose moving objects are all rigid can set those three
values; one with skinned or deforming meshes should not.

Longer moving history (`max_history_moving` 8, `clip_alpha` 0.3,
`reject_soften` 1; tried in Dreidel Derby, 2026-12-03/04) is worse again as
a default: it doubles the error inside moving objects, smears a fast spin and
fails the stop and cut gates, for an outline no better at native than the
values above. The disocclusion tests stay on in every case: turning them off
(a huge `disocclusion_threshold`, `motion_edge_alpha` 0) is what trails.

No tuning adds samples. A small, fast object whose history is dropped is
drawn with what one frame holds: about one sample per pixel at native, fewer
when upscaling. Where such objects are what the player watches and the GPU
has time to spare, render more pixels (a canvas above the display's own
resolution on a ~1x display, scaled down by the browser): in Dreidel Derby a
100-pixel dreidel went from stair-stepped with broken sub-pixel inlays at
100% to clean at 140%, for 8.1 → 11.4 ms on an M1 Max in a 1536x864 window.
awsm-renderer-kit's Settings auto-tune that.

### 2.5 Render scale at runtime

```rust
renderer.set_taa_render_scale(0.58)?;   // errors without TAA, or on NaN
let scale = renderer.taa_render_scale(); // Option<f32>, quantised
```

This is the entry point for a resolution governor. Change this, never the
canvas size. It is light: no pipeline compile, no commit, no history reset.
Step it every few seconds at most, with hysteresis (separate thresholds for
lowering and raising, and a hold time after each step), never per frame: a
step is a one-frame hitch.

On the next frame, only if the quantised scale changed:

- **Rebuilt** at the new size: every render-size target (visibility,
  barycentrics, normals, derivatives, velocity, reactive, depth, opaque,
  transparent, composite, the prep and SSR targets, HUD depth) and the bind
  groups that view them, the HZB pyramid, the light-culling and froxel grids.
  The old textures are destroyed a few frames later, so memory briefly holds
  both sizes. Nothing compiles.
- **Kept**: the TAA history (output size; the previous depth and velocity
  are carried across), bloom and the effects targets, LOD and coverage LOD (measured in
  output pixels, so nothing pops), the jitter cycle (its phase count follows
  the new ratio).
- **Restarted**: SSR's temporal accumulation (re-converges in about ten
  frames) and the volumetric haze's froxel history.

Measured cost of a step (§7.4): the image error jumps by +1.03 on the
step-up frame and decays to +0.18 within 4 frames; a step down is better than
a constant 0.5 for about 6 frames.

### 2.6 Materials: `temporal`

`MaterialTemporal` says how TAA treats a material's colour over time:

| Value | Meaning |
|---|---|
| `Auto` (default) | `Reactive` for flipbooks, and through the scene loader for UV flow; `Stable` otherwise, including custom materials whose WGSL reads `frame_globals` and materials an animation clip drives (both were `Reactive` before 0.46.8: see below). |
| `Stable` | The colour is stable: accumulated normally. |
| `Reactive` | The colour changes over time: history is distrusted (`reactive_material`). |

- `AwsmRenderer::set_material_temporal(material_key, temporal)`
- `AwsmRenderer::set_custom_material_temporal(shader_id, temporal)` sets what
  `Auto` resolves to for every instance of a custom material.
- Scene files: `temporal = "stable" | "reactive"` on a material asset
  (`MaterialDef::temporal`) and on a custom material definition
  (`MaterialDefinition::temporal`); absent = auto.

No effect without TAA.

**Reactive is opt-in (0.46.8).** Before 0.46.8 a custom material that read
`frame_globals` for anything (a slow glow, a twinkle on one variant), or a
material an animation clip drove (a pulse that played now and then), was
`Reactive` under `Auto`: on every pixel of every mesh using it, all the
time, the resolve took at least `reactive_material` of the current frame,
and TAA barely anti-aliased those surfaces, moving or not, with nothing to
say so. In Dreidel Derby that was the dreidels' body shader and the board's
brass edge strip: the dreidels aliased while everything else was smooth.
Now `Auto` leaves them `Stable` and the variance clip follows the change;
a material whose colour changes faster than that (fast flicker, scrolling
noise) sets `temporal = "reactive"`. The reactive debug view shows what is
reactive.

### 2.7 Resets

| Call | When |
|---|---|
| `AwsmRenderer::reset_temporal_history()` | Camera cuts. Forgets all TAA history and restarts the jitter cycle. |
| `AwsmRenderer::reset_motion_history(transform_key)` | An object teleported: its subtree, instances and skins get zero motion this frame. Call it in the frame of the jump, after setting the new transform. |
| `Transforms::reset_history(transform_key)` | The same for one transform only (children not included). |
| `AwsmRenderer::reset_gpu_written_buffer_history(key)` | A simulation the app writes to a GPU-written buffer was restarted or jumped: the surfaces vertex hooks move from it get zero motion for one frame. |
| `Skins::reset_history`, morph `reset_history` | Lower-level, per skin and morph set (`reset_motion_history` calls these). |

All are free when TAA is off. The renderer resets the TAA history itself on
an AA-mode change, an output-size change, a perspective/orthographic flip,
scene load and teardown, entering or leaving the `FreezeJitter` view, and when
its camera-jump guard fires (rotation over 30°, or translation over 20% of the
distance to the scene bounds, in one frame). The guard is a backstop only: it
cannot see a teleport inside a world larger than that distance.

### 2.8 Debug views

`AwsmRenderer::set_taa_debug_view(TaaDebugView)`, `taa_debug_view()`.
Views that need TAA data show the normal image when TAA is off.

| View | Shows |
|---|---|
| `None` | Normal output |
| `Velocity` | Motion vectors: hue = direction, brightness = length (1 px/frame = full); sky grey |
| `ReprojectionError` | \|current − previous frame warped by v\|, as a heatmap |
| `HistoryLength` | `n / N_max`, black to white |
| `Rejection` | R = off-screen reset, G = disocclusion, B = clip amount |
| `Reactive` | The reactive mask |
| `Confidence` | Upscaling only: the weight of the nearest current-frame sample |
| `FreezeJitter` | Normal output with the jitter held at zero (separates jitter bugs from rejection bugs; resets the history on entry and exit) |
| `HistoryOnly` | Only the clipped history side of the blend |
| `CurrentOnly` | Only this frame's reconstruction |

The views live in a separate variant of the resolve, so the production
resolve carries no view code (the view branch cost about 0.12 ms at
1920x1435 even when no view was selected). The variant compiles the first
time a view is selected; until it is ready, or if it fails to compile, the
normal image shows. `taa_debug_variant_ready()` is true once it is in use (and
whenever no view is selected or TAA is off); a test that reads a view waits
for it. `FreezeJitter` needs no variant.

When a ghost appears, look in this order: `FreezeJitter` (gone? jitter is
leaking into the vectors), `Velocity` and `ReprojectionError` under the ghost
(a wrong or undilated vector), `Rejection` (should it have been clipped or
flagged?), `HistoryLength` (`n` should drop where history is clipped),
`Reactive` (an unflagged transparent or animated material). Only then the
tuning, and re-run every test in §7, because each value trades ghosting
against flicker.

### 2.9 Device path and fallback

- `AwsmRenderer::taa_velocity_path() -> TaaVelocityPath`:
  `GeometryTarget` (a fifth geometry target; needs
  `maxColorAttachmentBytesPerSample >= 36` and 10 storage buffers per shader
  stage) or `PrepReconstruction` (the prep pass reconstructs vectors; §3.10).
- `AwsmRenderer::set_taa_velocity_path_override(Option<TaaVelocityPath>)`:
  forces a path for testing (takes effect at the next `set_anti_aliasing`).
- `AwsmRenderer::taa_fallback_overlay() -> TaaFallbackOverlay`: on the
  fallback path, which deforming meshes get exact vectors from the velocity
  overlay (§3.10): `All` (10 or more storage buffers per stage), `NoVertexHooks`
  (6-9: vertex-hook meshes stay reactive) or `Off` (fewer than 6).
- `AwsmRenderer::set_taa_fallback_storage_limit_override(Option<u32>)`:
  replaces the device's storage-buffer limit in that decision, for testing
  each outcome on a capable device (next `set_anti_aliasing`).
- `AwsmRenderer::taa_fallback_reason() -> Option<&str>`: why this renderer
  replaced TAA by MSAA 4x, if it did. That happens once, when a TAA pipeline
  fails to compile at a commit or the TAA pass cannot be built. Sticky for the
  renderer's lifetime; editors and players show it instead of offering TAA
  again.

### 2.10 Debug readbacks and test hooks

Not for per-frame use (each allocates and syncs).

| Call | Returns |
|---|---|
| `debug_read_velocity()` | The last frame's vectors, render size, UV units (`uv_now − uv_prev`); sky `(0, 0)`, behind last frame's camera `(2, 2)` |
| `debug_read_depth()` | The last frame's raw depth |
| `debug_read_reactive()` | The last frame's reactive mask (exactly 1.0 = an opaque-path HUD pixel) |
| `set_debug_motion_history_check(true)` + `debug_verify_motion_history()` | A byte-for-byte check that what the frame's shaders read as "previous" (transforms, joints, morph weights, instances) equals the previous frame's current contents, except in ranges marked fresh, which must equal this frame's |
| `set_taa_debug_repeat(n)` | Dispatch the resolve `n` times a frame, for cost measurement: `(T(n) − T(1)) / (n − 1)` |
| `set_jitter_override(Some(JitterOverride::Fixed(j)))` | Force a camera jitter even with TAA off (the reference capture uses it) |

Hidden harness hooks: `set_taa_debug_view_raw` (internal views: 10 previous
depth against expected, 11 history length before this frame, 12 current
weight `alpha`, 13 motion-boundary factor, 14 R dilated / G test 1 / B
test 2, 15 R `alpha` ≥ 0.99 / G motion-boundary term / B clip term, 16 test 2's
parts R depth / G MIXED / B COVERED; they use the debug variant, §2.8),
`set_taa_experimental_tuning` (overrides `CLIP_ALPHA`),
`set_taa_debug_seed_repeat`, `set_taa_debug_overlay_repeat` (the fallback's
velocity overlay drawn `n` times), `set_taa_debug_overlay_check(true)` +
`debug_read_taa_overlay_check()` (the overlay built as a variant that counts,
per mesh it drew, the pixels it wrote and how many of them a depth-EQUAL or
the shipping depth compare would have lost).

GPU pass timings (`profiling`): `Taa` (the resolve), `TaaRcas` and
`TAA Overlay` (§3.10).

### 2.11 Scenes, the loader, the editor and MCP

- Scene schema: `post_process.anti_aliasing.taa` (`TaaSettings`:
  `render_scale`, `sharpen`, `disocclusion` (`"depth"` |
  `"depth_and_motion"` | `"depth_motion_and_id"`, the renderer's
  `TaaDisocclusion`), `bloom_source` (`"stabilized"` | `"current_frame"` | `"resolved"`),
  `dof_order` (`"after_resolve"` | `"before_resolve"`), `tuning` with every
  `TaaTuning` field; every field
  defaults to the shipped value, so a file may carry only what it changes).
  With `taa` present the loader ignores `msaa` / `smaa`.
- `load_scene_for_player` applies the scene's anti-aliasing before its commit
  and replaces the renderer's mode. A scene with no AA block applies MSAA 4x,
  as in 0.45. An authored TAA that cannot be set up falls back to MSAA 4x with
  a warning.
- Editor: the AA mode, preset, sharpening, bloom source, depth-of-field
  order, disocclusion test and tuning knobs are in the scene settings, saved with the project and bundle; debug
  views are transient. Changing the disocclusion test while TAA is on
  rebuilds the TAA pass and restarts history, like a mode change.
- MCP: `set_anti_aliasing` (`mode: none | msaa | smaa | msaa_smaa | taa`,
  `taa_preset`, `taa_render_scale`, `taa_sharpen`, `taa_disocclusion`
  (structural while TAA is on: `wait_render_settled` after),
  `taa_bloom_source`, `taa_dof_order` (with DoF on it recompiles the effects
  pass: `wait_render_settled` after), one flat
  `taa_<name>` param per tuning field, `taa_debug_view`); read back with
  `get_post_process` and `get_view_options`.

## 3. How it works

### 3.1 Sizes

- **Render size** `R`: what the scene is rasterised and shaded at (surface ×
  render scale).
- **Post size** `O`: what TAA writes, and what bloom, effects (haze, DoF) and
  display run at. Under TAA it is the surface size. Without TAA, post size
  equals render size, which keeps supersampling exactly as in 0.45.

`FrameSizes { surface, render, post }` (`size.rs`) carries the three.

### 3.2 Jitter

- Halton base 2 (x) and base 3 (y), minus 0.5, in render pixels. Index
  `(frame_index % N) + 1`: index 0 would land on a pixel corner every cycle.
- `N = ceil(8 · (O.w / R.w)²)` phases: 8 at native, 18 at 0.67, 32 at 0.5, so
  each output pixel gets about 8 render samples per cycle.
- Constant amplitude, never scaled with motion.
- Applied as `translate(2·j.x / R.w, −2·j.y / R.h, 0) · projection`, which is
  right for perspective and orthographic projections and either depth
  convention. Render pixel `p` then holds the scene at unjittered position
  `p + 0.5 − j`; every formula in the resolve uses that.
- The jitter restarts at phase 0 on every history reset.
- Jittered matrices: the geometry raster and everything that reads the
  depth buffer (shadow-receiver reconstruction, SSR trace, prep's world
  position, DoF and haze depth reads). Unjittered: motion vectors on both
  ends, history reprojection, frustum culling, LOD screen error.
- SSR's march jitter and the volumetric froxel jitter offset their index by 7
  under TAA so they do not move in step with the camera jitter.

The camera uniform grew from 560 to 656 bytes in every mode:
`view_projection_unjittered`, `jitter` (xy = this frame, zw = previous, render
pixels) and `prev_position` (billboards rebuild their previous facing from
it; `.w` carries the texture LOD bias). Under TAA, `prev_view_projection` is
the last **rendered** frame's matrix, not the last camera set.

### 3.3 Motion vectors

A vector is this surface point's unjittered screen position now minus the
same point's unjittered screen position last frame, in UV units:

```
clip_now  = view_projection_unjittered · world_now(point)
clip_prev = prev_view_projection        · world_prev(point)
v         = uv(clip_now) − uv(clip_prev)
```

`world_prev` is the same vertex evaluated with last frame's world matrix,
instance transform, joint matrices, morph weights and frame time (for vertex
hooks), interpolated with this frame's barycentrics. The vertex shader runs
the vertex function twice; the fragment divides per fragment (interpolating
divided positions is wrong under perspective). The target is `rg16float` at
render size, a fifth geometry target, in TAA mode only. Masked and
custom-vertex variants write it too. Sky pixels get the rotation-only vector
from the view direction.

### 3.4 Previous-frame state

The previous transforms (full 112-byte stride), instance transforms, joint
matrices and morph weights live in **one** storage buffer, `prev_state`, in
three regions: Chrome on the M1 grants 10 storage buffers per stage, and
separate buffers needed 12 in the largest variant. The region bases and
`prev_time` ride in spare words of `frame_globals` (zero with TAA off).

- After the last pass of a frame, each current buffer that was uploaded since
  the last copy is copied to its previous region (`copy_buffer_to_buffer`). A
  static scene copies nothing.
- At the start of the frame, before any pass, every new, reused or relocated
  range gets `prev = current` (G10): an object that appears has zero motion,
  never a stale vector from a recycled slot. A relocated instancer block gets
  one frame of zero motion.
- A GPU-written buffer with history (`add_gpu_written_buffer(words, true)`)
  keeps its previous contents in the buffer-slot pool, next to the current
  ones, because a vertex hook's stage has no storage buffer left for them.
  What the frame draws is copied aside before the geometry pass and becomes
  the previous contents at the end of the frame, so a write in between cannot
  pass for something that was drawn. A new or reset buffer gets
  `prev = current`. It is copied every frame, because the renderer cannot see
  whether the app wrote it.
- The previous depth (a depth-format copy, bound as `texture_depth_2d`) and
  the previous velocity (a copy of the velocity target, same format) are
  copied right after the resolve, their only reader. On the fallback path
  that is after the velocity overlay (§3.10), so both paths keep the same
  vectors. The pair has one size; it is reallocated together on a render-size
  or velocity-format change and keeps last frame's data until the first copy
  at the new size.
- The TAA pass keeps the last two unjittered view-projections for the
  resolve's motion test (§3.5, step 5).
- Which of these previous-frame targets exist follows the disocclusion level
  (§2.2): depth always; velocity from `DepthAndMotion`; at
  `DepthMotionAndId` also a copy of the visibility target (`rgba16uint`,
  whose BA holds the per-pixel mesh id), with a copy-source flag on the
  visibility target at that level only.
- On the 32-byte fallback all of it is kept when the velocity overlay exists
  (§3.10); without the overlay only the transforms are.
- With TAA off none of this exists and nothing is copied.

### 3.5 The resolve

One compute pass at post size (8x8 workgroups, one invocation per output
pixel), after the SSR composite and before bloom, effects and display.
Inputs: the render-size composite (lit HDR), depth, velocity, reactive mask,
last frame's depth and velocity (§3.4), last frame's history, the camera
uniform. Outputs: this frame's history (`rgba16float`, post size, `.a` =
history length `n`) and `taa_out` (linear HDR, post size). Every 3x3 is
unrolled at template time; no `switch`, no per-invocation arrays (the Apple
GPU rules).

**Two colour spaces (G11).** Everything that averages (the reconstruction,
the clip box, the blend) works in the display's own space, `W =
D(exposure · c)`, where `D` is the curve the display pass applies:

- Khronos PBR Neutral, exactly as the display applies it, with its exact
  inverse;
- ACES (Narkowicz) without its final clamp to 1: the rational is monotonic,
  so it inverts, and highlights above white stay distinct for bloom;
- with `ToneMapping::None`, the Karis map `c / (1 + max(c))` of the exposed
  colour (the display's clip at white has no inverse).

The tonemapper is a template axis of the resolve: changing it with TAA on
rebuilds only the resolve pipeline and keeps the history. Exposure is a
uniform.

The history is **stored** in the Karis map of unexposed linear HDR, as
before: it does not depend on exposure or the tonemapper, and keeps `f16`
precision for highlights. It is fetched, un-mapped and moved to `W`; the
result is moved back, Karis-mapped, rounded to `f16` (`taa_round_f16`; a
truncating store would darken the history every frame) and stored.

Why: tonemapping after averaging scene-linear colour (or Karis-weighted
colour) is not what the eye sees, and every high-contrast edge converges to
a biased colour. Far from any motion, the converged error was 0.570 with
Karis weights against the oracle's 0.095, and is 0.145 in the display's
space.

For output pixel `q`:

1. **Where it lands.** `r_pos = (q + 0.5) / O · R`, `p0 = floor(r_pos)`.
2. **Current colour, from a tile.** The workgroup first loads the 10x10
   render texels its 64 pixels' 3x3s touch into workgroup memory (`W` colour
   as YCoCg and depth, plus the reactive value in the reactive variant), in
   two rounds, followed by a barrier that every invocation reaches before
   out-of-bounds pixels return. Each texel is read and converted once,
   instead of up to nine times. For the 3x3 around `p0`, the weight is
   `exp(−k · d²)`, where `d` is the distance from `r_pos` to where the sample
   really is (`p + 0.5 − j`). The kernel is separable, so 6 `exp` per pixel.
   `k = 2.29 · (O / R)²` (§3.7). The pass accumulates the weighted colour
   (YCoCg in `W`) and the unweighted YCoCg moments. A tap outside the image
   takes no part in either: clamped to the edge it would count the edge
   sample twice, narrow the box and make the border row flicker. `confidence` = the
   largest weight. Opaque-path HUD pixels (§3.8) take no part.
3. **Dilated vector (G3).** The vector of the nearest-depth pixel of the
   3x3. The vector of the farthest is kept too, for the motion-boundary
   term. With sky everywhere in the 3x3, the vector is the camera's rotation.
4. **History fetch (G4).** `uv_hist = uv_q − v`. Off screen: reset this
   pixel. Otherwise a 5-tap Catmull-Rom fetch (clamped to ≥ 0), `n` from the
   nearest texel.
5. **Disocclusion (G6).** Both tests compare two previous-frame distances:
   where the surface point was last frame (through last frame's
   view-projection) against what last frame's depth buffer holds where its
   history is fetched, so a fast dolly does not trip them. A test fires only
   when something nearer was there. Errors fall on the safe side: a false
   reveal costs one frame of aliasing, a missed one a ghost.
   - **Test 1**, the surface whose vector the pixel uses: the nearest depth
     of the previous 2x2 footprint against its expected distance, relative
     slack `disocclusion_threshold`.
   - **Test 2**, the pixel's **own** surface, with its own depth and vector.
     Test 1 alone has two blind spots on the strip a moving object has just
     left. A pixel beside the object takes the object's vector, so test 1
     compares the object with itself. And an object resting on the surface
     behind it is within the slack of that surface near the contact line.
     For a surface that did not move (its vector is its static reprojection,
     within 0.1 px), the expected distance is exact, and the slack shrinks to
     twice the surface's depth slope across a pixel, plus 0.002.
     - *Beside a nearer surface that moves relative to this one* (dilated,
       vectors differ by more than 0.25 px): the nearest depth of the own
       footprint.
     - *Not dilated*: the farthest depth of the footprint. Was this surface
       visible anywhere in it? A static edge or a wire that the jitter moves
       across the footprint is not a reveal.
     - *Dilated without relative motion* (beside a static nearer surface, or
       on a slope): no depth test. The jitter sweeps such edges across the
       footprint every cycle, and resetting there makes thin geometry
       shimmer.
     - **Motion test**, for a static own surface where depth did not fire:
       last frame's vectors (§3.4) at the nearest and the farthest texel of
       the footprint. It flags *MIXED* when the two differ by more than
       `max(0.25 px, 25%` of the pixel's own speed`)`: two surfaces moving
       differently shared the footprint, so its history is a blend of them.
       It flags *COVERED* when every texel was nearer than this surface and
       the farthest one moved unlike this surface did last frame. That
       motion is the surface's static motion through the last two unjittered
       view-projections; comparing against this frame's motion instead
       fires on the whole screen when the camera starts or turns. Sky
       texels, and texels without a vector (cleared to 0, or the `(2, 2)`
       "behind last camera" marker), take no part. The motion test is what
       catches the contact line under a moving object, where depth cannot
       tell the two surfaces apart: on `taa-motion`, the missed first-frame
       ring pixels drop from 7,548 to 1,791. Under camera motion test 2
       fires on 1-px lines along parallax silhouettes, about half of them by
       motion (about 1,100 pixels a frame in all on the `taa-orbit` strafe at
       960x720). In a still scene it fires nowhere.
     - **Object-id test** (`DepthMotionAndId`), where neither fired: last
       frame's mesh id at the texel whose sample sat nearest the point
       (`floor(uv · size + previous jitter)`). It fires when that id is not
       this pixel's and the object there moved unlike this surface did last
       frame (the motion test's rule: a static edge or a thin wire that the
       jitter moves across the point has no relative motion and keeps its
       history). It decides the contact line on a moving surface too, and
       wherever two objects touch in depth. Not the 2x2 around the point: an
       edge lying on a texel boundary always finds the object in the other
       row. One mesh occluding itself, and instances of one instanced mesh
       (they share the mesh id), are left to the depth and motion tests: a
       contact between two instances of one instanced mesh is decided by
       depth and motion only, as at `DepthAndMotion`.
     - **Resting-edge release** (`edge_release`, off by default): a pixel
       whose history came from a 2x2 that held an object now absent from
       the current 3x3 takes at least `edge_release` of this frame. It
       catches the one case the tests above cannot see: an edge that rested
       over a pixel (so its history converged to the partial coverage, as
       the reference's does) and is then moved off by less than a pixel, so
       that no surface there shows relative motion. At one sample per pixel
       this is indistinguishable from a thin wire that one jitter phase's
       sample hit and no current sample hits, which is why it costs
       still-image flicker (§2.4, §6).
   - At `DepthMotionAndId` a pixel flagged here starts its NEW history from
     its own object only: the 3x3 reconstruction restricted to taps with the
     centre's mesh id is what is stored, so the object that just left does
     not live on in the history through the kernel. The displayed colour
     keeps the full reconstruction, like the reference (showing the
     own-object colour too made revealed edges aliased: class (b) +6k to
     +15k pixel-frames).
6. **Variance clip (G5).** `mean ± γ·σ` of the plain current 3x3 in YCoCg
   of `W`; the history is clipped along the line to the mean (never a
   per-channel clamp). `γ` goes from `gamma_still` to `gamma_moving` with
   speed. `clip_amount` = how much of the history was cut. The clip is
   unconditional; a test pins it.
   The box has a floor: `max(1.5e-3, three f16 steps of the stored history at
   the box mean, measured in W)`. The history is quantised in the stored
   space, and without the floor a flat area reads its own rounding as a
   clipped history and forgets it. Under Khronos at exposure 1, the
   three-step term is above 1.5e-3 for grey between HDR ~0.6 and ~0.85 (up to
   2.1e-3, just below the curve's shoulder) and on bright saturated colours
   (up to ~1e-2). Elsewhere it is below 1.5e-3.
7. **Blend weight (G7).** History cap: the native or upscaling cap (§3.7),
   shortened towards `max_history_moving` with speed. Then

   ```
   n      = min(n_prev, cap)
   alpha  = 1 / (n + 1)
   alpha  = max(alpha, motion_edge_alpha · edge_factor)       // motion boundary
   alpha  = max(alpha, motion_alpha · ramp(speed))
   alpha  = max(alpha, reactive)                               // 3x3 max of the mask
   alpha  = max(alpha, motion_ring_alpha)                      // a kept ring pixel only (below)
   alpha  = max(alpha, clip_amount · clip_alpha)
   alpha *= mix(0.3, 1, confidence)      // upscaling only
   alpha  = 1 on reset, off screen, disoccluded
   result = mix(history_clipped, current, alpha)               // in W, stored
   n_next = min(n + 1, 1 / alpha_before_clip, cap) · (1 − clip_alpha · clip_amount)  // 1 on reset
   shown  = mix(history_clipped, mix(current, current_soft, reject_soften · smoothstep(0.5, 1, alpha)), alpha)
   ```

   `current_soft` is the same 3x3 with a kernel about 1.6x as wide
   (`TaaTuning::reject_soften`, off by default): only the displayed colour,
   never the stored history.

   `n_next` never exceeds what the boosts (motion boundary, speed, reactive)
   leave of the history: a pixel whose weight was raised to ~1 holds about
   one frame of history and must not be trusted as a 16-frame one the frame
   the boost ends. It equals `n + 1` whenever no boost applies.

   A ring pixel (beside a nearer surface moving relative to its own) that
   the own-surface tests of step 5 find covered last frame is a
   disocclusion at `motion_ring_alpha` 1 (the default). Below 1 it is not:
   its history comes from the nearer surface's silhouette (the dilated
   vector), which those tests say nothing about, and it only takes that
   minimum weight.

   The motion boundary is a 3x3 whose nearest and farthest surfaces move
   differently: a moving silhouette's coverage changes every frame, and its
   history is the average coverage of the last frames, not this one's. The
   speed-dependent cap exists because history resampled every frame softens
   a little each time; with a 16-frame memory, 60% of that softness was still
   there 8 frames after the camera stopped.
8. **Outputs.** `taa_out = W⁻¹(result)`; history = (the Karis map of
   `taa_out`, rounded to `f16`, `n_next`). A non-finite result (NaN, or more
   than 0.1% above the curve's maximum) writes the current colour with
   `n = 0`.

Reset frames (§2.7) write the current colour with `n = 1` everywhere.

### 3.6 Reactive mask

`reactive` (`r8unorm`, render size) says how much to distrust history: 0 =
trust, 1 = ignore. The resolve takes the max over the same 3x3.

- **Transparent surfaces** write `alpha · reactive_transparent` as a second
  target of the transparent pass, blended with max; **lines** write
  `alpha · reactive_lines` (from the line uniform's fourth word, 0 without
  TAA).
- **Particles** (meshes flagged `Mesh::taa_particles`, which the scene
  loader sets on every emitter; `AwsmRenderer::set_mesh_taa_particles` for
  meshes an app builds itself) write `reactive_particles` on every covered
  pixel (alpha > 1/255), not scaled by alpha: nothing reprojects a particle,
  and a soft sprite's low-alpha skirt kept a stale colour for up to 32
  frames at `alpha · 0.3`. The flag is bit 1 of mesh-meta word 22; the
  weight rides in the camera uniform's `position.w` (0 without TAA).
- **Reactive materials** (§2.6) and the fallback path's deforming meshes
  that its velocity overlay does not cover (§3.10) are written by a "seed"
  draw: one full-screen triangle at the start of the
  transparent pass that reads the material meta of the opaque surface at each
  pixel (`r8unorm` is not a storage format, so a compute pass cannot write
  it). Drawn only on frames that need it: a reactive material is live, a
  HUD is drawn, the fallback path marks deforming meshes, SSR runs with
  `reactive_ssr > 0` (the seed then adds `reflectivity · reactive_ssr`), or
  a mesh is a new object.
- **New objects** (`reactive_new_objects`): a mesh is marked at its first
  meta insert and when `set_mesh_hidden(false)` shows a hidden mesh. It is
  flagged on the first frame it actually draws (a live add waits for its
  `commit_load`; a mesh whose pipeline is still compiling waits for it; a
  mesh hidden again is dropped and marked anew when shown): bit 2 of
  mesh-meta word 22 for that one frame, and the seed writes the weight on
  its pixels, so it starts from a history of itself, not of what was behind
  it. For 6 frames after that, a mesh that jumps (its bounds move by more
  than their radius in one frame) is flagged again on the frame of the
  jump: an app whose visibility command lands a frame before the matching
  pose (Dreidel Derby's respawned coins: shown at the spot where they were
  taken, then posed at the new spot) spends the first flag at the old
  place. `reset_motion_history(key)` marks the subtree's meshes as new
  objects too: at its new place a teleported object's history is not its
  own. Nothing reaches the resolve's tests there (nothing
  nearer was there before, and nothing moves). Not flagged: a meta refresh
  of an existing mesh, a discrete-LOD or cluster-LOD level swap (the same
  object), the frame of a history reset (a load, a cut: everything resets
  anyway), and instances appended to an existing instanced mesh (they share
  its meta), and transparent-route meshes: the seed reads the meta of the
  surface in the visibility target, which a transparent mesh is not in
  (it gets `reactive_transparent` per unit of alpha from the transparent
  pass, as before). Drawable means what `collect_renderables` needs to
  put the mesh's pixels in the visibility target and shade them: shown,
  its visibility geometry, the geometry raster pipeline and the material
  compute pipeline. A new mesh that moves by more than its own size per
  frame in its first 6 frames is flagged on each such frame. Two 4-byte
  meta patches per new mesh (set, then cleared the next frame) and the
  seed draw on those frames; with the weight at 0 nothing is marked,
  patched or drawn (each mesh's flags word is still cached on the CPU,
  4 bytes per mesh, TAA on or off). In the editor, a kind edit
  (`apply_kind`: a material variant, a mesh parameter) re-inserts the
  object's meshes, so the edited object shows one frame without AA per
  edit.
- Every reactive value is capped at 0.99. Exactly 1.0 means "HUD" (§3.8).
- Content drawn through the public transparent-pass hook writes no reactive
  value.

### 3.7 Upscaling

- The scene renders at `R = O · render_scale`; the resolve reconstructs `O`.
  The reconstruction kernel is the reference's, `exp(−2.29 · d²)` with `d` in
  output pixels, so in render pixels it is narrower below scale 1:
  `k = 2.29 · (O / R)²`. A kernel one render pixel wide blurred the upscaled
  image by 1 / scale: converged `taa-thin` read 2.68 at 0.67 and 5.46 at 0.5
  with it, against 1.24 and 2.67 now (MSAA at native: 5.53).
- **History cap** = `max_history_native` × (output pixels / render pixels), up
  to `max_history_upscaling`: 35.6 frames at 0.67, 64 at 0.5. The history
  then holds about as many render samples per output pixel as at native. A
  fixed cap of 24 left fine detail of an upscaled still image flickering.
- **Still clip box** widens by 0.8 per unit of (output / render − 1): 1.25
  native, 1.74 at 0.67, 2.25 at 0.5. A feature smaller than a render pixel is
  seen only by some jitter phases, and the native box clipped it out on the
  frames that missed it: at 0.67 one isolated feature in six disappeared from a
  still image, one in twenty with the wider box (render-pixel kernel). With
  both the wider box and the output-pixel kernel: 4.3% at 0.67, 7.3% at 0.58,
  14.5% at 0.5. The cost is about 12% more error on the strip a moving object
  leaves.
- **Confidence**: with no render sample near the output pixel this frame, the
  current weight is scaled down (`mix(0.3, 1, confidence)`). With the
  render-pixel kernel it was near 1 on 95% of the image and barely
  modulated. The output-pixel kernel is narrower, so `confidence` is lower and
  does modulate: on converged `taa-thin` the Confidence view reads a mean of
  171 and a 5th percentile of 97 (display-encoded bytes) at 0.67, 142 and 109
  at 0.5, against 210 / 170 and 218 / 207 in round 1.
- **Texture LOD bias** `log2(render_scale) + mip_bias_extra` (§3.9).

### 3.8 HUD

The HUD must not be accumulated or jittered.

- HUD meshes with a transparent pipeline are drawn after the resolve, into
  `taa_out` at post size, with the unjittered view-projection and a post-size
  HUD depth. They are sharp at any render scale and never sharpened.
- HUD meshes shaded by the opaque pass cannot move there without an opaque
  pass at post size. Under TAA their geometry is rasterised with an
  unjittered twin of the camera uniform, the seed marks their pixels with
  exactly 1.0, and the resolve passes those pixels through (bilinear from the
  render image, no history, no reconstruction, no spread to neighbours).
  Below scale 1 they are therefore rasterised at render size and soft.

### 3.9 Texture LOD bias

`bias = log2(render / post) + mip_bias_extra` (negative when upscaling: a
texture sampled at render resolution picks the mip the output resolution
needs). It rides in the camera uniform's `prev_position.w` (0 without TAA).

- Opaque materials: the geometry pass scales the barycentric derivatives it
  stores by `2^bias` (a `mip_bias` geometry variant, on in every TAA path).
  Those derivatives feed only texture gradients, so custom materials get it
  without doing anything.
- Transparent pass: `textureSampleBias` in the texture-pool helpers.
- Custom WGSL that computes its own LOD (`textureSampleLevel`) should add
  `camera_raw.prev_position.w`.
- Alpha-test cutouts sample LOD 0 and need none.

### 3.10 The 32-byte fallback (`PrepReconstruction`)

On devices below 36 bytes per sample (or with fewer than 10 storage buffers
per stage) there is no fifth geometry target. The prep pass, which already
reconstructs world position from depth per pixel, writes the vectors to an
`rg32float` storage texture (`rg16float` is not a core storage format):

```
P      = world position from depth (jittered inverse)
P_prev = M_prev · inverse(M) · P        // inverse(M) = transpose of the stored normal matrix
v      = uv(VP_unjittered · P) − uv(prev_VP · P_prev)
```

That is exact for the camera and rigid objects (measured identical to the
geometry path on rigid scenes, §7.3). It cannot see skinning, morphs, vertex
hooks or per-instance motion.

**The velocity overlay** gives those meshes exact vectors. Right after the
prep pass, a render pass draws only the meshes that deformed this frame (a
joint matrix, morph weight or instance transform written with a new value)
and the vertex-hook meshes (every frame), with the geometry pass's TAA vertex
stage verbatim: the current and the previous evaluation, unjittered on both
ends (§3.3). Its fragment divides per fragment and `textureStore`s the vector
into the same `rg32float` texture, over the prep's. Masked and vertex-hook
variants are covered; the HUD is not drawn. One frame after the last
deformation the previous state equals the current one, the mesh is not
drawn, and the prep's rigid vector is exact again. Same frame, same draw
commands as the geometry pass (buffers, LOD cut, indirect arguments), so the
same triangles.

- **One writer per pixel.** A fragment stores only if its triangle index,
  mesh meta offset and instance id equal what the geometry pass wrote into
  the visibility and barycentric targets at that pixel. That makes the result
  independent of depth precision between the two pipelines, and masked meshes
  need no alpha test (a cut-out fragment never matches). Depth is attached
  read-only with the main compare, only to cull early. Measured with the
  debug check (`set_taa_debug_overlay_check`): a depth-EQUAL test would have
  lost 0.7-1.7% of the overlay's pixels on the test scenes (the two pipelines'
  depths differ by ulps); the shipping compare loses none, and every drawn
  mesh wrote pixels.
- **Limits.** The overlay's vertex stage binds what the geometry pass's TAA
  vertex stage binds: 6 storage buffers (transforms, `prev_state`, mesh meta
  array, morph weights, deform data, joint matrices), 10 for a vertex hook
  (its mesh meta is a uniform; plus materials, material meta, the geometry
  pool, texture transforms and the buffer-slot pool on group 0; a hook can
  sample textures and read buffer slots). `TaaFallbackOverlay` is a pure function of the device's limit: 10 or
  more covers everything; 6-9 (the WebGPU default is 8) covers skins, morphs
  and instances and leaves vertex-hook meshes reactive; below 6 there is no
  overlay. `wgsl_validation` counts the bindings of each generated variant
  against those constants, and `wgsl_layout_tests` those of every render
  pipeline's layout. A hook variant's fragment stage also sees the texture
  pool's arrays plus the two identity targets; past the device's
  sampled-texture limit that hook stays reactive.
- **Previous state.** With the overlay the joint matrices, morph weights and
  instance transforms keep previous copies as on the geometry path (§3.4,
  G10 included).
- **What stays reactive.** A deforming mesh the overlay does not cover (the
  limit, or a vertex-hook variant not compiled yet) is made reactive at 0.5
  while it deforms (2-frame linger), a vertex hook always, as before the
  overlay.
- **Cost.** Nothing on frames where no deforming mesh is visible (no render
  pass). Otherwise one draw per such mesh with two vertex evaluations and,
  per fragment, two texel loads and a compare (§7.3).

### 3.11 Sharpening

RCAS (FSR1's robust contrast-adaptive sharpening) on `taa_out`, a separate
compute pass at post size, only when `sharpen > 0`. It runs before the
HUD-after-resolve pass and skips HUD pass-through pixels, so no HUD is
sharpened. It is off for every ghosting test (G12) and must never hide a
native resolve that blurs.

### 3.12 Where it sits

```
render size: geometry (+velocity) → shading → transparents (+reactive, seed) → composite → SSR
             → DoF (dof_order: BeforeResolve, the default)
TAA:         composite or DoF output (R) → resolve → taa_out (O) → RCAS (optional) → HUD after resolve
post size:   bloom → effects (haze; DoF with dof_order: AfterResolve) → display
```

Bloom's prefilter reads `composite` (this frame's HDR render, render size)
by default (`TaaConfig::bloom_source`; with `Stabilized`, the default, it
also reads its own last result, the motion vectors, depth and `taa_out`, and
is recorded before the HUD is drawn, §3.14), or
`taa_out` with `Resolved`; effects (haze, DoF) and the display read
`taa_out`.

**Depth of field** runs in one of two places (`TaaConfig::dof_order`):

- `AfterResolve`: in the effects pass, on `taa_out`, at post
  size. Depth is read through `load_depth_post`, which maps a post pixel to
  render pixels and takes the nearest depth of the 2x2 footprint around its
  unjittered position, and the CoC buffer is at post size. That footprint
  moves with the jitter, so a pixel's CoC changes from frame to frame where
  depth changes inside it, and nothing accumulates the change afterwards.
- `BeforeResolve` (the default): the same DoF code (`helpers/dof.wgsl`, the TAA pass's
  `dof_pre`) on `composite`, at render size, before the resolve. A render
  pixel and its depth texel are the same jittered sample, so depth is read
  directly; the CoC is in render pixels (so a disc keeps its angular size
  at any render scale) and capped at the effects pass's 20 output pixels.
  Its rgba16float store is rounded like the resolve's (`taa_round_f16`):
  a truncating store, as Apple GPUs do, left 3% of a sky gradient one level
  dark.
  The resolve reads the blurred image instead of `composite` and
  accumulates it like any other content: the out-of-focus disc of a small
  bright source is spread from its full HDR value before the resolve
  averages anything, and the CoC's frame-to-frame change is averaged by the
  history. The effects pass compiles without DoF. Bloom's default source
  still reads `composite`, i.e. before DoF, which is the no-AA order (bloom
  is added after the blur, unblurred); with `Resolved` it reads the blurred
  image. Haze is applied to the blurred colour, where the no-AA path adds
  the pixel's own haze to it: the two differ by (blur − pixel) × (1 −
  transmittance), only where both are present.
  Blurred pixels carry the motion, depth and id of the surface they belong
  to. Where a defocused foreground spreads over a farther surface, the
  colour moves with the foreground while the vectors are the far
  surface's, and no disocclusion test sees it. The variance clip holds it:
  the blurred neighbourhood is smooth, so its box is tight. Measured with a
  foreground blurred 4-6 px moving over an in-focus background
  (`taa-reveal@dofnear`, `taa-orbit@dofnear`), adding the foreground's
  coverage to the current frame's weight (0.5, 1.0) removed one 2-frame
  event and nothing else, so the resolve is unchanged. The pass and its
  target exist only while TAA is on, DoF is on and the order is
  `BeforeResolve`.

This is the order Unreal Engine and AMD FidelityFX use with temporal
upscaling. Epic's documentation of its temporal upscalers ("Temporal
Upscalers in Unreal Engine", dev.epicgames.com) says they "all plug into
the post-processing chain in the same location — between Depth of Field and
Motion Blur", and that DoF's blur "minimizes noise coming into the scene
color input". AMD's FidelityFX Depth of Field manual (gpuopen.com) says:
"When using Depth of Field with render upscaling, DoF should be applied at
render resolution, i.e. before upscaling", and, for TAA without upscaling,
"place DoF after TAA in the frame", because "the blur effect will amplify any
temporal instability in the input". We did not verify Unreal's ordering
against its engine source (it needs an Epic account), only against the
documentation.

The picker maps the pointer through the render size. Under TAA, LOD screen
error and coverage counts are measured in output pixels.

### 3.13 Cost when off

With TAA off there is no velocity or reactive target, no previous-state
buffer or copy, no resolve, no seed, no sharpening pass. The TAA-off geometry
shader sources are byte-identical to 0.45, and TAA-off frames match 0.45
pixel for pixel on the six baseline scenes (36/36). The camera uniform is 96
bytes larger in every mode.

Memory with TAA on (from the formats; at 1920x1435 output and native scale,
2.76 M pixels): velocity 4 B/px, reactive 1 B/px, previous depth 4 B/px,
previous velocity 4 B/px (from `DepthAndMotion`), previous visibility
8 B/px (`DepthMotionAndId`) at render size; two history textures and `taa_out` at 8 B/px each at post size;
with bloom on and `bloom_source: Stabilized`, four bloom history textures at 8 B/px at half the post size (8 B per output pixel together);
previous-state copies at the size of the current buffers (112 B per
transform). On the fallback path the velocity texture is 8 B/px; its
velocity overlay allocates nothing of its own (bind groups and pipelines
only) and exists only on that path. The previous velocity follows the
velocity format (8 B/px on the fallback path).

### 3.14 Bloom under TAA (`TaaBloomSource::Stabilized`)

Bloom has to read the HDR render from before the resolve: the resolve
averages in display space and leaves a thin source at 50x white near white
(§6), so bloom from `taa_out` has almost nothing to spread. But the render
before the resolve is one jittered sample per pixel. A source thinner than a
pixel is in it on some of the jitter phases and missing on the others, and
a source one or two pixels wide falls on a different part of the
prefilter's kernel each phase. The glow built from one frame is therefore
different every frame of a still image, although its average over the cycle
is exactly the reference's.

`Stabilized` (the default) replaces the first dispatch of the bloom build
(`render_passes/bloom/stabilize.rs`, `prefilter_stabilized.wgsl`). The rest
of the pyramid is unchanged. Per mip-0 texel (half the post size) it keeps
the running average of the plain prefilter's output, in linear HDR after the
threshold, with the number of frames in it, and per-texel state: two
guides, the misses in a row and the longest run of them the texel has seen,
the speed class of what it holds, and the level of its recent hits.

1. **This frame.** The plain prefilter: 13 taps of `composite`, the soft
   threshold. Identical code to `CurrentFrame`'s (a unit test compares the
   two sources). A texel with nothing above the threshold and nothing in
   its history stops here: most of a dark frame costs these taps and two
   loads.
2. **Hit or miss.** The frame is a hit for the texel when some tap is above
   the threshold's knee and the frame's value is at least half the texel's
   own history. Otherwise it is a miss: the jitter did not land on the
   source this frame, or the source is gone.
3. **A hit** fetches last frame's result along the motion vector of the
   pixel most of the texel's energy comes from: the tap with the most above
   the threshold times its kernel weight, then the brightest of the four
   pixels under it. (A glow extends past its source's silhouette, where the
   texel's own vector is the background's.) Where that pixel is sky the
   vector is the camera's rotation, as in the resolve (`taa_sky_velocity`;
   the velocity target is cleared to zero there). The history's weight
   falls from all at 0.15 source pixels a frame to none at 0.75: a moving
   source thinner than a pixel is missed on some frames, and nothing
   carries its history along on those. A vector that is not finite, the
   "behind the camera" marker, or one that leaves the screen keeps nothing.
4. **A miss** keeps the texel's own history where it is, whatever the
   pixels under it are doing: a thin source that is still on screen over a
   moving background, a cockpit frame, the trim of a car seen from a chase
   camera. It keeps it only if the texel's speed class is "still" (set by
   its last hit: a source that was moving is not held where it no longer
   is), and only for so many misses in a row: two more than the longest run
   the texel has seen between two hits, 8 at most, fading out over the 2
   frames after that. A source the jitter finds every frame is given up
   from its third miss and gone at the fourth, one it finds every fourth
   frame from its sixth; the first long run of a new source costs it its
   history once.
5. **The guides** decide whether either history still shows what is there.
   They come from `taa_out` (the resolve's own output: before sharpening,
   and bloom is recorded before the HUD is drawn over it), which follows
   real change by the resolve's own rules: the brightest and the mean
   value under the texel's footprint (9 bilinear taps; 25 below render
   scale 0.8, where one tap covers less of a source texel), each as
   `log2(1 + s * value)`. A change therefore counts by its ratio at any
   brightness: 50 to 5000 is as visible as 0.5 to 50. `s` is 4 times the
   larger of the exposure and `1 / bloom_threshold`, so the scale follows
   the scene's exposure. The history is kept whole while both guides are
   within 0.25 (19%) of the stored ones and dropped at 1.0 (a factor of 2).
   The stored guides are a running average (a quarter of each new one).
   The tolerance is that wide because the resolve is not steady around a
   thin source: at 0.08 / 0.32 the halo of a still 2-px glint kept half of
   its frame-to-frame change (§7.8). For a hit the stored guides are those
   of the texels the bilinear fetch blends (weight above 0.05), as a range;
   in a still image that is one texel and the test is exact.
   Where the brightest thing under the footprint is broad in the resolved
   image (a 2 x 2 block of the 9 taps, the inner 9 of the 25, within 5% of
   the brightest: 4 px and more across, both ways; a line or a glint never
   is) and bright enough to bloom, the resolve is steady, and the brightest
   guide is held to 0.02 / 0.08 (1.4% / 5.7%) instead: a wide emitter that
   flickers, breathes or fades by less than a factor of 2 is not averaged
   over the window. (Without "bright enough to bloom" a dim floor counts,
   and `@thinback` fell to 86% of its halo.)
   And a texel whose own footprint is flat this frame (its dimmest tap
   within 2% of its brightest: the inside of a wide emitter) keeps no
   history at all: the jitter cannot change the prefilter there.
6. **The level of the hits.** The resolve leaves a source thinner than a
   pixel near white whatever its brightness, and at a high exposure it
   leaves any bright source at the display's white: the guides cannot see
   such a source get brighter or dimmer. Each texel therefore keeps the
   level of its recent hits (the brightest tap, without its kernel weight;
   their maximum, fading by 0.71 a window). A hit 4 times above or below
   it drops the history, and so does a frame that still holds a source 4
   times below it.
7. **Blend.** The history is the average of `count` frames, at most
   `window - 1`, times what steps 3 to 6 kept of it; its weight is
   `count / (count + 1)`. In the steady state that is `1 - 1 / window`.
   After a drop the texel is a plain running average again (this frame,
   the mean of two, of three, ...) and holds the right mean after one
   cycle; started from one frame at the steady weight, the frame that hit a
   thin source would stay in it eight times too long. The window is the
   jitter cycle (8 phases at native scale, 18 at 0.67, 32 at 0.5; §3.2)
   held to 8 frames: 8 consecutive phases already spread over a render
   pixel, and with a cap of 16 the halo was 20-35% steadier below scale 1
   and a removed source's glow lasted twice as long (§7.8).

**The bound.** A removed source's glow is gone within `window + 2` frames,
10 at any render scale. That is the worst case: a source the guides cannot
see, on a texel that had been missed for long runs. One that was in every
frame is gone in at most 4; where the resolved image shows the change by a
factor of 2, on the next frame. It was not bounded before: the history
decayed by 0.875 a frame for as long as the guide said nothing changed.

**Nothing that is not finite is stored.** The colour goes through the plain
prefilter's `finite_hdr`, the count and the per-texel state through the
same bit test, and a motion vector with a NaN or an infinity keeps no
history.

**Bookkeeping** follows the resolve's: the history's ping-pong parity moves
when a frame that recorded the dispatch was submitted, not when it was
recorded, and the history is read only if the last submitted frame wrote
it. So no history after `reset_temporal_history` or a camera jump, after a
frame that failed, after bloom was off for even one frame, or before the
bind groups exist. The pass exists only while bloom is on and TAA is on
with this source: `AwsmRenderer::sync_bloom_stabilize` builds and drops it
from `set_anti_aliasing`, and a bloom pass built under such a configuration
builds its own. With another source or with TAA off there is no shader, no
texture and no dispatch; with bloom off nothing is dispatched, and after 120
such frames the four textures are released. If the shader does not build on
a device, a warning is logged and bloom runs the plain prefilter.
`BloomParams` is 16 bytes larger in every mode.

**The CPU mirror.** The decision logic is mirrored in one dimension in
`stabilize.rs` (`mirror`, unit tests), with the first version of this pass
(one fetch along the brightest pixel's vector, a guide of `m / (1 + m)`, a
fixed weight of 0.875) beside it (`cargo test -p awsm-renderer --lib
stabiliz -- --nocapture`):

| Case | First version | Now |
|---|--:|--:|
| Still 0.25 / 0.5 / 0.75 px line over a background moving 2 px a frame: glow against the reference | 12% / 15% / 19% | 100% / 100% / 100% |
| The same: swing of the glow over the cycle (plain prefilter 400% / 200% / 160%) | 400% / 308% / 281% | 53% / 27% / 24% |
| Sun at 1000 leaving sky at 20 / 30 / 50 while the camera turns 3 px a frame: kept on the next frame | 0.53 / 0.81 / 0.875 | 0 / 0 / 0 |
| Wide emitter 50 → 5000 → 50: frames to within 10% | 18 up, 52 down | 1 up, 1 down |
| Light at 3x white switching off, scene 16x brighter shown at EV -4: kept on the next frame | 0.68 | 0 |
| One of two equal sources under a footprint switching off: its glow kept on the next frame | 0.88 | 0.02 |
| The same with a source of 20 beside one of 50 | 0.88 | 0.85 (fades over the window) |
| 0.5 px source at 100 / 5000 removed, guides blind: frames with any glow left (first version: above 0.05) | 45 / 74 | 3 / 3 |
| 0.5 px line 100 → 1000 or 1000 → 100, guides blind: glow per 8 frames against the new level | follows the average | 1.25, 1.06, 1.02 |
| Wide emitter, 10 Hz flicker of 20% / 1 Hz breathe of 20% / fade-in over 30 frames: glow off the frame's own by at most (share of its swing) | 49% / 29% / 23% | 4.1% / 4.1% / 2.2% |
| Still 0.1 / 0.4 / 1.5 / 2.5 px line: glow, and its swing against the plain prefilter's | | 100%; 93 of 800%, 39 of 267%, 5 of 71%, 3 of 42% |
| 0.5 px line moving 0.1 / 0.3 / 0.6 / 1 / 2.3 / 4 px a frame: glow against the plain prefilter's | | 100% / 106% / 97% / 100% / 100% / 100% |

The mirror's resolved image is the ideal one (each pixel's average in
display space, with no history of its own); the real resolve lags and is
not steady, which is why the guides' tolerance had to be set on the GPU.
§7.8 has the GPU's numbers.

What it does not do: it does not steady bloom in motion (above 0.75 px a
frame a hit keeps no history), and it does not make a transparent-pipeline
HUD bloom (§6).

## 4. The ghosting rules

Ghosting is history that should have been thrown away and wasn't. The
earlier forward-renderer TAA (removed in `c42b6805`) broke most of these.

| # | Cause | Rule | Where enforced | Pinned by |
|---|---|---|---|---|
| G1 | Wrong motion vectors | A vector is the same surface point's screen motion, including camera, object, instance, skin, morph and vertex-hook motion | geometry pass second vertex evaluation, `prev_state` | device: analytic vectors within 0.02 px and supersampled reprojection error per scene; `taa_prev_functions_mirror_current`, `taa_motion_vector_divides_per_fragment`; motion-history byte-exact self-check |
| G2 | Jitter in the vectors | Unjittered matrices on both ends; jitter removed where the current frame is sampled | camera uniform, resolve step 2 | `taa_resolve_shader_validates` (sample at `p + 0.5 − j`); jitter unit tests in `taa.rs`; device G2 vector rows |
| G3 | Edge pixels with background velocity | Dilate: nearest-depth vector of the 3x3 (opaque-path HUD pixels excluded) | resolve step 3 | `taa_resolve_shader_validates` (depth convention, the tile's depth); trail tests |
| G4 | Blurry history accumulates | 5-tap Catmull-Rom, never plain bilinear | resolve step 4 | `taa_resolve_shader_validates` (5 taps); stop and pan tests |
| G5 | Clip box too big | Variance clip in YCoCg of the working-space colour, clip to mean, unconditional; floor at the stored history's quantisation | resolve step 6 | `taa_resolve_shader_validates` (clip lines and the floor at top level of `cs_main`); flicker and trail tests |
| G6 | Revealed background keeps old foreground | Depth disocclusion test; the own-surface test by depth, by last frame's motion where depth cannot tell (contact lines), and by last frame's object id (`DepthMotionAndId`); a revealed pixel's new history from its own object only | resolve step 5, previous velocity and visibility copies (§3.4) | `?mode=ghost-track` (`ghost-persist` lines), trail tests (oracle and ghost lines), static false-flag counts (§7.2), `?mode=flag-count`; `taa_resolve_shader_validates` per level |
| G7 | Memory too long | `1/(n+1)` with a cap (16 native, scaled when upscaling, shortened with speed) | resolve step 7 | stop, trail and flicker tests; `history_cap` unit tests |
| G8 | Things with no correct vector | Reactive mask: transparents, particles (full weight on every covered pixel), lines, reactive materials, HUD | transparent pass target, seed draw | `taa_reactive_transparent_and_line_shaders_validate`, `taa_reactive_seed_validates_and_reads_the_right_meta_words`; phase-3 tests |
| G9 | History reused across a cut | Resets on cuts, loads, size and AA changes, camera-jump guard | `reset_temporal_history`, renderer-side resets | cut tests (flagged and unflagged); `jump_guard` unit test |
| G10 | Objects appearing or teleporting | No valid previous value means prev = current | frame-start fix-ups, `reset_motion_history` | history burst / density / reset device tests; `fresh_ranges_*` unit tests |
| G11 | Averaging in the wrong space | Reconstruct, clip and blend in the display's own space (the tonemapper's curve after exposure); store the history in the Karis map | resolve steps 2, 4, 6-8 | `taa_resolve_shader_validates` (the tile and the history converted with `to_work` before the moments; the curve per tonemapper), `taa_working_space_curves_invert` |
| G12 | Sharpening the errors | Sharpening separate, optional, off in ghosting tests | RCAS pass | `rcas_shader_validates_and_keeps_the_apple_rules`, RCAS unit tests |

Two things look like ghosting but are not: blur when nothing moves (jitter,
reconstruction or history filter; check the converged test, do not shorten
the history), and shimmer on thin or specular detail (too little history;
shortening history to cure ghosting makes it worse, which is why the tests
measure flicker too).

## 5. What an app must do

1. **Call the reset APIs.** `reset_temporal_history()` on every camera cut,
   `reset_motion_history(key)` in the frame an object teleports (it also
   makes the object a new object for `reactive_new_objects`, so it does not
   show the history of whatever was at its new place). Nothing
   detects an object jump, and the camera-jump guard cannot see a teleport in
   a large world. Shared-arena mode (a physics worker writes world matrices
   directly): the owner thread must call `reset_motion_history` for any jump
   the worker makes, in the frame the jump is rendered.
2. **Mark app-animated materials `temporal: reactive`.** `Auto` only sees
   flipbooks, UV flow, animation clips the scene authors and custom WGSL that
   reads `frame_globals`. Colour an app writes at runtime (a per-frame uniform
   or factor) is invisible to it: set `Reactive` with
   `set_material_temporal`, or in the scene file. Conversely, a custom
   material that reads the frame clock only for a subtle effect is always
   reactive under `Auto` and loses some anti-aliasing; set `Stable` there
   (§6).
3. **Choose the AA before the scene load commits.** `load_scene_for_player`
   applies the scene's authored anti-aliasing and replaces the renderer's. To
   use an app setting, either copy it into the scene config before loading
   (`scene.post_process.anti_aliasing.taa = Some(..)` with `msaa` and `smaa`
   false), which compiles it in the load's single commit, or call
   `set_anti_aliasing` + `commit_load` after the load (a second compile).
4. **Do not combine TAA with supersampling.** `set_render_scale` other than
   1 is rejected under TAA. Use `TaaConfig::render_scale` / `set_taa_render_scale`
   for resolution control.
5. **Drive a governor gently.** Step `set_taa_render_scale` every few seconds
   at most, with hysteresis.
6. **Custom WGSL with its own LOD** adds `camera_raw.prev_position.w` (§3.9).
7. **Hook-drawn geometry** (`begin_world_geometry_extension_pass`, the public
   transparent-pass hook) writes no vector and no reactive value. Keep it
   static, or mark nearby content reactive.
8. **Flag particle meshes you build yourself.** The scene loader flags every
   emitter. A particle or sprite mesh an app builds and moves itself (an
   instanced billboard updated every frame, not through the loader) has no
   motion vectors either: call `set_mesh_taa_particles(mesh, true)` once, or
   it trails like any transparent surface.

## 6. Known limits

- **The first frame a pixel is uncovered.** No history method can know its
  colour. On `taa-motion` the trail band is made only of such pixels on two
  frames (k31 and k211). There even an oracle with perfect disocclusion
  knowledge reads a band mean of 3.81 and 2.17, so 05's "mean < 2 at every
  frame" fails there for any 1-sample-per-pixel temporal method. TAA reads
  3.79 at k31. Every other frame of `taa-motion`, and every frame of
  `taa-reveal` and `taa-skin`, is below 2 (§7.2).
- **The maximum on a moving silhouette.** Within 1.5 px of a moving
  silhouette the pixel shows mostly this frame (the motion-boundary weight),
  whose 3x3 still holds samples of the object one pixel away, so single
  frames there can exceed MSAA's error. Those pixels show this frame, not
  history: `?mode=ghost-track` counts them as current-frame (class b), not as
  ghosts. 05's original "max < 16" is not reachable by any one-sample method:
  the oracle reads 18-39 on first-frame pixels. On the final head the band
  maximum is above max(MSAA, no AA) on 11 / 4 / 37 frames of `taa-motion` /
  `taa-reveal` / `taa-skin`, and TAA alone exceeds it on 4 / 2 / 3 of them
  (round 2: 9 / 2 / 5; §7.2).
- **What is left of ghosting** at the default (`DepthMotionAndId`), counted
  by `?mode=ghost-track` at 960x720 (events = a ghost pixel followed along
  its motion):
  - `taa-motion`: 24 trail-band ghost pixel-frames, one event longer than a
    frame: k211, a cube edge that rested over a pixel (whose history
    converged to the partial coverage, as the reference's does) and then
    moved off by less than a pixel, 1 px for 4 frames. No test can see it:
    nothing there shows relative motion. `edge_release: 1.0` removes it
    (§2.4), at a still-image flicker cost, and is off by default.
  - `taa-skin`, `taa-reveal`, `prefab-skinned-morph`, `anim-skinned`,
    `particles`: no trail or still-area event longer than one frame.
  - `taa-transparent`, `particles`: no trail or still-area event longer
    than one frame. (With the classifier's earlier "this frame only" cut of
    alpha ≥ 0.99, `taa-transparent` showed two 2-frame trail events on
    particle sprite edges, `docs/taa/transp-trail-k101.png`: a particle at
    `reactive_particles` 1.0 reads 252/255 = 0.988 in the `r8unorm` mask and
    was counted as kept history although it shows this frame's one jittered
    sample, the backdrop where the reference shows part of a sprite and the
    reverse, never the sprite where it was. The cut is 0.985 since; §7.2.)
  - `taa-thin` (a still-image flicker stress scene with moving parts): 3
    trail events of two frames, on the 1-2 px light rim of the moving red
    block (`docs/taa/thin-trail-k212.png`). The pixels are dilated and blend
    history fetched through a neighbour that moves with them (no relative
    motion), so neither the disocclusion tests nor the clip can tell it from
    correct history; TAA places the rim about half a pixel off for two
    frames, never redder than the reference behind the block. Fetching
    through the pixel's own vector instead removed two of the three but
    doubled `taa-thin`'s still-image flicker (0.300 → 0.587, p99 12);
    restricted to relative motion it was flicker-neutral but no longer
    touched them. They stay, as a thin-moving-feature limit like a wire's. Still-area events of 2-4 frames that repeat at the same pixels
    with the 8-frame jitter cycle (sub-pixel wires whose history the clip
    cuts on some jitter phases; `docs/taa/thin-static-flicker.png`). That is
    still-image shimmer, measured by the flicker gate (0.300, passes), not
    history of something that moved; `ghost-track` reports it as INFO. Its
    still-area error is TAA 0.514, MSAA 5.008, no AA 5.667.
  - On `taa-orbit` no object exists, so its trail band (the pixels whose
    motion falls below 0.05 px: near the pivot, and after the stop) holds no
    trail: its 2-4 frame events are single pixels on floor-checker edges
    softening under camera motion. It is judged by the moving-region error:
    TAA 1.20, MSAA 4.12, no AA 4.10.
- **Contacts the id test cannot separate.** One mesh occluding itself (a
  limb over the body of the same mesh) and two instances of one instanced
  mesh share a mesh id; there the depth and motion tests decide alone, as at
  `DepthAndMotion`.
- **Instances that appear.** Instances appended to an existing instanced
  mesh are not new objects for `reactive_new_objects` (they share the
  mesh's meta): a spawned instance's rim fades in over the background for
  about the history length, as a new mesh did before round 3's flag. Spawn
  such things as their own mesh, or mark them reactive, if it shows.
  Transparent meshes that appear are not new objects either (§3.6): they
  fade in through `reactive_transparent` (0.3 per unit of alpha).
- **Transparent and line trails.** Glass, UV-flow water and lines over a
  moving background trail for every AA mode, TAA included (§7.2). Their
  reactive weights (0.3) trade some of that for still-image stability. On
  `taa-transparent` (round 3, native, display-linear) the backdrop band under
  the content averages 2.96 (worst frame 7.67) against MSAA's 4.71 (8.44), and
  the content's own trail 0.81 (worst 1.88) against MSAA's 3.20 (5.64): both
  within the restated bound, not within 05's bound as written. An
  animated line leaves a faint double behind it (`docs/taa/leftover-transp-k123.png`);
  apps that animate lines set `reactive_lines: 1.0`. Particles flagged as such
  (§3.6, §5) keep no history at all (`reactive_particles` 1.0). At 0.67 the
  transparent trail lines are INFO and above MSAA and no AA (band under the
  content 26.6 at the worst frame, the content's own trail 11.5), because
  the reactive pixels show this frame's render-resolution image.
- **Very bright thin highlights lose energy in the resolve.** The resolve
  averages in the display's own space (§3.5, G11), which compresses values
  above white: a highlight or emissive detail thinner than a few pixels,
  averaged with darker neighbours in the 3x3 reconstruction or the history,
  comes out near white whatever its HDR value. The displayed pixel is
  right (it is saturated either way); what reads its HDR energy after the
  resolve is not:
  - **Bloom** reads this frame's HDR render by default, with its
    prefilter averaged over time (`TaaBloomSource::Stabilized`, §3.14),
    which keeps the full glow and holds it still in a still image (§1,
    §7.8). What is left:
    - In motion above 0.75 px a frame it is `CurrentFrame`: the glow of a
      source thinner than a pixel changes from frame to frame (a 2-px glint
      at HDR 50: its halo's energy by 5-10% a frame, at any speed), in the
      image's own change.
    - Between 0.15 and 0.75 px a frame a source loses a little of its
      glow: a 2-px glint at 0.3 / 0.6 px a frame shows 98.1% / 95.9% of the
      reference's halo (`CurrentFrame` 102% / 97% on the same 16 frames), a
      1-px line 97.0-98.7%.
    - A thin source that is removed leaves a share of its glow for a few
      frames: 14%, 11%, 8%, 3% at 1536x864 (a line 1.2 px thick), 1% at
      3024x1964, and 10-17% fading over 8 frames at render scale 0.67 /
      0.5. Never longer than 10 frames.
    - A source that shares a footprint with a brighter one and carries less
      than about a fifth of its light fades over the window (8 frames) when
      it is switched off.
    - A change of brightness by less than a factor of 2 (a flicker, a
      breathe, a fade) is followed on its frame by the inside of a wide
      emitter and over the window by its rim (the texels with less than
      4 px of it under their footprint), by a source thinner than about
      4 px, and at an exposure that saturates the display. For a sphere
      60 px across flickering by 20% at 10 Hz the glow is off the frame's
      own by up to 10% of its swing at 1536x864 (5% at 3024x1964, 13% at
      960x720, 16-22% at render scale 0.67 / 0.5); it was 54% (§7.8).
    - Bright content with no motion vectors (particles, glass, flowing
      water) under a still camera relies on the guides and the miss count
      alone. On `taa-transparent` with bloom on it shows no glow left
      behind (§7.8); the reactive mask is not used.
    - A thin source in front of a background that is itself above the bloom
      threshold: a frame that misses the source then holds the background,
      a source far dimmer than the texel's recent hits, and the history
      ends there. The result is `CurrentFrame`'s.
    - Below render scale 1 a source far thinner than a render pixel over a
      moving background gains nothing and is 3-7% brighter than with
      `CurrentFrame` (both are far off the reference there, §7.8).
    - Large emitters in a slow orbit are 0.007 further from the reference
      (0-255 mean, `bloom-post` k32: 0.113 → 0.120, MSAA 0.111); held
      still they are closer (0.108 → 0.102).
    - Where the resolved image itself moves by more than the guides'
      tolerance in a still image (19% of its value; a mirror-like edge a
      pixel wide under a small light may), the guides read that as change
      and the blend backs off there. By design; no bundled scene has such
      an edge, so it is not measured.
    `CurrentFrame` is the same source without the average: inside the halo
    ring of a source thinner than a pixel the frame-to-frame change in a
    still image is mean 1.5 p99 7 at 1536x864 (above the flicker gate's
    p99 4 locally, though the whole frame passes), the halo's brightness
    swinging 3-5% over the 8 frames. `Resolved` loses most of the glow of
    thin sources (a 1-px line at HDR 50 keeps 16% of its halo at 1536x864
    and 51% at 3024x1964, a 2-px glint 77% and 46%; the "12-25%" this
    document gave before was the drop in the halo ring's display-linear
    brightness, which includes the floor under the glow), and at 3024x1964
    its halo is less steady than `CurrentFrame`'s. In Dreidel Derby, with
    the resolved source, a respawned coin's spawn glow (which the game
    fades out over about 20 frames) was absent under TAA while no AA, MSAA
    and the reference showed it; the coin's rim itself was right from its
    first frame.
  - **Depth of field** runs before the resolve by default
    (`TaaDofOrder::BeforeResolve`, §1, §3.12), on this frame's HDR render,
    so out-of-focus highlights keep their energy. With `AfterResolve` it
    reads the resolved image: on Dreidel Derby's title screen the
    brightest defocused menorah cups then have 2-9% less energy (18-20% in
    the earlier, window-based measurement), with no streak and nothing out
    of place, and slightly defocused edges flicker (§1).
- **Depth of field before the resolve, below render scale 1.** The blur is
  computed at render resolution, so its speckle is coarser and blurred
  silhouettes are a little less exact: whole-frame error on Dreidel Derby's
  title at 0.67 is 1.351 against 1.307 with `AfterResolve` (the
  out-of-focus highlights themselves are closer: menorah 3.96 against 4.64).
  A sub-render-pixel bright source out of focus can also come out a few
  percent too bright (the first title cup 105%, a 1-px line on
  `bloom-post@thin@dofstill` 111%): its disc carries the energy of the
  render samples that hit it, and over the 8-frame jitter cycle a feature
  0.67 render pixels wide is hit by 5 or 6 of the 8 phases (0.63 or 0.75
  instead of 0.67); the reference averages 64. The same quantisation drops
  isolated sub-render-pixel features in sharp images (next item). With
  `AfterResolve` the same disc loses 4-9% instead.
- **A transparent-pipeline HUD is not blurred by depth of field** with the
  default `BeforeResolve`: it is drawn after the resolve, at output size,
  and the blur ran before it. With no AA (and with `AfterResolve`) the
  effects pass blurs it by the depth of the scene behind it. Deliberate: a
  HUD should stay sharp. Opaque-path HUD meshes are in the HDR render and are
  blurred as with no AA (`taa-hud@dof`, error against the reference on the
  panel 0.834, no AA 1.012).
- **A transparent-pipeline HUD does not bloom** with the default bloom
  source (`Stabilized`, nor with `CurrentFrame`): it is drawn after the
  resolve and bloom reads the HDR render from before it. With no AA, MSAA, and TAA with `Resolved` a
  bright HUD element (above the bloom threshold) glows. Opaque-path HUD
  meshes bloom as before.
- **Upscaled thin detail.** Isolated features smaller than a render pixel
  still drop out of a still image sometimes: 4.3% at 0.67, 7.3% at 0.58,
  14.5% at 0.5.
- **Opaque-path HUD below scale 1** is rasterised at render size and soft
  (§3.8): at 0.67 its pixels differ from a TAA-off render by 0.829 on average
  (worst frame 0.984, max 132, just under the < 1 bound), against 0.018 at
  native. Transparent-pipeline
  HUD meshes are sharp.
- **Hook-drawn geometry** writes no vectors and no reactive value (§5).
- **A render-scale step** restarts the volumetric froxel history and SSR's
  temporal accumulation (about ten frames to re-converge). It costs +0.1 to
  +0.6 ms of CPU on the step frame (render targets, bind groups) and a few ms
  of GPU on that frame and the next (§7.6).
- **Time-reading materials were always reactive (fixed in 0.46.8).** `Auto`
  marked any custom material whose WGSL reads `frame_globals`, and any
  material a clip drives, as reactive. An earlier note here measured that
  marking the dreidel bodies stable "changed nothing" (mid-round 0.421
  against 0.427); that was on frozen, converged frames, where a reactive
  weight of 0.2 still converges. In motion it cost the dreidels most of
  their anti-aliasing (§7.7). `Auto` now leaves both stable (§2.6).
- **The resolve costs 1.54 ms** (1.83 ms on `taa-thin`) at 1920x1435
  output with the default `DepthMotionAndId`; 1.47 / 1.64 ms at
  `DepthAndMotion`, 1.23 / 1.30 ms at `Depth` (§1, "Choosing the TAA
  options"). The plan targeted 0.6 ms; the bar it was replaced by is "cheaper
  than MSAA 4x in Dreidel Derby" (§7.6). Where the `DepthAndMotion` time goes,
  measured by removing each part in round 2 (`kitchen-sink`, `taa-thin`):
  disocclusion 0.31-0.42 ms (two static reprojections, up to 8 footprint
  loads, about 10 depth linearisations, the motion test about 0.06);
  Catmull-Rom history 0.19; the clip-box floor's curve and inverse
  0.07-0.09; the display curve elsewhere 0.01-0.03; the rest (tile loads, 3x3,
  clip, blend, two stores) about 0.6. The id level adds the id test's loads,
  the own-object second sum over the 3x3, the tile's visibility loads and the
  8 B/px copy.
- **The 32-byte fallback** on a device with fewer than 10 storage buffers per
  stage loses vertex-hook motion (those meshes are reactive instead), and
  below 6 also skin, morph and per-instance motion (§3.10). With 10 or more
  its vectors match the geometry path's (§7.3).
  Two of the overlay's cases are verified only indirectly: no bundled scene
  has a masked (alpha-tested) deforming mesh (the identity test needs no
  alpha test, and masked meshes use the plain uniform-meta variant), and no
  bundled scene writes instance transforms (the instanced variant was checked
  with harness-side instance motion, `?mode=overlay-parity&move-instances`).
- **Once per jitter cycle**, static edges see a burst of false disocclusions
  at the largest jitter step (the 3x3 and the previous 2x2 are point samples
  at different sub-pixel positions). It passes the flicker gate and was left
  as is.
- **`rg16float` vectors** resolve to about 1/2048 of their length: 0.24 px on
  a 272 px teleport. Every non-teleport frame is within ±0.02 px.

## 7. Measured

Hardware and method unless noted: M1 Max, Chrome, the `taa-tests` harness
(`examples/taa-tests`) on the `taa-*` scenes of `examples/test-scenes`, 960x720,
fixed timestep and seeds. Colour errors are mean absolute differences on the
tonemapped, display-encoded image in 0-255 units. Gate thresholds are the
ones in `docs/plans/taa-final-round/verification.md`, unrelaxed unless
stated. Unless a row says otherwise, every number is from the round-2
renderer `34b6dc92` (the resolve of §3.5) with the shipped tuning, harness
`e82b11e7`, Chrome 158 at DPR 2. The display-linear reference decides (§7.1); the Karis-weighted one is shown
beside it. §7.3's overlay table and §7.5's sweeps were measured on the
round-1 resolve and are kept for the decisions they support.

### 7.1 The reference, and which space decides

A reference frame for frame `k`: freeze time at `k`, render 64 jittered frames
with TAA off (64 Halton phases) and average them with the resolve's kernel.
That is what a perfect TAA converges to at that instant, for any scene and
any frame. At scale below 1 the reference is at full resolution.

Two averaging spaces were tried. Averaging in display-linear space, the
converged TAA image at the `taa-orbit` stop view sits at 1.185 from the
reference: the stop test (< 1) could not pass against it even with a perfect
history. Averaging with the resolve's own Karis weights (tonemapped space)
puts the same image at 0.819. Round 1 let the Karis-space reference decide
("what a perfect TAA converges to with the resolve's weights"). The gap was
the resolve's, not the reference's: averaging Karis-weighted colour biases
high-contrast edges. Since round 2 the resolve averages in the display's
space (§3.5), and the `taa-orbit` stop view reads 0.344 against the
display-linear reference. **Decision (round 2):** the display-linear
reference decides, which is 05's literal reading and now also the resolve's
own space; the Karis-weighted result is reported next to it.

The reference's own floor (64 reference phases against an 8-phase resolve
model): 0.450 on `taa-thin`, 0.114 on `taa-motion`.

Method deviations from 05:

- **Reprojection error** uses 64-phase supersampled frames warped with a
  Catmull-Rom filter, with masks for mixed-coverage pixels and for content
  without vectors, and a coverage requirement (≥ 50% of drawn pixels and of
  each moving object). The literal variant (no-AA frames, nearest warp)
  fails on aliased content even with exact analytic vectors (`taa-orbit` k90
  3.26 / p99 35, `instancing-stress` 8.07 / 68): that is the aliasing floor of
  the method, not a vector error.
- **Trail oracle.** To separate "TAA is wrong" from "no method can do this",
  an oracle with perfect disocclusion (it knows exactly which pixels were
  revealed) runs on the same frames.
- `lod-nanite`'s bundle has no `clusters.bin`; the `taa-cluster` scene
  replaced it.

### 7.2 Native gates

Final head (renderer `ec35a6fd`), 960x720, every frame, 64-phase references;
the full record with every log line is the round-3 gate record (the team's
report, `gates-record.md`; round 2's beside it).

| Gate | Scene | Threshold | Measured (linear, decides) | Karis | Verdict |
|---|---|---|---|---|---|
| Vectors, analytic and reprojection | every scene, both paths | \|v − v_exact\| ≤ 0.02 px; mean < 2, p99 < 12 | 120/120 lines on each path | | PASS |
| Motion-history self-check | 48 scenes, 120 frames | 0 mismatching bytes | 0 | | PASS |
| History burst / density / reset | `taa-motion`, `prefab-skinned-morph` | clean self-check, exact vectors | 3/3 | | PASS |
| Trail mean | `taa-motion` | band mean < 2, every frame | 2 of 208 frames: k31 3.79, k211 2.39, where the oracle reads 3.81 and 2.17 (the band is all first-frame pixels) | 5 frames | FAIL (oracle floor) |
| Trail mean | `taa-reveal` / `taa-skin` | same | worst 1.750 / 1.384 | 2.612 / 1.778 | PASS / PASS (Karis FAIL / PASS) |
| Trail max, as written | all three | max < 16 | 89 / 74 / 50 | 76 / 69 / 47 | FAIL (oracle 18-39) |
| Trail max, restated | `taa-motion` / `taa-reveal` / `taa-skin` | ≤ max(MSAA, no AA) on the same frame | over on 11 / 4 / 37 frames; TAA alone 4 / 2 / 3 (round 2: 9 / 2 / 5) | TAA alone 11 / 2 / 0 | FAIL |
| Ghost persistence (round 3) | 9 scenes | no ghost (a) event longer than one frame in the trail band or static areas | see "Ghost classification" below | | see below |
| Stop | `taa-motion` / `taa-orbit` | mean < 1, 8 frames after stopping | 0.187 / 0.296 | 0.674 / 0.970 | PASS (Karis too; round 2 `taa-orbit` Karis 1.006) |
| Cut, flagged / unflagged (guard) | `taa-cut` k120 / k240 | first frame vs TAA-off < 3 | 2.620 / 2.183 | same | PASS |
| Pan | `taa-orbit` strafe | every frame < 3 | worst 0.858 | 1.234 | PASS |
| Converged | `taa-thin` | TAA < MSAA 4x | 0.560 (MSAA 5.525) | 1.839 | PASS |
| Flicker | 17 scenes | mean f2f < 0.5, p99 < 4 | worst `taa-thin` 0.300 p99 2, `taa-transparent` 0.291 p99 3 | | PASS 17/17 |
| HUD | `taa-hud` | HUD px vs TAA-off < 1 | worst 0.018, max 1 | 0.018 | PASS |
| Transparent trail, band ∩ content | `taa-transparent` | mean < 2, max < 16 | TAA worst 7.67 (avg 2.96); MSAA 8.44 (avg 4.71); no AA 16.78 | 8.57 | FAIL (every mode) |
| Transparent trail, restated | same | average ≤ MSAA's, worst ≤ no AA's | 2.96 ≤ 4.71, 7.67 ≤ 16.78 (round 2: 4.66, 11.85) | 4.18 ≤ 6.22, 8.57 ≤ 18.06 | PASS |
| Transparent, content's own trail | `taa-transparent` | mean < 2, max < 16 | TAA worst 1.88 (avg 0.81); MSAA 5.64 (avg 3.20) | 2.63 | FAIL (every mode) |
| Content's own trail, restated | same | as above | 0.81 ≤ 3.20, 1.88 ≤ 5.69 (round 2: 1.01, 3.84) | 1.34 ≤ 3.09, 2.63 ≤ 5.41 | PASS |
| TAA-off baseline | 6 scenes × MSAA/SMAA/none × 2 frames | bit-exact to 0.45 | 36/36, max diff 0 (against a set recorded from a build itself 36/36 against 0.45) | | PASS |

Converged image on the other scenes (INFO, not gate scenes; TAA / MSAA,
linear): `taa-motion` 0.225 / 2.051, `taa-orbit` 0.839 / 3.184, `taa-reveal`
0.209 / 1.770, `taa-transparent` 0.511 / 2.867, `taa-hud` 0.799 / 2.584,
`taa-cut` 0.216 / 2.847, `taa-vertex-hook` 0.305 / 1.567, `taa-cluster`
0.373 / 1.071, `instancing-stress` 0.759 / 0.948, **`taa-skin` 0.174 / 0.173
(level)**.

Static false disocclusions (30 still frames, Rejection view): no pixel is
flagged on all 30 frames in any of 15 scenes; the once-per-cycle burst
remains (e.g. `taa-motion` max 1 px, `taa-orbit` 423, `taa-thin` 1008 on the
burst frame).

**Ghost classification** (`?mode=ghost-track`, every pixel of every frame;
(a) = history kept and more than 16 worse than both no AA and the oracle, or
MSAA where it moves; events follow a pixel along its motion). Events longer
than one frame / all events (longest), and `ghost-region`: TAA's mean error
over the region against MSAA 4x's and the oracle's, at the default
`DepthMotionAndId`. "History kept" is alpha < 0.985 (raw view 15): every
reactive value is capped at 0.99 because 1.0 marks a HUD pixel, so a fully
reactive pixel stores 252/255 = 0.988 in the `r8unorm` mask and shows this
frame only. The cut was 0.99 until the final record, which gives both:

| Scene | Trail band | Static areas | Region error, trail band: TAA / MSAA / no AA | Static: TAA / MSAA / no AA |
|---|---|---|---|---|
| `taa-motion` | 1 / 20 (4): k211, §6 | 0 / 0 | 0.529 / 3.771 / 3.762 | 0.163 / 1.876 / 1.876 |
| `taa-reveal` | 0 / 2 | 0 / 0 | 0.403 / 4.263 / 4.318 | 0.163 / 1.888 / 1.903 |
| `taa-skin` | 0 / 5 | 0 / 4 | 0.938 / 0.813 / 0.388 | 0.046 / 0.022 / 0.017 |
| `prefab-skinned-morph` | 0 / 2 | 0 / 0 | 0.704 / 0.913 / 1.525 | 0.030 / 0.007 / 0.011 |
| `anim-skinned` | 0 / 2 | 0 / 0 | 0.992 / 1.006 / 2.020 | 0.030 / 0.008 / 0.014 |
| `particles` | 0 / 0 (0.99 cut: 0 / 6) | 0 / 0 (0 / 34) | 0.892 / 0.795 / 1.790 | 0.030 / 0.008 / 0.014 |
| `taa-transparent` | 0 / 5 (0.99 cut: 2 / 109, particle edges, §6) | 0 / 65 (0 / 305) | 0.437 / 0.653 / 0.981 | 0.273 / 2.364 / 2.476 |
| `taa-thin` | 3 / 91 (2): a thin moving rim, §6 | INFO 448 / 5562 (4): jitter-cycle shimmer | 2.786 / 14.762 / 14.780 | 0.514 / 5.008 / 5.667 |
| `taa-orbit` | INFO (camera only) | INFO | 0.415 / 3.928 / 3.912 | 0.142 / 1.571 / 1.563 |

`ghost-region` passes on every verdict region (TAA ≤ the larger of MSAA's
and the oracle's on the same still pixel-frames). TAA's mean is above MSAA's
on `taa-skin`'s and `particles`' trail bands and on the static areas of the
skinned and particle scenes, where every mode is within 0.05 of the
reference and the oracle itself reads 0.11-0.30.

The other rows are the same at both cuts within a few events. Per level
(0.99 cut), trail-band events longer than one frame (`taa-motion` /
`prefab-skinned-morph` / `anim-skinned` / `taa-skin` / `taa-thin`):
`Depth` 266 / 2 / 1 / 17 / 105, `DepthAndMotion` 26 / 1 / 1 / 0 / 8,
`DepthMotionAndId` 1 / 0 / 0 / 0 / 3.

### 7.3 Fallback path (`PrepReconstruction`, forced on the M1)

On the final resolve (round 3), forced fallback with the overlay: vectors
120/120; every gate line equals the geometry path's to three decimals (trail
`taa-motion` 3.791 against 3.793, `taa-skin` 1.384 max 50 on both; stop
`taa-motion` / `taa-orbit` / `instancing-stress` / `taa-skin` /
`taa-vertex-hook` 0.187 / 0.296 / 0.419 / 0.073 / 0.162; converged `taa-skin`
0.174, `taa-vertex-hook` 0.305, `instancing-stress` 0.759; flicker equal).
The table below was measured on the round-1 resolve when the overlay was
built; its comparisons between the paths hold.

With the velocity overlay (§3.10), 960x720, the M1's 10 storage buffers
(`TaaFallbackOverlay::All`):

| | Geometry target | Fallback, overlay | Fallback, no overlay (before it; a limit below 6 measures the same) |
|---|---|---|---|
| Vectors (`?mode=vectors`, 120 lines) | 120/120 | 120/120 | 103/115 |
| `taa-vertex-hook` analytic max, k30 / k60 | 0.00155 / 0.00151 px | 0.00029 / 0.00030 px | 2.14 / 2.11 px (hook motion absent) |
| `prefab-skinned-morph` reprojection, k30 / k60 | 1.4771 / 1.4261 | 1.4775 / 1.4265 | 7.563 / 6.051 |
| `taa-skin` reprojection, k30 / k60 | 0.1772 / 0.1128 | 0.1772 / 0.1128 | 0.4961 / 0.4817 |
| `instancing-stress` reprojection, k30 / k60 | 1.8466 / 1.9037 | 1.8465 / 1.9037 | 1.8465 / 1.9037 |
| Per-pixel against the geometry path (`overlay-parity`, 30 frames) | | max 0.0003-0.009 px, none over max(0.02 px, 1 rg16float ulp) | `taa-skin` max 14.1 px |
| Instances moved every frame (`instancing-stress`) | | max 0.00097 px | max 0.65 px |
| Trail `taa-skin`, worst mean / max | 1.979 / 135 | 1.979 / 135 | 9.555 / 96 |
| Trail `prefab-skinned-morph` | 10.590 / 110 | 10.590 / 110 | 10.590 / 105 |
| Stop `taa-skin` / `prefab-skinned-morph` / `taa-vertex-hook` | 0.0966 / 0.1835 / 0.4172 | 0.0966 / 0.1835 / 0.4172 | 0.0905 / 0.1702 / 0.4172 |
| Converged `taa-skin` / `taa-vertex-hook` / `prefab-skinned-morph` | 0.1925 / 0.6344 / 0.2873 | 0.1925 / 0.6343 / 0.2873 | 0.2442 / 0.6953 / 0.3309 |
| Flicker `taa-vertex-hook` (others unchanged) | 0.0770 | 0.0770 | 0.1139 |

The vectors are the geometry path's to within its `rg16float` rounding (the
fallback stores `rg32float`); every gate line equals the geometry path's to
three decimals. Rigid scenes draw nothing in the overlay and their fallback
frames are bit-identical with and without it. The meshes that were reactive
now keep their history: converged error drops on all three deforming scenes,
`taa-skin`'s worst trail mean drops from 9.555 to 1.979, and the stop error
of `taa-skin` / `prefab-skinned-morph` rises by about 0.01 (all far below the
bound), as on the geometry path. With the WebGPU default limit (8),
`taa-vertex-hook` keeps the no-overlay numbers and the skinned scenes get the
overlay's.

The overlay's own pixels: a depth-EQUAL test would have lost 0.75-1.67% of
them (the two pipelines' depths differ by ulps); the shipping compare loses
none (debug check over all 48 bundled scenes, 40 frames each).

Cost at 1920x1435 (busy window, median of 3 runs), forced fallback minus
geometry target: `taa-skin` +0.096 ms with the overlay against +0.179 ms
without it (the reactive seed it replaces cost more), `kitchen-sink` +0.013
against −0.078, `instancing-stress` (no overlay draw) +0.075 against +0.080.
The overlay's draws by repeat-N (N = 1 against 32): 0.007 ms on `taa-skin`,
0.016 on `taa-vertex-hook`, 0.022 on `prefab-skinned-morph`, 0.015 on
`kitchen-sink`. That leaves out the pass's own setup (a read-only depth
attachment); the fallback-minus-native figures above bound the total.

`inverse(M)` as the transpose of the normal matrix against a per-pixel
inverse: prep pass 1.118 ms against 1.142 ms at 1920x1435 (repeat-N), equal
within noise.

### 7.4 Upscaling gates

Relaxed thresholds per 05 §4.5 (1.5x at 0.67, 1.75x at 0.58, 2x at 0.5) for
converged, pan and stop; stop is INFO at scale (its floor is the upscaled
converged image). Sharpening 0. Full-resolution references; linear decides,
Karis in parentheses.

| Gate | Scene | 0.67 | 0.58 | 0.5 | Verdict |
|---|---|---|---|---|---|
| Converged (MSAA 5.525) | `taa-thin` | 1.254 (2.150) | 1.783 (2.536) | 2.679 (3.265) | PASS, below 1x MSAA at every scale |
| Converged (INFO) | `taa-orbit` (MSAA 3.184) | 2.036 | 2.637 | 3.555 | above 1x MSAA at 0.5 |
| Converged (INFO) | `taa-motion` (MSAA 2.051) | 0.551 | 0.775 | 1.132 | |
| Converged (INFO) | `taa-reveal` (MSAA 1.770) | 0.539 | 0.667 | 0.922 | |
| Pan | `taa-orbit` | worst 2.329 (2.534) | 2.934 (3.139) | 3.764 (3.963) | PASS (FAIL at the unrelaxed 3 at 0.5) |
| Flicker | `taa-thin` | 0.297 p99 2 | 0.297 p99 2 | 0.280 p99 2 | PASS at the literal native bound |
| Flicker | `taa-orbit`, `taa-motion`, `taa-reveal` | ≤ 0.122 p99 1 | ≤ 0.113 p99 1 | ≤ 0.102 p99 1 | PASS |
| Stop (INFO) | orbit / thin / reveal / motion | 0.819 / 1.122 / 0.426 / 0.413 | 1.206 / 1.672 / 0.522 / 0.626 | 1.768 / 2.553 / 0.753 / 0.976 | under the relaxed bound except `taa-thin` at 0.5 |
| Scale change 0.67 → 0.5 → 0.67 | `taa-orbit` | no frame > 3: worst 3.900 @k82 | | | FAIL (literal) |
| Scale change, restated | `taa-orbit` | pop +0.626 (bound +1.5); settled +0.008 (bound +0.25) | | | PASS |
| Isolated-detail dropout (INFO) | `taa-thin`, 4822 px | 4.4% | 7.3% | 14.6% | |
| Trail (INFO) | `taa-motion` / `taa-reveal` | worst 6.28 / 5.15, max 123 / 177 | | | |
| Phase 3 (INFO) | `taa-transparent` band ∩ content / own trail | 26.6 / 11.5 | | | above MSAA and no AA (native) |
| HUD | `taa-hud` | worst 0.984, average 0.829, max 132 | | | PASS (< 1) |

The literal scale-change failure is the 0.5 steady state under orbit (a
constant-0.5 run is itself above 3), not a reset pop: the switched run is at
most 0.626 above a constant-scale run at the same scale and frame (on the
up-step frame), and within 0.008 of it from 8 frames after each step.

### 7.5 The sweeps behind the shipped values

| Value | Sweep | Chosen |
|---|---|---|
| `max_history_moving` 1 (round 3; 2 in round 2) | round 2, default 4: `taa-orbit` stop 1.144, pan 1.483, motion flicker 0.057; 2: 1.079, 1.206, 0.075; 1: stop 1.035. Round 3 (on the round-3 resolve), 2 → 1: moving-region error `taa-motion` 2.52 → 2.20, `taa-orbit` 1.20 → 1.06; strafe shimmer 1.21 → 1.06; pan 1.006 → 0.858 (2.495 → 2.329 at 0.67); stop `taa-orbit` 0.343 → 0.296; still-image flicker unchanged | 1 |
| `motion_edge_speed` 0.5 (round 3; was 2.0) | slow silhouettes kept part of their history and ghosted for 15-45 frames at 2.0 | 0.5 |
| `reactive_particles` 1.0 (round 3) | coverage-based, not scaled by alpha; at `alpha · 0.3` soft sprite skirts kept a stale colour for up to 32 frames | 1.0 |
| `reactive_lines` 0.3 | 1.0: `taa-transparent` moving-region ghost pixel-frames 184,562 → 15,633, still-image flicker 0.291 → 0.372 p99 3 → 4 (fails) | 0.3 |
| `edge_release` 0 | 1.0: `taa-motion` trail events longer than one frame 1 → 0; flicker `taa-thin` 0.301 → 0.323, `instancing-stress` 0.105 → 0.151; resolve +0.07 / +0.23 ms | 0 (off) |
| `motion_edge_alpha` 1.0 (was 0.6), `CLIP_ALPHA` 1.0 (was 0.5) | combined with the above: `taa-motion` trail 3.23 (ring 12.24, contact 5.06), stop 1.063, pan 1.195, motion flicker 0.102 | 1.0 / 1.0 |
| `reactive_transparent` 0.3 (was 0.8) | whole-image static flicker of `taa-transparent` at `reactive_material` 0.2: 0.1 → 0.27 (p99 3), 0.3 → 0.30 (3), 0.5 → 0.32 (4), 0.8 → 0.36 (4); particle trail avg 8.1 at 0.8, 9.8 at 0.3 (MSAA 6.12) | 0.3 |
| `reactive_material` 0.2 (was 0.6) | 0.4 fails flicker (0.51-0.61) | 0.2 |
| Reactive clip-box narrowing | tried, settled on none (scale 1.0) and removed | none |
| `mip_bias_extra` 0 | `taa-thin` at 0.67: 0 → 3.158, flicker 0.376 p99 4; −0.25 → 2.977, 0.424 p99 4; −0.5 → 2.994, 0.483 p99 6; −1 → 3.348, 0.629 p99 9 | 0 |
| Preset sharpening 0.25 | `taa-thin` at 0.67: 0 → 3.158 / 0.376; 0.15 → 2.940 / 0.391; 0.25 → 2.795 / 0.403; 0.35 → 2.669 / 0.417 | 0.25 |
| Upscaling history cap 16 × pixel ratio | 0.67: cap 24 → flicker 0.376 p99 4, stop 1.930, pan 2.689; cap 35.6 → 0.328 p99 3, 1.970, 2.698. 0.5: cap 24 → 0.484 p99 5; 48 → 0.379 p99 4; 64 → 0.352 p99 4, stop 3.927, pan 4.580 | ratio-scaled |
| Still γ widening 0.8 per unit of (O/R − 1) | 0.67, `gamma_still` 1.25 / 1.75 / 2.5 / 4: isolated features dropped 16.5 / 5.0 / 2.4 / 1.3 %, trail ring 21.3 / 23.8 / 25.9 / 27.2; 0.5: dropped 76.6 / 73.7 / 72.9 / 72.4 % | 1.74 at 0.67, 2.25 at 0.5 |
| Confidence term | near 1 on 95% of the image with the render-pixel kernel; lower with the output-pixel kernel (§3.7) | kept as designed |

The shipped values were checked bit-exact against `?tune=` overrides (10/10).

### 7.6 Frame cost

**Method** (05 §5): M1 Max, Chrome 158, 1920x1435 output (DPR 2), one tab,
nothing else rendering (a shared lock and queue kept other runs off the GPU).
Synthetic scenes (renderer `ec35a6fd`, the default `DepthMotionAndId`): 5
interleaved runs, 120 frames per configuration after 60 warm-up frames, GPU
frame = timestamp span per frame. Frames are submitted back to back and
drained every 4th, so the GPU does not clock down between frames: draining
every frame read light frames 1-1.5 ms high at random. A sentinel
configuration (`kitchen-sink`, no AA) before and after every run read
4.62-4.77 ms, with at most 0.11 ms drift within a run. A pass is timed by
repeating it N times and taking `(T(N) − T(1)) / (N − 1)`, because Apple
GPUs overlap pass timestamps.

| Row (05 §5) | Target | Measured | Verdict |
|---|--:|---|---|
| Velocity target + second vertex evaluation (+ seed, + previous-velocity and previous-visibility copies) | ≤ 0.2 ms | 0.15-0.19 ms, `taa-thin` 0.25, ±0.05 (TAA − no AA − resolve, N=32) | at the target except `taa-thin` |
| Resolve, native 1920x1435 | ≤ 0.6 ms | 1.53-1.55 ms, `taa-thin` 1.83 ms (frame and pass-timestamp slopes, N=8 and N=32) | not met (about 2.5-3x); the bar became "cheaper than MSAA 4x in Dreidel Derby" |
| Resolve, 0.67 → 1920x1435 | ≤ 0.6 ms | 1.46-1.48 ms, `taa-thin` 1.72-1.73 ms (the resolve runs at output size) | not met |
| Dreidel Derby mid-round, TAA native | ≤ 11.5 ms | 13.38 ms (MSAA 4x 15.25, no AA 10.82) | not met as written; the bar became "cheaper than MSAA 4x": met, by 1.87 ms mid-round and 3.05 ms on the title |
| Dreidel Derby mid-round, TAA 0.67 | ≤ 7.5 ms | 8.51 ms paced, 8.32 unpaced | not met as written; 6.7 ms cheaper than MSAA and 2.3 ms cheaper than no AA |
| TAA off | unchanged | synthetic scenes within ±0.053 ms of the round-2 build (12 configurations, A B × 3, mixed signs), which was within ±0.107 ms of 0.45; 36 baseline captures bit-identical; Dreidel Derby no AA / MSAA / SMAA bit-identical to the 0.45.0 build (title and mid-round) and within 0.07 ms of it | met |

Synthetic scenes, GPU frame median (ms; delta against no AA):

| Scene | No AA | MSAA 4x | SMAA | TAA native | TAA 0.67 | TAA 0.5 | 0.67 + RCAS 0.25 | Forced fallback |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| `kitchen-sink` | 4.709 | 5.676 (+0.97) | 4.905 (+0.20) | 6.390 (+1.68) | 5.238 (+0.53) | 4.836 (+0.13) | 5.438 (+0.73) | 6.607 (+1.90) |
| `instancing-stress` | 3.412 | 5.873 (+2.46) | 3.691 (+0.28) | 5.156 (+1.74) | 4.177 (+0.76) | 3.953 (+0.54) | 4.354 (+0.94) | 5.283 (+1.87) |
| `ssr` | 3.857 | 4.556 (+0.70) | 4.035 (+0.18) | 5.582 (+1.72) | 4.453 (+0.60) | 4.017 (+0.16) | 4.624 (+0.77) | 5.695 (+1.84) |
| `taa-thin` | 3.670 | 6.196 (+2.53) | 4.162 (+0.49) | 5.748 (+2.08) | 3.957 (+0.29) | 3.314 (−0.36) | 4.127 (+0.46) | 5.881 (+2.21) |

- Resolve per scene (`kitchen-sink` / `instancing-stress` / `ssr` /
  `taa-thin`): frame slope N=8 1.542 / 1.547 / 1.530 / 1.827 ms, N=32
  1.533 / 1.552 / 1.528 / 1.826 ms; the `Taa` pass-timestamp slope agrees
  within 0.016 ms. At 0.67: N=8 1.475 / 1.474 / 1.461 / 1.723, N=32
  1.462 / 1.469 / 1.461 / 1.734. Round 2's resolve read 1.21-1.26 ms
  (`taa-thin` 1.39-1.41).
- Per disocclusion level (N=8, two reps agreeing within 0.01, `kitchen-sink`
  / `taa-thin`): `Depth` 1.23 / 1.30 ms, `DepthAndMotion` 1.47 / 1.64,
  `DepthMotionAndId` 1.54 / 1.83. `edge_release` 1.0 adds 0.07 / 0.23.
- Where the round-2 resolve's time went (each part removed in turn,
  `kitchen-sink` / `taa-thin`): disocclusion 0.31 / 0.42 ms (two static
  reprojections, up to 8 footprint loads, about 10 depth linearisations; the
  motion test about 0.06), Catmull-Rom history 0.19, the clip-box floor's
  curve and its inverse 0.07-0.09, the display curve elsewhere 0.01-0.03, the
  rest (tile loads, 3x3, clip, blend, two stores) about 0.6. Measured and not
  taken: one precomputed reprojection matrix (at most 0.025 ms, not
  bit-exact), the slope slack from raw depth (no gain), the floor only on
  bright boxes (not exact).
- RCAS (`TaaRcas`): 0.165-0.203 ms.
- Depth of field by `dof_order` (GPU frame, A B × 3, every rep within
  0.07 ms; `kitchen-sink@dof` has most of the frame at the widest disc,
  `bloom-post@thin@dofstill` all of it out of focus):

  | Scene | `AfterResolve` native / 0.67 | `BeforeResolve` native / 0.67 | DoF off native / 0.67 |
  |---|--:|--:|--:|
  | `kitchen-sink@dof` | 17.52-17.59 / 16.30-16.38 | 14.47-14.56 / 7.96-8.02 | 6.44-6.53 / 5.14-5.26 |
  | `bloom-post@thin@dofstill` | 15.11-15.16 / 14.27-14.33 | 12.05-12.11 / 5.83-5.87 | |

  Before the resolve the blur runs at render size (0.45 of the pixels at
  0.67) in its own pass, without the effects pass's post-size depth
  remapping, and is about 3 ms cheaper even at native here. DoF itself is
  the expensive part on such frames (8-11 ms at 1920x1435 with the widest
  discs over most of the frame, after the resolve), so a game that blurs
  much of its frame gains most from `BeforeResolve` with upscaling. With DoF
  off the two orders compile and dispatch the same: `kitchen-sink` 6.44-6.53
  either way. In Dreidel Derby (paced, 3 runs; mid-round / title): native
  `AfterResolve` 12.99 / 16.18 ms, `BeforeResolve` 13.04 / 16.32; 0.67
  8.36 / 10.84 and 8.23 / 9.24. Mid-round nothing is defocused (the play
  lens is f/64) and the frames are bit-identical between the orders.
- Reactive seed: no timestamp of its own; round 1 bounded it at 0.03-0.04 ms
  by repeat-N.
- Forced fallback (`PrepReconstruction`, with the velocity overlay) against
  the geometry target: +0.11 to +0.22 ms.
- TAA native against MSAA 4x: cheaper on `instancing-stress` (−0.72) and
  `taa-thin` (−0.45), dearer on `kitchen-sink` (+0.71) and `ssr` (+1.03).
  TAA 0.67 is cheaper than MSAA on all four (−0.10 to −2.24) and +0.29 to
  +0.76 ms above no AA.
- Zero cost off (A = the round-2 build, B = `ec35a6fd`, A B × 3): all 12
  no-AA / MSAA / SMAA configurations within ±0.053 ms with mixed signs. Round
  2 measured that build within ±0.107 ms of v0.45.0.
- Resolution governor (round 2, `kitchen-sink`, 0.67 ↔ 0.5 every 120 frames,
  five runs, two with per-span CPU splits): CPU `render()` median 0.60 ms; a
  step frame 0.7-1.2 ms (render-target and bind-group rebuilds, light-culling
  buffers), the frames after it 0.5-0.8 ms. On the GPU the step frame and the
  next read a few ms above the median under this method's idle-clock noise
  (±2 ms).

**Dreidel Derby** (the real game, the same machine, canvas 1920x1435, the
game's own stats: the renderer's whole-frame GPU timestamp span, averaged over
2.5 s windows; median of run medians; 5 interleaved runs paced, 3 unpaced;
0.45 = the same game source built against awsm-renderer 0.45.0):

| | Mid-round paced | Mid-round unpaced | Title paced | Title unpaced |
|---|--:|--:|--:|--:|
| 0.45 no AA | 10.75 | 10.88 | 14.24 | 14.19 |
| 0.45 MSAA 4x | 15.24 | 15.24 | 19.65 | 19.66 |
| 0.45 SMAA | 11.14 | 11.22 | 14.84 | 14.77 |
| No AA | 10.82 | 10.83 | 14.20 | 14.16 |
| MSAA 4x | 15.25 | 15.20 | 19.67 | 19.68 |
| SMAA | 11.19 | 11.21 | 14.80 | 14.74 |
| TAA native | 13.38 | 13.33 | 16.62 | 16.53 |
| TAA 0.67 | 8.51 | 8.32 | 11.06 | 11.03 |
| TAA 0.5 | 7.87 | 6.44 | 9.22 | 9.21 |

Renderer `ec35a6fd`, a natural-size window on the built-in display at DPR 2
and 120 Hz, the game's resolution slider at 80%. The whole session read
0.1-0.4 ms above the session before it, the 0.45 rows included, so compare
within the table. With TAA off the game costs what it did on 0.45 (within
0.07 ms) and its frames are bit-identical.

Per disocclusion level (paced, 3 runs; mid-round / title):

| | `Depth` | `DepthAndMotion` | `DepthMotionAndId` |
|---|--:|--:|--:|
| TAA native | 12.69 / 16.05 | 13.14 / 16.27 | 13.33 / 16.63 |
| TAA 0.67 | 8.03 / 10.56 | 8.28 / 10.87 | 8.56 / 11.17 |

**Why native TAA costs 2.5 ms more than no AA here, and saves only 1.9 ms
against MSAA.** TAA native shades every pixel once, as no AA does, and then
adds its own work; it does not make the scene cheaper to draw. Measured in the
game (mid-round / title; TAA native minus no AA = 2.56 / 2.42 ms):

| Part | Cost | How measured |
|---|--:|---|
| Resolve | 2.05 / 2.06 ms | the resolve repeated 8 times, slope |
| Velocity target, previous-frame vertex evaluation, previous depth / velocity / id copies | 0.3-0.5 ms | the remainder |
| Reactive seed | ≤ 0.003 / 0.023 ms | the seed repeated 8 times |
| Reactive content (every material marked stable; particles hidden) | −0.12 / 0.00 ms; no measurable change | against TAA |

The resolve is a fixed cost per output pixel: about 15 texture loads for the
3x3 and the tile, 5 bilinear history taps, the disocclusion tests' footprint
loads and two stores, for 2.76 million pixels. It reads 2.05 ms inside the
game's frame and 1.5 ms on the synthetic scenes. MSAA 4x costs this game
4.4 ms mid-round, so TAA native recovers 1.9 ms of that; on a scene where
MSAA is cheap, TAA native is the dearer of the two (`kitchen-sink`, `ssr`
above). The saving comes from the render scale: at 0.67 the scene is shaded on
45% of the pixels and the frame is 6.7 ms below MSAA and 2.3 ms below no AA.
`Depth` is 0.6 ms cheaper than the default level and brings back the
contact-line ghosts (§1).

Run-to-run spread 0.03-0.1 ms (0.3-0.6 ms for the paced 0.67 and 0.5 runs).

**Paced and unpaced.** The display runs at 120 Hz. The game halves its frame
rate to 60 fps when its smoothed GPU time exceeds 7.17 ms (0.86 of the
refresh period), so every mode above ran at 60 fps. A frame that takes 7-8 ms
in a 16.7 ms period leaves the GPU idle for half the time, and the GPU clocks
down between frames: the cheap modes then read high when paced (0.5: 7.87
paced against 6.44 unpaced), with a wider spread. The modes that keep the GPU
busy read the same either way, within 0.1 ms. "Unpaced" is a scratch switch
that draws on every refresh; those numbers are closer to the real GPU cost of
the cheap modes.

**As a player gets it** (the game's own default sizing and resolution
governor, one paced run each, renderer `34b6dc92`; title / mid-round): no AA
12.36 / 11.50 ms (the governor raised the canvas from 1560x1166 to 1800x1346
on the title), MSAA 13.58 / 10.90 at 1560x1166, TAA native 10.66 / 8.85 at
1560x1166, TAA 0.67 10.42 / 8.87 (the governor raised it to 1920x1435).

### 7.7 Converged quality in Dreidel Derby

> **2026-12-03, in motion.** Everything below is measured on frozen,
> converged frames ("for a frame in motion the game is frozen at that frame").
> It does not see what the defaults do to an object that keeps moving: on
> consecutive frames captured from the running game, every moving dreidel
> kept at most a frame or two of history (stepped, crawling silhouettes at
> 0.67), and their body shader was `Reactive` through `Auto` (§2.6). The game
> now sets its own tuning (§2.4, "Scenes where the important objects never
> stop moving") and marks the body shader stable. Judge motion on
> consecutive frames, never on a frozen one.

The 05 §4.3 gate on the game itself: Dreidel Derby (scratch build of the game
with debug hooks, renderer `ec35a6fd`; the ghost hunt repeated at
`685d8a91` and, on a fixed jitter phase, at `dbf594df`), canvas 1920x1435, the title screen, a mid-round frame, and
frames captured in motion.

- **Freeze.** The app's poses and camera are no longer read, clips and
  particles advance by 0, and the frame time is pinned. Two captures of the
  same frozen frame were bit-identical, with no AA and with TAA native after
  32 frames from two separate resets (max difference 0, both scenes).
- **Reference.** 64 frames with no AA and the camera jitter
  `jitter_offset(i, 64)`, accumulated by the harness's own reference code
  (`examples/taa-tests/src/reference.rs`). Captures are lossless swap-chain
  readbacks. For a frame in motion the game is frozen at that frame and the
  reference built there.

Mean error against the reference (display-linear, which decides; Karis in
parentheses):

| Mode | Title | Mid-round | In motion, frame 700 | Frame 780 |
|---|--:|--:|--:|--:|
| MSAA 4x | 1.322 (1.295) | 1.918 (1.903) | 1.936 | 1.918 |
| SMAA | 1.127 (1.112) | 1.750 (1.716) | 1.751 | 1.750 |
| No AA | 1.172 (1.154) | 2.014 (1.956) | 2.012 | 2.014 |
| **TAA native, final defaults (`a00f2f69`)** | **0.311 (0.344)** | **0.337 (0.453)** | 0.799 | 0.693 |
| TAA 0.67, final defaults | 1.351 | | | |
| TAA native, `ec35a6fd` (bloom from the resolve, DoF after it) | 1.020 (1.004) | 0.428 (0.532) | 0.866 | 0.793 |
| TAA native, `ec35a6fd`, `DepthAndMotion` | 1.020 | 0.428 | 0.863 | 0.788 |
| TAA 0.67, `ec35a6fd` | 1.437 (1.426) | 0.855 (0.933) | 1.594 | 1.476 |
| TAA 0.67, 64 frames | 1.434 | 0.837 | | |
| TAA 0.67 with sharpening 0.25 (INFO) | 1.429 | 0.923 | | |
| TAA 0.5 (INFO) | 1.915 | 1.391 | | |

**Verdict: PASS** (TAA native below MSAA 4x) on both scenes in both spaces,
and below SMAA and no AA as well, still and in motion. Round 1 read 1.217 on
the title (above SMAA and no AA) and 0.873 mid-round; the difference is the
store rounding and the display-space resolve (§7.1).

- The final defaults differ from `ec35a6fd` by `bloom_source` (title 1.020 →
  0.717, mid-round 0.428 → 0.337) and `dof_order` (title 0.717 → 0.311;
  mid-round unchanged, nothing is defocused there). The rows from `ec35a6fd`
  down, and the mid-round figure in §1's table for 0.67, predate both.
- TAA 0.67 is below MSAA mid-round and in motion, and just above it on the
  title screen (1.351 against 1.322).
- The disocclusion level does not change a frozen frame; it shows only in
  motion.

**Ghost hunt in motion.** 24 consecutive frames (mid-round 688-711, title
159-182), each against its own reference. There is no oracle in the game, so
the test is: a pixel is stale when TAA's error is well above both MSAA's and
no AA's, the reference changed there within 4 frames, and TAA kept its
history.

| TAA native | Stale pixel-frames | Pixels stale 2+ frames | Longest | Events of 2+ frames |
|---|--:|--:|--:|--:|
| Mid-round, round 2's head (`34b6dc92`) | 4,276 | 862 | 11 | 24 |
| Mid-round, `ec35a6fd` | 526 | 83 | 4 | 2 |
| Mid-round, `685d8a91` (new objects) | 515 | 82 | 4 | 1 |
| Mid-round, `dbf594df`, fixed phase | 596 | 119 | 4 | 1 |
| Title, round 2's head | 18,246 | 2,636 | 14 | 138 |
| Title, `ec35a6fd` | 14,662 | 1,901 | 14 | 109 |
| Title, `685d8a91` | 15,646 | 1,980 | 12 | 97 |
| Mid-round, TAA 0.67, `ec35a6fd` | 2,845 | 567 | 5 | 22 |
| Title, TAA 0.67, `ec35a6fd` | 38,402 | 6,601 | 10 | 314 |

**Caveat: jitter phase.** The jitter index advances on every drawn frame,
the frozen ones before a sequence included, so each capture session of the
game started on one of the 8 jitter phases: three sessions of one build
differed on about 500,000 pixels. Every row above except the fixed-phase one
is a statistic over one arbitrary phase, and the moving-frame errors in the
quality table are too; differences of a few percent between builds are
within that noise (the same build read 658 and 596 stale pixel-frames on two
phases). The frozen-frame errors, the frame times and the no AA / MSAA /
SMAA comparisons are not affected. The fixed-phase row resets the history on
the first advanced frame; two such sessions are bit-identical. The harness
(`examples/taa-tests`) always starts from a reset.

What the events are, from the frames:

- **Gone: the trail.** Round 2's worst event, a band about 1 pixel wide
  behind a dreidel sliding past a letter tile for 17 frames (no pixel more
  than 6), is not there at the default level or at `DepthAndMotion`.
- **Fixed: a coin that pops in.** The game shows a respawned coin one frame
  before it moves it into place and never resets its motion history, so the
  coin started on the history of what was behind it. `reactive_new_objects`
  (§1) flags the coin on the frame it first draws and again on the frame it
  jumps: on the fixed-phase run the coin's pixels are flagged on frame 690
  only and read a history of one frame from frame 691. In the coin's tile,
  pixels more than 32 levels off the reference on frames 690-693: TAA 56 /
  56 / 54 / 73, no AA 88 / 84 / 82 / 84, MSAA 67 / 61 / 65 / 56.
- **Remaining, mid-round: the coin's spawn glow is missing.** The one event
  still counted is the strip just outside the coin's bright rim. The game
  gives a new coin a glow that fades over about 20 frames; no AA, MSAA and
  the reference show its bloom halo (82 rising to 155 towards the rim on
  frame 690, bare table 76), and TAA at `dbf594df` shows none (71-79). The
  cause is the next item's; `TaaConfig::bloom_source` (§1, §6) is the fix.
- **Title: out-of-focus highlights were dimmer; fixed by `dof_order`.**
  With depth of field after the resolve every flagged pixel on the
  defocused menorah was darker than the reference, none brighter where a
  highlight used to be, so nothing lagged or trailed: the resolve averages
  in display space, a very bright thin highlight loses its energy above
  white there, and DoF then spread the smaller energy (18-20% less local
  highlight energy on the brightest cups; MSAA about 7%, no AA none). With
  DoF before the resolve (`BeforeResolve`, now the default; fixed jitter
  phase, pass D): frozen title error 0.717 → 0.311 (0.309 before the pass's store was rounded) (MSAA 1.322, no AA
  1.172), the menorah 2.48 → 0.85 (MSAA 3.12, no AA 2.34), highlight energy
  in a 128-pixel window on three cups 1051 / 1306 / 696 → 1153 / 1417 / 710
  (reference 1150 / 1408 / 710), frozen flicker 0.255 p99 4 → 0.199 p99 3
  (menorah tile 1.11 p99 16 → 0.79 p99 9), title orbit stale pixel-frames
  11,487 → 2,067 (events of 2+ frames 66 → 18, longest 8 → 5). The
  in-focus table differs by at most 2 levels between the orders. At 0.67:
  title error 1.307 → 1.351, menorah 4.64 → 3.96, cups 1104 / 1308 / 692 →
  1210 / 1421 / 707, flicker 0.310 p99 5 → 0.248 p99 4 (§6). The game's
  HUD is a DOM overlay and identical in every mode. Evidence:
  `title-bokeh-after-vs-before-x4.gif` (report, pass D),
  `docs/taa/dof-order-title-menorah.png`.
- **A staged nudge** (the player's dreidel pushed 30 pixels while touching
  two others): one 2-frame event of 19 pixels; no edge left behind.

**Final head** (`a00f2f69`, fixed jitter phase, the defaults): title 0.311
(DoF after the resolve forced: 0.717), menorah 0.851, cups 1153 / 1417 /
710, frozen flicker 0.200 p99 3 (menorah tile 0.80 p99 9), title orbit hunt
2,044 stale pixel-frames / 17 events of 2+ frames / longest 5; mid-round
0.337, hunt 373 / 2 events / longest 4. The two mid-round events are a thin
dashed board inlay as a dreidel's edge arrives over it (23 pixels, 2
frames) and a thin circle line revealed behind the player's dreidel (18
pixels, 2 frames); both look like the reference at 4x. No AA, MSAA and SMAA
are bit-identical to the 0.45.0 build. Cost, paced, mid-round / title: TAA
native 13.12 / 16.56 ms, TAA 0.67 8.62 / 9.50, MSAA 14.97 / 19.38, no AA
10.69 / 13.99. Not judged by eye in the game: a blurred foreground passing
over a sharp background (the harness's `taa-orbit@dofnear` covers it; §7).

So in the game there is no pixel showing an object where it no longer is.
What differed from the reference for more than one frame was energy in
effects that ran after the resolve: bloom (now `bloom_source`) and depth of
field (now `dof_order`; §6).

### 7.8 Bloom's source under TAA

M1 Max, Chrome, native TAA at the defaults unless a render scale is given,
bloom as `bloom-post` authors it. Two sizes throughout: a 1536x864 canvas in
a 1536x864 viewport at device pixel ratio 1, and a 3024x1964 canvas in a
1512x982 viewport at ratio 2. `bloom-post@thin*` (the harness's variants,
`examples/taa-tests/README.md`): a line 1 px thick at HDR 50 and a glint
2 px across at HDR 50 (sizes at 960x720; 1.2 and 2.7 times that at the two
sizes). "Halo ring": the pixels 4 to 32 px from the source's core at
1536x864, twice that at 3024x1964. "Halo": the ring's display-linear
brightness above the floor's, against a 64-phase reference of the same
frame. Frame-to-frame change is the largest channel difference, 0-255.

**Still image** (`@thinstill`, 32 frames k40-71), line / glint:

| | | `CurrentFrame` | `Resolved` | `Stabilized` |
|---|---|--:|--:|--:|
| 1536x864 | ring change, mean | 1.49 / 1.45 | 0.03 / 0.35 | 0.18 / 0.35 |
| | ring change, p99 | 7 / 7 | 1 / 4 | 1 / 2 |
| | halo against the reference | 99.8% / 100.0% | 15.6% / 76.7% | 99.7% / 99.9% |
| | halo's swing over the frames | 3.0% / 4.8% | 0.4% / 2.0% | 0.3% / 1.4% |
| | whole frame, mean (p99) | 0.049 (1) | 0.011 (0) | 0.014 (1) |
| 3024x1964 | ring change, mean | 0.77 / 0.63 | 1.39 / 0.86 | 0.13 / 0.10 |
| | ring change, p99 | 3 / 4 | 6 / 6 | 1 / 1 |
| | halo against the reference | 100.1% / 100.0% | 50.9% / 46.0% | 100.0% / 100.0% |
| | halo's swing over the frames | 1.1% / 2.5% | 7.7% / 6.9% | 0.4% / 0.5% |
| | whole frame, mean (p99) | 0.025 (1) | 0.027 (1) | 0.012 (0) |

**The halo gate** (`?mode=gate&gates=halo`: every pixel where the reference
with the sources differs from the one without, less the sources; both
sources together), `Stabilized` against `CurrentFrame` on the same frames.
`@thinback` is `@thinstill` with the sources a tenth as thick (well under a
pixel) and the floor sliding under them at 2 px a frame and more:

| | | `CurrentFrame` | `Stabilized` |
|---|---|--:|--:|
| `@thinstill` 1536x864 | halo, mean (lowest frame) | 100.3% (96.9%) | 100.0% (99.5%) |
| | change, mean / p99 | 0.569 / 3 | 0.104 / 1 |
| `@thinstill` 3024x1964 | halo | 100.3% (99.7%) | 100.1% (99.8%) |
| | change | 0.306 / 2 | 0.091 / 1 |
| `@thinback` 1536x864 | halo | 102.5% (82.8%) | 103.4% (101.3%) |
| | change | 1.884 / 30 | 0.279 / 3 |
| `@thinback` 3024x1964 (`&thin=0.5`) | halo | 99.9% (94.3%) | 100.5% (99.4%) |
| | change | 1.158 / 21 | 0.182 / 2 |
| `@thinback` 960x720 | halo | 101.5% (83.2%) | 103.3% (100.9%) |
| | change | 2.721 / 42 | 0.455 / 4 |
| `@thinstill` 1536x864, scale 0.67 | halo | 96.6% (89.9%) | 96.7% (94.8%) |
| | change | 0.821 / 5 | 0.142 / 1 |
| `@thinstill` 1536x864, scale 0.5 | halo | 98.0% (84.5%) | 98.1% (96.4%) |
| | change | 1.124 / 7 | 0.177 / 1 |
| `@thinstill` 3024x1964, scale 0.67 / 0.5 | halo | 98.9% / 98.5% | 98.7% / 98.4% |
| | change, mean | 0.401 / 0.595 | 0.092 / 0.093 |
| `@thinback` 1536x864, scale 0.67 / 0.5 | halo | 106.9% / 137.9% | 110.4% / 148.1% |
| | change, mean | 3.275 / 6.068 | 3.111 / 5.591 |
| the same, sources 3 times thicker | halo | 94.3% / 108.9% | 94.7% / 111.6% |
| | change, mean | 1.642 / 2.395 | 1.407 / 2.338 |

With the first version's logic forced into the shader (one fetch along the
brightest pixel's vector, no memory of the hits), `@thinback` at 1536x864
shows 72% of the reference's halo and a p99 of 20: that is the case the
miss path exists for. Below render scale 1 it gains nothing on a moving
background: the sources are then far thinner than a render pixel, both
prefilters are far off the reference, and `Stabilized` is 3-7% brighter
than `CurrentFrame`.

**Slow orbit** (`@thin`, 0.17 degrees a frame), line / glint. "Change beyond
the reference's" is the frame-to-frame change of the capture minus that of
the reference, in the ring:

| | | `CurrentFrame` | `Resolved` | `Stabilized` |
|---|---|--:|--:|--:|
| 1536x864 | change beyond the reference's, mean | 1.60 / 1.38 | 1.13 / 1.16 | 0.77 / 0.96 |
| | the same, p99 | 9 / 9 | 13 / 11 | 5 / 8 |
| | halo against the reference | 100.0% / 100.0% | 36.4% / 83.4% | 98.3% / 99.3% |
| | ring error against the reference | 1.04 / 0.96 | 50.9 / 10.4 | 1.51 / 0.95 |
| 3024x1964 | change beyond the reference's, mean | 0.81 / 1.19 | 2.22 / 3.06 | 0.68 / 1.18 |
| | the same, p99 | 3 / 6 | 12 / 17 | 3 / 6 |
| | halo against the reference | 100.0% / 100.0% | 38.9% / 43.5% | 99.4% / 99.9% |
| | ring error against the reference | 0.49 / 0.72 | 39.6 / 45.7 | 0.57 / 0.72 |

**Moving sources** (`@thinfast&thinspeed=`, camera still, 16 frames k38-53,
1536x864). Halo: the glint's 3-24 px aperture, the line's 3-32 px band,
above the same view with the sources hidden. "Behind": the capture minus the
reference where the halo was 3 frames ago and is not now, as a share of the
halo (a trail would show here):

| Source, px a frame | `CurrentFrame` halo (change a frame) | `Stabilized` halo (change a frame) | Behind, `CurrentFrame` / `Stabilized` |
|---|--:|--:|--:|
| glint 0.30 | 102.3% (5.0%) | 98.1% (3.2%) | +0.06% / -0.01% |
| glint 0.58 | 96.6% (5.6%) | 95.9% (5.2%) | -0.14% / -0.17% |
| glint 0.96 | 103.2% (4.6%) | 103.0% (4.6%) | +0.12% / +0.10% |
| glint 1.43 | 99.1% (10.2%) | 99.1% (10.2%) | -0.19% / -0.19% |
| glint 8.0 | 99.6% (5.6%) | 99.6% (5.6%) | -0.57% / -0.57% |
| line 0.18 | 100.2% (1.6%) | 97.0% (0.6%) | 0.00% / -0.03% |
| line 0.35 | 100.0% (1.9%) | 98.7% (1.1%) | 0.00% / -0.04% |
| line 0.55 | 100.3% (1.7%) | 98.3% (1.5%) | +0.01% / -0.05% |
| line 6.1 | 98.4% (2.8%) | 98.4% (2.8%) | -0.67% / -0.67% |

The largest single-frame "behind" at 8 and 6 px a frame is +2.1% / +1.9% of
the halo with either. At 3024x1964 (glint 0.65 and 18 px a frame, line 0.43
and 16): `Stabilized` 100.1% / 98.4% and 100.3% / 100.0%, behind at most
+0.5% in one frame (`CurrentFrame` the same). With `Resolved` the moving
line keeps 0.5-0.7% of its halo and the glint 25-29% (1536x864, 0.2-2.3 px a
frame).

**The sky under camera rotation** (`env-ibl@yaw&bloom=on`: an HDR interior
with a bright window as the sky, the camera turning in place; 1536x864).
At 0.3 degrees a frame (5 px and more) the `Stabilized` captures are
bit-identical to `CurrentFrame`'s on all 31 frames: nothing is kept, so
nothing stays behind. At 0.03 degrees a frame they differ by at most 7 and
the error against the reference within 40 px of the bright sky is 0.63-0.86
against `CurrentFrame`'s 0.63-0.90.

**A source appearing and disappearing** (`@thinflash`: shown at k30, hidden
at k60), halo against its settled value on the frames after each:

| | shown: +0, +1, +2 | hidden: +0, +1, +2, +3, +4 | gone by |
|---|--:|--:|--:|
| `CurrentFrame`, 1536x864 | 101%, 96%, 101% | 0% | +0 |
| `Stabilized`, 1536x864 | 101%, 98%, 99% | 14%, 11%, 8%, 3%, 0% | +4 |
| `Stabilized`, 3024x1964 | 100%, 101%, 100% | 1%, 1%, 1%, 0% | +3 |
| `Stabilized`, 1536x864, scale 0.67 | 95%, 92%, 95% | 10%, 7%, 5%, ., 1% | +8 |
| `Stabilized`, 1536x864, scale 0.5 | 99%, 99%, 106% | 17%, 13%, 10%, ., 5% | +8 |
| `Resolved`, 1536x864 | 3%, 3%, 3% | 0% | |

This is the one place `Stabilized` is not immediate: the guides half see a
thin source go (its trace in the resolved image is faint), and what is left
ends when the texel's run of misses is two longer than any it had. One frame
only (`@thinfirefly`, shown on k30 alone): 101% on that frame, then 1.8%,
1.1%, 0.6%, 0% at 1536x864 and 0.2%, 0.1%, 0.1%, 0% at 3024x1964.

**Bright to bright** (`bloom-post@pulse`: a sphere's emissive 50 → 500 at
k40 and back at k70, camera held; the image's level between the two
plateaus, `CurrentFrame` / `Stabilized`, 1536x864):

| EV | k40 | k41 | k70 | k71 |
|---|--:|--:|--:|--:|
| -4 | 0.998 / 0.998 | 1.000 / 0.999 | 0.002 / 0.003 | 0.002 / 0.001 |
| 0 | 0.998 / 0.998 | 1.000 / 1.000 | 0.000 / 0.001 | 0.001 / 0.001 |
| +4 | 0.998 / 0.998 | 1.000 / 0.999 | 0.000 / 0.001 | 0.001 / 0.000 |

At 3024x1964 and EV 0 the same (0.999 / 0.999, 0.000 / 0.000). Both steps
are followed on their own frame at every exposure. (At +4 EV the display is
white at both levels and the guides see nothing; the level of the hits does.
Before that test the glow was still at 68% of the step five frames after
it there.)
`bloom-post@chase` (a 20x emissive gain running along three spheres, 6
frames on each, five rounds: a bright pattern travelling over geometry that
does not move, as a scrolling emissive texture does): the image's energy is
within 0.2% / 0.2% / 0.3% of `CurrentFrame`'s swing on the worst frame at EV
-4 / 0 / +4, and the two differ by 0.023 / 0.022 / 0.001 a pixel on average.

**Bloom off and on** (`gates=offon`: off from k30 to k59 while the camera
orbits, on at k60): the first frame is bit-identical to `CurrentFrame`'s at
960x720, 1536x864 and 3024x1964 (no stale history is read).

**GPU cost** (`?mode=frame-cost&variants=taa-cur,taa-res,taa-stab&busy&runs=6`,
the variants interleaved within one page load; median GPU frame, and the
`Bloom` pass's share):

| | `CurrentFrame` | `Resolved` | `Stabilized` | added |
|---|--:|--:|--:|--:|
| `bloom-post` 1536x864 | 3.523 ms (0.227) | 3.566 (0.253) | 3.603 (0.330) | +0.08 ms |
| `bloom-post` 1536x864, scale 0.67 | 3.494 (0.218) | | 3.570 (0.328) | +0.08 |
| `bloom-post` 3024x1964 | 9.494 (0.687) | 9.562 (0.835) | 9.810 (1.099) | +0.32 |
| `ssr-arena` 1536x864 | 4.867 (0.224) | | 4.915 (0.279) | +0.05 |
| `ssr-arena` 3024x1964 | 14.189 (0.736) | | 14.298 (0.879) | +0.11 |

`bloom-post` is a bright scene: nearly every texel is above the bloom
threshold and takes the nine guide taps. `ssr-arena` is a dark arena, where
most texels stop after the plain prefilter.

**What was tried and not kept.**

- A Karis average over the prefilter's five 2x2 groups (the usual cure for
  bloom fireflies), on `CurrentFrame`: the ring's frame-to-frame change in
  the still image did not move (1536x864: mean 1.47 / 1.25, p99 7 / 7) and
  the halo fell to 88.7% / 94.5%. It dims a bright source whether or not
  the jitter hit it, so the phases still differ.
- Guides with a tolerance of 0.08 / 0.32 (6% / 25%): the 2-px glint's ring
  changed by 0.70 a frame (p99 5) instead of 0.35, and at 3024x1964 the
  line's by 0.43 instead of 0.13. The resolve's output around a thin source
  moves by that much on its own.
- The tighter tolerance on frames that miss the source only, or dropping the
  history when the resolved image is flat under the footprint: both end a
  removed thin source's glow on the next frame, and both cost `@thinback`
  12-16% of its halo. Over a moving background the resolve shows a thin
  source only on the frames that hit it.
- A window of 16 frames below render scale 1: `@thinstill` at scale 0.67 /
  0.5 changes by 0.115 / 0.107 a frame against 0.142 / 0.177, and a removed
  source's glow lasts up to 20 frames against 8.
- Counting a frame that holds a dimmer source as four misses: a slowly
  moving line lost 8% of its halo (its dimmer phases dropped the history
  its brighter ones averaged with).

**Gates** at 960x720, 0.46.11 (`CurrentFrame` default) → now:

| Gate | 0.46.11 | now |
|---|--:|--:|
| `flicker:bloom-post` | 0.055 p99 1 | 0.014 p99 1 |
| `flicker:bloom-post@thin`, `@thinstill` | 0.086 p99 2 | 0.017 p99 1 |
| `flicker:ssr-arena` (bound: 0.5, p99 < 4) | 0.526 p99 6, FAIL | 0.232 p99 4, ratchet (0.25, p99 4) |
| `converged:bloom-post` (k32, in a slow orbit; MSAA 0.111) | 0.113, FAIL | 0.120, ratchet (0.125) |
| the same instant held still | 0.108 | 0.102 |
| `converged:bloom-post@thin` (held still) | 0.143 (0.141) | 0.151 (0.114) |
| `converged:bloom-post@thinstill` | 0.093 | 0.064 |
| `converged:ssr-arena` | harness error, FAIL | INFO, not run (no lockstep reference) |
| `halo:bloom-post@thinstill`, `@thinback`; `offon:bloom-post@thin` | | PASS, PASS; PASS |

Determinism 9/9, hooks 4/4, AA toggle 5/5 and the TAA scenes' converged and
flicker gates 6/6, before and after; the bloom scenes' converged and flicker
gates 5/8 before and 7/7 now (two by ratchet, one no longer counted).
`baseline-check` against captures of 0.46.11: 46/48, the two that differ
being `bloom-post` with TAA (max 4); no AA, MSAA, SMAA and TAA on the five
scenes without bloom are bit-identical.

**Found on the way: bloom at its default parameters was invisible.** The
bloom uniform's first upload was skipped when the configuration equalled the
values the buffer's CPU copy is seeded with (threshold 1, knee 0.5,
intensity 1, scatter 1), so the GPU buffer stayed zeroed and the combine
multiplied by an intensity of 0. In any AA mode, since the upload was made
conditional; a scene that changed any of the four was not affected (every
bundled scene with bloom does). Fixed: the first write always uploads.
`env-ibl` with `&bloom=on` showed it: no AA with bloom on was bit-identical
to bloom off.

**A wide emitter changing by less than a factor of 2** (`gates=follow`: the
bloom scene's 60-px sphere at 50x white, camera held; `@flicker` +-20% at
10 Hz, `@breathe` at 1 Hz, `@fade` in over 30 frames). The level of the
pixels that change, `Stabilized` against `CurrentFrame` (the truth for a
wide emitter), worst frame as a share of the level's swing (mean over the 85
frames in brackets):

| | flicker | breathe | fade |
|---|--:|--:|--:|
| Without the flat-footprint and broad-guide rules, 1536x864 | 54.3% (30.5%) | 29.5% (16.0%) | 14.3% (4.7%) |
| 960x720 | 12.7% (6.8%) | 8.6% (3.9%) | 2.3% (0.7%) |
| 1536x864 | 9.7% (5.8%) | 7.1% (3.4%) | 1.9% (0.6%) |
| 3024x1964 | 5.4% (3.1%) | 4.1% (1.8%) | 0.8% (0.3%) |
| 1536x864, render scale 0.67 | 16.4% (8.5%) | 9.6% (4.7%) | 2.7% (0.9%) |
| 1536x864, render scale 0.5 | 21.7% (9.1%) | 12.5% (4.8%) | 2.8% (0.9%) |

What is left is the emitter's rim (the texels with less than 4 px of it
under their footprint), a share that shrinks as the emitter covers more
pixels. A broad-guide tolerance four times tighter changed nothing (9.5% /
7.0% / 1.9%).

**Bright content with no motion vectors** (`gates=novec`:
`taa-transparent` with bloom on at a threshold of 0.5: a particle fountain,
glass and flowing water under a still camera, the backdrop sliding behind
them). `Stabilized` against `CurrentFrame` on every frame k30-120: pixels
differ by mean 0.081, p99 1, max 13 at 1536x864 (0.065, p99 1, max 9 on
k30-60 at 3024x1964), and the image's level by 0.00004 on average. The
largest differences are on the frame the backdrop starts to move, over its
checkerboard; nothing is left behind the particles. The reactive mask is
therefore not used.

**With those rules in, nothing else moved**: the halo gate (1536x864:
`@thinstill` 100.1%, 0.106 p99 1; `@thinback` 103.4%, 0.279 p99 3; the other
sizes and scales within 0.1 of the table above), `offon` bit-identical at
the three sizes, the flash (14%, 11%, 8%, 3%, 0), the firefly, the speed
sweep (95.9-99.6%), the pulse and the chase are the numbers above, and the
cost is +0.09 ms at 1536x864 and +0.31 ms at 3024x1964 on `bloom-post`
(3.534 → 3.619, 9.504 → 9.811), +0.03 ms on `ssr-arena` at 1536x864 (at
3024x1964 that load's frame medians were noisier than the difference; the
bloom pass's share is +0.14 ms). Gates at 960x720: determinism 9/9, hooks
4/4, AA toggle 5/5, TAA scenes 6/6, bloom scenes 7/7, `halo` 2/2, `offon`
1/1, `follow` 3/3, baseline-check 46/48 as before.

Not measured: Dreidel Derby (the frozen title menorah of
`docs/plans/taa-final-round`, and a dark scene with mirror-like thin edges,
where the resolved image's own shimmer may exceed the guides' tolerance).
