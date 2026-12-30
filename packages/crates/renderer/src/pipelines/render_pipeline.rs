//! Render pipeline cache.

use std::collections::{BTreeMap, HashMap};

use awsm_renderer_core::{
    error::AwsmCoreError,
    pipeline::{
        constants::{ConstantOverrideKey, ConstantOverrideValue},
        depth_stencil::DepthStencilState,
        fragment::{ColorTargetState, FragmentState},
        layout::PipelineLayoutKind,
        multisample::MultisampleState,
        primitive::PrimitiveState,
        vertex::{VertexBufferLayout, VertexState},
        RenderPipelineDescriptor,
    },
    renderer::AwsmRendererWebGpu,
};
use slotmap::{new_key_type, SlotMap};
use thiserror::Error;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;

use std::future::Future;
use std::pin::Pin;

use crate::{
    bind_groups::AwsmBindGroupError,
    pipeline_layouts::{AwsmPipelineLayoutError, PipelineLayoutKey, PipelineLayouts},
    shaders::{ShaderKey, Shaders},
};

/// Cache of render pipelines by key.
pub struct RenderPipelines {
    // `None` = a RESERVED slot (see `ComputePipelines::lookup` — same
    // deferred-boot-pool mechanism).
    lookup: SlotMap<RenderPipelineKey, Option<web_sys::GpuRenderPipeline>>,
    cache: HashMap<RenderPipelineCacheKey, RenderPipelineKey>,
    // While set, `ensure_keys` / `get_key` RESERVE instead of compiling (see
    // `ComputePipelines::set_deferred`).
    deferred: bool,
}

/// Sync-side prep state captured by [`RenderPipelines::ensure_keys_prepare`]
/// and consumed by [`RenderPipelines::ensure_keys_install`]. See
/// [`crate::pipelines::compute_pipeline::ComputePipelinesPrep`] for the
/// rationale.
pub struct RenderPipelinesPrep {
    /// Original cache keys in input order.
    pub inputs: Vec<RenderPipelineCacheKey>,
    /// Per-input resolved slots.
    pub slot: Vec<Option<RenderPipelineKey>>,
    /// Indices into `inputs` whose compile promise is in flight.
    pub pending_input_indices: Vec<usize>,
    /// Per-pending-index list of input slots wanting the resolved key.
    pub pending_targets: Vec<Vec<usize>>,
    /// Per-pending-index display labels.
    pub labels: Vec<String>,
    /// Batch start time.
    pub t_start: f64,
    /// Per-promise finish-time + ok-flag recorder.
    pub finish_times: std::rc::Rc<std::cell::RefCell<Vec<(usize, f64, bool)>>>,
}

/// Bundle returned by [`RenderPipelines::ensure_keys_prepare`].
pub struct RenderPipelinesPrepWithPromises {
    /// Sync-side prep state.
    pub prep: RenderPipelinesPrep,
    /// `'static` futures that resolve to the raw `GpuRenderPipeline` (or
    /// a creation error). Owns its label + finish-time recorder.
    pub promises: Vec<
        Pin<Box<dyn Future<Output = std::result::Result<web_sys::GpuRenderPipeline, JsValue>>>>,
    >,
}

impl RenderPipelines {
    /// Creates an empty render pipeline cache.
    pub fn new() -> Self {
        Self {
            lookup: SlotMap::with_key(),
            cache: HashMap::new(),
            deferred: false,
        }
    }

    /// Switch DEFERRED mode on or off: while on, [`Self::ensure_keys`] and
    /// [`Self::get_key`] reserve instead of compiling, and
    /// [`Self::compile_pending`] compiles the lot in one batch. See
    /// `ComputePipelines::set_deferred` for when and why.
    pub fn set_deferred(&mut self, deferred: bool) {
        self.deferred = deferred;
    }

    /// Whether [`Self::set_deferred`] mode is on.
    pub fn is_deferred(&self) -> bool {
        self.deferred
    }

    /// Number of compiled render pipelines (observability / leak checks —
    /// a climbing count on a stable scene means cache keys are churning).
    pub fn len(&self) -> usize {
        self.lookup.len()
    }

    /// True when no render pipelines exist.
    pub fn is_empty(&self) -> bool {
        self.lookup.is_empty()
    }

