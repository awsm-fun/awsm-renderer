//! Renderable collection and draw helpers.

use std::cmp::Ordering;

use awsm_renderer_core::{command::render_pass::RenderPassEncoder, pipeline::primitive::CullMode};
use glam::Mat4;

use crate::{
    bounds::Aabb,
    error::AwsmError,
    frustum::Frustum,
    materials::MaterialKey,
    meshes::{
        mesh::{DrawState, Mesh},
        MeshKey,
    },
    pipelines::{compute_pipeline::ComputePipelineKey, render_pipeline::RenderPipelineKey},
    render::RenderContext,
    render_passes::geometry::bind_group::GeometryBindGroups,
    scene_spatial::NodeFilter,
    AwsmRenderer,
};

/// Reusable scratch space for the per-frame renderable collection.
///
/// Held on [`AwsmRenderer`] (not on each frame's [`Renderables`]) so
/// the Vecs survive across frames and `clear_in_place` reuses the
/// existing allocation. For 10K-mesh scenes that's ~24 KB of avoided
/// allocator churn per frame. Frame-to-frame the Vec contents are
/// invalid (capacity is preserved, length is reset to 0 by `prepare`).
#[derive(Default)]
pub struct RenderablePool {
    opaque: Vec<Renderable>,
    transparent: Vec<Renderable>,
    weighted: Vec<Renderable>,
    hud: Vec<Renderable>,
    /// Reused scratch for the per-frame visible mesh-key set. Was a fresh
    /// `Vec::with_capacity(mesh_count)` every frame — allocator/GC churn that grows
    /// with mesh count (16 B/mesh; ~240 KB/frame at 15K meshes) and shows up as
    /// jank spikes (GC pauses) on the frame-time p95, not the average. Keys only:
    /// the `Mesh` is re-fetched (O(1) `SlotMap` index) in the build loop, so no
    /// borrow is stored across frames.
    visible: Vec<MeshKey>,
}

impl RenderablePool {
    /// Drops the prior frame's content while keeping the underlying
    /// allocations. Called at the top of each frame's
    /// `collect_renderables`.
    fn clear(&mut self) {
        self.opaque.clear();
        self.transparent.clear();
        self.weighted.clear();
        self.hud.clear();
        self.visible.clear();
    }
}

/// Per-frame borrowed view over the [`RenderablePool`]'s populated
/// slices. Constructed by [`AwsmRenderer::collect_renderables`] and
/// passed to the per-pass `render` functions.
#[derive(Copy, Clone)]
pub struct Renderables<'r> {
    pub opaque: &'r [Renderable],
    pub transparent: &'r [Renderable],
    /// Blended meshes that are drawn without an order
    /// ([`Transparency::WeightedBlended`](crate::transparency::Transparency)).
    pub weighted: &'r [Renderable],
    pub hud: &'r [Renderable],
}

impl Renderables<'_> {
    /// Returns true if there are no renderables.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total number of renderables.
    pub fn len(&self) -> usize {
        self.opaque.len() + self.transparent.len() + self.weighted.len() + self.hud.len()
    }
}

