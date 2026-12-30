//! Geometry kind — the SINGLE source of truth for "which pass-geometry a material needs".
//!
//! A mesh's geometry kind is a pure function of its material (alpha mode + transmission) plus
//! whether it's a HUD overlay. Historically this decision was duplicated across three places that
//! could disagree (`mesh_buffer_geometry_kind` in the glTF decoder, the
//! `add_raw_mesh` / `add_raw_mesh_transparent` split, and `Materials::is_transparency_pass`), which
//! is what let a mesh's built geometry drift from its routing — the frame-killing
//! `VisibilityGeometryBufferNotFound` class. [`geometry_kind`] is the one function everything funnels
//! through; the load transaction calls it at commit, against each geometry's final bound materials.

use std::borrow::Cow;

use awsm_renderer_core::pipeline::primitive::FrontFace;
use slotmap::new_key_type;

use crate::bounds::Aabb;
use crate::materials::Material;
use crate::meshes::buffer_info::{
    MeshBufferGeometryMorphInfo, MeshBufferMaterialMorphInfo, MeshBufferSkinInfo,
    MeshBufferVertexAttributeInfo,
};
use crate::meshes::morphs::{GeometryMorphKey, MaterialMorphKey};
use crate::meshes::skins::SkinKey;

new_key_type! {
    /// Handle to a registered [`GeometrySource`]. Multiple meshes (different
    /// materials / transforms) bind to one `GeometryKey` and share its GPU
    /// representations — the dedup unit (§1 ③).
    pub struct GeometryKey;
}

/// The retained CPU source for one piece of geometry — enough to pack EITHER
/// pass representation (visibility / transparency) at commit, without re-supply.
///
/// Held only from `register_geometry` until its first `commit_load` consumes it
/// (then dropped — §1 ②). The custom-attribute side (UVs/colors + their layout +
/// the per-triangle index bytes) is pass-INDEPENDENT and pre-built once; the
/// per-pass vertex streams are derived at commit from `positions` / `normals` /
/// `uvs0` / `indices` via [`crate::mesh_pack::pack_visibility_bytes`] /
/// [`crate::mesh_pack::pack_transparency_bytes`]. Both the raw-mesh path and the
/// glTF decoder produce this same struct (source-agnostic, §5).
pub struct GeometrySource {
    /// Per-vertex positions (original, non-exploded).
    pub positions: Vec<[f32; 3]>,
    /// Per-vertex normals — area-weighted face normals computed at register if
    /// the caller didn't supply them. Material-independent, so safe to compute
    /// up front (unlike tangents, which are derived at commit — see §6 step 2).
    pub normals: Vec<[f32; 3]>,
    /// UV set 0, retained so commit can run MikkTSpace tangent generation when a
    /// bound material samples a normal map. `None` ⇒ no tangents (the packer's
    /// synthetic `[0,0,0,1]` fallback, same as today).
    pub uvs0: Option<Vec<[f32; 2]>>,
    /// AUTHORED tangents (e.g. a glTF `TANGENT` attribute). When present, commit
    /// uses these verbatim; when `None` and a bound material samples a normal map,
    /// commit generates them via MikkTSpace from positions/normals/uv0/indices.
    pub tangents: Option<Vec<[f32; 4]>>,
    /// Triangle indices into the per-vertex streams.
    pub indices: Vec<u32>,
    /// Winding of the triangles in `indices`. `Cw` for a mesh that is mirrored by
    /// its transform: the commit turns its triangles around.
    pub front_face: FrontFace,
    /// Pass-independent custom-attribute layout (UVs / colors / …), in
    /// declaration order. Becomes the mesh's `buffer_info.triangles.vertex_attributes`.
    pub vertex_attributes: Vec<MeshBufferVertexAttributeInfo>,
    /// Pass-independent custom-attribute bytes (AoS, one record per original
    /// vertex), pre-packed once and shared by both representations.
    pub custom_attribute_bytes: Vec<u8>,
    /// Pass-independent per-triangle attribute-index bytes (3×`u32` per triangle).
    pub attribute_index_bytes: Vec<u8>,
    /// World-independent local-space AABB (computed from positions).
    pub aabb: Option<Aabb>,
    /// Optional geometry morph-target data (already inserted; shared per geometry)
    /// plus its buffer-layout. Morph deltas are kind-independent (they delta the
    /// base attributes), so they travel with the source and are reattached to the
    /// rebuilt `buffer_info` at resolve. `None` for the raw path.
    pub geometry_morph_key: Option<GeometryMorphKey>,
    pub geometry_morph_info: Option<MeshBufferGeometryMorphInfo>,
    /// Optional material morph-target data plus layout.
    pub material_morph_key: Option<MaterialMorphKey>,
    pub material_morph_info: Option<MeshBufferMaterialMorphInfo>,
    /// Optional skin (rig) for skinned geometry (already inserted; per geometry)
    /// plus its buffer-layout.
    pub skin_key: Option<SkinKey>,
    pub skin_info: Option<MeshBufferSkinInfo>,
}

