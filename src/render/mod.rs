use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use bytemuck::{Pod, Zeroable};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wgpu::util::DeviceExt;

use crate::config::{ColorConfig, CursorShape};
use crate::font::{ATLAS_SIZE, FontAtlas, GlyphKey};
use crate::term::{FrameData, KittyImagePixels, KittyLayer};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ScreenUniform {
    size: [f32; 2],
    is_srgb_surface: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RectInstance {
    pos: [f32; 2],
    size: [f32; 2],
    color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlyphInstance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_pos: [f32; 2],
    uv_size: [f32; 2],
    color: [f32; 4],
    is_color: u32,
    _pad: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ImageInstance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_pos: [f32; 2],
    uv_size: [f32; 2],
}

struct GpuImage {
    width: u32,
    height: u32,
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

/// Minimal Vulkan/wgpu renderer targeting a native Wayland `wl_surface`.
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    is_srgb_surface: bool,
    screen_buf: wgpu::Buffer,
    screen_bind_group: wgpu::BindGroup,
    atlas_texture: wgpu::Texture,
    atlas_bind_group: wgpu::BindGroup,
    image_bind_group_layout: wgpu::BindGroupLayout,
    image_sampler: wgpu::Sampler,
    rect_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    image_pipeline: wgpu::RenderPipeline,
    gpu_images: HashMap<u32, GpuImage>,
}

impl Renderer {
    /// Create a Vulkan `wgpu` renderer bound directly to raw Wayland display & surface pointers.
    ///
    /// # Safety
    /// `wl_display` and `wl_surface` must stay valid for the lifetime of the returned `Renderer`.
    pub unsafe fn new_wayland(
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let display = NonNull::new(wl_display).ok_or("null wl_display")?;
        let surface_ptr = NonNull::new(wl_surface).ok_or("null wl_surface")?;
        let raw_display_handle = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
        let raw_window_handle = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface_ptr));

        let surface = unsafe {
            instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: Some(raw_display_handle),
                    raw_window_handle,
                })
                .map_err(|e| format!("failed to create wgpu wayland surface: {e}"))?
        };

        let force_sw = std::env::var("FORN_SOFTWARE_VULKAN")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        let adapter = if force_sw {
            pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: true,
                apply_limit_buckets: false,
            }))
        } else {
            pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .or_else(|_| {
                pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: true,
                    apply_limit_buckets: false,
                }))
            })
        }
        .map_err(|e| format!("no compatible Vulkan GPU adapter found: {e}"))?;

        let (device, queue) = pollster_block(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("forn-device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults(),
            ..Default::default()
        }))
        .map_err(|e| format!("failed to open Vulkan device: {e}"))?;

        let caps = surface.get_capabilities(&adapter);
        // Prefer an sRGB surface format so GPU blending operates in linear light
        // (eliminating thin/washed-out antialiased text stems on dark backgrounds).
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.remove_srgb_suffix() != *f)
            .or_else(|| caps.formats.first().copied())
            .ok_or("surface reported no supported formats")?;
        let is_srgb_surface = format.remove_srgb_suffix() != format;

        let alpha_mode = if caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else if caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PostMultiplied)
        {
            wgpu::CompositeAlphaMode::PostMultiplied
        } else {
            caps.alpha_modes[0]
        };

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes[0]
        };

        let w = width.max(1);
        let h = height.max(1);
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: w,
            height: h,
            present_mode,
            alpha_mode,
            color_space: wgpu::SurfaceColorSpace::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &surface_config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("forn-shaders"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders.wgsl").into()),
        });

        // Uniform buffer for viewport pixel dimensions & color-space flag.
        let screen_uniform = ScreenUniform {
            size: [w as f32, h as f32],
            is_srgb_surface: u32::from(is_srgb_surface),
            _pad: 0,
        };
        let screen_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("screen-uniform"),
            contents: bytemuck::bytes_of(&screen_uniform),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let screen_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("screen-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let screen_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen-bg"),
            layout: &screen_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: screen_buf.as_entire_binding(),
            }],
        });

        let tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tex-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let atlas_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph-atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });

        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("atlas-sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let image_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("image-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let atlas_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("atlas-bg"),
            layout: &tex_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &atlas_texture.create_view(&wgpu::TextureViewDescriptor::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&atlas_sampler),
                },
            ],
        });

        let premul_blend = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;

        let rect_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rect-layout"),
            bind_group_layouts: &[Some(&screen_bgl)],
            immediate_size: 0,
        });
        let rect_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rect-pipeline"),
            layout: Some(&rect_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_rect"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<RectInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x2,
                        1 => Float32x2,
                        2 => Float32x4,
                    ],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_rect"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(premul_blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let tex_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tex-pipeline-layout"),
            bind_group_layouts: &[Some(&screen_bgl), Some(&tex_bgl)],
            immediate_size: 0,
        });
        let glyph_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("glyph-pipeline"),
            layout: Some(&tex_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_glyph"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<GlyphInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x2,
                        1 => Float32x2,
                        2 => Float32x2,
                        3 => Float32x2,
                        4 => Float32x4,
                        5 => Uint32,
                    ],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_glyph"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(premul_blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let image_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("image-pipeline"),
            layout: Some(&tex_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_image"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<ImageInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x2,
                        1 => Float32x2,
                        2 => Float32x2,
                        3 => Float32x2,
                    ],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_image"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(premul_blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Ok(Self {
            surface,
            device,
            queue,
            surface_config,
            is_srgb_surface,
            screen_buf,
            screen_bind_group,
            atlas_texture,
            atlas_bind_group,
            image_bind_group_layout: tex_bgl,
            image_sampler,
            rect_pipeline,
            glyph_pipeline,
            image_pipeline,
            gpu_images: HashMap::new(),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.surface_config.width == w && self.surface_config.height == h {
            return;
        }
        self.surface_config.width = w;
        self.surface_config.height = h;
        self.surface.configure(&self.device, &self.surface_config);

        let u = ScreenUniform {
            size: [w as f32, h as f32],
            is_srgb_surface: u32::from(self.is_srgb_surface),
            _pad: 0,
        };
        self.queue.write_buffer(&self.screen_buf, 0, bytemuck::bytes_of(&u));
    }

    /// Render a terminal frame snapshot to the Wayland surface.
    pub fn draw(
        &mut self,
        frame: &FrameData,
        atlas: &mut FontAtlas,
        colors: &ColorConfig,
        pad_x: f32,
        pad_y: f32,
        opacity: f32,
    ) -> Result<(), String> {
        // Upload any newly arrived Kitty graphics images to GPU textures, and
        // prune textures that are no longer referenced by any active placement.
        for pix in &frame.new_image_pixels {
            self.upload_kitty_image(pix);
        }
        if !self.gpu_images.is_empty() {
            self.gpu_images
                .retain(|id, _| frame.images.iter().any(|p| p.image_id == *id));
        }

        let metrics = atlas.metrics();
        let cw = metrics.width as f32;
        let ch = metrics.height as f32;
        let baseline = metrics.baseline as f32;

        let mut bg_rects: Vec<RectInstance> = Vec::with_capacity(frame.cells.len() + 16);
        let mut fg_rects: Vec<RectInstance> = Vec::new();
        let mut glyphs: Vec<GlyphInstance> = Vec::with_capacity(frame.cells.len());

        for cell in &frame.cells {
            if cell.flags.wide_spacer {
                continue;
            }
            let x = pad_x + cell.col as f32 * cw;
            let y = pad_y + cell.row as f32 * ch;
            let cell_span = cw * cell.width_cells as f32;

            if cell.selected {
                bg_rects.push(RectInstance {
                    pos: [x, y],
                    size: [cell_span, ch],
                    color: colors.selection_bg.to_f32_rgba(1.0),
                });
            } else if let Some(bg) = cell.bg {
                bg_rects.push(RectInstance {
                    pos: [x, y],
                    size: [cell_span, ch],
                    color: bg.to_f32_rgba(1.0),
                });
            }

            let fg_rgb = if cell.selected {
                colors.selection_fg.unwrap_or(cell.fg)
            } else {
                cell.fg
            };
            let fg_alpha = if cell.flags.faint { 0.65 } else { 1.0 };
            let fg_rgba = fg_rgb.to_f32_rgba(fg_alpha);

            if let Some(first_ch) = cell.text.chars().next()
                && let Some(g) = atlas.get_or_rasterize(GlyphKey {
                    ch: first_ch,
                    bold: cell.flags.bold,
                    italic: cell.flags.italic,
                })
            {
                let gx = x + g.left as f32;
                let gy = y + baseline - g.top as f32;
                let inv = 1.0 / ATLAS_SIZE as f32;
                glyphs.push(GlyphInstance {
                    pos: [gx, gy],
                    size: [g.width as f32, g.height as f32],
                    uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                    uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                    color: fg_rgba,
                    is_color: u32::from(g.is_color),
                    _pad: [0; 3],
                });
            }

            if cell.flags.underline {
                let uy = (y + baseline + 2.0).min(y + ch - 1.0);
                fg_rects.push(RectInstance {
                    pos: [x, uy],
                    size: [cell_span, 1.0_f32.max(ch * 0.06)],
                    color: fg_rgba,
                });
            }
            if cell.flags.strikethrough {
                let sy = y + ch * 0.5;
                fg_rects.push(RectInstance {
                    pos: [x, sy],
                    size: [cell_span, 1.0_f32.max(ch * 0.06)],
                    color: fg_rgba,
                });
            }
        }

        // Cursor rect(s)
        if let Some(cur) = frame.cursor {
            let cx = pad_x + cur.col as f32 * cw;
            let cy = pad_y + cur.row as f32 * ch;
            let cur_color = colors.cursor.to_f32_rgba(0.85);
            match (cur.shape, cur.hollow) {
                (CursorShape::Block, false) => {
                    fg_rects.push(RectInstance {
                        pos: [cx, cy],
                        size: [cw, ch],
                        color: cur_color,
                    });
                }
                (CursorShape::Block, true) => {
                    let t = 1.5_f32.max(cw * 0.12);
                    fg_rects.push(RectInstance { pos: [cx, cy], size: [cw, t], color: cur_color });
                    fg_rects.push(RectInstance { pos: [cx, cy + ch - t], size: [cw, t], color: cur_color });
                    fg_rects.push(RectInstance { pos: [cx, cy], size: [t, ch], color: cur_color });
                    fg_rects.push(RectInstance { pos: [cx + cw - t, cy], size: [t, ch], color: cur_color });
                }
                (CursorShape::Bar, _) => {
                    let t = 2.0_f32.max(cw * 0.15);
                    fg_rects.push(RectInstance {
                        pos: [cx, cy],
                        size: [t, ch],
                        color: cur_color,
                    });
                }
                (CursorShape::Underline, _) => {
                    let t = 2.0_f32.max(ch * 0.1);
                    fg_rects.push(RectInstance {
                        pos: [cx, cy + ch - t],
                        size: [cw, t],
                        color: cur_color,
                    });
                }
            }
        }

        // Flush glyph atlas clear & newly rasterized uploads.
        if atlas.take_atlas_cleared() {
            let zeros = vec![0u8; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize];
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &zeros,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ATLAS_SIZE * 4),
                    rows_per_image: Some(ATLAS_SIZE),
                },
                wgpu::Extent3d {
                    width: ATLAS_SIZE,
                    height: ATLAS_SIZE,
                    depth_or_array_layers: 1,
                },
            );
        }
        for up in atlas.drain_uploads() {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: up.x,
                        y: up.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &up.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(up.width * 4),
                    rows_per_image: Some(up.height),
                },
                wgpu::Extent3d {
                    width: up.width,
                    height: up.height,
                    depth_or_array_layers: 1,
                },
            );
        }

        // Prepare Kitty graphics draw items split by layer.
        let img_draws = |layer: KittyLayer| -> Vec<(u32, wgpu::Buffer)> {
            frame
                .images
                .iter()
                .filter(|p| p.layer == layer && p.pixel_width > 0 && p.pixel_height > 0)
                .filter_map(|p| {
                    let gpu = self.gpu_images.get(&p.image_id)?;
                    let iw = gpu.width.max(1) as f32;
                    let ih = gpu.height.max(1) as f32;
                    let sw = if p.source_width > 0 { p.source_width as f32 } else { iw };
                    let sh = if p.source_height > 0 { p.source_height as f32 } else { ih };
                    let inst = ImageInstance {
                        pos: [
                            pad_x + p.viewport_col as f32 * cw + p.cell_offset_x as f32,
                            pad_y + p.viewport_row as f32 * ch + p.cell_offset_y as f32,
                        ],
                        size: [p.pixel_width as f32, p.pixel_height as f32],
                        uv_pos: [p.source_x as f32 / iw, p.source_y as f32 / ih],
                        uv_size: [sw / iw, sh / ih],
                    };
                    let buf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("kitty-img-inst"),
                        contents: bytemuck::bytes_of(&inst),
                        usage: wgpu::BufferUsages::VERTEX,
                    });
                    Some((p.image_id, buf))
                })
                .collect()
        };

        let below_bg_imgs = img_draws(KittyLayer::BelowBg);
        let below_text_imgs = img_draws(KittyLayer::BelowText);
        let above_text_imgs = img_draws(KittyLayer::AboveText);

        let bg_buf = (!bg_rects.is_empty()).then(|| {
            self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("bg-rects"),
                contents: bytemuck::cast_slice(&bg_rects),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        let fg_buf = (!fg_rects.is_empty()).then(|| {
            self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("fg-rects"),
                contents: bytemuck::cast_slice(&fg_rects),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        let glyph_buf = (!glyphs.is_empty()).then(|| {
            self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("glyphs"),
                contents: bytemuck::cast_slice(&glyphs),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });

        let output = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded => return Ok(()),
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err("surface validation error".to_string());
            }
        };

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("forn-encoder"),
            });

        let clear = frame.default_bg.to_f32_rgba(opacity);
        let to_out = |c: f32| -> f64 {
            let v = if self.is_srgb_surface {
                srgb_to_linear(c)
            } else {
                c
            };
            (v * opacity) as f64
        };
        let clear_color = wgpu::Color {
            r: to_out(clear[0]),
            g: to_out(clear[1]),
            b: to_out(clear[2]),
            a: opacity as f64,
        };

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("forn-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });

            // 1. Kitty images below background
            self.draw_image_list(&mut pass, &below_bg_imgs);

            // 2. Cell backgrounds & selection highlights
            if let Some(ref buf) = bg_buf {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..bg_rects.len() as u32);
            }

            // 3. Kitty images below text
            self.draw_image_list(&mut pass, &below_text_imgs);

            // 4. Glyphs (monochrome + color emoji)
            if let Some(ref buf) = glyph_buf {
                pass.set_pipeline(&self.glyph_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..glyphs.len() as u32);
            }

            // 5. Underlines, strikethrough, cursor
            if let Some(ref buf) = fg_buf {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..fg_rects.len() as u32);
            }

            // 6. Kitty images above text
            self.draw_image_list(&mut pass, &above_text_imgs);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(output);
        Ok(())
    }

    fn draw_image_list<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        items: &'a [(u32, wgpu::Buffer)],
    ) {
        if items.is_empty() {
            return;
        }
        pass.set_pipeline(&self.image_pipeline);
        pass.set_bind_group(0, &self.screen_bind_group, &[]);
        for (id, buf) in items {
            if let Some(gpu) = self.gpu_images.get(id) {
                pass.set_bind_group(1, &gpu.bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..1);
            }
        }
    }

    fn upload_kitty_image(&mut self, pix: &KittyImagePixels) {
        let format = if self.is_srgb_surface {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("kitty-image"),
            size: wgpu::Extent3d {
                width: pix.width,
                height: pix.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pix.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pix.width * 4),
                rows_per_image: Some(pix.height),
            },
            wgpu::Extent3d {
                width: pix.width,
                height: pix.height,
                depth_or_array_layers: 1,
            },
        );

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("kitty-image-bg"),
            layout: &self.image_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &texture.create_view(&wgpu::TextureViewDescriptor::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.image_sampler),
                },
            ],
        });

        self.gpu_images.insert(
            pix.image_id,
            GpuImage {
                width: pix.width,
                height: pix.height,
                _texture: texture,
                bind_group,
            },
        );
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Tiny zero-dependency blocking executor for the two one-shot wgpu setup futures
/// (`request_adapter` and `request_device`), keeping `Cargo.toml` free of `pollster`/`tokio`.
fn pollster_block<F: std::future::Future>(fut: F) -> F::Output {
    use std::pin::pin;
    use std::task::{Context, Poll, Wake, Waker};

    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(std::sync::Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => std::thread::park(),
        }
    }
}