impl AwsmRenderer {
    /// Returns a borrowed view over the [`RenderablePool`]. Cheap;
    /// callers can re-call this on every pass without repopulating.
    pub fn renderables(&self) -> Renderables<'_> {
        Renderables {
            opaque: &self.renderable_pool.opaque,
            transparent: &self.renderable_pool.transparent,
            weighted: &self.renderable_pool.weighted,
            hud: &self.renderable_pool.hud,
        }
    }

    /// Populates the per-frame [`RenderablePool`] from the renderer's
    /// current state. Clears the pool in-place and refills it.
    /// Callers read the populated slices via [`Self::renderables`].
    ///
    /// Borrows `&mut self` only for the duration of population — once
    /// the function returns, `self` is no longer mutably borrowed,
    /// so the caller can construct a [`RenderContext`] over `&self`.
    pub fn collect_renderables(&mut self) -> Result<()> {
        let _maybe_span_guard = if self.logging.cpu.sub_frame() {
            Some(tracing::span!(tracing::Level::INFO, "Collect renderables").entered())
        } else {
            None
        };

        // Take the pool out by std::mem::take so we can populate
        // without holding a `&mut self` borrow during the read-only
        // queries below. The pool gets put back at the end.
        let mut pool = std::mem::take(&mut self.renderable_pool);
        pool.clear();

        let frustum = self.camera.last_matrices.as_ref().map(|matrices| {
            Frustum::from_view_projection(matrices.view_projection(), matrices.reverse_z)
        });

        // Build the visible mesh-key set into the pool's reused `visible`
        // scratch (cleared above) from the BVH instead of walking every mesh.
        // The previous linear scan tested every mesh's cached `world_aabb`
        // against the frustum on every frame; the BVH path descends
        // hierarchically and surfaces only the surviving leaves. Meshes
        // without a world AABB (procedural / mid-load) aren't in the index —
        // fall back to a tail-walk of those so they still draw conservatively.
        // Stored as keys only (no `&Mesh`) so the scratch can be pooled.
        match &frustum {
            Some(f) => {
                pool.visible.extend(
                    self.scene_spatial
                        .query_frustum(f, NodeFilter::camera_default())
                        .filter(|node| self.meshes.get(node.mesh_key).is_ok())
                        .map(|node| node.mesh_key),
                );
                // Conservative fallback: any mesh without a world AABB
                // can't be tested by the BVH; keep it in the visible set.
                pool.visible.extend(
                    self.meshes
                        .iter()
                        .filter(|(_, m)| !m.hidden && m.world_aabb.is_none())
                        .map(|(k, _)| k),
                );
            }
            None => {
                pool.visible.extend(
                    self.meshes
                        .iter()
                        .filter(|(_, m)| !m.hidden)
                        .map(|(k, _)| k),
                );
            }
        }

        let forward = self.features.opaque_path.is_forward();
        let view = self
            .camera
            .last_matrices
            .as_ref()
            .map(|matrices| &matrices.view);

        // Phase 2: build a `Renderable` per visible key (re-fetch the mesh —
        // O(1) `SlotMap` index). Index iteration keeps `pool.visible` (read)
        // disjoint from `pool.opaque`/etc (written) under the borrow checker.
        for idx in 0..pool.visible.len() {
            let mesh_key = pool.visible[idx];
            let Ok(mesh) = self.meshes.get(mesh_key) else {
                continue;
            };
            // Route by the authored `material_key`: `MaterialMeshMeta`
            // is still packed from `mesh.material_key` (see
            // `meshes::meta`), so routing by `effective_material_key`
            // would pick a pipeline that doesn't match the data the
            // shader reads. `effective_material_key` stays available
            // on `Mesh` for a future cheap-material LOD wiring once
            // the cheap material's offset is also plumbed into meta.
            let routing_material = mesh.material_key;

            let cull_mode = if mesh.double_sided {
                CullMode::None
            } else {
                CullMode::Back
            };

            // The forward path has no geometry pass and no opaque compute pass.
            let visibility_keys = if forward {
                VisibilityPipelineKeys::default()
            } else {
                self.visibility_pipeline_keys(mesh_key, mesh, cull_mode)
            };
            let mesh_pipeline = self
                .render_passes
                .material_transparent
                .pipelines
                .get_mesh_pipeline(mesh_key);
            // The pipeline decides the pass, not the setting or the material:
            // those can have changed since it was made, and it fits no other.
            let weighted = mesh_pipeline.is_some_and(|pipeline| pipeline.weighted);
            let mut material_transparent_render_pipeline_key =
                mesh_pipeline.map(|pipeline| pipeline.key);
            let view_depth = view
                .zip(mesh.world_aabb.as_ref())
                .map(|(view, aabb)| closest_view_depth(view, aabb));

            // Ground-truth routing: a mesh's geometry capability is cached on `Mesh`
            // (set at commit from the shared geometry resource's reps; zero-cost
            // field reads, no per-mesh buffer_info lookup in this hot path). The
            // material's transparency classification disambiguates a mesh that
            // carries BOTH buffers — the dedup case (one geometry under an opaque +
            // a transparent material) and the free opaque↔blend live-reassignment.
            let route = route_renderable(
                mesh.hud,
                mesh.has_visibility_geometry,
                mesh.has_transparency_geometry,
                self.materials.is_transparency_pass(routing_material),
                forward,
            );
            let weighted_route = weighted && matches!(route, RenderableRoute::Transparent);
            if weighted && !weighted_route {
                // Not drawn until the resolve has made one that fits.
                material_transparent_render_pipeline_key = None;
            }

            let renderable = Renderable {
                key: mesh_key,
                world_aabb: mesh.world_aabb.clone(),
                instanced: mesh.instanced,
                double_sided: mesh.double_sided,
                cull_mode,
                hud: mesh.hud,
                material_key: routing_material,
                visibility_keys,
                material_transparent_render_pipeline_key,
                view_depth,
                forward_order: if forward {
                    ForwardOrder {
                        depth_bucket: depth_bucket(view_depth),
                        pipeline: material_transparent_render_pipeline_key,
                        geometry_offset: self
                            .meshes
                            .transparency_geometry_data_buffer_offset(mesh_key)
                            .unwrap_or_default(),
                    }
                } else {
                    ForwardOrder::default()
                },
            };

            // Route each mesh to the pass it actually has geometry for. A geometry's
            // reps are derived at commit from the union of materials bound to it
            // (visibility and/or transparency); an instance may carry one or both.
            // Drawing a mesh in a pass it lacks geometry for raises
            // `VisibilityGeometryBufferNotFound` (or its transparency twin) and —
            // because `render()` is atomic — blacks out the WHOLE frame, opaque
            // geometry and skybox included.
            //
            // Crucially, the material's transparency classification
            // (`is_transparency_pass`) can DRIFT from the mesh's immutable built
            // geometry: `transparency_pass_keys` is toggled on material
            // insert/update/reconcile, which can flip *after* the mesh was built. So
            // route on the geometry the mesh actually has, not on the classification
            // alone — a mesh with no visibility geometry must never enter the opaque
            // list regardless of how its material currently classifies. A mesh with
            // neither buffer yet (mid-upload) is skipped this frame rather than
            // crashing a pass.
            match route {
                RenderableRoute::Transparent if weighted_route => pool.weighted.push(renderable),
                RenderableRoute::Hud => pool.hud.push(renderable),
                RenderableRoute::Opaque => pool.opaque.push(renderable),
                RenderableRoute::Transparent => pool.transparent.push(renderable),
                RenderableRoute::Skip => tracing::warn!(
                    "Skipping mesh {mesh_key:?} in collect_renderables: no visibility or \
                     transparency geometry buffer (mid-upload?) — not drawn this frame"
                ),
            }
        }

        if view.is_some() {
            if forward {
                pool.opaque
                    .sort_unstable_by_key(|r| (r.forward_order, r.key));
            } else {
                pool.opaque.sort_by(opaque_order);
            }
            pool.transparent.sort_by(back_to_front);
            // Any order gives the same picture: the one with the fewest changes
            // of the pipeline.
            pool.weighted
                .sort_unstable_by_key(|r| (r.material_transparent_render_pipeline_key, r.key));
            pool.hud.sort_by(back_to_front);
        }

        self.weighted_blend_near = weighted_blend_near(&pool.weighted);

        // Put the populated pool back; the mutable borrow ends here.
        self.renderable_pool = pool;
        Ok(())
    }

    /// The pipelines of the visibility path for one mesh.
    fn visibility_pipeline_keys(
        &self,
        mesh_key: MeshKey,
        mesh: &Mesh,
        cull_mode: CullMode,
    ) -> VisibilityPipelineKeys {
        let material_key = mesh.material_key;
        // -----------------------------------------------------------------
        // Geometry variant precedence (drawn EXACTLY ONCE):
        //   combined (masked + custom-vertex) > plain masked
        //     > plain custom-vertex > solid.
        // A material that is BOTH glTF `MASK` (`alpha_cutoff` present) AND
        // custom-vertex (`vertex_shader_info_for` is `Some`) routes to the
        // COMBINED key when its combined variant is compiled — and in that
        // case the plain masked + plain custom-vertex keys are forced `None`
        // so the mesh isn't ALSO drawn in pass 2 / pass 3 (no double-draw).
        // If the combined variant hasn't compiled yet, the combined key is
        // `None` and the mesh falls back to its plain masked / custom-vertex
        // bucket (displaced OR cut, never dropped). Non-instanced only
        // (matches the compiled shape of every variant pool).
        // -----------------------------------------------------------------
        let canonical_shader_id = self.materials.canonical_shader_id(material_key);
        let geometry_targets = crate::render_passes::geometry::pipeline::GeometryTargets::from_aa(
            &self.anti_aliasing,
            &self.render_textures.formats,
        );
        let is_masked = !mesh.instanced && self.materials.alpha_cutoff(material_key).is_some();
        // Cheap per-frame existence check (no DynamicVertexShaderInfo build /
        // no WGSL-string alloc — collect_renderables runs every frame).
        let is_custom_vertex = !mesh.instanced
            && self
                .dynamic_materials
                .has_vertex_shader(canonical_shader_id);

        // Combined key — only when the material is BOTH masked AND
        // custom-vertex AND the combined variant is compiled.
        let geometry_masked_custom_vertex_render_pipeline_key = if is_masked && is_custom_vertex {
            self.render_passes
                .geometry
                .masked_custom_vertex_pipelines
                .get(geometry_targets, canonical_shader_id, cull_mode)
        } else {
            None
        };
        // When the combined key claimed this mesh, suppress the plain masked
        // + plain custom-vertex keys (so pass 4 draws it once). Otherwise the
        // plain keys apply per their own gating.
        let combined_claimed = geometry_masked_custom_vertex_render_pipeline_key.is_some();

        // Plain custom-vertex variant: strictly additive + opt-in (a material
        // with `wgsl_vertex == None` always leaves this `None`). NOT set when
        // the combined key claimed this mesh.
        let geometry_custom_vertex_render_pipeline_key = if !combined_claimed && is_custom_vertex {
            self.render_passes.geometry.custom_vertex_pipelines.get(
                geometry_targets,
                canonical_shader_id,
                cull_mode,
            )
        } else {
            None
        };

        // Plain masked (alpha-tested) variant: only for non-instanced glTF
        // MASK meshes whose per-shader-id masked pipeline is compiled, and
        // NOT already claimed by the combined key. When a mesh is BOTH Mask
        // AND custom-vertex but the COMBINED variant hasn't compiled yet (so
        // it fell back), the plain custom-vertex key above took it — suppress
        // the masked key here too so it's drawn EXACTLY ONCE (custom-vertex
        // precedence > masked, matching the shadow path). A correct displaced
        // silhouette matters more than a hole until the combined lands.
        let geometry_masked_render_pipeline_key = if !combined_claimed
            && is_masked
            && geometry_custom_vertex_render_pipeline_key.is_none()
        {
            // Key on the CANONICAL id — the masked fragment is
            // variant-independent.
            self.render_passes.geometry.masked_pipelines.get(
                geometry_targets,
                canonical_shader_id,
                cull_mode,
            )
        } else {
            None
        };

        VisibilityPipelineKeys {
            geometry: self
                .render_passes
                .geometry
                .pipelines
                .get_render_pipeline_key(
                    crate::render_passes::geometry::pipeline::GeometryRenderPipelineKeyOpts {
                        anti_aliasing: &self.anti_aliasing,
                        formats: &self.render_textures.formats,
                        instancing: mesh.instanced,
                        cull_mode,
                        // Mirrors the runtime branch in
                        // `meshes/mesh.rs::push_geometry_pass_commands`.
                        meta_storage_array: !mesh.instanced
                            && self.features.indirect_first_instance_enabled(),
                    },
                )
                .inspect_err(|err| {
                    // Log the *actual* failure reason at collection
                    // time — `Renderable` only stores
                    // `Option<RenderPipelineKey>`, so the geometry
                    // pass's `None` path can only emit a generic
                    // "missing pipeline" warning. Surface the
                    // structured error here while we still have it.
                    tracing::warn!(
                        "geometry pipeline key lookup failed for mesh {mesh_key:?}: {err:?}"
                    );
                })
                .ok(),
            geometry_masked: geometry_masked_render_pipeline_key,
            geometry_custom_vertex: geometry_custom_vertex_render_pipeline_key,
            geometry_masked_custom_vertex: geometry_masked_custom_vertex_render_pipeline_key,
            // The opaque compute pipeline is specialized per
            // `MaterialShaderId` (PBR / Unlit / Toon), so that it matches the
            // data the shader will read.
            material_opaque: self
                .render_passes
                .material_opaque
                .pipelines
                .get_compute_pipeline_key(
                    &self.anti_aliasing,
                    self.materials.shader_id(material_key),
                ),
        }
    }
}

