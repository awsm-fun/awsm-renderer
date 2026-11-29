//! Which GPU the renderer asks the browser for.
//!
//! Every adapter request in the renderer goes through [`request_adapter`],
//! so the device the renderer builds, the [`crate::compatibility`] check and
//! an app's own probe (the kit's `probe_gpu`) all look at the same GPU.

use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
pub use web_sys::GpuPowerPreference;

/// What the renderer asks for unless told otherwise
/// ([`crate::renderer::AwsmRendererWebGpuBuilder::with_power_preference`]):
/// the high-performance GPU. On a machine with two (an integrated GPU and a
/// discrete one) that is the discrete GPU, which a game wants.
///
/// The browser treats it as a hint. Chrome on Windows currently ignores it
/// (chromium:329211593); there the discrete GPU takes Chrome's
/// `#force-high-performance-gpu` flag or Windows' per-app graphics setting.
pub const DEFAULT_POWER_PREFERENCE: GpuPowerPreference = GpuPowerPreference::HighPerformance;

/// `navigator.gpu.requestAdapter({ powerPreference })`. `Ok(None)` when the
/// browser has no adapter to give (it resolves to `null`); `Err` when the
/// request itself fails.
pub async fn request_adapter(
    gpu: &web_sys::Gpu,
    power_preference: GpuPowerPreference,
) -> Result<Option<web_sys::GpuAdapter>, wasm_bindgen::JsValue> {
    let options = web_sys::GpuRequestAdapterOptions::new();
    options.set_power_preference(power_preference);
    let adapter = JsFuture::from(gpu.request_adapter_with_options(&options)).await?;
    Ok((!adapter.is_null() && !adapter.is_undefined()).then(|| adapter.unchecked_into()))
}
