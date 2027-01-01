//! The checks themselves (docs/plans/007). Each prints one `PLAYER-TEST` line
//! through [`Report`]; the scene list + expectations are parametrized in
//! [`SCENES`].

use anyhow::{anyhow, Result};
use awsm_renderer::features::RendererFeatures;
use awsm_renderer::AwsmRenderer;
use awsm_renderer_scene::Trs;
use awsm_renderer_scene_loader::{load_scene_for_player, LoadedScene};

use crate::harness::{
    count_authored_nodes, create_renderer, create_renderer_sized, create_renderer_with_msaa,
    create_renderer_with_specialization, destroy_renderer, fetch_scene, now_ms, orbit_eye,
    run_frames, scene_bounds, url_flag_value, url_has_flag,
};
use crate::report::{set_hud, Report};

/// Default bundle server — `task test-scenes` (CORS-enabled).
const DEFAULT_BUNDLES_ORIGIN: &str = "http://localhost:9084";

/// Steady-state frame budget for the instancing check (ms, rAF-to-rAF).
const INSTANCING_FRAME_BUDGET_MS: f64 = 20.0;
/// Instancing renders thousands of copies through ONE instanced mesh row —
/// the renderer-side mesh (instance-record) count must stay tiny.
const INSTANCING_MAX_MESHES: usize = 10;
/// Prefab spawn/despawn cycles.
const PREFAB_CHURN_CYCLES: usize = 20;
/// Load/unload cycles for the no-clone-surface fallback of prefab-churn.
const LOAD_UNLOAD_CYCLES: usize = 5;
/// Startup-census ceilings (empty scene, all optional families feature-gated
/// off). Generous on purpose: the census records exact numbers in the detail;
/// the assert only catches a family (bloom/ssr/decal/cluster/picker) compiling
/// speculatively, which shows up as a step-change, not a ±2 drift.
const CENSUS_MAX_RENDER_PIPELINES: usize = 40;
const CENSUS_MAX_COMPUTE_PIPELINES: usize = 40;
const CENSUS_MAX_SHADERS: usize = 60;

/// Which extra per-scene scenario a scene carries beyond load + counts.
#[derive(Clone, Copy, PartialEq)]
enum Extra {
    None,
    Instancing,
    NaniteStreaming,
    LodTriDrop,
}

/// One test scene: bundle name + rough expectations + renderer features.
struct SceneSpec {
    name: &'static str,
    /// Minimum materialized (static, non-prefab) node count.
    min_nodes: usize,
    /// Whether the scene must materialize at least one renderer mesh.
    expect_meshes: bool,
    /// Minimum GPU pool-textures the scene must bind on-device after load. 0 for
    /// procedural/untextured scenes; > 0 locks the sprite/decal/particle
    /// silent-drop bug class (a dropped texture leaves the pool empty).
    expected_min_textures: usize,
    features: fn() -> RendererFeatures,
    extra: Extra,
}

pub(crate) fn base_features() -> RendererFeatures {
    RendererFeatures {
        gpu_culling: true,
        // Examples stay forward-Z (the features default; docs/plans/003).
        ..Default::default()
    }
}

fn kitchen_sink_features() -> RendererFeatures {
    RendererFeatures {
        // kitchen-sink authors decals; without the gate the loader cleanly
        // skips them, which would under-count what the scene exercises.
        decals: true,
        ..base_features()
    }
}

fn lod_features() -> RendererFeatures {
    RendererFeatures {
        lod: true,
        ..base_features()
    }
}

/// Decals need their feature gate on (matching kitchen-sink), else the loader
/// cleanly skips the projected-decal texture and the texture-binding assert
/// would be a no-op.
fn decals_features() -> RendererFeatures {
    RendererFeatures {
        decals: true,
        ..base_features()
    }
}

fn nanite_features() -> RendererFeatures {
    RendererFeatures {
        virtual_geometry: true,
        // Streaming residency: the budget hook a player uses. The editor's
        // `?stream`/`?streambudget=N` URL flags are editor-side sugar over
        // this same field, so the harness reads the flags itself and feeds
        // the hook directly (see `nanite_budget`).
        cluster_streaming: true,
        cluster_streaming_budget: nanite_budget(),
        ..base_features()
    }
}

/// `?streambudget=N` → `Some(N)`; plain `?stream` (or nothing) → loader default.
fn nanite_budget() -> Option<usize> {
    url_flag_value("streambudget").and_then(|v| v.parse().ok())
}

/// The parametrized scene list (plan 007 check 1).
const SCENES: &[SceneSpec] = &[
    SceneSpec {
        // The bundle-player tier's reference scene (player goldens through
        // authored cameras) — the structural sweep here just locks its load:
        // 8 nodes (floor + 4 shapes + light + TWO Camera nodes).
        name: "player-cameras",
        min_nodes: 8,
        expect_meshes: true,
        expected_min_textures: 0,
        features: base_features,
        extra: Extra::None,
    },
    SceneSpec {
        name: "kitchen-sink",
        min_nodes: 10,
        expect_meshes: true,
        expected_min_textures: 0,
        features: kitchen_sink_features,
        extra: Extra::None,
    },
    SceneSpec {
        name: "anim-skinned",
        min_nodes: 3,
        expect_meshes: true,
        expected_min_textures: 0,
        features: base_features,
        extra: Extra::None,
    },
    SceneSpec {
        name: "lights-many",
        min_nodes: 40,
        expect_meshes: true,
        expected_min_textures: 0,
        features: base_features,
        extra: Extra::None,
    },
    SceneSpec {
        name: "lod-classic",
        min_nodes: 4,
        expect_meshes: true,
        expected_min_textures: 0,
        features: lod_features,
        extra: Extra::LodTriDrop,
    },
    SceneSpec {
        name: "lod-nanite",
        min_nodes: 3,
        expect_meshes: true,
        expected_min_textures: 0,
        features: nanite_features,
        extra: Extra::NaniteStreaming,
    },
    SceneSpec {
        // The A2 open-boundary lock: a cluster mesh with genuine open rims +
        // punched holes must render crack-free through the cut at every orbit
        // radius (the native lock is lod-bake's
        // open_mesh_cut_preserves_authored_boundaries_only; this exercises the
        // on-device GPU cut + streaming residency over the same bundle).
        name: "lod-nanite-open",
        min_nodes: 2,
        expect_meshes: true,
        expected_min_textures: 0,
        features: nanite_features,
        extra: Extra::NaniteStreaming,
    },
    SceneSpec {
        name: "instancing-stress",
        min_nodes: 4,
        expect_meshes: true,
        expected_min_textures: 0,
        features: base_features,
        extra: Extra::Instancing,
    },
    SceneSpec {
        // Isaac Sim robots (USD → awsm-renderer-isaac-export → the MuJoCo
        // sidecar seam): two sim instances, 82 geom nodes + floor + light.
        // Locks that a USD-sourced bundle loads through the player path, and
        // that ANYmal's 14 OmniPBR albedo maps (sidecar texture slots) reach
        // the texture pool.
        name: "isaac-robots",
        min_nodes: 80,
        expect_meshes: true,
        expected_min_textures: 14,
        features: base_features,
        extra: Extra::None,
    },
    SceneSpec {
        name: "prefab-skinned-morph",
        min_nodes: 3,
        expect_meshes: true,
        expected_min_textures: 0,
        features: base_features,
        extra: Extra::None,
    },
    SceneSpec {
        // Texture-binding lock: the decals bundle carries an opaque KTX2 (the
        // projected label sheet). It MUST transcode + bind on-device (the
        // opaque BC1/ETC2-RGB transcode rung); a silent drop leaves the pool
        // empty. Needs the decals feature or the loader skips the decal.
        name: "decals",
        min_nodes: 2,
        expect_meshes: true,
        expected_min_textures: 1,
        features: decals_features,
        extra: Extra::None,
    },
    SceneSpec {
        // Load-path + counts lock for the GPU particle emitter (procedural,
        // no external texture → expected_min_textures 0). Locks that a particle
        // node loads + materializes a mesh without tripping the census/leak
        // asserts.
        name: "particles",
        min_nodes: 2,
        expect_meshes: true,
        expected_min_textures: 0,
        features: base_features,
        extra: Extra::None,
    },
    SceneSpec {
        // The SPRITE half of the sprite/decal/particle texture-binding lock: a
        // particle emitter that binds a billboard SPRITE texture (baked to KTX2
        // in the bundle). The sprite texture MUST transcode + bind on-device —
        // a silent drop of the emitter's sampled texture leaves the pool short.
        name: "sprite",
        min_nodes: 2,
        expect_meshes: true,
        expected_min_textures: 1,
        features: base_features,
        extra: Extra::None,
    },
];

/// Scenes for the compiled-pipeline invariants (`pipelines-ready` +
/// `config-ensure-keeps-kernels`). Each one grows the material bucket set past
/// the first-party five (a custom material and/or a PBR feature-set variant),
/// which is the precondition for both bug classes these lock; the SSR-on ones
/// additionally kick a material compile BEFORE the load's commit.
const PIPELINE_SCENES: &[PipelineScene] = &[
    PipelineScene {
        name: "ssr-arena",
        features: base_features,
    },
    PipelineScene {
        name: "kitchen-sink",
        features: kitchen_sink_features,
    },
    PipelineScene {
        name: "dynamic-materials",
        features: base_features,
    },
    PipelineScene {
        name: "pbr-extensions",
        features: base_features,
    },
];

/// One scene of the compiled-pipeline invariant sweep.
struct PipelineScene {
    name: &'static str,
    features: fn() -> RendererFeatures,
}

/// The scene the `pick-after-mip-grow` check loads (any small one with no
/// transmissive material will do).
const PICK_SCENE: &str = "player-cameras";

/// The scene whose bundle carries `prefab = true` roots — the clone-surface
/// scene for the prefab-churn check.
const PREFAB_CHURN_SCENE: &str = "prefab-static";
const PREFAB_CHURN_SKINNED_SCENE: &str = "prefab-skinned-morph";

pub async fn run_all() {
    let mut report = Report::default();
    let origin = url_flag_value("bundles").unwrap_or_else(|| DEFAULT_BUNDLES_ORIGIN.to_string());
    let origin = origin.trim_end_matches('/').to_string();
    let filter: Option<Vec<String>> =
        url_flag_value("scenes").map(|s| s.split(',').map(|x| x.trim().to_string()).collect());

    tracing::info!("player-tests: bundles origin = {origin}");

    // ── 6. startup-census — BEFORE any load, so nothing is warm. ────────────
    set_hud("player-tests: startup-census");
    report.emit_result("startup-census", startup_census().await);

    // ── 28. a running scene outgrows its buffers. ───────────────────────────
    if filter
        .as_ref()
        .is_none_or(|f| f.iter().any(|f| f == "live-buffer-growth"))
    {
        for (name, forward) in [
            ("live-buffer-growth", false),
            ("live-buffer-growth:forward", true),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, live_buffer_growth(forward).await);
        }
    }

    // ── 27. what is replaced or not needed takes no GPU memory. ─────────────
    if filter
        .as_ref()
        .is_none_or(|f| f.iter().any(|f| f == "gpu-memory"))
    {
        set_hud("player-tests: gpu-memory");
        report.emit_result("gpu-memory", gpu_memory().await);
    }

    // ── 27. a LUT and a shader in the colour grade of a running scene. ──────
    if filter
        .as_ref()
        .is_none_or(|f| f.iter().any(|f| f == "grade-live-changes"))
    {
        set_hud("player-tests: grade-live-changes");
        report.emit_result("grade-live-changes", grade_live_changes().await);
    }

    // ── 26. the forward path follows changes to a running scene. ────────────
    if filter
        .as_ref()
        .is_none_or(|f| f.iter().any(|f| f == "forward-live-changes"))
    {
        for (name, msaa, prepass) in [
            ("forward-live-changes", true, false),
            ("forward-live-changes:no-msaa", false, false),
            ("forward-live-changes:prepass", true, true),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, forward_live_changes(msaa, prepass).await);
        }
    }

    // ── 30. a material looks the same on both paths. ────────────────────────
    if filter
        .as_ref()
        .is_none_or(|f| f.iter().any(|f| f == "same-on-both-paths"))
    {
        for (name, msaa) in [
            ("same-on-both-paths", true),
            ("same-on-both-paths:no-msaa", false),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, same_on_both_paths(msaa).await);
        }
    }

    // ── 29. weighted blended transparency. ──────────────────────────────────
    if filter
        .as_ref()
        .is_none_or(|f| f.iter().any(|f| f == "weighted-transparency"))
    {
        use awsm_renderer::features::OpaquePath::{Forward, Visibility};
        for (name, path, msaa, taa) in [
            ("weighted-transparency", Visibility, true, false),
            ("weighted-transparency:no-msaa", Visibility, false, false),
            ("weighted-transparency:taa", Visibility, false, true),
            ("weighted-transparency:forward", Forward, true, false),
            (
                "weighted-transparency:forward-no-msaa",
                Forward,
                false,
                false,
            ),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, weighted_transparency(path, msaa, taa).await);
        }
    }

    // ── 1..4, 7. per-scene: load-transaction, counts, + extras. ─────────────
    for spec in SCENES {
        if let Some(filter) = &filter {
            if !filter.iter().any(|f| f == spec.name) {
                continue;
            }
        }
        set_hud(&format!("player-tests: loading {}", spec.name));
        run_scene(spec, &origin, &mut report).await;
    }

    // ── 8 + 9. compiled-pipeline invariants after ONE commit. ───────────────
    for scene in PIPELINE_SCENES {
        if let Some(filter) = &filter {
            if !filter.iter().any(|f| f == scene.name) {
                continue;
            }
        }
        // Both shading paths: per-bucket edge kernels with MSAA, the plain
        // opaque kernel without.
        for msaa in [true, false] {
            set_hud(&format!(
                "player-tests: pipelines {}{}",
                scene.name,
                if msaa { "" } else { " (no MSAA)" }
            ));
            pipeline_invariants(scene.name, scene.features, &origin, &mut report, msaa).await;
        }
    }

    // ── 13. a post-process pass that cannot be compiled is turned off; the
    //        load goes on without it. ─────────────────────────────────────────
    for case in POSTPROCESS_FAILURES {
        if let Some(filter) = &filter {
            if !filter.iter().any(|f| f == case.scene) {
                continue;
            }
        }
        let name = format!("postprocess-compile-failure:{}", case.name);
        set_hud(&format!("player-tests: {name}"));
        report.emit_result(&name, postprocess_compile_failure(case, &origin).await);
    }

    let pick_enabled = filter
        .as_ref()
        .map(|f| f.iter().any(|s| s == PICK_SCENE))
        .unwrap_or(true);

    // ── 16. nothing is compiled, and waited for, ahead of the batch. ───────
    if pick_enabled {
        for case in ["blit", "ssr-composite", "brdf-lut", "upload-helpers"] {
            let name = format!("nothing-awaited-ahead-of-the-batch:{case}");
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(&name, nothing_awaited_ahead_of_the_batch(case).await);
        }
    }

    // ── 14 + 15. compile failures and deferral around a committed / an
    //        uncommitted scene. ───────────────────────────────────────────────
    if pick_enabled {
        set_hud("player-tests: prep-compile-failure-keeps-rendering");
        report.emit_result(
            "prep-compile-failure-keeps-rendering",
            prep_compile_failure_keeps_rendering(&origin).await,
        );
        set_hud("player-tests: aa-before-commit-reserves");
        report.emit_result(
            "aa-before-commit-reserves",
            aa_before_commit_reserves().await,
        );
        set_hud("player-tests: aa-flip-before-commit-leaves-nothing");
        report.emit_result(
            "aa-flip-before-commit-leaves-nothing",
            aa_flip_before_commit_leaves_nothing().await,
        );
    }
    let toggle_enabled = filter
        .as_ref()
        .map(|f| f.iter().any(|s| s == "pbr-extensions"))
        .unwrap_or(true);
    if toggle_enabled {
        set_hud("player-tests: aa-toggle-pipelines-stable");
        report.emit_result(
            "aa-toggle-pipelines-stable",
            aa_toggle_pipelines_stable(&origin).await,
        );
    }

    // ── 24. the AA mode changed while a load is open, then live. ───────────
    set_hud("player-tests: aa-switch-during-load");
    report.emit_result("aa-switch-during-load", aa_switch_during_load().await);

    // ── 25. textures the app writes on the GPU keep their contents when
    //        another one is added, and start zeroed. Needs no bundle. ────────
    set_hud("player-tests: gpu-written-textures");
    report.emit_result("gpu-written-textures", gpu_written_textures().await);

    // ── 26. a casting light declared before the commit has its shadow; one
    //        switched on live gets it with the pipelines. On the forward path,
    //        so does a mesh that begins to cast after it. Needs no bundle. ───
    for (name, live, forward) in [
        ("shadows-after-commit", false, false),
        ("shadows-after-commit:live-light", true, false),
        ("shadows-after-commit:forward", false, true),
        ("shadows-after-commit:forward-live-light", true, true),
    ] {
        set_hud(&format!("player-tests: {name}"));
        report.emit_result(name, shadows_after_commit(live, forward).await);
    }

    // ── 27. the app's own compute pass is timed with the frame's. ──────────
    set_hud("player-tests: app-gpu-timing");
    report.emit_result("app-gpu-timing", app_gpu_timing().await);

    // ── 28. buffers the app writes in compute: their contents, the surfaces
    //        vertex hooks move from them, and those surfaces' motion vectors.
    //        Needs no bundle. ────────────────────────────────────────────────
    set_hud("player-tests: gpu-written-buffers");
    report.emit_result("gpu-written-buffers", crate::gpu_buffers::contents().await);
    for alpha in crate::gpu_buffers::Alpha::ALL {
        let name = format!("gpu-written-buffers:moves-{}", alpha.name());
        set_hud(&format!("player-tests: {name}"));
        report.emit_result(&name, crate::gpu_buffers::moves_surface(alpha).await);
    }
    set_hud("player-tests: gpu-written-buffers:bounds");
    report.emit_result(
        "gpu-written-buffers:bounds",
        crate::gpu_buffers::bounds().await,
    );
    for fallback in [false, true] {
        let path = if fallback {
            "prep-fallback"
        } else {
            "geometry-target"
        };
        let name = format!("gpu-written-buffers:velocity-{path}");
        set_hud(&format!("player-tests: {name}"));
        report.emit_result(&name, crate::gpu_buffers::velocity(fallback).await);
    }

    // ── 29. UVs and vertex colours of one raw mesh, in both passes. Needs no
    //        bundle. ─────────────────────────────────────────────────────────
    for (name, late) in [
        ("raw-mesh-uvs-and-colors", false),
        ("raw-mesh-uvs-and-colors:late", true),
    ] {
        set_hud(&format!("player-tests: {name}"));
        report.emit_result(
            name,
            crate::vertex_attributes::raw_mesh_uvs_and_colors(late).await,
        );
    }

    // ── 30. normals and tangents through the G-buffer. Needs no bundle. ────
    set_hud("player-tests: normals-survive-the-gbuffer");
    report.emit_result(
        "normals-survive-the-gbuffer",
        crate::normals::survive_the_gbuffer().await,
    );

    // ── 19. a rejected SSR composite is not forgotten by a commit that
    //        failed for another reason. ───────────────────────────────────────
    let composite_retry_enabled = filter
        .as_ref()
        .map(|f| f.iter().any(|s| s == "ssr-arena"))
        .unwrap_or(true);
    if composite_retry_enabled {
        set_hud("player-tests: ssr-composite-failure-survives-a-failed-commit");
        report.emit_result(
            "ssr-composite-failure-survives-a-failed-commit",
            ssr_composite_failure_survives_a_failed_commit(&origin).await,
        );
        // ── 22. …and a composite that was only still COMPILING when a commit
        //        was cancelled is not mistaken for a rejected one. ────────────
        set_hud("player-tests: ssr-composite-survives-a-cancelled-commit");
        report.emit_result(
            "ssr-composite-survives-a-cancelled-commit",
            ssr_composite_survives_a_cancelled_commit(&origin).await,
        );
    }

    // ── 20. PBR materials that differ only in cheap features share one
    //        kernel, and render as they do with a kernel each. Needs no
    //        bundle: the scene is built here. ─────────────────────────────────
    let feature_grid_enabled = filter
        .as_ref()
        .map(|f| f.iter().any(|s| s == FEATURE_GRID_SCENE))
        .unwrap_or(true);
    if feature_grid_enabled {
        for (name, msaa) in [
            ("pbr-cheap-features-share-a-kernel", true),
            ("pbr-cheap-features-share-a-kernel:no-msaa", false),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, pbr_cheap_features_share_a_kernel(msaa).await);
        }
        // ── 21. a cheap feature gained on a running scene shows at once and
        //        costs no kernel. ──────────────────────────────────────────────
        for (name, msaa) in [
            ("pbr-cheap-feature-edit-keeps-kernels", true),
            ("pbr-cheap-feature-edit-keeps-kernels:no-msaa", false),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, pbr_cheap_feature_edit_keeps_kernels(msaa).await);
        }
    }

    // ── 23. a bucket that covers more tiles than one dispatch dimension can
    //        count is still shaded. Needs no bundle. ──────────────────────────
    if feature_grid_enabled {
        for (name, msaa) in [
            ("large-canvas-bucket-is-shaded", true),
            ("large-canvas-bucket-is-shaded:no-msaa", false),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, large_canvas_bucket_is_shaded(msaa).await);
        }
    }

    // ── 10. a pick that rebuilds the render textures must not strand the
    //        frame's bind groups on the old ones. ──────────────────────────────
    if pick_enabled {
        set_hud("player-tests: pick-after-mip-grow");
        report.emit_result("pick-after-mip-grow", pick_after_mip_grow(&origin).await);
    }

    // ── 12. a material assigned on a running scene shades without a commit. ─
    if pick_enabled {
        for (name, msaa) in [
            ("material-without-commit", true),
            ("material-without-commit:no-msaa", false),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, material_without_commit(&origin, msaa).await);
        }
    }

    // ── 11. a material turned alpha-tested on a running scene cuts out
    //        without a commit. ─────────────────────────────────────────────────
    if pick_enabled {
        for (name, msaa) in [
            ("mask-without-commit", true),
            ("mask-without-commit:no-msaa", false),
        ] {
            set_hud(&format!("player-tests: {name}"));
            report.emit_result(name, mask_without_commit(&origin, msaa).await);
        }
    }

    // ── 5. prefab-churn — spawn/despawn a duplicated subtree, no leak. ──────
    let churn_enabled = filter
        .as_ref()
        .map(|f| f.iter().any(|s| s == PREFAB_CHURN_SCENE))
        .unwrap_or(true);
    if churn_enabled {
        set_hud("player-tests: prefab-churn");
        report.emit_result(
            "prefab-churn",
            prefab_churn(&origin, PREFAB_CHURN_SCENE, false).await,
        );
    }

    // ── 5b. prefab-churn-skinned — same churn over a SKINNED template, which
    // additionally exercises the per-instance cloned skeleton (each spawn mints
    // a TransformKey per joint; teardown must free them or transforms leak). ──
    let churn_skinned_enabled = filter
        .as_ref()
        .map(|f| f.iter().any(|s| s == PREFAB_CHURN_SKINNED_SCENE))
        .unwrap_or(true);
    if churn_skinned_enabled {
        set_hud("player-tests: prefab-churn-skinned");
        report.emit_result(
            "prefab-churn-skinned",
            prefab_churn(&origin, PREFAB_CHURN_SKINNED_SCENE, true).await,
        );
    }

    report.complete();
}

/// Renderer object/pipeline counts, snapshotted for leak/census assertions.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Counts {
    meshes: usize,
    mesh_resources: usize,
    geometry_bytes: usize,
    transforms: usize,
    render_pipelines: usize,
    compute_pipelines: usize,
    shaders: usize,
    /// GPU pool-texture count (`Textures::resource_counts().0`). A scene that
    /// authors textures (decals KTX2, sampled materials, sprite sheets) must
    /// materialize them here — a silent-drop bug leaves this at 0.
    pool_textures: usize,
}

fn counts(renderer: &AwsmRenderer) -> Counts {
    let (pool_textures, _cubemaps, _samplers) = renderer.textures.resource_counts();
    Counts {
        meshes: renderer.meshes.len(),
        mesh_resources: renderer.meshes.resource_count(),
        geometry_bytes: renderer.meshes.geometry_pool_used_bytes(),
        transforms: renderer.transforms.len(),
        render_pipelines: renderer.pipelines.render.len(),
        compute_pipelines: renderer.pipelines.compute.len(),
        shaders: renderer.shaders.len(),
        pool_textures,
    }
}

/// Check 6 — fresh renderer, no load: the pipeline/shader floor. The lazy
/// families (bloom/SSR effects variants, decal, cluster, picker) must be
/// absent: decal/cluster/picker are structurally absent here (their
/// `RendererFeatures` gates are off, matching a lean player build) and
/// bloom/SSR are off in the default post-process config, so the recorded
/// floor IS the no-lazy-family number; the ceilings catch a family joining
/// the floor speculatively.
async fn startup_census() -> Result<String> {
    // Everything opt-in stays OFF — the leanest player shape.
    let (mut renderer, _canvas) = create_renderer(RendererFeatures::default()).await?;
    // Two empty frames so anything the first render lazily builds is counted.
    let (center, radius) = scene_bounds(&renderer);
    run_frames(&mut renderer, center, radius, 2, |_| {
        orbit_eye(center, radius, 2.5, 0.8)
    })
    .await?;
    let c = counts(&renderer);
    destroy_renderer(renderer);
    let detail = format!(
        "empty-scene floor: render_pipelines={} compute_pipelines={} shaders={} (ceilings {}/{}/{}); bloom/ssr off by default, decal/cluster/picking feature-gated off",
        c.render_pipelines,
        c.compute_pipelines,
        c.shaders,
        CENSUS_MAX_RENDER_PIPELINES,
        CENSUS_MAX_COMPUTE_PIPELINES,
        CENSUS_MAX_SHADERS
    );
    if c.render_pipelines > CENSUS_MAX_RENDER_PIPELINES
        || c.compute_pipelines > CENSUS_MAX_COMPUTE_PIPELINES
        || c.shaders > CENSUS_MAX_SHADERS
    {
        return Err(anyhow!("census over ceiling — {detail}"));
    }
    Ok(detail)
}

/// Checks 1+2 (+ extras) for one scene. Always emits the same set of lines so
/// the driver's total is deterministic; a failed load fails the dependent
/// checks with a "skipped" detail.
async fn run_scene(spec: &SceneSpec, origin: &str, report: &mut Report) {
    let load_name = format!("load-transaction:{}", spec.name);
    let counts_name = format!("counts:{}", spec.name);
    let extra_name = match spec.extra {
        Extra::None => None,
        Extra::Instancing => Some("instancing".to_string()),
        // Scene-qualified: two nanite scenes (closed helmets + the A2 open
        // sheet) run this extra, and report lines must stay unique.
        Extra::NaniteStreaming => Some(format!("nanite-streaming:{}", spec.name)),
        Extra::LodTriDrop => Some("lod-tri-drop".to_string()),
    };

    match load_scene(spec, origin).await {
        Ok((mut renderer, loaded, authored, load_ms)) => {
            report.emit(
                &load_name,
                true,
                &format!(
                    "one begin→declare-all→commit load in {load_ms:.0}ms; {} nodes, {} prefab templates",
                    loaded.nodes.len(),
                    loaded.prefabs.len()
                ),
            );
            report.emit_result(
                &counts_name,
                counts_check(spec, &renderer, &loaded, authored),
            );
            if let Some(extra_name) = extra_name {
                let result = match spec.extra {
                    Extra::Instancing => instancing_check(&mut renderer).await,
                    Extra::NaniteStreaming => nanite_check(&mut renderer).await,
                    Extra::LodTriDrop => lod_tri_drop_check(&mut renderer).await,
                    Extra::None => unreachable!(),
                };
                report.emit_result(&extra_name, result);
            }
            destroy_renderer(renderer);
        }
        Err(err) => {
            report.emit(&load_name, false, &format!("{err:#}"));
            report.emit(&counts_name, false, "skipped — load failed");
            if let Some(extra_name) = extra_name {
                report.emit(&extra_name, false, "skipped — load failed");
            }
        }
    }
}

