//! `EditorCommand` — the single serializable enum covering every editor
//! mutation. The UI is read-only/informational and never mutates editor state
//! directly; every change is a command (from the MCP agent, or UI affordances)
//! dispatched through the `EditorController`.
//! Commands are **data** (no closures) so they serialize, and non-transient
//! ones are invertible — the inverse is captured at apply-time and pushed onto
//! the undo log (command-sourcing, replacing the old snapshot history).

use serde::{Deserialize, Serialize};

use awsm_renderer_scene::animation::{
    BuiltinParamKind, ClipDirection, ClipLoop, Interp, Keyframe, LayerDoc, LayerModeDoc,
    LightParamKind, SamplerKind, StoredTrack, StripDoc, TrackTarget, TrackValue,
};
use awsm_renderer_scene::particle::{
    ColorOverLifeDef, EmitterSpaceDef, ForceDef, SizeOverLifeDef, SpawnShapeDef,
};
use awsm_renderer_scene::{
    AssetId, EnvSlot, EnvironmentConfig, LodKind, MaterialDef, MaterialShading, NodeId, NodeKind,
    ReflectionProbe, ToneMappingConfig, TransparencyConfig, Trs, VariantId,
};

use awsm_renderer_meshgen::recipe::{Modifier, ModifierStack};

use crate::assets::{AssetEntry, TextureExport};
use crate::mesh_def::{CapturedMesh, VertexOverrides};
use crate::project::BundleOptionsPatch;

use crate::anim_ui::{AnimSel, AnimView, StepKind};
use crate::node_spec::{InsertSpec, NodeSpec};
use crate::shadows_patch::ShadowsPatch;

/// A procedural texture generator the Content Browser can author.
/// Maps to `ProceduralTextureDef` with sensible defaults at apply-time.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ProceduralKind {
    Checker,
    Gradient,
    Noise,
}

/// Alpha/surface mode a custom (dynamic-WGSL) material compiles for. `Mask`
/// carries its alpha cutoff. Mirrors the editor's `AlphaMode` + cutoff pair.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum CustomAlphaMode {
    Opaque,
    Mask { cutoff: f64 },
    Blend,
}

/// One declared slot in a custom material's layout (uniform / texture / buffer).
/// A string-typed mirror of the editor's live `Slot` — `val` is the uniform's
/// default (comma-separated for vectors, e.g. `"0.6, 0.7, 1.0"`); `debug` is the
/// `SetMaterialUniform`'s value — accepted in BOTH encodings so callers
/// don't juggle two formats across the two uniform commands:
/// the editor's comma-separated text form (`"0.85, 0.07, 0.05"`), or the
/// tagged form `{"kind":"vec3","value":[0.85,0.07,0.05]}` — the same
/// encoding `SetNodeMaterialUniform` takes. Untagged: an object parses as
/// `Tagged`, a JSON string as `Text`; nothing else is accepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum UniformValueArg {
    Tagged(crate::dynamic_material::UniformValue),
    Text(String),
}

impl UniformValueArg {
    /// Normalize to the editor's canonical comma-separated text form (what
    /// `Slot::val` stores and `parse_uniform_value` consumes downstream).
    pub fn into_text(self) -> String {
        fn join_f(v: &[f32]) -> String {
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
        fn join_i(v: &[i32]) -> String {
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
        use crate::dynamic_material::UniformValue as V;
        match self {
            UniformValueArg::Text(s) => s,
            UniformValueArg::Tagged(v) => match v {
                V::F32(x) => x.to_string(),
                V::U32(x) => x.to_string(),
                V::Bool(b) => {
                    if b {
                        "1".into()
                    } else {
                        "0".into()
                    }
                }
                V::Vec2(a) => join_f(&a),
                V::Vec3(a) | V::Color3(a) => join_f(&a),
                V::Vec4(a) | V::Color4(a) => join_f(&a),
                V::Mat3(a) => join_f(&a),
                V::Mat4(a) => join_f(&a),
                V::IVec2(a) => join_i(&a),
                V::IVec3(a) => join_i(&a),
                V::IVec4(a) => join_i(&a),
            },
        }
    }
}

impl From<String> for UniformValueArg {
    fn from(s: String) -> Self {
        UniformValueArg::Text(s)
    }
}

/// texture/buffer debug-preview source. Used by `SetCustomMaterialLayout`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SlotSpec {
    pub name: String,
    /// WGSL type, e.g. `"f32"`, `"vec3<f32>"`, `"texture_2d<f32>"`,
    /// `"array<vec4<f32>>"`.
    pub ty: String,
    #[serde(default)]
    pub val: String,
    #[serde(default)]
    pub debug: String,
    /// Texture slots only: the slot's semantic role — decides the bound
    /// image's color space (sRGB decode vs verbatim) and mipmap kind in BOTH
    /// the editor and the player. Defaults to `albedo` (sRGB color); declare
    /// `normal` / `metallic_roughness` / … for data maps or they shade wrong.
    #[serde(default)]
    pub color_kind: crate::TextureColorKind,
}

/// Where `ImportColorLut` gets its `.cube` file from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ColorLutSource {
    /// Fetched by the editor's page: another origin needs CORS headers.
    Url(String),
    /// The text of the file.
    Cube(String),
}

/// The colour LUT `SetPostProcess` sets: `"none"` or `{"asset": "<id>"}`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ColorLutChoice {
    None,
    Asset(AssetId),
}

impl From<Option<AssetId>> for ColorLutChoice {
    fn from(id: Option<AssetId>) -> Self {
        id.map_or(Self::None, Self::Asset)
    }
}

impl From<ColorLutChoice> for Option<AssetId> {
    fn from(choice: ColorLutChoice) -> Self {
        match choice {
            ColorLutChoice::None => None,
            ColorLutChoice::Asset(id) => Some(id),
        }
    }
}

/// Which texture slot of a built-in/inline `MaterialDef` a `SetBuiltinTexture`
/// targets (mirrors the glTF PBR texture set).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum BuiltinTextureSlot {
    BaseColor,
    MetallicRoughness,
    Normal,
    Occlusion,
    Emissive,
    /// Secondary/detail slots (secondary-maps extension). Binding requires the
    /// mesh's selected material to have `extensions.secondary_maps` enabled
    /// (enable it on the LIBRARY material via `update_builtin_material`) —
    /// the extension is pipeline-shaped, the binds are per-mesh data.
    SecondaryBaseColor,
    SecondaryNormal,
    SecondaryMetallicRoughness,
    SecondaryOcclusion,
    SecondaryEmissive,
}

/// A world axis to snap the viewport camera to (the nav-cube directions). The
/// camera ends up on that axis looking back at the orbit target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum CameraAxis {
    PosX,
    NegX,
    PosY,
    NegY,
    PosZ,
    NegZ,
}

/// Top-level workspace mode (the Scene/Material switch in the top bar).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum EditorMode {
    #[default]
    Scene,
    Material,
    Animation,
}

/// One vertex's skin-weight rewrite for [`EditorCommand::SetSkinWeights`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SkinWeightEntry {
    /// ORIGINAL vertex index (the skin stream is per original vertex).
    pub vertex: u32,
    /// Joint-array indices (4 influences; pad unused with 0).
    pub joints: [u32; 4],
    /// Influence weights (pad unused with 0.0).
    pub weights: [f32; 4],
}

