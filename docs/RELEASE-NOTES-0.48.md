# Release notes 0.48 (unreleased)

Not released yet: the workspace version is still 0.47.0. It has to be a minor
version, because it changes source compatibility (see Breaking).

## New

- **Textures the app writes on the GPU.** `Textures::add_gpu_written` adds a
  pool texture that a compute pass or a copy fills, and that materials sample
  like any other, in the vertex hook too: simulated sand, water, snow.
  `Textures::gpu_written_texture` gives the texture and layer to write. Adding
  another of the same size and format destroys and replaces that texture (the
  contents are kept), so fetch it again after such a commit. See
  `docs/dynamic-materials/contract-vertex.md`.
- **Helper functions in custom materials.** `MaterialRegistration::wgsl_helpers`
  is module-scope WGSL that the fragment, alpha and vertex windows share. The
  contracts used to contradict each other on where helpers go; there was no
  place that worked. The editor and the scene format don't carry it yet.
- **`AwsmRenderer::app_gpu_timing`** times the app's own passes, submitted
  before `render()`, next to the renderer's (`docs/PROFILING.md`).
- **`AwsmRenderer::swap_visible_mesh`** swaps two versions of one surface
  without TAA dropping its history.

## Fixed

- **`commit_load` compiles the shadow pipelines** once a light casts. An app
  that didn't know to call `ensure_shadow_pipelines_compiled` had no shadows,
  one warning in the console, and parts of the scene darkened by reading empty
  shadow maps. A light switched to casting without a commit still needs the
  call; until then it now simply shines without a shadow.
- **A cutout (`alpha_wgsl`) that samples a declared texture compiles.** Its
  `material_sample_<name>` helpers were declared twice.

## Breaking

- `MaterialRegistration` has a new required field, `wgsl_helpers`
  (`None` keeps the old behaviour). Fold it into `wgsl_hash`.
- New variants: `ImageData::GpuWritten`, `AwsmCoreError::GpuWrittenImage`,
  `AwsmTextureError::GpuWrittenUnsupported`.
- `TexturePoolArray` has new fields; build it with `new` / `new_gpu_written`.
- `DynamicAlphaShaderInfo::texture_helpers` and the matching parameter of the
  two masked fragment templates are gone; `loader_decl` carries the helpers.
- `GpuTimestamps::begin_frame` is no longer public.

## Behaviour to know about

- An app with a casting light that never called
  `ensure_shadow_pipelines_compiled` now gets its shadows, and their cost. A
  shadow pipeline the driver rejects now fails the commit.
- Timestamps an app takes from `renderer.gpu_timestamps` before `render()` are
  now reported (they were dropped), and count toward the `"Frame"` time.
