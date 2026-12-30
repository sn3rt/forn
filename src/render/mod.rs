use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use kine::spring::Spring;
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wgpu::util::DeviceExt;

use crate::boxdraw;
use crate::config::{AnimationConfig, ColorConfig, CursorShape, Rgb};
use crate::font::{ATLAS_SIZE, FontAtlas, GlyphKey, char_may_ligate};
use crate::hints::{DropPicker, HelpOverlay, Hint};
use crate::term::{CellText, FrameData, KittyImagePixels, KittyLayer, ProgressInfo, ProgressKind};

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
struct QuadInstance {
    tl: [f32; 2],
    tr: [f32; 2],
    br: [f32; 2],
    bl: [f32; 2],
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
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

/// Persistent CPU vector + growable GPU vertex buffer (zero `vkCreateBuffer` per frame).
struct GpuInstanceBuf<T: Pod> {
    cpu: Vec<T>,
    gpu: Option<wgpu::Buffer>,
    capacity_bytes: u64,
    label: &'static str,
}

impl<T: Pod> GpuInstanceBuf<T> {
    fn new(label: &'static str) -> Self {
        Self {
            cpu: Vec::new(),
            gpu: None,
            capacity_bytes: 0,
            label,
        }
    }

    fn clear(&mut self) {
        self.cpu.clear();
    }

    fn push(&mut self, val: T) {
        self.cpu.push(val);
    }

    fn len(&self) -> u32 {
        self.cpu.len() as u32
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        if self.cpu.is_empty() {
            return;
        }
        let bytes: &[u8] = bytemuck::cast_slice(&self.cpu);
        let needed = bytes.len() as u64;
        if self.gpu.is_none() || needed > self.capacity_bytes {
            let new_cap = needed.next_power_of_two().max(4096);
            self.gpu = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: new_cap,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.capacity_bytes = new_cap;
        }
        if let Some(ref buf) = self.gpu {
            queue.write_buffer(buf, 0, bytes);
        }
    }

    fn slice(&self) -> Option<(wgpu::BufferSlice<'_>, u32)> {
        if self.cpu.is_empty() {
            return None;
        }
        let bytes_len = (std::mem::size_of_val(self.cpu.as_slice())) as u64;
        self.gpu
            .as_ref()
            .map(|b| (b.slice(0..bytes_len), self.cpu.len() as u32))
    }
}

fn push_underline(
    buf: &mut GpuInstanceBuf<RectInstance>,
    flags: crate::term::CellFlags,
    [x, y, width, height]: [f32; 4],
    baseline: f32,
    foreground: [f32; 4],
) {
    use libghostty_vt::style::Underline;
    let Some(style) = flags.underline else { return };
    let color = flags
        .underline_color
        .map_or(foreground, |c| c.to_f32_rgba(foreground[3]));
    let stroke = (height * 0.06).round().max(1.0);
    let extent = match style {
        Underline::Double | Underline::Curly => 3.0 * stroke,
        _ => stroke,
    };
    let top = y + (baseline + stroke + 1.0).min(height - extent).max(0.0);
    let mut line = |dx: f32, dy: f32, w: f32| {
        buf.push(RectInstance {
            pos: [x + dx, top + dy],
            size: [w.min(width - dx), stroke.min(height - (top - y) - dy)],
            color,
        });
    };
    match style {
        Underline::Double if extent <= height => {
            line(0.0, 0.0, width);
            line(0.0, 2.0 * stroke, width);
        }
        Underline::Curly if extent <= height => {
            for i in 0..width as u32 {
                let t = (x + i as f32) * std::f32::consts::TAU / (6.0 * stroke);
                line(i as f32, ((1.0 + t.sin()) * stroke).round(), 1.0);
            }
        }
        Underline::Dotted | Underline::Dashed => {
            let dash = if style == Underline::Dotted {
                stroke
            } else {
                4.0 * stroke
            };
            let period = dash + stroke * 2.0;
            // Keep the pattern aligned across cells and shaping runs.
            let mut dx = -(x % period);
            while dx < width {
                if dx + dash > 0.0 {
                    line(dx.max(0.0), 0.0, dash + dx.min(0.0));
                }
                dx += period;
            }
        }
        _ => line(0.0, 0.0, width),
    }
}

#[inline]
fn push_bg_rect(
    buf: &mut GpuInstanceBuf<RectInstance>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: [f32; 4],
) {
    if let Some(last) = buf.cpu.last_mut()
        && (last.pos[1] - y).abs() < 0.25
        && (last.size[1] - h).abs() < 0.25
        && last.color == color
        && ((last.pos[0] + last.size[0]) - x).abs() < 0.5
    {
        last.size[0] += w;
        return;
    }
    buf.push(RectInstance {
        pos: [x, y],
        size: [w, h],
        color,
    });
}

/// Optional GPU HUD, layout padding/opacity & effect overlays passed into each rendered frame.
pub struct FrameOverlays<'a> {
    pub now: Instant,
    pub animations: &'a AnimationConfig,
    pub pad_x: f32,
    pub pad_y: f32,
    pub opacity: f32,
    pub progress: Option<ProgressInfo>,
    pub hints: &'a [&'a Hint],
    pub hint_typed_len: usize,
    /// `(label, visibility 0.0..=1.0)` for top-right GPU HUD pills / animated toasts.
    pub hud_pills: &'a [(String, f32)],
    pub drop_picker: Option<&'a DropPicker>,
    /// Eased `0.0..=1.0` visibility for the drop-picker modal (drives fade + subtle glide).
    pub drop_picker_progress: f32,
    pub help_overlay: Option<&'a HelpOverlay>,
    /// Eased `0.0..=1.0` visibility for the shortcuts help modal (drives fade + subtle glide).
    pub help_overlay_progress: f32,
    /// Eased `0.0..=1.0` intensity for the built-in `kine::clock::Timeline` visual-bell pulse.
    pub bell_intensity: f32,
    pub time_secs: f32,
    pub bell_age_secs: f32,
    /// `true` during the "off" half of a cursor blink.
    pub cursor_blinked_off: bool,
}

/// Hit-test result for the centered GPU drop-action picker modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropPickerHit {
    Row(usize),
    InsideCard,
    Outside,
}

struct DropCardLayout {
    card_x: f32,
    card_y: f32,
    card_w: f32,
    card_h: f32,
    pad_x: f32,
    header_h: f32,
    row_h: f32,
    rows_y0: f32,
    footer_y: f32,
    footer_h: f32,
}

fn drop_card_layout(win_w: f32, win_h: f32, cw: f32, ch: f32, item_count: usize) -> DropCardLayout {
    let pad_x = (cw * 1.4).round().max(10.0);
    let card_w = (cw * 40.0 + pad_x * 2.0).min((win_w - 16.0).max(160.0));
    let header_h = (ch * 1.65).round().max(ch + 10.0);
    let row_h = (ch * 1.5).round().max(ch + 8.0);
    let footer_h = (ch * 1.4).round().max(ch + 6.0);
    let card_h = header_h + 1.0 + item_count as f32 * row_h + 1.0 + footer_h;
    let card_x = ((win_w - card_w) * 0.5).round().max(8.0);
    let card_y = ((win_h - card_h) * 0.5).round().max(8.0);
    let rows_y0 = card_y + header_h + 1.0;
    let footer_y = rows_y0 + item_count as f32 * row_h + 1.0;
    DropCardLayout {
        card_x,
        card_y,
        card_w,
        card_h,
        pad_x,
        header_h,
        row_h,
        rows_y0,
        footer_y,
        footer_h,
    }
}

