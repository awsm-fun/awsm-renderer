# Profiling on Apple GPUs: Metal System Trace

The renderer's own GPU timing (`?gputime`, [PROFILING.md](PROFILING.md)) is the
right tool for a live number. On Apple GPUs (every Mac and iPhone), its
per-pass breakdown is not reliable enough to decide what to optimize. This page
covers the tool that is: a Metal System Trace of Chrome's GPU process, with GPU
counters. It also records what it found (see [Findings](#findings-december-2026)).

## Why not WebGPU timestamps

- **Per-pass timestamps change what they measure.** Attaching `timestampWrites`
  to every pass splits and serializes the passes on Metal. In one measurement
  the frame total went from 31 ms to 47 ms with the per-pass breakdown open.
- **Pass times overlap on a tile-based GPU.** A pass's begin/end timestamps
  include time spent waiting on, or overlapping with, other passes. A world
  transparent pass with nothing left to draw still showed 20 ms, and
  "Display" showed 46 ms.
- **The whole-frame span is a wall-clock span,** not GPU busy time.

So use `?gputime=frame` for the total, and the trace below for where the time
goes.

## Tools (`tools/metal-trace/`)

Requires Xcode command-line tools (`xcrun xctrace`) and Python 3.

```
tools/metal-trace/trace.sh <name> [gpu-pid | profile-substring] [seconds]
tools/metal-trace/counters.sh <name> <encoder-index:label>... [-- gpu-pid | profile-substring]
```

- **`trace.sh`** records a Metal System Trace of one Chrome GPU process. It
  prints the median and 10th-percentile duration of every Metal encoder,
  across the frames that share the most common encoder sequence.
  - Frames that overlap a stretch where the GPU ran below its Maximum
    performance state are skipped; they inflate every pass.
- **`counters.sh`** records Metal GPU Counters for one second and averages
  each counter over chosen encoders' time windows.
  - Counters include compute occupancy, the ALU, last-level-cache, texture
    and buffer limiters, TLB miss rate, and read/write bandwidth.
- **`xtimeline.py`** prints counters over time inside one encoder window. Use it
  to tell a uniformly slow kernel from a few slow dispatches.
- **`xtotal.py <trace.xml>...`** compares whole-frame GPU time across captures.
  - Use it when frames do not share one encoder sequence. Dawn splits a frame
    into a varying number of command buffers, so `trace.sh`'s per-encoder table
    covers only the most common shape.
  - Compare the median and p25 columns.

**A trace holds every process's GPU work.** `--attach` only chooses what
the run is named after: WindowServer, the terminal and other browsers are in
the same table. The scripts keep only the traced PID's rows (`xtotal.py`:
`PID=<pid>`).

**Pick the right GPU process.** By default the scripts trace the Chrome GPU
process whose parent was launched by Puppeteer or DevTools-MCP (profile
substring `puppeteer`), so a personal browser is never traced.
- Another agent session's DevTools-MCP browser matches the same way. When more
  than one process matches, the scripts stop and list them; pass the PID.
  - To find yours, walk up from your shell to the `claude` process, then down
    to its `chrome-devtools-mcp` and its Chrome.
- Anything else drawing on the GPU, another session's game included, slows
  every pass of yours. Check `pgrep -f type=gpu-process` before trusting
  absolute numbers.
- Close other WebGPU tabs in the traced browser: they share the GPU and the
  encoder list.

## Taking a measurement you can trust

1. **Freeze the scene.** Sim state changes what is on screen, and that moves
   per-pass costs by tenths of a millisecond. In a game, pause it during the
   countdown, when every actor is at its spawn point.
2. **Fix the resolution.** Use a stored user scale so the page's auto-tuner
   cannot move the canvas or the TAA render scale mid-capture.
3. **Expect contention.** Other apps and the window compositor share the GPU,
   and they only ever add time. Compare the p10 column between A/B runs, not
   single frames.
4. **Measure the shipped path.** Measure the mode the app runs (for example
   gameplay, not a title screen with shallow depth of field). The costs can
   differ a lot.

## Mapping encoders to passes

Dawn does not pass WebGPU pass labels to Metal unless Chrome is started with
`--enable-dawn-features=use_user_defined_labels_in_backend`. Without it,
encoders show up as `Compute Command N` / `Render Command N` / `Blit Command N`,
numbered in submission order.

- **Compute passes split and merge.** A compute pass becomes one encoder, but
  Dawn splits it at a storage barrier between dispatches; light culling's
  stage A and stage B are two encoders. Without timestamps, Dawn may merge
  consecutive compute passes into one encoder.
- **Map by experiment, not by order.** Make one pass do double the work
  (dispatch it twice) and see which encoder doubles, or stub it out and see
  which one vanishes. Inferring from the order in `render.rs` mislabelled two
  passes in this investigation.

## Reading the counters

- **One limiter near 100%** (ALU, LLC, texture): that unit is the
  bottleneck; cut its work. Depth of field's gather measured ALU 98.6%.
- **Everything low and compute occupancy low** (about 12–25%): the kernel is
  latency-bound because too few threads are resident to hide memory
  latency. The cause is almost always register pressure: too much live state
  per thread. Cutting ALU will not help; shrinking live state will. The
  material opaque kernel and the TAA resolve both measured this way.
- **High TLB miss rate:** scattered memory access. The opaque kernel's
  per-texture derivative loads showed this.

## Findings (December 2026)

All figures are on an M1 Max, 3024×1720 (Retina 100%), native TAA, a
frozen gameplay frame of Dreidel Derby, using p10 GPU time.

| Pass | Before (ms) | Notes |
|---|---|---|
| Material opaque | 8.69 | Latency-bound: occupancy 15%, ALU 36% |
| TAA resolve | 3.78 | Latency-bound: occupancy 12% |
| Material prep | 3.17 | About 2.2 ms is the key spot's PCSS lookup (12 + 16 taps, wide search radius); cache-limited |
| SSR | 1.87 | Memory-bound |
| Geometry | about 1.05 | |
| Shadow denoise blur (H+V) | 1.0 | |
| Depth of field (f/64, during play) | about 0.2 | Measured by switching it off (`?dev&hide=dof`). It was first put at 0.7 ms by mapping encoders by order, which was wrong. |
| Opaque clear (blit) | 0.55 | |
| Material classify | 0.23 | Not 3 ms: an earlier mapping mistake |
| Light culling | about 0.5 | |

### Changes that measured (output-identical)

Frame total on the same frozen frame went from **22.45 to 20.37 ms** (p10
22.17 to 20.28), on top of the 0.46.2 changes listed first.

- **0.46.2.**
  - SSR carries the previous probe's depth forward (1.87 to 1.49 ms).
  - Without MSAA, the transparent pass draws straight into composite (one
    full-screen blit fewer).
- **Per-UV-set gradients (8.69 to 7.84 ms opaque; occupancy 15% to 17%).**
  - `PbrMaterialGradients` held a `UvDerivs` per texture: up to about 24,
    nearly 100 floats live across material evaluation.
  - Derivatives depend only on the UV set, so UV set 0's are computed once and
    any other set's at its sample.
- **Compile-time gated PBR extension loads.** Absent extensions load nothing.
- **No opaque clear when every pixel is written (about −0.5 ms).**
  - The condition: no HUD this frame, no MSAA, the skybox bucket built, and
    every visible opaque mesh's material bucket built.
- **Spot lights culled by their cone, not only their range sphere (−0.65 ms
  here, with 4 spots).**
  - Light culling (stage B) drops a spot from a froxel when four bounding
    spheres of the froxel's depth sub-slabs all miss the outer cone. The
    bound is padded so it never drops a lit point.
  - `spot_falloff` is exactly 0 outside the outer cone, so surface shading is
    identical.
  - Volumetrics now look the list up at the jittered sample's depth, not the
    slice centre. A cone-culled spot would otherwise vanish from beams at
    slice edges.
- **TAA resolve in two phases (3.78 to 3.30 ms; occupancy 12% to 17%).**
  - Depth picks and disocclusion tests run first; the colour statistics,
    history fetch and clip run after them. About 30 floats of colour state are
    no longer live across the disocclusion section's loads.
  - The sky-velocity helper reads `camera_raw` instead of a by-value `Camera`.
- **The opaque light loop on a compact surface record (7.81 to 7.74 ms here).**
  - `brdf_direct` takes a 17-float `PbrDirectSurface`, built once per pixel
    after IBL, instead of the 60-float `PbrMaterialColor`. Per-light
    invariants are computed once per pixel.
  - The gain grows with the number of lights per pixel.
  - No by-value `Camera` in the opaque kernel.
  - Occupancy stayed at 17%: the kernel's register peak is in material
    evaluation, not the light loop.

- **Half-resolution shadow mask (`[shadows] mask_resolution = "half"`,
  opt-in).** Material prep went from 5.50 to 3.28 ms with contact shadows
  on (one PCSS spot, 24-step SSCS). The upsample is depth-, normal-, mesh- and
  froxel-guarded, and falls back to full resolution where no sample matches,
  so edges keep their shadows. No visible difference on the game's close-ups.
- **Fix: the player scene loader applies `[shadows]`.** It never did, so
  every player-loaded scene ran on the default shadow settings, which turn
  contact shadows off. Dreidel Derby's authored contact shadows cost 2.5 ms at
  full resolution, or about 0.3 ms at half.

### Tried and dropped (no gain)

- **Splitting the opaque kernel into material evaluation and lighting.**
  - Pass A wrote a 16-byte surface record plus radiance after IBL; pass B was
    one lighting dispatch for every split pixel. Materials with clearcoat,
    sheen, anisotropy or diffuse transmission stayed fused.
  - Sponza, 1305×860, all benchmark lights on every pixel:

    | Lights | Fused (ms) | Split (ms) |
    |---|---|---|
    | 0 | 3.88 | 3.83 |
    | 16 | 7.43 | 6.28 |
    | 64 | 9.43 | 8.14 |

  - Dreidel Derby (3024×1720, about 10 lights per pixel, 2 of 9 buckets
    eligible): fused 19.88 ms, split 20.21 ms. Pass A plus pass B was
    6.40 + 0.80 ms against 6.93 ms fused.
  - It helps only with many lights per pixel on plain PBR, and then by about
    15%, so not worth a second shading path. The register peak is in material
    evaluation, which the split does not shorten.

- **Skipping depth of field on frames where no circle of confusion is wider
  than a pixel.** The skip worked, but saved about 0.1 ms, while the
  nearest-depth measurement it needed cost about 0.07 ms in the TAA resolve.
  - A CPU bound from mesh AABBs never fires indoors: a room's AABB encloses
    the camera, so the nearest depth is the near plane.
  - A GPU-measured nearest depth (an atomic in the TAA resolve, a readback
    ring of 6, at most 10 frames stale) did fire on every frame of a still
    scene.
  - Worth revisiting only where depth of field is expensive: shallow focus or
    a large gather.

- Classify: guarded `atomicOr`, dropping the zeroing barrier, pointer access to
  the mesh meta. Classify was not the slow pass.
- A tile-major or interleaved froxel light-list layout.
- Pointer access to the mesh meta in the opaque kernel. The Metal compiler
  already avoided the copy.
- Anisotropic filtering off.
- TAA resolve without its workgroup preload: slower (3.78 to 4.51 ms).
- Prep's shadow-slot array written without a dynamic index: the compiler
  already kept it in registers.
- Skipping shadow lookups where a light's radiance is zero. Not
  output-identical: the shadow denoise blurs across the cone edge, so at a
  hard-edged spot the skipped pixels' 1.0 would lighten the shadow beside
  them. It gained nothing here either.

### Open, ranked

- **Opaque kernel occupancy (7.7 ms, 17%).** The register peak is material
  evaluation. A material/lighting split was measured and dropped (see above).
  - `PbrMaterial` unpacks every `TextureInfo` to about 12 scalars up front.
    Loading each at its sample is the next exact step. It is shared with the
    transparent pass's material code, so the change touches both.
- **PCSS in prep (about 2.2 ms):** a quality/performance trade-off. A
  half-resolution shadow mask with a depth-aware upsample (the denoise blur
  already exists), or a min-depth mip for the blocker search. Both change
  output slightly.
- **The unlabeled 0.7 ms compute encoder** between the transparent pass and
  the TAA resolve is not depth of field (it stays with DoF off). Identify it by
  stubbing passes.
- **Denoise H+V in one dispatch (about 0.3 ms):** blocked by
  read-write-same-texture rules unless readers move to the temporary target.
- **Scene data, not renderer:** light ranges far larger than the room (8–45 m
  for a tabletop) put most of the lights on every pixel.
  - Hiding 13 of 15 lit lights saved 2.75 ms (2.2 ms of it in the opaque
    pass), about 0.17 ms per light.
  - Dreidel Derby merged three neighbouring candle lights into one, keeping the
    summed flicker, and removed three background lights that nothing showed:
    about −0.9 ms.
