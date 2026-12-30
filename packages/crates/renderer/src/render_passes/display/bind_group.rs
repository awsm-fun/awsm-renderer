//! Display pass bind group setup.

use std::borrow::Cow;

use crate::{
    bind_group_layout::{
        BindGroupLayoutCacheKey, BindGroupLayoutCacheKeyEntry, BindGroupLayoutKey, BindGroupLayouts,
    },
    bind_groups::{AwsmBindGroupError, BindGroupRecreateContext},
    color_lut::ColorLut,
    error::Result,
    render_passes::RenderPassInitContext,
};
use awsm_renderer_core::{
    bind_groups::{
        BindGroupDescriptor, BindGroupEntry, BindGroupLayoutResource, BindGroupResource,
        BufferBindingLayout, BufferBindingType, TextureBindingLayout,
    },
    buffers::{BufferBinding, BufferDescriptor, BufferUsage},
    command::copy_texture::{TexelCopyBufferLayout, TexelCopyTextureInfo},
    error::AwsmCoreError,
    renderer::AwsmRendererWebGpu,
    texture::{
        Extent3d, TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType,
        TextureUsage, TextureViewDescriptor, TextureViewDimension,
    },
};

/// Size of the display pass's uniform block.
///
/// Exposure and the downsample ratio, then the colour grade: eight `vec4`s. The
/// shader declares the last four only for the parts of the grade that read them.
pub const DISPLAY_UNIFORM_SIZE: usize = 128;

/// The colour LUT in use, as a texture.
struct LutTexture {
    texture: web_sys::GpuTexture,
    view: web_sys::GpuTextureView,
}

/// Bind group layout and cached bind group for the display pass.
pub struct DisplayBindGroups {
    /// The layout in use: with the LUT's texture only while there is a LUT.
    pub bind_group_layout_key: BindGroupLayoutKey,
    pub uniform_buffer: web_sys::GpuBuffer,
    lut: Option<LutTexture>,
    // this is set via `recreate` mechanism
    _bind_group: Option<web_sys::GpuBindGroup>,
}

impl DisplayBindGroups {
    /// Creates the display bind group layout.
    pub async fn new(ctx: &mut RenderPassInitContext<'_>) -> Result<Self> {
        let lut = ctx.post_processing.grade.active_lut();
        let bind_group_layout_key = ctx
            .bind_group_layouts
            .get_key(ctx.gpu, layout_cache_key(lut.is_some()))?;
        let lut = lut.map(|lut| LutTexture::new(ctx.gpu, lut)).transpose()?;

        let uniform_buffer = ctx.gpu.create_buffer(
            &BufferDescriptor::new(
                Some("Display Uniform"),
                DISPLAY_UNIFORM_SIZE,
                BufferUsage::new().with_uniform().with_copy_dst(),
            )
            .into(),
        )?;

        Ok(Self {
            bind_group_layout_key,
            uniform_buffer,
            lut,
            _bind_group: None,
        })
    }

    /// Puts another colour LUT in the place of the one in use, or takes it
    /// away. The bind group has to be recreated after it.
    pub(crate) fn set_lut(
        &mut self,
        gpu: &AwsmRendererWebGpu,
        bind_group_layouts: &mut BindGroupLayouts,
        lut: Option<&ColorLut>,
    ) -> Result<()> {
        let new = lut.map(|lut| LutTexture::new(gpu, lut)).transpose()?;
        self.bind_group_layout_key =
            bind_group_layouts.get_key(gpu, layout_cache_key(new.is_some()))?;
        if let Some(old) = std::mem::replace(&mut self.lut, new) {
            gpu.retire_texture(old.texture);
        }
        self._bind_group = None;
        Ok(())
    }

    /// Returns the active display bind group.
    pub fn get_bind_group(
        &self,
    ) -> std::result::Result<&web_sys::GpuBindGroup, AwsmBindGroupError> {
        self._bind_group
            .as_ref()
            .ok_or_else(|| AwsmBindGroupError::NotFound("Display".to_string()))
    }

    /// Recreates the bind group for the current render textures.
    pub fn recreate(&mut self, ctx: &BindGroupRecreateContext<'_>) -> Result<()> {
        let mut entries = vec![
            BindGroupEntry::new(
                0,
                BindGroupResource::TextureView(Cow::Borrowed(&ctx.render_texture_views.effects)),
            ),
            BindGroupEntry::new(
                1,
                BindGroupResource::Buffer(BufferBinding::new(&self.uniform_buffer)),
            ),
        ];
        if let Some(lut) = &self.lut {
            entries.push(BindGroupEntry::new(
                2,
                BindGroupResource::TextureView(Cow::Borrowed(&lut.view)),
            ));
        }
        let descriptor = BindGroupDescriptor::new(
            ctx.bind_group_layouts.get(self.bind_group_layout_key)?,
            Some("Display"),
            entries,
        );

        self._bind_group = Some(ctx.gpu.create_bind_group(&descriptor.into()));

        Ok(())
    }
}

fn layout_cache_key(lut: bool) -> BindGroupLayoutCacheKey {
    let mut entries = vec![
        BindGroupLayoutCacheKeyEntry {
            resource: BindGroupLayoutResource::Texture(
                TextureBindingLayout::new()
                    .with_view_dimension(TextureViewDimension::N2d)
                    .with_sample_type(TextureSampleType::Float),
            ),
            visibility_vertex: true,
            visibility_fragment: true,
            visibility_compute: false,
        },
        BindGroupLayoutCacheKeyEntry {
            resource: BindGroupLayoutResource::Buffer(
                BufferBindingLayout::new().with_binding_type(BufferBindingType::Uniform),
            ),
            visibility_vertex: false,
            visibility_fragment: true,
            visibility_compute: false,
        },
    ];
    if lut {
        entries.push(BindGroupLayoutCacheKeyEntry {
            resource: BindGroupLayoutResource::Texture(
                TextureBindingLayout::new()
                    .with_view_dimension(TextureViewDimension::N3d)
                    .with_sample_type(TextureSampleType::Float),
            ),
            visibility_vertex: false,
            visibility_fragment: true,
            visibility_compute: false,
        });
    }
    BindGroupLayoutCacheKey { entries }
}

impl LutTexture {
    fn new(gpu: &AwsmRendererWebGpu, lut: &ColorLut) -> Result<Self> {
        let size = lut.size();
        let extent = || Extent3d::new(size, Some(size), Some(size));
        let texture = gpu.create_texture(
            &TextureDescriptor::new(
                TextureFormat::Rgba16float,
                extent(),
                TextureUsage::new().with_texture_binding().with_copy_dst(),
            )
            .with_dimension(TextureDimension::N3d)
            .with_label("Colour LUT")
            .into(),
        )?;
        gpu.write_texture(
            &TexelCopyTextureInfo::new(&texture).into(),
            lut.rgba16f_bytes().as_slice(),
            &TexelCopyBufferLayout::new()
                .with_bytes_per_row(size * 8)
                .with_rows_per_image(size)
                .into(),
            &extent().into(),
        )?;
        let view: web_sys::GpuTextureViewDescriptor =
            TextureViewDescriptor::new(Some("Colour LUT"))
                .with_dimension(TextureViewDimension::N3d)
                .into();
        let view = texture
            .create_view_with_descriptor(&view)
            .map_err(AwsmCoreError::create_texture_view)?;
        Ok(Self { texture, view })
    }
}