    /// Returns a pipeline key, creating the pipeline if needed.
    ///
    /// Thin wrapper over [`Self::ensure_keys`] — funnelling the
    /// single-key path through the same code keeps the cache-hit
    /// fast path and the cache-miss creation path in one place.
    pub async fn get_key(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shaders: &Shaders,
        pipeline_layouts: &PipelineLayouts,
        cache_key: RenderPipelineCacheKey,
    ) -> Result<RenderPipelineKey> {
        // Fast path: RESOLVED cache hit, no allocation, no async. A reserved
        // (pending) hit falls through to `ensure_keys`, which compiles into
        // the reserved slot.
        if let Some(key) = self.resolved_cache_hit(&cache_key) {
            return Ok(key);
        }
        let keys = self
            .ensure_keys(gpu, shaders, pipeline_layouts, std::iter::once(cache_key))
            .await?;
        Ok(keys[0])
    }

    /// Pre-warms the cache for a batch of render pipeline keys,
    /// issuing every `createRenderPipelineAsync` call back-to-back
    /// before awaiting any of them.
    ///
    /// Mirrors [`crate::shaders::Shaders::ensure_keys`]: the WebGPU
    /// driver's async-pipeline creation kicks off compilation the
    /// moment the JS Promise is constructed (synchronously, inside
    /// `createRenderPipelineAsync`). By firing all N Promises before
    /// `await`ing any, Dawn's compile pool parallelises the work —
    /// total wall-clock drops from `sum(t_i)` to roughly `max(t_i)`
    /// (bounded by the pool size, typically `num_cpus`).
    ///
    /// The returned `Vec<RenderPipelineKey>` is in input order,
    /// with duplicate cache keys resolving to the same key — so a
    /// caller can `.zip` it back against its descriptor list to
    /// fold the results into per-mesh / per-pass maps.
    pub async fn ensure_keys<I>(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shaders: &Shaders,
        pipeline_layouts: &PipelineLayouts,
        cache_keys: I,
    ) -> Result<Vec<RenderPipelineKey>>
    where
        I: IntoIterator<Item = RenderPipelineCacheKey>,
    {
        // Cache-hit fast path. Build a miss-only batch for prepare,
        // stitch the resolved keys back into the full input slot.
        //
        // **Within-batch miss dedup**: if the same uncached cache
        // key appears more than once in the input batch (common in
        // per-mesh transparent rebuilds — many meshes share the same
        // pipeline cache key), we issue ONE
        // `createRenderPipelineAsync` per unique miss and fan the
        // resolved key back to every input slot that wanted it.
        // Without dedup, Dawn ran every duplicate promise to
        // completion and the install-time cache-hit guard discarded
        // all but one — compile cost was already spent.
        let inputs: Vec<RenderPipelineCacheKey> = cache_keys.into_iter().collect();
        if self.deferred {
            // No scene is committed, so nothing draws yet: reserve, and let the
            // commit compile everything in one batch.
            return Ok(self.reserve_keys(inputs));
        }
        let mut slot: Vec<Option<RenderPipelineKey>> = vec![None; inputs.len()];
        let mut unique_miss_keys: Vec<RenderPipelineCacheKey> = Vec::new();
        let mut unique_miss_targets: Vec<Vec<usize>> = Vec::new();
        let mut unique_miss_index_for_key: HashMap<RenderPipelineCacheKey, usize> = HashMap::new();
        for (i, k) in inputs.iter().enumerate() {
            if let Some(key) = self.resolved_cache_hit(k) {
                slot[i] = Some(key);
            } else if let Some(&u_idx) = unique_miss_index_for_key.get(k) {
                unique_miss_targets[u_idx].push(i);
            } else {
                let u_idx = unique_miss_keys.len();
                unique_miss_keys.push(k.clone());
                unique_miss_targets.push(vec![i]);
                unique_miss_index_for_key.insert(k.clone(), u_idx);
            }
        }
        if unique_miss_keys.is_empty() {
            return Ok(slot.into_iter().map(Option::unwrap).collect());
        }
        let mut prepped =
            Self::ensure_keys_prepare(gpu, shaders, pipeline_layouts, unique_miss_keys)?;
        let promises = std::mem::take(&mut prepped.promises);
        let results = futures::future::join_all(promises).await;
        let resolved = self.ensure_keys_install(prepped.prep, results)?;
        for (key, targets) in resolved.into_iter().zip(unique_miss_targets) {
            for i in targets {
                slot[i] = Some(key);
            }
        }
        Ok(slot.into_iter().map(Option::unwrap).collect())
    }