/// Cold-load one bundle into a fresh renderer via the player path, then drive
/// three sanity frames (a load that can't render is a failed load).
async fn load_scene(
    spec: &SceneSpec,
    origin: &str,
) -> Result<(AwsmRenderer, LoadedScene, usize, f64)> {
    let bundle_base = format!("{origin}/{}/bundle", spec.name);
    let scene = fetch_scene(&bundle_base).await?;
    let authored = count_authored_nodes(&scene.nodes);
    let (mut renderer, _canvas) = create_renderer((spec.features)()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
    let t0 = now_ms();
    let loaded = load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    let load_ms = now_ms() - t0;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    run_frames(&mut renderer, center, radius, 3, |_| {
        orbit_eye(center, radius, 2.2, 0.8)
    })
    .await?;
    Ok((renderer, loaded, authored, load_ms))
}

/// Check 2 — mesh + node counts are >0 and match rough expectations (the
/// authored count parsed from the bundle's `scene.toml` bounds them above).
fn counts_check(
    spec: &SceneSpec,
    renderer: &AwsmRenderer,
    loaded: &LoadedScene,
    authored: usize,
) -> Result<String> {
    let nodes = loaded.nodes.len();
    let meshes = renderer.meshes.len();
    let tris = renderer.meshes.visible_triangle_count();
    let (pool_textures, cubemaps, _samplers) = renderer.textures.resource_counts();
    let detail = format!(
        "nodes={nodes} (authored={authored}, expected ≥{}), renderer meshes={meshes}, visible_tris={tris}, pool_textures={pool_textures} (expected ≥{}), cubemaps={cubemaps}",
        spec.min_nodes, spec.expected_min_textures
    );
    if nodes == 0 || nodes < spec.min_nodes {
        return Err(anyhow!("node count out of range — {detail}"));
    }
    if nodes > authored {
        return Err(anyhow!(
            "materialized more static nodes than authored — {detail}"
        ));
    }
    if spec.expect_meshes && meshes == 0 {
        return Err(anyhow!("no renderer meshes — {detail}"));
    }
    // Texture-binding lock: a scene that authors textures must materialize them
    // in the GPU pool. A silent drop (sprite/decal/particle bug class) leaves
    // the pool short of what the bundle declares.
    if pool_textures < spec.expected_min_textures {
        return Err(anyhow!(
            "texture pool under-bound — a declared texture was silently dropped — {detail}"
        ));
    }
    Ok(detail)
}

/// Check 3 — instancing-stress: steady-state frame time under budget across 60
/// frames, while the renderer-side mesh count stays tiny (thousands of
/// instances ride ONE instanced mesh row, not N mesh records).
async fn instancing_check(renderer: &mut AwsmRenderer) -> Result<String> {
    let meshes = renderer.meshes.len();
    let (center, radius) = scene_bounds(renderer);
    // 10 warmup + 60 measured frames, slow orbit to keep culling/LOD honest.
    let stamps = run_frames(renderer, center, radius, 70, |i| {
        orbit_eye(center, radius, 2.0, 0.8 + i as f32 * 0.01)
    })
    .await?;
    let deltas: Vec<f64> = stamps.windows(2).map(|w| w[1] - w[0]).collect();
    let measured = &deltas[10..];
    let avg = measured.iter().sum::<f64>() / measured.len() as f64;
    let max = measured.iter().cloned().fold(0.0, f64::max);
    let detail = format!(
        "steady-state avg {avg:.2}ms (max {max:.2}ms) over {} frames (budget {INSTANCING_FRAME_BUDGET_MS}ms); renderer meshes={meshes} (max {INSTANCING_MAX_MESHES})",
        measured.len()
    );
    if avg >= INSTANCING_FRAME_BUDGET_MS {
        return Err(anyhow!("frame budget blown — {detail}"));
    }
    if meshes >= INSTANCING_MAX_MESHES {
        return Err(anyhow!("instances materialized as mesh records — {detail}"));
    }
    Ok(detail)
}

/// Check 4 — lod-nanite under the streaming budget. The editor's `?stream` /
/// `?streambudget=N` flags are host-side sugar over
/// `RendererFeatures::cluster_streaming{,_budget}` (the loader's budget hook);
/// this harness reads the same flags and feeds the hook directly, so the
/// player path is exercised with or without them.
async fn nanite_check(renderer: &mut AwsmRenderer) -> Result<String> {
    let (center, radius) = scene_bounds(renderer);
    // Orbit in and out so the cluster cut re-selects across distances.
    let stamps = run_frames(renderer, center, radius, 30, |i| {
        let t = i as f32 / 30.0;
        orbit_eye(center, radius, 1.3 + 2.0 * t, 0.6 + t * 1.5)
    })
    .await?;
    let budget = match nanite_budget() {
        Some(n) => format!("{n} tris (?streambudget)"),
        None if url_has_flag("stream") => "loader default (?stream)".to_string(),
        None => "loader default".to_string(),
    };
    if renderer.meshes.is_empty() {
        return Err(anyhow!("no meshes after nanite load"));
    }
    Ok(format!(
        "cluster cut renders under streaming residency; budget={budget}; {} frames rendered; budget hook=RendererFeatures::cluster_streaming_budget",
        stamps.len() - 1
    ))
}

/// Check 7 — lod-classic: rendered/visible triangle count drops between a near
/// and a far camera (the same `visible_triangle_count` the editor status bar
/// reads via memory_stats).
/// "Near" means near the LOD'd OBJECT, not the scene: selection projects the
/// chain's object-space bake error by distance to the base mesh, and the
/// scene's bounds are floor-dominated (14×14 plane), so a whole-scene framing
/// sits past EVERY switch distance — near and far then select the same
/// (coarsest) level and the count never moves (this check's original
/// false-FAIL: 14,222 = sphere 12,288 + plane 2 + helmet LOD3 1,932 at both
/// 1.2× and 400× scene radius). So the camera frames the chain's base-mesh
/// world AABB (`renderer.lod` is the registry `update_lod_selection` walks) at
/// 2× its radius, then steps out until a coarser level engages; the assert is
/// on the selection reroute (level index rises) AND the triangle drop.
///
/// Calibration note (RESOLVED): the bake's raw QEM-sqrt errors are ≈RMS
/// deviation and so small (helmet: 4e-4..4.6e-3 object units, radius 1.27)
/// that projecting them directly put the level-1/2 switches (~0.3u/1.0u)
/// INSIDE the mesh — LOD0/1 could never display from an exterior camera.
/// Selection now multiplies the baked error by
/// `AwsmRenderer::LOD_ERROR_CONSERVATISM` (16.0), putting the helmet switches
/// at ~4.6u/16u/53u ≈ 3.6/12.6/42 radii — the inspect-range camera below sees
/// the base mesh.
async fn lod_tri_drop_check(renderer: &mut AwsmRenderer) -> Result<String> {
    // The first registered chain = the LOD'd mesh under test.
    let Some((base_key, errors)) = renderer
        .lod
        .iter_mut()
        .map(|(k, c)| (k, c.levels.iter().map(|l| l.error).collect::<Vec<_>>()))
        .next()
    else {
        return Err(anyhow!(
            "no discrete LOD chain registered after load (renderer.lod empty)"
        ));
    };
    let aabb = renderer
        .meshes
        .get(base_key)
        .map_err(|e| anyhow!("LOD base mesh lookup: {e}"))?
        .world_aabb
        .clone()
        .ok_or_else(|| anyhow!("LOD base mesh has no world AABB"))?;
    let center = (aabb.min + aabb.max) * 0.5;
    let radius = ((aabb.max - aabb.min).length() * 0.5).max(0.1);
    let level = |renderer: &AwsmRenderer| {
        renderer
            .lod
            .get(base_key)
            .map(|c| c.current_level)
            .unwrap_or(0)
    };

    // Near: inspect-the-object framing at 1.2× its radius — with the
    // calibrated selection (LOD_ERROR_CONSERVATISM) this sits well inside the
    // level-1 switch (~3.6× radius for the helmet bake), so the BASE mesh
    // draws here; 10 frames to settle.
    run_frames(renderer, center, radius, 10, |_| {
        orbit_eye(center, radius, 1.2, 0.8)
    })
    .await?;
    let near_tris = renderer.meshes.visible_triangle_count();
    let near_level = level(renderer);

    // Far: step out (same view direction) until a coarser level engages.
    let mut far_tris = near_tris;
    let mut far_level = near_level;
    let mut used_factor = 0.0f32;
    for factor in [8.0f32, 20.0, 60.0, 200.0] {
        run_frames(renderer, center, radius, 10, move |_| {
            orbit_eye(center, radius, factor, 0.8)
        })
        .await?;
        far_tris = renderer.meshes.visible_triangle_count();
        far_level = level(renderer);
        used_factor = factor;
        if far_level > near_level {
            break;
        }
    }
    let detail = format!(
        "level {near_level}→{far_level} of {} (chain errors {errors:?}), visible_tris near={near_tris} far={far_tris} (far at {used_factor}× object radius {radius:.2})",
        errors.len()
    );
    if near_tris == 0 {
        return Err(anyhow!("near camera submitted zero triangles — {detail}"));
    }
    if far_level <= near_level {
        return Err(anyhow!("selection never picked a coarser level — {detail}"));
    }
    if far_tris >= near_tris {
        return Err(anyhow!(
            "level rerouted but triangle count did not drop — {detail}"
        ));
    }
    Ok(detail)
}

/// Check 5 — prefab-churn: spawn/despawn a duplicated subtree ×N via the
/// scene-loader clone primitives (`PrefabTemplate::instantiate` /
/// `PrefabInstance::teardown`), asserting object counts return to baseline and
/// geometry uploads stay shared (resource count flat while instances live).
/// Falls back to load/unload ×5 of the whole bundle if the scene exposes no
/// prefab template — unless `require_skinned` is set, in which case a missing
/// template (or a template with no cloned skeleton) is a FAIL: the skinned
/// variant exists precisely to lock the per-instance joint-transform lifecycle.
async fn prefab_churn(origin: &str, scene_name: &str, require_skinned: bool) -> Result<String> {
    let bundle_base = format!("{origin}/{scene_name}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);

    let empty = counts(&renderer);
    let loaded = load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    run_frames(&mut renderer, center, radius, 3, |_| {
        orbit_eye(center, radius, 2.2, 0.8)
    })
    .await?;

    let result = if let Some((root, template)) = loaded.prefabs.iter().next() {
        let baseline = counts(&renderer);
        for i in 0..PREFAB_CHURN_CYCLES {
            let instance = template.instantiate(
                &mut renderer,
                Trs {
                    translation: [1.5 * (i % 5) as f32, 0.0, 1.5 * (i / 5) as f32],
                    ..Trs::IDENTITY
                },
            )?;
            if require_skinned && instance.skin_joints.is_empty() {
                return Err(anyhow!(
                    "prefab template {root:?} in {scene_name} is not skinned (no cloned joints) — the skinned churn check is not exercising the joint lifecycle"
                ));
            }
            // Render one frame with the instance live, and assert the clone
            // shared the template's geometry (no new uploads).
            run_frames(&mut renderer, center, radius, 1, |_| {
                orbit_eye(center, radius, 2.2, 0.8)
            })
            .await?;
            let live = counts(&renderer);
            if live.mesh_resources != baseline.mesh_resources
                || live.geometry_bytes != baseline.geometry_bytes
            {
                return Err(anyhow!(
                    "clone re-uploaded geometry on cycle {i}: resources {}→{}, bytes {}→{}",
                    baseline.mesh_resources,
                    live.mesh_resources,
                    baseline.geometry_bytes,
                    live.geometry_bytes
                ));
            }
            instance.teardown(&mut renderer);
        }
        let after = counts(&renderer);
        if after != baseline {
            return Err(anyhow!(
                "counts leaked across {PREFAB_CHURN_CYCLES} spawn/despawn cycles: {baseline:?} → {after:?}"
            ));
        }
        Ok(format!(
            "prefab root {root:?}: {PREFAB_CHURN_CYCLES} instantiate/teardown cycles, counts flat (meshes={}, transforms={}, geometry resources={}, bytes={})",
            baseline.meshes, baseline.transforms, baseline.mesh_resources, baseline.geometry_bytes
        ))
    } else if require_skinned {
        Err(anyhow!(
            "{scene_name} exposes no prefab template — mark one duplicate prefab=true in its author.js and regenerate the bundle"
        ))
    } else {
        // No clone surface on this bundle — fall back to whole-bundle
        // load/unload cycles and assert everything returns to the empty
        // baseline (no leak).
        loaded.teardown(&mut renderer);
        for i in 0..LOAD_UNLOAD_CYCLES {
            let reloaded = load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
            renderer.update_transforms();
            run_frames(&mut renderer, center, radius, 1, |_| {
                orbit_eye(center, radius, 2.2, 0.8)
            })
            .await?;
            reloaded.teardown(&mut renderer);
            let after = counts(&renderer);
            if after.meshes != empty.meshes || after.transforms != empty.transforms {
                return Err(anyhow!(
                    "load/unload cycle {i} leaked: {empty:?} → {after:?}"
                ));
            }
        }
        Ok(format!(
            "no prefab template in bundle — {LOAD_UNLOAD_CYCLES} load/unload cycles returned to baseline (meshes={}, transforms={})",
            empty.meshes, empty.transforms
        ))
    };
    destroy_renderer(renderer);
    result
}

/// The material-pass pipelines the live scene dispatches, as pool keys: the
/// classify pipeline, the MSAA final blend, and one shading kernel per bucket
/// a live material routes to (plus the SKYBOX bucket at index 0).
#[derive(Clone, PartialEq, Debug)]
struct MaterialPipelines {
    buckets: usize,
    classify: Option<PoolKey>,
    final_blend: Option<PoolKey>,
    /// `(bucket index, kernel)` for every USED bucket; `None` = not installed.
    kernels: Vec<(usize, Option<PoolKey>)>,
    /// Bucket indices of FIRST-PARTY buckets no material resolves to that hold
    /// a kernel anyway. Must be empty after a cold load: nothing shades
    /// through them, so compiling their kernels is pure load time.
    idle_first_party_kernels: Vec<usize>,
}

/// A compute pipeline's handle in the renderer's shared pool.
type PoolKey = awsm_renderer::pipelines::compute_pipeline::ComputePipelineKey;

fn material_pipelines(renderer: &AwsmRenderer) -> MaterialPipelines {
    let aa = &renderer.anti_aliasing;
    let msaa = aa.msaa_sample_count;
    let entries = renderer.dynamic_materials.bucket_entries_cached();
    let classify = renderer
        .render_passes
        .material_classify
        .pipeline_cache
        .borrow()
        .get(&(renderer.dynamic_materials.dispatch_hash_cached(), msaa))
        .copied();
    let opaque = &renderer.render_passes.material_opaque;
    // Shader ids opaque-routed materials currently resolve to.
    let used: std::collections::HashSet<_> = renderer
        .materials
        .keys()
        .filter(|key| !renderer.materials.is_transparency_pass(*key))
        .map(|key| renderer.materials.shader_id(key))
        .collect();
    let kernel_of = |entry: &awsm_renderer::dynamic_materials::BucketEntry| {
        if msaa.is_some() {
            opaque
                .edge_pipelines
                .get_shade_pipeline_key(aa, entry.shader_id)
        } else {
            opaque
                .pipelines
                .get_compute_pipeline_key(aa, entry.shader_id)
        }
    };
    let kernels = entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| *index == 0 || used.contains(&entry.shader_id))
        .map(|(index, entry)| (index, kernel_of(entry)))
        .collect();
    // A registered custom material always compiles (that is how its WGSL
    // errors surface before it is assigned), so only first-party buckets count.
    let idle_first_party_kernels = entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            *index != 0
                && !used.contains(&entry.shader_id)
                && renderer.dynamic_materials.get(entry.shader_id).is_none()
                && kernel_of(entry).is_some()
        })
        .map(|(index, _)| index)
        .collect();
    MaterialPipelines {
        buckets: entries.len(),
        classify,
        final_blend: if msaa.is_some() {
            opaque.edge_pipelines.final_blend_pipeline_key
        } else {
            None
        },
        kernels,
        idle_first_party_kernels,
    }
}

/// Every pipeline in the snapshot is installed AND compiled (a reserved pool
/// slot does not count).
fn material_pipelines_missing(renderer: &AwsmRenderer, p: &MaterialPipelines) -> Vec<String> {
    let compiled =
        |key: Option<PoolKey>| key.is_some_and(|k| renderer.pipelines.compute.get(k).is_ok());
    let mut missing = Vec::new();
    if !compiled(p.classify) {
        missing.push("classify".to_string());
    }
    if renderer.anti_aliasing.msaa_sample_count.is_some() && !compiled(p.final_blend) {
        missing.push("final_blend".to_string());
    }
    for (index, key) in &p.kernels {
        if !compiled(*key) {
            missing.push(format!("kernel[bucket {index}]"));
        }
    }
    missing
}

/// Checks 8 + 9 for one scene.
///
/// **8 `pipelines-ready`** — after the load's single `commit_load`, with no
/// further commit and before any frame, the classify pipeline, the final
/// blend and the kernel of every used bucket are installed — and NO kernel
/// exists for a first-party bucket nothing shades through (the canonical PBR
/// bucket, an unused Toon / FlipBook one). Locks the bug
/// where a classify compile kicked before the commit (an SSR-on scene's
/// `set_post_processing`) was dropped as stale by the commit's own layout
/// reset and never relaunched, so the scene drew nothing shaded until some
/// later commit happened to recompile it.
///
/// **9 `config-ensure-keeps-kernels`** — a standalone
/// `ensure_config_pipelines()` on a committed scene (what the editor's
/// shadow-denoise toggle does) leaves those pipelines untouched. Locks the bug
/// where it re-installed first-party kernels compiled for the FIRST-PARTY-ONLY
/// bucket layout over the live ones, so on a scene with more buckets the sky /
/// canonical buckets read the classify tile lists at the wrong offsets.
async fn pipeline_invariants(
    name: &str,
    features: fn() -> RendererFeatures,
    origin: &str,
    report: &mut Report,
    msaa: bool,
) {
    let suffix = if msaa { "" } else { ":no-msaa" };
    let ready_name = format!("pipelines-ready:{name}{suffix}");
    let ensure_name = format!("config-ensure-keeps-kernels:{name}{suffix}");
    let loaded = async {
        let bundle_base = format!("{origin}/{name}/bundle");
        let scene = fetch_scene(&bundle_base).await?;
        let (mut renderer, _canvas) = create_renderer_with_msaa(features(), msaa).await?;
        let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
        load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
        anyhow::Ok(renderer)
    }
    .await;
    let mut renderer = match loaded {
        Ok(renderer) => renderer,
        Err(err) => {
            report.emit(&ready_name, false, &format!("load failed — {err:#}"));
            report.emit(&ensure_name, false, "skipped — load failed");
            return;
        }
    };

    // ── 8. straight after the one commit. ──
    let before = material_pipelines(&renderer);
    let first_party = awsm_renderer::dynamic_materials::first_party_bucket_entries().len();
    let missing = material_pipelines_missing(&renderer, &before);
    let detail = format!(
        "{} buckets ({first_party} first-party), {} used kernels, msaa={:?}",
        before.buckets,
        before.kernels.len(),
        renderer.anti_aliasing.msaa_sample_count
    );
    if before.buckets <= first_party {
        report.emit(
            &ready_name,
            false,
            &format!("scene no longer grows the bucket set, so it locks nothing — {detail}"),
        );
    } else if !before.idle_first_party_kernels.is_empty() {
        report.emit(
            &ready_name,
            false,
            &format!(
                "kernels compiled for first-party buckets no material uses: {:?} — {detail}",
                before.idle_first_party_kernels
            ),
        );
    } else if missing.is_empty() {
        report.emit(&ready_name, true, &detail);
    } else {
        report.emit(
            &ready_name,
            false,
            &format!("not installed after the commit: {missing:?} — {detail}"),
        );
    }

    // ── 9. a standalone config ensure must not disturb them. ──
    let result = async {
        // Settle first, so this check is independent of check 8: one more
        // commit installs anything the first one left out.
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("second commit_load: {e}"))?;
        let settled = material_pipelines(&renderer);
        let missing = material_pipelines_missing(&renderer, &settled);
        if !missing.is_empty() {
            return Err(anyhow!("still missing after a second commit: {missing:?}"));
        }
        renderer
            .ensure_config_pipelines()
            .await
            .map_err(|e| anyhow!("ensure_config_pipelines: {e}"))?;
        let after = material_pipelines(&renderer);
        if after != settled {
            let changed: Vec<usize> = settled
                .kernels
                .iter()
                .zip(&after.kernels)
                .filter(|(a, b)| a != b)
                .map(|(a, _)| a.0)
                .collect();
            return Err(anyhow!(
                "ensure_config_pipelines replaced live material pipelines: kernels of buckets {changed:?} changed (classify changed: {}, final_blend changed: {})",
                settled.classify != after.classify,
                settled.final_blend != after.final_blend
            ));
        }
        // And the scene still renders.
        renderer.update_transforms();
        let (center, radius) = scene_bounds(&renderer);
        run_frames(&mut renderer, center, radius, 2, |_| {
            orbit_eye(center, radius, 2.2, 0.8)
        })
        .await?;
        Ok(format!(
            "{} material pipelines unchanged across a standalone ensure_config_pipelines",
            settled.kernels.len() + 2
        ))
    }
    .await;
    report.emit_result(&ensure_name, result);
    destroy_renderer(renderer);
}

/// One simulated compile failure: which pipelines the driver "rejects" while
/// `scene` loads, and what the load must look like afterwards.
struct PostprocessFailure {
    name: &'static str,
    scene: &'static str,
    /// Matched against the label of a compute pipeline's shader module.
    reject: &'static str,
    /// How many matching compiles to reject (the first N).
    limit: u32,
    expect: FailureOutcome,
}

#[derive(Clone, Copy)]
enum FailureOutcome {
    /// The load succeeds with SSR off (its pass gone) and bloom untouched.
    SsrOff,
    /// The load succeeds with bloom off (its pass gone) and SSR untouched.
    BloomOff,
    /// The load succeeds with the volumetric atmosphere off (its pass gone).
    VolumetricsOff,
    /// The load succeeds on the post-processing config the renderer was built
    /// with (the harness builds with the default).
    BuiltConfig,
    /// The load fails: not a post-process pipeline.
    LoadFails,
}

const POSTPROCESS_FAILURES: &[PostprocessFailure] = &[
    PostprocessFailure {
        name: "ssr",
        scene: "ssr-arena",
        reject: "^SSR ",
        limit: u32::MAX,
        expect: FailureOutcome::SsrOff,
    },
    // The SSR composite is a render pipeline outside the pools; it belongs to
    // the SSR pass all the same.
    PostprocessFailure {
        name: "ssr-composite",
        scene: "ssr-arena",
        reject: "^SSR Composite shader$",
        limit: u32::MAX,
        expect: FailureOutcome::SsrOff,
    },
    PostprocessFailure {
        name: "bloom",
        scene: "ssr-arena",
        reject: "^Bloom ",
        limit: u32::MAX,
        expect: FailureOutcome::BloomOff,
    },
    PostprocessFailure {
        name: "volumetrics",
        scene: "volumetrics",
        reject: "^Volumetrics ",
        limit: u32::MAX,
        expect: FailureOutcome::VolumetricsOff,
    },
    // The effects pass's bloom-BLEND variant fails (with bloom on the pass
    // compiles two variants; the blend one has the larger shader and the
    // batch is issued largest first, so it is the first "Effects" compile).
    // Only bloom dispatches it, so that costs bloom and nothing else.
    PostprocessFailure {
        name: "effects-bloom-blend",
        scene: "ssr-arena",
        reject: "^Effects$",
        limit: 1,
        expect: FailureOutcome::BloomOff,
    },
    // The effects pass's plain variant for the scene's config fails (no bloom
    // here, so it is the only one); the built config's variant, compiled next
    // as the fallback, does not.
    PostprocessFailure {
        name: "effects",
        scene: "volumetrics",
        reject: "^Effects$",
        limit: 1,
        expect: FailureOutcome::BuiltConfig,
    },
    // The control: a pipeline from the same reserved batch that is NOT
    // post-processing (a frame cannot be drawn without it) is still an error.
    PostprocessFailure {
        name: "material-prep",
        scene: "ssr-arena",
        reject: "^Material Prep$",
        limit: u32::MAX,
        expect: FailureOutcome::LoadFails,
    },
];

/// Makes `createComputePipelineAsync` / `createRenderPipelineAsync` reject the
/// first `limit` pipelines whose shader-module label matches `pattern`, the
/// way a driver that cannot build them would. Returns the (live) list of
/// labels it rejected. Undo with [`restore_compute_pipeline_compiles`].
fn reject_compute_pipeline_compiles(pattern: &str, limit: u32) -> Result<js_sys::Array> {
    let install = js_sys::Function::new_with_args(
        "pattern, limit",
        "const proto = GPUDevice.prototype;
         const re = new RegExp(pattern);
         const rejected = [];
         for (const name of ['createComputePipelineAsync', 'createRenderPipelineAsync']) {
           const saved = '__playerTests_' + name;
           if (!proto[saved]) proto[saved] = proto[name];
           const original = proto[saved];
           proto[name] = function (descriptor) {
             const stage = descriptor && (descriptor.compute || descriptor.vertex);
             const label = (stage && stage.module && stage.module.label) || '';
             if (rejected.length < limit && re.test(label)) {
               rejected.push(label);
               return Promise.reject(new GPUPipelineError(
                 'simulated compile failure: ' + label, { reason: 'internal' }));
             }
             return original.call(this, descriptor);
           };
         }
         return rejected;",
    );
    install
        .call2(
            &wasm_bindgen::JsValue::NULL,
            &pattern.into(),
            &f64::from(limit).into(),
        )
        // The hook's own array, not a copy: it fills as compiles are rejected.
        .map(wasm_bindgen::JsCast::unchecked_into::<js_sys::Array>)
        .map_err(|e| anyhow!("install compile-failure hook: {e:?}"))
}

/// Undoes every device hook this file installs.
fn restore_compute_pipeline_compiles() {
    let restore = js_sys::Function::new_no_args(
        "const proto = GPUDevice.prototype;
         for (const name of ['createComputePipelineAsync', 'createRenderPipelineAsync', 'createShaderModule']) {
           const saved = '__playerTests_' + name;
           if (proto[saved]) proto[name] = proto[saved];
         }",
    );
    let _ = restore.call0(&wasm_bindgen::JsValue::NULL);
}

/// Records every shader module and pipeline the device is asked for (label +
/// `performance.now()`), and holds back the RESOLUTION of pipelines whose
/// shader-module label matches `slow` by `delay_ms` — a compile that takes
/// that long. The pipeline is still issued at once. Undo with
/// [`restore_compute_pipeline_compiles`].
struct CompileTrace(wasm_bindgen::JsValue);

impl CompileTrace {
    fn install(slow: &str, delay_ms: u32) -> Result<Self> {
        let install = js_sys::Function::new_with_args(
            "slow, delayMs",
            "const proto = GPUDevice.prototype;
             const re = new RegExp(slow);
             const trace = { pipelines: [], modules: [] };
             for (const name of ['createComputePipelineAsync', 'createRenderPipelineAsync']) {
               const saved = '__playerTests_' + name;
               if (!proto[saved]) proto[saved] = proto[name];
               const original = proto[saved];
               proto[name] = function (descriptor) {
                 const stage = descriptor && (descriptor.compute || descriptor.vertex);
                 const label = (stage && stage.module && stage.module.label) || '';
                 trace.pipelines.push({ label, t: performance.now() });
                 const compile = original.call(this, descriptor);
                 if (delayMs > 0 && re.test(label)) {
                   return new Promise((resolve, reject) =>
                     setTimeout(() => compile.then(resolve, reject), delayMs));
                 }
                 return compile;
               };
             }
             const saved = '__playerTests_createShaderModule';
             if (!proto[saved]) proto[saved] = proto.createShaderModule;
             const original = proto[saved];
             proto.createShaderModule = function (descriptor) {
               trace.modules.push({ label: (descriptor && descriptor.label) || '', t: performance.now() });
               return original.call(this, descriptor);
             };
             return trace;",
        );
        install
            .call2(
                &wasm_bindgen::JsValue::NULL,
                &slow.into(),
                &f64::from(delay_ms).into(),
            )
            .map(Self)
            .map_err(|e| anyhow!("install compile trace: {e:?}"))
    }

