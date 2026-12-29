# Release notes 0.54

## 0.54.0

Reflections of the environment on built-in PBR materials were wrong in two ways. Fixing them changes how scenes look. Look
at yours after updating, first at what is polished: metal, varnish, glazed tiles, clearcoat.

### Smooth surfaces reflect as much as they should

The table PBR uses to weigh the environment was stored upside down, so a polished surface was treated as rough and a rough
one as polished. It also used a formula meant for direct lights. What changes:

- **Polished metal** reflects nearly all of the environment. It used to be 35 to 50%.
- **Varnish, glaze, water and clearcoat** get the strong reflection at shallow angles that real ones have. Seen at 11 degrees,
  a smooth surface reflects about a third of the environment, where it used to be 3%. Head-on it is 4%, before 1.4%.
- **Rough surfaces** that aren't metal lose the pale rim they had at shallow angles. Rough metal stays about as bright as it
  was head-on, and is brighter at shallow angles.

`sample_ibl` in custom materials uses the same table, so it changes too. `sample_ibl_specular` and `sample_ibl_diffuse`
don't.

If a surface now looks too glossy or pale, it was probably tuned against the old picture: raise its roughness, or lower
the `factor` of its `specular` extension.

### Screen-space reflections don't add the environment twice

With SSR on, a smooth PBR surface kept most of its own reflection of the environment and got it from SSR once more. Now
switching SSR on leaves the brightness under an open sky as it was, and a reflected object covers the sky instead of being
added to it. SSR also respects a material's `ior`, `specular`, iridescence and occlusion, which it used to ignore.

Semi-gloss surfaces (roughness from about 0.2) used to get a mirror's reflectivity from SSR. At shallow angles their
reflections are now weaker. If you had damped them with `ssr_mask`, raise it again.

SSR reflects about the mesh's own normal. So with SSR on, a normal map no longer ripples the reflection of a smooth
surface that isn't metal, as was already the case for metal. Set the material's `ssr_mask` to 0 to have the rippled
reflection of the environment instead.

Two SSR settings mean something slightly different:

- `intensity` is how strongly the traced scene replaces the environment: 0 leaves only the environment, 1 is what is
  there. It no longer dims or brightens the environment itself.
- `spread_cutoff` only decides what is traced. A pixel above it reflects the environment.