    /// Sync phase 1: dedup, build descriptors, issue every
    /// `createRenderPipelineAsync` Promise back-to-back. See
    /// [`crate::pipelines::compute_pipeline::ComputePipelines::ensure_keys_prepare`]
    /// for the design rationale.
    pub fn ensure_keys_prepare<I>(
        gpu: &AwsmRendererWebGpu,
        shaders: &Shaders,
        pipeline_layouts: &PipelineLayouts,
        cache_keys: I,
    ) -> Result<RenderPipelinesPrepWithPromises>
    where
        I: IntoIterator<Item = RenderPipelineCacheKey>,
    {
        let inputs: Vec<RenderPipelineCacheKey> = cache_keys.into_iter().collect();
        let slot: Vec<Option<RenderPipelineKey>> = vec![None; inputs.len()];

        // The prepare API treats every input as a miss; the wrapper
        // [`Self::ensure_keys`] strips cache hits AND dedups within
        // the miss set before calling — see that method's
        // within-batch dedup pre-pass. `prepare` keeps the one-to-one
        // input-to-promise contract so direct callers that zip
        // their job list against `prep.promises` keep working.
        let pending_input_indices: Vec<usize> = (0..inputs.len()).collect();
        let pending_targets: Vec<Vec<usize>> = (0..inputs.len()).map(|i| vec![i]).collect();

        let mut descriptors: Vec<web_sys::GpuRenderPipelineDescriptor> =
            Vec::with_capacity(pending_input_indices.len());
        for &input_idx in &pending_input_indices {
            descriptors.push(build_descriptor(
                &inputs[input_idx],
                shaders,
                pipeline_layouts,
            )?);
        }

        let n = descriptors.len();
        let t_start = crate::profiling::boot_clock_ms();

        let labels: Vec<String> = pending_input_indices
            .iter()
            .map(|&input_idx| {
                let ck = &inputs[input_idx];
                let shader_label = shaders
                    .get_label(ck.shader_key)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("{:?}", ck.shader_key));
                format!("{}:{:?}", shader_label, ck.layout_key)
            })
            .collect();
        let finish_times: std::rc::Rc<std::cell::RefCell<Vec<(usize, f64, bool)>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::with_capacity(n)));
        let promises: Vec<
            Pin<Box<dyn Future<Output = std::result::Result<web_sys::GpuRenderPipeline, JsValue>>>>,
        > = descriptors
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let label = labels[i].clone();
                let total = n;
                let promise = JsFuture::from(gpu.create_render_pipeline_promise(d));
                let ft = finish_times.clone();
                let fut = async move {
                    let r = promise.await;
                    let cum_ms = crate::profiling::boot_clock_ms() - t_start;
                    let ok = r.is_ok();
                    ft.borrow_mut().push((i, cum_ms, ok));
                    let outcome = if ok { "ok" } else { "ERR" };
                    tracing::info!(
                        target: "awsm_renderer::boot_timing",
                        "pipeline {}/{} render:{} cum={:.0}ms {}",
                        i + 1,
                        total,
                        label,
                        cum_ms,
                        outcome,
                    );
                    r
                };
                Box::pin(fut)
                    as Pin<
                        Box<
                            dyn Future<
                                Output = std::result::Result<web_sys::GpuRenderPipeline, JsValue>,
                            >,
                        >,
                    >
            })
            .collect();

        Ok(RenderPipelinesPrepWithPromises {
            prep: RenderPipelinesPrep {
                inputs,
                slot,
                pending_input_indices,
                pending_targets,
                labels,
                t_start,
                finish_times,
            },
            promises,
        })
    }

    /// Sync phase 2: install awaited results into slotmap + cache.
    pub fn ensure_keys_install(
        &mut self,
        prep: RenderPipelinesPrep,
        results: Vec<std::result::Result<web_sys::GpuRenderPipeline, JsValue>>,
    ) -> Result<Vec<RenderPipelineKey>> {
        self.install_results(prep, results, None)
    }

    /// [`Self::ensure_keys_install`], optionally tolerating failed compiles
    /// of RESERVED slots: with `failed_reserved` given, such a failure is
    /// recorded there (the slot stays reserved) and the rest of the batch is
    /// still installed, instead of the first failure aborting the install
    /// with everything after it left uncompiled. Used by the reserved-pool
    /// drain, whose caller decides per failed slot whether the load can go on
    /// without it.
    fn install_results(
        &mut self,
        prep: RenderPipelinesPrep,
        results: Vec<std::result::Result<web_sys::GpuRenderPipeline, JsValue>>,
        mut failed_reserved: Option<&mut Vec<(RenderPipelineKey, AwsmRenderPipelineError)>>,
    ) -> Result<Vec<RenderPipelineKey>> {
        let RenderPipelinesPrep {
            inputs,
            mut slot,
            pending_input_indices,
            pending_targets,
            labels,
            t_start,
            finish_times,
        } = prep;

        let n = pending_input_indices.len();
        let dt_ms = crate::profiling::boot_clock_ms() - t_start;
        tracing::info!(
            target: "awsm_renderer::boot_timing",
            "RenderPipelines::ensure_keys: {n} pipelines compiled in {dt_ms:.0}ms",
        );
        if n >= 2 {
            let mut ft = finish_times.borrow_mut();
            ft.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            let summary: Vec<String> = ft
                .iter()
                .map(|(i, cum, ok)| {
                    format!("{}{}@{:.0}ms", labels[*i], if *ok { "" } else { "!" }, cum)
                })
                .collect();
            tracing::info!(
                target: "awsm_renderer::boot_timing",
                "  finish-order [render, {n} pipes]: {}",
                summary.join(" → "),
            );
        }

        let mut inputs_owned: Vec<Option<RenderPipelineCacheKey>> =
            inputs.into_iter().map(Some).collect();

        for ((input_idx, result), input_targets) in pending_input_indices
            .into_iter()
            .zip(results)
            .zip(pending_targets)
        {
            let cache_key_ref = inputs_owned[input_idx]
                .as_ref()
                .expect("pending input slot must own its key");
            if let Some(existing) = self.cache.get(cache_key_ref).copied() {
                if self.lookup.get(existing).is_some_and(Option::is_some) {
                    for i in input_targets {
                        slot[i] = Some(existing);
                    }
                    let _ = result;
                    continue;
                }
                // RESERVED entry — this compile fills the existing slot.
                let pipeline: web_sys::GpuRenderPipeline = match result {
                    Ok(pipeline) => pipeline,
                    Err(e) => {
                        let err =
                            AwsmRenderPipelineError::Core(AwsmCoreError::pipeline_creation(e));
                        let Some(failed) = failed_reserved.as_deref_mut() else {
                            return Err(err);
                        };
                        failed.push((existing, err));
                        for i in input_targets {
                            slot[i] = Some(existing);
                        }
                        continue;
                    }
                };
                if let Some(entry) = self.lookup.get_mut(existing) {
                    *entry = Some(pipeline);
                }
                for i in input_targets {
                    slot[i] = Some(existing);
                }
                continue;
            }
            let pipeline: web_sys::GpuRenderPipeline = result
                .map_err(|e| AwsmRenderPipelineError::Core(AwsmCoreError::pipeline_creation(e)))?;
            let key = self.lookup.insert(Some(pipeline));
            let cache_key = inputs_owned[input_idx]
                .take()
                .expect("pending input slot must own its key");
            self.cache.insert(cache_key, key);
            for i in input_targets {
                slot[i] = Some(key);
            }
        }

        Ok(slot.into_iter().map(Option::unwrap).collect())
    }

    /// Sync cache peek: returns the already-resolved key for a cache
    /// key, or `None` if it was never compiled (reserved-but-pending
    /// entries also report `None` — callers use this to skip compiles).
    pub fn get_cached_key(&self, cache_key: &RenderPipelineCacheKey) -> Option<RenderPipelineKey> {
        self.resolved_cache_hit(cache_key)
    }

    /// RESOLVED-only cache probe (see `ComputePipelines::resolved_cache_hit`).
    fn resolved_cache_hit(&self, cache_key: &RenderPipelineCacheKey) -> Option<RenderPipelineKey> {
        self.cache
            .get(cache_key)
            .copied()
            .filter(|key| self.lookup.get(*key).is_some_and(Option::is_some))
    }

    /// Allocate keys for a batch of cache keys WITHOUT compiling — the
    /// deferred boot pool (see `ComputePipelines::reserve_keys`).
    pub fn reserve_keys<I>(&mut self, cache_keys: I) -> Vec<RenderPipelineKey>
    where
        I: IntoIterator<Item = RenderPipelineCacheKey>,
    {
        cache_keys
            .into_iter()
            .map(|cache_key| {
                if let Some(key) = self.cache.get(&cache_key) {
                    *key
                } else {
                    let key = self.lookup.insert(None);
                    self.cache.insert(cache_key, key);
                    key
                }
            })
            .collect()
    }

    /// True when `key` names a RESERVED slot: allocated, not compiled yet.
    pub fn is_reserved(&self, key: RenderPipelineKey) -> bool {
        self.lookup.get(key).is_some_and(Option::is_none)
    }

    /// Give back reserved slots a pass no longer references (see
    /// `ComputePipelines::release_reserved`). Compiled slots are left alone.
    /// Returns how many slots were released.
    pub fn release_reserved<I>(&mut self, keys: I) -> usize
    where
        I: IntoIterator<Item = RenderPipelineKey>,
    {
        let stale: std::collections::HashSet<RenderPipelineKey> = keys
            .into_iter()
            .filter(|key| self.is_reserved(*key))
            .collect();
        if stale.is_empty() {
            return 0;
        }
        self.cache.retain(|_, slot| !stale.contains(slot));
        for key in &stale {
            self.lookup.remove(*key);
        }
        stale.len()
    }

    /// Release every RESERVED slot whose pipeline would be built from one of
    /// `shader_keys` — shader modules the caller has just evicted. A reserved
    /// slot holds no pipeline, only the promise to build one; with its shader
    /// gone that build can only fail ("missing shader"), which would fail the
    /// whole `compile_pending` batch. Compiled slots are left alone — they
    /// own their module and stay valid for the config they were built for.
    /// Returns how many slots were released.
    ///
    /// This is the render-side half of the stale-shader sweep after a
    /// bucket-set change: a transparent pipeline's shader key embeds the
    /// registry's dispatch hash, so one reserved during a load's texture
    /// finalize is stale as soon as the load's variant reconcile grows the
    /// bucket set. Whoever holds the released key re-ensures it against the
    /// new set (`prewarm_pipelines` does, for every transparent mesh).
    pub fn release_reserved_by_shader_keys(
        &mut self,
        shader_keys: &std::collections::HashSet<ShaderKey>,
    ) -> usize {
        let stale: Vec<RenderPipelineKey> = self
            .cache
            .iter()
            .filter(|(cache_key, _)| shader_keys.contains(&cache_key.shader_key))
            .map(|(_, key)| *key)
            .collect();
        self.release_reserved(stale)
    }

    /// Drop every pipeline, reserved or compiled, that is built from one of
    /// `shader_keys`. The caller must no longer hold their keys. Returns how
    /// many there were.
    pub fn remove_by_shader_keys(
        &mut self,
        shader_keys: &std::collections::HashSet<ShaderKey>,
    ) -> usize {
        let mut removed = Vec::new();
        self.cache.retain(|cache_key, slot| {
            let remove = shader_keys.contains(&cache_key.shader_key);
            if remove {
                removed.push(*slot);
            }
            !remove
        });
        for slot in &removed {
            self.lookup.remove(*slot);
        }
        removed.len()
    }

    /// Number of reserved slots still awaiting their compile.
    pub fn pending_count(&self) -> usize {
        self.lookup.values().filter(|v| v.is_none()).count()
    }

    /// Compile every reserved slot in one batched pass (the deferred boot
    /// pool's drain). Idempotent. Rejected pipelines come back in
    /// `PendingCompile::failed` rather than aborting the batch — see
    /// `ComputePipelines::compile_pending_except`.
    pub async fn compile_pending(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        shaders: &Shaders,
        pipeline_layouts: &PipelineLayouts,
    ) -> Result<
        crate::pipelines::compute_pipeline::PendingCompile<
            RenderPipelineKey,
            AwsmRenderPipelineError,
        >,
    > {
        let pending: Vec<RenderPipelineCacheKey> = self
            .cache
            .iter()
            .filter(|(_, key)| self.lookup.get(**key).is_some_and(|v| v.is_none()))
            .map(|(cache_key, _)| cache_key.clone())
            .collect();
        let pending =
            crate::pipelines::compute_pipeline::largest_shader_first(pending, |cache_key| {
                crate::pipelines::compute_pipeline::shader_issue_rank(shaders, cache_key.shader_key)
            });
        if pending.is_empty() {
            return Ok(Default::default());
        }
        let n = pending.len();
        let mut prepped = Self::ensure_keys_prepare(gpu, shaders, pipeline_layouts, pending)?;
        let promises = std::mem::take(&mut prepped.promises);
        let results = futures::future::join_all(promises).await;
        let mut failed = Vec::new();
        self.install_results(prepped.prep, results, Some(&mut failed))?;
        Ok(crate::pipelines::compute_pipeline::PendingCompile {
            compiled: n - failed.len(),
            failed,
        })
    }

    /// Returns a render pipeline for a key. A reserved-but-uncompiled slot
    /// reports `NotFound` (see `ComputePipelines::get`).
    pub fn get(&self, key: RenderPipelineKey) -> Result<&web_sys::GpuRenderPipeline> {
        self.lookup
            .get(key)
            .and_then(Option::as_ref)
            .ok_or(AwsmRenderPipelineError::NotFound(key))
    }
}

