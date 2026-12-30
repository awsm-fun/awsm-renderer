//! WebGPU renderer context: the renderer handle, editor camera, resize observer,
//! worker pool, and the boot (`create_context`). Adapted from the archived
//! editor (UI-agnostic engine plumbing); the editor/project *state* lives in the
//! `EditorController`, this module only owns the renderer-side handles.

#![allow(
    dead_code,
    clippy::arc_with_non_send_sync,
    clippy::missing_const_for_thread_local
)]

use std::sync::{Arc, OnceLock};

use awsm_renderer::{
    features::RendererFeatures,
    render::RenderHooks,
    workers::{WorkerPool, WorkerPoolBootstrap},
    AwsmRenderer, AwsmRendererBuilder,
};
use awsm_renderer_core::{
    command::color::Color,
    configuration::{CanvasAlphaMode, CanvasConfiguration, CanvasToneMappingMode},
    renderer::{AwsmRendererWebGpuBuilder, DeviceRequestLimits},
};
use awsm_renderer_web_shared::prelude::AsyncLoader;
use awsm_renderer_web_shared::util::free_camera::FreeCamera as Camera;
use awsm_web::dom::resize::ResizeObserver;
use dominator::clone;
use gloo_render::AnimationFrame;

use crate::error::EditorResult;

/// The editor's async lock type for the renderer (and the bridge's op lock).
///
/// `futures::lock::Mutex`, not `xutex::AsyncMutex`: the editor cancels
/// futures that may be queued on the renderer lock (a node's observers are
/// dropped by `remove_node`, an `AsyncLoader` drops its previous load), and
/// xutex 0.2.1 hands the lock directly to the next waiter on unlock, so a
/// waiter cancelled after that handoff but before its next poll keeps the lock
/// forever: every later `with_renderer_mut` hangs and the render loop's
/// `try_lock` skips every frame (the contact-shadows scene, where a
/// `new_project` is followed at once by a `delete`). The futures mutex passes
/// the wakeup on when a woken waiter is dropped.
pub type AsyncLock<T> = futures::lock::Mutex<T>;

pub type RendererHandle = Arc<AsyncLock<AwsmRenderer>>;
pub type CameraHandle = Arc<std::sync::Mutex<Camera>>;
pub type RenderHooksHandle = Arc<std::sync::RwLock<Option<RenderHooks>>>;
pub type WorkerPoolHandle = Arc<Option<WorkerPool>>;

pub fn with_canvas<T>(f: impl FnOnce(&web_sys::HtmlCanvasElement) -> T) -> T {
    APP_CONTEXT.with(|ctx| match ctx.get() {
        Some(ctx) => f(&ctx.canvas),
        None => panic!("AppContext not initialized when trying to access canvas"),
    })
}

pub async fn with_renderer_mut<T>(f: impl FnOnce(&mut AwsmRenderer) -> T) -> T {
    let handle = APP_CONTEXT.with(|ctx| ctx.get().map(|ctx| ctx.renderer.clone()));
    match handle {
        Some(handle) => {
            let mut renderer = handle.lock().await;
            f(&mut renderer)
        }
        None => panic!("AppContext not initialized when trying to access renderer"),
    }
}

pub fn with_camera_mut<T>(f: impl FnOnce(&mut Camera) -> T) -> T {
    APP_CONTEXT.with(|ctx| match ctx.get() {
        Some(ctx) => {
            let mut camera = ctx.camera.lock().unwrap();
            f(&mut camera)
        }
        None => panic!("AppContext not initialized when trying to access camera"),
    })
}

/// Fallible variant of [`with_camera_mut`] — returns `None` instead of panicking
/// when `create_context` hasn't completed yet (the canvas event listeners are
/// wired at mount time, before the async boot resolves).
pub fn try_with_camera_mut<T>(f: impl FnOnce(&mut Camera) -> T) -> Option<T> {
    APP_CONTEXT.with(|ctx| {
        ctx.get().map(|ctx| {
            let mut camera = ctx.camera.lock().unwrap();
            f(&mut camera)
        })
    })
}

pub fn set_raf(raf: AnimationFrame) {
    APP_CONTEXT.with(|ctx| match ctx.get() {
        Some(ctx) => *ctx.raf.lock().unwrap() = Some(raf),
        None => panic!("AppContext not initialized when trying to set tick"),
    });
}

/// Raw renderer handle for callers that hold the lock across awaits.
pub fn renderer_handle() -> RendererHandle {
    APP_CONTEXT.with(|ctx| {
        ctx.get()
            .expect("AppContext not initialized")
            .renderer
            .clone()
    })
}

