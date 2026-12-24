# Release notes 0.49

## 0.49.3

- **Surfaces facing exactly -Z are lit from the right side** (#233). The
  G-buffer stored that normal as +Z, so such faces came out nearly black.
  Normals with z < 0 and x or y exactly 0 were bent by up to 90 degrees. If you
  tilted a mesh to work around it, you can undo that.
- **Normal maps and anisotropy close to -Z.** Within about a degree of -Z the
  stored tangent came back turned, by any angle in the worst case.
- **Normals and tangents of small meshes.** A mesh scaled unevenly to about a
  thousandth of its size got wrong normals, and one scaled below 1e-4 lost its
  authored tangents.
- **Sheen** no longer raises a slightly negative number to a power at the centre
  of a highlight, which can give a NaN pixel.
- **Curve frames stay perpendicular to the curve** however finely it is sampled.
  Turns under 0.8 degrees per sample were skipped, and the error added up. Sweeps
  and instances along a curve that climbs or falls can change shape slightly.
- **`clamp` in a displace formula** no longer crashes when its bounds are
  swapped.

## 0.49.2

- **`set_active_camera` changes only the view.** It also changed the camera that
  the saved project and the exported bundle start with, so looking through
  another camera for a screenshot changed what shipped. To choose the start
  camera, pass `save_with_project: true` or use the viewport's camera menu.
  Projects that name an `active_camera` keep it.

## 0.49.1

The library crates have the same code as 0.49.0. What changed is around them:

- **The built scene editor is part of the GitHub release**, as
  `awsm-renderer-scene-editor.tar.xz`. So a project can run the editor that
  matches its renderer without building it. See `docs/RELEASING.md`.
- **`screenshot_scene` waits up to a minute for a frame** (`canvas_pixels` and
  `canvas_stats` too). It gave up after about 2 seconds, and on a machine
  without a GPU it said "no image available".

## 0.49.0

0.49 is a minor version because it changes source compatibility (see
Breaking).

## New

- **Buffers the app writes on the GPU.** `AwsmRenderer::add_gpu_written_buffer`
  adds a buffer that the app's own compute passes write and that custom
  materials read through a buffer slot (`set_material_gpu_buffer`), in the
  vertex hook too: simulated cloth, ropes, crowds, with no readback. The
  binding is per material, so two materials of one definition can read
  different buffers. With `history` the renderer keeps what the last frame
  drew, and TAA has correct motion vectors for a surface that only the hook
  moves. See `docs/dynamic-materials/contract-vertex.md` and `examples/cloth`
  (`task cloth`).
- **Vertex hooks and alpha windows read buffer slots**, CPU words included,
  with the `extras_load_*` helpers the fragment already had. No shader stage
  binds more than 10 storage buffers, which is what Chrome grants on Apple
  GPUs.
- **`AwsmRenderer::set_mesh_local_bounds`** replaces the box a mesh is culled
  by, for hooks that move it outside its authored shape.
- **TAA's fallback path needs one storage buffer less** for exact motion
  vectors of skinned, morphed and instanced meshes: 6 per stage instead of 7.

## Fixed

- **The transparent pass swapped UVs and vertex colours** on meshes that list
  their UVs first, which `add_raw_mesh` does (#226). `material_uv` returned part
  of the colour and `material_vertex_color` the UVs; built-in transparent
  materials were affected too. If your WGSL works around the swap, remove the
  workaround.
- **Editing a skinned mesh's weights no longer changes its clones.** The clones
  read the original's copy.
- **A CPU buffer slot that changes length** left the other materials of its
  shader reading the old place.
- **An edit of a CPU buffer slot uploads its own words only.** Uploads used to
  cover everything between the first and the last change.
- **A failed bind-group rebuild is tried again.** It used to be forgotten, and
  the pass kept its old bindings.

## Breaking

- `DynamicMaterial::buffers` holds `Option<DynamicBufferBinding>`: wrap words
  in `DynamicBufferBinding::Words`.
- `DynamicMaterialContext::buffer_slice` takes the slot's binding and returns
  `Option<BufferSlice>`.
- `ExtrasPool` lost `write_gpu` and `upload_stats` (words are uploaded when
  they are assigned), and `assign_or_update` is private: use
  `upload_dynamic_material_buffers`. `ExtrasPoolError` changed.
- `BindGroupCreate::DeformDataResize` replaces `GeometryMorphTargetValuesResize`
  and `SkinJointIndexAndWeightsResize`. `AwsmDynamicMaterialError` has new
  variants, `Mesh` a new public field, `local_bounds`.
- `Skins::new`, `Morphs::new` and `MorphData::new` are private, and
  `Skins::joint_index_weights_upload_stats` is gone. In the upload statistics
  `meshes.deform_data` replaces `meshes.skins.joint_index_weights` and
  `meshes.morphs.geometry.values`.
- Morph values and skin weights share one storage buffer: the WGSL bindings
  `geometry_morph_values` and `skin_joint_index_weights` are now `deform_data`.
- `TAA_OVERLAY_STORAGE_BUFFERS` is 6 (was 7), and `TaaFallbackOverlay` follows.

## Behaviour to know about

- CPU words in a buffer slot are still stored per material definition: two
  materials of one definition with different words overwrite each other. Only
  GPU-written buffers are per material.
- `Mesh::world_aabb` follows `local_bounds` when they are set, so picking a
  camera distance or a selection box from it gives the larger box.
