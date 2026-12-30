//! Player-runtime test harness (docs/plans/007-player-tests.md).
//!
//! Loads the baked test-scene bundles (`examples/test-scenes/<scene>/bundle`,
//! served by `task test-scenes` on :9084) through the **player** consumption
//! path — `awsm_renderer_scene_loader::load_scene_for_player` over an
//! [`HttpAssets`] source, exactly the shape a shipped web game uses — and runs
//! scripted checks, printing one machine-readable line per check to the
//! browser console:
//!
//! ```text
//! PLAYER-TEST <name>: PASS — <detail>
//! PLAYER-TEST <name>: FAIL — <detail>
//! …
//! PLAYER-TESTS COMPLETE: <pass>/<total>
//! ```
//!
//! Unlike `examples/multithreaded` (the threaded reference app) this harness
//! embeds the renderer **single-threaded on the main thread** — the same shape
//! as the editor / model-tests frontends, built on the stable default
//! toolchain. That is deliberate: no COOP/COEP isolation is required, so the
//! cross-origin bundle fetches from :9084 work with plain CORS.
//!
//! URL params:
//! - `?bundles=<origin>` — bundle server origin (default `http://localhost:9084`).
//! - `?scenes=a,b,c` — run only these scenes' per-scene checks.
//! - `?stream` / `?streambudget=N` — cluster-streaming flags for `lod-nanite`,
//!   mirroring the editor's flags; they feed
//!   `RendererFeatures::cluster_streaming_budget` (the loader's budget hook).

mod bench;
mod checks;
mod gpu_buffers;
mod harness;
mod normals;
mod report;
mod vertex_attributes;

use awsm_renderer::features::RendererFeatures;
use wasm_bindgen::prelude::*;

#[wasm_bindgen(start)]
pub fn boot() -> Result<(), JsValue> {
    install_tracing();
    std::panic::set_hook(Box::new(|info| {
        // A panic must still produce a parseable failure line + terminator so a
        // headless driver never hangs waiting for COMPLETE.
        web_sys::console::error_1(&format!("PLAYER-TEST panic: FAIL — {info}").into());
        web_sys::console::log_1(&"PLAYER-TESTS COMPLETE: aborted (panic)".into());
    }));

    // Basis codec URLs (the crate hardcodes none). Main-thread harness, so the
    // root-relative copy-file targets from index.html resolve fine.
    awsm_renderer_codec_basis::configure(awsm_renderer_codec_basis::BasisWorkerConfig::player(
        "/workers/basis-worker.js".to_string(),
        "/vendor/basis/basis_transcoder.js".to_string(),
    ));

    // `?bench=draws|lights`: time the frames of a scene, see `bench.rs`.
    if let Some(scene) = harness::url_flag_value("bench") {
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(e) = bench::run(&scene).await {
                report::set_hud(&format!("bench: FAIL: {e:#}"));
                web_sys::console::error_1(&format!("BENCH FAIL {e:#}").into());
            }
        });
        return Ok(());
    }

    // `?soak=<scene>` (default `ssr-arena`): idle-render one bundle through the
    // player path forever, instead of the check suite. Lets `tools/soak/soak.mjs`
    // point at :9091 to test whether the SHARED render core leaks on its own,
    // with none of the editor machinery. `?bundles=<origin>` picks the server.
    if harness::url_has_flag("soak") {
        let scene = harness::url_flag_value("soak")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "ssr-arena".to_string());
        let origin = harness::url_flag_value("bundles")
            .unwrap_or_else(|| "http://localhost:9084".to_string())
            .trim_end_matches('/')
            .to_string();
        wasm_bindgen_futures::spawn_local(async move {
            // gpu_culling is force-enabled in create_renderer; decals on to match
            // the editor's feature breadth so the readback paths are exercised.
            let features = RendererFeatures {
                gpu_culling: true,
                decals: true,
                ..Default::default()
            };
            if let Err(e) = harness::run_soak(&origin, &scene, features).await {
                web_sys::console::error_1(&format!("player-soak FAIL — {e:#}").into());
            }
        });
        return Ok(());
    }

    wasm_bindgen_futures::spawn_local(async {
        checks::run_all().await;
    });
    Ok(())
}

/// Browser-console tracing subscriber (renderer `tracing::info!` lands in the
/// browser console — same setup as the multithreaded example).
fn install_tracing() {
    use tracing_subscriber::prelude::*;
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .without_time()
        .with_writer(tracing_web::MakeWebConsoleWriter::new())
        .with_target(false);
    let _ = tracing_subscriber::registry().with(fmt_layer).try_init();
}