pub fn camera_handle() -> CameraHandle {
    APP_CONTEXT.with(|ctx| {
        ctx.get()
            .expect("AppContext not initialized")
            .camera
            .clone()
    })
}

pub fn render_hooks_handle() -> RenderHooksHandle {
    APP_CONTEXT.with(|ctx| {
        ctx.get()
            .expect("AppContext not initialized")
            .render_hooks
            .clone()
    })
}

pub fn worker_pool_handle() -> WorkerPoolHandle {
    APP_CONTEXT.with(|ctx| {
        ctx.get()
            .expect("AppContext not initialized")
            .worker_pool
            .clone()
    })
}

/// True once `create_context` has populated the renderer context.
pub fn is_ready() -> bool {
    APP_CONTEXT.with(|ctx| ctx.get().is_some())
}

const GLTF_WORKER_POOL_SIZE: usize = 2;

/// Build a `WorkerPool` + register `GltfParseJob`. `None` on spawn failure
/// (CSP/blob restrictions) — asset loads degrade to the inline parse path.
async fn maybe_build_worker_pool() -> Option<WorkerPool> {
    match WorkerPool::new(WorkerPoolBootstrap::Auto, GLTF_WORKER_POOL_SIZE).await {
        Ok(pool) => {
            pool.register::<awsm_renderer_gltf::worker_job::GltfParseJob>();
            tracing::info!("WorkerPool built ({GLTF_WORKER_POOL_SIZE} workers)");
            Some(pool)
        }
        Err(err) => {
            tracing::warn!("WorkerPool bootstrap failed; inline glTF parse fallback: {err}");
            None
        }
    }
}

/// Boot the renderer context. Called once, when the canvas mounts.
pub async fn create_context(canvas: web_sys::HtmlCanvasElement) -> EditorResult<()> {
    // Renderer construction is the long pole; build the worker pool concurrently
    // so the boot critical path is `max(renderer, pool)` not the sum.
    let (renderer_result, worker_pool) =
        futures::future::join(create_renderer(canvas.clone()), maybe_build_worker_pool()).await;
    let renderer = renderer_result?;
    let renderer = Arc::new(AsyncLock::new(renderer));
    let worker_pool: WorkerPoolHandle = Arc::new(worker_pool);

    let camera = {
        // Depth convention (003): drives the camera's auto clip-plane policy —
        // same flag source as editor_features (matrices are built by the
        // renderer itself, so they cannot disagree with it).
        let mut cam = Camera::new_default_cube(awsm_renderer::depth_convention::DepthConvention {
            reverse_z: reverse_z_flag(),
        });
        cam.set_aperture(super::config::CONFIG.camera_aperture);
        cam.set_focus_distance(super::config::CONFIG.camera_focus_distance);
        Arc::new(std::sync::Mutex::new(cam))
    };

    let render_hooks = Arc::new(std::sync::RwLock::new(None));

    let resize_observer = create_resize_observer(
        canvas.clone(),
        renderer.clone(),
        camera.clone(),
        render_hooks.clone(),
    );

    let ctx = AppContext {
        raf: Arc::new(std::sync::Mutex::new(None)),
        canvas,
        renderer,
        camera,
        render_hooks,
        resize_observer: Arc::new(resize_observer),
        worker_pool,
        _drop_tracker: Arc::new(AppContextDropTracker),
    };

    let _ = APP_CONTEXT.with(|x| x.set(ctx));

    Ok(())
}

thread_local! {
    static APP_CONTEXT: OnceLock<AppContext> = OnceLock::new();
}

#[derive(Clone)]
struct AppContext {
    canvas: web_sys::HtmlCanvasElement,
    renderer: RendererHandle,
    camera: CameraHandle,
    resize_observer: Arc<ResizeObserver>,
    render_hooks: RenderHooksHandle,
    raf: Arc<std::sync::Mutex<Option<AnimationFrame>>>,
    worker_pool: WorkerPoolHandle,
    _drop_tracker: Arc<AppContextDropTracker>,
}

/// Reverse-Z is the DEFAULT depth convention (003 rollout complete: all nine
/// stages landed + browser-verified; the synthetic coplanar-plane repro
/// z-fights under forward and renders clean under reverse). `?noreversez`
/// forces the legacy forward-Z convention — kept for one release as the A/B
/// and rollback lever. One source for the main viewport + the material
/// preview renderer so the two can't diverge.
pub fn reverse_z_flag() -> bool {
    !url_has_flag("noreversez")
}