    /// When the first `kind` (`"pipelines"` / `"modules"`) whose label matches
    /// `pattern` was asked for, in `performance.now()` ms.
    fn first(&self, kind: &str, pattern: &str) -> Option<f64> {
        let find = js_sys::Function::new_with_args(
            "trace, kind, pattern",
            "const re = new RegExp(pattern);
             const hit = trace[kind].find((entry) => re.test(entry.label));
             return hit ? hit.t : -1;",
        );
        find.call3(
            &wasm_bindgen::JsValue::NULL,
            &self.0,
            &kind.into(),
            &pattern.into(),
        )
        .ok()
        .and_then(|t| t.as_f64())
        .filter(|t| *t >= 0.0)
    }

    /// Every `kind` label recorded so far, sorted.
    fn labels(&self, kind: &str) -> Vec<String> {
        let labels = js_sys::Function::new_with_args(
            "trace, kind",
            "return trace[kind].map((entry) => entry.label).sort();",
        );
        labels
            .call2(&wasm_bindgen::JsValue::NULL, &self.0, &kind.into())
            .map(|labels| {
                js_sys::Array::from(&labels)
                    .iter()
                    .filter_map(|label| label.as_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// How many `kind` entries match `pattern`.
    fn count(&self, kind: &str, pattern: &str) -> usize {
        let count = js_sys::Function::new_with_args(
            "trace, kind, pattern",
            "const re = new RegExp(pattern);
             return trace[kind].filter((entry) => re.test(entry.label)).length;",
        );
        count
            .call3(
                &wasm_bindgen::JsValue::NULL,
                &self.0,
                &kind.into(),
                &pattern.into(),
            )
            .ok()
            .and_then(|n| n.as_f64())
            .unwrap_or(0.0) as usize
    }
}

/// How long the batch checks make one pipeline "take", and how soon the thing
/// that must NOT wait for it has to have happened. Far apart on purpose.
const SLOW_COMPILE_MS: u32 = 1500;
const NOT_WAITING_MS: f64 = 700.0;

/// Check 16 — `nothing-awaited-ahead-of-the-batch`. A cold load compiles as
/// one batch, issued as early as possible; a pipeline that is created and
/// AWAITED on its own before that batch delays everything behind it by its
/// whole compile. Four pipelines used to be: the two blit pipelines (awaited
/// in `build()` before the boot shader modules were even created), the SSR
/// composite (awaited in `set_post_processing`), the default BRDF LUT (awaited
/// at the top of the commit), and the sRGB / mipmap upload helpers (first
/// created, and awaited, by the upload that needs them).
///
/// Each case makes one of them take [`SLOW_COMPILE_MS`] and checks that the
/// step after it did not wait.
async fn nothing_awaited_ahead_of_the_batch(case: &str) -> Result<String> {
    let outcome = async {
        match case {
            // build(): the boot shader modules are created while the blit
            // pipelines compile, not after.
            "blit" => {
                let trace = CompileTrace::install("^Blit shader$", SLOW_COMPILE_MS)?;
                let start = now_ms();
                let (renderer, _canvas) = create_renderer(base_features()).await?;
                let built = now_ms() - start;
                let modules = trace.first("modules", "^Geometry$").map(|t| t - start);
                destroy_renderer(renderer);
                let modules = modules.ok_or_else(|| anyhow!("no Geometry module was created"))?;
                if modules > NOT_WAITING_MS {
                    return Err(anyhow!(
                        "the boot shader modules were created {modules:.0}ms into build(), after the {SLOW_COMPILE_MS}ms blit compile — build() waited for it first"
                    ));
                }
                Ok(format!(
                    "boot shader modules created {modules:.0}ms into a build() whose blit compile took {SLOW_COMPILE_MS}ms (build returned at {built:.0}ms)"
                ))
            }
            // set_post_processing before the commit returns without the
            // composite; the commit collects it.
            "ssr-composite" => {
                let (mut renderer, _canvas) = create_renderer(base_features()).await?;
                let trace = CompileTrace::install("^SSR Composite shader$", SLOW_COMPILE_MS)?;
                let mut post_processing = renderer.post_processing.clone();
                post_processing.ssr.enabled = true;
                let start = now_ms();
                let set = renderer.set_post_processing(post_processing).await;
                let setter = now_ms() - start;
                let commit = renderer.commit_load(|_| {}).await;
                let committed = now_ms() - start;
                let issued = trace.count("pipelines", "^SSR Composite shader$");
                let ssr_on = renderer.post_processing.ssr.enabled
                    && renderer.render_passes.ssr.is_some();
                let frames = run_frames(&mut renderer, glam::Vec3::ZERO, 4.0, 2, |_| {
                    glam::Vec3::new(0.0, 2.0, 6.0)
                })
                .await;
                destroy_renderer(renderer);
                set.map_err(|e| anyhow!("set_post_processing: {e}"))?;
                commit.map_err(|e| anyhow!("commit_load: {e}"))?;
                frames?;
                if issued == 0 {
                    return Err(anyhow!("no SSR composite pipeline was created"));
                }
                if setter > NOT_WAITING_MS {
                    return Err(anyhow!(
                        "set_post_processing before the commit took {setter:.0}ms — it waited for the {SLOW_COMPILE_MS}ms composite compile"
                    ));
                }
                if !ssr_on || committed < f64::from(SLOW_COMPILE_MS) * 0.9 {
                    return Err(anyhow!(
                        "the commit did not collect the composite: returned at {committed:.0}ms, SSR on with a pass = {ssr_on}"
                    ));
                }
                Ok(format!(
                    "set_post_processing returned in {setter:.0}ms with the composite still compiling; the commit collected it ({committed:.0}ms)"
                ))
            }
            // commit_load: the batch is issued while the default LUT's
            // pipeline compiles.
            "brdf-lut" => {
                let (mut renderer, _canvas) = create_renderer(base_features()).await?;
                let trace = CompileTrace::install("^BRDF Lut Shader$", SLOW_COMPILE_MS)?;
                let start = now_ms();
                let commit = renderer.commit_load(|_| {}).await;
                let committed = now_ms() - start;
                let batch = trace.first("pipelines", "^Geometry$").map(|t| t - start);
                let lut = trace.count("pipelines", "^BRDF Lut Shader$");
                destroy_renderer(renderer);
                commit.map_err(|e| anyhow!("commit_load: {e}"))?;
                let batch = batch.ok_or_else(|| anyhow!("the commit issued no Geometry pipeline"))?;
                if lut == 0 {
                    return Err(anyhow!("no BRDF LUT pipeline was created"));
                }
                if batch > NOT_WAITING_MS {
                    return Err(anyhow!(
                        "the commit issued its batch {batch:.0}ms in — after the {SLOW_COMPILE_MS}ms BRDF LUT compile, which it waited for first"
                    ));
                }
                if committed < f64::from(SLOW_COMPILE_MS) * 0.9 {
                    return Err(anyhow!(
                        "the commit returned at {committed:.0}ms without waiting for the LUT it started"
                    ));
                }
                Ok(format!(
                    "batch issued {batch:.0}ms into a commit whose BRDF LUT compile took {SLOW_COMPILE_MS}ms (commit returned at {committed:.0}ms)"
                ))
            }
            // The upload helpers start compiling when an image arrives, and
            // the plain-RGBA ones inside a cold load's batch regardless.
            "upload-helpers" => {
                use awsm_renderer::core::texture::mipmap::MipmapTextureKind;
                use awsm_renderer::core::texture::texture_pool::TextureColorInfo;
                const HELPERS: &str = "^(sRGB Conversion|Mipmap) Shader$";

                let (mut renderer, _canvas) = create_renderer(base_features()).await?;
                let trace = CompileTrace::install("^$", 0)?;
                let sampler = renderer
                    .textures
                    .get_sampler_key(&renderer.gpu, Default::default())
                    .map_err(|e| anyhow!("sampler: {e}"))?;
                // Rgba16float-free: the raw path is 8-bit RGBA, 64² so it has mips.
                let pixels = vec![200u8; 64 * 64 * 4];
                renderer
                    .textures
                    .add_image_rgba_raw(
                        &pixels,
                        64,
                        64,
                        sampler,
                        TextureColorInfo {
                            mipmap_kind: MipmapTextureKind::Albedo,
                            srgb_to_linear: true,
                            premultiplied_alpha: None,
                        },
                    )
                    .map_err(|e| anyhow!("add_image_rgba_raw: {e}"))?;
                // Two frames for the background tasks to reach the device; no
                // commit, no upload.
                crate::harness::next_frame().await;
                crate::harness::next_frame().await;
                let on_add = trace.count("pipelines", HELPERS);
                destroy_renderer(renderer);

                // And a load that adds no image at all.
                let (mut renderer, _canvas) = create_renderer(base_features()).await?;
                let commit = renderer.commit_load(|_| {}).await;
                let in_batch = trace.count("pipelines", HELPERS) - on_add;
                destroy_renderer(renderer);
                commit.map_err(|e| anyhow!("commit_load: {e}"))?;
                if on_add < 2 {
                    return Err(anyhow!(
                        "an sRGB image with mips was added and {on_add} upload-helper pipelines were started (expected the sRGB conversion and a mipmap one) — they wait for the upload"
                    ));
                }
                if in_batch < 3 {
                    return Err(anyhow!(
                        "a cold commit started {in_batch} plain-RGBA upload-helper pipelines (expected 3)"
                    ));
                }
                Ok(format!(
                    "{on_add} helper pipelines started when the image was added, {in_batch} more inside a cold commit's batch"
                ))
            }
            other => Err(anyhow!("unknown case {other}")),
        }
    }
    .await;
    restore_compute_pipeline_compiles();
    outcome
}

/// Check 13 — `postprocess-compile-failure`. A post-process pass whose
/// pipeline the driver rejects (an odd device) must cost the scene that
/// effect, not the load: the effect is turned off with a warning and
/// everything else loads and renders.
///
/// Everything a scene sets up before its commit only RESERVES pipelines, so
/// the rejection arrives inside `commit_load`'s batch. Locks the regression
/// where it failed the whole commit — and with it the scene load — where the
/// same rejection used to be a warning from `set_post_processing`.
///
/// The last case is the control: a rejected pipeline that is not
/// post-processing is still an error.
async fn postprocess_compile_failure(case: &PostprocessFailure, origin: &str) -> Result<String> {
    use awsm_renderer::post_process::{AtmosphereMode, PostProcessing};

    let bundle_base = format!("{origin}/{}/bundle", case.scene);
    let scene = fetch_scene(&bundle_base).await?;
    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);

    // Only the scene load runs against the failing driver.
    let rejected = reject_compute_pipeline_compiles(case.reject, case.limit)?;
    let loaded = load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await;
    restore_compute_pipeline_compiles();
    let rejected = rejected.length();
    if rejected == 0 {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "no pipeline matched /{}/ — the check simulated nothing",
            case.reject
        ));
    }

    if let FailureOutcome::LoadFails = case.expect {
        destroy_renderer(renderer);
        return match loaded {
            Err(err) => Ok(format!(
                "{rejected} non-post-process compiles rejected: the load fails — {err:#}"
            )),
            Ok(_) => Err(anyhow!(
                "{rejected} non-post-process compiles rejected, yet the load reported success"
            )),
        };
    }
    if let Err(err) = loaded {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "{rejected} compiles rejected and the whole load failed — {err:#}"
        ));
    }

    let pp = &renderer.post_processing;
    let passes = &renderer.render_passes;
    let state = format!(
        "ssr={} (pass {}), bloom={} (pass {}), atmosphere={:?} (volumetrics pass {})",
        pp.ssr.enabled,
        passes.ssr.is_some(),
        pp.bloom,
        passes.bloom.is_some(),
        pp.atmosphere.mode,
        passes.volumetrics.is_some(),
    );
    let as_expected = match case.expect {
        FailureOutcome::SsrOff => {
            !pp.ssr.enabled && passes.ssr.is_none() && pp.bloom && passes.bloom.is_some()
        }
        FailureOutcome::BloomOff => {
            !pp.bloom && passes.bloom.is_none() && pp.ssr.enabled && passes.ssr.is_some()
        }
        FailureOutcome::VolumetricsOff => {
            pp.atmosphere.mode == AtmosphereMode::Off && passes.volumetrics.is_none()
        }
        FailureOutcome::BuiltConfig => *pp == PostProcessing::default(),
        FailureOutcome::LoadFails => unreachable!("handled above"),
    };
    if !as_expected {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "{rejected} compiles rejected; the load succeeded but left {state}"
        ));
    }
    // Everything else the scene needs is compiled…
    let missing = material_pipelines_missing(&renderer, &material_pipelines(&renderer));
    if !missing.is_empty() {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "{rejected} compiles rejected; material pipelines not installed after the load: {missing:?}"
        ));
    }
    // …and it renders, cleanly.
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    let device: wasm_bindgen::JsValue = renderer.gpu.device.clone().into();
    let call = |name: &str, args: &js_sys::Array| -> Result<wasm_bindgen::JsValue> {
        let f: js_sys::Function = js_sys::Reflect::get(&device, &name.into())
            .map_err(|e| anyhow!("device.{name}: {e:?}"))?
            .into();
        js_sys::Reflect::apply(&f, &device, args).map_err(|e| anyhow!("device.{name}(): {e:?}"))
    };
    call("pushErrorScope", &js_sys::Array::of1(&"validation".into()))?;
    run_frames(&mut renderer, center, radius, 8, |_| {
        orbit_eye(center, radius, 2.2, 0.8)
    })
    .await?;
    let error = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(call(
        "popErrorScope",
        &js_sys::Array::new(),
    )?))
    .await
    .map_err(|e| anyhow!("popErrorScope: {e:?}"))?;
    destroy_renderer(renderer);
    if !(error.is_null() || error.is_undefined()) {
        let message = js_sys::Reflect::get(&error, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| format!("{error:?}"));
        return Err(anyhow!(
            "{rejected} compiles rejected; the load succeeded ({state}) but rendering raised a GPU validation error: {message}"
        ));
    }
    Ok(format!(
        "{rejected} compiles rejected; loaded with {state}; 8 frames, no GPU validation error"
    ))
}

/// Check 19 — `ssr-composite-failure-survives-a-failed-commit`. The SSR
/// composite's compile is left running until the commit collects it. If the
/// driver rejects it AND that same commit fails for an unrelated reason (a
/// rejected pipeline outside post-processing is the commit's error), the
/// commit never gets to turn SSR off. The retry must still know the composite
/// failed.
///
/// Locks the bug where it did not: the composite reported its rejection once,
/// the retried commit saw nothing wrong and succeeded with SSR on, and the
/// composite — the pass's last step — silently never drew.
async fn ssr_composite_failure_survives_a_failed_commit(origin: &str) -> Result<String> {
    const SCENE: &str = "ssr-arena";
    let bundle_base = format!("{origin}/{SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);

    // The first commit meets a driver that rejects the composite and material
    // prep: the second makes it fail outright.
    let rejected =
        reject_compute_pipeline_compiles("^(Material Prep|SSR Composite shader)$", u32::MAX)?;
    let first = load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await;
    restore_compute_pipeline_compiles();
    let rejected: Vec<String> = rejected.iter().filter_map(|l| l.as_string()).collect();
    if !rejected.iter().any(|l| l == "SSR Composite shader")
        || !rejected.iter().any(|l| l == "Material Prep")
    {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "expected both a composite and a material-prep compile to be rejected, got {rejected:?}"
        ));
    }
    if first.is_ok() {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "the load succeeded although material prep was rejected — the check set nothing up"
        ));
    }

    // The driver is healthy again; the same commit is retried.
    let retry = renderer.commit_load(|_| {}).await;
    let ssr_enabled = renderer.post_processing.ssr.enabled;
    let ssr_pass = renderer.render_passes.ssr.is_some();
    let frames = match &retry {
        Ok(_) => {
            renderer.update_transforms();
            let (center, radius) = scene_bounds(&renderer);
            run_frames(&mut renderer, center, radius, 4, |_| {
                orbit_eye(center, radius, 2.2, 0.8)
            })
            .await
            .map(|_| ())
        }
        Err(_) => Ok(()),
    };
    destroy_renderer(renderer);
    retry.map_err(|e| anyhow!("the retried commit failed: {e}"))?;
    frames?;
    if ssr_enabled || ssr_pass {
        return Err(anyhow!(
            "the retried commit succeeded with ssr.enabled={ssr_enabled} and an SSR pass={ssr_pass}, although its composite was rejected — the reflection would never be composited"
        ));
    }
    Ok(
        "first commit failed on material prep with the composite rejected too; the retry committed with SSR off"
            .to_string(),
    )
}

/// Holds back the RESOLUTION of every pipeline whose shader-module label
/// matches a pattern until [`Self::release`] — a compile that is still
/// running for as long as the check wants — and counts the other pipelines
/// in flight. Undo with [`restore_compute_pipeline_compiles`].
struct CompileGate(wasm_bindgen::JsValue);

impl CompileGate {
    fn install(hold: &str) -> Result<Self> {
        let install = js_sys::Function::new_with_args(
            "hold",
            "const proto = GPUDevice.prototype;
             const re = new RegExp(hold);
             const gate = { held: [], heldCount: 0, inFlight: 0, kernels: 0 };
             for (const name of ['createComputePipelineAsync', 'createRenderPipelineAsync']) {
               const saved = '__playerTests_' + name;
               if (!proto[saved]) proto[saved] = proto[name];
               const original = proto[saved];
               proto[name] = function (descriptor) {
                 const stage = descriptor && (descriptor.compute || descriptor.vertex);
                 const label = (stage && stage.module && stage.module.label) || '';
                 const compile = original.call(this, descriptor);
                 if (re.test(label)) {
                   gate.heldCount++;
                   return new Promise((resolve, reject) =>
                     gate.held.push(() => compile.then(resolve, reject)));
                 }
                 if (/^Material Opaque/.test(label)) gate.kernels++;
                 gate.inFlight++;
                 const done = () => { gate.inFlight--; };
                 compile.then(done, done);
                 return compile;
               };
             }
             gate.release = () => { for (const settle of gate.held.splice(0)) settle(); };
             return gate;",
        );
        install
            .call1(&wasm_bindgen::JsValue::NULL, &hold.into())
            .map(Self)
            .map_err(|e| anyhow!("install compile gate: {e:?}"))
    }

    fn number(&self, field: &str) -> f64 {
        js_sys::Reflect::get(&self.0, &field.into())
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
    }

    /// Lets every held compile settle.
    fn release(&self) {
        if let Ok(release) = js_sys::Reflect::get(&self.0, &"release".into()) {
            let release: js_sys::Function = wasm_bindgen::JsCast::unchecked_into(release);
            let _ = release.call0(&self.0);
        }
    }
}

/// Resolves after `ms` milliseconds (a `setTimeout`).
async fn sleep_ms(ms: u32) {
    let timer = js_sys::Function::new_with_args(
        "ms",
        "return new Promise((resolve) => setTimeout(resolve, ms));",
    );
    if let Ok(promise) = timer.call1(&wasm_bindgen::JsValue::NULL, &f64::from(ms).into()) {
        let promise: js_sys::Promise = wasm_bindgen::JsCast::unchecked_into(promise);
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }
}

/// Check 22 — `ssr-composite-survives-a-cancelled-commit`. The SSR composite's
/// compile is left running when the pass is built and collected by the
/// commit. An app may drop the `commit_load` future while it waits there — a
/// load raced against a cancel, a route change. The compile is still good:
/// the next commit must collect it and keep SSR on.
///
/// Locks the regression where the commit took the pending compile out of the
/// pass before awaiting it, leaving "failed" behind; a commit dropped at that
/// point left the composite failed for good and the next one turned SSR off
/// over a pipeline the driver never rejected.
///
/// The check holds the composite's compile open, drives a load until every
/// other pipeline has settled (so the commit can only be waiting for the
/// composite), drops it, lets the compile finish and commits again.
async fn ssr_composite_survives_a_cancelled_commit(origin: &str) -> Result<String> {
    const SCENE: &str = "ssr-arena";
    /// The commit is parked on the composite once the kernels have been
    /// issued and nothing else has been in flight for this many 100 ms ticks.
    const QUIET_TICKS: u32 = 5;
    const DEADLINE_MS: f64 = 120_000.0;

    let bundle_base = format!("{origin}/{SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);

    let gate = CompileGate::install("^SSR Composite shader$")?;
    let started = now_ms();
    let cancelled = {
        let load = load_scene_for_player(&mut renderer, &scene, &assets, |_| {});
        futures::pin_mut!(load);
        let mut quiet = 0;
        loop {
            let tick = sleep_ms(100);
            futures::pin_mut!(tick);
            if let futures::future::Either::Left((finished, _)) =
                futures::future::select(load.as_mut(), tick).await
            {
                break Err(anyhow!(
                    "the load finished ({}) although the composite's compile was held back — the check set nothing up",
                    if finished.is_ok() { "ok" } else { "with an error" }
                ));
            }
            let parked = gate.number("heldCount") > 0.0
                && gate.number("kernels") > 0.0
                && gate.number("inFlight") == 0.0;
            quiet = if parked { quiet + 1 } else { 0 };
            if quiet >= QUIET_TICKS {
                break Ok(now_ms() - started);
            }
            if now_ms() - started > DEADLINE_MS {
                break Err(anyhow!(
                    "the load never came to rest on the held composite ({} held, {} kernels issued, {} in flight)",
                    gate.number("heldCount"),
                    gate.number("kernels"),
                    gate.number("inFlight")
                ));
            }
        }
        // `load` is dropped here: the commit is cancelled where it waits.
    };
    // The compile finishes after the commit that issued it is gone.
    gate.release();
    restore_compute_pipeline_compiles();
    let cancelled_after = match cancelled {
        Ok(ms) => ms,
        Err(e) => {
            destroy_renderer(renderer);
            return Err(e);
        }
    };

    let retry = renderer.commit_load(|_| {}).await;
    let ssr_enabled = renderer.post_processing.ssr.enabled;
    let ssr_pass = renderer.render_passes.ssr.is_some();
    let frames = match &retry {
        Ok(_) => {
            renderer.update_transforms();
            let (center, radius) = scene_bounds(&renderer);
            run_frames(&mut renderer, center, radius, 4, |_| {
                orbit_eye(center, radius, 2.2, 0.8)
            })
            .await
            .map(|_| ())
        }
        Err(_) => Ok(()),
    };
    destroy_renderer(renderer);
    retry.map_err(|e| anyhow!("the commit after the cancelled one failed: {e}"))?;
    frames?;
    if !ssr_enabled || !ssr_pass {
        return Err(anyhow!(
            "the commit after a cancelled one left ssr.enabled={ssr_enabled}, SSR pass={ssr_pass}: a composite that was only still compiling was treated as rejected"
        ));
    }
    Ok(format!(
        "commit dropped {cancelled_after:.0} ms in, waiting for the composite; the next commit collected it and kept SSR on"
    ))
}

/// Check 14 — `prep-compile-failure-keeps-rendering`. A config change that
/// re-keys the material-prep pipelines (here the SSCS step count) is compiled
/// by the next `commit_load`. On a scene that is already on screen, a compile
/// the driver rejects must leave the pass on the pipelines it was rendering
/// with: the commit reports the error and the frames go on.
///
/// Locks the regression where the new, uncompiled keys were installed before
/// the compile: after a failure the pass held keys with no pipeline behind
/// them, and every frame from then on failed.
async fn prep_compile_failure_keeps_rendering(origin: &str) -> Result<String> {
    let bundle_base = format!("{origin}/{PICK_SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
    load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    let eye = orbit_eye(center, radius, 2.2, 0.8);
    run_frames(&mut renderer, center, radius, 3, |_| eye).await?;

    // Re-key the prep megashader, then commit against a driver that rejects it.
    let mut shadows = renderer.shadows_config().clone();
    shadows.sscs_step_count += 1;
    renderer.set_shadows_config(shadows);
    let rejected = reject_compute_pipeline_compiles("^Material Prep$", u32::MAX)?;
    let commit = renderer.commit_load(|_| {}).await;
    restore_compute_pipeline_compiles();
    let rejected = rejected.length();
    if rejected == 0 {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "the SSCS change compiled no material-prep pipeline — the check simulated nothing"
        ));
    }
    let Err(commit_err) = commit else {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "{rejected} material-prep compiles rejected, yet commit_load reported success"
        ));
    };

    // The scene must keep rendering through what it had.
    let device: wasm_bindgen::JsValue = renderer.gpu.device.clone().into();
    let call = |name: &str, args: &js_sys::Array| -> Result<wasm_bindgen::JsValue> {
        let f: js_sys::Function = js_sys::Reflect::get(&device, &name.into())
            .map_err(|e| anyhow!("device.{name}: {e:?}"))?
            .into();
        js_sys::Reflect::apply(&f, &device, args).map_err(|e| anyhow!("device.{name}(): {e:?}"))
    };
    call("pushErrorScope", &js_sys::Array::of1(&"validation".into()))?;
    let frames = run_frames(&mut renderer, center, radius, 8, |_| eye).await;
    let error = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(call(
        "popErrorScope",
        &js_sys::Array::new(),
    )?))
    .await
    .map_err(|e| anyhow!("popErrorScope: {e:?}"))?;
    if let Err(err) = frames {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "frames fail after a rejected live material-prep compile — {err:#}"
        ));
    }
    if !(error.is_null() || error.is_undefined()) {
        let message = js_sys::Reflect::get(&error, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| format!("{error:?}"));
        destroy_renderer(renderer);
        return Err(anyhow!(
            "GPU validation error in the frames after a rejected live material-prep compile: {message}"
        ));
    }

    // And once the driver accepts it, the same commit goes through.
    let retry = renderer.commit_load(|_| {}).await;
    let after = match retry {
        Ok(_) => run_frames(&mut renderer, center, radius, 4, |_| eye).await,
        Err(err) => Err(anyhow!("commit_load retry: {err}")),
    };
    destroy_renderer(renderer);
    after?;
    Ok(format!(
        "{rejected} material-prep compiles rejected: commit_load returned the error ({commit_err}), 8 frames rendered cleanly on the previous pipelines, and a retry committed"
    ))
}

/// Check 15 — `aa-before-commit-reserves`. Until the first commit every
/// setter only RESERVES its pipelines, so the commit can compile the whole
/// load as one batch. `set_anti_aliasing` must not be the exception: called
/// while loading it must compile nothing — neither its own pipelines nor
/// whatever was reserved before it.
///
/// Locks the regression where it drained the reserved pool on the spot: a
/// compile wave of its own in the middle of a load, and a post-process
/// pipeline the driver rejects failed the setter instead of being turned off
/// by the commit.
async fn aa_before_commit_reserves() -> Result<String> {
    use awsm_renderer::anti_alias::AntiAliasing;

    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let pending = |renderer: &AwsmRenderer| {
        renderer.pipelines.compute.pending_count() + renderer.pipelines.render.pending_count()
    };
    // Something reserved that the driver will reject: SSR.
    let mut post_processing = renderer.post_processing.clone();
    post_processing.ssr.enabled = true;
    renderer
        .set_post_processing(post_processing)
        .await
        .map_err(|e| anyhow!("set_post_processing: {e}"))?;
    let reserved_before = pending(&renderer);

    // The pass's POOL pipelines. (Its composite is outside the pools and is
    // deliberately issued — not awaited — as soon as the pass is built.)
    let rejected =
        reject_compute_pipeline_compiles("^SSR (Trace|Resolve|Temporal|BVH Trace)$", u32::MAX)?;
    let set_aa = renderer.set_anti_aliasing(AntiAliasing::none()).await;
    let compiled_by_setter = reserved_before.saturating_sub(pending(&renderer));
    let rejected_by_setter = rejected.length();
    // The commit is where the batch compiles — and where SSR is turned off.
    let commit = renderer.commit_load(|_| {}).await;
    restore_compute_pipeline_compiles();
    let rejected_total = rejected.length();
    let ssr_enabled = renderer.post_processing.ssr.enabled;
    let left_reserved = pending(&renderer);
    destroy_renderer(renderer);

    if let Err(err) = set_aa {
        return Err(anyhow!(
            "set_anti_aliasing before the first commit failed (it compiled the reserved pool: {rejected_by_setter} SSR compiles rejected) — {err}"
        ));
    }
    if rejected_by_setter > 0 || compiled_by_setter > 0 {
        return Err(anyhow!(
            "set_anti_aliasing before the first commit compiled pipelines ({compiled_by_setter} reserved slots filled, {rejected_by_setter} rejected) instead of leaving them to the commit"
        ));
    }
    commit.map_err(|e| anyhow!("commit_load: {e}"))?;
    if rejected_total == 0 || ssr_enabled || left_reserved > 0 {
        return Err(anyhow!(
            "after the commit: {rejected_total} SSR compiles rejected, ssr.enabled={ssr_enabled}, {left_reserved} slots still reserved (expected >0, false, 0)"
        ));
    }
    Ok(format!(
        "set_anti_aliasing compiled nothing with {reserved_before} slots reserved; the commit compiled the batch and turned SSR off ({rejected_total} compiles rejected)"
    ))
}

