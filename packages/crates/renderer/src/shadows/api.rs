//! `AwsmRenderer` public setters / getters for shadow state.
//!
//! These wrap the per-`Shadows` API so callers don't have to hold a
//! mutable borrow of two fields at once, and so the lights buffer
//! (which bakes the shadow descriptor index into `LightPacked.row4.z`
//! at pack time) can be marked dirty in the same call that mutates
//! the source-of-truth shadow params.

use crate::{
    lights::{AwsmLightError, Light, LightKey},
    shadows::{
        config::ShadowsConfig,
        error::AwsmShadowError,
        light_shadow::{LightShadowParams, MeshShadowFlags},
    },
    AwsmRenderer,
};

impl AwsmRenderer {
    /// Compiles the shadow caster + EVSM pipelines if a light casts shadows
    /// and they aren't compiled yet. Idempotent and cheap when there is
    /// nothing to do.
    ///
    /// `build()` leaves them out, so an app without shadows never pays for
    /// them. [`Self::commit_load`] calls this, so a light added (or switched
    /// to casting) before a commit just works. Call it yourself only when the
    /// FIRST caster appears without a commit after it: a light added live, a
    /// `cast` flag flipped, a hidden casting light shown. Until then such a
    /// light shines without a shadow, and one warning says so.
    pub async fn ensure_shadow_pipelines_compiled(&mut self) -> crate::error::Result<()> {
        if !self.shadows.any_active() || self.shadows.pipelines_compiled() {
            return Ok(());
        }
        let crate::pipelines::Pipelines {
            render: render_pipelines,
            compute: compute_pipelines,
        } = &mut self.pipelines;
        self.shadows
            .ensure_pipelines_compiled(
                &self.gpu,
                &self.shaders,
                &self.pipeline_layouts,
                render_pipelines,
                compute_pipelines,
            )
            .await?;
        // The packed lights still say "no shadow"
        // (`Shadows::descriptor_index_for_light`).
        self.lights.mark_punctual_dirty();
        Ok(())
    }

    /// Replaces the renderer-wide shadow config. Player / runtime
    /// equivalent of the editor's "shadows" inspector — load the
    /// `ShadowsConfig` from disk (via `awsm_renderer_scene` → `into()`
    /// or a custom build pipeline) and push it in at startup, or push
    /// live edits at runtime (this is what the editor's
    /// `settings_sync` observer does).
    ///
    /// Resource-shaped fields (`atlas_size`, `max_point_shadows`,
    /// `point_shadow_resolution`, `evsm_atlas_size`) tear down and
    /// recreate their GPU textures + dependent bind groups at the
    /// start of the next `write_gpu` (see `Shadows::set_config`) —
    /// not free, so don't poke them at frame rate. The other tunables
    /// (SSCS scalars, blur radius, exponent, debug overlay) take
    /// effect on the next `render()` call. `sscs_enabled` /
    /// `sscs_step_count` are compile-time template constants: they
    /// flag a material-variant recompile that the next `commit_load`
    /// picks up (call it after this, like `set_anti_aliasing`).
    pub fn set_shadows_config(&mut self, config: ShadowsConfig) {
        // SSCS `enabled` + `step_count` drive the shadow module's COMPILE-TIME
        // template (see `PrepPassConfig`'s SSCS fields), so a change to either
        // must re-key + recompile the material pipelines — exactly like
        // `set_anti_aliasing`. Mirror the two into `prep_config` (the carrier
        // threaded to every shadow-consuming pipeline build); when they change,
        // flag the material-variant reconcile so the caller's next `commit_load`
        // recompiles (prep rebuilds lazily from its per-frame key). The SSCS
        // *scalar* params ride `ShadowGlobals` and just re-upload via the
        // `set_config` dirty flag below — no recompile.
        let recompile = self.prep_config.sscs_enabled != config.sscs_enabled
            || self.prep_config.sscs_step_count != config.sscs_step_count;
        self.prep_config.sscs_enabled = config.sscs_enabled;
        self.prep_config.sscs_step_count = config.sscs_step_count;
        // `denoise` gates whether the prep blur pipelines exist at all (they
        // are only compiled while it's on). Mirror it so the next
        // commit_load's config-ensure compiles the pair on an off→on flip;
        // until then `render_blur` warn-skips (never a frame error).
        self.prep_config.denoise = config.denoise;
        // The radius is baked into the blur shader (part of its cache key), so
        // it rides the same config-ensure re-key as `denoise`. Each MSAA
        // branch remembers the radius its blur pair was keyed with, so a
        // later MSAA flip recompiles a branch keyed for an older radius.
        self.prep_config.denoise_radius = config.denoise_radius;
        // The mask resolution picks which prep pipelines exist (the half
        // path is its own shader variant plus a half-resolution pass), so it
        // rides the same config-ensure. The prep pass keeps rendering the
        // path it has compiled until the new one is. The bind-group mark
        // makes the pass allocate (or drop) its half-resolution targets.
        let half = config.mask_resolution == crate::shadows::ShadowMaskResolution::Half;
        if self.prep_config.shadow_mask_half != half {
            self.prep_config.shadow_mask_half = half;
            self.bind_groups
                .mark_create(crate::bind_groups::BindGroupCreate::ShadowsResourcesChange);
        }
        if recompile {
            self.last_ensured_bucket_layout = None;
            self.materials.mark_variants_dirty();
        }
        self.shadows.set_config(config);
    }