/// Opaque meshes on the visibility path: grouped by pipeline, so the GPU can
/// avoid pipeline switches across consecutive draws (the depth buffer handles
/// overlap), and front to back within a group.
fn opaque_order(a: &Renderable, b: &Renderable) -> Ordering {
    // Without a pipeline: last.
    let pipeline = |r: &Renderable| {
        (
            r.visibility_keys.geometry.is_none(),
            r.visibility_keys.geometry,
        )
    };
    pipeline(a)
        .cmp(&pipeline(b))
        .then_with(|| order_depth(a, b, f32::total_cmp))
}

/// Transparent meshes. Only the depth counts: alpha compositing requires strict
/// back-to-front order across *every* renderable, so grouping by pipeline would
/// let a particle in front of a dome pane be drawn behind it, or the reverse.
fn back_to_front(a: &Renderable, b: &Renderable) -> Ordering {
    order_depth(a, b, |a, b| b.total_cmp(a))
}

/// The depth of the nearest of these meshes, rounded down to a power of two so
/// that the uniform it goes into rarely changes. The next frame weighs with it:
/// it cancels out as long as it is about right. `None` without such a mesh, or when
/// the camera is inside the bounds of one (smoke all around it): the camera's near
/// plane takes its place.
fn weighted_blend_near(renderables: &[Renderable]) -> Option<f32> {
    renderables
        .iter()
        .filter_map(|renderable| renderable.view_depth)
        .filter(|depth| depth.is_finite())
        .min_by(f32::total_cmp)
        .filter(|depth| *depth > 0.0)
        .map(|depth| depth.log2().floor().exp2())
}