/// Every editor mutation, as serializable data.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum EditorCommand {
    /// Switch the workspace mode. **Transient** — dispatched but not recorded in
    /// the undo log.
    SwitchMode { mode: EditorMode },

    /// Set the current selection (ordered; last = primary/anchor). **Transient**
    /// — the UI computes single/ctrl-toggle/shift-range and dispatches the
    /// resulting set.
    SetSelection { ids: Vec<NodeId> },

    /// Record a read-only **vertex-selection highlight**: "these vertices of
    /// this node are selected". **Transient** observability (like
    /// [`SetSelection`]) — session-local view state, never recorded in the undo
    /// log and never mutating geometry. The bridge draws a small marker at each
    /// selected vertex in the viewport. An empty `indices` clears the highlight.
    SetVertexSelection { node: NodeId, indices: Vec<u32> },

    /// Apply a list of commands as one atomic step: they run in order and
    /// collapse into a **single undo entry** (so undo reverses the whole batch).
    /// The MCP `dispatch_batch` round-trips here. Inverse: a `Batch` of the
    /// sub-inverses, reversed.
    Batch(Vec<EditorCommand>),

    /// Replace a node's kind config (per-kind property edits — light color/
    /// intensity, geometry params, camera fov, …). The bridge re-materializes on
    /// kind change, so geometry/material edits update live. Boxed (NodeKind is
    /// the largest payload). Inverse: restore the prior kind. Coalesces.
    SetKind { id: NodeId, kind: Box<NodeKind> },

    /// Set the LOD `kind` on `root` and EVERY descendant LOD-bearing mesh (Mesh /
    /// SkinnedMesh / Instancer / InstancesAlongCurve) in one shot — the bulk
    /// authoring control. `root` may be any node (a Group, Light, etc.); it
    /// applies to itself if it's a mesh and recurses into all children. Expands
    /// internally to a `Batch` of `SetKind` edits, so it re-materializes each
    /// affected mesh and undoes as a single step. Inverse: the `Batch` of prior
    /// kinds.
    SetSubtreeLod { root: NodeId, kind: LodKind },

    /// **Patch** a node's kind with an [RFC 7386](https://datatracker.ietf.org/doc/html/rfc7386)
    /// JSON merge-patch (§3) — the composable alternative to resending the entire
    /// `NodeKind` via `SetKind`. The node's current kind is serialized to JSON, the
    /// `patch` is merged in (fields present overwrite; `null` removes a key; nested
    /// objects merge recursively; arrays replace wholesale), and the result is
    /// deserialized back. The patched JSON **must still be a valid `NodeKind`** —
    /// rejected loudly otherwise (never a silent no-op). Pairs with
    /// `get_node_details` (read the exact shape + field names, then send just the
    /// delta). Re-materializes like `SetKind`. Inverse: restore the prior kind.
    PatchKind {
        id: NodeId,
        patch: serde_json::Value,
    },

    /// Typed, **patch-style** config for a `ParticleEmitter` node (§4) — the
    /// discoverable companion to `InsertParticle` (which only creates the node).
    /// Every field is optional; send any subset and only those change (the rest
    /// keep their current values). The node must be a `ParticleEmitter` (rejected
    /// otherwise). Re-materializes like `SetKind`. Inverse: restore the prior kind.
    /// (For anything not covered here — e.g. `texture` — use `PatchKind`.)
    SetParticleEmitter {
        node: NodeId,
        #[serde(default)]
        spawn_rate: Option<f32>,
        #[serde(default)]
        burst_count: Option<u32>,
        #[serde(default)]
        max_alive: Option<u32>,
        #[serde(default)]
        one_shot: Option<bool>,
        #[serde(default)]
        space: Option<EmitterSpaceDef>,
        #[serde(default)]
        shape: Option<SpawnShapeDef>,
        /// `[min, max]` initial speed range (m/s).
        #[serde(default)]
        initial_speed: Option<[f32; 2]>,
        /// `[min, max]` lifetime range (seconds).
        #[serde(default)]
        lifetime: Option<[f32; 2]>,
        /// `[min, max]` spawn-size range.
        #[serde(default)]
        size: Option<[f32; 2]>,
        #[serde(default)]
        forces: Option<Vec<ForceDef>>,
        #[serde(default)]
        color_over_life: Option<ColorOverLifeDef>,
        #[serde(default)]
        size_over_life: Option<SizeOverLifeDef>,
        /// Route through the transparent-blend pass (true alpha fades: smoke /
        /// soft glows) instead of the cheaper opaque-emissive path.
        #[serde(default)]
        blend: Option<bool>,
        /// Bind a billboard SPRITE texture (asset id) the particles sample —
        /// e.g. a soft radial-alpha disc (import one with `import_texture_from_url`)
        /// for soft-edged particles instead of hard squares. Pair with `blend: true`
        /// so the sprite's alpha actually fades the edges. `Some(None)` clears it.
        #[serde(default)]
        texture: Option<Option<AssetId>>,
    },

    /// REPLACE an `Instancer` node's entire instance-transform list in one step
    /// — the bulk authoring path (one command for N instances; mirrors
    /// `SetTrackKeys` for keyframes). Optionally replaces the per-instance
    /// color list in the same step (`None` leaves the current colors
    /// untouched). The node must be an `Instancer` (rejected loudly
    /// otherwise). Re-materializes like `SetKind`. Inverse: restore the prior
    /// kind (a `SetKind`), so undo restores the previous transform list
    /// exactly.
    SetInstancerTransforms {
        node: NodeId,
        /// One local transform per instance (relative to the node's transform).
        transforms: Vec<Trs>,
        /// Optional replacement per-instance color list (RGBA; shorter than
        /// `transforms` repeats the last value). `None` = keep current.
        #[serde(default)]
        per_instance_colors: Option<Vec<[f32; 4]>>,
    },

    /// Set a node's local transform (TRS). Inverse: restore the prior transform.
    /// Consecutive `SetTransform`s on the same node coalesce into one undo step
    /// (so a drag-scrub is a single undo).
    SetTransform { id: NodeId, transform: Trs },

    /// Rename a node. Inverse: rename back to the prior name.
    Rename { id: NodeId, name: String },

    /// Set a node's visibility (eye toggle). Inverse: restore prior value.
    SetVisible { id: NodeId, visible: bool },

    /// Set a node's locked flag. Inverse: restore prior value.
    SetLocked { id: NodeId, locked: bool },

    /// Set a node's prefab-root flag. Inverse: restore prior value.
    SetPrefab { id: NodeId, prefab: bool },

    /// Deep-clone a node (fresh ids) as a following sibling. `new_id` (optional,
    /// caller-minted) forces the clone's **root** id so the MCP `duplicate_node`
    /// can echo it back (§6); `None` mints one. Descendants always get fresh ids.
    /// Clip tracks targeting nodes INSIDE the duplicated subtree are extended
    /// with retargeted duplicates driving the cloned nodes, so the clip
    /// animates the original AND the clone. Inverse: `Delete` of the new root
    /// (wrapped in a `Batch` with `DeleteTrack`s when tracks were retargeted).
    Duplicate {
        id: NodeId,
        #[serde(default)]
        new_id: Option<NodeId>,
    },

    /// Reparent a node under `new_parent` at `index` (root when `None`).
    /// Inverse: reparent back to its prior parent + index.
    Reparent {
        id: NodeId,
        new_parent: Option<NodeId>,
        index: Option<usize>,
    },

    /// Start a fresh, empty project.
    NewProject,

    /// Round-trip self-test: bake the CURRENT project to an in-memory player
    /// bundle (`scene.toml` + `assets/`), reset to an empty project, then load
    /// that bundle back through `awsm_renderer_scene_loader::populate_awsm_scene` — the
    /// player/runtime path. Destructive (replaces the open project with the
    /// reloaded bundle); not undoable. Lets an agent screenshot-compare the
    /// editor's authored render against the runtime reload over MCP.
    ///
    /// While the bundle is up the editor hosts it as a player would: clips
    /// play (`update_animations` every frame; `set_playing` pauses,
    /// `set_playhead` scrubs), particle emitters are ticked, and the viewport
    /// can look through the bundle's own cameras (`set_active_camera` with the
    /// camera node's id — node ids are the same in the bundle — or `camera`
    /// here). The project is kept aside and comes back with
    /// [`EditorCommand::ExitPlayerBundle`].
    LoadPlayerBundle {
        /// Name (or id) of a Camera node to view the bundle through. Omitted:
        /// the camera that was active before the load stays active, else the
        /// free camera.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        camera: Option<String>,
    },

    /// Leave the player preview started by
    /// [`EditorCommand::LoadPlayerBundle`]: free everything the bundle load
    /// created and restore the project exactly as it was before the preview
    /// (scene tree, assets, materials, clips, undo history reset). A no-op
    /// error when no preview is up. Not undoable.
    ExitPlayerBundle,

    /// Round-trip self-test on the EDITOR path: serialize the CURRENT project to
    /// an in-memory representation (`project.toml` + captured-mesh `.mesh.bin`),
    /// reset, then reload it through `apply_project` — the same path as
    /// `load_from_dir`, but with no filesystem directory picker (so it's
    /// scriptable over MCP). Unlike `LoadPlayerBundle` (which uses the runtime
    /// `populate_awsm_scene` path and leaves the editor tree EMPTY), this rebuilds
    /// the editor scene tree, so an agent can verify what survives a project
    /// save→reload (captured meshes / materials / clips) and what doesn't.
    /// Destructive (replaces the open project with the reloaded one); not undoable.
    ReloadProjectInMemory,

    /// Debug **destructive self-test**: prove a project save→load is lossless
    /// END TO END. Serializes the open project to its persisted form (the same
    /// `project.toml` + side-file bytes a Save writes), clears **every** session
    /// byte cache — including the captured-mesh cache that
    /// `ReloadProjectInMemory` deliberately keeps warm (exactly where a
    /// historical byte-loss bug hid) — then re-applies the serialized project
    /// through the same path as a directory Load. A save-census (asset / byte /
    /// clip / material counts) is taken before and after; the resulting report
    /// (`before` / `after` / `equal` / `lossless`) is served by the
    /// `VerifyRoundtripReport` query and surfaced via the activity/census path.
    /// Replaces the open project with the reloaded one; NOT undoable.
    VerifyRoundtrip,

    /// Insert a fresh node (from a ribbon Insert action) under `parent` (root
    /// when `None`). **Carries its `id`** (minted by the dispatcher, not in
    /// `apply`) so the command is deterministic data — the MCP path can echo the
    /// new id without a snapshot round-trip, and a cross-tab replay produces the
    /// *same* id in every tab. Idempotent: applying it when the id already exists
    /// is a no-op. Inverse: `Delete` of the new node.
    Insert {
        id: NodeId,
        spec: InsertSpec,
        parent: Option<NodeId>,
    },

    /// Fit a convex-hull collider to `source`'s subtree meshes and insert it
    /// (sibling of `source` unless `parent` is given). The hull is computed
    /// at apply time from the CPU mesh caches — vertices in source-local
    /// space with `source`'s own scale baked in, since collider node scale
    /// is locked to 1 — then decimated to at most `max_points` (default 48,
    /// clamped 4..=254 to match the physics host's Box3D hull limit).
    /// Carries its `id` like `Insert` (idempotent, replay-stable).
    /// Inverse: `Delete` of the new node.
    InsertHullFromNode {
        id: NodeId,
        source: NodeId,
        #[serde(default)]
        parent: Option<NodeId>,
        #[serde(default)]
        max_points: Option<u32>,
        /// Subtrees under `source` to leave OUT of the fit (each id prunes
        /// that node and everything below it). The escape hatch for rigs
        /// whose subtree carries geometry that is not "the body" — socketed
        /// equipment under hand bones, a telescoping segment stored at full
        /// extension, editor-only markers.
        #[serde(default)]
        exclude: Vec<NodeId>,
    },

    /// Re-insert a captured node subtree at `index` under `parent` (preserving
    /// ids). This is the inverse of `Delete` — undoing a delete restores the
    /// exact subtree. `node` is boxed (it's the largest variant payload).
    InsertTree {
        node: Box<NodeSpec>,
        parent: Option<NodeId>,
        index: Option<usize>,
    },

    /// Remove the node with `id` (and its subtree). Inverse: `InsertTree` of the
    /// captured subtree at its original position.
    Delete { id: NodeId },

    /// Load a project from a base URL (gesture-free; fetches `<base>/project.toml`
    /// and the referenced material/asset files). The external/MCP + headless-test
    /// entry point. Full implementation is future work; the seam exists now.
    LoadProjectFromUrl { base_url: String },

    /// Import a glTF model from a URL (gesture-free). Pairs with the file-picker
    /// variant `ImportModelFromFile`.
    ImportModelFromUrl { url: String },

    /// Import a PRE-BAKED cluster/cluster-LOD asset (from the `awsm-renderer-lod-bake` CLI) as
    /// a VIEW-ONLY [`crate::tree::NodeKind::ClusterMesh`] node. `clusters_url` points
    /// at the baked `<id>.clusters.bin`; the editor fetches + parses it, renders it
    /// through the bounded cluster pipeline (the SAME path the player uses — no
    /// in-editor re-baking, no dense explode that would crash on a huge mesh), and
    /// adds a movable node. View-only: a cluster mesh has no editable geometry stack.
    ImportClusterAsset { clusters_url: String },

    /// Set (or clear) a collider node's contact parameters — the universal core
    /// plus an optional per-engine extension block.
    ///
    /// Whole-value replace, not a patch: the params are a small, fully-specified
    /// struct whose fields interact (MuJoCo's torsional/rolling friction are
    /// inert below their `condim` thresholds), so merging half of one authored
    /// block into another is more confusing than restating it. `params: None`
    /// clears the block back to the engine's defaults.
    /// Inverse: restore the previous params.
    SetPhysicsParams {
        node: NodeId,
        #[serde(default)]
        params: Option<awsm_renderer_scene::collider::PhysicsParams>,
    },

    /// Import a compiled MuJoCo model from an `awsm-renderer-mujoco-export`
    /// sidecar (`<name>.mujoco.json`), plus the companion geometry GLB the
    /// sidecar names.
    ///
    /// Mints a **sim instance root** — user-placeable, carrying the Z-up→Y-up
    /// convention rotation and the model's fingerprint — with one node per geom
    /// beneath it, each stamped with its MuJoCo geom id so a running simulation
    /// can bind to it. Geoms outside the instance's visible groups are skipped
    /// for rendering but still counted in the id space the stream addresses.
    ///
    /// We never read MJCF/URDF: the sidecar and GLB are what MuJoCo's own
    /// compiler produced, via the offline exporter.
    ImportMujocoFromUrl {
        sidecar_url: String,
        /// `None` adds a NEW instance — which is what composing two robots into
        /// one world needs, so importing the same model twice is never
        /// second-guessed. `Some(node)` re-imports into that existing instance
        /// in place, refreshing everything the model owns (poses, geometry,
        /// fingerprint) while keeping the user's placement and per-geom material
        /// assignments.
        #[serde(default)]
        reimport: Option<NodeId>,
    },

    /// Import a glTF model from a locally-picked file. `url` is a `blob:` object
    /// URL minted from the picked `File`; `name` is the real filename (used for
    /// `.glb`/`.gltf` type inference — blob URLs have no extension — and the
    /// Outliner label). Not serialized into project history (the blob URL is
    /// session-local); treated as transient for undo.
    ImportModelFromFile { name: String, url: String },

    /// Import a raster texture from a URL (gesture-free): fetch + decode + upload
    /// to the GPU, then add a `TextureDef::Raster` asset. **Carries its `id`**
    /// (caller-minted, idempotent) so the MCP path can echo it. Inverse:
    /// `DeleteAsset` of the new id.
    ImportTextureFromUrl { id: AssetId, url: String },

    /// Register a KTX2 cubemap asset that resolves from a URL (the env-sync
    /// fetches the bytes on apply — see `AssetSource::Url`). Used to wire a
    /// skybox / IBL-prefiltered / IBL-irradiance cubemap for `SetEnvironment`
    /// from a URL, the cubemap analogue of `ImportTextureFromUrl` (which only
    /// makes 2D rasters). **Carries its `id`** (caller-minted, idempotent) so
    /// the MCP path can reference it in a following `SetEnvironment`. Inverse:
    /// `DeleteAsset` of the new id.
    ImportKtxEnvFromUrl { id: AssetId, url: String },

    /// Import a 3D colour LUT (a `.cube` file) as an asset, for
    /// `SetPostProcess::grade_lut`. It is read right away, so a file that is not
    /// a 3D LUT fails this command. Importing does not apply it. **Carries its
    /// `id`** (caller-minted, idempotent). Inverse: `DeleteAsset` of the new id.
    ImportColorLut {
        id: AssetId,
        /// What the asset is called; without one, the file name in the URL.
        #[serde(default)]
        name: Option<String>,
        source: ColorLutSource,
    },

    /// Create a fresh custom material asset (Content Browser "+ Material") of the
    /// given shading family. Inserts a `MaterialDef` into the project asset table
    /// and selects it. **Carries its `id`** (caller-minted, idempotent) so the
    /// MCP path can echo it. Inverse: `DeleteAsset` of the new id.
    AddMaterialAsset {
        id: AssetId,
        shading: MaterialShading,
    },

    /// Create a fresh procedural texture asset (Content Browser "+ Texture").
    /// **Carries its `id`** (caller-minted, idempotent). Inverse: `DeleteAsset`
    /// of the new id.
    AddTextureAsset { id: AssetId, proc: ProceduralKind },

    /// Remove an asset from the project asset table. Inverse: `RestoreAsset` with
    /// the captured entry (so undo round-trips the exact asset + id).
    DeleteAsset { id: AssetId },

    /// Re-insert a captured asset entry at its original id (the inverse of
    /// `DeleteAsset`). `entry` is boxed — `AssetEntry` is a large payload.
    RestoreAsset { id: AssetId, entry: Box<AssetEntry> },

    /// Set a texture asset's per-texture bundle-bake export encoding (see
    /// [`TextureExport`]). Persisted in the project; the player-bundle bake
    /// consults it per texture. `None` restores the default (lossless WebP).
    /// Inverse: a `SetTextureExport` carrying the previous value.
    SetTextureExport {
        id: AssetId,
        export: Option<TextureExport>,
    },

    /// Patch the project's player-bundle export options (mesh compression /
    /// quantization / texture default — see
    /// [`BundleOptions`](crate::BundleOptions)): `None` fields preserve.
    /// Persisted in project.toml; consulted by every bundle bake. Inverse: a
    /// `SetBundleOptions` replacing the previous options wholesale.
    SetBundleOptions { patch: BundleOptionsPatch },

    /// Delete every asset NOT reachable from the live scene (no node material /
    /// mesh / texture / buffer binding, environment KTX, or animation target
    /// references it, directly or transitively) — and every Material-library
    /// entry (built-in or custom WGSL) that no node variant and no animation
    /// track refers to. One atomic step: the inverse is a `Batch` of
    /// `RestoreAsset` / `RestoreMaterial` so a single undo brings them all back.
    PurgeUnusedAssets,

    /// Re-insert a captured Material-library entry at its original id (the
    /// inverse of a purge removing it). Boxed — the entry carries the full
    /// WGSL + slot layout.
    RestoreMaterial {
        #[cfg_attr(feature = "schemars", schemars(with = "serde_json::Value"))]
        material: Box<crate::project::StoredMaterial>,
    },

    /// Select an asset in the Content Browser (routes the right rail to the Asset
    /// Inspector). **Transient** — `None` clears back to the node inspector.
    SetAssetSelection { id: Option<AssetId> },

    /// Create a fresh custom WGSL (dynamic) material and make it the current
    /// Studio material. Auto-registers on create + on edit (no manual Register).
    /// **Carries its `id`** (caller-minted, idempotent) so the MCP path can echo
    /// it without a snapshot round-trip.
    AddCustomMaterial { id: AssetId },

    /// Create a fresh **built-in** library material (PBR / Unlit / Toon) and make
    /// it current. Carries shared variant settings; per-mesh uniform values are
    /// set on each assigned mesh. Needs no compile. **Carries its `id`**
    /// (caller-minted, idempotent).
    AddBuiltinMaterial {
        id: AssetId,
        shading: MaterialShading,
    },

    /// Replace a built-in library material's VARIANT definition wholesale —
    /// shading model + its knobs (Toon bands, FlipBook grid/playback), alpha
    /// mode, double-sided, vertex colours, texture bindings, extensions. The
    /// full `MaterialDef` is sent (not a delta) so the edit is one idempotent,
    /// undoable step; assigned meshes re-materialize (debounced). This is the
    /// ONLY mutation path for built-in variants (the studio UI routes through
    /// it too — the "all via controller" rule), and the agent path for e.g.
    /// authoring a Mask-mode FlipBook. Inverse: restore the prior def.
    UpdateBuiltinMaterial { id: AssetId, def: Box<MaterialDef> },

    /// Delete a custom WGSL material.
    DeleteCustomMaterial { id: AssetId },

    /// Set the material the Studio is editing. **Transient**.
    SetCurrentMaterial { id: Option<AssetId> },

    /// Register (compile to a renderer bucket) the current custom material.
    /// Validates the WGSL and flips the `registered` flag; the real GPU
    /// registration + bucket accounting is future work.
    RegisterMaterial { id: AssetId },

    /// Replace a custom (dynamic-WGSL) material's shader source. The handler sets
    /// the live `wgsl` field; the controller-owned auto-register pipeline observes
    /// it and recompiles (debounced) — so this works headlessly, with no Studio
    /// UI mounted. Inverse: restore the prior source. The remote/MCP authoring
    /// path (the Studio textarea writes the live model directly).
    SetCustomMaterialWgsl { id: AssetId, wgsl: String },

    /// Replace a custom MASK material's **second** (alpha-only) WGSL window —
    /// the cheap `f32`-returning fragment compiled into the masked
    /// visibility-raster variant so the cutout is alpha-tested (holes
    /// see-through + hole-shaped shadows + transmission-through-holes). Only
    /// meaningful when the material's alpha mode is Mask; empty clears it.
    /// Sets the live `alpha_wgsl` field (auto-register observes + recompiles).
    /// Inverse: restore the prior source.
    SetCustomMaterialAlphaWgsl { id: AssetId, wgsl: String },

    /// Replace a custom material's **third** (vertex-displacement) WGSL window —
    /// the body wrapped into `custom_displace_vertex` and compiled into the
    /// geometry/shadow raster so the material moves its own vertices in LOCAL
    /// space (post-morph, pre-skin). Empty clears it (→ shared fast pipeline).
    /// Sets the live `vertex_wgsl` field (auto-register observes + recompiles).
    /// Inverse: restore the prior source.
    SetCustomMaterialVertexWgsl { id: AssetId, wgsl: String },

    /// Set the scene environment (skybox + IBL). Stored in `scene.environment`
    /// (serialized to TOML); the `env_sync` bridge uploads the cubemaps as a
    /// side effect. Inverse: restore the prior environment.
    SetEnvironment { env: EnvironmentConfig },

    /// Patch the scene environment: only the `Some` slots change; a `None` slot
    /// PRESERVES the current config. This is what the MCP `set_environment`
    /// tool dispatches, so setting just one slot (skybox / specular / irradiance)
    /// no longer silently resets the others to `BuiltInDefault` — the split
    /// skybox/IBL workflow (neutral background, keyed reflections, default-sky
    /// irradiance + custom specular, …) survives sequential calls. Inverse:
    /// restore the prior full environment.
    PatchEnvironment {
        skybox: Option<EnvSlot>,
        specular: Option<EnvSlot>,
        irradiance: Option<EnvSlot>,
        /// Box-projected reflection probe (parallax-corrected specular env).
        /// `None` preserves the current probe; `Some` replaces the whole
        /// probe block (including its enabled flag). `#[serde(default)]`
        /// keeps older wire payloads (no probe key) deserializing.
        #[serde(default)]
        probe: Option<ReflectionProbe>,
        /// Per-slot environment rotations (Euler DEGREES, X then Y then Z),
        /// independent of each other exactly like the three slots above:
        /// `None` PRESERVES that slot's current rotation, `Some([0,0,0])`
        /// clears it. `#[serde(default)]` keeps older wire payloads
        /// deserializing.
        #[serde(default)]
        skybox_rotation: Option<[f32; 3]>,
        #[serde(default)]
        specular_rotation: Option<[f32; 3]>,
        #[serde(default)]
        irradiance_rotation: Option<[f32; 3]>,
        /// Per-slot progressive-streaming ladders (ascending-quality KTX2
        /// cubemap assets; players apply the slot's base first and stream
        /// these in). `None` PRESERVES that slot's current ladder;
        /// `Some(vec![])` clears it. `#[serde(default)]` keeps older wire
        /// payloads deserializing.
        #[serde(default)]
        skybox_stream: Option<Vec<AssetId>>,
        #[serde(default)]
        specular_stream: Option<Vec<AssetId>>,
        #[serde(default)]
        irradiance_stream: Option<Vec<AssetId>>,
    },

    /// Patch the renderer-wide shadow config on `scene.shadows` (persisted into
    /// `project.toml` + the player bundle; the `settings_sync` observer pushes
    /// the whole block into the renderer live). Only the `Some` fields of the
    /// patch change — see [`ShadowsPatch`] for per-field semantics and clamps.
    /// `sscs_enabled` / `sscs_step_count` recompile the shadow-consuming
    /// pipelines; `atlas_size` / `evsm_atlas_size` / `max_point_shadows` /
    /// `point_shadow_resolution` recreate GPU textures + bind groups at the
    /// next frame; everything else is a live uniform. Inverse: a full-replace
    /// patch of the prior values. Supersedes `SetShadowsSscs` for new call
    /// sites.
    SetShadows { patch: ShadowsPatch },

    /// Patch the global SSCS (screen-space contact-shadow) settings on
    /// `scene.shadows` (persisted; the `settings_sync` observer pushes them into
    /// the renderer live). Every field is optional — only the `Some` ones change.
    /// `enabled` + `step_count` recompile the shadow-consuming pipelines (they're
    /// compile-time template constants); the scalars are live uniforms. Inverse:
    /// restore the prior SSCS values.
    ///
    /// LEGACY: the SSCS-only subset of [`Self::SetShadows`]. Kept so an older
    /// MCP binary (or a recorded undo history) still applies; new call sites
    /// dispatch `SetShadows`.
    SetShadowsSscs {
        enabled: Option<bool>,
        step_count: Option<u32>,
        step_world: Option<f32>,
        thickness: Option<f32>,
        directional_darkening: Option<f32>,
        punctual_darkening: Option<f32>,
    },

    /// Patch the global post-processing settings on `scene.post_process`
    /// (persisted into the project + player bundle; the `settings_sync` bridge
    /// pushes them into the renderer live). Every field is optional — only the
    /// `Some` ones change. `tonemapping` / `bloom` / `dof` recompile the
    /// effects/display pipelines; `exposure` is a live uniform. Inverse:
    /// restore the prior values.
    SetPostProcess {
        tonemapping: Option<ToneMappingConfig>,
        bloom: Option<bool>,
        dof: Option<bool>,
        exposure: Option<f32>,
        bloom_threshold: Option<f32>,
        bloom_knee: Option<f32>,
        bloom_intensity: Option<f32>,
        bloom_scatter: Option<f32>,
        // The SSR fields are `#[serde(default)]` so a pre-SSR sender (e.g. an
        // MCP binary built before this field set) still deserializes into the
        // newer editor over the JSON `/editor` websocket — the SSR fields just
        // default to `None` (leave unchanged). Keeps the protocol
        // forward/backward compatible without a lockstep rebuild.
        /// Screen-space reflections on/off. Records nothing when off.
        #[serde(default)]
        ssr_enabled: Option<bool>,
        /// How strongly the traced scene replaces the environment (live uniform).
        #[serde(default)]
        ssr_intensity: Option<f32>,
        /// SSR max ray length, world units (live uniform).
        #[serde(default)]
        ssr_max_distance: Option<f32>,
        /// SSR hit thickness, world units (live uniform).
        #[serde(default)]
        ssr_thickness: Option<f32>,
        /// SSR linear-march step budget (live uniform).
        #[serde(default)]
        ssr_max_steps: Option<u32>,
        /// Above this spread a pixel reflects the environment (live uniform).
        #[serde(default)]
        ssr_spread_cutoff: Option<f32>,
        /// SSR screen-border fade width 0..1 (live uniform).
        #[serde(default)]
        ssr_edge_fade: Option<f32>,
        /// SSR temporal reprojection on/off (STRUCTURAL — recompiles).
        #[serde(default)]
        ssr_temporal: Option<bool>,
        /// SSR resolution scale: 0.5 half-res, 1.0 full-res (STRUCTURAL — recompiles).
        #[serde(default)]
        ssr_resolution_scale: Option<f32>,
        /// SSR temporal history blend weight 0..1 — the fraction of the previous
        /// frame's accumulated reflection kept each frame (higher = smoother but
        /// more ghosting). Live uniform; only meaningful when `ssr_temporal` is on.
        #[serde(default)]
        ssr_temporal_weight: Option<f32>,
        #[serde(default)]
        ssr_debug: Option<u32>,
        /// Software-BVH reflections toggle (structural — rebuilds the SSR
        /// pass). Persisted like `ssr_temporal`.
        #[serde(default)]
        ssr_bvh_reflections: Option<bool>,
        // Atmosphere fields carry the same `#[serde(default)]` discipline as
        // the SSR block above, for the same forward/backward-compat reason.
        /// How haze is integrated: `Off` / `Fog` (analytic) / `Volumetric`
        /// (froxel, with light shafts). STRUCTURAL — selects which haze term,
        /// if any, is compiled into the effects shader.
        #[serde(default)]
        atmosphere_mode: Option<crate::AtmosphereMode>,
        /// Linear RGB an infinitely distant surface fades to (live uniform).
        #[serde(default)]
        atmosphere_color: Option<[f32; 3]>,
        /// Haze extinction per meter; the 1/e distance is `1 / density`
        /// (live uniform).
        #[serde(default)]
        atmosphere_density: Option<f32>,
        /// World Y at which haze density is full (live uniform).
        #[serde(default)]
        atmosphere_base_height: Option<f32>,
        /// Exponential thinning per meter above `atmosphere_base_height`;
        /// 0 = uniform medium (live uniform).
        #[serde(default)]
        atmosphere_height_falloff: Option<f32>,
        /// Henyey-Greenstein phase anisotropy (0 isotropic, >0 forward).
        /// Live uniform; only read in `Volumetric` mode.
        #[serde(default)]
        atmosphere_scattering_anisotropy: Option<f32>,
        /// Far plane of the froxel volume in meters (live uniform).
        #[serde(default)]
        atmosphere_volumetric_distance: Option<f32>,
        /// Temporally reproject the froxel volume (STRUCTURAL). Only
        /// meaningful in `Volumetric` mode.
        #[serde(default)]
        atmosphere_volumetric_temporal: Option<bool>,
        /// Colour grade on/off (STRUCTURAL). Off compiles nothing.
        #[serde(default)]
        grade_enabled: Option<bool>,
        /// Grade: gain per channel, 1 is neutral (live uniform).
        #[serde(default)]
        grade_slope: Option<[f32; 3]>,
        /// Grade: added per channel, 0 is neutral (live uniform).
        #[serde(default)]
        grade_offset: Option<[f32; 3]>,
        /// Grade: exponent per channel, 1 is neutral, above darkens the
        /// midtones; must be above 0 (live uniform).
        #[serde(default)]
        grade_power: Option<[f32; 3]>,
        /// Grade: 1 is neutral, 0 greyscale (live uniform).
        #[serde(default)]
        grade_saturation: Option<f32>,
        /// Grade: how much darker the corners are, 0 .. 1 (live uniform).
        #[serde(default)]
        grade_vignette: Option<f32>,
        /// Grade: an imported 3D LUT, applied after the CDL (whether there is
        /// one is STRUCTURAL).
        #[serde(default)]
        grade_lut: Option<ColorLutChoice>,
        /// Grade: how much of the LUT is used, 0 .. 1 (live uniform).
        #[serde(default)]
        grade_lut_strength: Option<f32>,
        /// Grade: WGSL that defines `custom_grade`, applied after the LUT
        /// (STRUCTURAL). An empty string removes it. WGSL that does not compile
        /// fails the command.
        #[serde(default)]
        grade_shader: Option<String>,
        /// Grade: numbers for the shader, its `input.params` (live uniform).
        #[serde(default)]
        grade_params: Option<[f32; 8]>,
        /// How blended surfaces that cover each other are combined (STRUCTURAL:
        /// compiles their shaders).
        #[serde(default)]
        transparency: Option<TransparencyConfig>,
    },

    /// Set editor viewport view options — partial update, every field
    /// `Option` (only the ones you pass change). **Transient** — view state
    /// (same class as camera/selection): NOT persisted to the project, not
    /// recorded in the undo log. The read half is `EditorQuery::ViewOptions`.
    /// Agents: turn `grid`/`gizmos`/`light_gizmos`/`skeleton_viz` OFF for
    /// clean feature-verification screenshots, restore after.
    SetViewOptions {
        /// Ground grid visibility.
        #[serde(default)]
        grid: Option<bool>,
        /// Transform gizmo visibility.
        #[serde(default)]
        gizmos: Option<bool>,
        /// Pickable light-icon HUD markers.
        #[serde(default)]
        light_gizmos: Option<bool>,
        /// Camera frustum gizmo (wireframe frustum per camera node).
        #[serde(default)]
        camera_gizmos: Option<bool>,
        /// Skeleton bone-line overlay on skinned rigs.
        #[serde(default)]
        skeleton_viz: Option<bool>,
        /// Auto-switch the workspace to the mode a remote command edits
        /// (default off).
        #[serde(default)]
        follow_agent: Option<bool>,
        /// The agent activity narration overlay + panel spotlight (default off).
        #[serde(default)]
        activity_overlay: Option<bool>,
        /// MCP info/error toasts (default off).
        #[serde(default)]
        mcp_notifications: Option<bool>,
        /// Viewport MSAA (4x). STRUCTURAL — flipping recompiles AA-variant
        /// pipelines; wait_render_settled after.
        #[serde(default)]
        msaa: Option<bool>,
        /// SMAA post-process AA (independent of MSAA).
        #[serde(default)]
        smaa: Option<bool>,
        /// Supersampling factor (1.0 = off, up to 2.0): internal render
        /// targets scale up and the display pass downsamples. STRUCTURAL-ish
        /// (rebuilds render targets next frame); wait_render_settled after.
        #[serde(default)]
        render_scale: Option<f32>,
        /// Anisotropic texture filtering (default on). Runtime sampler swap.
        #[serde(default)]
        anisotropy: Option<bool>,
    },

    /// Set the anti-aliasing: the mode, and TAA's settings. `mode`,
    /// `taa_preset`, `taa_render_scale`, `taa_sharpen`, `taa_disocclusion`
    /// and `taa_tuning` are persisted on `scene.post_process.anti_aliasing`
    /// (project + player bundle); `taa_debug_view` is transient view state.
    /// Every field is optional (patch semantics). Changing the MODE is
    /// structural (pipelines recompile; `wait_render_settled` after), and so
    /// is changing `taa_disocclusion` while TAA is on (the TAA pass is rebuilt
    /// and history restarts). The other TAA settings changed while TAA is on
    /// are live: no recompile, no history reset. TAA settings sent while
    /// another mode is active are kept and apply when TAA is selected. TAA is
    /// rejected on a device without its motion-vector path; selecting it turns
    /// supersampling (`render_scale` > 1 in `SetViewOptions`) off. Inverse:
    /// the prior mode and TAA settings.
    SetAntiAliasing {
        #[serde(default)]
        mode: Option<crate::AntiAliasingMode>,
        /// Sets `taa_render_scale` + `taa_sharpen` to the preset's values
        /// (applied before the two explicit fields below).
        #[serde(default)]
        taa_preset: Option<crate::TaaPresetName>,
        /// Render size / output size, clamped to 0.5..=1.0.
        #[serde(default)]
        taa_render_scale: Option<f32>,
        /// Sharpening strength after the resolve (0 = off), clamped to 0..=1.
        #[serde(default)]
        taa_sharpen: Option<f32>,
        /// How the resolve detects disocclusion (`depth` | `depth_and_motion`
        /// | `depth_motion_and_id`). Structural while TAA is on.
        #[serde(default)]
        taa_disocclusion: Option<crate::TaaDisocclusionSetting>,
        /// What bloom reads under TAA (`stabilized` | `current_frame` |
        /// `resolved`). Live.
        #[serde(default)]
        taa_bloom_source: Option<crate::TaaBloomSourceSetting>,
        /// Where depth of field runs under TAA (`after_resolve` |
        /// `before_resolve`). With DoF on, recompiles the effects pass (no
        /// history reset); with DoF off, changes nothing.
        #[serde(default)]
        taa_dof_order: Option<crate::TaaDofOrderSetting>,
        #[serde(default)]
        taa_tuning: Option<crate::TaaTuningPatch>,
        /// TAA debug view (transient, never persisted or undone).
        #[serde(default)]
        taa_debug_view: Option<crate::TaaDebugViewName>,
    },

    /// Snap the viewport camera to a world axis (the nav-cube directions).
    /// **Transient** — camera/view state, not recorded in the undo log.
    SnapCameraToAxis { axis: CameraAxis },

    /// Reset the viewport camera to its default framing ("Reset View").
    /// **Transient** — camera/view state, not recorded in the undo log.
    ResetCamera,

    /// Set the orbit camera's full pose: `yaw`/`pitch` (radians), `radius`
    /// (distance from look-at), and the `look_at` point. **Transient** (view
    /// state). Convention: yaw 0 looks down -Z, π/2 down -X; pitch > 0 raises
    /// the camera (looks down).
    SetCameraOrbit {
        yaw: f32,
        pitch: f32,
        radius: f32,
        look_at: [f32; 3],
    },
    /// Switch the viewport projection (perspective vs orthographic), with an
    /// optional perspective vertical FOV (radians). **Transient** (view state).
    SetCameraProjection {
        perspective: bool,
        #[serde(default)]
        fov_y: Option<f32>,
    },
    /// Set the viewport camera's near/far clip planes. `manual = Some(true)`
    /// pins the planes to `near`/`far`; `manual = Some(false)` restores AUTO
    /// (planes re-derived from the orbit distance every move). `near`/`far`
    /// (metres) update the pinned values; any field left `None` is unchanged.
    /// **Transient** (view state, not undo-logged).
    SetCameraClip {
        #[serde(default)]
        manual: Option<bool>,
        #[serde(default)]
        near: Option<f64>,
        #[serde(default)]
        far: Option<f64>,
    },
    /// Frame a node in the viewport — fit its world-space bounds with `padding`
    /// (0 = tight, 0.2 = 20% margin). **Transient** (view state).
    FrameNode { node: NodeId, padding: f32 },
    /// Which camera the viewport renders through: `None` = the built-in free
    /// camera (orbit/pan/zoom), `Some(node)` = a scene `Camera` node — the view
    /// locks to that node's transform + config and orbit/pan/zoom are inert.
    /// Errors if the node isn't a `Camera`. **Transient** (view state): saving
    /// and exporting keep the project's own start camera, whatever the viewport
    /// is showing.
    SetActiveCamera {
        #[serde(default)]
        camera: Option<NodeId>,
        /// Also make `camera` the project's start camera (`None` = no start
        /// camera): the one the project opens with and an exported bundle names
        /// as its `active_camera`. Marks the project unsaved; not undoable.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        save_with_project: bool,
    },

    /// Restore a node + all its descendants to their scene-stored base
    /// transforms in the renderer mirror — reverts a clip's last-previewed pose
    /// (which writes the renderer mirror directly, not the scene) so a neutral
    /// view doesn't keep showing e.g. raised arms after `SetCurrentClip {}`.
    /// **Transient** (re-syncs renderer locals from the scene; no scene edit).
    ResetPose { node: NodeId },

    /// Restore every SKIN-JOINT node in `id`'s subtree (including `id`) to its
    /// import-time local transform — the glTF bind/rest pose. This is the way
    /// back to T-pose after direct `SetTransform` pose edits, which MUTATE the
    /// scene-base transforms and are therefore untouched by [`Self::ResetPose`]
    /// (that only re-syncs the renderer FROM the scene). A real scene edit:
    /// undoable (inverse restores the prior pose), and a no-op for nodes with
    /// no recorded rest (non-joints, procedural meshes).
    ResetToBindPose { id: NodeId },

    /// Pin the renderer's `frame_globals.time` to `seconds` (overrides the
    /// wall-clock). A temporal material (`sin(time*f)`) then screenshots the same
    /// phase every call. Separate from the animation playhead. **Transient**.
    SetFrameTime { seconds: f32 },
    /// Clear the pinned frame time — back to the wall-clock source. **Transient**.
    ClearFrameTime,

    /// Set one morph-target weight on a node's materialized mesh(es), live in the
    /// renderer (both the geometry and material morph buffers when present).
    /// **Transient** — a preview poke, not scene state: persistent morph poses are
    /// authored as animation tracks (`TrackTarget::Morph`), which own these
    /// weights whenever a clip is playing/scrubbing. Out-of-range `index` (or a
    /// node with no morphs) is a no-op; read back via the `MorphData` query.
    SetMorphWeight {
        node: NodeId,
        index: u32,
        value: f32,
    },

    /// Rewrite per-vertex skin weights (set 0) on a skinned node's LIVE skin
    /// buffer — the mesh re-deforms immediately. `joints` index the skin's
    /// joint ARRAY (the order `get_skin_data` lists joints), weights should sum
    /// to 1 (`normalize: true` rescales each entry). Undoable: the inverse
    /// restores the prior values for the touched vertices. Read back via
    /// `GetSkinWeights`.
    SetSkinWeights {
        node: NodeId,
        entries: Vec<SkinWeightEntry>,
        #[serde(default)]
        normalize: bool,
    },

    /// Copy a mesh's per-mesh material *instance* (its inline uniform values:
    /// base color / metallic / roughness / emissive / …) onto another mesh that
    /// references the **same** assigned material. Controller-only (no UI) — the
    /// MCP path for "paste these material settings onto that mesh". No-op when the
    /// two meshes don't share the same material. Inverse: restore `to`'s prior kind.
    CopyMaterialInstance { from: NodeId, to: NodeId },

    /// Point a mesh node at one of its material variants — the ONLY way a
    /// mesh's rendered material changes. `variant: None` = unassigned
    /// (magenta). Selection never mutates variant state: each variant keeps
    /// its own overrides, so switching away and back preserves tuning.
    /// Inverse: restore the node's prior kind (a `SetKind`).
    SelectMaterialVariant {
        node: NodeId,
        #[serde(default)]
        variant: Option<VariantId>,
    },

    /// Append a material variant to a mesh node's palette: a fresh instance
    /// of the given LIBRARY material (seeded from its defaults). Never
    /// changes the selection — select it explicitly to render it. `id` is
    /// minted when omitted (pass one to make the command deterministic, e.g.
    /// so the MCP layer can report it); `name` defaults to the library
    /// material's name, counter-suffixed if that name is already taken on
    /// this mesh. Inverse: restore the node's prior kind.
    AddMaterialVariant {
        node: NodeId,
        material: AssetId,
        #[serde(default)]
        id: Option<VariantId>,
        #[serde(default)]
        name: Option<String>,
    },

    /// Remove a variant from a mesh node's palette by id. Removing the
    /// SELECTED variant leaves the mesh unassigned (magenta). Inverse:
    /// restore the node's prior kind.
    RemoveMaterialVariant { node: NodeId, variant: VariantId },

    /// Rename a mesh node's material variant (display only — the id is the
    /// identity and never changes). Inverse: restore the node's prior kind.
    RenameMaterialVariant {
        node: NodeId,
        variant: VariantId,
        name: String,
    },

    /// Bake a **skinned** mesh node to a static **editable** mesh: discard the
    /// skin (JOINTS/WEIGHTS + skeleton), capture the bind-pose geometry into a
    /// new captured `MeshDef{ stack:{ base: Captured } }` asset, and swap the
    /// node's kind from `SkinnedMesh` to `Mesh` (carrying the material + shadow
    /// across). The explicit, **terminal** bridge that makes a skinned import
    /// editable — a hard prerequisite for any mesh-editing op on it. Errors if
    /// the node isn't a `SkinnedMesh`. Inverse: restore the prior `SkinnedMesh`
    /// kind (the captured asset is left behind, harmlessly unreferenced).
    DropSkinning { node: NodeId },

    // ─────────────────────────── Mesh editing ────────────────────────────────
    /// **Retired / no-op.** Procedural-geometry nodes are now unified on
    /// `NodeKind::Mesh`, each already backed by an editable `MeshDef` carrying a
    /// `ModifierStack` — so there is nothing to convert. The variant is kept for
    /// protocol stability; `apply` does nothing (not undoable) and the MCP tool
    /// echoes the node's existing mesh id instead of the (ignored) caller-minted
    /// `mesh`.
    ConvertToEditableMesh { node: NodeId, mesh: AssetId },
    /// Replace an editable mesh's geometry wholesale (raw per-vertex editing / a
    /// collapsed modifier bake). The bridge re-materializes every referencing
    /// `NodeKind::Mesh` node via the mesh-revision observer. Inverse: restore the
    /// prior geometry (a `SetMeshData` carrying the previous `CapturedMesh`).
    ///
    /// Validated before it stores: empty/degenerate geometry is REJECTED (an
    /// errant `{positions:[], indices:[]}` used to silently wipe a mesh and
    /// return `ok`). `indices` must be a multiple of 3 and in range for
    /// `positions`, and any present optional channel must be vertex-aligned. Set
    /// `allow_empty:true` to deliberately clear a mesh to empty geometry (the
    /// internal undo-restore path passes it so a legitimately-empty prior can
    /// round-trip).
    SetMeshData {
        mesh: AssetId,
        data: CapturedMesh,
        #[serde(default)]
        allow_empty: bool,
    },
    /// Replace an editable mesh's procedural **recipe** wholesale (modifier
    /// stack: base + ordered deformers) — the idempotent, coalescing idiom of
    /// `SetCustomMaterialLayout`. The handler re-evaluates the stack to triangles
    /// (resolving `Sweep`/`Captured` bases against the scene) and re-bakes the
    /// `.mesh.bin` cache; the bridge re-materializes referencing nodes. Add /
    /// remove / reorder / param-tweak are all the UI/agent sending a new whole
    /// stack. Inverse: restore the prior stack (or prior bytes if there was none).
    SetMeshModifiers { mesh: AssetId, stack: ModifierStack },
    /// Append one `Modifier` to the **end** of a mesh's existing modifier stack
    /// (convenience over resending the whole stack). The mesh must already carry a
    /// recipe (`set_mesh_modifiers` first); errors otherwise. Re-bakes + the bridge
    /// re-materializes referencing nodes. Inverse: `SetMeshModifiers(prior_stack)`.
    AddModifier { mesh: AssetId, modifier: Modifier },
    /// Replace the modifier at `index` in a mesh's existing stack. The mesh must
    /// already carry a recipe; `index` must be in range — errors otherwise.
    /// Inverse: `SetMeshModifiers(prior_stack)`.
    SetModifier {
        mesh: AssetId,
        index: u32,
        modifier: Modifier,
    },
    /// Remove the modifier at `index` from a mesh's existing stack. The mesh must
    /// already carry a recipe; `index` must be in range — errors otherwise.
    /// Inverse: `SetMeshModifiers(prior_stack)`.
    RemoveModifier { mesh: AssetId, index: u32 },
    /// Replace the positions of specific vertices (raw editing). `indices[k]`
    /// gets `positions[k]`; normals are recomputed. Inverse: a `SetVertexPositions`
    /// carrying the **prior** positions of the same indices (sparse — never a
    /// whole-mesh snapshot).
    SetVertexPositions {
        mesh: AssetId,
        #[serde(default)]
        indices: Vec<u32>,
        positions: Vec<[f32; 3]>,
        /// §10: when set, the target indices come from a stored selection HANDLE
        /// (`select_vertices_where { store: true }`) instead of `indices` —
        /// `positions[k]` aligns with the handle's stored order (read it back with
        /// `get_vertex_data { selection }`).
        #[serde(default)]
        selection: Option<u32>,
    },
    /// Translate a vertex selection with a smooth radial falloff (server computes
    /// the per-vertex weights via `meshgen::edit::soft_transform_positions`).
    /// Inverse: a sparse `SetVertexPositions` of every vertex the move touched.
    SoftTransformVertices {
        mesh: AssetId,
        #[serde(default)]
        indices: Vec<u32>,
        translation: [f32; 3],
        falloff: f32,
        /// §10: target indices from a stored selection HANDLE instead of `indices`.
        #[serde(default)]
        selection: Option<u32>,
    },
    /// Detach the faces fully covered by a vertex selection into a NEW sibling
    /// `Mesh` node — region isolation (e.g. give that region its own material).
    /// A triangle moves when all 3 of its vertices are selected. The new node
    /// inherits the source's transform + material; its geometry is a frozen
    /// `Captured` mesh (a fresh asset, id derived from `new_node`). When
    /// `keep_remainder` is true the extracted faces are ALSO removed from the
    /// source (source ← remainder); otherwise the source is untouched (the new
    /// node is an extracted copy). Inverse: delete the new node + its asset and
    /// (if remainder was applied) restore the source geometry — a `Batch`.
    SeparateMesh {
        node: NodeId,
        #[serde(default)]
        indices: Vec<u32>,
        /// §10: target indices from a stored selection HANDLE instead of `indices`.
        #[serde(default)]
        selection: Option<u32>,
        /// Deterministic id for the new node (asset id derives from it). Minted
        /// when omitted.
        #[serde(default)]
        new_node: Option<NodeId>,
        #[serde(default)]
        keep_remainder: bool,
    },
    /// Bake an editable mesh's modifier stack into raw triangles and clear the
    /// recipe (the deliberate heavy snapshot). Inverse:
    /// `Batch[SetMeshModifiers(prior), SetMeshData(prior_bytes)]`.
    CollapseMeshStack { mesh: AssetId },

    // ───────────────────── Per-vertex attribute authoring ────────────────────
    // Per-vertex authoring is **index-based on a frozen topology** → terminal:
    // the first authoring op collapses the procedural stack to a `Captured`-self
    // base (locking topology), after which edits are a sparse per-vertex override
    // layer (`MeshDef::overrides`). Each command below collapses-first
    // (`ensure_authorable`), writes the override, re-bakes the `.mesh.bin` cache
    // (base+modifiers+overrides), and bumps `mesh_revision`. The inverse restores
    // the prior overrides (and, if the collapse fired, the prior stack too — a
    // `Batch`).
    /// Set the per-vertex **color** override of `indices` to `color` (RGBA). The
    /// painted colors only *display* under a material that reads vertex colors —
    /// built-in PBR with `vertex_colors_enabled`, or a custom material that
    /// samples them. Inverse: restore the prior overrides (`SetVertexOverrides`,
    /// possibly batched with a stack restore).
    PaintVertexColors {
        mesh: AssetId,
        #[serde(default)]
        indices: Vec<u32>,
        color: [f32; 4],
        /// §10: target indices from a stored selection HANDLE instead of `indices`.
        #[serde(default)]
        selection: Option<u32>,
    },
    /// Set the per-vertex **normal** override of `indices` to `normal`. An
    /// explicit normal override always wins over the eval/recompute. Inverse:
    /// restore the prior overrides.
    SetVertexNormals {
        mesh: AssetId,
        #[serde(default)]
        indices: Vec<u32>,
        normal: [f32; 3],
        /// §10: target indices from a stored selection HANDLE instead of `indices`.
        #[serde(default)]
        selection: Option<u32>,
    },
    /// Set the per-vertex **UV** override (TEXCOORD_0) of `indices` to `uvs`.
    /// `indices[k]` gets `uvs[k]` — a per-vertex parallel-array write (mirrors
    /// `SetVertexPositions`), so a continuous strip parameterization can be
    /// authored in one call. The closing gap in the per-vertex authoring family:
    /// positions/colors/normals already had verbs, UVs did not. Same
    /// collapse-first / re-bake / terminal semantics as the others (the bake
    /// already consumes `overrides.uvs`, creating the channel if absent). Inverse:
    /// restore the prior overrides. Single UV set (0) only.
    SetVertexUvs {
        mesh: AssetId,
        #[serde(default)]
        indices: Vec<u32>,
        uvs: Vec<[f32; 2]>,
        /// §10: target indices from a stored selection HANDLE instead of `indices`.
        #[serde(default)]
        selection: Option<u32>,
    },
    /// §16: displace a node's mesh by an agent-authored **heightmap image** — the
    /// generic "supply your own heightfield" hook. `url` points at a hosted PNG/JPEG
    /// heightmap (fetched + decoded to RGBA in the bridge); each vertex is offset
    /// along its normal by `luminance(heightmap @ vertex-UV) * strength` (black =
    /// flat, white = raised). Collapses to a frozen-topology override layer first
    /// (like the sculpt verbs) and re-bakes. Inverse: restore the prior overrides
    /// (+ stack if the collapse fired).
    DisplaceFromTexture {
        node: NodeId,
        url: String,
        strength: f32,
    },
    /// Replace a mesh's entire sparse [`VertexOverrides`] map wholesale (the
    /// idempotent setter, used as the universal inverse of the authoring
    /// commands and by `BakeAll` undo). Collapses-first, re-bakes. Inverse:
    /// `SetVertexOverrides(prior_overrides)`.
    SetVertexOverrides {
        mesh: AssetId,
        overrides: VertexOverrides,
    },
    /// FUSED select-and-paint (§10): pick the vertices of `node`'s resolved mesh
    /// matching `predicate` and set their per-vertex **color** override to
    /// `color`, in ONE call — the index array stays server-side (a full-res
    /// height-band selection can be tens of thousands of indices that overflow
    /// the MCP token cap when round-tripped). Same collapse/re-bake/inverse
    /// semantics as `PaintVertexColors`.
    PaintVerticesWhere {
        node: NodeId,
        predicate: crate::query::VertexPredicate,
        color: [f32; 4],
    },
    /// FUSED select-and-soft-transform (§10): pick the vertices of `node`'s
    /// resolved mesh matching `predicate` and translate them with a smooth radial
    /// `falloff`, in ONE call (indices stay server-side). Same semantics as
    /// `SoftTransformVertices`.
    TransformVerticesWhere {
        node: NodeId,
        predicate: crate::query::VertexPredicate,
        translation: [f32; 3],
        falloff: f32,
    },
    /// Project-wide finalize: collapse **every** Mesh asset's stack (freeze all
    /// topology, bake all overrides into the cache, then flatten recipes to
    /// `Captured`-self). Inverse: a `Batch` restoring each mesh's prior stack.
    BakeAll {},

    /// Bind (or clear) a texture on a mesh node's **built-in/inline** material
    /// slot — the counterpart of `SetMaterialTexture` (which targets custom-WGSL
    /// materials). `texture: None` clears the slot. Inverse: restore the node's
    /// prior kind.
    SetBuiltinTexture {
        node: NodeId,
        slot: BuiltinTextureSlot,
        texture: Option<AssetId>,
    },

    /// Set (or clear) the per-USE bundle-export KTX2 profile override on a
    /// mesh node's texture slot ref — the highest-precedence rung of the
    /// bake's use-level texture resolution (docs/plans/compression.md F2:
    /// use override > per-texture pref > slot-based Auto > global). `slot` is
    /// a built-in slot name (`base_color` | `metallic_roughness` | `normal` |
    /// `occlusion` | `emissive`) or, when none matches, a custom-material
    /// texture slot name. The slot must already have a texture bound —
    /// rejected loudly otherwise. `profile: None` clears back to inherited
    /// resolution. An authoring/bake knob only (the live render is
    /// unaffected). Inverse: restore the node's prior kind.
    SetTextureUseProfile {
        node: NodeId,
        slot: String,
        profile: Option<awsm_renderer_scene::TextureUseProfile>,
    },

    /// Patch the UV transform / flow / sampler-wrap of a mesh node's
    /// **built-in/inline** material texture slot (§1) — the typed companion to
    /// `SetBuiltinTexture`. **Patch semantics**: only the provided fields change.
    /// `offset`/`scale`/`rotation` compose into the slot's `KHR_texture_transform`
    /// (offset is also the base the `flow` scroll accumulates onto); `flow` is a
    /// `[u,v]` UV-units/sec auto-scroll (set `[0,0]` to stop); `wrap_u`/`wrap_v`
    /// set the sampler address mode; `mag_filter`/`min_filter`/`mipmap_filter` set
    /// the sampler filtering (`nearest`/`linear`); `uv_set` picks the TEXCOORD set. The slot
    /// **must already have a texture bound** (`SetBuiltinTexture` first) — applying
    /// to an empty slot is **rejected loudly**, never a silent no-op. Setting any
    /// field re-materializes the node so the change actually renders. Inverse:
    /// restore the node's prior kind.
    SetNodeTextureTransform {
        node: NodeId,
        slot: BuiltinTextureSlot,
        #[serde(default)]
        offset: Option<[f32; 2]>,
        #[serde(default)]
        scale: Option<[f32; 2]>,
        #[serde(default)]
        rotation: Option<f32>,
        #[serde(default)]
        flow: Option<[f32; 2]>,
        #[serde(default)]
        wrap_u: Option<awsm_renderer_scene::primitive::TextureWrap>,
        #[serde(default)]
        wrap_v: Option<awsm_renderer_scene::primitive::TextureWrap>,
        #[serde(default)]
        uv_set: Option<u32>,
        #[serde(default)]
        mag_filter: Option<awsm_renderer_scene::primitive::TextureFilter>,
        #[serde(default)]
        min_filter: Option<awsm_renderer_scene::primitive::TextureFilter>,
        #[serde(default)]
        mipmap_filter: Option<awsm_renderer_scene::primitive::TextureFilter>,
    },

    // ─────────────────── Custom (dynamic-WGSL) material authoring ─────────────
    // The Studio surface that used to mutate the reactive `CustomMaterial`
    // `Mutable`s directly now routes through these commands (the "all via
    // controller" rule), so each edit is undoable, cross-tab-broadcast, and
    // reachable over MCP. Each flips the material back to draft (`registered =
    // false`); the debounced auto-register recompiles. Inverse: restore prior.
    /// Set a custom material's alpha/surface mode (`Mask` carries its cutoff).
    SetCustomMaterialAlphaMode { id: AssetId, mode: CustomAlphaMode },
    /// Set a custom material's double-sided flag.
    SetCustomMaterialDoubleSided { id: AssetId, double_sided: bool },
    /// Set a custom material's debug base color (`#rrggbb`, preview-only).
    SetCustomMaterialDebugColor { id: AssetId, hex: String },
    /// Replace a custom material's declared slot layout (uniforms / textures /
    /// buffers). The full lists are sent (not a delta) so it's a single
    /// idempotent edit. Re-registration re-derives the WGSL `MaterialData` struct.
    SetCustomMaterialLayout {
        id: AssetId,
        uniforms: Vec<SlotSpec>,
        textures: Vec<SlotSpec>,
        buffers: Vec<SlotSpec>,
    },
    /// Set the declared `ShaderIncludes` keys a custom material's WGSL needs
    /// (validated against `SHADER_INCLUDE_KEYS`; unknown keys are dropped).
    SetCustomMaterialShaderIncludes { id: AssetId, includes: Vec<String> },
    /// Set the declared `FragmentInputs` keys (interpolants the fragment reads;
    /// validated against `FRAGMENT_INPUT_KEYS`).
    SetCustomMaterialFragmentInputs { id: AssetId, inputs: Vec<String> },
    /// Set the default value of a custom material's declared uniform slot (by
    /// slot name). `value` is the comma-separated form the layout uses (e.g.
    /// `"0.6, 0.7, 1.0"`). The writable counterpart of `ReadbackTarget::Uniform`.
    SetMaterialUniform {
        material: AssetId,
        name: String,
        value: UniformValueArg,
    },
    /// Set a PER-MESH uniform override for a node assigned a CUSTOM-WGSL material —
    /// writes `MaterialInstance::uniform_overrides[name]`, the per-instance
    /// counterpart of `SetMaterialUniform` (which sets the shared asset default).
    /// `value` is the typed [`UniformValue`]; `name` must match a declared
    /// `UniformField`. Re-materializes the node. Inverse: restore the prior kind.
    SetNodeMaterialUniform {
        node: NodeId,
        name: String,
        value: awsm_renderer_scene::dynamic_material::UniformValue,
    },
    /// Set a built-in material factor on a mesh node's inline material (the
    /// writable counterpart of `ReadbackTarget::BuiltinParam`). `value` is 1
    /// element for `Metallic`/`Roughness`, 3 for `Emissive`, and 3-or-4 for
    /// `BaseColor` (a 4th element is the base-color ALPHA, §13). Inverse:
    /// restore the node's prior kind.
    SetBuiltinParam {
        node: NodeId,
        param: BuiltinParamKind,
        value: Vec<f32>,
    },
    /// Set the alpha mode of a built-in **library material** —
    /// `Opaque | Mask { cutoff } | Blend`. Alpha mode is pipeline ROUTING and
    /// therefore owned by the material asset: the change applies to every
    /// node using the material (their variants re-materialize). Per-node
    /// state stays data-only — the Mask *cutoff* value can still be tuned
    /// per node via the inline def. The typed alternative to resending the
    /// whole def via `update_builtin_material`. Inverse: restore the
    /// material's prior def.
    SetBuiltinAlphaMode {
        material: AssetId,
        mode: crate::MaterialAlphaMode,
    },
    /// Set a light parameter on a light node (writable counterpart of
    /// `ReadbackTarget::LightParam`). `value` is 3 floats for `Color`, 1 for
    /// `Intensity`/`Range`/`InnerAngle`/`OuterAngle`. Range/angles only apply to
    /// the relevant light kind. Inverse: restore the node's prior kind.
    SetLightParam {
        node: NodeId,
        param: LightParamKind,
        value: Vec<f32>,
    },
    /// Bind a texture asset into a mesh node's assigned custom-material texture
    /// slot (by slot name), or clear it (`texture: None`). Writes the node's
    /// `MaterialInstance::texture_overrides`. The node must already have a
    /// custom material assigned with a matching declared texture slot. Inverse:
    /// restore the node's prior kind.
    SetMaterialTexture {
        node: NodeId,
        slot: String,
        texture: Option<AssetId>,
    },
    /// Bind raw buffer DATA into a mesh node's assigned custom-material buffer
    /// slot (by slot name), or clear it (`data: None`). The `data` is the slot's
    /// little-endian `u32` words (e.g. an `array<vec4<f32>>` of N vec4s is `4·N`
    /// words, the f32 bit patterns). Writes the node's
    /// `MaterialInstance::buffer_overrides` — the editor interns the words as a
    /// content-addressed `Buffer` asset (persisted at `assets/<content_hash>.bin`,
    /// the bundle bake emits `assets/<asset>.bin`), so the binding survives a
    /// project reload. The node must have a custom material assigned with a
    /// matching declared buffer slot.
    /// Inverse: restore the node's prior kind.
    SetMaterialBuffer {
        node: NodeId,
        slot: String,
        data: Option<Vec<u32>>,
    },

    // ───────────────────────── Animation: clip lifecycle ─────────────────────
    /// Create a fresh empty animation clip and make it current. Lifecycle (no
    /// inverse recorded). **Carries its `id`** (minted by the dispatcher, not in
    /// `apply`) so the command is deterministic data — a cross-tab relay that
    /// replays it produces the *same* clip id in every tab. Idempotent: applying
    /// it when the id already exists is a no-op.
    AddClip {
        id: AssetId,
        /// Optional display name for the new clip; `None` ⇒ the default
        /// "Clip N" numbering (prior behavior; saves the create+rename pair).
        #[serde(default)]
        name: Option<String>,
    },
    /// Import a recorded MuJoCo **capture** and bake it into an ordinary
    /// animation clip driving a sim instance's geom nodes.
    ///
    /// The capture's model fingerprint must match the instance's, or this fails
    /// loudly — baking a mismatch would drive the wrong robot with individually
    /// plausible poses, which is close to undiagnosable. After the bake the
    /// result is a normal clip: scrub, mix, save and bundle it like any other,
    /// and the capture file is disposable.
    ImportMujocoCapture {
        /// URL of a `<name>.capture.json` (see `awsm-renderer-mujoco-record`).
        capture_url: String,
        /// The sim instance root whose geoms the clip should drive.
        instance: NodeId,
        /// Clip name; defaults to the capture's model name.
        #[serde(default)]
        name: Option<String>,
        /// Keyframe-reduction tolerance in metres (default 0.001). `0` keeps
        /// every recorded frame.
        #[serde(default)]
        position_epsilon: Option<f32>,
        /// Keyframe-reduction tolerance in radians (default 0.002, ~0.1°).
        #[serde(default)]
        rotation_epsilon: Option<f32>,
    },

    /// Delete a clip from the library. Lifecycle.
    DeleteClip { id: AssetId },
    /// Duplicate a clip (deep copy, fresh id) and select it. Lifecycle.
    DuplicateClip { id: AssetId },
    /// Set the clip Animation mode is editing. **Transient**.
    SetCurrentClip { id: Option<AssetId> },

    // ───────────────────────── Animation: clip props ─────────────────────────
    /// Rename a clip. Inverse: rename back.
    RenameClip { id: AssetId, name: String },
    /// Set a clip's duration (seconds). Inverse: restore prior. Coalesces.
    SetClipDuration { id: AssetId, duration: f64 },
    /// Set a clip's loop style. Inverse: restore prior.
    SetClipLoop { id: AssetId, loop_style: ClipLoop },
    /// Set a clip's speed multiplier. Inverse: restore prior. Coalesces.
    SetClipSpeed { id: AssetId, speed: f64 },
    /// Set a clip's default play direction. Inverse: restore prior.
    SetClipDirection {
        id: AssetId,
        direction: ClipDirection,
    },
    /// Set a clip's library color (`#rrggbb`). Inverse: restore prior.
    SetClipColor { id: AssetId, color: String },

    // ───────────────────────── Animation: tracks ─────────────────────────────
    /// Add a track to a clip, bound to `target`. Inverse: `DeleteTrack`.
    AddTrack { clip: AssetId, target: TrackTarget },
    /// Convenience: add a **rotation** Transform track on `node` that spins
    /// `turns` full revolutions about (normalized) local `axis` over `duration`
    /// seconds, expanded to evenly-spaced quaternion keyframes (`keys_per_turn`
    /// per revolution, default 4; `Linear`). Collapses the verbose
    /// "hand-author N quarter-turn quats" workflow into one call (wheels, rotors,
    /// fans). Plays/reverses via `set_clip_speed` / `set_clip_direction`. Inverse:
    /// `DeleteTrack` (it adds exactly one track).
    AddSpinTrack {
        clip: AssetId,
        node: NodeId,
        axis: [f32; 3],
        turns: f32,
        duration: f64,
        #[serde(default)]
        keys_per_turn: Option<u32>,
    },
    /// Delete a track (by index) from a clip. Inverse: re-insert the captured track.
    DeleteTrack { clip: AssetId, track: usize },
    /// Re-insert a captured track at its original index (the inverse of
    /// `DeleteTrack`). `track` is boxed (the full stored track is a large payload).
    RestoreTrack {
        clip: AssetId,
        index: usize,
        track: Box<StoredTrack>,
    },
    /// Set a track's sampler kind. Inverse: restore prior.
    SetTrackSampler {
        clip: AssetId,
        track: usize,
        sampler: SamplerKind,
    },
    /// Set a track's mute flag. Inverse: restore prior.
    SetTrackMute {
        clip: AssetId,
        track: usize,
        mute: bool,
    },
    /// Set a track's solo flag. Inverse: restore prior.
    SetTrackSolo {
        clip: AssetId,
        track: usize,
        solo: bool,
    },

    // ───────────────────────── Animation: keyframes ──────────────────────────
    /// Insert a keyframe at time `t` (seconds) with `value` on a track (sorted by
    /// time; an existing key at `t` is replaced). Inverse: `DeleteKeyframe` /
    /// restore.
    AddKeyframe {
        clip: AssetId,
        track: usize,
        t: f64,
        value: TrackValue,
        /// Interpolation for the new key. `None` ⇒ derive from the track's
        /// sampler (the prior default), so existing callers are unchanged;
        /// `Some` sets it in one step (no follow-up `SetKeyframe`).
        #[serde(default)]
        interp: Option<Interp>,
    },
    /// REPLACE a track's entire key list in one step — the bulk authoring path
    /// (one command per track instead of one `AddKeyframe` per key; handoff F4).
    /// `times` pairs index-wise with `values` (public form; per-key interp from
    /// `interp` or the track's sampler) OR with `keys` (full-fidelity form —
    /// non-empty `keys` wins; used by the inverse to restore tangents/interp
    /// exactly). Inverse: another `SetTrackKeys` carrying the prior keys.
    SetTrackKeys {
        clip: AssetId,
        track: usize,
        /// Key times in seconds (need not be pre-sorted; sorted on apply).
        times: Vec<f64>,
        /// One value per time (ignored when `keys` is non-empty).
        #[serde(default)]
        values: Vec<TrackValue>,
        /// Interpolation for every new key; `None` ⇒ the track sampler's.
        #[serde(default)]
        interp: Option<Interp>,
        /// Full keyframes (one per time) — the lossless/internal form.
        #[serde(default)]
        keys: Vec<Keyframe>,
    },
    /// Delete a keyframe (by index). Inverse: `InsertKeyframe` of the captured key.
    DeleteKeyframe {
        clip: AssetId,
        track: usize,
        index: usize,
    },
    /// Re-insert a captured keyframe at its original index + time (the inverse of
    /// `DeleteKeyframe`). `key` is boxed.
    InsertKeyframe {
        clip: AssetId,
        track: usize,
        index: usize,
        t: f64,
        key: Box<Keyframe>,
    },
    /// Patch a keyframe (partial: any subset of time/value/interp/tangents).
    /// Inverse: restore the prior keyframe (+ its time). Coalesces per
    /// (clip, track, index).
    SetKeyframe {
        clip: AssetId,
        track: usize,
        index: usize,
        #[serde(default)]
        t: Option<f64>,
        #[serde(default)]
        value: Option<TrackValue>,
        #[serde(default)]
        interp: Option<Interp>,
        #[serde(default)]
        in_tangent: Option<TrackValue>,
        #[serde(default)]
        out_tangent: Option<TrackValue>,
    },

    // ───────────────────────── Animation: transport ──────────────────────────
    /// Set the playhead (seconds). **Transient**.
    SetPlayhead { t: f64 },
    /// Set play/pause. **Transient**.
    SetPlaying { on: bool },
    /// Step the playhead (home / prev-key / next-key / end). **Transient**.
    StepPlayhead { kind: StepKind },
    /// Set the display frame rate. **Transient**.
    SetAnimFps { fps: u32 },
    /// Set the Solo-subtree focus node (or clear). **Transient**.
    SetSoloRoot { id: Option<NodeId> },
    /// Set the selected timeline element. **Transient**.
    SetAnimSelection { sel: Option<AnimSel> },
    /// Set which timeline editor the dock shows. **Transient**.
    SetAnimView { view: AnimView },

    // ───────────────────────── Animation: mixer (NLA) ────────────────────────
    /// Add a fresh (Replace, weight 1) layer to the mixer. Inverse: `DeleteLayer`.
    AddLayer,
    /// Delete a mixer layer (by index). Inverse: `RestoreLayer` of the captured layer.
    DeleteLayer { layer: usize },
    /// Re-insert a captured layer at its original index (inverse of `DeleteLayer`).
    RestoreLayer { layer: usize, doc: Box<LayerDoc> },
    /// Set a layer's composite mode (+ optional additive base clip). Inverse:
    /// restore prior.
    SetLayerMode { layer: usize, mode: LayerModeDoc },
    /// Set a layer's blend weight. Inverse: restore prior. Coalesces.
    SetLayerWeight { layer: usize, weight: f64 },
    /// Set a layer's node mask (+ include-descendants). Inverse: restore prior.
    SetLayerMask {
        layer: usize,
        nodes: Vec<NodeId>,
        include_descendants: bool,
    },
    /// Add a clip strip to a layer at `[start, start+len]`. Inverse: `DeleteStrip`.
    AddStrip {
        layer: usize,
        clip: AssetId,
        start: f64,
        len: f64,
    },
    /// Delete a strip (by index) from a layer. Inverse: `RestoreStrip`.
    DeleteStrip { layer: usize, strip: usize },
    /// Re-insert a captured strip at its original index (inverse of `DeleteStrip`).
    RestoreStrip {
        layer: usize,
        strip: usize,
        doc: Box<StripDoc>,
    },
    /// Move a strip's start on the timeline. Inverse: restore prior. Coalesces.
    MoveStrip {
        layer: usize,
        strip: usize,
        start: f64,
    },
    /// Trim a strip's start + length. Inverse: restore prior. Coalesces.
    TrimStrip {
        layer: usize,
        strip: usize,
        start: f64,
        len: f64,
    },
    /// Set a strip's repeat (wrap) flag. Inverse: restore prior.
    SetStripRepeat {
        layer: usize,
        strip: usize,
        repeat: bool,
    },
}