    /// Returns the current renderer-wide shadow config.
    pub fn shadows_config(&self) -> &ShadowsConfig {
        self.shadows.config()
    }

    /// Sets a light's shadow parameters. Pass
    /// `LightShadowParams { cast: false, .. }` to disable shadows for a
    /// specific light while keeping the light itself. Takes effect on
    /// the next `render()` call.
    pub fn set_light_shadow_params(
        &mut self,
        key: LightKey,
        params: LightShadowParams,
    ) -> Result<(), AwsmShadowError> {
        self.shadows.params.insert(key, params);
        // The light's `shadow_index` is baked into `LightPacked.row4.z`
        // at pack time via the `shadow_index_for` callback in
        // `Lights::write_gpu`. Changing shadow params can change that
        // index (cast=false → SHADOW_INDEX_NONE, or a freshly assigned
        // descriptor_base when shadows toggle on), so the cached pack
        // must be invalidated even though the light itself didn't move.
        self.lights.mark_punctual_dirty();
        Ok(())
    }

    /// Returns the current shadow parameters for a light, or `None` if
    /// the light has never had shadow params set.
    pub fn light_shadow_params(&self, key: LightKey) -> Option<&LightShadowParams> {
        self.shadows.params.get(key)
    }

    /// Inserts a light and (optionally) its authored shadow params in
    /// one transaction. Pass `Some(LightShadowParams { cast: true, ..  })`
    /// to enable shadows immediately; pass `None` (or
    /// `Some(LightShadowParams::default())`) for an unshadowed light
    /// — callers can still register shadow params later via
    /// [`Self::set_light_shadow_params`], but threading them through
    /// here makes the common "insert a casting light" path one call,
    /// and prevents the two-step pattern from being interrupted by a
    /// frame that sees the light without its shadow registration.
    pub fn insert_light(
        &mut self,
        light: Light,
        shadow_params: Option<LightShadowParams>,
    ) -> std::result::Result<LightKey, AwsmLightError> {
        let key = self.lights.insert(light)?;
        if let Some(params) = shadow_params {
            self.shadows.params.insert(key, params);
        }
        Ok(key)
    }

    /// Removes a light AND every piece of shadow state keyed on it:
    /// the authored shadow params, the cube-pool slot cache (and the
    /// slot's owner field), and any throttle history. Without this
    /// coordinated removal, `params` would keep a stale entry with
    /// `cast = true` forever — `caster_count` / `any_active` would
    /// stay nonzero, and `write_gpu`'s per-frame caster-AABB sweep
    /// would keep running for a light that no longer exists.
    pub fn remove_light(&mut self, key: LightKey) {
        self.shadows.on_light_removed(key);
        self.shadows.parked_params.remove(key);
        self.lights.remove(key);
    }

    /// Switch a light off or back on **without removing it**. An off light
    /// lights nothing and casts no shadow, but keeps its [`LightKey`] — so an
    /// animation channel bound to it stays bound, a game holding the key can
    /// keep writing its parameters, and turning it back on is instant. This
    /// is what hiding a light node means; removing and re-inserting the light
    /// instead (the old way) changed its key and silently dropped every
    /// track that targeted it.
    pub fn set_light_enabled(&mut self, key: LightKey, enabled: bool) {
        if self.lights.get(key).is_none() || self.lights.is_enabled(key) == enabled {
            return;
        }
        if enabled {
            if let Some(params) = self.shadows.parked_params.remove(key) {
                self.shadows.params.insert(key, params);
            }
        } else {
            // Park the authored shadow params and drop the live shadow state
            // (cube slot, throttle history), so an off light costs no shadow
            // pass.
            let params = self.shadows.params.get(key).cloned();
            self.shadows.on_light_removed(key);
            if let Some(params) = params {
                self.shadows.parked_params.insert(key, params);
            }
        }
        self.lights.set_enabled(key, enabled);
    }

    /// False when the light is switched off (see [`Self::set_light_enabled`]).
    pub fn light_enabled(&self, key: LightKey) -> bool {
        self.lights.is_enabled(key)
    }

