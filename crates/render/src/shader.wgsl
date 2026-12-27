// Baud's one pipeline: instanced quads, each a solid color, a coverage mask
// from the mask atlas tinted with its color, or a color glyph from the color
// atlas. Positions and texel rectangles are in pixels.

struct Uniforms {
    target_size: vec2<f32>,
    mask_size: vec2<f32>,
    color_size: vec2<f32>,
    // 1 when the target is an sRGB format: colors come in sRGB-encoded and
    // are turned linear, so the hardware's encode gives them back.
    srgb: u32,
    _pad: u32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var mask_atlas: texture_2d<f32>;
@group(0) @binding(2) var color_atlas: texture_2d<f32>;
@group(0) @binding(3) var atlas_sampler: sampler;

struct Instance {
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) kind: u32,
};

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) kind: u32,
};

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32, inst: Instance) -> VertexOut {
    // A triangle strip: (0,0), (1,0), (0,1), (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
    let p = inst.rect.xy + corner * inst.rect.zw;
    var out: VertexOut;
    out.position = vec4<f32>(
        p.x / u.target_size.x * 2.0 - 1.0,
        1.0 - p.y / u.target_size.y * 2.0,
        0.0,
        1.0,
    );
    let texel = inst.uv.xy + corner * inst.uv.zw;
    if inst.kind == 2u {
        out.uv = texel / u.color_size;
    } else {
        out.uv = texel / u.mask_size;
    }
    var color = inst.color;
    if u.srgb == 1u {
        color = vec4<f32>(to_linear(color.rgb), color.a);
    }
    out.color = color;
    out.kind = inst.kind;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let mask = textureSampleLevel(mask_atlas, atlas_sampler, in.uv, 0.0).r;
    var glyph = textureSampleLevel(color_atlas, atlas_sampler, in.uv, 0.0);
    if u.srgb == 1u {
        glyph = vec4<f32>(to_linear(glyph.rgb), glyph.a);
    }
    switch in.kind {
        case 1u: {
            return vec4<f32>(in.color.rgb, in.color.a * mask);
        }
        case 2u: {
            return vec4<f32>(glyph.rgb, glyph.a * in.color.a);
        }
        default: {
            return in.color;
        }
    }
}