fn editor_features() -> RendererFeatures {
    use awsm_renderer::features::FeatureToggle;
    RendererFeatures {
        gpu_culling: true,
        decals: true,
        coverage_lod: false,
        // The canvas wires `.pick()` to pointer-down for node selection (M6).
        picking: true,
        // LOD is a player-bundle delivery optimisation; the editor renders the
        // editable scene at full detail, so it's off by default. Opt in with the
        // `?lod` URL flag to exercise the player LOD path on a `LoadPlayerBundle`
        // round-trip (the editable scene registers no chains, so it stays a no-op
        // there regardless).
        lod: url_has_flag("lod"),
        // Cluster LOD (Phase B). ON by default in the editor so a PRE-BAKED cluster
        // asset imported into the editable scene renders through the bounded cluster
        // pipeline (no dense `?vg` explode) without a reload. The per-frame cost is
        // zero for scenes with no cluster mesh (the cut early-outs at
        // `cluster_count == 0`); only a couple of compute-pipeline compiles at
        // startup. `?novg` forces it off.
        virtual_geometry: !url_has_flag("novg"),
        // Cluster-LOD streaming residency (Phase 5) — cap M's geometry to a
        // triangle budget so multi-million-tri assets load. Opt in with `?stream`,
        // or `?streambudget=N` to also set the cap (which implies `?stream`).
        // Default off ⇒ byte-identical; only bites above the budget.
        cluster_streaming: url_has_flag("stream") || url_flag_value("streambudget").is_some(),
        cluster_streaming_budget: url_flag_value("streambudget").and_then(|v| v.parse().ok()),
        // Cluster-LOD dynamic per-frame paging (Phase 5 Step 2 / Gap B). ON by
        // default alongside `virtual_geometry` so imported cluster assets page within
        // a bounded VRAM budget in-editor. No-op (early-out) when no cluster mesh is
        // resident, so non-cluster scenes pay nothing per frame. `?nopaging` forces off.
        cluster_paging: !url_has_flag("nopaging"),
        // Reverse-Z depth convention (plan 003, git history) — ON by
        // default since the 003 rollout completed; `?noreversez` = forward-Z
        // rollback/A-B for one release.
        reverse_z: reverse_z_flag(),
        // Picking and decals read the visibility buffer.
        opaque_path: awsm_renderer::features::OpaquePath::Visibility,
        forward_depth_prepass: false,
        indirect_first_instance: FeatureToggle::Auto,
    }
}

/// True when `?<key>` (or `?<key>=…`) is present in the page URL's query string.
fn url_has_flag(key: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .map(|search| {
            let q = search.trim_start_matches('?');
            q.split('&')
                .any(|p| p == key || p.starts_with(&format!("{key}=")))
        })
        .unwrap_or(false)
}

/// The `…` of `?<key>=…` in the page URL's query string, if present.
fn url_flag_value(key: &str) -> Option<String> {
    let search = web_sys::window()?.location().search().ok()?;
    let prefix = format!("{key}=");
    search
        .trim_start_matches('?')
        .split('&')
        .find_map(|p| p.strip_prefix(&prefix).map(|v| v.to_string()))
}

