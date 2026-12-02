
// EDRAM ownership transfers between k_8_8_8_8 colour, kD24S8 and kD24FS8
// targets, from depth to k_2_10_10_10, its 7e3 form and k_16_16, between
// k_2_10_10_10 and its 7e3 form, and from a k_16_16 or
// k_16_16_16_16 target to its own format at another pitch or sample count,
// on the same EDRAM tiles (Xenia render_target_cache.cc, transfer
// shaders of d3d12/vulkan_render_target_cache.cc): the other target's
// pixels are drawn as the 32-bit EDRAM word (a texel of the same host
// format as it is) with a fullscreen triangle.
// Appended to resolve.wgsl, whose `src`, `depth_src`, `stencil_src`, `p`
// and `depth_word` it uses. Entry points are `<source>_to_<destination>`.
//
// The two targets may differ in pitch and sample count while covering the
// same tiles (a 4x MSAA surface at half the pitch of a 2x one): `p.x0` and
// `p.y0` are the destination's samples per pixel across and down, `p.w`
// and `p.h` the source's, `p.pitch` the source's pitch, so a destination
// pixel reads the source pixel holding its first sample.
//
// Depth tiles store the two 40-sample halves of each 80x16-sample tile
// swapped against colour (Xenia xenos.h, edram.xesli; games pre-swap when
// they restore depth through colour), so a transfer between colour and
// depth reads the other half of the tile.

// The depth target is kD24FS8 (20e4), else kD24S8 (24-bit unorm).
override transfer_20e4: bool = false;
// Stencil bit written by `color_to_stencil`.
override transfer_bit: u32 = 0u;

@vertex
fn transfer_vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
}

// The source pixel under destination pixel `pos`, `swap` between colour
// and depth. A sample past the source's row (rows not a whole number of
// tiles wide) is not hosted: the destination keeps its pixel.
//
// Targets are drawn at p.px_scale host pixels per guest pixel: the guest
// pixel is mapped as at scale 1 (samples and tile halves are guest ones)
// and the host pixel keeps its place inside it, so a transfer between
// targets of one sample count moves every host pixel unchanged.
fn src_at(pos: vec4<f32>, swap: bool) -> vec2<u32> {
    let k = p.px_scale;
    let host = vec2<u32>(pos.xy);
    var s = host / k * vec2<u32>(p.x0, p.y0);
    if swap {
        s.x = s.x - s.x % 80u + (s.x % 80u + 40u) % 80u;
    }
    let at = s / vec2<u32>(p.w, p.h);
    if at.x >= p.pitch {
        discard;
    }
    return at * k + host % k;
}

// Colour word layout of the source and the destination: 0 k_8_8_8_8,
// 1 k_2_10_10_10 (Rgb10a2Unorm), 2 k_2_10_10_10_FLOAT (7e3, hosted as half),
// 3 a target to one of its own host format, which `color_to_color` copies
// texel for texel (a k_16_16_16_16 texel is no one 32-bit word), 4 k_16_16
// (Rg16Snorm: its 16 bits are the guest's), only as a destination.
override src_word: u32 = 0u;
override dst_word: u32 = 0u;
const SAME_FORMAT: u32 = 3u;

// The colour texel as its EDRAM word: red in the low bits.
fn color_word(pos: vec4<f32>, swap: bool) -> u32 {
    let c = textureLoad(src, src_at(pos, swap), 0);
    let a2 = to_unorm(c.a, 3.0) << 30u;
    switch src_word {
        case 1u: {
            return to_unorm(c.r, 1023.0) | (to_unorm(c.g, 1023.0) << 10u)
                | (to_unorm(c.b, 1023.0) << 20u) | a2;
        }
        case 2u: {
            return to_7e3(c.r) | (to_7e3(c.g) << 10u) | (to_7e3(c.b) << 20u) | a2;
        }
        default: {
            return pack4x8unorm(c);
        }
    }
}

