use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use bytemuck::{Pod, Zeroable};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wgpu::util::DeviceExt;

use crate::boxdraw;
use crate::config::{ColorConfig, CursorShape, Rgb};
use crate::font::{ATLAS_SIZE, FontAtlas, GlyphKey};
use crate::hints::Hint;
use crate::term::{FrameData, KittyImagePixels, KittyLayer, ProgressInfo, ProgressKind};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ScreenUniform {
    size: [f32; 2],
    is_srgb_surface: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PostUniform {
    resolution: [f32; 2],
    time: f32,
    bell_age: f32,
    cursor_pos: [f32; 2],
    prev_cursor_pos: [f32; 2],
    cursor_size: [f32; 2],
    cursor_age: f32,
    _pad: f32,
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

/// Optional GPU HUD, layout padding/opacity & effect overlays passed into each rendered frame.
pub struct FrameOverlays<'a> {
    pub pad_x: f32,
    pub pad_y: f32,
    pub opacity: f32,
    pub progress: Option<ProgressInfo>,
    pub hints: &'a [&'a Hint],
    pub hint_typed_len: usize,
    pub hud_pills: &'a [String],
    pub time_secs: f32,
    pub bell_age_secs: f32,
}

struct PostProcessState {
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    uniform_bg: wgpu::BindGroup,
    offscreen_tex: wgpu::Texture,
    offscreen_view: wgpu::TextureView,
    offscreen_bg: wgpu::BindGroup,
    width: u32,
    height: u32,
}

const POST_PRELUDE: &str = r#"
struct PostUniform {
    resolution: vec2<f32>,
    time: f32,
    bell_age: f32,
    cursor_pos: vec2<f32>,
    prev_cursor_pos: vec2<f32>,
    cursor_size: vec2<f32>,
    cursor_age: f32,
    _pad: f32,
};

@group(0) @binding(0) var<uniform> post: PostUniform;
@group(1) @binding(0) var screen_tex: texture_2d<f32>;
@group(1) @binding(1) var screen_samp: sampler;