/// Check 17 — `aa-flip-before-commit-leaves-nothing`. A renderer is built
/// for one MSAA mode, and `build()` reserves that mode's pipelines. An
/// embedder that switches mode before the first commit must end up compiling
/// what a renderer BUILT in the new mode compiles — not that plus the
/// pipelines of the mode it left.
///
/// Locks the leftover: the old mode's nine geometry pipelines and HZB seed
/// stayed reserved and the commit compiled them for nothing.
async fn aa_flip_before_commit_leaves_nothing() -> Result<String> {
    use awsm_renderer::anti_alias::AntiAliasing;

    let pools = |renderer: &AwsmRenderer| {
        (
            renderer.pipelines.compute.len(),
            renderer.pipelines.render.len(),
        )
    };
    let mode = |msaa: bool| if msaa { "MSAA" } else { "no MSAA" };
    let mut detail = Vec::new();
    for to_msaa in [false, true] {
        // Built in the target mode.
        let trace = CompileTrace::install("^$", 0)?;
        let (mut built, _canvas) = create_renderer_with_msaa(base_features(), to_msaa).await?;
        let commit = built.commit_load(|_| {}).await;
        let expected = pools(&built);
        destroy_renderer(built);
        let expected_compiles = trace.labels("pipelines");
        commit.map_err(|e| anyhow!("commit_load (built in the target mode): {e}"))?;

        // Built in the other mode, switched before the commit.
        let trace = CompileTrace::install("^$", 0)?;
        let (mut flipped, _canvas) = create_renderer_with_msaa(base_features(), !to_msaa).await?;
        let set = flipped
            .set_anti_aliasing(if to_msaa {
                AntiAliasing::msaa4()
            } else {
                AntiAliasing::none()
            })
            .await;
        let commit = match set {
            Ok(()) => flipped.commit_load(|_| {}).await.map(|_| ()),
            Err(err) => Err(err),
        };
        let got = pools(&flipped);
        let frames = run_frames(&mut flipped, glam::Vec3::ZERO, 4.0, 2, |_| {
            glam::Vec3::new(0.0, 2.0, 6.0)
        })
        .await;
        destroy_renderer(flipped);
        let mut extra = trace.labels("pipelines");
        restore_compute_pipeline_compiles();
        commit.map_err(|e| anyhow!("set_anti_aliasing + commit_load: {e}"))?;
        frames?;
        // What the switched renderer compiled that the built one did not.
        for label in &expected_compiles {
            if let Some(at) = extra.iter().position(|l| l == label) {
                extra.remove(at);
            }
        }
        if got != expected || !extra.is_empty() {
            return Err(anyhow!(
                "built {} then switched to {} before the commit: {} compute + {} render pipelines in the pools, but a renderer built {} has {} + {}; compiled on top of what that one compiles: {extra:?}",
                mode(!to_msaa),
                mode(to_msaa),
                got.0,
                got.1,
                mode(to_msaa),
                expected.0,
                expected.1
            ));
        }
        detail.push(format!(
            "{} -> {}: {} compute + {} render, same as built {}",
            mode(!to_msaa),
            mode(to_msaa),
            got.0,
            got.1,
            mode(to_msaa)
        ));
    }
    Ok(detail.join("; "))
}

/// Check 18 — `aa-toggle-pipelines-stable`. On a committed scene both MSAA
/// modes are kept once compiled, so toggling back and forth must stop
/// creating pipelines after the first round trip: the second and third are
/// cache hits.
///
/// Locks the leak where every toggle rebuilt every transparent mesh's
/// pipeline and left the previous one in the pool — the transparent shaders
/// were wrongly swept as "stale" at each re-layout, so the same pipeline came
/// back under a new shader key. The editor grew by six render pipelines per
/// MSAA toggle on a scene with three transparent meshes.
async fn aa_toggle_pipelines_stable(origin: &str) -> Result<String> {
    use awsm_renderer::anti_alias::AntiAliasing;
    const SCENE: &str = "pbr-extensions";

    let bundle_base = format!("{origin}/{SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
    load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    let eye = orbit_eye(center, radius, 2.2, 0.8);
    let transparent = renderer
        .meshes
        .iter()
        .filter(|(_, mesh)| renderer.materials.is_transparency_pass(mesh.material_key))
        .count();
    if transparent == 0 {
        destroy_renderer(renderer);
        return Err(anyhow!(
            "{SCENE} has no transparent mesh — the check exercises nothing"
        ));
    }

    let census = |renderer: &AwsmRenderer| {
        (
            renderer.pipelines.compute.len(),
            renderer.pipelines.render.len(),
            renderer.shaders.len(),
        )
    };
    let mut rounds = Vec::new();
    for _ in 0..3 {
        for msaa in [None, Some(4)] {
            renderer
                .set_anti_aliasing(match msaa {
                    Some(_) => AntiAliasing::msaa4(),
                    None => AntiAliasing::none(),
                })
                .await
                .map_err(|e| anyhow!("set_anti_aliasing({msaa:?}): {e}"))?;
            renderer
                .commit_load(|_| {})
                .await
                .map_err(|e| anyhow!("commit_load after set_anti_aliasing({msaa:?}): {e}"))?;
            run_frames(&mut renderer, center, radius, 2, |_| eye).await?;
        }
        rounds.push(census(&renderer));
    }
    destroy_renderer(renderer);
    if rounds[1] != rounds[0] || rounds[2] != rounds[0] {
        return Err(anyhow!(
            "{transparent} transparent meshes; (compute, render, shaders) after each MSAA off/on round trip: {rounds:?} — later round trips still create pipelines"
        ));
    }
    Ok(format!(
        "{transparent} transparent meshes; (compute, render, shaders) = {:?} after each of three MSAA off/on round trips",
        rounds[0]
    ))
}

/// Check 24 — `aa-switch-during-load`. An embedder that sets the AA mode
/// while a load is open — meshes declared, `commit_load` not yet run — and
/// then switches live (none → TAA → TAA 0.67 → MSAA, each followed by a
/// commit) must get every setter and commit through, a transparent pipeline
/// for every transparent mesh, and frames without a GPU validation error.
///
/// Locks the bug the model tester hit when it started in a non-MSAA mode on
/// a model with transparent meshes: `set_anti_aliasing` asked each
/// transparent mesh for its buffer info, an unresolved mesh has none, the
/// setter failed with `MeshNotFound` half-way and the effects pass was left
/// bound to the old mode's layout (a validation error every frame after).
async fn aa_switch_during_load() -> Result<String> {
    use awsm_renderer::anti_alias::AntiAliasing;
    use awsm_renderer::lights::Light;
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::raw_mesh::{AddMeshOpts, RawMeshData};
    use awsm_renderer::taa::{TaaConfig, TaaPreset};
    use awsm_renderer::transforms::Transform;
    use awsm_renderer_core::pipeline::primitive::FrontFace;
    use glam::Vec3;

    let (mut renderer, _canvas) = create_renderer(base_features()).await?;
    renderer.begin_load();
    renderer
        .insert_light(
            Light::Directional {
                color: [1.0, 1.0, 1.0],
                intensity: 2.0,
                direction: [-0.2, -0.4, -1.0],
                volumetric_intensity: 0.0,
            },
            None,
        )
        .map_err(|e| anyhow!("insert_light: {e}"))?;

    // Two opaque quads and two blended ones behind / in front of them,
    // declared into the open load (no geometry is uploaded until the commit).
    let mut transparent = Vec::new();
    for (index, blend) in [false, true, false, true].into_iter().enumerate() {
        let alpha_mode = if blend {
            MaterialAlphaMode::Blend
        } else {
            MaterialAlphaMode::Opaque
        };
        let mut pbr = PbrMaterial::new(alpha_mode, false);
        pbr.base_color_factor = if blend {
            [0.2, 0.5, 0.9, 0.5]
        } else {
            [0.8, 0.3, 0.2, 1.0]
        };
        let material = renderer.materials.insert(
            Material::Pbr(Box::new(pbr)),
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        );
        let transform = renderer.transforms.insert(
            Transform {
                translation: Vec3::new(
                    (index % 2) as f32 * 0.6 - 0.3,
                    0.0,
                    (index / 2) as f32 * 0.5,
                ),
                ..Transform::IDENTITY
            },
            None,
        );
        let quad = RawMeshData {
            positions: vec![
                [-0.5, -0.5, 0.0],
                [0.5, -0.5, 0.0],
                [0.5, 0.5, 0.0],
                [-0.5, 0.5, 0.0],
            ],
            normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
            uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        };
        let geometry = renderer.register_geometry(quad.into_geometry_source(FrontFace::Ccw));
        let mesh = renderer
            .add_mesh(geometry, material, transform, AddMeshOpts::default())
            .map_err(|e| anyhow!("add_mesh: {e}"))?;
        if blend {
            transparent.push(mesh);
        }
    }

    let device: wasm_bindgen::JsValue = renderer.gpu.device.clone().into();
    let call = |name: &str, args: &js_sys::Array| -> Result<wasm_bindgen::JsValue> {
        let f: js_sys::Function = js_sys::Reflect::get(&device, &name.into())
            .map_err(|e| anyhow!("device.{name}: {e:?}"))?
            .into();
        js_sys::Reflect::apply(&f, &device, args).map_err(|e| anyhow!("device.{name}(): {e:?}"))
    };
    call("pushErrorScope", &js_sys::Array::of1(&"validation".into()))?;

    let center = Vec3::new(0.0, 0.0, 0.25);
    let radius = 1.0;
    let eye = |_| Vec3::new(0.3, 0.4, 3.0);
    let steps: [(&str, AntiAliasing); 4] = [
        ("none (load open)", AntiAliasing::none()),
        ("TAA native", AntiAliasing::taa(TaaConfig::native())),
        (
            "TAA 0.67",
            AntiAliasing::taa(TaaConfig::preset(TaaPreset::Quality)),
        ),
        ("MSAA", AntiAliasing::msaa4()),
    ];
    let mut detail = Vec::new();
    let mut outcome: Result<()> = Ok(());
    for (label, aa) in steps {
        let step = async {
            renderer
                .set_anti_aliasing(aa)
                .await
                .map_err(|e| anyhow!("set_anti_aliasing({label}): {e}"))?;
            renderer
                .commit_load(|_| {})
                .await
                .map_err(|e| anyhow!("commit_load after {label}: {e}"))?;
            renderer.update_transforms();
            run_frames(&mut renderer, center, radius, 4, eye).await?;
            let unkeyed = transparent
                .iter()
                .filter(|mesh| {
                    renderer
                        .render_passes
                        .material_transparent
                        .pipelines
                        .get_render_pipeline_key(**mesh)
                        .is_none()
                })
                .count();
            if unkeyed > 0 {
                return Err(anyhow!(
                    "after {label}: {unkeyed} of {} transparent meshes have no pipeline",
                    transparent.len()
                ));
            }
            Ok(())
        };
        if let Err(err) = step.await {
            outcome = Err(err);
            break;
        }
        let mode = if renderer.anti_aliasing.taa.is_some() {
            "taa"
        } else if renderer.anti_aliasing.msaa_sample_count.is_some() {
            "msaa"
        } else {
            "none"
        };
        detail.push(format!("{label} -> {mode}"));
    }

    let error = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(call(
        "popErrorScope",
        &js_sys::Array::new(),
    )?))
    .await
    .map_err(|e| anyhow!("popErrorScope: {e:?}"))?;
    destroy_renderer(renderer);
    outcome?;
    if !(error.is_null() || error.is_undefined()) {
        let message = js_sys::Reflect::get(&error, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| format!("{error:?}"));
        return Err(anyhow!(
            "every switch went through ({}), but a GPU validation error was raised: {message}",
            detail.join(", ")
        ));
    }
    Ok(format!(
        "{} transparent meshes declared into an open load; {}; 4 frames each, no GPU validation error",
        transparent.len(),
        detail.join(", ")
    ))
}

/// Runs `body` on a fresh renderer inside a WebGPU validation error scope: an
/// error the browser would only log fails the check.
pub(crate) async fn with_validated_renderer(
    body: impl AsyncFnOnce(&mut AwsmRenderer, &web_sys::HtmlCanvasElement) -> Result<String>,
) -> Result<String> {
    with_validated_renderer_of(base_features(), body).await
}

async fn with_validated_renderer_of(
    features: RendererFeatures,
    body: impl AsyncFnOnce(&mut AwsmRenderer, &web_sys::HtmlCanvasElement) -> Result<String>,
) -> Result<String> {
    let (mut renderer, canvas) = create_renderer(features).await?;
    push_validation_scope(&renderer)?;
    let out = body(&mut renderer, &canvas).await;
    let error = pop_validation_scope(&renderer).await;
    destroy_renderer(renderer);
    let out = out?;
    if let Some(message) = error? {
        return Err(anyhow!("GPU validation error: {message}"));
    }
    Ok(out)
}

fn call_device(
    renderer: &AwsmRenderer,
    name: &str,
    args: &js_sys::Array,
) -> Result<wasm_bindgen::JsValue> {
    let device: wasm_bindgen::JsValue = renderer.gpu.device.clone().into();
    let f: js_sys::Function = js_sys::Reflect::get(&device, &name.into())
        .map_err(|e| anyhow!("device.{name}: {e:?}"))?
        .into();
    js_sys::Reflect::apply(&f, &device, args).map_err(|e| anyhow!("device.{name}(): {e:?}"))
}

pub(crate) fn push_validation_scope(renderer: &AwsmRenderer) -> Result<()> {
    let args = js_sys::Array::of1(&"validation".into());
    call_device(renderer, "pushErrorScope", &args).map(|_| ())
}

/// The first validation error since the matching push, if there was one.
pub(crate) async fn pop_validation_scope(renderer: &AwsmRenderer) -> Result<Option<String>> {
    let popped = call_device(renderer, "popErrorScope", &js_sys::Array::new())?;
    let error = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(popped))
        .await
        .map_err(|e| anyhow!("popErrorScope: {e:?}"))?;
    if error.is_null() || error.is_undefined() {
        return Ok(None);
    }
    Ok(Some(
        js_sys::Reflect::get(&error, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| format!("{error:?}")),
    ))
}

/// Check 25 — `gpu-written-textures`. The pool keeps same-size textures in one
/// array, so adding one reallocates it: what the app wrote must be copied
/// across, and writing through the old handle must be an error, not a silent
/// no-op. Frames drawn after a growth must not use the old texture. A layer
/// recycled from a removed texture must read zero, and must not move its
/// neighbours.
async fn gpu_written_textures() -> Result<String> {
    use awsm_renderer::textures::{SamplerCacheKey, TextureKey};
    use awsm_renderer_core::buffers::{extract_buffer_vec, BufferDescriptor, BufferUsage};
    use awsm_renderer_core::command::copy_texture::{
        Origin3d, TexelCopyBufferInfo, TexelCopyBufferLayout, TexelCopyTextureInfo,
    };
    use awsm_renderer_core::texture::{Extent3d, TextureFormat};

    const SIZE: u32 = 16;
    // Rows of a buffer copy are 256-byte aligned.
    const ROW: u32 = 256;
    const BYTES: u32 = ROW * SIZE;

    async fn add(renderer: &mut AwsmRenderer) -> Result<TextureKey> {
        let sampler = renderer
            .textures
            .get_sampler_key(&renderer.gpu, SamplerCacheKey::default())
            .map_err(|e| anyhow!("sampler: {e}"))?;
        let key = renderer
            .textures
            .add_gpu_written(
                &renderer.gpu,
                TextureFormat::Rgba8unorm,
                SIZE,
                SIZE,
                sampler,
            )
            .map_err(|e| anyhow!("add_gpu_written: {e}"))?;
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        Ok(key)
    }
    fn fill(renderer: &AwsmRenderer, key: TextureKey, value: u8) -> Result<()> {
        let target = renderer
            .textures
            .gpu_written_texture(key)
            .ok_or_else(|| anyhow!("no texture behind the key after a commit"))?;
        write(renderer, target.texture, target.layer, value)
    }
    fn write(
        renderer: &AwsmRenderer,
        texture: &web_sys::GpuTexture,
        layer: u32,
        value: u8,
    ) -> Result<()> {
        renderer
            .gpu
            .write_texture(
                &TexelCopyTextureInfo::new(texture)
                    .with_origin(Origin3d::new().with_z(layer))
                    .into(),
                vec![value; (SIZE * SIZE * 4) as usize].as_slice(),
                &TexelCopyBufferLayout::new()
                    .with_bytes_per_row(SIZE * 4)
                    .with_rows_per_image(SIZE)
                    .into(),
                &Extent3d::new(SIZE, Some(SIZE), Some(1)).into(),
            )
            .map_err(|e| anyhow!("write_texture: {e}"))
    }
    /// The value every byte of the texture has.
    async fn read(renderer: &AwsmRenderer, key: TextureKey) -> Result<u8> {
        let source = renderer
            .textures
            .gpu_written_texture(key)
            .ok_or_else(|| anyhow!("no texture behind the key after a commit"))?;
        let buffer = renderer
            .gpu
            .create_buffer(
                &BufferDescriptor::new(
                    Some("gpu-written readback"),
                    BYTES as usize,
                    BufferUsage::new().with_copy_dst().with_map_read(),
                )
                .into(),
            )
            .map_err(|e| anyhow!("create_buffer: {e}"))?;
        let encoder = renderer.gpu.create_command_encoder(None);
        encoder
            .copy_texture_to_buffer(
                &TexelCopyTextureInfo::new(source.texture)
                    .with_origin(Origin3d::new().with_z(source.layer))
                    .into(),
                &TexelCopyBufferInfo::new(&buffer)
                    .with_bytes_per_row(ROW)
                    .with_rows_per_image(SIZE)
                    .into(),
                &Extent3d::new(SIZE, Some(SIZE), Some(1)).into(),
            )
            .map_err(|e| anyhow!("copy_texture_to_buffer: {e}"))?;
        renderer.gpu.submit_commands(&encoder.finish());
        let bytes = extract_buffer_vec(&buffer, Some(BYTES))
            .await
            .map_err(|e| anyhow!("readback: {e}"))?;
        let texels = || {
            bytes
                .chunks(ROW as usize)
                .flat_map(|row| &row[..SIZE as usize * 4])
        };
        let first = bytes[0];
        if texels().any(|b| *b != first) {
            return Err(anyhow!("texture is not one value: starts with {first}"));
        }
        Ok(first)
    }

    with_validated_renderer(async |renderer, _| {
        let texture = |renderer: &AwsmRenderer, key| {
            renderer
                .textures
                .gpu_written_texture(key)
                .map(|t| t.texture.clone())
        };
        let a = add(renderer).await?;
        fill(renderer, a, 200)?;
        // Something that draws with the texture, so that bind groups hold it.
        let mut pbr = awsm_renderer::materials::pbr::PbrMaterial::new(
            awsm_renderer::materials::MaterialAlphaMode::Opaque,
            true,
        );
        pbr.base_color_tex = Some(awsm_renderer::materials::MaterialTexture {
            key: a,
            sampler_key: None,
            uv_index: Some(0),
            transform_key: None,
        });
        let material = renderer.materials.insert(
            awsm_renderer::materials::Material::Pbr(Box::new(pbr)),
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        );
        let transform = renderer
            .transforms
            .insert(awsm_renderer::transforms::Transform::IDENTITY, None);
        let quad = awsm_renderer::raw_mesh::RawMeshData {
            positions: vec![
                [-1.0, 0.0, 1.0],
                [1.0, 0.0, 1.0],
                [1.0, 0.0, -1.0],
                [-1.0, 0.0, -1.0],
            ],
            normals: Some(vec![[0.0, 1.0, 0.0]; 4]),
            uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        };
        renderer
            .add_raw_mesh(quad, transform, material)
            .map_err(|e| anyhow!("add_raw_mesh: {e}"))?;
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        let draw = async |renderer: &mut AwsmRenderer| {
            let eye = glam::Vec3::new(0.0, 3.0, 2.0);
            run_frames(renderer, glam::Vec3::ZERO, 1.0, 3, |_| eye).await
        };
        draw(renderer).await?;
        // The array grows from one layer to two, then three.
        let stale = texture(renderer, a).ok_or_else(|| anyhow!("no texture"))?;
        let b = add(renderer).await?;
        draw(renderer).await?;
        push_validation_scope(renderer)?;
        let written = write(renderer, &stale, 0, 1);
        let refused = pop_validation_scope(renderer).await?;
        written?;
        if refused.is_none() {
            return Err(anyhow!("a write to the replaced texture went unnoticed"));
        }
        let grown = (read(renderer, a).await?, read(renderer, b).await?);
        fill(renderer, b, 90)?;
        let c = add(renderer).await?;
        let again = (
            read(renderer, a).await?,
            read(renderer, b).await?,
            read(renderer, c).await?,
        );
        // `b`'s layer goes to `d`; the array keeps its size.
        let before = texture(renderer, a);
        // What can't be sampled or allocated is refused, not left to break
        // the pool's bind group.
        let sampler = renderer
            .textures
            .get_sampler_key(&renderer.gpu, SamplerCacheKey::default())
            .map_err(|e| anyhow!("sampler: {e}"))?;
        for (format, size) in [
            (TextureFormat::R32float, SIZE),
            (TextureFormat::Rgba8unorm, 0),
            (TextureFormat::Rgba8unorm, u32::MAX),
        ] {
            let added =
                renderer
                    .textures
                    .add_gpu_written(&renderer.gpu, format, size, size, sampler);
            if added.is_ok() {
                return Err(anyhow!("{format:?} at {size} was accepted"));
            }
        }
        renderer.textures.remove(b);
        let d = add(renderer).await?;
        let recycled = (read(renderer, a).await?, read(renderer, d).await?);
        // An add that isn't committed yet takes nothing away.
        renderer
            .textures
            .add_gpu_written(
                &renderer.gpu,
                TextureFormat::Rgba8unorm,
                SIZE,
                SIZE,
                sampler,
            )
            .map_err(|e| anyhow!("add_gpu_written: {e}"))?;
        let stayed = before.is_some() && before == texture(renderer, a);
        let detail = format!(
            "grown to 2: {grown:?}, to 3: {again:?}, recycled: {recycled:?}, handle kept: {stayed}"
        );
        if grown != (200, 0) || again != (200, 90, 0) || recycled != (200, 0) || !stayed {
            return Err(anyhow!("{detail}"));
        }
        Ok(detail)
    })
    .await
}

/// Check 26 — `shadows-after-commit`. A quad floats over a ground quad under
/// a slanted light. With the light casting from the start, one commit is all
/// it takes. With `live`, casting is switched on afterwards: no shadow and no
/// false darkening until the pipelines are compiled, then the shadow.
///
/// With `forward`, on the forward path, and the quad casts only after the
/// commit: its shadow is drawn from the geometry it is drawn with anyway.
async fn shadows_after_commit(live: bool, forward: bool) -> Result<String> {
    use awsm_renderer::features::OpaquePath;
    use awsm_renderer::lights::Light;
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::raw_mesh::{AddMeshOpts, RawMeshData};
    use awsm_renderer::shadows::{LightShadowParams, MeshShadowFlags};
    use awsm_renderer::transforms::Transform;
    use awsm_renderer_core::pipeline::primitive::FrontFace;
    use glam::{Mat4, Vec3};

    const EYE: Vec3 = Vec3::new(0.0, 5.0, 4.0);
    // The light slants 45 degrees along +X, so the quad 1 m up at the origin
    // shades the ground around x = 1.
    const SHADED: Vec3 = Vec3::new(1.0, 0.0, 0.0);
    const LIT: Vec3 = Vec3::new(-1.5, 0.0, 0.0);

    let features = if forward {
        RendererFeatures {
            opaque_path: OpaquePath::Forward,
            ..Default::default()
        }
    } else {
        base_features()
    };
    with_validated_renderer_of(features, async |renderer, canvas| {
        renderer.begin_load();
        let casting = LightShadowParams {
            cast: true,
            ..Default::default()
        };
        let light = renderer
            .insert_light(
                Light::Directional {
                    color: [1.0, 1.0, 1.0],
                    intensity: 3.0,
                    direction: [1.0, -1.0, 0.0],
                    volumetric_intensity: 0.0,
                },
                Some(LightShadowParams {
                    cast: !live,
                    ..casting.clone()
                }),
            )
            .map_err(|e| anyhow!("insert_light: {e}"))?;
        let set_casting = |renderer: &mut AwsmRenderer, mesh, cast| {
            renderer
                .set_mesh_shadow_flags(
                    mesh,
                    MeshShadowFlags {
                        cast,
                        receive: true,
                    },
                )
                .map_err(|e| anyhow!("set_mesh_shadow_flags: {e}"))
        };
        let mut casts_later = None;
        for (height, half) in [(0.0_f32, 6.0_f32), (1.0, 0.5)] {
            let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, true);
            pbr.base_color_factor = [0.5, 0.5, 0.5, 1.0];
            pbr.metallic_factor = 0.0;
            pbr.roughness_factor = 1.0;
            let material = renderer.materials.insert(
                Material::Pbr(Box::new(pbr)),
                &renderer.textures,
                &renderer.dynamic_materials,
                &renderer.extras_pool,
            );
            let transform = renderer.transforms.insert(
                Transform {
                    translation: Vec3::new(0.0, height, 0.0),
                    ..Transform::IDENTITY
                },
                None,
            );
            let quad = RawMeshData {
                positions: vec![
                    [-half, 0.0, half],
                    [half, 0.0, half],
                    [half, 0.0, -half],
                    [-half, 0.0, -half],
                ],
                normals: Some(vec![[0.0, 1.0, 0.0]; 4]),
                uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
                indices: vec![0, 1, 2, 0, 2, 3],
                ..Default::default()
            };
            let geometry = renderer.register_geometry(quad.into_geometry_source(FrontFace::Ccw));
            let mesh = renderer
                .add_mesh(geometry, material, transform, AddMeshOpts::default())
                .map_err(|e| anyhow!("add_mesh: {e}"))?;
            if forward && height > 0.0 {
                casts_later = Some(mesh);
                set_casting(renderer, mesh, false)?;
            }
        }
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;

        let (width, height) = (canvas.width() as f32, canvas.height() as f32);
        let view_projection =
            Mat4::perspective_rh(45.0_f32.to_radians(), width / height, 0.1, 100.0)
                * Mat4::look_at_rh(EYE, Vec3::ZERO, Vec3::Y);
        let pixel = |at: Vec3| {
            let ndc = view_projection.project_point3(at);
            (
                ((ndc.x * 0.5 + 0.5) * width) as i32,
                ((0.5 - ndc.y * 0.5) * height) as i32,
            )
        };
        // The brightness of the two points after a few still frames. Pixels
        // are read in the task of the render that drew them.
        let measure = async |renderer: &mut AwsmRenderer| -> Result<(i32, i32)> {
            run_frames(renderer, Vec3::ZERO, 1.0, 8, |_| EYE).await?;
            crate::harness::set_camera(renderer, EYE, Vec3::ZERO, 1.0)?;
            renderer.update_transforms();
            renderer.render(None).map_err(|e| anyhow!("render: {e}"))?;
            let read = |at| -> Result<i32> {
                let (x, y) = pixel(at);
                Ok(read_canvas_pixel(canvas, x, y)?[1] as i32)
            };
            Ok((read(SHADED)?, read(LIT)?))
        };
        // The ambient light is bright and the display curve flattens the rest.
        let has_shadow = |(shaded, lit): (i32, i32)| lit > 40 && shaded + 25 < lit;

        if let Some(mesh) = casts_later {
            let before = measure(renderer).await?;
            if has_shadow(before) {
                return Err(anyhow!("a shadow of a mesh that casts none: {before:?}"));
            }
            set_casting(renderer, mesh, true)?;
        }
        let first = measure(renderer).await?;
        if !live {
            return if has_shadow(first) {
                Ok(format!("shaded {} against lit {}", first.0, first.1))
            } else {
                Err(anyhow!("no shadow: shaded {}, lit {}", first.0, first.1))
            };
        }

        renderer
            .set_light_shadow_params(light, casting)
            .map_err(|e| anyhow!("set_light_shadow_params: {e}"))?;
        let waiting = measure(renderer).await?;
        renderer
            .ensure_shadow_pipelines_compiled()
            .await
            .map_err(|e| anyhow!("ensure_shadow_pipelines_compiled: {e}"))?;
        let ready = measure(renderer).await?;
        let detail = format!(
            "(shaded, lit): not casting {first:?}, casting before the pipelines {waiting:?}, after {ready:?}"
        );
        let unchanged =
            (waiting.0 - first.0).abs() <= 2 && (waiting.1 - first.1).abs() <= 2 && first.1 > 40;
        if !unchanged || has_shadow(first) || !has_shadow(ready) {
            return Err(anyhow!("{detail}"));
        }
        Ok(detail)
    })
    .await
}

