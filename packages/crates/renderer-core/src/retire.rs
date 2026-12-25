//! Destroying GPU resources that were replaced.
//!
//! A buffer or texture that is only dropped keeps its memory until the
//! JavaScript garbage collector finds the wrapper, and the collector can't see
//! how much memory hangs on it. So what is replaced has to be destroyed. Not at
//! once, though: a copy into the old buffer may still wait in the shared upload
//! encoder, and submitting that after `destroy()` is an error.

use crate::renderer::AwsmRendererWebGpu;

/// Submits a retired resource is kept for: whatever was being recorded when it
/// was replaced has been submitted by then. (Work that is submitted already is
/// no concern: WebGPU keeps the memory for it.)
const KEEP_SUBMITS: u32 = 3;

pub(crate) enum Resource {
    Buffer(web_sys::GpuBuffer),
    Texture(web_sys::GpuTexture),
}

/// What waits to be destroyed. `T` is [`Resource`], except in tests.
pub(crate) struct Retired<T = Resource> {
    /// With the number of submits each still has to wait for.
    waiting: Vec<(T, u32)>,
}

impl<T> Default for Retired<T> {
    fn default() -> Self {
        Self {
            waiting: Vec::new(),
        }
    }
}

impl<T> Retired<T> {
    fn add(&mut self, resource: T) {
        self.waiting.push((resource, KEEP_SUBMITS));
    }

    /// Counts one submit and hands out what may be destroyed now.
    fn submitted(&mut self, mut destroy: impl FnMut(T)) {
        if self.waiting.is_empty() {
            return;
        }
        for (resource, submits) in std::mem::take(&mut self.waiting) {
            if submits > 1 {
                self.waiting.push((resource, submits - 1));
            } else {
                destroy(resource);
            }
        }
    }
}

impl AwsmRendererWebGpu {
    /// Destroys a buffer that has been replaced, a few submits from now. Bind
    /// groups that hold it must be rebuilt before the next submit that uses
    /// them, which replacing it requires anyway.
    pub fn retire_buffer(&self, buffer: web_sys::GpuBuffer) {
        self.retired.borrow_mut().add(Resource::Buffer(buffer));
    }

    /// [`Self::retire_buffer`] for a texture.
    pub fn retire_texture(&self, texture: web_sys::GpuTexture) {
        self.retired.borrow_mut().add(Resource::Texture(texture));
    }

    /// Puts `new` in the place of `buffer`, and retires the old one.
    pub fn replace_buffer(&self, buffer: &mut web_sys::GpuBuffer, new: web_sys::GpuBuffer) {
        self.retire_buffer(std::mem::replace(buffer, new));
    }

    /// Puts `new` in the place of `texture`, and retires the old one.
    pub fn replace_texture(&self, texture: &mut web_sys::GpuTexture, new: web_sys::GpuTexture) {
        self.retire_texture(std::mem::replace(texture, new));
    }

    pub(crate) fn destroy_retired(&self) {
        self.retired
            .borrow_mut()
            .submitted(|resource| match resource {
                Resource::Buffer(buffer) => buffer.destroy(),
                Resource::Texture(texture) => texture.destroy(),
            });
    }
}

#[cfg(test)]
mod tests {
    use super::{Retired, KEEP_SUBMITS};

    #[test]
    fn a_retired_resource_waits_for_its_submits_and_no_longer() {
        let mut retired = Retired::default();
        let mut destroyed = Vec::new();
        retired.add("first");
        retired.submitted(|r| destroyed.push(r));
        retired.add("second");
        for _ in 1..KEEP_SUBMITS - 1 {
            retired.submitted(|r| destroyed.push(r));
        }
        assert!(destroyed.is_empty());
        retired.submitted(|r| destroyed.push(r));
        assert_eq!(destroyed, ["first"]);
        retired.submitted(|r| destroyed.push(r));
        assert_eq!(destroyed, ["first", "second"]);
        assert!(retired.waiting.is_empty());
    }
}