/// Builds a `GpuRenderPipelineDescriptor` from a cache key. Lives
/// outside the `impl` so both [`RenderPipelines::get_key`] and
/// [`RenderPipelines::ensure_keys`] can call it without borrowing
/// `&mut self` (descriptor construction only needs `&` access to
/// the shader + pipeline-layout caches).
fn build_descriptor(
    cache_key: &RenderPipelineCacheKey,
    shaders: &Shaders,
    pipeline_layouts: &PipelineLayouts,
) -> Result<web_sys::GpuRenderPipelineDescriptor> {
    let shader_module = shaders
        .get(cache_key.shader_key)
        .ok_or(AwsmRenderPipelineError::MissingShader(cache_key.shader_key))?;

    let layout = pipeline_layouts.get(cache_key.layout_key)?;

    let mut vertex = VertexState::new(shader_module, None);
    vertex.buffer_layouts = cache_key.vertex_buffer_layouts.clone();
    vertex.constants = cache_key.vertex_constants.clone();

    // Debug label: shows up in Chrome's WebGPU dev tools, Spector.js,
    // and `GPUDevice.popErrorScope` messages. The format `render:<shader>:<layout>`
    // makes it cheap to spot which pipeline a validation error or
    // shader compile warning came from. The label string lives only
    // until `descriptor.into()` copies it into the JS-side descriptor.
    let label = format!(
        "render:{:?}:{:?}",
        cache_key.shader_key, cache_key.layout_key
    );
    let mut descriptor = RenderPipelineDescriptor::new(vertex, Some(&label))
        .with_primitive(cache_key.primitive.clone())
        .with_layout(PipelineLayoutKind::Custom(layout));

    // Pipelines that want a fragment stage either have one or more
    // colour targets (regular shading) or explicitly opt in via
    // `force_fragment_stage` (depth-only fragment that writes
    // `@builtin(frag_depth)` — e.g. cube shadow generation).
    if !cache_key.fragment_targets.is_empty() || cache_key.force_fragment_stage {
        let fragment = FragmentState::new(shader_module, None, cache_key.fragment_targets.clone());
        descriptor = descriptor.with_fragment(fragment);
    }

    if let Some(depth_stencil) = cache_key.depth_stencil.clone() {
        descriptor = descriptor.with_depth_stencil(depth_stencil);
    }

    if let Some(multisample) = cache_key.multisample.clone() {
        descriptor = descriptor.with_multisample(multisample);
    }

    Ok(descriptor.into())
}