/// By depth; a mesh without bounds comes last.
fn order_depth(a: &Renderable, b: &Renderable, order: impl Fn(&f32, &f32) -> Ordering) -> Ordering {
    match (&a.view_depth, &b.view_depth) {
        (Some(a), Some(b)) => order(a, b),
        (a, b) => a.is_none().cmp(&b.is_none()),
    }
}

/// The order of the opaque meshes on the forward path: roughly front to back
/// (a hidden pixel is then not shaded), and among those at about the same
/// distance, one pipeline and one geometry after the other, which saves the
/// calls that set them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct ForwardOrder {
    depth_bucket: i32,
    pipeline: Option<RenderPipelineKey>,
    geometry_offset: usize,
}

/// Buckets per doubling of the distance: each is about 2% deep. Coarser ones
/// don't save more calls, and shade more hidden pixels.
const DEPTH_BUCKETS_PER_OCTAVE: f32 = 32.0;

/// A mesh without bounds comes last. What reaches behind the camera comes
/// first.
fn depth_bucket(view_depth: Option<f32>) -> i32 {
    match view_depth {
        Some(depth) => (depth.max(1e-3).log2() * DEPTH_BUCKETS_PER_OCTAVE).floor() as i32,
        None => i32::MAX,
    }
}

/// Distance along the view direction to the nearest point of a world-space box.
///
/// Measured in view space, not in clip space: under reverse-Z the perspective
/// projection has no far plane, and its clip-space `z` is the near distance for
/// every point, so it orders nothing.
fn closest_view_depth(view: &Mat4, aabb: &Aabb) -> f32 {
    let center = (aabb.min + aabb.max) * 0.5;
    let half = (aabb.max - aabb.min) * 0.5;
    let forward = -view.row(2).truncate();
    -view.transform_point3(center).z - forward.abs().dot(half)
}