    /// Removes every light, dropping all per-light shadow state in
    /// lockstep (params / cube slots / throttle history). The
    /// shadow-clear runs first so a subsequent per-frame
    /// `Shadows::write_gpu` doesn't see lights for which the slotmap
    /// entry is already gone.
    pub fn clear_lights(&mut self) {
        self.shadows.clear_all_lights();
        self.lights.clear();
    }

    /// Mutates a light in place, detecting and recovering from a
    /// **kind change** (Directional ↔ Point ↔ Spot). Without this guard
    /// a Directional→Point flip would leave the previous cube-pool
    /// allocation (or lack of one) attached to the new kind: a point
    /// light without a cube slot, or a directional light still owning
    /// one. Detect the discriminant change and re-run the shadow
    /// side's add/remove handshake.
    ///
    /// `params` are preserved across the kind flip so the user's
    /// `cast = true` survives.
    pub fn update_light<F: FnOnce(&mut Light)>(
        &mut self,
        key: LightKey,
        f: F,
    ) -> Result<(), AwsmLightError> {
        let prev_kind = match self.lights.get(key) {
            Some(light) => light.kind_discriminant(),
            None => return Ok(()),
        };
        // Stash the authored shadow params before we touch shadow state.
        let saved_params = self.shadows.params.get(key).cloned();
        self.lights.update(key, f);
        let new_kind = match self.lights.get(key) {
            Some(light) => light.kind_discriminant(),
            None => return Ok(()),
        };
        if new_kind != prev_kind {
            // Drop every shadow-side per-light record (cube slot, throttle,
            // record list) and reinstate the saved params under the new
            // kind. Next `Shadows::write_gpu` allocates fresh views.
            self.shadows.on_light_removed(key);
            if let Some(params) = saved_params {
                self.shadows.params.insert(key, params);
            }
            self.lights.mark_punctual_dirty();
        }
        Ok(())
    }

    /// Mutates a light's shadow params in place. Convenience over the
    /// get-clone-mutate-set pattern.
    pub fn update_light_shadow<F: FnOnce(&mut LightShadowParams)>(
        &mut self,
        key: LightKey,
        f: F,
    ) -> Result<(), AwsmShadowError> {
        if let Some(params) = self.shadows.params.get_mut(key) {
            f(params);
            // See `set_light_shadow_params` — the baked `shadow_index`
            // in the lights buffer must be reconciled.
            self.lights.mark_punctual_dirty();
            Ok(())
        } else {
            Err(AwsmShadowError::UnknownLight)
        }
    }

    /// Sets a mesh's shadow flags. Takes effect on the next `render()`.
    pub fn set_mesh_shadow_flags(
        &mut self,
        key: crate::meshes::MeshKey,
        flags: MeshShadowFlags,
    ) -> Result<(), AwsmShadowError> {
        let mesh = self
            .meshes
            .get_mut(key)
            .map_err(|_| AwsmShadowError::UnknownMesh)?;
        let receive_changed = mesh.receive_shadows != flags.receive;
        let cast_changed = mesh.cast_shadows != flags.cast;
        if flags.cast
            && cast_changed
            && self.features.opaque_path.is_forward()
            && !mesh.has_visibility_geometry
            && mesh.has_transparency_geometry
            && self.materials.alpha_cutoff(mesh.material_key).is_some()
        {
            tracing::warn!(
                "mesh {key:?} casts the shadow of its whole surface, without the holes: on the \
                 forward path only a cutout that cast shadows when it was loaded has the \
                 geometry for them"
            );
        }
        mesh.cast_shadows = flags.cast;
        mesh.receive_shadows = flags.receive;
        // §B: a cast-flag flip changes the shadow caster set without changing the
        // mesh count, so bump the caster-set revision — otherwise a cached view
        // whose view-projection didn't drift would keep a stale shadow.
        if cast_changed {
            self.shadows.bump_shadow_caster_revision();
        }
        // `cast_shadows` is read CPU-side by the shadow render pass at
        // draw time — no GPU state to update. `receive_shadows` is
        // packed into `MaterialMeshMeta.receive_shadows` and read by
        // the lighting shader; patch it in place so the GPU buffer
        // doesn't keep the stale value.
        if receive_changed {
            self.meshes
                .meta
                .set_receive_shadows(key, flags.receive)
                .map_err(|_| AwsmShadowError::UnknownMesh)?;
        }
        // Mirror the flag flip into the spatial index so per-view shadow
        // filters see the latest `cast_shadows` / `receive_shadows`.
        self.sync_spatial_for_mesh(key);
        Ok(())
    }

    /// Returns the current shadow flags for a mesh.
    pub fn mesh_shadow_flags(&self, key: crate::meshes::MeshKey) -> MeshShadowFlags {
        match self.meshes.get(key) {
            Ok(mesh) => MeshShadowFlags {
                cast: mesh.cast_shadows,
                receive: mesh.receive_shadows,
            },
            Err(_) => MeshShadowFlags::default(),
        }
    }
}