impl EditorCommand {
    /// Transient commands are applied but never recorded in the undo log
    /// (mode switches, selection, camera orbit, panel toggles). Everything else
    /// records its inverse and participates in undo/redo.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            EditorCommand::SwitchMode { .. }
                | EditorCommand::SetSelection { .. }
                | EditorCommand::SetVertexSelection { .. }
                | EditorCommand::SetAssetSelection { .. }
                | EditorCommand::SetCurrentMaterial { .. }
                | EditorCommand::SnapCameraToAxis { .. }
                | EditorCommand::ResetCamera
                | EditorCommand::SetCameraOrbit { .. }
                | EditorCommand::SetCameraProjection { .. }
                | EditorCommand::SetCameraClip { .. }
                | EditorCommand::FrameNode { .. }
                | EditorCommand::SetActiveCamera { .. }
                | EditorCommand::ResetPose { .. }
                | EditorCommand::SetFrameTime { .. }
                | EditorCommand::ClearFrameTime
                | EditorCommand::SetMorphWeight { .. }
                | EditorCommand::SetCurrentClip { .. }
                | EditorCommand::SetPlayhead { .. }
                | EditorCommand::SetPlaying { .. }
                | EditorCommand::StepPlayhead { .. }
                | EditorCommand::SetAnimFps { .. }
                | EditorCommand::SetSoloRoot { .. }
                | EditorCommand::SetAnimSelection { .. }
                | EditorCommand::SetAnimView { .. }
        )
    }

    /// Does applying this command change what the renderer must re-lower for
    /// animation playback — the active clip set, a clip's params, a track's
    /// sampler/mute/solo/keyframes, the mixer, the solo subtree, or the whole
    /// project (reset / load / model import that carries clips)?
    ///
    /// The bridge (`animation_sync`) observes a single revision counter the
    /// controller bumps for exactly these commands, then debounced-re-lowers.
    /// Routing through ONE counter (rather than per-field signal observers) means
    /// no edit can silently skip a re-lower — the bug where `SetTrackSampler` /
    /// time-only `SetKeyframe` / `SetClipDuration` left a stale lowered channel.
    ///
    /// Pure transport (playhead / play / step / fps) and view-only state
    /// (selection / view / clip color / rename) are EXCLUDED — they never change
    /// the lowered channels (the playhead is pinned by the render loop directly).
    pub fn affects_animation(&self) -> bool {
        matches!(
            self,
            // Project-level resets / loads / imports that replace the clip set.
            // NOTE: `LoadPlayerBundle` is deliberately NOT here — it loads clips
            // into the renderer DIRECTLY via the player path (`populate_awsm_scene`),
            // bypassing the editor model. Triggering a relower would rebuild
            // `r.animations` from the (just-cleared) model and wipe those clips.
            EditorCommand::NewProject
                | EditorCommand::LoadProjectFromUrl { .. }
                | EditorCommand::ImportModelFromUrl { .. }
                | EditorCommand::ImportModelFromFile { .. }
                | EditorCommand::ImportMujocoFromUrl { .. }
                // Active clip set + clip params that the group lowers.
                | EditorCommand::AddClip { .. }
                | EditorCommand::ImportMujocoCapture { .. }
                | EditorCommand::DeleteClip { .. }
                | EditorCommand::DuplicateClip { .. }
                | EditorCommand::SetCurrentClip { .. }
                | EditorCommand::SetClipDuration { .. }
                | EditorCommand::SetClipLoop { .. }
                | EditorCommand::SetClipSpeed { .. }
                | EditorCommand::SetClipDirection { .. }
                // Tracks.
                | EditorCommand::AddTrack { .. }
                | EditorCommand::AddSpinTrack { .. }
                | EditorCommand::DeleteTrack { .. }
                | EditorCommand::RestoreTrack { .. }
                | EditorCommand::SetTrackSampler { .. }
                | EditorCommand::SetTrackMute { .. }
                | EditorCommand::SetTrackSolo { .. }
                // Keyframes.
                | EditorCommand::AddKeyframe { .. }
                | EditorCommand::SetTrackKeys { .. }
                | EditorCommand::DeleteKeyframe { .. }
                | EditorCommand::InsertKeyframe { .. }
                | EditorCommand::SetKeyframe { .. }
                // Solo subtree focus.
                | EditorCommand::SetSoloRoot { .. }
                // Mixer / NLA.
                | EditorCommand::AddLayer
                | EditorCommand::DeleteLayer { .. }
                | EditorCommand::RestoreLayer { .. }
                | EditorCommand::SetLayerMode { .. }
                | EditorCommand::SetLayerWeight { .. }
                | EditorCommand::SetLayerMask { .. }
                | EditorCommand::AddStrip { .. }
                | EditorCommand::DeleteStrip { .. }
                | EditorCommand::RestoreStrip { .. }
                | EditorCommand::MoveStrip { .. }
                | EditorCommand::TrimStrip { .. }
                | EditorCommand::SetStripRepeat { .. }
        )
    }

    /// Does applying this command change captured-mesh geometry the bridge must
    /// re-materialize? The bridge (`mesh_sync`) observes a single revision counter
    /// the controller bumps for exactly these commands (mirrors
    /// [`affects_animation`](Self::affects_animation)) — `SetMeshData` replaces an
    /// editable mesh's bytes without changing the node kind, so the per-node
    /// `node.kind` observer wouldn't otherwise re-fire. (`ConvertToEditableMesh`
    /// changes the node kind too, so its `SetKind` already re-materializes; it's
    /// listed for symmetry.)
    pub fn affects_mesh(&self) -> bool {
        matches!(
            self,
            EditorCommand::SetMeshData { .. }
                | EditorCommand::ConvertToEditableMesh { .. }
                | EditorCommand::SetMeshModifiers { .. }
                | EditorCommand::AddModifier { .. }
                | EditorCommand::SetModifier { .. }
                | EditorCommand::RemoveModifier { .. }
                | EditorCommand::SetVertexPositions { .. }
                | EditorCommand::SoftTransformVertices { .. }
                | EditorCommand::CollapseMeshStack { .. }
                | EditorCommand::SeparateMesh { .. }
                | EditorCommand::PaintVertexColors { .. }
                | EditorCommand::SetVertexNormals { .. }
                | EditorCommand::SetVertexUvs { .. }
                | EditorCommand::SetVertexOverrides { .. }
                | EditorCommand::BakeAll {}
        )
    }

    /// A short human-readable label (used in toasts / telemetry / the eventual
    /// undo-history UI).
    #[allow(dead_code)]
    pub fn label(&self) -> &'static str {
        match self {
            EditorCommand::SwitchMode { .. } => "Switch mode",
            EditorCommand::SetSelection { .. } => "Select",
            EditorCommand::SetVertexSelection { .. } => "Select vertices",
            EditorCommand::Batch(_) => "Batch edit",
            EditorCommand::NewProject => "New project",
            EditorCommand::LoadPlayerBundle { .. } => "Load player bundle",
            EditorCommand::ExitPlayerBundle => "Exit player bundle",
            EditorCommand::ReloadProjectInMemory => "Reload project (round-trip)",
            EditorCommand::VerifyRoundtrip => "Verify save/load round-trip",
            EditorCommand::Insert { .. } | EditorCommand::InsertTree { .. } => "Insert node",
            EditorCommand::InsertHullFromNode { .. } => "Fit collision hull",
            EditorCommand::Delete { .. } => "Delete node",
            EditorCommand::SetKind { .. } => "Edit properties",
            EditorCommand::SetSubtreeLod { .. } => "Set LOD",
            EditorCommand::PatchKind { .. } => "Patch properties",
            EditorCommand::SetParticleEmitter { .. } => "Configure emitter",
            EditorCommand::SetInstancerTransforms { .. } => "Set instancer transforms",
            EditorCommand::SetTransform { .. } => "Transform",
            EditorCommand::ResetToBindPose { .. } => "Reset to bind pose",
            EditorCommand::Rename { .. } => "Rename",
            EditorCommand::SetVisible { .. } => "Toggle visibility",
            EditorCommand::SetLocked { .. } => "Toggle lock",
            EditorCommand::SetPrefab { .. } => "Toggle prefab",
            EditorCommand::Duplicate { .. } => "Duplicate",
            EditorCommand::Reparent { .. } => "Reparent",
            EditorCommand::LoadProjectFromUrl { .. } => "Load project",
            EditorCommand::ImportModelFromUrl { .. } => "Import model",
            EditorCommand::ImportClusterAsset { .. } => "Import cluster asset",
            EditorCommand::ImportMujocoFromUrl { .. } => "Import MuJoCo model",
            EditorCommand::SetPhysicsParams { .. } => "Set physics params",
            EditorCommand::ImportModelFromFile { .. } => "Import model",
            EditorCommand::ImportTextureFromUrl { .. } => "Import texture",
            EditorCommand::ImportKtxEnvFromUrl { .. } => "Import environment",
            EditorCommand::ImportColorLut { .. } => "Import colour LUT",
            EditorCommand::AddMaterialAsset { .. } => "Add material",
            EditorCommand::AddTextureAsset { .. } => "Add texture",
            EditorCommand::PurgeUnusedAssets => "Purge unused assets",
            EditorCommand::DeleteAsset { .. } | EditorCommand::RestoreAsset { .. } => {
                "Delete asset"
            }
            EditorCommand::SetTextureExport { .. } => "Set texture export",
            EditorCommand::SetBundleOptions { .. } => "Set bundle options",
            EditorCommand::SetAssetSelection { .. } => "Select asset",
            EditorCommand::AddCustomMaterial { .. } => "New material",
            EditorCommand::AddBuiltinMaterial { .. } => "New material",
            EditorCommand::DeleteCustomMaterial { .. } => "Delete material",
            EditorCommand::RestoreMaterial { .. } => "Restore material",
            EditorCommand::SetCurrentMaterial { .. } => "Select material",
            EditorCommand::RegisterMaterial { .. } => "Register material",
            EditorCommand::SetCustomMaterialWgsl { .. } => "Edit shader",
            EditorCommand::SetCustomMaterialAlphaWgsl { .. } => "Edit alpha shader",
            EditorCommand::SetCustomMaterialVertexWgsl { .. } => "Edit vertex shader",
            EditorCommand::SelectMaterialVariant { .. } => "Select material variant",
            EditorCommand::AddMaterialVariant { .. } => "Add material variant",
            EditorCommand::RemoveMaterialVariant { .. } => "Remove material variant",
            EditorCommand::RenameMaterialVariant { .. } => "Rename material variant",
            EditorCommand::UpdateBuiltinMaterial { .. } => "Edit material variant",
            EditorCommand::CopyMaterialInstance { .. } => "Copy material settings",
            EditorCommand::DropSkinning { .. } => "Drop skinning",
            EditorCommand::ConvertToEditableMesh { .. } => "Convert to editable mesh",
            EditorCommand::SetMeshData { .. } => "Edit mesh",
            EditorCommand::SetMeshModifiers { .. } => "Edit modifiers",
            EditorCommand::AddModifier { .. } => "Add modifier",
            EditorCommand::SetModifier { .. } => "Set modifier",
            EditorCommand::RemoveModifier { .. } => "Remove modifier",
            EditorCommand::SetVertexPositions { .. } => "Move vertices",
            EditorCommand::SoftTransformVertices { .. } => "Soft-transform vertices",
            EditorCommand::CollapseMeshStack { .. } => "Collapse mesh stack",
            EditorCommand::SeparateMesh { .. } => "Separate mesh",
            EditorCommand::PaintVertexColors { .. } => "Paint vertex colors",
            EditorCommand::PaintVerticesWhere { .. } => "Paint vertices (where)",
            EditorCommand::TransformVerticesWhere { .. } => "Transform vertices (where)",
            EditorCommand::SetVertexNormals { .. } => "Set vertex normals",
            EditorCommand::SetVertexUvs { .. } => "Set vertex UVs",
            EditorCommand::DisplaceFromTexture { .. } => "Displace from texture",
            EditorCommand::SetVertexOverrides { .. } => "Set vertex overrides",
            EditorCommand::BakeAll {} => "Bake all meshes",
            EditorCommand::SetBuiltinTexture { .. } => "Bind texture",
            EditorCommand::SetTextureUseProfile { .. } => "Set texture use profile",
            EditorCommand::SetNodeTextureTransform { .. } => "Set texture transform",
            EditorCommand::SetCustomMaterialAlphaMode { .. } => "Set alpha mode",
            EditorCommand::SetCustomMaterialDoubleSided { .. } => "Set double-sided",
            EditorCommand::SetCustomMaterialDebugColor { .. } => "Set base color",
            EditorCommand::SetCustomMaterialLayout { .. } => "Edit material layout",
            EditorCommand::SetCustomMaterialShaderIncludes { .. } => "Set shader includes",
            EditorCommand::SetCustomMaterialFragmentInputs { .. } => "Set fragment inputs",
            EditorCommand::SetMaterialUniform { .. } => "Set uniform",
            EditorCommand::SetNodeMaterialUniform { .. } => "Set uniform",
            EditorCommand::SetBuiltinParam { .. } => "Set material param",
            EditorCommand::SetBuiltinAlphaMode { .. } => "Set builtin alpha mode",
            EditorCommand::SetLightParam { .. } => "Set light param",
            EditorCommand::SetMaterialTexture { .. } => "Bind texture",
            EditorCommand::SetMaterialBuffer { .. } => "Bind buffer",
            EditorCommand::SetEnvironment { .. } => "Set environment",
            EditorCommand::PatchEnvironment { .. } => "Set environment",
            EditorCommand::SetShadows { .. } => "Set shadows",
            EditorCommand::SetShadowsSscs { .. } => "Set SSCS",
            EditorCommand::SetPostProcess { .. } => "Set post-processing",
            EditorCommand::SetViewOptions { .. } => "Set view options",
            EditorCommand::SetAntiAliasing { .. } => "Set anti-aliasing",
            EditorCommand::SnapCameraToAxis { .. } => "Snap camera",
            EditorCommand::ResetCamera => "Reset view",
            EditorCommand::SetCameraOrbit { .. } => "Orbit camera",
            EditorCommand::SetCameraProjection { .. } => "Set projection",
            EditorCommand::SetCameraClip { .. } => "Set clip planes",
            EditorCommand::FrameNode { .. } => "Frame node",
            EditorCommand::SetActiveCamera { .. } => "Set active camera",
            EditorCommand::ResetPose { .. } => "Reset pose",
            EditorCommand::SetFrameTime { .. } => "Pin frame time",
            EditorCommand::ClearFrameTime => "Clear frame time",
            EditorCommand::SetMorphWeight { .. } => "Set morph weight",
            EditorCommand::SetSkinWeights { .. } => "Edit skin weights",
            EditorCommand::AddClip { .. } => "New clip",
            EditorCommand::ImportMujocoCapture { .. } => "Import MuJoCo capture",
            EditorCommand::DeleteClip { .. } => "Delete clip",
            EditorCommand::DuplicateClip { .. } => "Duplicate clip",
            EditorCommand::SetCurrentClip { .. } => "Select clip",
            EditorCommand::RenameClip { .. } => "Rename clip",
            EditorCommand::SetClipDuration { .. } => "Set duration",
            EditorCommand::SetClipLoop { .. } => "Set loop",
            EditorCommand::SetClipSpeed { .. } => "Set speed",
            EditorCommand::SetClipDirection { .. } => "Set direction",
            EditorCommand::SetClipColor { .. } => "Set clip color",
            EditorCommand::AddTrack { .. } => "Add track",
            EditorCommand::AddSpinTrack { .. } => "Add spin track",
            EditorCommand::DeleteTrack { .. } | EditorCommand::RestoreTrack { .. } => {
                "Delete track"
            }
            EditorCommand::SetTrackSampler { .. } => "Set sampler",
            EditorCommand::SetTrackMute { .. } => "Mute track",
            EditorCommand::SetTrackSolo { .. } => "Solo track",
            EditorCommand::AddKeyframe { .. } => "Add keyframe",
            EditorCommand::SetTrackKeys { .. } => "Set track keys",
            EditorCommand::DeleteKeyframe { .. } | EditorCommand::InsertKeyframe { .. } => {
                "Delete keyframe"
            }
            EditorCommand::SetKeyframe { .. } => "Edit keyframe",
            EditorCommand::SetPlayhead { .. } => "Scrub",
            EditorCommand::SetPlaying { .. } => "Play/pause",
            EditorCommand::StepPlayhead { .. } => "Step playhead",
            EditorCommand::SetAnimFps { .. } => "Set FPS",
            EditorCommand::SetSoloRoot { .. } => "Solo subtree",
            EditorCommand::SetAnimSelection { .. } => "Select",
            EditorCommand::SetAnimView { .. } => "Switch view",
            EditorCommand::AddLayer => "Add layer",
            EditorCommand::DeleteLayer { .. } | EditorCommand::RestoreLayer { .. } => {
                "Delete layer"
            }
            EditorCommand::SetLayerMode { .. } => "Set layer mode",
            EditorCommand::SetLayerWeight { .. } => "Set layer weight",
            EditorCommand::SetLayerMask { .. } => "Set layer mask",
            EditorCommand::AddStrip { .. } => "Add strip",
            EditorCommand::DeleteStrip { .. } | EditorCommand::RestoreStrip { .. } => {
                "Delete strip"
            }
            EditorCommand::MoveStrip { .. } => "Move strip",
            EditorCommand::TrimStrip { .. } => "Trim strip",
            EditorCommand::SetStripRepeat { .. } => "Set strip repeat",
        }
    }
}