/// The pipelines that draw and shade a mesh on the visibility path. Looked up at
/// collection time, which lets `collect_renderables` populate the pool before
/// the `RenderContext` is built.
#[derive(Debug, Clone, Copy, Default)]
pub struct VisibilityPipelineKeys {
    /// The solid variant.
    pub geometry: Option<RenderPipelineKey>,
    /// Set for glTF `MASK` meshes whose masked (alpha-tested) variant has been
    /// compiled. When `Some`, the geometry pass draws this mesh with the masked
    /// pipeline + augmented group-0 (cutoff `discard`); when `None` the mesh
    /// falls back to `geometry` (renders solid).
    pub geometry_masked: Option<RenderPipelineKey>,
    /// Set for a mesh whose material is **custom-vertex** (its registration
    /// carries a non-empty `wgsl_vertex`) and whose custom-vertex variant has
    /// been compiled. When `Some`, the geometry pass draws this mesh with the
    /// custom-vertex pipeline + augmented group-0 (displacement hook) in pass 3;
    /// when `None` the mesh falls back to `geometry`
    /// (renders un-displaced). Strictly additive + opt-in — a material with
    /// `wgsl_vertex == None` always leaves this `None`.
    pub geometry_custom_vertex: Option<RenderPipelineKey>,
    /// Set for a mesh whose material is BOTH glTF `MASK` AND **custom-vertex**
    /// (its registration carries both an alpha body and a `wgsl_vertex` body) and
    /// whose COMBINED variant has been compiled. When `Some`, the geometry pass
    /// draws this mesh with the combined pipeline (displaced silhouette AND alpha
    /// cutout) in pass 4. Takes PRECEDENCE over the plain masked + plain
    /// custom-vertex keys: when this is `Some`, both of those are forced `None`
    /// (set in `visibility_pipeline_keys`) so the mesh is drawn EXACTLY ONCE. When
    /// `None` (variant not compiled yet), the mesh falls back to the plain
    /// custom-vertex / masked / solid bucket.
    pub geometry_masked_custom_vertex: Option<RenderPipelineKey>,
    pub material_opaque: Option<ComputePipelineKey>,
}