/// Check 27 — `app-gpu-timing`. A compute pass in the app's own encoder,
/// submitted ahead of `render()`, is timed and counts toward the frame.
async fn app_gpu_timing() -> Result<String> {
    use awsm_renderer::debug::TimingTier;
    use awsm_renderer::profiling::{clear_timing_stats, gpu_frame_timing, gpu_timing_stats};
    use awsm_renderer_core::command::compute_pass::ComputePassDescriptor;
    use glam::Vec3;

    const NAME: &str = "Player-test app pass";
    // Browsers round timestamps to 0.1 ms: enough work to be well above it.
    const WGSL: &str = "
        @group(0) @binding(0) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(64)
        fn main(@builtin(global_invocation_id) id: vec3<u32>) {
            var x = f32(id.x);
            for (var i = 0u; i < 4000u; i++) { x = sin(x) + 1.0; }
            out[id.x] = x;
        }";
    const INVOCATIONS: u32 = 64 * 1024;

    with_validated_renderer(async |renderer, _| {
        renderer.logging.gpu = TimingTier::SubFrame;
        if !renderer.gpu.has_timestamp_query() {
            return Ok("skipped: the device has no timestamp-query".to_string());
        }
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;

        let device = renderer.gpu.device.clone();
        let module = device.create_shader_module(&web_sys::GpuShaderModuleDescriptor::new(WGSL));
        let pipeline = device.create_compute_pipeline(&web_sys::GpuComputePipelineDescriptor::new(
            &wasm_bindgen::JsValue::from_str("auto").into(),
            &web_sys::GpuProgrammableStage::new(&module),
        ));
        let buffer = renderer
            .gpu
            .create_buffer(
                &awsm_renderer_core::buffers::BufferDescriptor::new(
                    Some("app pass"),
                    INVOCATIONS as usize * 4,
                    awsm_renderer_core::buffers::BufferUsage::new().with_storage(),
                )
                .into(),
            )
            .map_err(|e| anyhow!("create_buffer: {e}"))?;
        let entry = web_sys::GpuBindGroupEntry::new_with_gpu_buffer_binding(
            0,
            &web_sys::GpuBufferBinding::new(&buffer),
        );
        let bind_group = device.create_bind_group(&web_sys::GpuBindGroupDescriptor::new(
            &[entry],
            &pipeline.get_bind_group_layout(0),
        ));

        clear_timing_stats();
        for _ in 0..60 {
            let encoder = renderer.gpu.create_command_encoder(Some("app"));
            let timing = renderer.app_gpu_timing();
            let pass = encoder.begin_compute_pass(Some(
                &ComputePassDescriptor::new(Some(NAME))
                    .with_timestamp_writes_opt(timing.and_then(|t| t.writes_for_compute(NAME)))
                    .into(),
            ));
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind_group, None)
                .map_err(|e| anyhow!("set_bind_group: {e}"))?;
            pass.dispatch_workgroups(INVOCATIONS / 64, None, None);
            pass.end();
            renderer.gpu.submit_commands(&encoder.finish());
            run_frames(renderer, Vec3::ZERO, 1.0, 1, |_| Vec3::new(0.0, 1.0, 3.0)).await?;
        }
        let stats = gpu_timing_stats();
        let mean = |stat: awsm_renderer::profiling::TimingStat| stat.total_ms / stat.count as f64;
        let app = stats.iter().find(|(name, _)| *name == NAME);
        let app = app.ok_or_else(|| anyhow!("no row for the app's pass"))?.1;
        let frame = gpu_frame_timing().ok_or_else(|| anyhow!("no whole-frame time"))?;
        let own = stats
            .iter()
            .filter(|(name, _)| *name != NAME && *name != "Frame")
            .count();
        let detail = format!(
            "app pass {:.2} ms over {} samples, frame {:.2} ms, {own} renderer passes",
            mean(app),
            app.count,
            mean(frame)
        );
        if mean(app) <= 0.0 || mean(frame) < mean(app) || own == 0 {
            return Err(anyhow!("{detail}"));
        }
        Ok(detail)
    })
    .await
}

/// A canvas pixel showing a plain opaque PBR mesh of [`PICK_SCENE`], found by
/// picking: `(x, y, mesh, double_sided)`. The live-edit checks swap that
/// mesh's material and watch the pixel.
async fn opaque_pbr_pick_target(
    renderer: &mut AwsmRenderer,
    canvas: &web_sys::HtmlCanvasElement,
) -> Result<(i32, i32, awsm_renderer::meshes::MeshKey, bool)> {
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::picker::PickResult;

    let (width, height) = (canvas.width() as f32, canvas.height() as f32);
    for fy in [0.5_f32, 0.4, 0.6, 0.3, 0.7] {
        for fx in [0.5_f32, 0.4, 0.6, 0.3, 0.7] {
            let (x, y) = ((width * fx) as i32, (height * fy) as i32);
            let PickResult::Hit(mesh_key) = renderer
                .pick(x, y)
                .await
                .map_err(|e| anyhow!("pick: {e}"))?
            else {
                continue;
            };
            let Ok(mesh) = renderer.meshes.get(mesh_key) else {
                continue;
            };
            let Ok(Material::Pbr(pbr)) = renderer.materials.get(mesh.material_key) else {
                continue;
            };
            if !mesh.instanced
                && matches!(pbr.alpha_mode(), MaterialAlphaMode::Opaque)
                && !pbr.has_transmission()
            {
                return Ok((x, y, mesh_key, pbr.double_sided()));
            }
        }
    }
    Err(anyhow!(
        "no pick over {PICK_SCENE} landed on an opaque PBR mesh — the check has nothing to edit"
    ))
}

/// The canvas pixel at `(x, y)` as 8-bit RGBA. Must be called in the same
/// task as the `render()` that drew it — a WebGPU canvas only holds the frame
/// until it is presented.
pub(crate) fn read_canvas_pixel(
    canvas: &web_sys::HtmlCanvasElement,
    x: i32,
    y: i32,
) -> Result<[u8; 4]> {
    let read = js_sys::Function::new_with_args(
        "canvas, x, y",
        "const c = document.createElement('canvas');
         c.width = canvas.width; c.height = canvas.height;
         const g = c.getContext('2d', { willReadFrequently: true });
         g.drawImage(canvas, 0, 0);
         return Array.from(g.getImageData(x, y, 1, 1).data);",
    );
    let rgba = read
        .call3(
            &wasm_bindgen::JsValue::NULL,
            canvas.as_ref(),
            &x.into(),
            &y.into(),
        )
        .map_err(|e| anyhow!("read canvas pixel: {e:?}"))?;
    let rgba = js_sys::Array::from(&rgba);
    let channel = |i: u32| rgba.get(i).as_f64().unwrap_or(0.0) as u8;
    Ok([channel(0), channel(1), channel(2), channel(3)])
}

/// The whole canvas as 8-bit RGBA, row-major from the top-left. Same rule as
/// [`read_canvas_pixel`]: call it in the task of the `render()` that drew it.
fn read_canvas(canvas: &web_sys::HtmlCanvasElement) -> Result<Vec<u8>> {
    let read = js_sys::Function::new_with_args(
        "canvas",
        "const c = document.createElement('canvas');
         c.width = canvas.width; c.height = canvas.height;
         const g = c.getContext('2d', { willReadFrequently: true });
         g.drawImage(canvas, 0, 0);
         return g.getImageData(0, 0, c.width, c.height).data;",
    );
    let data = read
        .call1(&wasm_bindgen::JsValue::NULL, canvas.as_ref())
        .map_err(|e| anyhow!("read canvas: {e:?}"))?;
    Ok(js_sys::Uint8ClampedArray::new(&data).to_vec())
}

/// The name `?scenes=` knows the `pbr-cheap-features-share-a-kernel` scene by
/// (it is built in code, not loaded from a bundle).
const FEATURE_GRID_SCENE: &str = "pbr-feature-grid";

/// One material of the `pbr-cheap-features-share-a-kernel` scene.
struct FeatureCase {
    name: &'static str,
    /// The kernel the material shades through under the default policy
    /// (`ExpensiveFeatures`): `""` for the one every material shares that
    /// has only free features, else a name for the features that keep it
    /// apart.
    kernel: &'static str,
    /// The same under `LobesOnly`, where specular, transmission, volume and
    /// dispersion join the shared kernel.
    lobes_kernel: &'static str,
    edit: fn(&mut awsm_renderer::materials::pbr::PbrMaterial),
}

/// Sixteen opaque PBR materials: a bare one; one per feature that is free to
/// share (emissive strength, IOR, vertex colour); one per feature that is
/// neutral but not free (specular, volume, dispersion, and transmission at
/// factor 0, because a material that actually transmits is drawn by the
/// transparent pass) and two combinations of those; and four lobes —
/// clearcoat at full strength and at factor 0, iridescence, sheen, secondary
/// maps — alone and with free features on top. Fifteen distinct feature sets
/// (the two clearcoat strengths are one set).
fn feature_cases() -> Vec<FeatureCase> {
    use awsm_renderer::materials::pbr::{
        PbrMaterial, PbrMaterialClearCoat, PbrMaterialDispersion, PbrMaterialEmissiveStrength,
        PbrMaterialIor, PbrMaterialIridescence, PbrMaterialSecondaryMaps, PbrMaterialSheen,
        PbrMaterialSpecular, PbrMaterialTransmission, PbrMaterialVertexColorInfo,
        PbrMaterialVolume,
    };
    /// The extension is there and transmits nothing, so the material stays
    /// opaque: only the feature BIT is exercised (a kernel of its own under
    /// `EveryFeature`).
    fn transmission(m: &mut PbrMaterial) {
        m.transmission = Some(PbrMaterialTransmission {
            tex: None,
            factor: 0.0,
        });
    }
    fn iridescence(m: &mut PbrMaterial) {
        m.iridescence = Some(PbrMaterialIridescence {
            tex: None,
            factor: 1.0,
            ior: 1.3,
            thickness_tex: None,
            thickness_min: 100.0,
            thickness_max: 400.0,
        });
    }
    fn sheen(m: &mut PbrMaterial) {
        m.sheen = Some(PbrMaterialSheen {
            roughness_tex: None,
            roughness_factor: 0.5,
            color_tex: None,
            color_factor: [0.9, 0.3, 0.6],
        });
    }
    /// No detail textures bound: the feature's code is compiled in and its
    /// fetches skipped, so the quad must render like a bare one.
    fn secondary_maps(m: &mut PbrMaterial) {
        m.secondary_maps = Some(PbrMaterialSecondaryMaps {
            base_color_strength: 1.0,
            normal_strength: 1.0,
            metallic_roughness_strength: 1.0,
            occlusion_strength: 1.0,
            emissive_strength: 1.0,
            ..Default::default()
        });
    }
    fn emissive_strength(m: &mut PbrMaterial) {
        m.emissive_factor = [0.10, 0.04, 0.0];
        m.emissive_strength = Some(PbrMaterialEmissiveStrength { strength: 4.0 });
    }
    fn ior(m: &mut PbrMaterial) {
        m.ior = Some(PbrMaterialIor { ior: 2.4 });
    }
    fn specular(m: &mut PbrMaterial) {
        m.specular = Some(PbrMaterialSpecular {
            tex: None,
            // No specular at all: the light's highlight goes.
            factor: 0.0,
            color_tex: None,
            color_factor: [1.0, 0.35, 0.1],
        });
    }
    fn volume(m: &mut PbrMaterial) {
        m.volume = Some(PbrMaterialVolume {
            thickness_tex: None,
            thickness_factor: 0.5,
            attenuation_distance: 1.0,
            attenuation_color: [0.2, 0.8, 0.4],
        });
    }
    fn dispersion(m: &mut PbrMaterial) {
        m.dispersion = Some(PbrMaterialDispersion { dispersion: 0.5 });
    }
    fn vertex_color(m: &mut PbrMaterial) {
        m.vertex_color_info = Some(PbrMaterialVertexColorInfo { set_index: 0 });
    }
    fn clearcoat(m: &mut PbrMaterial) {
        m.clearcoat = Some(PbrMaterialClearCoat {
            tex: None,
            factor: 1.0,
            roughness_tex: None,
            roughness_factor: 0.1,
            normal_tex: None,
            normal_scale: 1.0,
        });
    }
    let case = |name, kernel, lobes_kernel, edit| FeatureCase {
        name,
        kernel,
        lobes_kernel,
        edit,
    };
    vec![
        case("bare", "", "", |_| {}),
        case("emissive_strength", "", "", emissive_strength),
        case("ior", "", "", ior),
        case("vertex_color", "", "", vertex_color),
        case("volume", "volume", "", volume),
        case("dispersion", "dispersion", "", dispersion),
        case("transmission(0)", "transmission", "", transmission),
        case(
            "transmission(0)+volume+dispersion",
            "transmission+volume+dispersion",
            "",
            |m| {
                transmission(m);
                volume(m);
                dispersion(m);
            },
        ),
        case("specular", "specular", "", specular),
        case("all-neutral", "all-neutral", "", |m| {
            emissive_strength(m);
            ior(m);
            specular(m);
            transmission(m);
            volume(m);
            dispersion(m);
            vertex_color(m);
        }),
        case("clearcoat", "clearcoat", "clearcoat", clearcoat),
        case("clearcoat(0)", "clearcoat", "clearcoat", |m| {
            clearcoat(m);
            if let Some(clearcoat) = m.clearcoat.as_mut() {
                clearcoat.factor = 0.0;
            }
        }),
        case("clearcoat+free", "clearcoat", "clearcoat", |m| {
            clearcoat(m);
            emissive_strength(m);
            ior(m);
            vertex_color(m);
        }),
        case("iridescence", "iridescence", "iridescence", iridescence),
        case("sheen+free", "sheen", "sheen", |m| {
            sheen(m);
            ior(m);
            vertex_color(m);
        }),
        case("secondary_maps+free", "secondary", "secondary", |m| {
            secondary_maps(m);
            emissive_strength(m);
            ior(m);
        }),
    ]
}

/// What one policy made of the [`feature_cases`] scene.
struct FeatureSceneRender {
    /// The bucket (shader id) each case's material resolved to, in case order.
    buckets: Vec<awsm_renderer::materials::MaterialShaderId>,
    /// The frame, 8-bit RGBA.
    frame: Vec<u8>,
    /// The canvas pixel inside each case's quad, in case order.
    samples: Vec<[u8; 4]>,
}

/// The [`feature_cases`] scene, committed, in a live renderer.
struct FeatureScene {
    renderer: AwsmRenderer,
    canvas: web_sys::HtmlCanvasElement,
    /// Each case's material, in case order.
    keys: Vec<awsm_renderer::materials::MaterialKey>,
    /// Each case's quad centre (world space), in case order.
    centers: Vec<glam::Vec3>,
}

impl FeatureScene {
    const HALF: f32 = 0.42;
    const EYE: glam::Vec3 = glam::Vec3::new(0.0, 0.0, 7.0);
    const RADIUS: f32 = 3.0;

    /// Renders `frames` frames and reads the last one back: the frame, and
    /// the canvas pixel inside each case's quad.
    async fn render(&mut self, frames: usize) -> Result<(Vec<u8>, Vec<[u8; 4]>)> {
        use glam::{Mat4, Vec3};
        let center = Vec3::ZERO;
        run_frames(
            &mut self.renderer,
            center,
            Self::RADIUS,
            frames.saturating_sub(1),
            |_| Self::EYE,
        )
        .await?;
        // The last frame is read back in the task that drew it.
        crate::harness::next_frame().await;
        crate::harness::set_camera(&mut self.renderer, Self::EYE, center, Self::RADIUS)?;
        self.renderer.update_transforms();
        self.renderer
            .render(None)
            .map_err(|e| anyhow!("render: {e}"))?;
        let frame = read_canvas(&self.canvas)?;

        // Where each quad lands: the harness camera is a 45° perspective
        // looking down -Z. Sample off the quad's centre, inside its first
        // triangle.
        let (width, height) = (self.canvas.width() as usize, self.canvas.height() as usize);
        let view_proj = Mat4::perspective_rh(
            45.0_f32.to_radians(),
            width as f32 / height as f32,
            0.1,
            100.0,
        ) * Mat4::look_at_rh(Self::EYE, center, Vec3::Y);
        let samples = self
            .centers
            .iter()
            .map(|c| {
                let clip = view_proj
                    * (*c + Vec3::new(Self::HALF * 0.4, -Self::HALF * 0.4, 0.0)).extend(1.0);
                let x = ((clip.x / clip.w * 0.5 + 0.5) * width as f32) as usize;
                let y = ((1.0 - (clip.y / clip.w * 0.5 + 0.5)) * height as f32) as usize;
                let at = (y.min(height - 1) * width + x.min(width - 1)) * 4;
                [frame[at], frame[at + 1], frame[at + 2], frame[at + 3]]
            })
            .collect();
        Ok((frame, samples))
    }
}

/// Builds the [`feature_cases`] scene — a grid, five across, of camera-facing quads
/// with per-vertex colours, one material each, one directional light — in a
/// fresh renderer under `specialization`, and commits it once.
async fn build_feature_scene(
    msaa: bool,
    specialization: awsm_renderer::materials::pbr::PbrSpecialization,
) -> Result<FeatureScene> {
    use awsm_renderer::lights::Light;
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::transforms::Transform;
    use glam::Vec3;

    const COLUMNS: usize = 5;
    const SPACING: f32 = 1.0;
    const HALF: f32 = FeatureScene::HALF;

    let cases = feature_cases();
    let (mut renderer, canvas) =
        create_renderer_with_specialization(base_features(), msaa, specialization).await?;
    renderer
        .insert_light(
            Light::Directional {
                color: [1.0, 1.0, 1.0],
                intensity: 2.0,
                // Nearly along the view axis, so every quad carries the
                // light's specular highlight.
                direction: [-0.05, -0.08, -1.0],
                volumetric_intensity: 0.0,
            },
            None,
        )
        .map_err(|e| anyhow!("insert_light: {e}"))?;

    let rows = cases.len().div_ceil(COLUMNS);
    let mut keys = Vec::with_capacity(cases.len());
    let mut centers = Vec::with_capacity(cases.len());
    for (index, case) in cases.iter().enumerate() {
        let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
        pbr.base_color_factor = [0.15, 0.15, 0.15, 1.0];
        pbr.metallic_factor = 0.0;
        pbr.roughness_factor = 0.35;
        (case.edit)(&mut pbr);
        let key = renderer.materials.insert(
            Material::Pbr(Box::new(pbr)),
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        );
        let center = Vec3::new(
            ((index % COLUMNS) as f32 - (COLUMNS as f32 - 1.0) * 0.5) * SPACING,
            ((rows - 1) as f32 * 0.5 - (index / COLUMNS) as f32) * SPACING,
            0.0,
        );
        let transform = renderer.transforms.insert(
            Transform {
                translation: center,
                ..Transform::IDENTITY
            },
            None,
        );
        // Every quad carries the same vertex colours; only a material with
        // the vertex-colour feature reads them.
        let quad = RawMeshData {
            positions: vec![
                [-HALF, -HALF, 0.0],
                [HALF, -HALF, 0.0],
                [HALF, HALF, 0.0],
                [-HALF, HALF, 0.0],
            ],
            normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
            uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
            colors: Some(vec![
                [1.0, 0.1, 0.1, 1.0],
                [0.1, 1.0, 0.1, 1.0],
                [0.1, 0.1, 1.0, 1.0],
                [1.0, 1.0, 0.1, 1.0],
            ]),
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        };
        renderer
            .add_raw_mesh(quad, transform, key)
            .map_err(|e| anyhow!("add_raw_mesh({}): {e}", case.name))?;
        keys.push(key);
        centers.push(center);
    }
    renderer
        .commit_load(|_| {})
        .await
        .map_err(|e| anyhow!("commit_load: {e}"))?;
    renderer.update_transforms();
    Ok(FeatureScene {
        renderer,
        canvas,
        keys,
        centers,
    })
}

/// Builds the [`feature_cases`] scene under `specialization`, renders it and
/// reports the buckets its materials resolved to.
async fn render_feature_scene(
    msaa: bool,
    specialization: awsm_renderer::materials::pbr::PbrSpecialization,
) -> Result<FeatureSceneRender> {
    let mut scene = build_feature_scene(msaa, specialization).await?;
    let (frame, samples) = scene.render(5).await?;
    let buckets = scene
        .keys
        .iter()
        .map(|key| scene.renderer.materials.shader_id(*key))
        .collect();
    destroy_renderer(scene.renderer);
    Ok(FeatureSceneRender {
        buckets,
        frame,
        samples,
    })
}