#[cfg(test)]
mod instancer_command_tests {
    use super::*;

    /// The documented wire shape parses: tag `set_instancer_transforms`,
    /// `transforms` as full TRS tables, optional `per_instance_colors`.
    #[test]
    fn set_instancer_transforms_wire_shape() {
        let cmd: EditorCommand = serde_json::from_str(
            r#"{"cmd":"set_instancer_transforms",
                "node":"7a1c2e40-0000-4000-8000-00000000ca4d",
                "transforms":[
                  {"translation":[1.0,0.0,2.0],"rotation":[0.0,0.0,0.0,1.0],"scale":[1.0,1.0,1.0]},
                  {"translation":[3.0,0.0,4.0],"rotation":[0.0,0.0,0.0,1.0],"scale":[2.0,2.0,2.0]}
                ],
                "per_instance_colors":[[1.0,0.0,0.0,1.0]]}"#,
        )
        .unwrap();
        let EditorCommand::SetInstancerTransforms {
            transforms,
            per_instance_colors,
            ..
        } = cmd
        else {
            panic!("wrong variant");
        };
        assert_eq!(transforms.len(), 2);
        assert_eq!(transforms[1].scale, [2.0, 2.0, 2.0]);
        assert_eq!(per_instance_colors, Some(vec![[1.0, 0.0, 0.0, 1.0]]));
    }

    /// `per_instance_colors` is optional — omitting it deserializes to `None`
    /// (keep current colors), and the command round-trips through JSON.
    #[test]
    fn set_instancer_transforms_colors_optional_and_round_trips() {
        let cmd: EditorCommand = serde_json::from_str(
            r#"{"cmd":"set_instancer_transforms",
                "node":"7a1c2e40-0000-4000-8000-00000000ca4d",
                "transforms":[]}"#,
        )
        .unwrap();
        let EditorCommand::SetInstancerTransforms {
            per_instance_colors,
            ..
        } = &cmd
        else {
            panic!("wrong variant");
        };
        assert!(per_instance_colors.is_none());
        let json = serde_json::to_string(&cmd).unwrap();
        let back: EditorCommand = serde_json::from_str(&json).unwrap();
        assert_eq!(format!("{cmd:?}"), format!("{back:?}"));
    }
}