impl Default for RenderPipelines {
    fn default() -> Self {
        Self::new()
    }
}

/// Cache key for render pipeline creation.
#[derive(Hash, Debug, Clone, PartialEq, Eq)]
pub struct RenderPipelineCacheKey {
    pub shader_key: ShaderKey,
    pub layout_key: PipelineLayoutKey,
    pub primitive: PrimitiveState,
    pub depth_stencil: Option<DepthStencilState>,
    pub fragment_targets: Vec<ColorTargetState>,
    pub vertex_buffer_layouts: Vec<VertexBufferLayout>,
    pub vertex_constants: BTreeMap<ConstantOverrideKey, ConstantOverrideValue>,
    pub multisample: Option<MultisampleState>,
    /// Force a fragment stage even with no colour targets. Used by
    /// shadow-generation pipelines whose fragment writes only
    /// `@builtin(frag_depth)` (cube shadows store linear radial depth
    /// computed in the fragment, not perspective NDC.z).
    pub force_fragment_stage: bool,
}

impl RenderPipelineCacheKey {
    /// Creates a cache key with shader and layout keys.
    pub fn new(shader_key: ShaderKey, layout_key: PipelineLayoutKey) -> Self {
        Self {
            shader_key,
            layout_key,
            primitive: PrimitiveState::default(),
            depth_stencil: None,
            fragment_targets: Vec::new(),
            vertex_buffer_layouts: Vec::new(),
            vertex_constants: BTreeMap::new(),
            multisample: None,
            force_fragment_stage: false,
        }
    }