/// Hit-test physical pixel coordinates `(px, py)` against the centered GPU drop-action picker.
pub fn drop_picker_hit_test(
    win_w: u32,
    win_h: u32,
    cw: u32,
    ch: u32,
    item_count: usize,
    px: f32,
    py: f32,
) -> DropPickerHit {
    let layout = drop_card_layout(win_w as f32, win_h as f32, cw as f32, ch as f32, item_count);
    if px < layout.card_x
        || px > layout.card_x + layout.card_w
        || py < layout.card_y
        || py > layout.card_y + layout.card_h
    {
        return DropPickerHit::Outside;
    }
    if py >= layout.rows_y0 && py < layout.rows_y0 + item_count as f32 * layout.row_h {
        let idx = ((py - layout.rows_y0) / layout.row_h) as usize;
        if idx < item_count {
            return DropPickerHit::Row(idx);
        }
    }
    DropPickerHit::InsideCard
}

struct HelpCardLayout {
    card_x: f32,
    card_y: f32,
    card_w: f32,
    card_h: f32,
    pad_x: f32,
    header_h: f32,
    row_h: f32,
    rows_y0: f32,
    footer_y: f32,
    footer_h: f32,
    visible_rows: usize,
    max_visible: usize,
}

fn help_card_layout(win_w: f32, win_h: f32, cw: f32, ch: f32, item_count: usize) -> HelpCardLayout {
    let pad_x = (cw * 1.5).round().max(12.0);
    let card_w = (cw * 60.0 + pad_x * 2.0).min((win_w - 24.0).max(200.0));
    let header_h = (ch * 1.65).round().max(ch + 10.0);
    let row_h = (ch * 1.42).round().max(ch + 6.0);
    let footer_h = (ch * 1.4).round().max(ch + 6.0);
    let avail_h = (win_h - 48.0 - header_h - footer_h - 2.0).max(row_h * 3.0);
    let max_visible = (avail_h / row_h).floor().max(3.0) as usize;
    let visible_rows = item_count.min(max_visible).max(1);
    let card_h = header_h + 1.0 + visible_rows as f32 * row_h + 1.0 + footer_h;
    let card_x = ((win_w - card_w) * 0.5).round().max(8.0);
    let card_y = ((win_h - card_h) * 0.5).round().max(8.0);
    let rows_y0 = card_y + header_h + 1.0;
    let footer_y = rows_y0 + visible_rows as f32 * row_h + 1.0;
    HelpCardLayout {
        card_x,
        card_y,
        card_w,
        card_h,
        pad_x,
        header_h,
        row_h,
        rows_y0,
        footer_y,
        footer_h,
        visible_rows,
        max_visible,
    }
}

/// Maximum number of visible rows in the centered Help overlay for the given window/cell size.
pub fn help_overlay_max_visible(win_w: u32, win_h: u32, cw: u32, ch: u32) -> usize {
    help_card_layout(win_w as f32, win_h as f32, cw as f32, ch as f32, 64).max_visible
}

