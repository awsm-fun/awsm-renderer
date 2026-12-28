# Release notes 0.50

## 0.50.3 (not released yet)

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
  `maxStorageBufferBindingSize` or `maxBufferSize` made an invalid buffer. Now adding the mesh
  fails with `AwsmMeshError::BufferCapacityOverflow`, as it does when CPU memory runs out.
- **The prep pass has a layer for each UV and vertex color set the meshes have.** It
  always had 4 and 2, together 64 bytes for every pixel: 127 MB at 1920 x 1080. A
  scene with one of each needs 47 MB, one without vertex colors 16 MB. The first mesh with
  more sets than any before it has these two textures replaced.

Some internals that happen to be public changed: `RenderTextures::views` and
`RenderTexturesInner::new` take the number of sets, and the fields `prep_uv` and `prep_vcolor` of
`RenderTexturesInner` are no longer options.

## 0.50.2

- **Custom materials that declare `ibl` work on the forward path.** The forward
  shader left the include out, so a material that called `sample_ibl`,
  `sample_ibl_diffuse` or `sample_ibl_specular` failed to compile, and with it
  the load. The same goes for blended custom materials, on both paths.

## 0.50.1

A first visit compiles fewer pipelines, and more of them at the same time.
Nothing is drawn differently.

- **TAA no longer holds up the start** (#241). With TAA in the builder's
  anti-aliasing, `build()` compiled its pipelines one after another before
  anything else could start, and the resolve a second time with the scene's tone
  mapping. The first `commit_load` now compiles them with the rest. The same
  goes for SMAA, bloom and SSR when the builder turns them on. As a result, a
  device that rejects one of these pipelines reports it from `commit_load`,
  which turns the effect off or falls back to MSAA, instead of failing `build()`.
- **Pipelines that nothing draws with are left out** (#242): the geometry pass's
  `CullMode::Front` variants, a third of its pipelines, and the shadow variants
  of blended materials with a vertex hook. Their geometry variants are compiled
  only when there is a HUD mesh, which is drawn in that pass too.

`GeometryRenderPipelineKeysLevel2` lost its field `front_cull`. It was public, but
nothing handed one out.

## 0.50.0

0.50 is a minor version because `RendererFeatures` has a new field (see
Breaking). Nothing is drawn differently unless you ask for it, except
transparent meshes that used to blend in the wrong order.

## New

- **A forward path for opaque meshes** (#237). `RendererFeatures::opaque_path =
  OpaquePath::Forward` draws them in the pass that draws the transparent ones,
  with the GPU's own MSAA. The visibility buffer and everything that belongs to
  it are not created. For small scenes on phones: few draws, few lights, little
  overlap. In a small game it took 52 to 77% of the GPU time and a fifth of the
  GPU memory, measured on a software GPU. Opaque custom materials compile
  unchanged. Picking, decals, GPU culling, cluster LOD, TAA and SSR need the
  default path. See `docs/FORWARD.md`.
- **`examples/bundle-player` compares the paths**: `?opaque=forward` draws any test scene
  forward, and `?eye=x,y,z` looks at scenes that have no camera.

- **`AwsmRendererBuilder::with_preallocation`** takes memory at the start instead of growing
  into it: starting sizes for the geometry buffers, and the shadow maps to make in
  the first frame. For games that know what they will need. The defaults are
  small, see the memory points below.

## Fixed

- **Transparent meshes are sorted by distance again** (#238). With reverse-Z, the
  default, and a perspective camera, every mesh got the same distance, so they
  blended in any order. Opaque meshes are drawn front to back again too, which
  saves shading.
- **Replaced GPU buffers are destroyed** (#235). They stayed until the garbage
  collector ran, 165 MB of them right after start-up. (Left to it: TAA's copy of
  the previous frame, and a few tiny readback buffers.) An app that replaces
  buffers of its own can use `AwsmRendererWebGpu::retire_buffer` and
  `replace_buffer`.
- **A running scene can outgrow every buffer.** Some passes kept reading the old one
  after too many transforms, texture transforms or materials were added.
- **Shadow maps are made when a light first needs them** (#236), each kind for itself. All
  of them together are 576 MB at the default sizes, and a scene without shadows
  paid for them. The first frame with a new kind of shadow-casting light
  allocates its map.
- **The geometry buffers start at 2 MB instead of 192**, on the GPU and in wasm memory,
  and double when they are full. A game that needs more from the start says so
  with `with_preallocation`.
- **The page on transparent custom materials says what the renderer does** (#239): return
  premultiplied color, `vec4(color * alpha, alpha)`. The blending has not
  changed. If a material of yours was written to the old page and looks too bright, this
  is why.

## Breaking

- `RendererFeatures` has the field `opaque_path`. Code that lists every field adds
  `opaque_path: OpaquePath::Visibility`, or ends with `..Default::default()`.
- `AwsmError` has the variant `ForwardUnsupported`: a `match` that lists every variant
  needs it.
- Internals that happen to be public: `Materials::new`, `Meshes::new`, `geometry_kind`, `TransparentMeshPipelineRequest`,
  `ShaderCacheKeyMaterialTransparent`, `drop_edge_shadow` and the setter for a single mesh's
  transparent pipeline take more. `ShaderCacheKeyRenderPass` and `ShaderTemplateRenderPass` have the variant
  `ForwardSky`, `RenderPasses` the field `forward_sky`.