/// Single renderable entity. No lifetime — all fields are owned or
/// `Copy`. The [`RenderablePool`] on [`AwsmRenderer`] stores these
/// frame-to-frame and clears in place.
#[derive(Debug, Clone)]
pub struct Renderable {
    /// Stable mesh identity; pass-time lookups (`ctx.meshes.get(key)`)
    /// retrieve any field this struct doesn't already cache.
    pub key: MeshKey,
    /// Snapshot of the mesh's world AABB at the moment of
    /// collection. Used by depth sorting and as the cull-pass instance
    /// bounds. Cloned (24 B) so the renderable doesn't borrow from
    /// `meshes`.
    pub world_aabb: Option<Aabb>,
    pub instanced: bool,
    pub double_sided: bool,
    pub cull_mode: CullMode,
    pub hud: bool,
    pub material_key: MaterialKey,
    /// The pipelines of the visibility path. All `None` on the forward path.
    pub visibility_keys: VisibilityPipelineKeys,
    pub material_transparent_render_pipeline_key: Option<RenderPipelineKey>,
    /// Distance along the view direction to the nearest point of the mesh's
    /// bounds. `None` without bounds or camera.
    pub view_depth: Option<f32>,
    forward_order: ForwardOrder,
}

impl Renderable {
    /// Returns the geometry render pipeline key.
    pub fn geometry_render_pipeline_key(&self) -> Option<RenderPipelineKey> {
        self.visibility_keys.geometry
    }

    /// Returns the opaque compute pipeline key, if any.
    pub fn material_opaque_compute_pipeline_key(&self) -> Option<ComputePipelineKey> {
        self.visibility_keys.material_opaque
    }

    /// Returns the transparent render pipeline key, if any.
    pub fn material_transparent_render_pipeline_key(&self) -> Option<RenderPipelineKey> {
        self.material_transparent_render_pipeline_key
    }

    /// Returns the material key for this renderable.
    pub fn material_key(&self) -> MaterialKey {
        self.material_key
    }

    /// Returns the world-space AABB snapshot, if present.
    pub fn world_aabb(&self) -> Option<&Aabb> {
        self.world_aabb.as_ref()
    }

    /// Pushes geometry pass commands for this renderable. `masked` selects the
    /// alpha-tested draw path (forces the non-instanced uniform-meta CPU draw,
    /// matching the masked pipeline's compiled shape).
    pub fn push_geometry_pass_commands(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        geometry_bind_groups: &GeometryBindGroups,
        masked: bool,
    ) -> Result<()> {
        let mesh = ctx.meshes.get(self.key)?;
        // The TAA geometry-target pipelines read last frame's instance
        // transforms (the fallback's geometry pipelines do not).
        let prev_instances =
            ctx.render_texture_views.velocity.is_some() && !ctx.render_texture_views.prep_velocity;
        mesh.push_geometry_pass_commands(
            ctx,
            self.key,
            render_pass,
            &geometry_bind_groups.meta,
            masked,
            prev_instances,
        )
    }

    /// Pushes this renderable's draw into the TAA fallback's velocity overlay
    /// (`render_passes::taa_overlay`): the same draw as the geometry pass
    /// (same buffers, LOD cut and indirect arguments, so the same triangles
    /// and ids), with the overlay's group 2.
    pub(crate) fn push_taa_overlay_commands(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        meta: &dyn crate::render_passes::geometry::bind_group::GeometryMetaGroups,
        custom_vertex_uv0: Option<&web_sys::GpuBuffer>,
    ) -> Result<()> {
        let mesh = ctx.meshes.get(self.key)?;
        match custom_vertex_uv0 {
            Some(uv0) => mesh.push_geometry_custom_vertex_pass_commands(
                ctx,
                self.key,
                render_pass,
                meta,
                uv0,
            ),
            None => mesh.push_geometry_pass_commands(
                ctx,
                self.key,
                render_pass,
                meta,
                self.visibility_keys.geometry_masked.is_some(),
                true,
            ),
        }
    }

    /// Returns the masked (alpha-tested) geometry pipeline key, if this mesh's
    /// material is glTF `MASK` and its masked variant has been compiled.
    pub fn geometry_masked_render_pipeline_key(&self) -> Option<RenderPipelineKey> {
        self.visibility_keys.geometry_masked
    }

