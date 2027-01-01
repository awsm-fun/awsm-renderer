# Release notes 0.57

## 0.57.0

### The forward path looks like the default one

Two things were missing with `OpaquePath::Forward`:

- **Smoothed highlights**: small and distant shiny detail gets a little rougher, so that it doesn't sparkle while the camera
  moves. Metal with a fine roughness texture, or with tight curves, now has the soft glow it has on the visibility path
  instead of single bright dots.
- **Detail maps** (`secondary_maps`): all five were ignored, without a warning. They now work for blended materials too, on both
  paths.

**Scenes drawn forward look slightly different**: highlights on such detail are softer and broader. It is always on, as on the
visibility path. In the two benchmark scenes of [FORWARD.md](FORWARD.md#what-a-frame-costs) it costs nothing measurable with many lights, and
less than 0.1 ms of GPU time per frame with many draws, on an Apple M1 Max. Phones have not been measured. Detail maps cost nothing in a
material without them. In one that has them, each is one more texture read for every layer that is drawn.

A material whose only normal map is the detail one now gets tangents, on both paths. Without them the detail came out flat or
turned the wrong way. They are made when the mesh is loaded: one that was loaded with another material keeps what it has, as
with any normal map.

`examples/player-tests` has a new check, `?scenes=same-on-both-paths`, that compares the colours of materials on both paths.

Only for code that builds one itself: `ShaderTemplateTransparentMaterialIncludes` has the field `specular_aa`.