async fn create_renderer(canvas: web_sys::HtmlCanvasElement) -> EditorResult<AwsmRenderer> {
    // Diagnostic ablation (docs/debugging-leaks.md): `?noring` forces the mapped
    // staging ring to the writeBuffer fallback so it never maps — isolates a
    // per-frame buffer-mapping VA leak to the ring vs elsewhere in a soak.
    awsm_renderer::buffer::mapped_staging_ring::set_force_fallback(url_has_flag("noring"));
    let gpu = web_sys::window().unwrap().navigator().gpu();
    let gpu_builder = AwsmRendererWebGpuBuilder::new(gpu, canvas)
        .with_configuration(
            CanvasConfiguration::default()
                .with_alpha_mode(CanvasAlphaMode::Opaque)
                .with_tone_mapping(CanvasToneMappingMode::Standard)
                // RENDER_ATTACHMENT (to draw) + COPY_SRC so the WebGPU swapchain
                // is readable via `toDataURL`/`drawImage` — Chrome returns an
                // empty (transparent) buffer for a WebGPU canvas without
                // COPY_SRC, which is what made `screenshot_scene`/`canvas_stats`
                // come back blank while the scene rendered fine on screen.
                .with_usage(
                    awsm_renderer_core::texture::TextureUsage::new()
                        .with_render_attachment()
                        .with_copy_src(),
                ),
        )
        .with_device_request_limits(DeviceRequestLimits::max_all());

    // Editor forces the GPU-driven path so it's exercised during authoring
    // regardless of scene size (Auto would park it off below ~500 meshes).
    let policy = awsm_renderer::optimization_policy::RendererOptimizationPolicy {
        gpu_culling: awsm_renderer::optimization_policy::OptimizationMode::Force,
        ..Default::default()
    };
    let profile = awsm_renderer_web_shared::perf::resolve_renderer_profile(
        awsm_renderer::profile::RendererProfile::Desktop,
    );
    // Renderer per-frame timing is off unless a profiling URL param
    // (`?trace` / `?gputime`) opts in — `renderer_logging()` returns Off/Off
    // otherwise, so a normal authoring session pays zero per-frame cost.
    let renderer = AwsmRendererBuilder::new(gpu_builder)
        .with_profile(profile)
        .with_logging(
            awsm_renderer_web_shared::logging::LoggingConfig::from_url().renderer_logging(),
        )
        .with_clear_color(Color::MID_GREY)
        .with_features(editor_features())
        .with_optimization_policy(policy)
        .with_phase_handler(|phase| {
            let msg = match phase {
                awsm_renderer::RendererLoadingPhase::Init => "Initializing renderer",
                awsm_renderer::RendererLoadingPhase::CompilingShaders => {
                    "Browser is compiling shaders (first load may take a while)"
                }
                awsm_renderer::RendererLoadingPhase::BuildingPipelines => {
                    "Building render pipelines"
                }
                awsm_renderer::RendererLoadingPhase::Ready => return,
            };
            awsm_renderer_web_shared::util::window::set_boot_loader_message(msg);
        })
        .build()
        .await?;

    Ok(renderer)
}

fn create_resize_observer(
    canvas: web_sys::HtmlCanvasElement,
    renderer: RendererHandle,
    camera: CameraHandle,
    render_hooks: RenderHooksHandle,
) -> ResizeObserver {
    let loader = AsyncLoader::new();
    let resize_observer = ResizeObserver::new(
        move |entries| {
            loader.load(clone!(camera, render_hooks, renderer => async move {
                if let Some(entry) = entries.first() {
                    let width = entry.content_box_sizes[0].inline_size;
                    let height = entry.content_box_sizes[0].block_size;
                    if width == 0 || height == 0 {
                        return;
                    }
                    let mut renderer = renderer.lock().await;
                    renderer.gpu.canvas().set_width(width);
                    renderer.gpu.canvas().set_height(height);
                    renderer.gpu.sync_canvas_buffer_with_css();
                    let (view, params) = {
                        let camera = camera.lock().unwrap();
                        (camera.view(), camera.params())
                    };
                    // Aspect comes from the just-reconfigured surface inside
                    // `set_camera` — nothing to push into the camera on resize.
                    if let Err(err) = renderer.set_camera(view, params) {
                        tracing::error!("camera update on resize: {err:?}");
                    }
                    let hooks = render_hooks.read().unwrap();
                    if let Err(err) = renderer.render(hooks.as_ref()) {
                        tracing::error!("render on resize: {err:?}");
                    }
                }
            }));
        },
        None,
    );
    resize_observer.observe(&canvas);
    resize_observer
}

