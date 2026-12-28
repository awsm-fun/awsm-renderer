# Release notes 0.51

0.51 is a minor version because some public internals have changed (see Breaking).
Nothing is drawn differently.

## 0.51.0 (not released yet)

Less GPU memory on the default path, for the same picture. In a game with 670 meshes:
233 MB instead of 293 on a phone (1350 x 450), 303 instead of 446 with its larger scene
at 960 x 540.

- **The geometry buffers take what the geometry needs.** Each mesh had a block of a
  power of two, and the buffer doubled when it was full, so up to three quarters
  of it could be empty. Now a block is as long as its data, and a full buffer grows by an
  eighth to a quarter. The same goes for morph targets, skin weights and the
  reflections' triangles. Their copies in CPU memory shrink with them.
  `Preallocation` gives what you ask for, no longer a power of two.
- **Memory that is freed is found again.** The allocator behind these buffers lost sight of
  part of what was removed. A scene that keeps loading and unloading made its buffers
  double again and again: after exchanging a quarter of the game's meshes 20 times, a
  gigabyte for 154 MB of geometry. It is 178 MB now. This helps materials, skins, morph
  weights and instances as well, whose blocks are still powers of two so that they can grow.
- **A mesh that is too much for the device is an error.** Growing the geometry pool past
  `maxStorageBufferBindingSize` or `maxBufferSize` made buffers or bindings the GPU
  rejects. Now adding the mesh fails with `AwsmMeshError::BufferCapacityOverflow`, as it does
  when CPU memory runs out. The limit is the same on both paths. So a scene on the forward path whose
  geometry is larger than one storage binding (128 MB by default) and that has no
  alpha-tested shadows used to draw, and now needs a device with a higher limit.
- **The prep pass has a layer for each UV and vertex color set the meshes have.** It
  always had 4 and 2, together 64 bytes for every pixel: 127 MB at 1920 x 1080. A
  scene with one of each needs 47 MB, one without vertex colors 16 MB. The first mesh with
  more sets than any before it has these two textures replaced.

### If your app loads while it runs

A scene that is loaded in one go pays for its buffers once, as before. One that adds meshes over
many frames replaces the geometry buffers about three times as often, because they grow in smaller steps, and
uploads about twice as much for it: for 146 MB in 670 frames, 29 replacements and 1 GB instead of
9 and 0.5 GB. If you know how much is coming, say so with `Preallocation`: then the buffers have that size from the start.

### Breaking

Only for code that builds the renderer's passes itself. The scene loader and apps that draw through
`AwsmRenderer` need no change.

- `RenderTextures::views` and `RenderTexturesInner::new` take the number of UV and color sets, which `MeshMeta::prep_sets` has.
- `prep_uv` and `prep_vcolor` of `RenderTexturesInner`, and their views, are no longer options.
- `max_prep_uv_sets` and `max_prep_color_sets` are gone from the templates of the opaque and the prep
  pass: the shaders ask the textures how many layers they have.
