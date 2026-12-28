//! Memory to take at the start instead of growing into it.

/// What to allocate right away, for a game that knows what it will need. Set it
/// with [`AwsmRendererBuilder::with_preallocation`](crate::renderer::AwsmRendererBuilder::with_preallocation).
///
/// By default the geometry buffers start small and grow by an eighth
/// to a quarter whenever they are full, and a shadow map is made when a light first needs it. Growing copies
/// what is there and holds the old and the new buffer for a moment, which costs
/// time and memory when a game adds a lot of geometry while it runs.
///
/// ```ignore
/// AwsmRendererBuilder::new(gpu).with_preallocation(Preallocation {
///     mesh_geometry_bytes: 64 << 20,
///     shadow_maps: PreallocatedShadowMaps {
///         directional: true,
///         ..Default::default()
///     },
///     ..Default::default()
/// })
/// ```
///
/// Sizes are rounded up to a multiple of 256 and limited to what the device
/// supports. These are starting sizes: the buffers still grow when they have to.
/// [`Meshes::geometry_pool_used_bytes`](crate::meshes::Meshes::geometry_pool_used_bytes)
/// says how much of the largest one a loaded scene uses.
///
/// Each geometry buffer has a copy of its size in CPU memory as well. Geometry
/// that is added after the first upload goes through staging buffers of three
/// times the size, whether the buffer was preallocated or has grown. Debug
/// builds stop at buffers over 512 MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preallocation {
    /// The indices and attributes (UVs, colors) of every mesh, and the vertices of
    /// those drawn through the visibility buffer. Default 1 MB.
    pub mesh_geometry_bytes: usize,
    /// The indices of the meshes drawn through the visibility buffer. Default 256 KB.
    pub mesh_index_bytes: usize,
    /// Vertices of the meshes drawn in the transparent pass, which on the forward
    /// path are all of them. Default 1 MB.
    pub transparent_geometry_bytes: usize,
    /// Shadow maps to make in the first frame, before any light needs them.
    /// Default none.
    pub shadow_maps: PreallocatedShadowMaps,
}

impl Default for Preallocation {
    fn default() -> Self {
        Self {
            mesh_geometry_bytes: 1 << 20,
            mesh_index_bytes: 256 << 10,
            transparent_geometry_bytes: 1 << 20,
            shadow_maps: PreallocatedShadowMaps::default(),
        }
    }
}

/// The shadow maps to make in the first frame. Their sizes come from
/// [`ShadowsConfig`](crate::shadows::ShadowsConfig).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreallocatedShadowMaps {
    /// The cascades of directional lights.
    pub directional: bool,
    /// The atlas for directional lights with an EVSM cutoff.
    pub directional_evsm: bool,
    /// The atlas of spot lights.
    pub spot: bool,
    /// The cube maps of point lights.
    pub point: bool,
}

/// The size a buffer starts with: `wanted` as a multiple of 256, no larger than
/// `limit` or 1 GiB, to leave room in 32-bit CPU memory, where a copy is kept. Any
/// other size would be replaced at the first write.
pub(crate) fn starting_size(wanted: usize, limit: usize) -> usize {
    const STEP: usize = 256;
    const LARGEST: usize = 1 << 30;
    let largest = limit.clamp(STEP, LARGEST) / STEP * STEP;
    wanted.clamp(STEP, largest).next_multiple_of(STEP)
}

#[cfg(test)]
mod tests {
    use super::{starting_size, Preallocation};

    #[test]
    fn a_starting_size_is_what_was_asked_for_within_the_limit() {
        assert_eq!(starting_size(0, 1 << 20), 256);
        assert_eq!(starting_size(3000, 1 << 20), 3072);
        assert_eq!(starting_size(1 << 20, 1 << 20), 1 << 20);
        assert_eq!(starting_size(700_000, 1_000_000), 700_160);
        assert_eq!(
            starting_size(usize::MAX, (128 << 20) - 1),
            (128 << 20) - 256
        );
        assert_eq!(starting_size(3 << 30, u32::MAX as usize), 1 << 30);
    }

    #[test]
    fn the_defaults_are_used_as_they_are() {
        let defaults = Preallocation::default();
        for bytes in [
            defaults.mesh_geometry_bytes,
            defaults.mesh_index_bytes,
            defaults.transparent_geometry_bytes,
        ] {
            assert_eq!(starting_size(bytes, 128 << 20), bytes);
        }
    }
}