impl GeometrySource {
    /// Number of original (non-exploded) vertices.
    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }
    /// Number of triangles.
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// The indices and [`attribute_index_bytes`](Self::attribute_index_bytes),
    /// with each triangle turned around when the source is clockwise.
    pub(crate) fn counter_clockwise_indices(&self) -> (Cow<'_, [u32]>, Cow<'_, [u8]>) {
        if self.front_face != FrontFace::Cw {
            return (
                Cow::Borrowed(&self.indices),
                Cow::Borrowed(&self.attribute_index_bytes),
            );
        }
        let mut indices = self.indices.clone();
        for triangle in indices.chunks_exact_mut(3) {
            triangle.swap(1, 2);
        }
        let mut bytes = self.attribute_index_bytes.clone();
        for triangle in bytes.chunks_exact_mut(12) {
            let (_, last_two) = triangle.split_at_mut(4);
            let (second, third) = last_two.split_at_mut(4);
            second.swap_with_slice(third);
        }
        (Cow::Owned(indices), Cow::Owned(bytes))
    }
}

/// Which pass-geometry representation(s) a mesh needs, derived from its material.
///
/// The two representations are genuinely different byte streams built from the same source: the
/// VISIBILITY stream (exploded, `triangle_count * 3` vertices, the geometry/opaque + shadow passes)
/// and the TRANSPARENCY stream (original `vertex_count`, the forward transparent pass).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeometryKind {
    /// Opaque / alpha-mask materials → visibility geometry only.
    Visibility,
    /// Alpha-blend / transmission materials → transparency geometry only.
    Transparency,
    /// HUD overlays draw in both the opaque and transparent passes.
    Both,
}

/// THE decision: which geometry kind does `material` need, given whether the mesh is a HUD overlay?
///
/// - HUD ⇒ [`GeometryKind::Both`] (HUD meshes are drawn in both passes).
/// - otherwise the transparency classification ([`Material::is_transparency_pass`] — Blend or
///   Opaque-with-transmission ⇒ transparency; Opaque / Mask ⇒ visibility) picks the single kind.
///
/// This is the *only* place the kind is decided. The glTF decoder and the raw mesh path both produce
/// a `GeometrySource` (added in step 2); `commit_load` calls this over the union of materials bound
/// to each geometry to decide what to build.
///
/// Under [`OpaquePath::Forward`](crate::features::OpaquePath::Forward) (`forward`)
/// everything is drawn from the transparency geometry, shadows too. Only a
/// cutout that casts shadows also needs the visibility geometry: its shadow
/// pass finds the texture coordinates through the triangle.
pub fn geometry_kind(
    material: &Material,
    is_hud: bool,
    forward: bool,
    casts_shadows: bool,
) -> GeometryKind {
    if forward {
        if casts_shadows && material.alpha_mask().is_some() && !material.is_transparency_pass() {
            GeometryKind::Both
        } else {
            GeometryKind::Transparency
        }
    } else if is_hud {
        GeometryKind::Both
    } else if material.is_transparency_pass() {
        GeometryKind::Transparency
    } else {
        GeometryKind::Visibility
    }
}

/// The set of pass representations a geometry must build at commit, derived by
/// UNION over the [`geometry_kind`] of every material bound to it (§1 ③, §7 dedup).
///
/// The dedup guarantee lives here: [`count`](Self::count) is the number of
/// *distinct* kinds needed, so a geometry bound by N meshes across K distinct kinds
/// uploads K representations — once each into the one shared resource — NOT N. An
/// opaque + a transparent material over the same geometry ⇒ `{visibility, transparency}`
/// = 2 uploads total, regardless of how many instances carry each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GeometryReps {
    pub visibility: bool,
    pub transparency: bool,
}

impl GeometryReps {
    /// Fold the kinds of all bound materials into the union of reps to build.
    pub fn from_kinds(kinds: impl IntoIterator<Item = GeometryKind>) -> Self {
        let mut reps = Self::default();
        for k in kinds {
            match k {
                GeometryKind::Visibility => reps.visibility = true,
                GeometryKind::Transparency => reps.transparency = true,
                GeometryKind::Both => {
                    reps.visibility = true;
                    reps.transparency = true;
                }
            }
        }
        reps
    }

    /// How many GPU representations this geometry uploads — one per distinct kind,
    /// NOT per bound mesh (the dedup invariant, §7).
    pub fn count(&self) -> usize {
        self.visibility as usize + self.transparency as usize
    }
}