    /// Returns the custom-vertex geometry pipeline key, if this mesh's material
    /// declared a `wgsl_vertex` displacement body and its custom-vertex variant
    /// has been compiled.
    pub fn geometry_custom_vertex_render_pipeline_key(&self) -> Option<RenderPipelineKey> {
        self.visibility_keys.geometry_custom_vertex
    }

    /// Returns the COMBINED masked + custom-vertex geometry pipeline key, if this
    /// mesh's material is BOTH glTF `MASK` AND custom-vertex and its combined
    /// variant has been compiled.
    pub fn geometry_masked_custom_vertex_render_pipeline_key(&self) -> Option<RenderPipelineKey> {
        self.visibility_keys.geometry_masked_custom_vertex
    }

    /// Pushes the custom-vertex geometry draw for this renderable: binds the
    /// shared zero uv0 buffer at the uv0 slot, then records the standard
    /// geometry draw. Mirrors [`Self::push_geometry_pass_commands`].
    pub fn push_geometry_custom_vertex_pass_commands(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        geometry_bind_groups: &GeometryBindGroups,
        uv0_zero_buffer: &web_sys::GpuBuffer,
    ) -> Result<()> {
        let mesh = ctx.meshes.get(self.key)?;
        mesh.push_geometry_custom_vertex_pass_commands(
            ctx,
            self.key,
            render_pass,
            &geometry_bind_groups.meta,
            uv0_zero_buffer,
        )
    }

    /// Pushes transparent material pass commands for this renderable.
    pub fn push_material_transparent_pass_commands(
        &self,
        ctx: &RenderContext,
        render_pass: &RenderPassEncoder,
        mesh_material_bind_group: &web_sys::GpuBindGroup,
        state: &mut DrawState,
    ) -> Result<()> {
        let mesh = ctx.meshes.get(self.key)?;
        mesh.push_material_transparent_pass_commands(
            ctx,
            self.key,
            render_pass,
            mesh_material_bind_group,
            state,
        )
    }
}

type Result<T> = std::result::Result<T, AwsmError>;

/// Which render pass a mesh is routed to in [`AwsmRenderer::collect_renderables`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderableRoute {
    Hud,
    Opaque,
    Transparent,
    /// No geometry buffer for any pass yet (mid-upload) — skip this frame.
    Skip,
}

/// Decide which pass a mesh can render in, based on the geometry it actually has.
///
/// A mesh drawn in a pass it lacks geometry for raises
/// `VisibilityGeometryBufferNotFound` (or its transparency twin), which — since
/// `render()` is atomic — blacks out the WHOLE frame. So the presence of each
/// geometry buffer (set from the shared geometry resource's actual reps) is the
/// ground truth for routing; the material's transparency classification
/// (`wants_transparency` = `Materials::is_transparency_pass`) only *disambiguates*.
///
/// Two cases make that disambiguation live, not theoretical:
/// - **Both reps present (the dedup case).** One geometry
///   bound to BOTH an opaque and a transparent material builds visibility AND
///   transparency reps at commit; each instance routes by its own material's
///   `wants_transparency`. This is also what makes a live opaque↔blend material
///   re-assignment (`set_mesh_material`) re-render for free when the geometry
///   already carries both kinds — no rebuild, just a different pass this frame.
/// - **Classification drift.** `wants_transparency` can flip (material edit /
///   reconcile) after the mesh's reps were frozen at commit; routing on buffer
///   presence keeps a single-rep mesh out of a pass it can't draw. A flip to a
///   kind the geometry NEVER built leaves the needed buffer absent → `Skip` (the
///   editor re-materializes such meshes from authored data, §1 ②).
///
/// A mesh with neither buffer (mid-upload / pending its first commit) is skipped
/// rather than crashing a pass.
fn route_renderable(
    hud: bool,
    has_visibility_geometry: bool,
    has_transparency_geometry: bool,
    wants_transparency: bool,
    forward: bool,
) -> RenderableRoute {
    if hud {
        RenderableRoute::Hud
    } else if forward {
        // Everything is drawn from the transparency geometry.
        match (has_transparency_geometry, wants_transparency) {
            (false, _) => RenderableRoute::Skip,
            (true, true) => RenderableRoute::Transparent,
            (true, false) => RenderableRoute::Opaque,
        }
    } else if has_visibility_geometry && !(wants_transparency && has_transparency_geometry) {
        // Has visibility geometry, and isn't a both-buffer mesh that the material
        // wants drawn transparent → geometry/opaque pass.
        RenderableRoute::Opaque
    } else if has_transparency_geometry {
        // Transparency geometry only (or both-buffer + wants transparency) →
        // transparency pass (reads transparency geometry; skips meshes whose
        // transparent pipeline isn't ready).
        RenderableRoute::Transparent
    } else {
        RenderableRoute::Skip
    }
}