    /// Forces the pipeline to include a fragment stage even with no
    /// colour targets. Used for depth-only fragments that override
    /// `@builtin(frag_depth)`.
    pub fn with_force_fragment_stage(mut self) -> Self {
        self.force_fragment_stage = true;
        self
    }

    /// Sets the multisample state for the pipeline.
    pub fn with_multisample(mut self, multisample: MultisampleState) -> Self {
        self.multisample = Some(multisample);
        self
    }

    /// Appends a vertex buffer layout to the pipeline.
    pub fn with_push_vertex_buffer_layout(
        mut self,
        vertex_buffer_layout: VertexBufferLayout,
    ) -> Self {
        self.vertex_buffer_layouts.push(vertex_buffer_layout);
        self
    }

    /// Appends a single fragment target to the pipeline.
    pub fn with_push_fragment_target(mut self, target: ColorTargetState) -> Self {
        self.fragment_targets.push(target);
        self
    }

    /// Appends multiple fragment targets to the pipeline.
    pub fn with_push_fragment_targets(
        mut self,
        targets: impl IntoIterator<Item = ColorTargetState>,
    ) -> Self {
        for target in targets.into_iter() {
            self.fragment_targets.push(target);
        }
        self
    }

    /// Sets the primitive state for the pipeline.
    pub fn with_primitive(mut self, primitive: PrimitiveState) -> Self {
        self.primitive = primitive;
        self
    }