/// Explicitly size the WebGPU surface to the canvas's current client box.
///
/// The `ResizeObserver` does not reliably deliver an initial callback when the
/// canvas is reparented into the viewport slot *after* layout, so on first mount
/// the surface would otherwise stay at the default 300×150 — a low-res, upscaled
/// render *and* a GPU pick id-buffer too small for CSS-space click coordinates
/// (every pick clamps + misses). The viewport calls this once on mount; it polls
/// a few frames for the slot to acquire a real size, then applies the same
/// resize the observer would.
pub fn sync_canvas_size() {
    thread_local! {
        // At most ONE resize task in flight at a time. The viewport's
        // `after_inserted` can fire repeatedly (DOM rebuilds on signal changes),
        // and a mode switch re-invokes this on the reparent; concurrent resize
        // tasks race each other's render-texture recreation and produce
        // "destroyed texture in submit" GPU errors. Overlapping calls are
        // coalesced — but, unlike a run-once latch, the flag clears when the
        // task finishes, so a later reparent into a differently-sized slot
        // (e.g. Scene ⇄ Animation, whose viewports differ in size) still resizes
        // the surface. The `ResizeObserver` handles steady-state resizes; this
        // is the backstop for reparents it doesn't reliably deliver.
        static IN_FLIGHT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if IN_FLIGHT.with(|d| d.replace(true)) {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        for _ in 0..30 {
            let (cw, ch) = with_canvas(|c| (c.client_width(), c.client_height()));
            if cw > 0 && ch > 0 {
                let (width, height) = (cw as u32, ch as u32);
                let renderer_handle = renderer_handle();
                let camera_handle = camera_handle();
                let mut renderer = renderer_handle.lock().await;
                renderer.gpu.canvas().set_width(width);
                renderer.gpu.canvas().set_height(height);
                renderer.gpu.sync_canvas_buffer_with_css();
                // Set the real aspect, then draw one frame immediately (same as the
                // ResizeObserver path). The RAF loop also renders every frame, but
                // on first mount a render hook installed asynchronously after boot
                // (e.g. the viewport grid, whose pipelines compile off-thread) could
                // otherwise stay invisible until a manual resize triggers the
                // observer's render. We hold the renderer lock across the
                // reconfigure + render, and the RAF loop uses `try_lock` (skips while
                // we hold it), so there's no in-flight-submit race against the
                // texture recreation.
                let (view, params) = {
                    let camera = camera_handle.lock().unwrap();
                    (camera.view(), camera.params())
                };
                if let Err(err) = renderer.set_camera(view, params) {
                    tracing::error!("camera update on canvas sync: {err:?}");
                }
                let hooks = render_hooks_handle();
                let hooks = hooks.read().unwrap();
                if let Err(err) = renderer.render(hooks.as_ref()) {
                    tracing::error!("render on canvas sync: {err:?}");
                }
                IN_FLIGHT.with(|d| d.set(false));
                return;
            }
            gloo_timers::future::TimeoutFuture::new(16).await;
        }
        // The slot never acquired a real size; release so a later call can retry.
        IN_FLIGHT.with(|d| d.set(false));
    });
}

struct AppContextDropTracker;

impl Drop for AppContextDropTracker {
    fn drop(&mut self) {
        tracing::error!("AppContext dropped!");
    }
}

thread_local! {
    static LAST_SURFACED_COMMIT_ERROR: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

/// Show the user a `commit_load` failure they can act on. Most commit errors
/// are transient and only logged, but a full texture pool is not: every later
/// commit fails the same way, new textures never appear, and the only signal
/// used to be a line in the browser console. Shown once per distinct message.
pub fn surface_commit_error(err: &impl std::fmt::Display) {
    let msg = err.to_string();
    if !msg.contains("texture pool too many") {
        return;
    }
    let fresh = LAST_SURFACED_COMMIT_ERROR.with(|last| {
        let mut last = last.borrow_mut();
        if *last == msg {
            false
        } else {
            *last = msg.clone();
            true
        }
    });
    if fresh {
        awsm_renderer_web_shared::prelude::Toast::error(format!(
            "{msg} The newest textures are not shown until some are removed (delete the \
             texture or resize it to a size already in use, then reload the project)."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::AsyncLock;
    use futures::task::noop_waker;
    use std::future::Future;
    use std::task::{Context, Poll};

    /// The sequence that wedged the editor under xutex: a task queues on the
    /// lock, the holder unlocks (waking it), and the task is cancelled before
    /// it runs again. The lock must be free afterwards.
    #[test]
    fn a_waiter_cancelled_after_the_unlock_does_not_keep_the_lock() {
        let lock = AsyncLock::new(0u32);
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let holder = lock.try_lock().expect("uncontended");
        let mut waiter = Box::pin(lock.lock());
        assert!(matches!(waiter.as_mut().poll(&mut cx), Poll::Pending));
        drop(holder);
        drop(waiter);
        assert!(
            lock.try_lock().is_some(),
            "the cancelled waiter kept the lock"
        );
    }

    /// With a second task still queued, the cancelled waiter's wakeup must
    /// reach it, so it gets the lock on its next poll.
    #[test]
    fn a_cancelled_waiter_passes_the_lock_to_the_next_one() {
        let lock = AsyncLock::new(0u32);
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let holder = lock.try_lock().expect("uncontended");
        let mut first = Box::pin(lock.lock());
        let mut second = std::pin::pin!(lock.lock());
        assert!(matches!(first.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Pending));
        drop(holder);
        drop(first);
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(_)));
    }
}