/// Check 20 — `pbr-cheap-features-share-a-kernel`. An opaque PBR kernel is
/// ~240 KB of WGSL and the features a material uses are a few hundred bytes
/// to a few kilobytes of it, so a kernel per exact feature set costs a cold
/// load one kernel for every combination its materials happen to use. The
/// default policy ([`PbrSpecialization::ExpensiveFeatures`]) compiles the
/// features that are free to carry unused into every kernel. Over sixteen
/// materials with fifteen different feature sets (see [`feature_cases`]):
///
/// - by default the four that differ only in those features resolve to ONE
///   bucket, and every other feature (specular, transmission, volume,
///   dispersion, each lobe) to one of its own whatever free feature rides
///   along — eleven kernels, not fifteen;
/// - `with_pbr_specialization(LobesOnly)` folds specular, transmission,
///   volume and dispersion into the shared kernel too (five kernels);
/// - `with_pbr_specialization(EveryFeature)` gives every set its own bucket
///   again (the opt-out works); and
/// - all three renders agree pixel for pixel: a material shades the same
///   through a shared kernel as through one compiled for exactly its
///   features, whether it has a given shared feature or not.
///
/// Locks both directions: free features splitting buckets again, and a
/// shared kernel that drops or invents a feature for some material.
///
/// [`PbrSpecialization::ExpensiveFeatures`]: awsm_renderer::materials::pbr::PbrSpecialization::ExpensiveFeatures
async fn pbr_cheap_features_share_a_kernel(msaa: bool) -> Result<String> {
    use awsm_renderer::materials::pbr::{PbrFeatures, PbrMaterial, PbrSpecialization};
    use awsm_renderer::materials::MaterialAlphaMode;
    use std::collections::{HashMap, HashSet};

    /// Largest per-channel difference tolerated between two renders. A
    /// shared kernel reads from the material what the exact one has as a
    /// compile-time constant, so a driver may fold a value differently in the
    /// last float bit; a feature gone missing is tens of levels.
    const MAX_CHANNEL_DIFF: u8 = 1;

    let cases = feature_cases();
    let shared = render_feature_scene(msaa, PbrSpecialization::ExpensiveFeatures).await?;
    let exact = render_feature_scene(msaa, PbrSpecialization::EveryFeature).await?;
    let lobes = render_feature_scene(msaa, PbrSpecialization::LobesOnly).await?;

    // ── bucket counts: the materials must be grouped into kernels exactly
    //    as each policy says. ──
    let distinct = |r: &FeatureSceneRender| r.buckets.iter().collect::<HashSet<_>>().len();
    let grouping = |r: &FeatureSceneRender, group: &dyn Fn(&FeatureCase) -> String| {
        // Same group ⇒ same bucket, and different groups ⇒ different buckets.
        let mut bucket_of: HashMap<String, u32> = HashMap::new();
        let mut split = Vec::new();
        for (case, id) in cases.iter().zip(&r.buckets) {
            let bucket = *bucket_of.entry(group(case)).or_insert(id.as_u32());
            if bucket != id.as_u32() {
                split.push(format!(
                    "{}→{} (its kernel is {bucket})",
                    case.name,
                    id.as_u32()
                ));
            }
        }
        let merged = bucket_of.len() != distinct(r);
        (bucket_of.len(), split, merged)
    };
    let describe = |r: &FeatureSceneRender| {
        cases
            .iter()
            .zip(&r.buckets)
            .map(|(case, id)| format!("{}→{}", case.name, id.as_u32()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (shared_kernels, split, merged) = grouping(&shared, &|case| case.kernel.to_string());
    if !split.is_empty() {
        return Err(anyhow!(
            "materials that differ only in free features were split over buckets (a ~240 KB kernel each): {}",
            split.join(", ")
        ));
    }
    if merged {
        return Err(anyhow!(
            "by default every feature that is not free must keep a bucket of its own ({shared_kernels} expected, {} resolved): {}",
            distinct(&shared),
            describe(&shared)
        ));
    }
    let feature_sets = |case: &FeatureCase| {
        let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
        (case.edit)(&mut pbr);
        PbrFeatures::from_material(&pbr).bits().to_string()
    };
    let (exact_kernels, split, merged) = grouping(&exact, &feature_sets);
    if !split.is_empty() || merged {
        return Err(anyhow!(
            "with_pbr_specialization(EveryFeature) must give each of the {exact_kernels} feature sets its own bucket; got {}: {}",
            distinct(&exact),
            describe(&exact)
        ));
    }
    let (lobes_kernels, split, merged) = grouping(&lobes, &|case| case.lobes_kernel.to_string());
    if !split.is_empty() || merged {
        return Err(anyhow!(
            "with_pbr_specialization(LobesOnly) must leave {lobes_kernels} buckets (specular, transmission, volume and dispersion in the shared one); got {}: {}",
            distinct(&lobes),
            describe(&lobes)
        ));
    }

    // ── the scene is really there, and the features really show. ──
    let sample = |r: &FeatureSceneRender, name: &str| {
        let index = cases.iter().position(|c| c.name == name).unwrap_or(0);
        r.samples[index]
    };
    // Brighter or darker by more than 12 levels, or tinted: the quads sit at
    // different places under the light's highlight, so a hue (which the
    // grey bare quad cannot have) is the surer sign for vertex colour.
    let differs = |a: [u8; 4], b: [u8; 4]| {
        let hue = |c: [u8; 4]| {
            [
                i16::from(c[0]) - i16::from(c[1]),
                i16::from(c[1]) - i16::from(c[2]),
            ]
        };
        (0..3).any(|i| a[i].abs_diff(b[i]) > 12)
            || (0..2).any(|i| (hue(a)[i] - hue(b)[i]).abs() > 3)
    };
    let bare = sample(&shared, "bare");
    for name in [
        "emissive_strength",
        "ior",
        "specular",
        "vertex_color",
        "iridescence",
        "sheen+free",
    ] {
        if !differs(sample(&shared, name), bare) {
            let all: Vec<String> = cases
                .iter()
                .zip(&shared.samples)
                .map(|(case, rgba)| format!("{} rgba{rgba:?}", case.name))
                .collect();
            return Err(anyhow!(
                "the {name} quad renders like the bare one (rgba{:?} against rgba{bare:?}) — the scene shows nothing, so the comparison proves nothing; quads: {}",
                sample(&shared, name),
                all.join(", ")
            ));
        }
    }

    // ── the renders agree. ──
    let compare = |a: &FeatureSceneRender, what: &str| -> Result<(u8, usize)> {
        if a.frame.len() != exact.frame.len() {
            return Err(anyhow!(
                "the {what} render differs in size from the exact one"
            ));
        }
        let mut max_diff = 0u8;
        let mut differing = 0usize;
        let mut over = 0usize;
        for (p, q) in a.frame.chunks_exact(4).zip(exact.frame.chunks_exact(4)) {
            let diff = (0..3).map(|i| p[i].abs_diff(q[i])).max().unwrap_or(0);
            max_diff = max_diff.max(diff);
            differing += usize::from(diff > 0);
            over += usize::from(diff > MAX_CHANNEL_DIFF);
        }
        if over > 0 {
            let worst: Vec<String> = cases
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    (0..3)
                        .any(|k| a.samples[*i][k].abs_diff(exact.samples[*i][k]) > MAX_CHANNEL_DIFF)
                })
                .map(|(i, case)| {
                    format!(
                        "{}: rgba{:?} against rgba{:?} exact",
                        case.name, a.samples[i], exact.samples[i]
                    )
                })
                .collect();
            return Err(anyhow!(
                "the {what} kernels render differently from one kernel per feature set: {over} pixels differ by more than {MAX_CHANNEL_DIFF}/255 (max {max_diff}); {}",
                if worst.is_empty() {
                    "no quad centre differs".to_string()
                } else {
                    worst.join("; ")
                }
            ));
        }
        Ok((max_diff, differing))
    };
    let (max_diff, differing) = compare(&shared, "shared")?;
    let (lobes_max, lobes_differing) = compare(&lobes, "LobesOnly")?;
    let shown: Vec<String> = cases
        .iter()
        .zip(&shared.samples)
        .map(|(case, [r, g, b, _])| format!("{} {r}/{g}/{b}", case.name))
        .collect();
    Ok(format!(
        "{} materials, {exact_kernels} feature sets: {} buckets by default, {} with LobesOnly, {} with EveryFeature; default against EveryFeature: max channel diff {max_diff}/255, {differing} of {} pixels differ; LobesOnly against EveryFeature: max {lobes_max}/255, {lobes_differing} pixels differ; quads: {}",
        cases.len(),
        distinct(&shared),
        distinct(&lobes),
        distinct(&exact),
        shared.frame.len() / 4,
        shown.join(", ")
    ))
}

/// Check 21 — `pbr-cheap-feature-edit-keeps-kernels`. With the cheap features
/// in every opaque PBR kernel, a material that GAINS one on a running scene
/// (`update_material`) is already in the right bucket:
///
/// - the feature shows on the next frame, with no commit (the kernel has the
///   code; the edit only gave the material's payload a value for it); and
/// - the next `commit_load` changes nothing: same buckets, same kernels,
///   nothing recompiled.
///
/// With a kernel per exact feature set the material stayed in a kernel
/// without the feature until a commit moved it, and that commit could grow
/// the bucket set, which recompiles every kernel.
///
/// The edit is IOR 1.5 → 2.4 on the bare material, which nothing but the
/// IOR feature's code can show.
async fn pbr_cheap_feature_edit_keeps_kernels(msaa: bool) -> Result<String> {
    use awsm_renderer::materials::pbr::{PbrMaterialIor, PbrSpecialization};
    use awsm_renderer::materials::Material;

    let mut scene = build_feature_scene(msaa, PbrSpecialization::default()).await?;
    let bare = feature_cases()
        .iter()
        .position(|case| case.name == "bare")
        .unwrap_or(0);
    let key = scene.keys[bare];
    let (_, before) = scene.render(5).await?;
    let pipelines_before = material_pipelines(&scene.renderer);
    let missing = material_pipelines_missing(&scene.renderer, &pipelines_before);
    if !missing.is_empty() {
        destroy_renderer(scene.renderer);
        return Err(anyhow!("not installed after the commit: {missing:?}"));
    }
    let bucket_before = scene.renderer.materials.shader_id(key);
    let compute_before = scene.renderer.pipelines.compute.len();

    scene.renderer.update_material(key, |material| {
        if let Material::Pbr(pbr) = material {
            pbr.ior = Some(PbrMaterialIor { ior: 2.4 });
        }
    });
    // No commit: the feature must show by itself.
    let (_, edited) = scene.render(3).await?;
    let shows = (0..3).any(|i| edited[bare][i].abs_diff(before[bare][i]) > 30);
    if !shows {
        destroy_renderer(scene.renderer);
        return Err(anyhow!(
            "IOR set on a running scene does not show without a commit: the quad is rgba{:?}, was rgba{:?} — its kernel has no IOR code",
            edited[bare],
            before[bare]
        ));
    }

    scene
        .renderer
        .commit_load(|_| {})
        .await
        .map_err(|e| anyhow!("commit_load after the edit: {e}"))?;
    let pipelines_after = material_pipelines(&scene.renderer);
    let bucket_after = scene.renderer.materials.shader_id(key);
    let compute_after = scene.renderer.pipelines.compute.len();
    let (_, committed) = scene.render(3).await?;
    destroy_renderer(scene.renderer);
    if bucket_after != bucket_before {
        return Err(anyhow!(
            "the commit moved the material from bucket {} to {} for a cheap feature",
            bucket_before.as_u32(),
            bucket_after.as_u32()
        ));
    }
    if pipelines_after != pipelines_before || compute_after != compute_before {
        return Err(anyhow!(
            "the commit after a cheap-feature edit changed the material pipelines: {} → {} buckets, {} → {} compute pipelines, kernels changed: {}",
            pipelines_before.buckets,
            pipelines_after.buckets,
            compute_before,
            compute_after,
            pipelines_before.kernels != pipelines_after.kernels
        ));
    }
    if (0..3).any(|i| committed[bare][i].abs_diff(edited[bare][i]) > 1) {
        return Err(anyhow!(
            "the commit changed how the edited material renders: rgba{:?} → rgba{:?}",
            edited[bare],
            committed[bare]
        ));
    }
    Ok(format!(
        "IOR set with no commit: quad rgba{:?} → rgba{:?} on the next frames; the following commit kept all {} buckets and {} kernels",
        before[bare],
        edited[bare],
        pipelines_after.buckets,
        pipelines_after.kernels.len()
    ))
}

/// Check 23 — `large-canvas-bucket-is-shaded`. The opaque kernels are
/// dispatched indirectly, one workgroup per 8x8 tile of their bucket, and a
/// dispatch dimension cannot exceed `maxComputeWorkgroupsPerDimension`
/// (65,535 at best). An indirect dispatch over that limit is not an error:
/// it silently does nothing. So a bucket that covered more than 65,535 tiles
/// — 4.2 megapixels: a 4K canvas filled by one material, or by sky — was
/// simply not shaded. The fewer kernels a scene's materials share, the more
/// tiles each one covers.
///
/// One emissive quad fills a 2880x1600 canvas (72,000 tiles, one PBR
/// bucket). Every probe across it must show the quad, and the same colour as
/// the same scene on the harness's usual 800x600 canvas.
///
/// Locks the regression where the dispatch was `(tile_count, 1, 1)`: the big
/// canvas came out unshaded.
async fn large_canvas_bucket_is_shaded(msaa: bool) -> Result<String> {
    use awsm_renderer::materials::pbr::{PbrMaterial, PbrSpecialization};
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::transforms::Transform;
    use glam::Vec3;

    const LARGE: (u32, u32) = (2880, 1600);
    const SMALL: (u32, u32) = (crate::harness::CANVAS_WIDTH, crate::harness::CANVAS_HEIGHT);
    const EYE: Vec3 = Vec3::new(0.0, 0.0, 7.0);
    /// Probes at these fractions of the canvas, both axes: corners, edges,
    /// centre.
    const AT: [f32; 3] = [0.04, 0.5, 0.96];

    async fn render(msaa: bool, size: (u32, u32)) -> Result<Vec<[u8; 4]>> {
        let (mut renderer, canvas) =
            create_renderer_sized(base_features(), msaa, PbrSpecialization::default(), size)
                .await?;
        // Unlit by anything: the colour is the material's own emission.
        let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
        pbr.base_color_factor = [0.0, 0.0, 0.0, 1.0];
        pbr.emissive_factor = [0.10, 0.45, 0.80];
        let key = renderer.materials.insert(
            Material::Pbr(Box::new(pbr)),
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        );
        let transform = renderer.transforms.insert(Transform::IDENTITY, None);
        // Far larger than the view: every pixel is this quad.
        const HALF: f32 = 60.0;
        let quad = RawMeshData {
            positions: vec![
                [-HALF, -HALF, 0.0],
                [HALF, -HALF, 0.0],
                [HALF, HALF, 0.0],
                [-HALF, HALF, 0.0],
            ],
            normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
            uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        };
        let outcome = async {
            renderer
                .add_raw_mesh(quad, transform, key)
                .map_err(|e| anyhow!("add_raw_mesh: {e}"))?;
            renderer
                .commit_load(|_| {})
                .await
                .map_err(|e| anyhow!("commit_load: {e}"))?;
            renderer.update_transforms();
            run_frames(&mut renderer, Vec3::ZERO, 3.0, 3, |_| EYE).await?;
            // The last frame is read back in the task that drew it.
            crate::harness::next_frame().await;
            crate::harness::set_camera(&mut renderer, EYE, Vec3::ZERO, 3.0)?;
            renderer.update_transforms();
            renderer.render(None).map_err(|e| anyhow!("render: {e}"))?;
            let mut probes = Vec::new();
            for fy in AT {
                for fx in AT {
                    probes.push(read_canvas_pixel(
                        &canvas,
                        (fx * size.0 as f32) as i32,
                        (fy * size.1 as f32) as i32,
                    )?);
                }
            }
            Ok(probes)
        }
        .await;
        destroy_renderer(renderer);
        outcome
    }

    let small = render(msaa, SMALL).await?;
    let reference = small[4];
    if reference[0].max(reference[1]).max(reference[2]) < 40 {
        return Err(anyhow!(
            "the {}x{} control renders rgba{reference:?} at its centre — the scene shows nothing, so the comparison proves nothing",
            SMALL.0,
            SMALL.1
        ));
    }
    let large = render(msaa, LARGE).await?;
    let wrong: Vec<String> = large
        .iter()
        .enumerate()
        .filter(|(_, rgba)| (0..3).any(|i| rgba[i].abs_diff(reference[i]) > 2))
        .map(|(i, rgba)| format!("({}, {}) rgba{rgba:?}", AT[i % 3], AT[i / 3]))
        .collect();
    let tiles = LARGE.0.div_ceil(8) * LARGE.1.div_ceil(8);
    if !wrong.is_empty() {
        return Err(anyhow!(
            "a {}x{} canvas filled by one material ({tiles} tiles in one bucket) is not shaded like the {}x{} one (rgba{reference:?}): {} of {} probes differ — {}",
            LARGE.0,
            LARGE.1,
            SMALL.0,
            SMALL.1,
            wrong.len(),
            large.len(),
            wrong.join(", ")
        ));
    }
    Ok(format!(
        "{}x{} filled by one material ({tiles} tiles in one bucket): all {} probes rgba{reference:?}, as at {}x{}",
        LARGE.0,
        LARGE.1,
        large.len(),
        SMALL.0,
        SMALL.1
    ))
}

/// Check 28 — `live-buffer-growth`. A buffer that has to grow is replaced, and
/// the old one is destroyed a few submits later. A bind group that isn't
/// rebuilt then makes every following frame fail. Grows the buffers a running
/// scene can grow one at a time, with an opaque mesh, a transparent one and (on the
/// default path) a decal in view, and draws enough frames after each.
async fn live_buffer_growth(forward: bool) -> Result<String> {
    use awsm_renderer::features::OpaquePath;
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialKey};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::textures::TextureTransform;
    use awsm_renderer::transforms::Transform;
    use glam::{Mat4, Vec3};

    fn pbr(renderer: &mut AwsmRenderer, mode: MaterialAlphaMode) -> MaterialKey {
        let mut material = PbrMaterial::new(mode, true);
        material.base_color_factor = [0.2, 0.8, 0.2, 0.5];
        renderer.materials.insert(
            Material::Pbr(Box::new(material)),
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        )
    }
    let quad = || RawMeshData {
        positions: vec![
            [-1.0, -1.0, 0.0],
            [1.0, -1.0, 0.0],
            [1.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0],
        ],
        normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..Default::default()
    };
    let at = |x: f32, z: f32| Transform {
        translation: Vec3::new(x, 0.0, z),
        ..Transform::IDENTITY
    };

    let features = RendererFeatures {
        opaque_path: if forward {
            OpaquePath::Forward
        } else {
            OpaquePath::Visibility
        },
        decals: !forward,
        ..Default::default()
    };
    let (mut renderer, _canvas) = create_renderer(features).await?;
    push_validation_scope(&renderer)?;
    const STEPS: [&str; 5] = [
        "the first load",
        "transforms",
        "texture transforms",
        "materials",
        "meshes",
    ];
    let outcome: Result<()> = async {
        let r = &mut renderer;
        let mut opaque = None;
        for step in STEPS {
            match step {
                "the first load" => {
                    for (mode, z) in [
                        (MaterialAlphaMode::Opaque, 0.0),
                        (MaterialAlphaMode::Blend, 0.5),
                    ] {
                        let material = pbr(r, mode);
                        let transform = r.transforms.insert(at(0.0, z), None);
                        let mesh = r
                            .add_raw_mesh(quad(), transform, material)
                            .map_err(|e| anyhow!("add_raw_mesh: {e}"))?;
                        opaque.get_or_insert(mesh);
                    }
                    if !forward {
                        r.insert_decal(Mat4::IDENTITY, 0, 1.0)
                            .map_err(|e| anyhow!("insert_decal: {e}"))?;
                    }
                    r.commit_load(|_| {})
                        .await
                        .map_err(|e| anyhow!("commit_load: {e}"))?;
                }
                "transforms" => {
                    for _ in 0..100 {
                        r.transforms.insert(Transform::IDENTITY, None);
                    }
                }
                "texture transforms" => {
                    for _ in 0..100 {
                        r.textures
                            .insert_texture_transform(&TextureTransform::identity());
                    }
                }
                "materials" => {
                    for _ in 0..200 {
                        pbr(r, MaterialAlphaMode::Opaque);
                    }
                }
                _ => {
                    let mesh = opaque.ok_or_else(|| anyhow!("no first mesh"))?;
                    for i in 0..600 {
                        let transform = r.transforms.insert(at(0.0, -0.01 * i as f32), None);
                        r.duplicate_mesh_with_transform(mesh, transform)
                            .map_err(|e| anyhow!("duplicate_mesh_with_transform: {e}"))?;
                    }
                }
            }
            run_frames(r, Vec3::ZERO, 1.0, 8, |_| Vec3::new(0.0, 0.0, 4.0)).await?;
            if let Some(message) = pop_validation_scope(r).await? {
                push_validation_scope(r)?;
                return Err(anyhow!("{step}: GPU validation error: {message}"));
            }
            push_validation_scope(r)?;
        }
        Ok(())
    }
    .await;
    let error = pop_validation_scope(&renderer).await;
    destroy_renderer(renderer);
    outcome?;
    if let Some(message) = error? {
        return Err(anyhow!("GPU validation error: {message}"));
    }
    Ok(format!(
        "{}: 8 frames after each, no GPU validation error",
        STEPS.join(", ")
    ))
}