#[cfg(test)]
mod uniform_value_arg_tests {
    use super::*;

    #[test]
    fn accepts_comma_string() {
        let cmd: EditorCommand = serde_json::from_str(
            r#"{"cmd":"set_material_uniform","material":"7a1c2e40-0000-4000-8000-00000000ca4d","name":"tint","value":"0.85, 0.07, 0.05"}"#,
        )
        .unwrap();
        let EditorCommand::SetMaterialUniform { value, .. } = cmd else {
            panic!("wrong variant");
        };
        assert_eq!(value.into_text(), "0.85, 0.07, 0.05");
    }

    #[test]
    fn accepts_tagged_value_and_normalizes() {
        let cmd: EditorCommand = serde_json::from_str(
            r#"{"cmd":"set_material_uniform","material":"7a1c2e40-0000-4000-8000-00000000ca4d","name":"tint","value":{"kind":"vec3","value":[0.85,0.07,0.05]}}"#,
        )
        .unwrap();
        let EditorCommand::SetMaterialUniform { value, .. } = cmd else {
            panic!("wrong variant");
        };
        assert_eq!(value.into_text(), "0.85, 0.07, 0.05");
    }

    #[test]
    fn rejects_non_string_non_object() {
        // A bare array is neither encoding — must NOT silently coerce.
        let r: Result<EditorCommand, _> = serde_json::from_str(
            r#"{"cmd":"set_material_uniform","material":"7a1c2e40-0000-4000-8000-00000000ca4d","name":"tint","value":[0.85,0.07,0.05]}"#,
        );
        assert!(r.is_err());
    }
}
