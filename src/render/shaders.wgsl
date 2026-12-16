struct ScreenUniform {
    size: vec2<f32>,
    is_srgb_surface: u32,
    _pad: u32,
};

@group(0) @binding(0)
var<uniform> screen: ScreenUniform;

fn to_ndc(px: vec2<f32>) -> vec4<f32> {
    let x = (px.x / screen.size.x) * 2.0 - 1.0;
    let y = 1.0 - (px.y / screen.size.y) * 2.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

fn srgb_channel_to_linear(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn to_output_rgb(srgb: vec3<f32>) -> vec3<f32> {
    if (screen.is_srgb_surface != 0u) {
        return vec3<f32>(
            srgb_channel_to_linear(srgb.r),
            srgb_channel_to_linear(srgb.g),
            srgb_channel_to_linear(srgb.b),
        );
    }
    return srgb;
}

fn quad_corner(vid: u32) -> vec2<f32> {
    switch vid {
        case 0u: { return vec2<f32>(0.0, 0.0); }
        case 1u: { return vec2<f32>(1.0, 0.0); }
        case 2u: { return vec2<f32>(0.0, 1.0); }
        case 3u: { return vec2<f32>(1.0, 0.0); }
        case 4u: { return vec2<f32>(1.0, 1.0); }
        default: { return vec2<f32>(0.0, 1.0); }
    }
}

// ---------------------------------------------------------------------- Rects

struct RectInstance {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) color: vec4<f32>,
};

struct RectOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_rect(@builtin(vertex_index) vid: u32, inst: RectInstance) -> RectOut {
    let corner = quad_corner(vid);
    var out: RectOut;
    out.pos = to_ndc(inst.pos + corner * inst.size);
    out.color = inst.color;
    return out;
}

@fragment
fn fs_rect(in: RectOut) -> @location(0) vec4<f32> {
    let rgb = to_output_rgb(in.color.rgb);
    return vec4<f32>(rgb * in.color.a, in.color.a);
}

// ------------------------------------------------ Arbitrary 4-Corner Quads
// Used for `kine::effects::cursor::CursorQuad` velocity-stretched cursor smear.

struct QuadInstance {
    @location(0) tl: vec2<f32>,
    @location(1) tr: vec2<f32>,
    @location(2) br: vec2<f32>,
    @location(3) bl: vec2<f32>,
    @location(4) color: vec4<f32>,
};

@vertex
fn vs_quad(@builtin(vertex_index) vid: u32, inst: QuadInstance) -> RectOut {
    var pt: vec2<f32>;
    switch vid {
        case 0u: { pt = inst.tl; }
        case 1u: { pt = inst.tr; }
        case 2u: { pt = inst.bl; }
        case 3u: { pt = inst.tr; }
        case 4u: { pt = inst.br; }
        default: { pt = inst.bl; }
    }
    var out: RectOut;
    out.pos = to_ndc(pt);
    out.color = inst.color;
    return out;
}

// --------------------------------------------------------------------- Glyphs

struct GlyphInstance {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv_pos: vec2<f32>,
    @location(3) uv_size: vec2<f32>,
    @location(4) color: vec4<f32>,
    @location(5) is_color: u32,
};

struct GlyphOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) is_color: u32,
};

@group(1) @binding(0) var atlas_tex: texture_2d<f32>;
@group(1) @binding(1) var atlas_samp: sampler;

@vertex
fn vs_glyph(@builtin(vertex_index) vid: u32, inst: GlyphInstance) -> GlyphOut {
    let corner = quad_corner(vid);
    var out: GlyphOut;
    out.pos = to_ndc(inst.pos + corner * inst.size);
    out.uv = inst.uv_pos + corner * inst.uv_size;
    out.color = inst.color;
    out.is_color = inst.is_color;
    return out;
}

@fragment
fn fs_glyph(in: GlyphOut) -> @location(0) vec4<f32> {
    let sample = textureSample(atlas_tex, atlas_samp, in.uv);
    if (in.is_color != 0u) {
        let rgb = to_output_rgb(sample.rgb);
        return vec4<f32>(rgb * sample.a, sample.a);
    }
    let rgb = to_output_rgb(in.color.rgb);
    let a = sample.a * in.color.a;
    return vec4<f32>(rgb * a, a);
}

// --------------------------------------------------------------- Kitty Images

struct ImageInstance {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv_pos: vec2<f32>,
    @location(3) uv_size: vec2<f32>,
};

struct ImageOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(1) @binding(0) var img_tex: texture_2d<f32>;
@group(1) @binding(1) var img_samp: sampler;

@vertex
fn vs_image(@builtin(vertex_index) vid: u32, inst: ImageInstance) -> ImageOut {
    let corner = quad_corner(vid);
    var out: ImageOut;
    out.pos = to_ndc(inst.pos + corner * inst.size);
    out.uv = inst.uv_pos + corner * inst.uv_size;
    return out;
}

@fragment
fn fs_image(in: ImageOut) -> @location(0) vec4<f32> {
    // Kitty image textures use Rgba8UnormSrgb when the surface is sRGB, so
    // hardware sampling already yields linear RGB matching the swapchain.
    let c = textureSample(img_tex, img_samp, in.uv);
    return vec4<f32>(c.rgb * c.a, c.a);
}