/// Check 27 — `gpu-memory`. Two leaks this locks (issues 235 and 236):
///
/// - a buffer that is replaced because it has to grow is destroyed. It used to
///   be dropped, and stayed until the garbage collector ran;
/// - the shadow maps (576 MB at the default sizes) are made when a light first
///   needs them. A scene without shadows used to pay for all of them.
///
/// Counts what `createBuffer` / `createTexture` hand out and `destroy()` takes
/// back, by label.
async fn gpu_memory() -> Result<String> {
    use awsm_renderer::lights::Light;
    use awsm_renderer::materials::unlit::UnlitMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::preallocation::{PreallocatedShadowMaps, Preallocation};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::shadows::LightShadowParams;
    use awsm_renderer::transforms::Transform;
    use glam::Vec3;

    fn js(body: &str) -> Result<wasm_bindgen::JsValue> {
        js_sys::Function::new_no_args(body)
            .call0(&wasm_bindgen::JsValue::NULL)
            .map_err(|e| anyhow!("gpu memory probe: {e:?}"))
    }
    /// `(how many live resources, their megabytes)` whose label starts so.
    fn live(label: &str) -> Result<(usize, f64)> {
        let found = js(&format!(
            "const l=[...globalThis.__gpuMemory.live.values()].filter((r)=>r.label.startsWith({label:?}));\
             return [l.length,l.reduce((n,r)=>n+r.bytes,0)/1048576];"
        ))?;
        let found = js_sys::Array::from(&found);
        Ok((
            found.get(0).as_f64().unwrap_or(-1.0) as usize,
            found.get(1).as_f64().unwrap_or(-1.0),
        ))
    }
    /// A flat grid of `side` by `side` quads.
    fn grid(side: u32) -> RawMeshData {
        let at = |i: u32| i as f32 / side as f32 - 0.5;
        let mut mesh = RawMeshData::default();
        for y in 0..=side {
            for x in 0..=side {
                mesh.positions.push([at(x), at(y), 0.0]);
            }
        }
        mesh.normals = Some(vec![[0.0, 0.0, 1.0]; mesh.positions.len()]);
        for y in 0..side {
            for x in 0..side {
                let i = y * (side + 1) + x;
                let up = i + side + 1;
                mesh.indices.extend([i, i + 1, up, i + 1, up + 1, up]);
            }
        }
        mesh
    }

    js("const live=new Map(), D=GPUDevice.prototype, m={live,createBuffer:D.createBuffer,createTexture:D.createTexture};
        globalThis.__gpuMemory=m;
        const track=(made,label,bytes)=>{live.set(made,{label:label??'',bytes});
          const destroy=made.destroy; made.destroy=function(){live.delete(made); return destroy.call(this)}; return made};
        D.createBuffer=function(d){return track(m.createBuffer.call(this,d),d.label,d.size)};
        D.createTexture=function(d){const t=m.createTexture.call(this,d);
          return track(t,d.label,t.width*t.height*t.depthOrArrayLayers*t.sampleCount*(t.format==='rgba16float'?8:4))};")?;

    const POOL: &str = "MeshGeometryPool";
    let checked = with_validated_renderer(async |renderer, _| {
        let mut material = UnlitMaterial::new(MaterialAlphaMode::Opaque, true);
        material.base_color_factor = [0.0, 1.0, 0.0, 1.0];
        let material = renderer.materials.insert(
            Material::Unlit(material),
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        );
        let add = |renderer: &mut AwsmRenderer, side| {
            let transform = renderer.transforms.insert(Transform::IDENTITY, None);
            renderer
                .add_raw_mesh(grid(side), transform, material)
                .map_err(|e| anyhow!("add_raw_mesh: {e}"))
        };
        let frames = async |renderer: &mut AwsmRenderer| {
            run_frames(renderer, Vec3::ZERO, 1.0, 6, |_| Vec3::new(0.0, 0.0, 3.0)).await
        };
        add(renderer, 1)?;
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        frames(renderer).await?;
        let (_, shadows) = live("Shadow ")?;
        if shadows > 1.0 {
            return Err(anyhow!("{shadows:.0} MB of shadow maps without a light"));
        }
        let (_, before) = live(POOL)?;

        // Far more than the pool starts with.
        add(renderer, 300)?;
        frames(renderer).await?;
        let (pools, after) = live(POOL)?;
        if after <= before {
            return Err(anyhow!("the pool did not grow ({before} to {after} MB)"));
        }
        // The pool itself and its staging slots, all of the new size.
        if after > before * 64.0 || pools > 4 {
            return Err(anyhow!(
                "{pools} buffers of the geometry pool are alive after it grew ({after:.0} MB)"
            ));
        }

        renderer
            .insert_light(
                Light::Directional {
                    color: [1.0; 3],
                    intensity: 1.0,
                    direction: [0.0, 0.0, -1.0],
                    volumetric_intensity: 0.0,
                },
                Some(LightShadowParams {
                    cast: true,
                    ..Default::default()
                }),
            )
            .map_err(|e| anyhow!("insert_light: {e}"))?;
        renderer
            .commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        frames(renderer).await?;
        let (_, cascades) = live("Shadow Cascade Array")?;
        let (_, cubes) = live("Shadow Cube Pool")?;
        if cascades < 1.0 || cubes > 1.0 {
            return Err(anyhow!(
                "a directional light: {cascades:.0} MB of cascades, {cubes:.0} MB of cube maps"
            ));
        }
        Ok(format!(
            "no light: {shadows:.2} MB of shadow maps; geometry pool {before:.0} to {after:.0} MB, \
             {pools} buffers alive; a directional light: {cascades:.0} MB of cascades, no cube maps"
        ))
    })
    .await;
    // Asked for at the start, the same pool is there before the first mesh and is
    // never replaced, and so is the shadow map.
    let preallocated = async {
        // The first renderer is gone, with its device.
        js("globalThis.__gpuMemory.live.clear();")?;
        let (mut renderer, _canvas) = crate::harness::create_renderer_preallocated(Preallocation {
            mesh_geometry_bytes: 60 << 20,
            shadow_maps: PreallocatedShadowMaps {
                point: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .await?;
        let outcome = async {
            let r = &mut renderer;
            let pool = live(POOL)?;
            if pool != (1, 60.0) {
                return Err(anyhow!("preallocated: the geometry pool starts as {pool:?}"));
            }
            js("globalThis.__gpuMemory.first=[...globalThis.__gpuMemory.live.keys()].find((k)=>globalThis.__gpuMemory.live.get(k).label==='MeshGeometryPool');")?;
            let material = UnlitMaterial::new(MaterialAlphaMode::Opaque, true);
            let material = r.materials.insert(
                Material::Unlit(material),
                &r.textures,
                &r.dynamic_materials,
                &r.extras_pool,
            );
            let transform = r.transforms.insert(Transform::IDENTITY, None);
            r.add_raw_mesh(grid(300), transform, material)
                .map_err(|e| anyhow!("add_raw_mesh: {e}"))?;
            r.commit_load(|_| {})
                .await
                .map_err(|e| anyhow!("commit_load: {e}"))?;
            run_frames(r, Vec3::ZERO, 1.0, 6, |_| Vec3::new(0.0, 0.0, 3.0)).await?;
            if !js("return globalThis.__gpuMemory.live.has(globalThis.__gpuMemory.first)")?.is_truthy()
            {
                return Err(anyhow!("preallocated: the geometry pool was replaced"));
            }
            let pool = live(POOL)?;
            if pool != (1, 60.0) {
                return Err(anyhow!("preallocated: {pool:?} of geometry pool after the load"));
            }
            let (_, cubes) = live("Shadow Cube Pool")?;
            let (_, cascades) = live("Shadow Cascade Array")?;
            if cubes < 1.0 || cascades > 1.0 {
                return Err(anyhow!(
                    "preallocated cube maps: {cubes:.0} MB of them, {cascades:.0} MB of cascades"
                ));
            }
            Ok(())
        }
        .await;
        destroy_renderer(renderer);
        outcome
    }
    .await;
    js("const m=globalThis.__gpuMemory, D=GPUDevice.prototype;
        D.createBuffer=m.createBuffer; D.createTexture=m.createTexture; delete globalThis.__gpuMemory;")?;
    let checked = checked?;
    preallocated?;
    Ok(format!(
        "{checked}; preallocated: the pool stays, cube maps without a light"
    ))
}

/// Check 27 — `grade-live-changes`. The colour grade's LUT and shader come, go
/// and are replaced on a running scene, alone and together. One that cannot be
/// used is this call's error, twice in a row, and the frame keeps the look from
/// before, also when the same call would have added or removed the LUT.
///
/// Every step is read from the middle of the canvas in the very next frame.
async fn grade_live_changes() -> Result<String> {
    use awsm_renderer::color_lut::ColorLut;
    use awsm_renderer::materials::unlit::UnlitMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::post_process::{ColorGrade, PostProcessing, ToneMapping};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::transforms::Transform;
    use glam::Vec3;

    /// A LUT of size 2 that puts the channels in another order.
    fn swizzle(order: [usize; 3]) -> Result<ColorLut> {
        let mut cube = "LUT_3D_SIZE 2\n".to_string();
        for i in 0..8 {
            let rgb = [i & 1, (i >> 1) & 1, i >> 2];
            let [r, g, b] = order.map(|c| rgb[c]);
            cube.push_str(&format!("{r} {g} {b}\n"));
        }
        ColorLut::from_cube(&cube).map_err(|e| anyhow!("LUT: {e}"))
    }
    fn look(lut: Option<&ColorLut>, shader: Option<&str>) -> PostProcessing {
        PostProcessing {
            tonemapping: ToneMapping::None,
            grade: ColorGrade {
                enabled: true,
                lut: lut.cloned(),
                shader: shader.map(Into::into),
                ..Default::default()
            },
            ..Default::default()
        }
    }
    const HALF: &str =
        "fn custom_grade(i: GradeInput) -> vec3<f32> { return i.color * 0.5 + 0.5; }";
    const ROLL: &str = "fn custom_grade(i: GradeInput) -> vec3<f32> { return i.color.brg; }";
    const TYPO: &str = "fn custom_grade(i: GradeInput) -> vec3<f32> { return nope; }";
    const BINDS: &str = "@group(0) @binding(7) var<uniform> mine: vec4<f32>;\n\
        fn custom_grade(i: GradeInput) -> vec3<f32> { return mine.xyz; }";

    let (mut renderer, canvas) = create_renderer(RendererFeatures::default()).await?;
    let r = &mut renderer;
    let mut red = UnlitMaterial::new(MaterialAlphaMode::Opaque, true);
    red.base_color_factor = [1.0, 0.0, 0.0, 1.0];
    let red = r.materials.insert(
        Material::Unlit(red),
        &r.textures,
        &r.dynamic_materials,
        &r.extras_pool,
    );
    let transform = r.transforms.insert(Transform::IDENTITY, None);
    let quad = RawMeshData {
        positions: vec![
            [-1.0, -1.0, 0.0],
            [1.0, -1.0, 0.0],
            [1.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0],
        ],
        normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..Default::default()
    };
    r.add_raw_mesh(quad, transform, red)
        .map_err(|e| anyhow!("add_raw_mesh: {e}"))?;
    r.commit_load(|_| {})
        .await
        .map_err(|e| anyhow!("commit_load: {e}"))?;

    let to_green = swizzle([1, 0, 2])?;
    let to_blue = swizzle([2, 1, 0])?;
    // What is asked for, whether it can be used, and the pixel after it.
    let steps = [
        ("no LUT, no shader", look(None, None), true, [255, 0, 0]),
        ("a LUT", look(Some(&to_green), None), true, [0, 255, 0]),
        ("another LUT", look(Some(&to_blue), None), true, [0, 0, 255]),
        (
            "a typo",
            look(Some(&to_blue), Some(TYPO)),
            false,
            [0, 0, 255],
        ),
        (
            "a typo, LUT gone",
            look(None, Some(TYPO)),
            false,
            [0, 0, 255],
        ),
        ("own bindings", look(None, Some(BINDS)), false, [0, 0, 255]),
        (
            "LUT + shader",
            look(Some(&to_green), Some(ROLL)),
            true,
            [0, 0, 255],
        ),
        (
            "only the shader",
            look(None, Some(HALF)),
            true,
            [255, 128, 128],
        ),
        (
            "a typo, new LUT",
            look(Some(&to_blue), Some(TYPO)),
            false,
            [255, 128, 128],
        ),
        (
            "none again",
            PostProcessing {
                tonemapping: ToneMapping::None,
                ..Default::default()
            },
            true,
            [255, 0, 0],
        ),
    ];
    let shaders_at_start = r.shaders.len();
    let count = steps.len();
    for (name, pp, usable, expected) in steps {
        // A broken one twice: the second call must not take it for the one in use.
        for _ in 0..if usable { 1 } else { 2 } {
            let result = r.set_post_processing(pp.clone()).await;
            if result.is_ok() != usable {
                return Err(anyhow!("{name}: {result:?}"));
            }
        }
        push_validation_scope(r)?;
        crate::harness::next_frame().await;
        crate::harness::set_camera(r, Vec3::new(0.0, 0.0, 4.0), Vec3::ZERO, 3.0)?;
        r.update_transforms();
        r.render(None).map_err(|e| anyhow!("{name}: render: {e}"))?;
        let pixel = read_canvas_pixel(
            &canvas,
            canvas.width() as i32 / 2,
            canvas.height() as i32 / 2,
        )?;
        if let Some(message) = pop_validation_scope(r).await? {
            return Err(anyhow!("{name}: GPU validation error: {message}"));
        }
        if (0..3).any(|i| pixel[i].abs_diff(expected[i]) > 2) {
            return Err(anyhow!("{name}: rgba{pixel:?}, not {expected:?}"));
        }
    }
    Ok(format!(
        "{count} looks, 4 of them refused; shader modules {shaders_at_start} -> {}",
        r.shaders.len()
    ))
}

/// Check 29 — `weighted-transparency`. Two blended quads swap places by a hair:
/// sorted, the picture jumps; weighted, it doesn't. One layer alone looks as if
/// sorted, an opaque surface hides what is behind it and has a clean edge, and
/// added light stays about as bright. Changes of the setting, of a material, of
/// the HUD flag, of MSAA and of the size show on a running scene.
async fn weighted_transparency(
    opaque_path: awsm_renderer::features::OpaquePath,
    msaa: bool,
    taa: bool,
) -> Result<String> {
    use awsm_renderer::anti_alias::AntiAliasing;
    use awsm_renderer::materials::unlit::UnlitMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialKey};
    use awsm_renderer::meshes::MeshKey;
    use awsm_renderer::post_process::{PostProcessing, ToneMapping};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::transforms::{Transform, TransformKey};
    use awsm_renderer::transparency::Transparency;
    use glam::Vec3;

    type Rgba = [u8; 4];

    fn insert(r: &mut AwsmRenderer, alpha: MaterialAlphaMode, color: [f32; 4]) -> MaterialKey {
        let mut material = UnlitMaterial::new(alpha, false);
        material.base_color_factor = color;
        r.materials.insert(
            Material::Unlit(material),
            &r.textures,
            &r.dynamic_materials,
            &r.extras_pool,
        )
    }
    fn at(z: f32) -> Transform {
        Transform {
            translation: Vec3::new(0.0, 0.0, z),
            ..Transform::IDENTITY
        }
    }
    fn add(r: &mut AwsmRenderer, z: f32, material: MaterialKey) -> Result<(MeshKey, TransformKey)> {
        let transform = r.transforms.insert(at(z), None);
        let quad = RawMeshData {
            positions: vec![
                [-1.0, -1.0, 0.0],
                [1.0, -1.0, 0.0],
                [1.0, 1.0, 0.0],
                [-1.0, 1.0, 0.0],
            ],
            normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
            uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        };
        let mesh = r
            .add_raw_mesh(quad, transform, material)
            .map_err(|e| anyhow!("add_raw_mesh: {e}"))?;
        Ok((mesh, transform))
    }
    /// The pixel in the middle once it has stayed the same for a while.
    async fn settled(
        r: &mut AwsmRenderer,
        canvas: &web_sys::HtmlCanvasElement,
        what: &str,
    ) -> Result<Rgba> {
        const HOLDS: usize = 16;
        let start = now_ms();
        let mut last = [0u8; 4];
        let mut held = 0;
        while now_ms() - start < MATERIAL_WITHOUT_COMMIT_DEADLINE_MS {
            crate::harness::next_frame().await;
            crate::harness::set_camera(r, Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO, 3.0)?;
            r.update_transforms();
            r.render(None).map_err(|e| anyhow!("{what}: render: {e}"))?;
            let pixel = read_canvas_pixel(
                canvas,
                canvas.width() as i32 / 2,
                canvas.height() as i32 / 2,
            )?;
            held = if pixel == last { held + 1 } else { 0 };
            last = pixel;
            if held == HOLDS {
                return Ok(pixel);
            }
        }
        Err(anyhow!("{what}: never settles, last rgba{last:?}"))
    }
    fn difference(a: Rgba, b: Rgba) -> u8 {
        (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap_or(0)
    }
    fn near(what: &str, got: Rgba, want: Rgba) -> Result<()> {
        if difference(got, want) > 2 {
            return Err(anyhow!("{what}: rgba{got:?} instead of rgba{want:?}"));
        }
        Ok(())
    }
    fn differ(what: &str, a: Rgba, b: Rgba) -> Result<()> {
        if difference(a, b) < 25 {
            return Err(anyhow!("{what}: rgba{a:?} and rgba{b:?} should differ"));
        }
        Ok(())
    }

    let forward = opaque_path.is_forward();
    let features = RendererFeatures {
        opaque_path,
        ..Default::default()
    };
    let (mut renderer, canvas) = create_renderer_with_msaa(features, msaa).await?;
    push_validation_scope(&renderer)?;
    let outcome: Result<String> = async {
        let r = &mut renderer;
        let set = |e| anyhow!("setting: {e}");
        r.set_post_processing(PostProcessing {
            tonemapping: ToneMapping::None,
            ..Default::default()
        })
        .await
        .map_err(set)?;
        if taa {
            r.set_anti_aliasing(AntiAliasing::taa(Default::default()))
                .await
                .map_err(set)?;
        }

        let blue = insert(r, MaterialAlphaMode::Opaque, [0.0, 0.0, 1.0, 1.0]);
        let red = insert(r, MaterialAlphaMode::Blend, [1.0, 0.0, 0.0, 0.5]);
        let green = insert(r, MaterialAlphaMode::Blend, [0.0, 1.0, 0.0, 0.5]);
        add(r, 0.0, blue)?;
        let (red_mesh, red_at) = add(r, 1.0, red)?;
        r.commit_load(|_| {}).await.map_err(set)?;
        let one_sorted = settled(r, &canvas, "one layer, sorted").await?;
        r.set_transparency(Transparency::WeightedBlended)
            .await
            .map_err(set)?;
        let one = settled(r, &canvas, "one layer, weighted").await?;
        near("one layer, weighted", one, one_sorted)?;

        // Added live: its pipeline comes with the frames.
        let (green_mesh, _) = add(r, 1.005, green)?;
        let mut pictures = Vec::new();
        for (mode, what) in [
            (Transparency::WeightedBlended, "weighted"),
            (Transparency::Sorted, "sorted"),
            (Transparency::WeightedBlended, "weighted again"),
        ] {
            r.set_transparency(mode).await.map_err(set)?;
            let mut of_mode = Vec::new();
            for z in [1.0, 1.01] {
                r.transforms
                    .set_local(red_at, at(z))
                    .map_err(|e| anyhow!("move: {e}"))?;
                of_mode.push(settled(r, &canvas, what).await?);
            }
            pictures.push((of_mode[0], of_mode[1]));
        }
        let [weighted, sorted, again] = pictures[..] else {
            unreachable!()
        };
        near("weighted, the quads swapped", weighted.1, weighted.0)?;
        differ("sorted, the quads swapped", sorted.0, sorted.1)?;
        near("weighted after sorted", again.0, weighted.0)?;

        // The nearer layer counts more: red far in front, then far behind.
        let mut far = Vec::new();
        for z in [3.5, 0.2] {
            r.transforms
                .set_local(red_at, at(z))
                .map_err(|e| anyhow!("move: {e}"))?;
            far.push(settled(r, &canvas, "red moved").await?);
        }
        if far[0][0] <= far[1][0] || far[0][1] >= far[1][1] {
            return Err(anyhow!("the nearer layer does not count more: {far:?}"));
        }
        // Behind the opaque quad: hidden.
        r.transforms
            .set_local(red_at, at(-1.0))
            .map_err(|e| anyhow!("move: {e}"))?;
        let behind = settled(r, &canvas, "red behind the opaque quad").await?;
        r.set_mesh_hidden(red_mesh, true).map_err(set)?;
        let hidden = settled(r, &canvas, "red hidden").await?;
        near("behind the opaque quad", behind, hidden)?;
        r.set_mesh_hidden(red_mesh, false).map_err(set)?;
        r.transforms
            .set_local(red_at, at(1.01))
            .map_err(|e| anyhow!("move: {e}"))?;

        // A material turned opaque, and back.
        let set_alpha = |r: &mut AwsmRenderer, alpha: MaterialAlphaMode| -> Result<()> {
            let look = insert(r, alpha, [1.0, 0.0, 0.0, 0.5]);
            r.set_mesh_material(red_mesh, look)
                .map_err(|e| anyhow!("set_mesh_material: {e}"))
        };
        if forward {
            set_alpha(r, MaterialAlphaMode::Opaque)?;
            let opaque = settled(r, &canvas, "red turned opaque").await?;
            if opaque[0] < 180 || opaque[2] > 40 {
                return Err(anyhow!("red turned opaque: rgba{opaque:?}"));
            }
        }
        set_alpha(r, MaterialAlphaMode::Blend)?;
        let back = settled(r, &canvas, "red blended again").await?;
        near("red blended again", back, weighted.0)?;

        // Out of the world into the HUD: drawn over the green one, and back. (On
        // the default path a HUD mesh also needs the geometry of an opaque one,
        // which a blended mesh of the world doesn't have.)
        if forward {
            r.set_mesh_hud(red_mesh, true).map_err(set)?;
            let hud = settled(r, &canvas, "red in the HUD").await?;
            differ("red in the HUD", hud, weighted.0)?;
            r.set_mesh_hud(red_mesh, false).map_err(set)?;
            let world = settled(r, &canvas, "red out of the HUD").await?;
            near("red out of the HUD", world, weighted.0)?;
        }

        // New targets.
        if !taa {
            for aa in [msaa, !msaa, msaa] {
                let aa = if aa {
                    AntiAliasing::msaa4()
                } else {
                    AntiAliasing {
                        msaa_sample_count: None,
                        ..Default::default()
                    }
                };
                r.set_anti_aliasing(aa).await.map_err(set)?;
                r.commit_load(|_| {}).await.map_err(set)?;
                let after = settled(r, &canvas, "MSAA changed").await?;
                near("MSAA changed", after, weighted.0)?;
            }
        }
        canvas.set_width(canvas.width() / 2);
        let resized = settled(r, &canvas, "resized").await?;
        near("resized", resized, weighted.0)?;
        r.remove_mesh(green_mesh);
        r.transforms
            .set_local(red_at, at(1.0))
            .map_err(|e| anyhow!("move: {e}"))?;
        let alone = settled(r, &canvas, "one layer again").await?;
        near("one layer again", alone, one_sorted)?;
        r.remove_mesh(red_mesh);

        // Light that is only added: exact alone, and not multiplied by the
        // smoke far behind it.
        let glow = custom_material(
            r,
            "glow",
            MaterialAlphaMode::Blend,
            "return TransparentShadingOutput(vec4<f32>(0.0, 0.3, 0.0, 0.0));",
            None,
        )?;
        let glow = r
            .materials
            .insert(glow, &r.textures, &r.dynamic_materials, &r.extras_pool);
        let (glow, _) = add(r, 4.0, glow)?;
        r.commit_load(|_| {}).await.map_err(set)?;
        let mut lights = Vec::new();
        let smoke = insert(r, MaterialAlphaMode::Blend, [0.0, 0.0, 0.0, 0.5]);
        for with_smoke in [false, true] {
            if with_smoke {
                add(r, 0.6, smoke)?;
            }
            for mode in [Transparency::Sorted, Transparency::WeightedBlended] {
                r.set_transparency(mode).await.map_err(set)?;
                lights.push(settled(r, &canvas, "a glow").await?);
            }
        }
        near("a glow alone", lights[1], lights[0])?;
        if lights[3][1].abs_diff(lights[2][1]) > 30 {
            return Err(anyhow!(
                "a glow in front of smoke: sorted, weighted: {:?}",
                &lights[2..]
            ));
        }
        r.remove_mesh(glow);

        // A black bar in front of black smoke and a white wall: its edge is not
        // brighter than when sorted.
        let white = insert(r, MaterialAlphaMode::Opaque, [1.0; 4]);
        let black = insert(r, MaterialAlphaMode::Opaque, [0.0, 0.0, 0.0, 1.0]);
        let dense = insert(r, MaterialAlphaMode::Blend, [0.0, 0.0, 0.0, 0.9]);
        add(r, 0.5, white)?;
        add(r, 0.7, dense)?;
        r.commit_load(|_| {}).await.map_err(set)?;
        let smoke = settled(r, &canvas, "smoke").await?;
        let (_, bar) = add(r, 2.0, black)?;
        r.transforms
            .set_local(
                bar,
                Transform {
                    scale: Vec3::new(0.15, 0.4, 1.0),
                    rotation: glam::Quat::from_rotation_z(0.2),
                    ..at(2.0)
                },
            )
            .map_err(|e| anyhow!("move: {e}"))?;
        r.commit_load(|_| {}).await.map_err(set)?;
        let mut brightest = Vec::new();
        for mode in [Transparency::Sorted, Transparency::WeightedBlended] {
            r.set_transparency(mode).await.map_err(set)?;
            let inside = settled(r, &canvas, "a bar").await?;
            if inside[0] > 5 || smoke[0] < 40 {
                return Err(anyhow!("a bar {inside:?} in front of smoke {smoke:?}"));
            }
            let pixels = read_canvas(&canvas)?;
            let width = canvas.width() as usize;
            let (x, y) = (width / 2, canvas.height() as usize / 2);
            brightest.push(
                (y - 30..y + 30)
                    .flat_map(|y| (x - 30..x + 30).map(move |x| (y * width + x) * 4))
                    .map(|i| pixels[i])
                    .max()
                    .unwrap_or(0),
            );
        }
        // On the forward path the edge is clean. On the other one the opaque
        // picture is resolved before anything blended is drawn, so it isn't.
        let limit = if forward { smoke[0] } else { brightest[0] };
        if brightest[1] > limit + 4 {
            return Err(anyhow!(
                "an edge in front of smoke {smoke:?} shines: sorted, weighted: {brightest:?}"
            ));
        }
        Ok(format!(
            "swapped by a hair: weighted {:?} / {:?}, sorted {:?} / {:?}",
            weighted.0, weighted.1, sorted.0, sorted.1
        ))
    }
    .await;
    let validation = pop_validation_scope(&renderer).await;
    crate::harness::destroy_renderer(renderer);
    match (outcome, validation?) {
        (Err(err), Some(message)) => Err(anyhow!("{err}; GPU validation error: {message}")),
        (Err(err), None) => Err(err),
        (Ok(_), Some(message)) => Err(anyhow!("GPU validation error: {message}")),
        (Ok(detail), None) => Ok(detail),
    }
}

/// Check 26 — `forward-live-changes`. On the forward path every mesh has a
/// pipeline of its own, made for its material and vertex layout. After the
/// commit a scene can change without another one, and each change has to show:
/// meshes added one at a time, another material family, a material turned
/// transparent or alpha-tested, a normal map for a material that had none, a
/// mesh turned instanced. A mesh still waiting for its commit must not stop the
/// frame. All of it again with the depth prepass, which must hide none of it.
///
/// Read from the middle of the canvas, under a WebGPU validation scope.
async fn forward_live_changes(msaa: bool, prepass: bool) -> Result<String> {
    use awsm_renderer::features::OpaquePath;
    use awsm_renderer::lights::Light;
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::toon::ToonMaterial;
    use awsm_renderer::materials::unlit::UnlitMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialKey};
    use awsm_renderer::meshes::MeshKey;
    use awsm_renderer::raw_mesh::AddMeshOpts;
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::transforms::Transform;
    use awsm_renderer_core::pipeline::primitive::FrontFace;
    use glam::Vec3;

    const EYE: Vec3 = Vec3::new(0.0, 0.0, 6.0);

    fn unlit(color: [f32; 4]) -> Material {
        let mut material = UnlitMaterial::new(MaterialAlphaMode::Opaque, false);
        material.base_color_factor = color;
        Material::Unlit(material)
    }
    fn insert(renderer: &mut AwsmRenderer, material: Material) -> MaterialKey {
        renderer.materials.insert(
            material,
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        )
    }
    fn quad(half: f32) -> RawMeshData {
        RawMeshData {
            positions: vec![
                [-half, -half, 0.0],
                [half, -half, 0.0],
                [half, half, 0.0],
                [-half, half, 0.0],
            ],
            normals: Some(vec![[0.0, 0.0, 1.0]; 4]),
            uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        }
    }
    fn at(z: f32) -> Transform {
        Transform {
            translation: Vec3::new(0.0, 0.0, z),
            ..Transform::IDENTITY
        }
    }
    fn add(renderer: &mut AwsmRenderer, z: f32, material: MaterialKey) -> Result<MeshKey> {
        let transform = renderer.transforms.insert(at(z), None);
        renderer
            .add_raw_mesh(quad(1.0), transform, material)
            .map_err(|e| anyhow!("add_raw_mesh: {e}"))
    }
    /// Draws until channel `strongest` has stood out in the middle for a while.
    async fn shows(
        renderer: &mut AwsmRenderer,
        canvas: &web_sys::HtmlCanvasElement,
        what: &str,
        strongest: usize,
    ) -> Result<()> {
        const HOLDS: usize = 12;
        let start = now_ms();
        let mut pixel = [0u8; 4];
        let mut held = 0;
        while now_ms() - start < MATERIAL_WITHOUT_COMMIT_DEADLINE_MS {
            crate::harness::next_frame().await;
            crate::harness::set_camera(renderer, EYE, Vec3::ZERO, 3.0)?;
            renderer.update_transforms();
            renderer
                .render(None)
                .map_err(|e| anyhow!("{what}: render: {e}"))?;
            pixel = read_canvas_pixel(
                canvas,
                canvas.width() as i32 / 2,
                canvas.height() as i32 / 2,
            )?;
            if (0..3).all(|i| i == strongest || pixel[strongest] > pixel[i].saturating_add(60)) {
                held += 1;
                if held == HOLDS {
                    return Ok(());
                }
            } else {
                held = 0;
            }
        }
        Err(anyhow!(
            "{what}: does not show, the middle is rgba{pixel:?}"
        ))
    }

    let features = RendererFeatures {
        opaque_path: OpaquePath::Forward,
        forward_depth_prepass: prepass,
        ..Default::default()
    };
    let (mut renderer, canvas) = create_renderer_with_msaa(features, msaa).await?;
    push_validation_scope(&renderer)?;
    const RED: usize = 0;
    const GREEN: usize = 1;
    const BLUE: usize = 2;
    let outcome: Result<()> = async {
        let r = &mut renderer;
        let red = insert(r, unlit([1.0, 0.0, 0.0, 1.0]));
        let green = insert(r, unlit([0.0, 1.0, 0.0, 1.0]));
        let blue = insert(r, unlit([0.0, 0.0, 1.0, 1.0]));
        add(r, 0.0, blue)?;
        r.commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        shows(r, &canvas, "the committed quad", BLUE).await?;

        add(r, 0.1, red)?;
        shows(r, &canvas, "the first quad added live", RED).await?;
        let front = add(r, 0.2, green)?;
        shows(r, &canvas, "the second quad added live", GREEN).await?;

        let mut glowing = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
        glowing.base_color_factor = [0.0, 0.0, 0.0, 1.0];
        glowing.emissive_factor = [0.0, 0.0, 1.0];
        let glowing = insert(r, Material::Pbr(Box::new(glowing)));
        r.set_mesh_material(front, glowing)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "unlit to PBR", BLUE).await?;

        // Gone, so that the red quad behind it shows.
        r.update_material(glowing, |material| {
            let mut clear = PbrMaterial::new(MaterialAlphaMode::Blend, false);
            clear.base_color_factor = [0.0; 4];
            *material = Material::Pbr(Box::new(clear));
        });
        shows(r, &canvas, "opaque to fully transparent", RED).await?;

        r.set_mesh_material(front, green)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "back to unlit", GREEN).await?;
        r.enable_mesh_instancing_opaque(front, &[at(0.0), at(0.1)])
            .map_err(|e| anyhow!("enable_mesh_instancing_opaque: {e}"))?;
        shows(r, &canvas, "turned instanced", GREEN).await?;

        let mut cut = ToonMaterial::new(MaterialAlphaMode::Mask { cutoff: 0.5 }, false);
        cut.base_color_factor = [0.0, 1.0, 0.0, 0.0];
        let cut = insert(r, Material::Toon(Box::new(cut)));
        r.set_mesh_material(front, cut)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "a toon cutout", RED).await?;

        // Custom cutouts: a hole in the middle, then one beside it, by an alpha
        // WGSL that reads only what this path has.
        for (name, alpha, strongest) in [
            ("a custom cutout, cut", "abs(input.uv.x - 0.5)", RED),
            (
                "a custom cutout, whole",
                "1.0 - abs(input.uv.x - 0.5)",
                GREEN,
            ),
        ] {
            let cut = custom_cutout(r, name, alpha)?;
            let cut = insert(r, cut);
            r.set_mesh_material(front, cut)
                .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
            shows(r, &canvas, name, strongest).await?;
        }
        r.remove_mesh(front);

        // Two looks of one shader: the mesh is there in the very next frame.
        let front = add(r, 0.25, green)?;
        shows(r, &canvas, "a quad to swap", GREEN).await?;
        for (look, strongest) in [(blue, BLUE), (green, GREEN)] {
            r.set_mesh_material(front, look)
                .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
            r.render(None).map_err(|e| anyhow!("render: {e}"))?;
            let pixel = read_canvas_pixel(
                &canvas,
                canvas.width() as i32 / 2,
                canvas.height() as i32 / 2,
            )?;
            if !(0..3).all(|i| i == strongest || pixel[strongest] > pixel[i].saturating_add(60)) {
                return Err(anyhow!("a swapped look misses a frame, rgba{pixel:?}"));
            }
        }
        // The old material is gone before the swap: nothing of it is kept.
        let gone = custom_cutout(r, "gone", "1.0")?;
        let gone = insert(r, gone);
        r.set_mesh_material(front, gone)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "a custom material", GREEN).await?;
        r.remove_material(gone);
        let mut plain = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
        plain.base_color_factor = [0.0, 0.0, 0.0, 1.0];
        plain.emissive_factor = [0.0, 0.0, 1.0];
        let plain = insert(r, Material::Pbr(Box::new(plain)));
        r.set_mesh_material(front, plain)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "after a removed material", BLUE).await?;
        r.remove_mesh(front);

        // Mirrored by its transform, and one-sided: its front still faces us.
        let mirrored = r.register_geometry(quad(1.0).into_geometry_source(FrontFace::Cw));
        let transform = r.transforms.insert(
            Transform {
                scale: Vec3::new(-1.0, 1.0, 1.0),
                ..at(0.3)
            },
            None,
        );
        let mirrored = r
            .add_mesh(mirrored, green, transform, AddMeshOpts::default())
            .map_err(|e| anyhow!("add_mesh: {e}"))?;
        r.commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        shows(r, &canvas, "a mirrored quad", GREEN).await?;
        r.remove_mesh(mirrored);

        // Declared, not committed: it is not there yet, and the frame goes on.
        let geometry = r.register_geometry(quad(1.0).into_geometry_source(FrontFace::Ccw));
        let transform = r.transforms.insert(at(0.5), None);
        r.add_mesh(geometry, blue, transform, AddMeshOpts::default())
            .map_err(|e| anyhow!("add_mesh: {e}"))?;
        shows(r, &canvas, "a mesh that waits for its commit", RED).await?;
        r.commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        shows(r, &canvas, "after its commit", BLUE).await?;

        // A material that doesn't compile: replaced before the error arrives, and
        // kept while something else is added.
        // (Outside the validation scope: its shader is an error by intention.)
        if let Some(message) = pop_validation_scope(r).await? {
            return Err(anyhow!("GPU validation error: {message}"));
        }
        push_validation_scope(r)?;
        let broken = broken_custom_material(r)?;
        let broken = insert(r, broken);
        let front = add(r, 0.52, broken)?;
        crate::harness::next_frame().await;
        r.render(None).map_err(|e| anyhow!("render: {e}"))?;
        r.set_mesh_material(front, red)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "a broken material, replaced", RED).await?;
        r.set_mesh_material(front, broken)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;
        shows(r, &canvas, "a broken material", BLUE).await?;
        let mut striped = PbrMaterial::new(MaterialAlphaMode::Opaque, true);
        striped.base_color_factor = [0.0, 0.0, 0.0, 1.0];
        striped.emissive_factor = [0.0, 1.0, 0.0];
        let striped = insert(r, Material::Pbr(Box::new(striped)));
        add(r, 0.54, striped)?;
        shows(r, &canvas, "added beside a broken material", GREEN).await?;
        r.remove_mesh(front);
        pop_validation_scope(r).await?;
        push_validation_scope(r)?;

        // Lit red from the front, until a normal map turns the surface away.
        // Its first pipeline was made without tangents and normal map.
        let normal_map = tilted_normal_map(r)?;
        let light = r
            .insert_light(
                Light::Directional {
                    color: [1.0, 0.0, 0.0],
                    intensity: 20.0,
                    direction: [0.0, 0.0, -1.0],
                    volumetric_intensity: 0.0,
                },
                None,
            )
            .map_err(|e| anyhow!("insert_light: {e}"))?;
        r.commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        let mut lit = PbrMaterial::new(MaterialAlphaMode::Opaque, true);
        lit.base_color_factor = [1.0, 0.0, 0.0, 1.0];
        lit.metallic_factor = 0.0;
        lit.roughness_factor = 1.0;
        lit.emissive_factor = [0.0, 0.0, 0.25];
        let lit = insert(r, Material::Pbr(Box::new(lit)));
        let front = add(r, 0.56, lit)?;
        shows(r, &canvas, "a lit quad", RED).await?;
        r.update_material(lit, |material| {
            if let Material::Pbr(material) = material {
                material.normal_tex = Some(normal_map.clone());
            }
        });
        // Drawn with the old pipeline until the new one is there: never missing,
        // which would show the green quad behind it.
        r.render(None).map_err(|e| anyhow!("render: {e}"))?;
        let pixel = read_canvas_pixel(
            &canvas,
            canvas.width() as i32 / 2,
            canvas.height() as i32 / 2,
        )?;
        if pixel[RED] < pixel[GREEN].saturating_add(40) {
            return Err(anyhow!(
                "a quad that gets a normal map misses a frame, rgba{pixel:?}"
            ));
        }
        shows(r, &canvas, "its normal map, added live", BLUE).await?;
        r.remove_mesh(front);
        r.remove_light(light);

        // A pipeline that is still compiling when the MSAA mode changes is for
        // the old one. A fresh feature set, so that it does have to compile.
        let mut late = PbrMaterial::new(MaterialAlphaMode::Opaque, true);
        late.base_color_factor = [0.0, 0.0, 0.0, 1.0];
        late.emissive_factor = [1.0, 0.0, 0.0];
        late.clearcoat = Some(awsm_renderer::materials::pbr::PbrMaterialClearCoat {
            tex: None,
            factor: 1.0,
            roughness_tex: None,
            roughness_factor: 1.0,
            normal_tex: None,
            normal_scale: 1.0,
        });
        let late = insert(r, Material::Pbr(Box::new(late)));
        add(r, 0.6, late)?;
        crate::harness::next_frame().await;
        r.render(None).map_err(|e| anyhow!("render: {e}"))?;
        let mut other = r.anti_aliasing.clone();
        other.msaa_sample_count = if msaa { None } else { Some(4) };
        r.set_anti_aliasing(other)
            .await
            .map_err(|e| anyhow!("set_anti_aliasing: {e}"))?;
        r.commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        shows(r, &canvas, "added right before an MSAA change", RED).await
    }
    .await;
    let error = pop_validation_scope(&renderer).await;
    destroy_renderer(renderer);
    outcome?;
    if let Some(message) = error? {
        return Err(anyhow!("GPU validation error: {message}"));
    }
    Ok(
        "meshes added, materials swapped and edited, instancing, a cutout, a mirrored mesh, a broken material, a normal map, an MSAA change: all as they should"
            .to_string(),
    )
}

/// What a quad of [`same_on_both_paths`] has besides the plain material.
struct PathCase {
    name: &'static str,
    /// Vertex normals that lean far apart, as on a small round thing, with a strong
    /// lamp right in front. Only its middle counts. Without the smoothing the highlight
    /// is too small to see.
    round: bool,
    edit: fn(&mut awsm_renderer::materials::pbr::PbrMaterial, &PathTextures),
}

struct PathTextures {
    /// Smooth and not metallic, many texels to a pixel.
    fine: awsm_renderer::materials::MaterialTexture,
    /// One texel each.
    orange: awsm_renderer::materials::MaterialTexture,
    dark: awsm_renderer::materials::MaterialTexture,
    tilted: awsm_renderer::materials::MaterialTexture,
}