#[cfg(test)]
mod tests {
    use super::{geometry_kind, GeometryKind};
    use crate::materials::Material;
    use awsm_renderer_materials::{pbr::PbrMaterial, MaterialAlphaMode};

    fn pbr(alpha: MaterialAlphaMode) -> Material {
        Material::Pbr(Box::new(PbrMaterial::new(alpha, false)))
    }

    #[test]
    fn opaque_and_mask_are_visibility() {
        // Mask is alpha-tested OPAQUE per glTF — visibility geometry, not transparency.
        assert_eq!(
            geometry_kind(&pbr(MaterialAlphaMode::Opaque), false, false, true),
            GeometryKind::Visibility
        );
        assert_eq!(
            geometry_kind(
                &pbr(MaterialAlphaMode::Mask { cutoff: 0.5 }),
                false,
                false,
                true
            ),
            GeometryKind::Visibility
        );
    }

    #[test]
    fn forward_draws_everything_from_transparency_geometry() {
        let opaque = pbr(MaterialAlphaMode::Opaque);
        let blend = pbr(MaterialAlphaMode::Blend);
        assert_eq!(
            geometry_kind(&opaque, false, true, false),
            GeometryKind::Transparency
        );
        assert_eq!(
            geometry_kind(&blend, false, true, true),
            GeometryKind::Transparency
        );
        assert_eq!(
            geometry_kind(&opaque, false, true, true),
            GeometryKind::Transparency
        );
        // The shadow of a cutout reads the visibility geometry.
        let mask = pbr(MaterialAlphaMode::Mask { cutoff: 0.5 });
        assert_eq!(geometry_kind(&mask, false, true, true), GeometryKind::Both);
        assert_eq!(
            geometry_kind(&mask, false, true, false),
            GeometryKind::Transparency
        );
    }

    #[test]
    fn blend_is_transparency() {
        assert_eq!(
            geometry_kind(&pbr(MaterialAlphaMode::Blend), false, false, true),
            GeometryKind::Transparency
        );
    }

    #[test]
    fn hud_overrides_to_both_regardless_of_material() {
        // HUD wins over the material classification, both opaque and blend.
        assert_eq!(
            geometry_kind(&pbr(MaterialAlphaMode::Opaque), true, false, true),
            GeometryKind::Both
        );
        assert_eq!(
            geometry_kind(&pbr(MaterialAlphaMode::Blend), true, false, true),
            GeometryKind::Both
        );
    }

    #[test]
    fn matches_is_transparency_pass_for_non_hud() {
        // geometry_kind's non-HUD branch must agree with the material classifier exactly —
        // that agreement is what makes the kind/buffer/flag chain impossible to desync.
        // (Transmission → transparency is covered by is_transparency_pass's own tests in the
        // materials crate; here we assert the bridge for the alpha-mode cases.)
        for alpha in [
            MaterialAlphaMode::Opaque,
            MaterialAlphaMode::Mask { cutoff: 0.5 },
            MaterialAlphaMode::Blend,
        ] {
            let m = pbr(alpha);
            let expected = if m.is_transparency_pass() {
                GeometryKind::Transparency
            } else {
                GeometryKind::Visibility
            };
            assert_eq!(geometry_kind(&m, false, false, true), expected);
        }
    }

    use super::{GeometryKind::*, GeometryReps};

    #[test]
    fn reps_union_dedups_to_distinct_kinds_not_instance_count() {
        // §7 dedup: one geometry bound by MANY meshes across K distinct kinds uploads
        // K reps once each, NOT one per mesh. Here three opaque + two transparent
        // meshes share a geometry → exactly {visibility, transparency} = 2 uploads.
        let reps = GeometryReps::from_kinds([
            Visibility,
            Visibility,
            Visibility,
            Transparency,
            Transparency,
        ]);
        assert_eq!(
            reps,
            GeometryReps {
                visibility: true,
                transparency: true
            }
        );
        assert_eq!(
            reps.count(),
            2,
            "uploaded twice total, not once per instance"
        );
    }

    #[test]
    fn reps_single_kind_uploads_once() {
        // All-opaque geometry → one rep; all-transparent → one rep.
        assert_eq!(
            GeometryReps::from_kinds([Visibility, Visibility]).count(),
            1
        );
        assert_eq!(
            GeometryReps::from_kinds([Transparency, Transparency]).count(),
            1
        );
        // A HUD (Both) binding alone already needs both reps.
        assert_eq!(GeometryReps::from_kinds([Both]).count(), 2);
        // Empty (registered, never bound) → nothing to upload.
        assert_eq!(GeometryReps::from_kinds([]).count(), 0);
    }
}
