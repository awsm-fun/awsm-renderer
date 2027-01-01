# examples/player-tests — the player-runtime test harness (plan 007)

Loads the baked test-scene **player bundles** from
[`examples/test-scenes/`](../test-scenes/README.md) through the **player**
consumption path — `awsm_renderer_scene_loader::load_scene_for_player` over an
`HttpAssets` source, exactly the shape a shipped web game uses — and runs
scripted runtime checks with machine-readable console output, so an agent can
assert on them headlessly (renderer `tracing::info!` also lands in the browser
console).

Unlike `examples/multithreaded` (the threaded reference app) this harness
embeds the renderer **single-threaded on the main thread** — the editor /
model-tests shape, built on the stable default toolchain. Deliberate: no
COOP/COEP isolation is needed, so the cross-origin bundle fetches from the
test-scenes server work with plain CORS.

## Running

```sh
task test-scenes    # terminal 1 — serves the bundles on :9084 (CORS on)
task player-tests   # terminal 2 — trunk-serves this harness on :9091
```

Open `http://localhost:9091` and read the console. One line per check:

```
PLAYER-TEST <name>: PASS — <detail>
PLAYER-TEST <name>: FAIL — <detail>
…
PLAYER-TESTS COMPLETE: <pass>/<total>
```

URL params: `?bundles=<origin>` (default `http://localhost:9084`),
`?scenes=a,b,c` (filter the per-scene checks), `?stream` / `?streambudget=N`
(cluster-streaming flags for `lod-nanite`, mirroring the editor's — they feed
`RendererFeatures::cluster_streaming_budget`, the loader's budget hook).

## How long a frame takes

`?bench=draws`, `?bench=lights` and `?bench=blend` measure a scene instead of running the checks, and need no
bundles; `three-bench.html?bench=…` (`&renderer=webgl`) draws the first two with three.js. The parameters
are described in [`src/bench.rs`](src/bench.rs), results in [`docs/FORWARD.md`](../../docs/FORWARD.md)
and [`docs/TRANSPARENCY.md`](../../docs/TRANSPARENCY.md).

Build with `--release`, and compare numbers of one machine only. Nothing else may use the GPU, also
no other tab of the page. To measure on a phone: `trunk serve --release`, `adb reverse tcp:9091 tcp:9091`, and
open `http://localhost:9091/?bench=draws` there.

## The checks

Scene list + expectations are parametrized in `src/checks.rs` (`SCENES`).
Every scene gets a **fresh renderer + device** (cold, isolated loads).

| Check | What it asserts |
|---|---|
| `startup-census` | Fresh renderer, empty scene, BEFORE any load: render/compute-pipeline + shader floor under ceilings; the lazy families (decal/cluster/picking) are feature-gated off and bloom/SSR default off, so the recorded floor is the no-lazy-family number (006 axis 1). |
| `load-transaction:<scene>` | kitchen-sink, anim-skinned, lights-many, lod-classic, lod-nanite, instancing-stress, prefab-skinned-morph each cold-load through the loader's single begin→declare-all→commit transaction without error, then render 3 sanity frames. Load ms in the detail. |
| `counts:<scene>` | Materialized node count >0, ≥ the per-scene expectation, ≤ the authored count parsed from the bundle's `scene.toml`; renderer mesh count >0. |
| `instancing` | instancing-stress: steady-state rAF frame time < 20ms over 60 frames while the renderer mesh count stays <10 (3000 instances ride ONE instanced mesh row). |
| `nanite-streaming` | lod-nanite loads + renders under cluster-streaming residency, camera orbiting in/out so the cut re-selects; budget from `?streambudget=N` or the loader default via `RendererFeatures::cluster_streaming_budget`. |
| `prefab-churn` | prefab-static: 20 × `PrefabTemplate::instantiate` → render → `PrefabInstance::teardown`; geometry resources/bytes stay FLAT while instances live (clones share GPU buffers, 006 axis 4) and every count returns to baseline after. Falls back to whole-bundle load/unload ×5 (counts return to empty baseline) if a bundle has no prefab template. |
| `lod-tri-drop` | lod-classic: camera frames the LOD chain's base mesh (from `renderer.lod` + its world AABB — the scene bounds are floor-dominated, and selection is distance-to-object) at 2× its radius, then steps out (8/20/60/200×) until the selection reroutes to a coarser level; asserts the level index rises AND `visible_triangle_count` (the counter the editor status bar reads) drops. |
| `aa-switch-during-load` | Four quads (two blended) declared into an OPEN load; `set_anti_aliasing(none)` before the commit, then live TAA native → TAA 0.67 → MSAA, each with a `commit_load` + 4 frames: every setter and commit succeeds, every transparent mesh has a pipeline, and no GPU validation error is raised. Locks the model tester's `MeshNotFound` on a non-MSAA start with transparent meshes. |
| `gpu-written-textures` | `add_gpu_written`: a written texture keeps its pixels when another of its size is added (the array is reallocated), a new one starts zeroed, and a layer recycled from a removed one is zeroed without moving its neighbours' texture. |
| `shadows-after-commit`, `…:live-light`, `…:forward`, `…:forward-live-light` | A casting light declared before the commit draws its shadow with no other call. One switched to casting live shows no shadow and no false darkening until `ensure_shadow_pipelines_compiled`, then its shadow. On the forward path, the mesh begins to cast only after the commit. |
| `app-gpu-timing` | A compute pass in the app's own encoder, submitted before `render()`, gets a row in `gpu_timing_stats()` and counts toward `Frame`. Passes as "skipped" without `timestamp-query`. |
| `gpu-written-buffers` | `add_gpu_written_buffer`: zeroed at first, then what compute wrote survives the pool growing and the CPU slot beside it being edited (one word at an offset, 33 disjoint words, every word, a longer array); a write to the replaced buffer is a validation error, a removed key is refused, a recycled slice is zeroed. |
| `gpu-written-buffers:moves-<opaque\|mask\|blend>` | Two materials of one shader, each with its own buffer: compute moves their quads apart, and both the pictures and the shadows leave the old place for the new one (blended surfaces cast none). One quad also grows by a different offset per corner. |
| `gpu-written-buffers:bounds` | A quad authored far out of view that the hook moves into it: culled by its authored shape, drawn with `set_mesh_local_bounds`, and back outside once its buffer is removed. |
| `gpu-written-buffers:velocity-<path>` | TAA motion vectors of an opaque and a masked quad under a still camera, on each velocity path: zero in the first frame, `A → B`, zero while the simulation is skipped, `B → C` (the pool grows in between), zero for an announced jump and for a surface at rest. |
| `raw-mesh-uvs-and-colors` | A raw mesh with two UV sets and vertex colours, once in the opaque and once in the transparent pass: `material_uv` and `material_vertex_color` give each its own gradient, the same in both. `:late` adds the mesh to a running empty scene, so the prep textures are replaced by ones with more layers. |
| `normals-survive-the-gbuffer` | An opaque material is given the normal and tangent its quad was authored with, along the axes, with x or y exactly 0, and close to -Z, where the octahedral encoding and the tangent basis have their special cases. Two quads have a small scale: (0.001, 0.001, 0.005) and 1e-5. |
| `forward-live-changes`, `…:no-msaa`, `…:prepass` | The forward path: meshes added, materials swapped, edited, removed and broken, a cutout, a normal map for a material that had none, instancing and an MSAA change on a running scene all show, with no GPU validation error. `:prepass` is the same with `forward_depth_prepass`. |
| `same-on-both-paths`, `…:no-msaa` | Nine PBR materials have the same mean colour on the visibility path and on the forward path: a fine roughness texture, a round shiny surface under a strong lamp, and every detail map. Each also differs from the plain one. |
| `weighted-transparency`, `…:no-msaa`, `…:taa`, `…:forward`, `…:forward-no-msaa` | Two blended quads swap places by a hair: the picture jumps when sorted and doesn't with weighted blended transparency. One layer looks the same with both. The setting, materials, the HUD flag, MSAA and the canvas size change on the running scene. |
| `grade-live-changes` | The colour grade's LUT and shader come, go and are replaced on a running scene. A shader that cannot be used is an error both times it is set, and the next frame has the look from before, with no GPU validation error. |

A failed load fails its dependent checks with a "skipped" detail, so the
total line count is deterministic for a headless driver.

## Numbers

Record census/load-time/frame-time numbers observed on a verified run here,
next to the 006 baselines in `examples/test-scenes/README.md`.