/// Check 30 — `same-on-both-paths`. A material has to look the same on the visibility
/// path and on the forward path. Draws a row of quads on each, one for the
/// smoothing of shiny detail by texture, one for that by curvature, one per detail
/// map, and compares the mean colour of every quad. Each has to differ from the
/// plain one too, or the check would show nothing.
async fn same_on_both_paths(msaa: bool) -> Result<String> {
    use awsm_renderer::features::OpaquePath;
    use awsm_renderer::materials::pbr::{PbrMaterial, PbrMaterialSecondaryMaps};
    use awsm_renderer::materials::MaterialAlphaMode;

    /// The largest difference of a channel between the paths, of 255.
    const SAME: f32 = 4.0;
    /// The smallest difference to the plain quad that counts as one.
    const OTHER: f32 = 10.0;

    fn detail(material: &mut PbrMaterial) -> &mut PbrMaterialSecondaryMaps {
        material
            .secondary_maps
            .insert(PbrMaterialSecondaryMaps::default())
    }
    let cases = [
        PathCase {
            name: "plain",
            round: false,
            edit: |_, _| {},
        },
        PathCase {
            name: "a fine roughness texture",
            round: false,
            edit: |m, t| {
                m.roughness_factor = 1.0;
                m.metallic_roughness_tex = Some(t.fine.clone());
            },
        },
        PathCase {
            name: "a round shiny thing",
            round: true,
            edit: |m, _| {
                m.metallic_factor = 1.0;
                m.roughness_factor = 0.05;
            },
        },
        PathCase {
            name: "detail base colour",
            round: false,
            edit: |m, t| {
                let detail = detail(m);
                detail.base_color_tex = Some(t.orange.clone());
                detail.base_color_strength = 1.0;
            },
        },
        PathCase {
            name: "detail metallic-roughness",
            round: false,
            edit: |m, t| {
                let detail = detail(m);
                detail.metallic_roughness_tex = Some(t.dark.clone());
                detail.metallic_roughness_strength = 1.0;
            },
        },
        PathCase {
            name: "detail normal",
            round: false,
            edit: |m, t| {
                let detail = detail(m);
                detail.normal_tex = Some(t.tilted.clone());
                detail.normal_strength = 1.0;
            },
        },
        PathCase {
            name: "detail occlusion",
            round: false,
            edit: |m, t| {
                let detail = detail(m);
                detail.occlusion_tex = Some(t.dark.clone());
                detail.occlusion_strength = 1.0;
            },
        },
        PathCase {
            name: "detail base colour, blended",
            round: false,
            edit: |m, t| {
                let mut blended = PbrMaterial::new(MaterialAlphaMode::Blend, false);
                blended.base_color_factor = m.base_color_factor;
                blended.metallic_factor = m.metallic_factor;
                blended.roughness_factor = m.roughness_factor;
                *m = blended;
                let detail = detail(m);
                detail.base_color_tex = Some(t.orange.clone());
                detail.base_color_strength = 1.0;
            },
        },
        PathCase {
            name: "detail emissive",
            round: false,
            edit: |m, t| {
                let detail = detail(m);
                detail.emissive_tex = Some(t.orange.clone());
                detail.emissive_strength = 0.5;
            },
        },
    ];

    let visibility = path_case_colors(OpaquePath::Visibility, msaa, &cases).await?;
    let forward = path_case_colors(OpaquePath::Forward, msaa, &cases).await?;
    let apart = |a: &[f32; 3], b: &[f32; 3]| {
        a.iter()
            .zip(b)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max)
    };
    let (mut wrong, mut seen) = (Vec::new(), Vec::new());
    for (i, case) in cases.iter().enumerate() {
        let (v, f) = (&visibility[i], &forward[i]);
        let line = format!("{}: {v:.1?} and {f:.1?}", case.name);
        if apart(v, f) > SAME || (i > 0 && apart(v, &visibility[0]) < OTHER) {
            wrong.push(line.clone());
        }
        seen.push(line);
    }
    if !wrong.is_empty() {
        return Err(anyhow!(
            "visibility and forward differ, or a case does nothing: {} (all: {})",
            wrong.join("; "),
            seen.join("; ")
        ));
    }
    Ok(seen.join("; "))
}

/// The mean colour of each quad of [`same_on_both_paths`], drawn on `path`.
async fn path_case_colors(
    path: awsm_renderer::features::OpaquePath,
    msaa: bool,
    cases: &[PathCase],
) -> Result<Vec<[f32; 3]>> {
    use awsm_renderer::lights::Light;
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};
    use awsm_renderer::raw_mesh::RawMeshData;
    use awsm_renderer::transforms::Transform;
    use awsm_renderer_core::texture::mipmap::MipmapTextureKind as Kind;
    use glam::{Mat4, Vec3};

    const HALF: f32 = 0.42;
    const EYE: Vec3 = Vec3::new(0.0, 0.0, 7.0);
    const RADIUS: f32 = 3.0;
    const COLUMNS: usize = 4;

    let features = RendererFeatures {
        opaque_path: path,
        ..Default::default()
    };
    let (mut renderer, canvas) = create_renderer_with_msaa(features, msaa).await?;
    push_validation_scope(&renderer)?;
    let outcome: Result<Vec<[f32; 3]>> = async {
        let r = &mut renderer;
        const FINE: u32 = 1024;
        let fine: Vec<u8> = [255, 30, 0, 255].repeat((FINE * FINE) as usize);
        let textures = PathTextures {
            fine: small_texture(r, &fine, FINE, Kind::MetallicRoughness)?,
            orange: small_texture(r, &[255, 110, 20, 255], 1, Kind::Albedo)?,
            dark: small_texture(r, &[20, 20, 255, 255], 1, Kind::MetallicRoughness)?,
            tilted: small_texture(r, &[230, 200, 200, 255], 1, Kind::Normal)?,
        };
        r.insert_light(
            Light::Directional {
                color: [1.0, 1.0, 1.0],
                intensity: 1.5,
                direction: [-0.05, -0.08, -1.0],
                volumetric_intensity: 0.0,
            },
            None,
        )
        .map_err(|e| anyhow!("insert_light: {e}"))?;
        let mut centers = Vec::new();
        for (i, case) in cases.iter().enumerate() {
            let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
            pbr.base_color_factor = [0.3, 0.3, 0.3, 1.0];
            pbr.metallic_factor = 0.0;
            pbr.roughness_factor = 0.45;
            (case.edit)(&mut pbr, &textures);
            let key = r.materials.insert(
                Material::Pbr(Box::new(pbr)),
                &r.textures,
                &r.dynamic_materials,
                &r.extras_pool,
            );
            let center = Vec3::new(
                (i % COLUMNS) as f32 - (COLUMNS as f32 - 1.0) * 0.5,
                1.0 - (i / COLUMNS) as f32,
                0.0,
            );
            let transform = r.transforms.insert(
                Transform {
                    translation: center,
                    ..Transform::IDENTITY
                },
                None,
            );
            let corners = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0f32]];
            let lean = if case.round { 3.0 } else { 0.0 };
            let quad = RawMeshData {
                positions: corners.map(|[x, y]| [x * HALF, y * HALF, 0.0]).to_vec(),
                normals: Some(
                    corners
                        .map(|[x, y]| Vec3::new(x * lean, y * lean, 1.0).normalize().into())
                        .to_vec(),
                ),
                uv_sets: vec![vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]],
                indices: vec![0, 1, 2, 0, 2, 3],
                ..Default::default()
            };
            r.add_raw_mesh(quad, transform, key)
                .map_err(|e| anyhow!("add_raw_mesh({}): {e}", case.name))?;
            centers.push((center, if case.round { 0.3 } else { 0.9 }));
            if case.round {
                // Reaches none of the other quads.
                let lamp = Light::Point {
                    color: [1.0, 1.0, 1.0],
                    intensity: 100.0,
                    position: (center + Vec3::Z * 0.5).into(),
                    range: 0.6,
                    volumetric_intensity: 0.0,
                };
                r.insert_light(lamp, None)
                    .map_err(|e| anyhow!("insert_light: {e}"))?;
            }
        }
        r.commit_load(|_| {})
            .await
            .map_err(|e| anyhow!("commit_load: {e}"))?;
        run_frames(r, Vec3::ZERO, RADIUS, 20, |_| EYE).await?;
        // The last frame is read back in the task that drew it.
        crate::harness::next_frame().await;
        crate::harness::set_camera(r, EYE, Vec3::ZERO, RADIUS)?;
        r.update_transforms();
        r.render(None).map_err(|e| anyhow!("render: {e}"))?;
        let frame = read_canvas(&canvas)?;
        let (width, height) = (canvas.width() as usize, canvas.height() as usize);
        let view_proj = Mat4::perspective_rh(
            45.0_f32.to_radians(),
            width as f32 / height as f32,
            0.1,
            100.0,
        ) * Mat4::look_at_rh(EYE, Vec3::ZERO, Vec3::Y);
        let pixel = |p: Vec3| {
            let clip = view_proj * p.extend(1.0);
            (
                ((clip.x / clip.w * 0.5 + 0.5) * width as f32) as usize,
                ((0.5 - clip.y / clip.w * 0.5) * height as f32) as usize,
            )
        };
        Ok(centers
            .into_iter()
            .map(|(center, part)| {
                let inside = Vec3::new(HALF, -HALF, 0.0) * part;
                let ((x0, y0), (x1, y1)) = (pixel(center - inside), pixel(center + inside));
                let mut sum = [0.0f32; 3];
                for y in y0..y1 {
                    for x in x0..x1 {
                        for (i, sum) in sum.iter_mut().enumerate() {
                            *sum += frame[(y * width + x) * 4 + i] as f32;
                        }
                    }
                }
                sum.map(|sum| sum / ((x1 - x0) * (y1 - y0)) as f32)
            })
            .collect())
    }
    .await;
    let error = pop_validation_scope(&renderer).await;
    destroy_renderer(renderer);
    let colors = outcome?;
    match error? {
        Some(message) => Err(anyhow!("GPU validation error: {message}")),
        None => Ok(colors),
    }
}

/// A square texture from raw RGBA. Colours are sRGB, the rest is data.
fn small_texture(
    renderer: &mut AwsmRenderer,
    rgba: &[u8],
    size: u32,
    mipmap_kind: awsm_renderer_core::texture::mipmap::MipmapTextureKind,
) -> Result<awsm_renderer::materials::MaterialTexture> {
    use awsm_renderer_core::texture::mipmap::MipmapTextureKind;
    use awsm_renderer_core::texture::texture_pool::TextureColorInfo;
    let sampler = renderer
        .textures
        .get_sampler_key(&renderer.gpu, Default::default())
        .map_err(|e| anyhow!("sampler: {e}"))?;
    let color = TextureColorInfo {
        srgb_to_linear: matches!(mipmap_kind, MipmapTextureKind::Albedo),
        mipmap_kind,
        premultiplied_alpha: Some(false),
    };
    let key = renderer
        .textures
        .add_image_rgba_raw(rgba, size, size, sampler, color)
        .map_err(|e| anyhow!("texture: {e}"))?;
    Ok(awsm_renderer::materials::MaterialTexture {
        key,
        sampler_key: Some(sampler),
        uv_index: Some(0),
        transform_key: None,
    })
}

/// A normal map of one texel that turns the normal along the tangent.
fn tilted_normal_map(
    renderer: &mut AwsmRenderer,
) -> Result<awsm_renderer::materials::MaterialTexture> {
    use awsm_renderer_core::texture::mipmap::MipmapTextureKind;
    small_texture(
        renderer,
        &[255, 128, 128, 255],
        1,
        MipmapTextureKind::Normal,
    )
}

/// A registered custom material whose WGSL names something that doesn't exist.
fn broken_custom_material(
    renderer: &mut AwsmRenderer,
) -> Result<awsm_renderer::materials::Material> {
    use awsm_renderer::dynamic_materials::MaterialRegistration;
    use awsm_renderer::materials::MaterialAlphaMode;
    use awsm_renderer_materials::dynamic::DynamicMaterial;

    let shader_id = renderer
        .register_material(MaterialRegistration {
            name: "broken".to_string(),
            alpha_mode: MaterialAlphaMode::Opaque,
            double_sided: false,
            layout: Default::default(),
            layout_hash: 1,
            wgsl_fragment: "return OpaqueShadingOutput(there_is_no_such_thing(input), 1.0);"
                .to_string(),
            wgsl_hash: 1,
            buffer_defaults: Vec::new(),
            uniform_defaults: Vec::new(),
            shader_includes: Default::default(),
            fragment_inputs: Default::default(),
            alpha_wgsl: None,
            wgsl_vertex: None,
            wgsl_helpers: None,
        })
        .map_err(|e| anyhow!("register_material: {e}"))?;
    Ok(awsm_renderer::materials::Material::Custom(Box::new(
        DynamicMaterial {
            shader_id,
            alpha_mode: MaterialAlphaMode::Opaque,
            double_sided: false,
            uniform_overridden: Vec::new(),
            values: Vec::new(),
            textures: Vec::new(),
            buffers: Vec::new(),
        },
    )))
}

/// A green custom MASK material (cutoff 0.5) with `alpha` as its alpha WGSL.
fn custom_cutout(
    renderer: &mut AwsmRenderer,
    name: &str,
    alpha: &str,
) -> Result<awsm_renderer::materials::Material> {
    custom_material(
        renderer,
        name,
        awsm_renderer::materials::MaterialAlphaMode::Mask { cutoff: 0.5 },
        "return OpaqueShadingOutput(vec3<f32>(0.0, 1.0, 0.0), 1.0);",
        Some(format!("return {alpha};")),
    )
}

/// A custom material without uniforms or textures.
fn custom_material(
    renderer: &mut AwsmRenderer,
    name: &str,
    alpha_mode: awsm_renderer::materials::MaterialAlphaMode,
    fragment: &str,
    alpha_wgsl: Option<String>,
) -> Result<awsm_renderer::materials::Material> {
    use awsm_renderer::dynamic_materials::MaterialRegistration;
    use awsm_renderer_materials::dynamic::DynamicMaterial;
    let shader_id = renderer
        .register_material(MaterialRegistration {
            name: name.to_string(),
            alpha_mode,
            double_sided: false,
            layout: Default::default(),
            layout_hash: 1,
            wgsl_fragment: fragment.to_string(),
            wgsl_hash: 1,
            buffer_defaults: Vec::new(),
            uniform_defaults: Vec::new(),
            shader_includes: Default::default(),
            fragment_inputs: Default::default(),
            alpha_wgsl,
            wgsl_vertex: None,
            wgsl_helpers: None,
        })
        .map_err(|e| anyhow!("register_material: {e}"))?;
    Ok(awsm_renderer::materials::Material::Custom(Box::new(
        DynamicMaterial {
            shader_id,
            alpha_mode,
            double_sided: false,
            uniform_overridden: Vec::new(),
            values: Vec::new(),
            textures: Vec::new(),
            buffers: Vec::new(),
        },
    )))
}

/// How long `material-without-commit` gives a newly assigned material to
/// shade. On a renderer that compiles its kernel lazily that is a cold kernel
/// compile; the bug this locks is "never".
const MATERIAL_WITHOUT_COMMIT_DEADLINE_MS: f64 = 30_000.0;

/// Check 12 — `material-without-commit`. A kernel (the per-bucket opaque
/// shading pipeline) is compiled only for the buckets some material shades
/// through; `commit_load` settles that for everything loaded through it. A
/// running scene can also be handed a material of a bucket that has no kernel
/// yet, with no commit — an embedder that inserts a material and assigns it
/// with `set_mesh_material`:
///
/// - the scene's first material of a family (here Unlit), and
/// - any newly inserted PBR material, which shades through the canonical PBR
///   bucket until a commit routes it to its feature-set variant.
///
/// Both must shade, on their own, within a kernel compile.
///
/// Locks the regression where they did not: the mesh's pixels were left
/// unshaded until the next `commit_load`.
async fn material_without_commit(origin: &str, msaa: bool) -> Result<String> {
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::unlit::UnlitMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode};

    let bundle_base = format!("{origin}/{PICK_SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let features = RendererFeatures {
        picking: true,
        ..base_features()
    };
    let (mut renderer, canvas) = create_renderer_with_msaa(features, msaa).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
    load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    let eye = orbit_eye(center, radius, 2.2, 0.8);
    run_frames(&mut renderer, center, radius, 3, |_| eye).await?;
    let (x, y, mesh_key, double_sided) = opaque_pbr_pick_target(&mut renderer, &canvas).await?;

    // Unlit magenta, then PBR emitting pure green: each is unmistakable at the
    // pixel whatever the scene's lighting and tone mapping do.
    let mut unlit = UnlitMaterial::new(MaterialAlphaMode::Opaque, double_sided);
    unlit.base_color_factor = [1.0, 0.0, 1.0, 1.0];
    let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, double_sided);
    pbr.base_color_factor = [0.0, 0.0, 0.0, 1.0];
    pbr.emissive_factor = [0.0, 1.0, 0.0];
    fn is_magenta([r, g, b, _]: [u8; 4]) -> bool {
        r > g.saturating_add(60) && b > g.saturating_add(60)
    }
    fn is_green([r, g, b, _]: [u8; 4]) -> bool {
        g > r.saturating_add(60) && g > b.saturating_add(60)
    }
    type Shows = fn([u8; 4]) -> bool;
    let steps: [(&str, Material, Shows); 2] = [
        ("unlit magenta", Material::Unlit(unlit), is_magenta),
        ("PBR emissive green", Material::Pbr(Box::new(pbr)), is_green),
    ];

    let mut detail = Vec::new();
    for (label, material, shows) in steps {
        let key = renderer.materials.insert(
            material,
            &renderer.textures,
            &renderer.dynamic_materials,
            &renderer.extras_pool,
        );
        renderer
            .set_mesh_material(mesh_key, key)
            .map_err(|e| anyhow!("set_mesh_material: {e}"))?;

        let start = now_ms();
        let mut frames = 0usize;
        let mut pixel = [0u8; 4];
        let mut shaded = false;
        while now_ms() - start < MATERIAL_WITHOUT_COMMIT_DEADLINE_MS {
            crate::harness::next_frame().await;
            crate::harness::set_camera(&mut renderer, eye, center, radius)?;
            renderer.update_transforms();
            renderer.render(None).map_err(|e| anyhow!("render: {e}"))?;
            frames += 1;
            pixel = read_canvas_pixel(&canvas, x, y)?;
            if shows(pixel) {
                shaded = true;
                break;
            }
        }
        let elapsed_ms = now_ms() - start;
        if !shaded {
            destroy_renderer(renderer);
            return Err(anyhow!(
                "{label}: assigned with no commit and still not shaded after {frames} frames ({:.1}s) — pixel ({x},{y}) is rgba{pixel:?}",
                elapsed_ms / 1000.0
            ));
        }
        detail.push(format!(
            "{label} shaded after {frames} frames ({elapsed_ms:.0}ms), rgba{pixel:?}"
        ));
    }
    destroy_renderer(renderer);
    Ok(format!("no commit: {}", detail.join("; ")))
}

/// How long `mask-without-commit` waits for the lazily compiled masked
/// variants. A cold compile of them is a second or two; the bug this locks is
/// "never".
const MASK_WITHOUT_COMMIT_DEADLINE_MS: f64 = 30_000.0;

/// Check 11 — `mask-without-commit`. The masked (alpha-tested) geometry and
/// shadow pipelines are compiled only for the built-in families that have an
/// alpha-tested material; `commit_load` does that for everything loaded
/// through it. A running scene can also GAIN its first one with no commit —
/// an embedder editing materials live (`update_material`, or a new material
/// assigned with `set_mesh_material`). The render loop must then compile that
/// family's variants itself and cut the mesh out once they land.
///
/// Locks the regression where it did not: the mesh drew solid until the next
/// `commit_load`, however long that took.
///
/// End to end, through the picker: a visible opaque PBR mesh is given a
/// material that is alpha-tested and fully below its cutoff, so cut out means
/// gone — the pick at its pixel must stop returning it.
async fn mask_without_commit(origin: &str, msaa: bool) -> Result<String> {
    use awsm_renderer::materials::pbr::PbrMaterial;
    use awsm_renderer::materials::{Material, MaterialAlphaMode, MaterialShaderId};
    use awsm_renderer::picker::PickResult;

    let bundle_base = format!("{origin}/{PICK_SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let features = RendererFeatures {
        picking: true,
        ..base_features()
    };
    let (mut renderer, canvas) = create_renderer_with_msaa(features, msaa).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
    load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    let eye = orbit_eye(center, radius, 2.2, 0.8);
    run_frames(&mut renderer, center, radius, 3, |_| eye).await?;

    let targets = awsm_renderer::render_passes::geometry::pipeline::GeometryTargets::from_aa(
        &renderer.anti_aliasing,
        &renderer.render_textures.formats,
    );
    let has_geometry_variant = |renderer: &AwsmRenderer| {
        renderer
            .render_passes
            .geometry
            .masked_pipelines
            .has_variant(targets, MaterialShaderId::PBR)
    };
    if has_geometry_variant(&renderer) {
        return Err(anyhow!(
            "{PICK_SCENE} already has an alpha-tested PBR material — the check needs to introduce the first one itself"
        ));
    }

    let (x, y, mesh_key, double_sided) = opaque_pbr_pick_target(&mut renderer, &canvas).await?;

    // Alpha-tested, and everywhere below its cutoff. No commit follows.
    let mut cutout = PbrMaterial::new(MaterialAlphaMode::Mask { cutoff: 0.5 }, double_sided);
    cutout.base_color_factor = [1.0, 1.0, 1.0, 0.0];
    let cutout = renderer.materials.insert(
        Material::Pbr(Box::new(cutout)),
        &renderer.textures,
        &renderer.dynamic_materials,
        &renderer.extras_pool,
    );
    renderer
        .set_mesh_material(mesh_key, cutout)
        .map_err(|e| anyhow!("set_mesh_material: {e}"))?;

    let device: wasm_bindgen::JsValue = renderer.gpu.device.clone().into();
    let call = |name: &str, args: &js_sys::Array| -> Result<wasm_bindgen::JsValue> {
        let f: js_sys::Function = js_sys::Reflect::get(&device, &name.into())
            .map_err(|e| anyhow!("device.{name}: {e:?}"))?
            .into();
        js_sys::Reflect::apply(&f, &device, args).map_err(|e| anyhow!("device.{name}(): {e:?}"))
    };
    call("pushErrorScope", &js_sys::Array::of1(&"validation".into()))?;

    let start = now_ms();
    let mut frames = 0usize;
    let mut cut_out = false;
    while now_ms() - start < MASK_WITHOUT_COMMIT_DEADLINE_MS {
        run_frames(&mut renderer, center, radius, 2, |_| eye).await?;
        frames += 2;
        let picked = renderer
            .pick(x, y)
            .await
            .map_err(|e| anyhow!("pick: {e}"))?;
        if !matches!(picked, PickResult::Hit(hit) if hit == mesh_key) {
            cut_out = true;
            break;
        }
    }
    let elapsed_ms = now_ms() - start;
    // A few more frames with the masked pipelines live, still under the scope.
    run_frames(&mut renderer, center, radius, 4, |_| eye).await?;
    let error = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(call(
        "popErrorScope",
        &js_sys::Array::new(),
    )?))
    .await
    .map_err(|e| anyhow!("popErrorScope: {e:?}"))?;

    let geometry_variant = has_geometry_variant(&renderer);
    let shadow_variant = renderer
        .render_passes
        .shadow_masked
        .pipelines
        .has_variant(MaterialShaderId::PBR);
    destroy_renderer(renderer);

    if !cut_out {
        return Err(anyhow!(
            "mesh still drawn solid {frames} frames ({:.1}s) after its material turned alpha-tested with no commit (PBR masked variants compiled: geometry={geometry_variant}, shadow={shadow_variant})",
            elapsed_ms / 1000.0
        ));
    }
    if !geometry_variant || !shadow_variant {
        return Err(anyhow!(
            "mesh cut out but the PBR masked variants are incomplete: geometry={geometry_variant}, shadow={shadow_variant}"
        ));
    }
    if !(error.is_null() || error.is_undefined()) {
        let message = js_sys::Reflect::get(&error, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| format!("{error:?}"));
        return Err(anyhow!(
            "GPU validation error while the masked variants compiled and landed: {message}"
        ));
    }
    Ok(format!(
        "cut out {frames} frames ({elapsed_ms:.0}ms) after the material turned alpha-tested, no commit, no GPU validation error"
    ))
}

/// Check 10 — `pick-after-mip-grow`. The render textures are rebuilt lazily by
/// whoever asks for their views first after something that shapes them changed:
/// the surface size, the first HUD mesh, or — the case here — the first
/// transmissive material, which grows the opaque target's mip chain. The render
/// preamble is one such caller, and it rebuilds every dependent bind group when
/// that happens. The picker is the other: its first `pick()` compiles the
/// picker and reads the views itself.
///
/// Locks the bug where the picker getting there first swallowed the "views
/// were recreated" signal: the next frame saw nothing new, kept every bind
/// group on the previous textures, and three frames later — once those were
/// destroyed — every submit failed validation ("Destroyed texture "Opaque"
/// used in a submit"), forever. The editor hit it at boot whenever its warm-up
/// pick raced a project load that brought in a transmissive material. (A
/// surface resize takes the same path but is healed by accident when GPU
/// culling is on: the HZB resize marks the same bind groups.)
async fn pick_after_mip_grow(origin: &str) -> Result<String> {
    use awsm_renderer::materials::pbr::{PbrMaterial, PbrMaterialTransmission};
    use awsm_renderer::materials::{Material, MaterialAlphaMode};

    let bundle_base = format!("{origin}/{PICK_SCENE}/bundle");
    let scene = fetch_scene(&bundle_base).await?;
    let features = RendererFeatures {
        picking: true,
        ..base_features()
    };
    let (mut renderer, _canvas) = create_renderer(features).await?;
    let assets = awsm_renderer_scene_loader::assets::HttpAssets::new(bundle_base);
    load_scene_for_player(&mut renderer, &scene, &assets, |_| {}).await?;
    renderer.update_transforms();
    let (center, radius) = scene_bounds(&renderer);
    // Settle first, so the render textures exist in their no-transmission shape.
    run_frames(&mut renderer, center, radius, 3, |_| {
        orbit_eye(center, radius, 2.2, 0.8)
    })
    .await?;
    if renderer.materials.has_seen_transmission() {
        return Err(anyhow!(
            "{PICK_SCENE} already has a transmissive material — the check needs to introduce the first one itself"
        ));
    }

    // The first transmissive material (no mesh needs to use it: the flag is
    // what reshapes the opaque target) — then pick BEFORE the next frame, so
    // the picker's compile is the first reader of the render-texture views.
    let mut glass = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
    glass.transmission = Some(PbrMaterialTransmission {
        tex: None,
        factor: 1.0,
    });
    renderer.materials.insert(
        Material::Pbr(Box::new(glass)),
        &renderer.textures,
        &renderer.dynamic_materials,
        &renderer.extras_pool,
    );
    renderer
        .pick(4, 4)
        .await
        .map_err(|e| anyhow!("pick: {e}"))?;

    // Enough frames for the retired textures to be destroyed, under a
    // validation error scope so a rejected submit is observable.
    let device: wasm_bindgen::JsValue = renderer.gpu.device.clone().into();
    let call = |name: &str, args: &js_sys::Array| -> Result<wasm_bindgen::JsValue> {
        let f: js_sys::Function = js_sys::Reflect::get(&device, &name.into())
            .map_err(|e| anyhow!("device.{name}: {e:?}"))?
            .into();
        js_sys::Reflect::apply(&f, &device, args).map_err(|e| anyhow!("device.{name}(): {e:?}"))
    };
    call("pushErrorScope", &js_sys::Array::of1(&"validation".into()))?;
    run_frames(&mut renderer, center, radius, 8, |_| {
        orbit_eye(center, radius, 2.2, 0.8)
    })
    .await?;
    let error = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(call(
        "popErrorScope",
        &js_sys::Array::new(),
    )?))
    .await
    .map_err(|e| anyhow!("popErrorScope: {e:?}"))?;
    destroy_renderer(renderer);
    if error.is_null() || error.is_undefined() {
        return Ok(
            "8 frames after a pick-triggered render-texture rebuild: no GPU validation error"
                .to_string(),
        );
    }
    let message = js_sys::Reflect::get(&error, &"message".into())
        .ok()
        .and_then(|m| m.as_string())
        .unwrap_or_else(|| format!("{error:?}"));
    Err(anyhow!(
        "GPU validation error in the frames after a pick rebuilt the render textures: {message}"
    ))
}