/// Hit-test physical pixel coordinates `(px, py)` against the centered GPU Help overlay.
/// Returns `DropPickerHit::Row(absolute_entry_index)` when over a visible entry row.
pub fn help_overlay_hit_test(
    win_w: u32,
    win_h: u32,
    cw: u32,
    ch: u32,
    help: &HelpOverlay,
    px: f32,
    py: f32,
) -> DropPickerHit {
    let item_count = help.entries.len();
    let layout = help_card_layout(win_w as f32, win_h as f32, cw as f32, ch as f32, item_count);
    if px < layout.card_x
        || px > layout.card_x + layout.card_w
        || py < layout.card_y
        || py > layout.card_y + layout.card_h
    {
        return DropPickerHit::Outside;
    }
    if py >= layout.rows_y0 && py < layout.rows_y0 + layout.visible_rows as f32 * layout.row_h {
        let rel = ((py - layout.rows_y0) / layout.row_h) as usize;
        let abs = help.scroll + rel;
        if abs < item_count {
            return DropPickerHit::Row(abs);
        }
    }
    DropPickerHit::InsideCard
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
    max_texture_dim: u32,
    is_srgb_surface: bool,
    screen_buf: wgpu::Buffer,
    screen_bind_group: wgpu::BindGroup,
    atlas_texture: wgpu::Texture,
    atlas_bind_group: wgpu::BindGroup,
    image_bind_group_layout: wgpu::BindGroupLayout,
    image_sampler: wgpu::Sampler,
    rect_pipeline: wgpu::RenderPipeline,
    quad_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    image_pipeline: wgpu::RenderPipeline,
    gpu_images: HashMap<u32, GpuImage>,
    bg_buf: GpuInstanceBuf<RectInstance>,
    fg_buf: GpuInstanceBuf<RectInstance>,
    cursor_quad_buf: GpuInstanceBuf<QuadInstance>,
    glyph_buf: GpuInstanceBuf<GlyphInstance>,
    ov_rect_buf: GpuInstanceBuf<RectInstance>,
    ov_glyph_buf: GpuInstanceBuf<GlyphInstance>,
    img_buf: GpuInstanceBuf<ImageInstance>,
    img_draw_ids: Vec<(u32, u32)>,
    post: Option<PostProcessState>,
    cursor_spring: Option<Spring<2>>,
    cursor_spring_settled: bool,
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
                power_preference: wgpu::PowerPreference::None,
                compatible_surface: Some(&surface),
                force_fallback_adapter: true,
                apply_limit_buckets: false,
            }))
        } else {
            pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::None,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .or_else(|_| {
                pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::None,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: true,
                    apply_limit_buckets: false,
                }))
            })
        }
        .map_err(|e| format!("no compatible Vulkan GPU adapter found: {e}"))?;

        let adapter_info = adapter.get_info();
        if adapter_info.device_type == wgpu::DeviceType::Cpu && !force_sw {
            eprintln!(
                "forn: warning: using CPU software Vulkan adapter '{}' (expect higher CPU usage; check GPU Vulkan ICD)",
                adapter_info.name
            );
        }

        let adapter_limits = adapter.limits();
        let mut required_limits =
            wgpu::Limits::downlevel_defaults().or_worse_values_from(&adapter_limits);
        required_limits.max_texture_dimension_1d = adapter_limits.max_texture_dimension_1d;
        required_limits.max_texture_dimension_2d = adapter_limits.max_texture_dimension_2d;
        required_limits.max_texture_dimension_3d = adapter_limits.max_texture_dimension_3d;
        required_limits.max_texture_array_layers = adapter_limits.max_texture_array_layers;

        let (device, queue) = pollster_block(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("forn-device"),
            required_features: wgpu::Features::empty(),
            required_limits,
            ..Default::default()
        }))
        .map_err(|e| format!("failed to open Vulkan device: {e}"))?;

        device.on_uncaptured_error(std::sync::Arc::new(|err| {
            eprintln!("forn: wgpu error: {err}");
        }));

        let max_texture_dim = device.limits().max_texture_dimension_2d.max(1);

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

        // Prefer non-blocking tear-free Mailbox on Wayland (wl_surface.frame already paces
        // frames to compositor vblank), falling back to Fifo.
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes[0]
        };

        let w = width.clamp(1, max_texture_dim);
        let h = height.clamp(1, max_texture_dim);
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

        let quad_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("quad-pipeline"),
            layout: Some(&rect_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_quad"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<QuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x2,
                        1 => Float32x2,
                        2 => Float32x2,
                        3 => Float32x2,
                        4 => Float32x4,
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
            max_texture_dim,
            is_srgb_surface,
            screen_buf,
            screen_bind_group,
            atlas_texture,
            atlas_bind_group,
            image_bind_group_layout: tex_bgl,
            image_sampler,
            rect_pipeline,
            quad_pipeline,
            glyph_pipeline,
            image_pipeline,
            gpu_images: HashMap::new(),
            bg_buf: GpuInstanceBuf::new("bg-rects"),
            fg_buf: GpuInstanceBuf::new("fg-rects"),
            cursor_quad_buf: GpuInstanceBuf::new("cursor-quads"),
            glyph_buf: GpuInstanceBuf::new("glyphs"),
            ov_rect_buf: GpuInstanceBuf::new("ov-rects"),
            ov_glyph_buf: GpuInstanceBuf::new("ov-glyphs"),
            img_buf: GpuInstanceBuf::new("kitty-imgs"),
            img_draw_ids: Vec::new(),
            post: None,
            cursor_spring: None,
            cursor_spring_settled: true,
            last_cursor_pos: [0.0, 0.0],
            prev_cursor_pos: [0.0, 0.0],
            last_cursor_move_time: -100.0,
        })
    }

    pub fn has_post_shader(&self) -> bool {
        self.post.is_some()
    }

    /// Returns `true` while a post-process shader cursor-trail animation is actively decaying.
    pub fn post_animation_active(&self, time_secs: f32) -> bool {
        self.post.is_some() && (time_secs - self.last_cursor_move_time) < 0.25
    }

    /// Returns `true` while any `kine` cursor spring or post-shader animation is still in flight.
    /// Once the final crisp settled frame has been drawn, returns `false` so `forn` sleeps at 0% idle CPU.
    pub fn has_active_animations(&self, now: Instant, time_secs: f32) -> bool {
        let _ = now;
        (self.cursor_spring.is_some() && !self.cursor_spring_settled)
            || self.post_animation_active(time_secs)
    }

    /// Snap/clear cursor spring state (e.g. on window resize or font zoom so the cursor
    /// doesn't fly across the resized grid).
    pub fn reset_cursor_spring(&mut self) {
        self.cursor_spring = None;
        self.cursor_spring_settled = true;
    }

    /// Install or clear a custom WGSL post-process fragment shader (`forn.window.shader`).
    /// Automatically injects `POST_PRELUDE` and `kine::shaders::wgsl` helpers unless the shader
    /// defines its own vertex entry point.
    /// Validation errors are caught via a wgpu error scope so a bad shader never crashes `forn`.
    pub fn set_post_shader(&mut self, wgsl_source: Option<&str>) -> Result<(), String> {
        let Some(src) = wgsl_source else {
            self.post = None;
            return Ok(());
        };

        let full_src = compose_post_shader(src);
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

        let (offscreen_tex, offscreen_view, offscreen_bg) =
            self.create_offscreen_target(self.surface_config.width, self.surface_config.height);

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
                width: width.clamp(1, self.max_texture_dim),
                height: height.clamp(1, self.max_texture_dim),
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

    /// Resize the Vulkan swapchain (and optional post-process offscreen target), clamping to
    /// the device's `max_texture_dimension_2d`. Returns the actual configured `(width, height)`.
    pub fn resize(&mut self, width: u32, height: u32) -> (u32, u32) {
        let w = width.clamp(1, self.max_texture_dim);
        let h = height.clamp(1, self.max_texture_dim);
        if self.surface_config.width == w && self.surface_config.height == h {
            return (w, h);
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
        (w, h)
    }

    /// Render a terminal frame snapshot (plus progress/hints/HUD overlays and optional
    /// WGSL post-process pass) to the Wayland surface.
    /// Returns `Ok(true)` if a swapchain frame was presented, or `Ok(false)` if skipped.
    pub fn draw(
        &mut self,
        frame: &FrameData,
        atlas: &mut FontAtlas,
        colors: &ColorConfig,
        overlays: &FrameOverlays<'_>,
        on_before_present: impl FnOnce(),
    ) -> Result<bool, String> {
        atlas.begin_frame();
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
        let box_drawing = atlas.box_drawing_enabled();
        let ligatures = atlas.ligatures_enabled();

        self.bg_buf.clear();
        self.fg_buf.clear();
        self.cursor_quad_buf.clear();
        self.glyph_buf.clear();
        self.ov_rect_buf.clear();
        self.ov_glyph_buf.clear();

        // 1. Cell backgrounds (horizontally coalesced), decorations & fast-path/shaped glyphs
        let mut i = 0;
        let cells_len = frame.cells.len();
        let mut run_texts: Vec<String> = Vec::new();
        let mut run_widths: Vec<u8> = Vec::new();

        // The cell under a solid block cursor is drawn as its own run so its glyph and
        // decorations can be recolored with `cursor_text` once the cursor position is known.
        let block_cursor = frame
            .cursor
            .filter(|c| c.shape == CursorShape::Block && !c.hollow)
            .map(|c| (c.col, c.row));
        let mut cursor_width_cells: u8 = 1;
        let mut cursor_run_open = false;
        let mut cursor_glyphs = 0..0;
        let mut cursor_decorations = 0..0;

        while i < cells_len {
            let cell = &frame.cells[i];
            if cursor_run_open {
                cursor_glyphs.end = self.glyph_buf.cpu.len();
                cursor_decorations.end = self.fg_buf.cpu.len();
                cursor_run_open = false;
            }
            if cell.flags.wide_spacer {
                i += 1;
                continue;
            }

            let x = pad_x + cell.col as f32 * cw;
            let y = pad_y + cell.row as f32 * ch;
            let cell_span = cw * cell.width_cells as f32;
            let under_cursor = block_cursor == Some((cell.col, cell.row));
            if under_cursor {
                cursor_width_cells = cell.width_cells;
                cursor_run_open = true;
                cursor_glyphs = self.glyph_buf.cpu.len()..self.glyph_buf.cpu.len();
                cursor_decorations = self.fg_buf.cpu.len()..self.fg_buf.cpu.len();
            }

            if cell.selected {
                push_bg_rect(
                    &mut self.bg_buf,
                    x,
                    y,
                    cell_span,
                    ch,
                    colors.selection_bg.to_f32_rgba(1.0),
                );
            } else if let Some(bg) = cell.bg {
                push_bg_rect(&mut self.bg_buf, x, y, cell_span, ch, bg.to_f32_rgba(1.0));
            }

            let fg_rgb = if cell.selected {
                colors.selection_fg.unwrap_or(cell.fg)
            } else {
                cell.fg
            };
            let fg_alpha = if cell.flags.faint { 0.65 } else { 1.0 };
            let fg_rgba = fg_rgb.to_f32_rgba(fg_alpha);

            push_underline(
                &mut self.fg_buf,
                cell.flags,
                [x, y, cell_span, ch],
                baseline,
                fg_rgba,
            );
            if cell.flags.strikethrough {
                let sy = y + ch * 0.5;
                self.fg_buf.push(RectInstance {
                    pos: [x, sy],
                    size: [cell_span, 1.0_f32.max(ch * 0.06)],
                    color: fg_rgba,
                });
            }

            let first_ch = match cell.text {
                CellText::Empty => {
                    i += 1;
                    continue;
                }
                CellText::Char(c) => c,
                CellText::Cluster(_, _) => match frame.first_char(cell.text) {
                    Some(c) => c,
                    None => {
                        i += 1;
                        continue;
                    }
                },
            };

            // Procedural box-drawing cells always go through exact single-cell rasterization.
            if box_drawing
                && matches!(cell.text, CellText::Char(_))
                && boxdraw::is_box_drawing(first_ch)
            {
                if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                    ch: first_ch,
                    bold: cell.flags.bold,
                    italic: cell.flags.italic,
                }) {
                    self.glyph_buf.push(GlyphInstance {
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

            // Group contiguous same-style cells on the same row.
            let run_start = i;
            let run_row = cell.row;
            let run_start_col = cell.col;
            let run_bold = cell.flags.bold;
            let run_italic = cell.flags.italic;
            let mut next_col = cell.col + cell.width_cells as u16;
            let mut has_cluster = matches!(cell.text, CellText::Cluster(_, _));
            let mut has_ligature_cand = ligatures && char_may_ligate(first_ch);
            let mut run_cell_count: usize = 1;
            let mut j = i + 1;

            if ligatures && !under_cursor {
                while j < cells_len {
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
                    let c2_box = matches!(c2.text, CellText::Char(ch2) if box_drawing && boxdraw::is_box_drawing(ch2));
                    if c2.row == run_row
                        && c2.col == next_col
                        && c2.flags.bold == run_bold
                        && c2.flags.italic == run_italic
                        && c2.flags.faint == cell.flags.faint
                        && c2_fg == fg_rgb
                        && !c2.text.is_empty()
                        && !c2_box
                        && block_cursor != Some((c2.col, c2.row))
                    {
                        let x2 = pad_x + c2.col as f32 * cw;
                        let span2 = cw * c2.width_cells as f32;
                        if c2.selected {
                            push_bg_rect(
                                &mut self.bg_buf,
                                x2,
                                y,
                                span2,
                                ch,
                                colors.selection_bg.to_f32_rgba(1.0),
                            );
                        } else if let Some(bg2) = c2.bg {
                            push_bg_rect(&mut self.bg_buf, x2, y, span2, ch, bg2.to_f32_rgba(1.0));
                        }
                        push_underline(
                            &mut self.fg_buf,
                            c2.flags,
                            [x2, y, span2, ch],
                            baseline,
                            fg_rgba,
                        );
                        if c2.flags.strikethrough {
                            let sy = y + ch * 0.5;
                            self.fg_buf.push(RectInstance {
                                pos: [x2, sy],
                                size: [span2, 1.0_f32.max(ch * 0.06)],
                                color: fg_rgba,
                            });
                        }
                        match c2.text {
                            CellText::Cluster(_, _) => has_cluster = true,
                            CellText::Char(ch2) => {
                                if !has_ligature_cand && char_may_ligate(ch2) {
                                    has_ligature_cand = true;
                                }
                            }
                            CellText::Empty => {}
                        }
                        run_cell_count += 1;
                        next_col += c2.width_cells as u16;
                        j += 1;
                    } else {
                        break;
                    }
                }
            }

            let needs_shaping = has_cluster || (has_ligature_cand && run_cell_count >= 2);
            if !needs_shaping {
                // O(1) fast path: zero allocations, flat ASCII array / glyph map lookup.
                for c in &frame.cells[run_start..j] {
                    if c.flags.wide_spacer {
                        continue;
                    }
                    if let CellText::Char(ch_single) = c.text
                        && let Some(g) = atlas.get_or_rasterize(GlyphKey {
                            ch: ch_single,
                            bold: run_bold,
                            italic: run_italic,
                        })
                    {
                        let cx = pad_x + c.col as f32 * cw;
                        self.glyph_buf.push(GlyphInstance {
                            pos: [
                                (cx + g.left as f32).round(),
                                (y + baseline - g.top as f32).round(),
                            ],
                            size: [g.width as f32, g.height as f32],
                            uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                            uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                            color: fg_rgba,
                            is_color: u32::from(g.is_color),
                            _pad: [0; 3],
                        });
                    }
                }
            } else {
                // Complex/ligature run path: hits `atlas.run_cache` in O(1) on repeat frames.
                run_texts.clear();
                run_widths.clear();
                let mut ch_buf = [0u8; 4];
                for c in &frame.cells[run_start..j] {
                    if !c.flags.wide_spacer {
                        run_texts.push(frame.cell_str(c.text, &mut ch_buf).to_string());
                        run_widths.push(c.width_cells);
                    }
                }
                let refs: Vec<&str> = run_texts.iter().map(String::as_str).collect();
                let shaped = atlas.shape_run(&refs, &run_widths, run_bold, run_italic);
                let run_x0 = pad_x + run_start_col as f32 * cw;
                for sg in shaped {
                    let gx =
                        (run_x0 + sg.col_offset * cw + sg.x_offset + sg.glyph.left as f32).round();
                    let gy = (y + baseline + sg.y_offset - sg.glyph.top as f32).round();
                    self.glyph_buf.push(GlyphInstance {
                        pos: [gx, gy],
                        size: [sg.glyph.width as f32, sg.glyph.height as f32],
                        uv_pos: [sg.glyph.x as f32 * inv, sg.glyph.y as f32 * inv],
                        uv_size: [sg.glyph.width as f32 * inv, sg.glyph.height as f32 * inv],
                        color: fg_rgba,
                        is_color: u32::from(sg.glyph.is_color),
                        _pad: [0; 3],
                    });
                }
            }

            i = j;
        }
        if cursor_run_open {
            cursor_glyphs.end = self.glyph_buf.cpu.len();
            cursor_decorations.end = self.fg_buf.cpu.len();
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
            self.bg_buf.push(RectInstance {
                pos: [hx, hy],
                size: [hw, ch],
                color: col,
            });
        }

        // 3. Cursor rect/quad driven by `kine::spring::Spring<2>` + `kine::effects::cursor::CursorTrail`
        let mut cursor_pos = self.last_cursor_pos;
        let animate_cursor = overlays.animations.enabled && overlays.animations.cursor.enabled;
        if let Some(cur) = frame.cursor {
            let cx = pad_x + cur.col as f32 * cw;
            let cy = pad_y + cur.row as f32 * ch;
            let moved = (cx - self.last_cursor_pos[0]).abs() > 0.5
                || (cy - self.last_cursor_pos[1]).abs() > 0.5;
            if moved {
                self.prev_cursor_pos = self.last_cursor_pos;
                self.last_cursor_pos = [cx, cy];
                self.last_cursor_move_time = overlays.time_secs;
            }
            cursor_pos = [cx, cy];

            let (rx, ry, vx, vy) = if animate_cursor {
                let params = overlays.animations.cursor.spring_params();
                let target = [cx as f64, cy as f64];
                let spring = match self.cursor_spring {
                    Some(prev) => {
                        let [tx, ty] = prev.target();
                        if (tx - target[0]).abs() > 0.5 || (ty - target[1]).abs() > 0.5 {
                            prev.retarget(target, overlays.now, params)
                        } else {
                            prev
                        }
                    }
                    None => Spring::new(target, [0.0, 0.0], target, overlays.now, params),
                };
                self.cursor_spring = Some(spring);
                if spring.arrived_px(overlays.now) {
                    self.cursor_spring_settled = true;
                    (cx, cy, 0.0_f32, 0.0_f32)
                } else {
                    self.cursor_spring_settled = false;
                    let (pos, vel) = spring.at(overlays.now);
                    (pos[0] as f32, pos[1] as f32, vel[0] as f32, vel[1] as f32)
                }
            } else {
                self.cursor_spring = None;
                self.cursor_spring_settled = true;
                (cx, cy, 0.0_f32, 0.0_f32)
            };

            let cur_color = colors.cursor.to_f32_rgba(0.85);
            match (cur.shape, cur.hollow) {
                _ if overlays.cursor_blinked_off => {}
                (CursorShape::Block, false) if self.cursor_spring_settled => {
                    // At rest: draw the block behind the text and recolor what it covers.
                    self.bg_buf.push(RectInstance {
                        pos: [cx, cy],
                        size: [cw * cursor_width_cells as f32, ch],
                        color: colors.cursor.to_f32_rgba(1.0),
                    });
                    let text = colors.cursor_text;
                    for g in &mut self.glyph_buf.cpu[cursor_glyphs] {
                        g.color = text.to_f32_rgba(g.color[3]);
                    }
                    for r in &mut self.fg_buf.cpu[cursor_decorations] {
                        r.color = text.to_f32_rgba(r.color[3]);
                    }
                }
                (CursorShape::Block, false) => {
                    if animate_cursor && overlays.animations.cursor.smear && vx.hypot(vy) > 1.0 {
                        let quad = overlays
                            .animations
                            .cursor
                            .trail()
                            .compute(rx, ry, cw, ch, vx, vy);
                        self.cursor_quad_buf.push(QuadInstance {
                            tl: quad.corners[0],
                            tr: quad.corners[1],
                            br: quad.corners[2],
                            bl: quad.corners[3],
                            color: cur_color,
                        });
                    } else {
                        self.fg_buf.push(RectInstance {
                            pos: [rx, ry],
                            size: [cw, ch],
                            color: cur_color,
                        });
                    }
                }
                (CursorShape::Block, true) => {
                    let t = 1.5_f32.max(cw * 0.12);
                    self.fg_buf.push(RectInstance {
                        pos: [rx, ry],
                        size: [cw, t],
                        color: cur_color,
                    });
                    self.fg_buf.push(RectInstance {
                        pos: [rx, ry + ch - t],
                        size: [cw, t],
                        color: cur_color,
                    });
                    self.fg_buf.push(RectInstance {
                        pos: [rx, ry],
                        size: [t, ch],
                        color: cur_color,
                    });
                    self.fg_buf.push(RectInstance {
                        pos: [rx + cw - t, ry],
                        size: [t, ch],
                        color: cur_color,
                    });
                }
                (CursorShape::Bar, _) => {
                    let t = 2.0_f32.max(cw * 0.15);
                    if animate_cursor && overlays.animations.cursor.smear && vx.hypot(vy) > 1.0 {
                        let quad = overlays
                            .animations
                            .cursor
                            .trail()
                            .compute(rx, ry, t, ch, vx, vy);
                        self.cursor_quad_buf.push(QuadInstance {
                            tl: quad.corners[0],
                            tr: quad.corners[1],
                            br: quad.corners[2],
                            bl: quad.corners[3],
                            color: cur_color,
                        });
                    } else {
                        self.fg_buf.push(RectInstance {
                            pos: [rx, ry],
                            size: [t, ch],
                            color: cur_color,
                        });
                    }
                }
                (CursorShape::Underline, _) => {
                    let t = 2.0_f32.max(ch * 0.1);
                    self.fg_buf.push(RectInstance {
                        pos: [rx, ry + ch - t],
                        size: [cw, t],
                        color: cur_color,
                    });
                }
            }
        } else {
            self.cursor_spring = None;
            self.cursor_spring_settled = true;
        }

        // 4. OSC 9;4 Top Progress Bar (Phase 2)
        let win_w = self.surface_config.width as f32;
        if let Some(prog) = overlays.progress {
            let bar_h = 3.0_f32;
            match prog.kind {
                ProgressKind::Remove => {}
                ProgressKind::Set => {
                    let frac = (prog.percent.unwrap_or(0).min(100) as f32) / 100.0;
                    self.ov_rect_buf.push(RectInstance {
                        pos: [0.0, 0.0],
                        size: [win_w * frac, bar_h],
                        color: Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.95),
                    });
                }
                ProgressKind::Error => {
                    let frac = (prog.percent.unwrap_or(100).min(100) as f32) / 100.0;
                    self.ov_rect_buf.push(RectInstance {
                        pos: [0.0, 0.0],
                        size: [win_w * frac, bar_h],
                        color: Rgb::new(0xf7, 0x76, 0x8e).to_f32_rgba(0.95),
                    });
                }
                ProgressKind::Pause => {
                    let frac = (prog.percent.unwrap_or(100).min(100) as f32) / 100.0;
                    self.ov_rect_buf.push(RectInstance {
                        pos: [0.0, 0.0],
                        size: [win_w * frac, bar_h],
                        color: Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(0.95),
                    });
                }
                ProgressKind::Indeterminate => {
                    let span = win_w * 0.25;
                    let phase = (overlays.time_secs * 0.65).fract();
                    let px = phase * (win_w + span) - span;
                    self.ov_rect_buf.push(RectInstance {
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
            self.ov_rect_buf.push(RectInstance {
                pos: [hx, hy + ch - 2.0],
                size: [span_w, 2.0],
                color: Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(0.85),
            });

            let badge_w = (hint.label.len() as f32 * cw + 4.0).max(cw + 2.0);
            self.ov_rect_buf.push(RectInstance {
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
                    self.ov_glyph_buf.push(GlyphInstance {
                        pos: [
                            hx + ci as f32 * cw + g.left as f32,
                            hy + baseline - g.top as f32,
                        ],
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

            for (text, vis) in overlays.hud_pills {
                let alpha = vis.clamp(0.0, 1.0);
                if alpha <= 0.01 {
                    continue;
                }
                let slide_x = ((1.0 - alpha) * 10.0).round();
                let text_w = text.chars().count() as f32 * cw;
                let pill_w = text_w + pill_pad_x * 2.0;
                let pill_x = (win_w - pad_x.max(8.0) - pill_w).max(4.0) + slide_x;

                self.ov_rect_buf.push(RectInstance {
                    pos: [pill_x - 1.0, pill_y - 1.0],
                    size: [pill_w + 2.0, pill_h + 2.0],
                    color: Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.65 * alpha),
                });
                self.ov_rect_buf.push(RectInstance {
                    pos: [pill_x, pill_y],
                    size: [pill_w, pill_h],
                    color: Rgb::new(0x1f, 0x23, 0x35).to_f32_rgba(0.94 * alpha),
                });

                let text_x0 = pill_x + pill_pad_x;
                let text_y = pill_y + pill_pad_y;
                let text_col = Rgb::new(0xc0, 0xca, 0xf5).to_f32_rgba(alpha);
                for (ci, c) in text.chars().enumerate() {
                    if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                        ch: c,
                        bold: false,
                        italic: false,
                    }) {
                        self.ov_glyph_buf.push(GlyphInstance {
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

        // 7. Centered GPU Drop-Action Picker Modal (animated fade + slide via `kine::clock::Timeline`)
        let drop_alpha = overlays.drop_picker_progress.clamp(0.0, 1.0);
        if let Some(picker) = overlays.drop_picker
            && drop_alpha > 0.01
        {
            let win_h = self.surface_config.height as f32;
            let actions = picker.actions();
            let mut layout = drop_card_layout(win_w, win_h, cw, ch, actions.len());
            let y_shift = ((1.0 - drop_alpha) * 14.0).round();
            layout.card_y += y_shift;
            layout.rows_y0 += y_shift;
            layout.footer_y += y_shift;

            // Subtle dark backdrop scrim over the terminal.
            self.ov_rect_buf.push(RectInstance {
                pos: [0.0, 0.0],
                size: [win_w, win_h],
                color: [0.04, 0.05, 0.08, 0.42 * drop_alpha],
            });
            // 1.5px accent border + card body.
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x - 1.5, layout.card_y - 1.5],
                size: [layout.card_w + 3.0, layout.card_h + 3.0],
                color: Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.85 * drop_alpha),
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x, layout.card_y],
                size: [layout.card_w, layout.card_h],
                color: Rgb::new(0x1f, 0x23, 0x35).to_f32_rgba(0.97 * drop_alpha),
            });
            // Header & footer dividers.
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x, layout.rows_y0 - 1.0],
                size: [layout.card_w, 1.0],
                color: Rgb::new(0x41, 0x48, 0x68).to_f32_rgba(0.85 * drop_alpha),
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x, layout.footer_y - 1.0],
                size: [layout.card_w, 1.0],
                color: Rgb::new(0x41, 0x48, 0x68).to_f32_rgba(0.7 * drop_alpha),
            });

            let mut draw_text = |text: &str, x0: f32, y0: f32, mut color: [f32; 4], bold: bool| {
                color[3] *= drop_alpha;
                for (ci, c) in text.chars().enumerate() {
                    if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                        ch: c,
                        bold,
                        italic: false,
                    }) {
                        self.ov_glyph_buf.push(GlyphInstance {
                            pos: [
                                (x0 + ci as f32 * cw + g.left as f32).round(),
                                (y0 + baseline - g.top as f32).round(),
                            ],
                            size: [g.width as f32, g.height as f32],
                            uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                            uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                            color,
                            is_color: u32::from(g.is_color),
                            _pad: [0; 3],
                        });
                    }
                }
            };

            let header = picker.header();
            let header_y = layout.card_y + ((layout.header_h - ch) * 0.5).round();
            draw_text(
                &header,
                layout.card_x + layout.pad_x,
                header_y,
                Rgb::new(0xc0, 0xca, 0xf5).to_f32_rgba(1.0),
                true,
            );

            for (idx, item) in actions.iter().enumerate() {
                let row_y = layout.rows_y0 + idx as f32 * layout.row_h;
                let selected = idx == picker.selected;
                if selected {
                    self.ov_rect_buf.push(RectInstance {
                        pos: [layout.card_x + 4.0, row_y + 2.0],
                        size: [layout.card_w - 8.0, layout.row_h - 4.0],
                        color: Rgb::new(0x33, 0x46, 0x7c).to_f32_rgba(0.95 * drop_alpha),
                    });
                }

                let text_y = row_y + ((layout.row_h - ch) * 0.5).round();
                let key_badge = format!("[{}]", item.key);
                let badge_col = if selected {
                    Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(1.0)
                } else {
                    Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(1.0)
                };
                draw_text(
                    &key_badge,
                    layout.card_x + layout.pad_x,
                    text_y,
                    badge_col,
                    true,
                );

                let label_col = if selected {
                    Rgb::new(0xff, 0xff, 0xff).to_f32_rgba(1.0)
                } else {
                    Rgb::new(0xc0, 0xca, 0xf5).to_f32_rgba(0.95)
                };
                draw_text(
                    item.label,
                    layout.card_x + layout.pad_x + cw * 4.5,
                    text_y,
                    label_col,
                    selected,
                );

                let detail_w = item.detail.chars().count() as f32 * cw;
                let detail_x = layout.card_x + layout.card_w - layout.pad_x - detail_w;
                if detail_x > layout.card_x + layout.pad_x + cw * 19.0 {
                    let detail_col = if selected {
                        Rgb::new(0xa9, 0xb1, 0xd6).to_f32_rgba(0.95)
                    } else {
                        Rgb::new(0x56, 0x5f, 0x89).to_f32_rgba(0.95)
                    };
                    draw_text(item.detail, detail_x, text_y, detail_col, false);
                }
            }

            let footer = "Up/Down  key  Enter  Esc";
            let footer_y = layout.footer_y + ((layout.footer_h - ch) * 0.5).round();
            draw_text(
                footer,
                layout.card_x + layout.pad_x,
                footer_y,
                Rgb::new(0x56, 0x5f, 0x89).to_f32_rgba(1.0),
                false,
            );
        }

        // 7b. Centered GPU Shortcuts & Commands Help Overlay (`Ctrl+Shift+?`)
        let help_alpha = overlays.help_overlay_progress.clamp(0.0, 1.0);
        if let Some(help) = overlays.help_overlay
            && help_alpha > 0.01
            && !help.entries.is_empty()
        {
            let win_h = self.surface_config.height as f32;
            let mut layout = help_card_layout(win_w, win_h, cw, ch, help.entries.len());
            let y_shift = ((1.0 - help_alpha) * 14.0).round();
            layout.card_y += y_shift;
            layout.rows_y0 += y_shift;
            layout.footer_y += y_shift;

            self.ov_rect_buf.push(RectInstance {
                pos: [0.0, 0.0],
                size: [win_w, win_h],
                color: [0.04, 0.05, 0.08, 0.45 * help_alpha],
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x - 1.5, layout.card_y - 1.5],
                size: [layout.card_w + 3.0, layout.card_h + 3.0],
                color: Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.85 * help_alpha),
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x, layout.card_y],
                size: [layout.card_w, layout.card_h],
                color: Rgb::new(0x1f, 0x23, 0x35).to_f32_rgba(0.97 * help_alpha),
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x, layout.rows_y0 - 1.0],
                size: [layout.card_w, 1.0],
                color: Rgb::new(0x41, 0x48, 0x68).to_f32_rgba(0.85 * help_alpha),
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [layout.card_x, layout.footer_y - 1.0],
                size: [layout.card_w, 1.0],
                color: Rgb::new(0x41, 0x48, 0x68).to_f32_rgba(0.7 * help_alpha),
            });

            let mut draw_text = |text: &str, x0: f32, y0: f32, mut color: [f32; 4], bold: bool| {
                color[3] *= help_alpha;
                for (ci, c) in text.chars().enumerate() {
                    if let Some(g) = atlas.get_or_rasterize(GlyphKey {
                        ch: c,
                        bold,
                        italic: false,
                    }) {
                        self.ov_glyph_buf.push(GlyphInstance {
                            pos: [
                                (x0 + ci as f32 * cw + g.left as f32).round(),
                                (y0 + baseline - g.top as f32).round(),
                            ],
                            size: [g.width as f32, g.height as f32],
                            uv_pos: [g.x as f32 * inv, g.y as f32 * inv],
                            uv_size: [g.width as f32 * inv, g.height as f32 * inv],
                            color,
                            is_color: u32::from(g.is_color),
                            _pad: [0; 3],
                        });
                    }
                }
            };

            let header_y = layout.card_y + ((layout.header_h - ch) * 0.5).round();
            draw_text(
                "forn — Shortcuts & Commands",
                layout.card_x + layout.pad_x,
                header_y,
                Rgb::new(0xc0, 0xca, 0xf5).to_f32_rgba(1.0),
                true,
            );

            let max_scroll = help.entries.len().saturating_sub(layout.visible_rows);
            let scroll = help.scroll.min(max_scroll);
            let end = (scroll + layout.visible_rows).min(help.entries.len());

            if help.entries.len() > layout.visible_rows {
                let page_txt = format!("{}-{} / {}", scroll + 1, end, help.entries.len());
                let pw = page_txt.chars().count() as f32 * cw;
                draw_text(
                    &page_txt,
                    layout.card_x + layout.card_w - layout.pad_x - pw,
                    header_y,
                    Rgb::new(0x56, 0x5f, 0x89).to_f32_rgba(1.0),
                    false,
                );
            }

            let shortcut_col_chars = 18usize;
            let label_x = layout.card_x + layout.pad_x + (shortcut_col_chars as f32) * cw;
            let max_label_chars = ((layout.card_x + layout.card_w - layout.pad_x - label_x) / cw)
                .floor()
                .max(4.0) as usize;

            for (vis_idx, abs_idx) in (scroll..end).enumerate() {
                let entry = &help.entries[abs_idx];
                let row_y = layout.rows_y0 + vis_idx as f32 * layout.row_h;
                let selected = abs_idx == help.selected;

                // Subtle divider between keyboard commands and mouse/gesture tips.
                if vis_idx > 0
                    && entry.action.is_none()
                    && help.entries[abs_idx - 1].action.is_some()
                {
                    self.ov_rect_buf.push(RectInstance {
                        pos: [layout.card_x + layout.pad_x, row_y],
                        size: [layout.card_w - layout.pad_x * 2.0, 1.0],
                        color: Rgb::new(0x41, 0x48, 0x68).to_f32_rgba(0.65 * help_alpha),
                    });
                }

                if selected {
                    self.ov_rect_buf.push(RectInstance {
                        pos: [layout.card_x + 4.0, row_y + 2.0],
                        size: [layout.card_w - 8.0, layout.row_h - 4.0],
                        color: Rgb::new(0x33, 0x46, 0x7c).to_f32_rgba(0.95 * help_alpha),
                    });
                }

                let text_y = row_y + ((layout.row_h - ch) * 0.5).round();
                let key_col = if selected {
                    Rgb::new(0xe0, 0xaf, 0x68).to_f32_rgba(1.0)
                } else if entry.action.is_some() {
                    Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(1.0)
                } else {
                    Rgb::new(0x7d, 0xcf, 0xff).to_f32_rgba(0.9)
                };
                draw_text(
                    &entry.shortcut,
                    layout.card_x + layout.pad_x,
                    text_y,
                    key_col,
                    true,
                );

                let label_col = if selected {
                    Rgb::new(0xff, 0xff, 0xff).to_f32_rgba(1.0)
                } else if entry.action.is_some() {
                    Rgb::new(0xc0, 0xca, 0xf5).to_f32_rgba(0.95)
                } else {
                    Rgb::new(0xa9, 0xb1, 0xd6).to_f32_rgba(0.88)
                };
                let label_str = if entry.label.chars().count() > max_label_chars {
                    let mut s: String = entry
                        .label
                        .chars()
                        .take(max_label_chars.saturating_sub(1))
                        .collect();
                    s.push('…');
                    s
                } else {
                    entry.label.clone()
                };
                draw_text(&label_str, label_x, text_y, label_col, selected);
            }

            let footer = "Up/Down/j/k  Enter run  Esc/? close";
            let footer_y = layout.footer_y + ((layout.footer_h - ch) * 0.5).round();
            draw_text(
                footer,
                layout.card_x + layout.pad_x,
                footer_y,
                Rgb::new(0x56, 0x5f, 0x89).to_f32_rgba(1.0),
                false,
            );
        }

        // 8. Built-in subtle visual-bell pulse (`kine::clock::Timeline` + `Easing::EaseOutCubic`)
        let bell = overlays.bell_intensity.clamp(0.0, 1.0);
        if bell > 0.005 {
            let win_h = self.surface_config.height as f32;
            let border = 3.0_f32;
            let accent = Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.55 * bell);
            let tint = Rgb::new(0x7a, 0xa2, 0xf7).to_f32_rgba(0.06 * bell);
            self.ov_rect_buf.push(RectInstance {
                pos: [0.0, 0.0],
                size: [win_w, win_h],
                color: tint,
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [0.0, 0.0],
                size: [win_w, border],
                color: accent,
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [0.0, win_h - border],
                size: [win_w, border],
                color: accent,
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [0.0, border],
                size: [border, (win_h - border * 2.0).max(0.0)],
                color: accent,
            });
            self.ov_rect_buf.push(RectInstance {
                pos: [win_w - border, border],
                size: [border, (win_h - border * 2.0).max(0.0)],
                color: accent,
            });
        }

        // Flush glyph atlas clear (in 128-row strips to avoid 16 MiB temp spike) & new glyph uploads.
        if atlas.take_atlas_cleared() {
            const STRIP_H: u32 = 128;
            let zeros = vec![0u8; (ATLAS_SIZE * STRIP_H * 4) as usize];
            let mut y_off = 0;
            while y_off < ATLAS_SIZE {
                let h = STRIP_H.min(ATLAS_SIZE - y_off);
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.atlas_texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: 0,
                            y: y_off,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &zeros[..(ATLAS_SIZE * h * 4) as usize],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(ATLAS_SIZE * 4),
                        rows_per_image: Some(h),
                    },
                    wgpu::Extent3d {
                        width: ATLAS_SIZE,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
                y_off += h;
            }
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

        // Pack all Kitty image placements into a single persistent GPU buffer.
        self.img_buf.clear();
        self.img_draw_ids.clear();
        let mut pack_layer = |layer: KittyLayer| -> std::ops::Range<usize> {
            let start = self.img_draw_ids.len();
            for p in frame
                .images
                .iter()
                .filter(|p| p.layer == layer && p.pixel_width > 0 && p.pixel_height > 0)
            {
                let Some(gpu) = self.gpu_images.get(&p.image_id) else {
                    continue;
                };
                let iw = gpu.width.max(1) as f32;
                let ih = gpu.height.max(1) as f32;
                let sw = if p.source_width > 0 {
                    p.source_width as f32
                } else {
                    iw
                };
                let sh = if p.source_height > 0 {
                    p.source_height as f32
                } else {
                    ih
                };
                let idx = self.img_buf.len();
                self.img_buf.push(ImageInstance {
                    pos: [
                        pad_x + p.viewport_col as f32 * cw + p.cell_offset_x as f32,
                        pad_y + p.viewport_row as f32 * ch + p.cell_offset_y as f32,
                    ],
                    size: [p.pixel_width as f32, p.pixel_height as f32],
                    uv_pos: [p.source_x as f32 / iw, p.source_y as f32 / ih],
                    uv_size: [sw / iw, sh / ih],
                });
                self.img_draw_ids.push((p.image_id, idx));
            }
            start..self.img_draw_ids.len()
        };
        let below_bg_range = pack_layer(KittyLayer::BelowBg);
        let below_text_range = pack_layer(KittyLayer::BelowText);
        let above_text_range = pack_layer(KittyLayer::AboveText);

        self.bg_buf.upload(&self.device, &self.queue);
        self.fg_buf.upload(&self.device, &self.queue);
        self.cursor_quad_buf.upload(&self.device, &self.queue);
        self.glyph_buf.upload(&self.device, &self.queue);
        self.ov_rect_buf.upload(&self.device, &self.queue);
        self.ov_glyph_buf.upload(&self.device, &self.queue);
        self.img_buf.upload(&self.device, &self.queue);

        let output = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(false);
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

            self.draw_image_range(&mut pass, below_bg_range);

            if let Some((slice, count)) = self.bg_buf.slice() {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..6, 0..count);
            }

            self.draw_image_range(&mut pass, below_text_range);

            if let Some((slice, count)) = self.glyph_buf.slice() {
                pass.set_pipeline(&self.glyph_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..6, 0..count);
            }

            if let Some((slice, count)) = self.fg_buf.slice() {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..6, 0..count);
            }

            if let Some((slice, count)) = self.cursor_quad_buf.slice() {
                pass.set_pipeline(&self.quad_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..6, 0..count);
            }

            self.draw_image_range(&mut pass, above_text_range);

            // GPU overlays (progress bar, hint badges, transient HUD pills)
            if let Some((slice, count)) = self.ov_rect_buf.slice() {
                pass.set_pipeline(&self.rect_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..6, 0..count);
            }
            if let Some((slice, count)) = self.ov_glyph_buf.slice() {
                pass.set_pipeline(&self.glyph_pipeline);
                pass.set_bind_group(0, &self.screen_bind_group, &[]);
                pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, slice);
                pass.draw(0..6, 0..count);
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
        on_before_present();
        self.queue.present(output);
        Ok(true)
    }

    fn draw_image_range<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        range: std::ops::Range<usize>,
    ) {
        if range.is_empty() {
            return;
        }
        let Some((img_slice, _)) = self.img_buf.slice() else {
            return;
        };
        pass.set_pipeline(&self.image_pipeline);
        pass.set_bind_group(0, &self.screen_bind_group, &[]);
        pass.set_vertex_buffer(0, img_slice);
        for &(id, inst_idx) in &self.img_draw_ids[range] {
            if let Some(gpu) = self.gpu_images.get(&id) {
                pass.set_bind_group(1, &gpu.bind_group, &[]);
                pass.draw(0..6, inst_idx..inst_idx + 1);
            }
        }
    }

    fn upload_kitty_image(&mut self, pix: &KittyImagePixels) {
        if pix.width == 0
            || pix.height == 0
            || pix.width > self.max_texture_dim
            || pix.height > self.max_texture_dim
        {
            eprintln!(
                "forn: skipping kitty image {} ({}x{} exceeds GPU max texture dim {})",
                pix.image_id, pix.width, pix.height, self.max_texture_dim
            );
            return;
        }
        // Fast path: reuse existing Vulkan texture + bind group in-place when
        // image_id and dimensions match (zero per-frame GPU allocations for video).
        if let Some(existing) = self.gpu_images.get(&pix.image_id)
            && existing.width == pix.width
            && existing.height == pix.height
        {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &existing.texture,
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
            return;
        }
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
                texture,
                bind_group,
            },
        );
    }
}