#[cfg(test)]
mod tests {
    use super::{route_renderable, RenderableRoute};

    /// Reverse-Z with a perspective camera is the default, and used to give
    /// every box the same depth.
    #[test]
    fn view_depth_orders_near_before_far() {
        use super::closest_view_depth;
        use crate::bounds::Aabb;
        use glam::{Mat4, Vec3};
        let view = Mat4::look_at_rh(Vec3::new(3.0, 2.0, 10.0), Vec3::ZERO, Vec3::Y);
        let cube = |z: f32, half: f32| {
            let center = Vec3::new(0.0, 0.0, z);
            Aabb {
                min: center - half,
                max: center + half,
            }
        };
        let near = closest_view_depth(&view, &cube(4.0, 0.5));
        let far = closest_view_depth(&view, &cube(-4.0, 0.5));
        assert!(near + 5.0 < far, "near {near}, far {far}");
        // A bigger box around the same centre starts closer to the camera.
        assert!(closest_view_depth(&view, &cube(-4.0, 2.0)) < far);
    }

    /// Near before far, but not strictly: what is about equally far apart is
    /// grouped by the rest of `ForwardOrder`.
    #[test]
    fn depth_buckets_are_a_few_percent_deep() {
        use super::depth_bucket;
        assert_eq!(depth_bucket(Some(10.0)), depth_bucket(Some(10.05)));
        assert!(depth_bucket(Some(10.0)) < depth_bucket(Some(10.5)));
        assert!(depth_bucket(Some(1000.0)) < depth_bucket(Some(1050.0)));
        // Behind the camera, at it, and without bounds.
        assert_eq!(depth_bucket(Some(-3.0)), depth_bucket(Some(0.0)));
        assert!(depth_bucket(Some(0.0)) < depth_bucket(Some(0.1)));
        assert!(depth_bucket(Some(f32::MAX)) < depth_bucket(None));
    }

    // (hud, has_visibility, has_transparency, wants_transparency) -> route
    #[test]
    fn forward_routes_everything_with_transparency_geometry() {
        use RenderableRoute::*;
        assert_eq!(route_renderable(false, false, true, false, true), Opaque);
        // A shadow caster also has the visibility geometry.
        assert_eq!(route_renderable(false, true, true, false, true), Opaque);
        assert_eq!(
            route_renderable(false, false, true, true, true),
            Transparent
        );
        assert_eq!(route_renderable(false, true, false, false, true), Skip);
    }

    #[test]
    fn routes_by_geometry_not_classification() {
        use RenderableRoute::*;

        // Normal opaque mesh.
        assert_eq!(route_renderable(false, true, false, false, false), Opaque);
        // Normal transparent mesh.
        assert_eq!(
            route_renderable(false, false, true, true, false),
            Transparent
        );
        // HUD always wins.
        assert_eq!(route_renderable(true, true, false, false, false), Hud);
        assert_eq!(route_renderable(true, false, true, true, false), Hud);

        // THE BUG: transparency-only mesh whose material classification drifted to
        // opaque (wants_transparency=false). Must NOT go to the opaque pass (that
        // raised VisibilityGeometryBufferNotFound and killed the frame) — it has
        // transparency geometry, so route there.
        assert_eq!(
            route_renderable(false, false, true, false, false),
            Transparent
        );

        // Symmetric drift: opaque-only mesh misclassified as transparent. Routing it
        // transparent would crash the transparency pass; draw it opaque instead.
        assert_eq!(route_renderable(false, true, false, true, false), Opaque);

        // No geometry yet (mid-upload): skip, don't crash a pass.
        assert_eq!(route_renderable(false, false, false, false, false), Skip);
        assert_eq!(route_renderable(false, false, false, true, false), Skip);

        // Both buffers present — the dedup case (§7): one geometry bound to both an
        // opaque and a transparent material builds both reps, and each instance
        // routes by its own material's classification. This is also the free
        // opaque↔blend live-reassignment path (set_mesh_material flips the pass
        // without a rebuild when the geometry already carries both kinds).
        assert_eq!(
            route_renderable(false, true, true, true, false),
            Transparent
        );
        assert_eq!(route_renderable(false, true, true, false, false), Opaque);
    }
}