struct PostVertOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_post(@builtin(vertex_index) vid: u32) -> PostVertOut {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>( 3.0,  1.0),
        vec2<f32>(-1.0,  1.0),
    );
    var out: PostVertOut;
    let xy = p[vid];
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = vec2<f32>((xy.x + 1.0) * 0.5, (1.0 - xy.y) * 0.5);
    return out;
}
"#;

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
    post: Option<PostProcessState>,
    last_cursor_pos: [f32; 2],
    prev_cursor_pos: [f32; 2],
    last_cursor_move_time: f32,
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
            post: None,
            last_cursor_pos: [0.0, 0.0],
            prev_cursor_pos: [0.0, 0.0],
            last_cursor_move_time: 0.0,
        })
    }

    pub fn has_post_shader(&self) -> bool {
        self.post.is_some()
    }

    /// Install or clear a custom WGSL post-process fragment shader (`forn.window.shader`).
    /// Validation errors are caught via a wgpu error scope so a bad shader never crashes `forn`.
    pub fn set_post_shader(&mut self, wgsl_source: Option<&str>) -> Result<(), String> {
        let Some(src) = wgsl_source else {
            self.post = None;
            return Ok(());
        };

        let full_src = if src.contains("fn vs_post") || src.contains("fn vs_main") {
            src.to_string()
        } else {
            format!("{POST_PRELUDE}\n{src}")
        };
        let vs_entry = if full_src.contains("fn vs_main") {
            "vs_main"
        } else {
            "vs_post"
        };

        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("forn-post-shader"),
                source: wgpu::ShaderSource::Wgsl(full_src.into()),
            });

        let post_bgl = self
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("post-uniform-bgl"),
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

        let layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("post-layout"),
                bind_group_layouts: &[Some(&post_bgl), Some(&self.image_bind_group_layout)],
                immediate_size: 0,
            });

        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("post-pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some(vs_entry),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.surface_config.format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });

        if let Some(err) = pollster_block(scope.pop()) {
            return Err(format!("custom shader validation failed: {err}"));
        }

        let init_u = PostUniform {
            resolution: [
                self.surface_config.width as f32,
                self.surface_config.height as f32,
            ],
            time: 0.0,
            bell_age: 100.0,
            cursor_pos: [0.0, 0.0],
            prev_cursor_pos: [0.0, 0.0],
            cursor_size: [8.0, 16.0],
            cursor_age: 100.0,
            _pad: 0.0,
        };
        let uniform_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("post-uniform"),
                contents: bytemuck::bytes_of(&init_u),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
        let uniform_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("post-uniform-bg"),
            layout: &post_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });

        let (offscreen_tex, offscreen_view, offscreen_bg) = self.create_offscreen_target(
            self.surface_config.width,
            self.surface_config.height,
        );

        self.post = Some(PostProcessState {
            pipeline,
            uniform_buf,
            uniform_bg,
            offscreen_tex,
            offscreen_view,
            offscreen_bg,
            width: self.surface_config.width,
            height: self.surface_config.height,
        });
        Ok(())
    }

    fn create_offscreen_target(
        &self,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::TextureView, wgpu::BindGroup) {
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("forn-offscreen"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.surface_config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("forn-offscreen-bg"),
            layout: &self.image_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.image_sampler),
                },
            ],
        });
        (tex, view, bg)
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
        self.queue
            .write_buffer(&self.screen_buf, 0, bytemuck::bytes_of(&u));

        if self.post.is_some() {
            let (tex, view, bg) = self.create_offscreen_target(w, h);
            if let Some(ref mut p) = self.post {
                p.offscreen_tex = tex;
                p.offscreen_view = view;
                p.offscreen_bg = bg;
                p.width = w;
                p.height = h;
            }
        }
    }

    /// Render a terminal frame snapshot (plus progress/hints/HUD overlays and optional
    /// WGSL post-process pass) to the Wayland surface.
    pub fn draw(
        &mut self,
        frame: &FrameData,
        atlas: &mut FontAtlas,
        colors: &ColorConfig,
        overlays: &FrameOverlays<'_>,
    ) -> Result<(), String> {
        let pad_x = overlays.pad_x;
        let pad_y = overlays.pad_y;
        let opacity = overlays.opacity;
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
        let inv = 1.0 / ATLAS_SIZE as f32;

        let mut bg_rects: Vec<RectInstance> = Vec::with_capacity(frame.cells.len() + 32);
        let mut fg_rects: Vec<RectInstance> = Vec::new();
        let mut glyphs: Vec<GlyphInstance> = Vec::with_capacity(frame.cells.len() + 64);
        let mut overlay_rects: Vec<RectInstance> = Vec::new();
        let mut overlay_glyphs: Vec<GlyphInstance> = Vec::new();

        // 1. Cell backgrounds, underlines, strikethroughs & shaped text runs
        let mut i = 0;
        while i < frame.cells.len() {
            let cell = &frame.cells[i];
            if cell.flags.wide_spacer {
                i += 1;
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

            let Some(first_ch) = cell.text.chars().next() else {
                i += 1;
                continue;
            };

            // Procedural box-drawing cells always go through exact single-cell rasterization.
            if atlas.box_drawing_enabled() && boxdraw::is_box_drawing(first_ch) {
                if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                    ch: first_ch,
                    bold: cell.flags.bold,
                    italic: cell.flags.italic,
                }) {
                    glyphs.push(GlyphInstance {
                        pos: [x + g.left as f32, y + baseline - g.top as f32],
                        size: [g.width as f32, g.height as f32],
                        uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                        uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                        color: fg_rgba,
                        is_color: u32::from(g.is_color),
                        _pad: [0; 3],
                    });
                }
                i += 1;
                continue;
            }

            // Group contiguous same-style cells on the same row for OpenType ligatures & shaping.
            let run_start = i;
            let run_row = cell.row;
            let run_start_col = cell.col;
            let run_bold = cell.flags.bold;
            let run_italic = cell.flags.italic;
            let mut next_col = cell.col + cell.width_cells as u16;
            let mut j = i + 1;

            if atlas.ligatures_enabled() {
                while j < frame.cells.len() {
                    let c2 = &frame.cells[j];
                    if c2.flags.wide_spacer {
                        j += 1;
                        continue;
                    }
                    let c2_fg = if c2.selected {
                        colors.selection_fg.unwrap_or(c2.fg)
                    } else {
                        c2.fg
                    };
                    let c2_box = c2
                        .text
                        .chars()
                        .next()
                        .is_some_and(|ch| atlas.box_drawing_enabled() && boxdraw::is_box_drawing(ch));
                    if c2.row == run_row
                        && c2.col == next_col
                        && c2.flags.bold == run_bold
                        && c2.flags.italic == run_italic
                        && c2.flags.faint == cell.flags.faint
                        && c2_fg == fg_rgb
                        && !c2.text.is_empty()
                        && !c2_box
                    {
                        // Still emit backgrounds/decorations for the grouped cells.
                        let x2 = pad_x + c2.col as f32 * cw;
                        let span2 = cw * c2.width_cells as f32;
                        if c2.selected {
                            bg_rects.push(RectInstance {
                                pos: [x2, y],
                                size: [span2, ch],
                                color: colors.selection_bg.to_f32_rgba(1.0),
                            });
                        } else if let Some(bg2) = c2.bg {
                            bg_rects.push(RectInstance {
                                pos: [x2, y],
                                size: [span2, ch],
                                color: bg2.to_f32_rgba(1.0),
                            });
                        }
                        if c2.flags.underline {
                            let uy = (y + baseline + 2.0).min(y + ch - 1.0);
                            fg_rects.push(RectInstance {
                                pos: [x2, uy],
                                size: [span2, 1.0_f32.max(ch * 0.06)],
                                color: fg_rgba,
                            });
                        }
                        if c2.flags.strikethrough {
                            let sy = y + ch * 0.5;
                            fg_rects.push(RectInstance {
                                pos: [x2, sy],
                                size: [span2, 1.0_f32.max(ch * 0.06)],
                                color: fg_rgba,
                            });
                        }
                        next_col += c2.width_cells as u16;
                        j += 1;
                    } else {
                        break;
                    }
                }
            }

            let mut texts: Vec<&str> = Vec::with_capacity(j - run_start);
            let mut widths: Vec<u8> = Vec::with_capacity(j - run_start);
            for c in &frame.cells[run_start..j] {
                if !c.flags.wide_spacer {
                    texts.push(c.text.as_str());
                    widths.push(c.width_cells);
                }
            }

            let shaped = atlas.shape_run(&texts, &widths, run_bold, run_italic);
            let run_x0 = pad_x + run_start_col as f32 * cw;
            for sg in shaped {
                let gx = (run_x0 + sg.col_offset * cw + sg.x_offset + sg.glyph.left as f32).round();
                let gy = (y + baseline + sg.y_offset - sg.glyph.top as f32).round();
                glyphs.push(GlyphInstance {
                    pos: [gx, gy],
                    size: [sg.glyph.width as f32, sg.glyph.height as f32],
                    uv_pos: [sg.glyph.x as f32 * inv, sg.glyph.y as f32 * inv],
                    uv_size: [sg.glyph.width as f32 * inv, sg.glyph.height as f32 * inv],
                    color: fg_rgba,
                    is_color: u32::from(sg.glyph.is_color),
                    _pad: [0; 3],
                });
            }

            i = j;
        }

        // 2. Scrollback search highlights (Phase 1)
        for sh in &frame.search_highlights {
            let hx = pad_x + sh.start_col as f32 * cw;
            let hy = pad_y + sh.row as f32 * ch;
            let hw = (sh.end_col.saturating_sub(sh.start_col) + 1) as f32 * cw;
            let col = if sh.selected {
                Rgb::new(0xff, 0x9e, 0x64).to_f32_rgba(0.60)
            } else {
                Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(0.32)
            };
            bg_rects.push(RectInstance {
                pos: [hx, hy],
                size: [hw, ch],
                color: col,
            });
        }

        // 3. Cursor rect(s) + track cursor motion for custom post-process shaders (Phase 4)
        let mut cursor_pos = self.last_cursor_pos;
        if let Some(cur) = frame.cursor {
            let cx = pad_x + cur.col as f32 * cw;
            let cy = pad_y + cur.row as f32 * ch;
            if (cx - self.last_cursor_pos[0]).abs() > 0.5 || (cy - self.last_cursor_pos[1]).abs() > 0.5 {
                self.prev_cursor_pos = self.last_cursor_pos;
                self.last_cursor_pos = [cx, cy];
                self.last_cursor_move_time = overlays.time_secs;
            }
            cursor_pos = [cx, cy];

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

        // 4. OSC 9;4 Top Progress Bar (Phase 2)
        let win_w = self.surface_config.width as f32;
        if let Some(prog) = overlays.progress {
            let bar_h = 3.0_f32;
            match prog.kind {
                ProgressKind::Remove => {}
                ProgressKind::Set => {
                    let frac = (prog.percent.unwrap_or(0).min(100) as f32) / 100.0;
                    overlay_rects.push(RectInstance {
                        pos: [0.0, 0.0],
                        size: [win_w * frac, bar_h],
                        color: Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.95),
                    });
                }
                ProgressKind::Error => {
                    let frac = (prog.percent.unwrap_or(100).min(100) as f32) / 100.0;
                    overlay_rects.push(RectInstance {
                        pos: [0.0, 0.0],
                        size: [win_w * frac, bar_h],
                        color: Rgb::new(0xf7, 0x76, 0x8e).to_f32_rgba(0.95),
                    });
                }
                ProgressKind::Pause => {
                    let frac = (prog.percent.unwrap_or(100).min(100) as f32) / 100.0;
                    overlay_rects.push(RectInstance {
                        pos: [0.0, 0.0],
                        size: [win_w * frac, bar_h],
                        color: Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(0.95),
                    });
                }
                ProgressKind::Indeterminate => {
                    let span = win_w * 0.25;
                    let phase = (overlays.time_secs * 0.65).fract();
                    let px = phase * (win_w + span) - span;
                    overlay_rects.push(RectInstance {
                        pos: [px.max(0.0), 0.0],
                        size: [span, bar_h],
                        color: Rgb::new(0x7d, 0xcf, 0xff).to_f32_rgba(0.95),
                    });
                }
            }
        }

        // 5. Keyboard Hint Mode Badges (Phase 3)
        for hint in overlays.hints {
            let hx = pad_x + hint.start_col as f32 * cw;
            let hy = pad_y + hint.row as f32 * ch;
            let span_w = (hint.end_col.saturating_sub(hint.start_col) + 1) as f32 * cw;
            // Subtle underline across the full target token.
            overlay_rects.push(RectInstance {
                pos: [hx, hy + ch - 2.0],
                size: [span_w, 2.0],
                color: Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(0.85),
            });

            // High-contrast badge on the start cell(s).
            let badge_w = (hint.label.len() as f32 * cw + 4.0).max(cw + 2.0);
            overlay_rects.push(RectInstance {
                pos: [hx - 2.0, hy],
                size: [badge_w, ch],
                color: Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(0.98),
            });

            for (ci, ch_label) in hint.label.chars().enumerate() {
                if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                    ch: ch_label.to_ascii_uppercase(),
                    bold: true,
                    italic: false,
                }) {
                    let c = if ci < overlays.hint_typed_len {
                        Rgb::new(0xf7, 0x76, 0x8e).to_f32_rgba(1.0)
                    } else {
                        Rgb::new(0x15, 0x16, 0x1e).to_f32_rgba(1.0)
                    };
                    overlay_glyphs.push(GlyphInstance {
                        pos: [hx + ci as f32 * cw + g.left as f32, hy + baseline - g.top as f32],
                        size: [g.width as f32, g.height as f32],
                        uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                        uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                        color: c,
                        is_color: 0,
                        _pad: [0; 3],
                    });
                }
            }
        }

        // 6. Transient GPU HUD Pills (top-right: search bar, scroll offset, zoom, "Copied", bell)
        if !overlays.hud_pills.is_empty() {
            let mut pill_y = pad_y.max(8.0);
            let pill_pad_x = (cw * 0.8).round().max(6.0);
            let pill_pad_y = (ch * 0.2).round().max(3.0);
            let pill_h = ch + pill_pad_y * 2.0;

            for text in overlays.hud_pills {
                let text_w = text.chars().count() as f32 * cw;
                let pill_w = text_w + pill_pad_x * 2.0;
                let pill_x = (win_w - pad_x.max(8.0) - pill_w).max(4.0);

                // Subtle 1px accent border + dark translucent pill body.
                overlay_rects.push(RectInstance {
                    pos: [pill_x - 1.0, pill_y - 1.0],
                    size: [pill_w + 2.0, pill_h + 2.0],
                    color: Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.65),
                });
                overlay_rects.push(RectInstance {
                    pos: [pill_x, pill_y],
                    size: [pill_w, pill_h],
                    color: Rgb::new(0x1f, 0x23, 0x35).to_f32_rgba(0.94),
                });

                let text_x0 = pill_x + pill_pad_x;
                let text_y = pill_y + pill_pad_y;
                let text_col = Rgb::new(0xc0, 0xca, 0xf5).to_f32_rgba(1.0);
                for (ci, c) in text.chars().enumerate() {
                    if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                        ch: c,
                        bold: false,
                        italic: false,
                    }) {
                        overlay_glyphs.push(GlyphInstance {
                            pos: [
                                text_x0 + ci as f32 * cw + g.left as f32,
                                text_y + baseline - g.top as f32,
                            ],
                            size: [g.width as f32, g.height as f32],
                            uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                            uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                            color: text_col,
                            is_color: u32::from(g.is_color),
                            _pad: [0; 3],
                        });
                    }
                }
                pill_y += pill_h + 6.0;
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

        let make_vbuf = |label: &str, bytes: &[u8]| -> Option<wgpu::Buffer> {
            (!bytes.is_empty()).then(|| {
                self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some(label),
                    contents: bytes,
                    usage: wgpu::BufferUsages::VERTEX,
                })
            })
        };

        let bg_buf = make_vbuf("bg-rects", bytemuck::cast_slice(&bg_rects));
        let fg_buf = make_vbuf("fg-rects", bytemuck::cast_slice(&fg_rects));
        let glyph_buf = make_vbuf("glyphs", bytemuck::cast_slice(&glyphs));
        let ov_rect_buf = make_vbuf("ov-rects", bytemuck::cast_slice(&overlay_rects));
        let ov_glyph_buf = make_vbuf("ov-glyphs", bytemuck::cast_slice(&overlay_glyphs));

        let output = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err("surface validation error".to_string());
            }
        };

        let swap_view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        if let Some(ref post) = self.post {
            let pu = PostUniform {
                resolution: [
                    self.surface_config.width as f32,
                    self.surface_config.height as f32,
                ],
                time: overlays.time_secs,
                bell_age: overlays.bell_age_secs,
                cursor_pos,
                prev_cursor_pos: self.prev_cursor_pos,
                cursor_size: [cw, ch],
                cursor_age: (overlays.time_secs - self.last_cursor_move_time).max(0.0),
                _pad: 0.0,
            };
            self.queue
                .write_buffer(&post.uniform_buf, 0, bytemuck::bytes_of(&pu));
        }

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

        // Main scene pass (renders to offscreen texture if custom post-shader is active, else swapchain).
        let scene_target: &wgpu::TextureView = match self.post {
            Some(ref post) => &post.offscreen_view,
            None => &swap_view,
        };

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("forn-scene-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_target,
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

            self.draw_image_list(&mut pass, &below_bg_imgs);

            if let Some(ref buf) = bg_buf {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..bg_rects.len() as u32);
            }

            self.draw_image_list(&mut pass, &below_text_imgs);

            if let Some(ref buf) = glyph_buf {
                pass.set_pipeline(&self.glyph_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..glyphs.len() as u32);
            }

            if let Some(ref buf) = fg_buf {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..fg_rects.len() as u32);
            }

            self.draw_image_list(&mut pass, &above_text_imgs);

            // GPU overlays (progress bar, hint badges, transient HUD pills)
            if let Some(ref buf) = ov_rect_buf {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..overlay_rects.len() as u32);
            }
            if let Some(ref buf) = ov_glyph_buf {
                pass.set_pipeline(&self.glyph_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..overlay_glyphs.len() as u32);
            }
        }

        // Optional custom WGSL post-process pass into the swapchain (Phase 4).
        if let Some(ref post) = self.post {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("forn-post-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &swap_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&post.pipeline);
            pass.set_bind_group(0, &post.uniform_bg, &[]);
            pass.set_bind_group(1, &post.offscreen_bg, &[]);
            pass.draw(0..3, 0..1);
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

/// Tiny zero-dependency blocking executor for the one-shot wgpu setup/validation futures.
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