// EDRAM word `w` as a texel of the destination.
fn word_color(w: u32) -> vec4<f32> {
    let a = f32(w >> 30u) * (1.0 / 3.0);
    switch dst_word {
        case 1u: {
            return vec4<f32>(
                vec3<f32>(vec3<u32>(w, w >> 10u, w >> 20u) & vec3<u32>(0x3FFu)) * (1.0 / 1023.0),
                a,
            );
        }
        case 2u: {
            return vec4<f32>(from_7e3(w & 0x3FFu), from_7e3((w >> 10u) & 0x3FFu), from_7e3((w >> 20u) & 0x3FFu), a);
        }
        case 4u: {
            // shortcut: a 0x8000 field comes back as 0x8001 (snorm has two
            // -1s), as k_16_16 colour clears do; write through a uint view
            // if a game clears to it.
            return vec4<f32>(unpack2x16snorm(w), 0.0, 0.0);
        }
        default: {
            return unpack4x8unorm(w);
        }
    }
}

// The depth texel as its EDRAM word, stencil 0 (no host stencil).
fn depth_word_at(pos: vec4<f32>, swap: bool) -> u32 {
    let at = src_at(pos, swap);
    return depth_word(at.x, at.y);
}

fn depth_stencil_word(pos: vec4<f32>, swap: bool) -> u32 {
    let at = src_at(pos, swap);
    return depth_word(at.x, at.y) | (textureLoad(stencil_src, at, 0).r & 0xFFu);
}

// from_20e4 is in resolve.wgsl, which comes before this file.

// n / 0xFFFFFF rounded to nearest, as the drawer's depth clear computes it
// in f64. The quotient's binary digits are n's 24 bits repeated, so the
// significand is n shifted to its leading one, and the next digit (that
// leading one again, with nonzero digits after it) always rounds up.
fn from_unorm24(n: u32) -> f32 {
    if n == 0u {
        return 0.0;
    }
    let lz = countLeadingZeros(n) - 8u;
    return bitcast<f32>(((126u - lz) << 23u) + ((n << lz) & 0x7FFFFFu) + 1u);
}

// The depth of 24-bit EDRAM depth `d`, as the depth clear makes it.
fn word_depth(d: u32) -> f32 {
    if transfer_20e4 {
        return from_20e4(d);
    }
    return from_unorm24(d);
}

@fragment
fn color_to_depth(@builtin(position) pos: vec4<f32>) -> @builtin(frag_depth) f32 {
    return word_depth(color_word(pos, true) >> 8u);
}

@fragment
fn depth_to_depth(@builtin(position) pos: vec4<f32>) -> @builtin(frag_depth) f32 {
    return word_depth(depth_word_at(pos, false) >> 8u);
}

@fragment
fn depth_stencil_to_depth(@builtin(position) pos: vec4<f32>) -> @builtin(frag_depth) f32 {
    return word_depth(depth_stencil_word(pos, false) >> 8u);
}

// wgpu has no stencil export: one pass per stencil bit after the stencil
// is cleared, writing only bit `transfer_bit` where the word has it set
// (Xenia's fallback without shader stencil export).
@fragment
fn color_to_stencil(@builtin(position) pos: vec4<f32>) {
    if (color_word(pos, true) & (1u << transfer_bit)) == 0u {
        discard;
    }
}

@fragment
fn depth_stencil_to_stencil(@builtin(position) pos: vec4<f32>) {
    if (depth_stencil_word(pos, false) & (1u << transfer_bit)) == 0u {
        discard;
    }
}

@fragment
fn color_to_color(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    if src_word == SAME_FORMAT {
        return textureLoad(src, src_at(pos, false), 0);
    }
    return word_color(color_word(pos, false));
}

@fragment
fn depth_to_color(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return word_color(depth_word_at(pos, true));
}

@fragment
fn depth_stencil_to_color(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return word_color(depth_stencil_word(pos, true));
}