    /// Sets the depth-stencil state for the pipeline.
    pub fn with_depth_stencil(mut self, depth_stencil: DepthStencilState) -> Self {
        self.depth_stencil = Some(depth_stencil);
        self
    }

    #[allow(dead_code)]
    /// Sets a vertex constant override for the pipeline.
    pub fn with_vertex_constant(
        mut self,
        key: ConstantOverrideKey,
        value: ConstantOverrideValue,
    ) -> Self {
        self.vertex_constants.insert(key, value);
        self
    }
}

new_key_type! {
    /// Opaque key for render pipelines.
    pub struct RenderPipelineKey;
}

/// Result type for render pipeline operations.
type Result<T> = std::result::Result<T, AwsmRenderPipelineError>;

/// Render pipeline errors.
#[derive(Error, Debug)]
pub enum AwsmRenderPipelineError {
    #[error("[render pipeline] missing pipeline: {0:?}")]
    NotFound(RenderPipelineKey),

    #[error("[render pipeline] missing shader: {0:?}")]
    MissingShader(ShaderKey),

    #[error("[render pipeline] bind group: {0:?}")]
    BindGroup(#[from] AwsmBindGroupError),

    #[error("[render pipeline]: {0:?}")]
    Core(#[from] AwsmCoreError),

    #[error("[render pipeline] {0:?}")]
    Layout(#[from] AwsmPipelineLayoutError),
}