/// Compose a user post-process fragment shader with `forn`'s `POST_PRELUDE` and all
/// `kine::shaders::wgsl` helpers (`kine_simplex2d`, `kine_crt_collapse`, `kine_ember_mask`,
/// `kine_ember_ramp`, `kine_shockwave`, `kine_cursor_smear`).
pub fn compose_post_shader(src: &str) -> String {
    if src.contains("fn vs_post") || src.contains("fn vs_main") {
        src.to_string()
    } else {
        format!(
            "{POST_PRELUDE}\n{}\n{}\n{}\n{}\n{}\n{}\n{src}",
            kine::shaders::wgsl::SIMPLEX2D,
            kine::shaders::wgsl::CRT_COLLAPSE,
            kine::shaders::wgsl::EMBER_DISSOLVE,
            kine::shaders::wgsl::EMBER_RAMP,
            kine::shaders::wgsl::SHOCKWAVE,
            kine::shaders::wgsl::CURSOR_SMEAR,
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underline_geometry_stays_in_cell() {
        use libghostty_vt::style::Underline::*;
        for style in [Single, Double, Curly, Dotted, Dashed] {
            let mut buf = GpuInstanceBuf::new("test");
            let flags = crate::term::CellFlags {
                underline: Some(style),
                underline_color: Some(Rgb::new(255, 0, 0)),
                ..Default::default()
            };
            push_underline(&mut buf, flags, [5.0, 4.0, 10.0, 18.0], 16.0, [1.0; 4]);
            assert!(!buf.cpu.is_empty());
            for rect in &buf.cpu {
                assert!(rect.pos[0] >= 5.0 && rect.pos[0] + rect.size[0] <= 15.0);
                assert!(rect.pos[1] >= 4.0 && rect.pos[1] + rect.size[1] <= 22.0);
                assert_eq!(rect.color, [1.0, 0.0, 0.0, 1.0]);
            }
        }
    }

    #[test]
    fn compose_post_shader_injects_prelude_and_kine_wgsl_helpers() {
        let example = include_str!("../../examples/cursor-trail.wgsl");
        let full = compose_post_shader(example);
        assert!(full.contains("fn vs_post"));
        assert!(full.contains("fn kine_simplex2d"));
        assert!(full.contains("fn kine_crt_collapse"));
        assert!(full.contains("fn kine_crt_collapse_params"));
        assert!(full.contains("fn kine_ember("));
        assert!(full.contains("fn kine_ember_mask"));
        assert!(full.contains("fn kine_ember_ramp"));
        assert!(full.contains("fn kine_shockwave"));
        assert!(full.contains("fn kine_shockwave_params"));
        assert!(full.contains("fn kine_cursor_smear"));
        assert!(full.contains("fn fs_main"));
    }
}
