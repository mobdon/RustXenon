// Resolve of a colour render target to a 32bpp or 64bpp guest
// destination: the same conversion as formats::edram_rgba +
// formats::resolve_pixel, then the 32x32 tiling and the destination endian,
// one invocation per pixel.

struct Params {
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    // Destination pitch in texels, a multiple of 32.
    pitch: u32,
    // 0 8_8_8_8, 1 2_10_10_10, 2 7e3 (hosted as half), 3 16_16_16_16 float,
    // 4 32 float, 5 D24S8, 6 D24FS8, 7 16_16 and 8 16_16_16_16 (hosted as
    // snorm / 32), 9 16_16 float, 10 32_32 float.
    src_format: u32,
    // 0 8_8_8_8, 1 2_10_10_10, 2 32_FLOAT, 3 16_16, 4 16_16_16_16_FLOAT
    // (64bpp), 5 16_16_FLOAT, 6 16_16_16_16 (64bpp), 7 32_32_FLOAT (64bpp).
    dest_format: u32,
    swap: u32,
    // xenos::Endian128; 4 (8in64) only for 64bpp.
    endian: u32,
    scale: f32,
    // Word index of the destination's first byte in `dest`.
    offset: u32,
    // Host pixels per guest pixel on each axis of the source (main,
    // depth_main and depth_stencil_main) and of both targets in
    // transfer.wgsl. x0, y0, w and h are guest pixels (samples per pixel
    // in transfer.wgsl).
    px_scale: u32,
}

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> dest: array<u32>;
@group(0) @binding(2) var<uniform> p: Params;

fn to_7e3(f: f32) -> u32 {
    var v = 0.0;
    if f > 0.0 {
        v = min(f, 31.875);
    }
    let u = bitcast<u32>(v);
    var b: u32;
    if u < 0x3E800000u {
        b = ((u & 0x7FFFFFu) | 0x800000u) >> min(125u - (u >> 23u), 24u);
    } else {
        b = u - (124u << 23u);
    }
    return ((b + 0x7FFFu + ((b >> 16u) & 1u)) >> 16u) & 0x3FFu;
}

fn from_7e3(f10: u32) -> f32 {
    if f10 == 0u {
        return 0.0;
    }
    var m = f10 & 0x7Fu;
    var e = f10 >> 7u;
    if e == 0u {
        let lz = countLeadingZeros(m) - 24u;
        e = 1u - lz;
        m = (m << lz) & 0x7Fu;
    }
    return bitcast<f32>(((e + 124u) << 23u) | (m << 16u));
}

fn q7e3(f: f32) -> f32 {
    return from_7e3(to_7e3(f));
}

// A 7e3 host texel as the EDRAM holds it (formats::edram_rgba): 7e3 RGB,
// 2-bit alpha.
fn edram_7e3(c: vec4<f32>) -> vec4<f32> {
    var a = 0.0;
    if c.a > 0.0 {
        a = min(c.a, 1.0);
    }
    let a2 = u32(a * 3.0 + 0.5);
    return vec4<f32>(q7e3(c.r), q7e3(c.g), q7e3(c.b), f32(a2) * (1.0 / 3.0));
}

// Saturate (NaN to 0), scale, +0.5 and truncate.
fn to_unorm(c: f32, max_value: f32) -> u32 {
    var s = 0.0;
    if c > 0.0 {
        s = min(c, 1.0);
    }
    return u32(s * max_value + 0.5);
}

// formats::f32_to_half of the f32 with bits `u`: round to nearest even,
// overflow to infinity, NaN to the quiet NaN of its sign.
fn half_bits(u: u32) -> u32 {
    let sign = (u >> 16u) & 0x8000u;
    let exp = i32((u >> 23u) & 0xFFu);
    let man = u & 0x7FFFFFu;
    if exp == 0xFF {
        return sign | 0x7C00u | select(0u, 0x200u, man != 0u);
    }
    let e = exp - 112;
    if e >= 0x1F {
        return sign | 0x7C00u;
    }
    var sig = man;
    var shift = 13u;
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        sig = man | 0x800000u;
        shift = u32(14 - e);
    }
    let half_ulp = 1u << (shift - 1u);
    let rest = sig & ((1u << shift) - 1u);
    var h = sig >> shift;
    if rest > half_ulp || (rest == half_ulp && (h & 1u) != 0u) {
        h += 1u;
    }
    if e > 0 {
        h += u32(e) << 10u;
    }
    return sign | h;
}

fn to_half(f: f32) -> u32 {
    return half_bits(bitcast<u32>(f));
}

// xenon_texture::tile::tiled_offset_2d for 4-byte texels.
fn tiled(x: u32, y: u32, pitch: u32) -> u32 {
    return tiled_b(x, y, pitch, 2u);
}

// xenon_texture::tile::tiled_offset_2d for `1 << log2` byte texels.
fn tiled_b(x: u32, y: u32, pitch: u32, log2: u32) -> u32 {
    let outer = (((y >> 5u) * (pitch >> 5u)) + (x >> 5u)) << 6u;
    let inner = (((y >> 1u) & 7u) << 3u) | (x & 7u);
    let oi = (outer | inner) << log2;
    let bank = (y >> 4u) & 1u;
    let pipe = ((x >> 3u) & 3u) ^ (((y >> 3u) & 1u) << 1u);
    return ((y & 1u) << 4u) | (pipe << 6u) | (bank << 11u) | (oi & 15u)
        | (((oi >> 4u) & 1u) << 5u) | (((oi >> 5u) & 7u) << 8u) | ((oi >> 8u) << 12u);
}

fn swap_endian(w: u32, e: u32) -> u32 {
    switch e {
        case 1u: {
            return ((w & 0x00FF00FFu) << 8u) | ((w >> 8u) & 0x00FF00FFu);
        }
        case 2u: {
            return (w << 24u) | ((w & 0xFF00u) << 8u) | ((w >> 8u) & 0xFF00u) | (w >> 24u);
        }
        case 3u: {
            return (w << 16u) | (w >> 16u);
        }
        default: {
            return w;
        }
    }
}

// Per channel, the integer maximum of a unorm or snorm source format (its
// texels are k / max), or 0 for a float one.
fn int_max(f: u32) -> vec4<f32> {
    switch f {
        case 0u: {
            return vec4<f32>(255.0);
        }
        case 1u: {
            return vec4<f32>(1023.0, 1023.0, 1023.0, 3.0);
        }
        case 7u, 8u: {
            return vec4<f32>(32767.0);
        }
        default: {
            return vec4<f32>(0.0);
        }
    }
}

// 1 / max of int_max, as formats::edram_rgba multiplies by it.
fn int_recip(f: u32) -> vec4<f32> {
    switch f {
        case 0u: {
            return vec4<f32>(1.0 / 255.0);
        }
        case 1u: {
            return vec4<f32>(1.0 / 1023.0, 1.0 / 1023.0, 1.0 / 1023.0, 1.0 / 3.0);
        }
        default: {
            return vec4<f32>(1.0 / 32767.0);
        }
    }
}

// 1 / (s * s), the f32 the CPU path rounds it to.
fn mean_recip(s: u32) -> f32 {
    switch s {
        case 2u: {
            return 0.25;
        }
        case 3u: {
            return 1.0 / 9.0;
        }
        case 4u: {
            return 0.0625;
        }
        default: {
            return 1.0;
        }
    }
}

// Guest pixel (x, y) of the colour source, as formats::decimate takes it
// from its p.px_scale x p.px_scale host pixels: a channel that is the same
// bits in all keeps them; else unorm and snorm channels are the mean of
// their integers (halves away from zero), float ones the f32 sum in row
// order times mean_recip, rounded to half for the half-float formats; 7e3
// sums its texels through edram_7e3.
fn load_guest(x: u32, y: u32) -> vec4<f32> {
    let s = p.px_scale;
    let c0 = textureLoad(src, vec2<u32>(x, y) * s, 0);
    let q = int_max(p.src_format);
    // The host loads k / max correctly rounded; formats::edram_rgba is
    // k * (1 / max), an ulp apart that a 32_32_FLOAT copy keeps.
    var k0 = c0;
    if q.x > 0.0 {
        k0 = round(c0 * q) * int_recip(p.src_format);
    }
    if s == 1u {
        return k0;
    }
    var sum = vec4<f32>(0.0);
    var k = vec4<i32>(0);
    var same = vec4<bool>(true);
    for (var j = 0u; j < s; j++) {
        for (var i = 0u; i < s; i++) {
            let c = textureLoad(src, vec2<u32>(x * s + i, y * s + j), 0);
            same = same & (bitcast<vec4<u32>>(c) == bitcast<vec4<u32>>(c0));
            if p.src_format == 2u {
                // Blending leaves a 7e3 half unclamped; average EDRAM values.
                sum += edram_7e3(c);
            } else {
                sum += c;
            }
            k += vec4<i32>(round(c * q));
        }
    }
    let n = i32(s * s);
    var m: vec4<f32>;
    if q.x > 0.0 {
        m = vec4<f32>(sign(k) * ((abs(k) + vec4<i32>(n / 2)) / vec4<i32>(n))) * int_recip(p.src_format);
    } else {
        m = sum * mean_recip(s);
        if p.src_format == 2u || p.src_format == 3u || p.src_format == 9u {
            m = vec4<f32>(
                unpack2x16float(to_half(m.x) | (to_half(m.y) << 16u)),
                unpack2x16float(to_half(m.z) | (to_half(m.w) << 16u)),
            );
        }
    }
    return select(m, k0, same);
}

// The host pixel a point-sampled guest pixel (x, y) reads: s / 2 into it
// on each axis (formats::point_sub_pixel).
fn point_at(x: u32, y: u32) -> vec2<u32> {
    return vec2<u32>(x, y) * p.px_scale + vec2<u32>(p.px_scale / 2u);
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= p.w || id.y >= p.h {
        return;
    }
    let x = p.x0 + id.x;
    let y = p.y0 + id.y;
    var c = load_guest(x, y);
    if p.src_format == 2u {
        c = edram_7e3(c);
    } else if p.src_format == 4u {
        c = vec4<f32>(c.r, 0.0, 0.0, 0.0);
    } else if p.src_format == 7u || p.src_format == 8u {
        // The snorm texel back to its 16 bits, then XeUnpackR16G16Edram.
        c = max(vec4<f32>(-1.0), round(c * 32767.0) * (32.0 / 32767.0));
        if p.src_format == 7u {
            c = vec4<f32>(c.rg, 0.0, 0.0);
        }
    } else if p.src_format >= 9u {
        c = vec4<f32>(c.rg, 0.0, 0.0);
    }
    // NaN * scale may lose its sign on the host; the CPU path keeps it.
    let nan = (bitcast<vec4<u32>>(c) & vec4<u32>(0x7FFFFFFFu)) > vec4<u32>(0x7F800000u);
    c = select(c * p.scale, c, nan);
    if p.swap != 0u {
        c = c.bgra;
    }
    if p.dest_format == 4u || p.dest_format == 6u || p.dest_format == 7u {
        var lo: u32;
        var hi: u32;
        if p.dest_format == 4u {
            lo = to_half(c.r) | (to_half(c.g) << 16u);
            hi = to_half(c.b) | (to_half(c.a) << 16u);
        } else if p.dest_format == 6u {
            lo = to_unorm(c.r, 65535.0) | (to_unorm(c.g, 65535.0) << 16u);
            hi = to_unorm(c.b, 65535.0) | (to_unorm(c.a, 65535.0) << 16u);
        } else {
            // XePack64bpp: red and green bits, not saturated.
            lo = bitcast<u32>(c.r);
            hi = bitcast<u32>(c.g);
        }
        let o = p.offset + (tiled_b(x, y, p.pitch, 3u) >> 2u);
        // 8in64: the two words swapped, then 8in32.
        if p.endian == 4u {
            dest[o] = swap_endian(hi, 2u);
            dest[o + 1u] = swap_endian(lo, 2u);
        } else {
            dest[o] = swap_endian(lo, p.endian);
            dest[o + 1u] = swap_endian(hi, p.endian);
        }
        return;
    }
    var w: u32;
    if p.dest_format == 0u {
        w = to_unorm(c.r, 255.0) | (to_unorm(c.g, 255.0) << 8u) | (to_unorm(c.b, 255.0) << 16u)
            | (to_unorm(c.a, 255.0) << 24u);
    } else if p.dest_format == 2u {
        w = bitcast<u32>(c.r);
    } else if p.dest_format == 3u {
        w = to_unorm(c.r, 65535.0) | (to_unorm(c.g, 65535.0) << 16u);
    } else if p.dest_format == 5u {
        w = to_half(c.r) | (to_half(c.g) << 16u);
    } else {
        w = to_unorm(c.r, 1023.0) | (to_unorm(c.g, 1023.0) << 10u) | (to_unorm(c.b, 1023.0) << 20u)
            | (to_unorm(c.a, 3.0) << 30u);
    }
    store(x, y, w);
}

fn store(x: u32, y: u32, w: u32) {
    dest[p.offset + (tiled(x, y, p.pitch) >> 2u)] = swap_endian(w, p.endian);
}

// Depth copies are raw EDRAM words, as in Xenia's fast resolve: depth in
// bits 8..31 (24-bit unorm, or 20e4 for src_format 6), stencil in 0..7;
// no conversion, bias or swap, only the destination endian.
@group(0) @binding(3) var depth_src: texture_depth_2d;
@group(0) @binding(4) var stencil_src: texture_2d<u32>;

// Xenia pixel_formats.xesli XeFloat32To20e4 without rounding (truncating),
// as Xenia's host render target dump does by default (depth_float24_round
// off).
fn to_20e4(f: f32) -> u32 {
    if !(f > 0.0) {
        return 0u;
    }
    var u = bitcast<u32>(f);
    if u >= 0x3FFFFFF8u {
        return 0xFFFFFFu;
    }
    if u < 0x38800000u {
        u = (0x800000u | (u & 0x7FFFFFu)) >> min(113u - (u >> 23u), 24u);
    } else {
        u = u + 0xC8000000u;
    }
    return (u >> 3u) & 0xFFFFFFu;
}

fn depth_word(x: u32, y: u32) -> u32 {
    let d = textureLoad(depth_src, vec2<u32>(x, y), 0);
    if p.src_format == 6u {
        return to_20e4(d) << 8u;
    }
    // Round to nearest even, as Xenia's dump does: `+ 0.5` ties every odd
    // value from 2^23 up to the next even one.
    return u32(round(clamp(d, 0.0, 1.0) * 16777215.0)) << 8u;
}

// D24FS8 is hosted without stencil, so its stencil bits are 0.
@compute @workgroup_size(8, 8)
fn depth_main(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= p.w || id.y >= p.h {
        return;
    }
    let x = p.x0 + id.x;
    let y = p.y0 + id.y;
    let h = point_at(x, y);
    store(x, y, depth_word(h.x, h.y));
}

@compute @workgroup_size(8, 8)
fn depth_stencil_main(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= p.w || id.y >= p.h {
        return;
    }
    let x = p.x0 + id.x;
    let y = p.y0 + id.y;
    let h = point_at(x, y);
    store(x, y, depth_word(h.x, h.y) | (textureLoad(stencil_src, h, 0).r & 0xFFu));
}

// A tiled k_8_8_8_8 texture decoded from guest bytes kept on the GPU, as
// xenon_texture::decode_base_level does on the CPU: the fetch endian, the
// 32x32 tiling, then the fetch swizzle. One invocation per texel, into
// rows of `row_words` words for a copy to an Rgba8Unorm texture (rows y0
// to y0 + h).
struct DecodeParams {
    w: u32,
    h: u32,
    pitch: u32,
    endian: u32,
    swizzle: u32,
    // Word index of the texture's first byte in `guest`.
    offset: u32,
    row_words: u32,
    // First row decoded; `h` rows from it.
    y0: u32,
    // decode_8888 and kept_8888: 0 k_8_8_8_8, 1 k_2_10_10_10.
    // decode_float: 0 k_32_FLOAT to Rgba32Float, 1 k_32_FLOAT to
    // Rgba16Float, 2 k_16_16_16_16_FLOAT to Rgba16Float, 3 k_24_8 and 5
    // k_24_8_FLOAT to Rgba32Float, 4 k_24_8 and 6 k_24_8_FLOAT to
    // Rgba16Float, 7 k_16_16_FLOAT to Rgba16Float, 8 k_32_32_FLOAT to
    // Rgba32Float, 9 k_32_32_FLOAT to Rgba16Float; from FIXED16_MODE the
    // 16-bit fixed-point formats (is_fixed16_mode).
    mode: u32,
    // Texels out per texel read on each axis (0 as 1): a guest texture
    // drawn at a scale above 1 where no scaled copy holds its rows.
    up: u32,
    // kept_* only: the texture row of decoded row 0.
    to_y: u32,
    pad2: u32,
}

@group(0) @binding(5) var<storage, read> guest: array<u32>;
@group(0) @binding(6) var<storage, read_write> texels: array<u32>;
@group(0) @binding(7) var<uniform> dp: DecodeParams;

// Kept-resolve textures take their texels in place (a storage write
// instead of rows in `texels` and a copy, which at a scale above 1 was most
// of their cost): decode_8888's or decode_float's texel, at row
// dp.to_y + id.y of the level bound.
@group(0) @binding(8) var kept_rgba8: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(9) var kept_rgba16f: texture_storage_2d<rgba16float, write>;
@group(0) @binding(10) var kept_rgba32f: texture_storage_2d<rgba32float, write>;

@compute @workgroup_size(8, 8)
fn decode_8888(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= dp.w || id.y >= dp.h {
        return;
    }
    texels[id.y * dp.row_words + id.x] = texel_8888(id.xy);
}

@compute @workgroup_size(8, 8)
fn kept_8888(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= dp.w || id.y >= dp.h {
        return;
    }
    // k / 255 stores back as k.
    textureStore(kept_rgba8, vec2<u32>(id.x, dp.to_y + id.y), unpack4x8unorm(texel_8888(id.xy)));
}

// decode_8888's texel `id`: R in the low byte.
fn texel_8888(id: vec2<u32>) -> u32 {
    let up = max(dp.up, 1u);
    let x = id.x / up;
    let y = (dp.y0 + id.y) / up;
    var w = swap_endian(guest[dp.offset + (tiled(x, y, dp.pitch) >> 2u)], dp.endian);
    if dp.mode == 1u {
        // k_2_10_10_10 (a front buffer or a texture) to 8 bits a channel,
        // rounded as xenon_texture::convert::to_rgba8. In integers: c * 255
        // / 1023 is never a half, so + 511 rounds it exactly, where
        // pack4x8unorm of a float division came out wrong on lavapipe 26.
        let c = vec3<u32>(w & 0x3FFu, (w >> 10u) & 0x3FFu, (w >> 20u) & 0x3FFu);
        let b = (c * 255u + vec3<u32>(511u)) / 1023u;
        w = b.x | (b.y << 8u) | (b.z << 16u) | (((w >> 30u) * 85u) << 24u);
    }
    var out = 0u;
    for (var i = 0u; i < 4u; i++) {
        let s = (dp.swizzle >> (3u * i)) & 7u;
        var b = 0u;
        if s < 4u {
            b = (w >> (8u * s)) & 0xFFu;
        } else if (s & 1u) != 0u {
            b = 0xFFu;
        }
        out |= b << (8u * i);
    }
    return out;
}

// xenon_texture::convert::unorm24_to_f32 (Xenia UNorm24To32): exact, as
// n + (n >> 23) <= 2^24. Not transfer.wgsl's from_unorm24 (n / 0xFFFFFF).
fn unorm24_texel(n: u32) -> f32 {
    return f32(n + (n >> 23u)) * (1.0 / 16777216.0);
}

// xenon_texture float20e4_to_f32 (Xenia Float20e4To32): exact in f32.
fn from_20e4(f24: u32) -> f32 {
    if f24 == 0u {
        return 0.0;
    }
    var m = f24 & 0xFFFFFu;
    var e = f24 >> 20u;
    if e == 0u {
        let lz = countLeadingZeros(m) - 11u;
        e = 1u - lz;
        m = (m << lz) & 0xFFFFFu;
    }
    return bitcast<f32>(((e + 112u) << 23u) | (m << 3u));
}

// A tiled k_32_FLOAT, k_32_32_FLOAT, k_16_16_16_16_FLOAT, k_24_8,
// k_24_8_FLOAT, k_16_16 or k_16_16_16_16 texture decoded from guest bytes
// kept on the GPU, as xenon_texture::decode_base_level_f32 and the host
// conversion in Drawer::guest_texture do on the CPU: the fetch endian, the
// tiling, the texel as RRRR (k_32_FLOAT; the depth of k_24_8 and
// k_24_8_FLOAT, bits 8..31, as unorm24 or 20e4), XYYY (k_32_32_FLOAT,
// k_16_16) or four halves or 16-bit fields, the fetch swizzle, then f32
// bits or halves (formats::f32_to_half) per host texel.
@compute @workgroup_size(8, 8)
fn decode_float(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= dp.w || id.y >= dp.h {
        return;
    }
    let out = texel_float(id.xy);
    if is_f32_mode() {
        for (var i = 0u; i < 4u; i++) {
            texels[id.y * dp.row_words + id.x * 4u + i] = out[i];
        }
        return;
    }
    texels[id.y * dp.row_words + id.x * 2u] = out[0] | (out[1] << 16u);
    texels[id.y * dp.row_words + id.x * 2u + 1u] = out[2] | (out[3] << 16u);
}

// The decode_float modes that make Rgba32Float texels.
fn is_f32_mode() -> bool {
    let fixed32 = is_fixed16_mode() && !fixed16_has(FIXED16_TO_HALF);
    return dp.mode == 0u || dp.mode == 3u || dp.mode == 5u || dp.mode == 8u || fixed32;
}

// The first decode_float mode of the 16-bit fixed-point formats; the
// FIXED16_* bits added to it pick the variant, FIXED16_MODES modes in all.
// texel_decode in lib.rs builds the modes from Rust constants with the
// same names and values: change both together.
const FIXED16_MODE: u32 = 10u;
// Every field read as snorm, not unorm.
const FIXED16_SNORM: u32 = 1u;
// k_16_16 (two fields, read as XYYY), not k_16_16_16_16.
const FIXED16_TWO_FIELDS: u32 = 2u;
// To Rgba16Float, not Rgba32Float.
const FIXED16_TO_HALF: u32 = 4u;
const FIXED16_MODES: u32 = 8u;

fn is_fixed16_mode() -> bool {
    return dp.mode >= FIXED16_MODE && dp.mode < FIXED16_MODE + FIXED16_MODES;
}

// Whether the fixed-point mode has variant `bit` (a FIXED16_* bit).
fn fixed16_has(bit: u32) -> bool {
    return ((dp.mode - FIXED16_MODE) & bit) != 0u;
}

// A 16-bit fixed-point field as xenon_texture convert::texel reads it:
// unorm, or in the snorm modes two's complement over 32767 with the most
// negative clamped to -1.
fn fixed16(raw: u32) -> f32 {
    if !fixed16_has(FIXED16_SNORM) {
        return unorm_exact(raw, 16u);
    }
    if raw == 0x8000u {
        return -1.0;
    }
    if raw > 0x8000u {
        return -unorm_exact(0x10000u - raw, 15u);
    }
    return unorm_exact(raw, 15u);
}

// n / (2^bits - 1) rounded to f32 as the CPU's f32 division rounds it
// (bits up to 16): WGSL's division may be ulps off. The quotient's binary
// digits are n's `bits` digits repeated, so its f32 is the 24 of them from
// the first 1, rounded up when the next one is 1 (the digits after it are
// never exactly a half).
fn unorm_exact(n: u32, bits: u32) -> f32 {
    if n == 0u {
        return 0.0;
    }
    // The quotient is in [2^-(lz + 1), 2^-lz).
    let lz = countLeadingZeros(n) - (32u - bits);
    // n's digits rotated to start at its first 1, repeated over a word.
    let first = ((n << lz) | (n >> (bits - lz))) & ((1u << bits) - 1u);
    var digits = 0u;
    for (var at = i32(32u - bits); at > -i32(bits); at -= i32(bits)) {
        if at >= 0 {
            digits |= first << u32(at);
        } else {
            digits |= first >> u32(-at);
        }
    }
    // A carry out of the 24 digits (all ones, the quotient 1) moves into
    // the exponent, which is that value.
    let mantissa = (digits >> 8u) + ((digits >> 7u) & 1u);
    return bitcast<f32>(((126u - lz) << 23u) + mantissa - 0x800000u);
}

@compute @workgroup_size(8, 8)
fn kept_float32(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= dp.w || id.y >= dp.h {
        return;
    }
    let at = vec2<u32>(id.x, dp.to_y + id.y);
    textureStore(kept_rgba32f, at, bitcast<vec4<f32>>(texel_float(id.xy)));
}

@compute @workgroup_size(8, 8)
fn kept_float16(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= dp.w || id.y >= dp.h {
        return;
    }
    let o = texel_float(id.xy);
    let c = vec4<f32>(unpack2x16float(o.x | (o.y << 16u)), unpack2x16float(o.z | (o.w << 16u)));
    textureStore(kept_rgba16f, vec2<u32>(id.x, dp.to_y + id.y), c);
}

// decode_float's texel `id`: f32 bits per channel (is_f32_mode), else
// half bits in the low 16 of each.
fn texel_float(id: vec2<u32>) -> vec4<u32> {
    let up = max(dp.up, 1u);
    let x = id.x / up;
    let y = (dp.y0 + id.y) / up;
    var v: array<u32, 4>;
    var one = 0x3F800000u;
    let fixed = is_fixed16_mode();
    if dp.mode == 2u || dp.mode == 7u || fixed {
        if dp.mode == 2u || (fixed && !fixed16_has(FIXED16_TWO_FIELDS)) {
            let o = dp.offset + (tiled_b(x, y, dp.pitch, 3u) >> 2u);
            let lo = swap_endian(guest[o], dp.endian);
            let hi = swap_endian(guest[o + 1u], dp.endian);
            v = array<u32, 4>(lo & 0xFFFFu, lo >> 16u, hi & 0xFFFFu, hi >> 16u);
        } else {
            // k_16_16_FLOAT and k_16_16 read as XYYY (xenon_texture convert::texel).
            let w = swap_endian(guest[dp.offset + (tiled(x, y, dp.pitch) >> 2u)], dp.endian);
            v = array<u32, 4>(w & 0xFFFFu, w >> 16u, w >> 16u, w >> 16u);
        }
        if fixed {
            for (var i = 0u; i < 4u; i++) {
                v[i] = bitcast<u32>(fixed16(v[i]));
            }
        } else {
            // f32_to_half(half_to_f32(h)) keeps every half but NaNs: the
            // texture crate's half_to_f32 drops their sign, so all of them
            // become the positive quiet NaN 0x7E00.
            for (var i = 0u; i < 4u; i++) {
                if (v[i] & 0x7C00u) == 0x7C00u && (v[i] & 0x3FFu) != 0u {
                    v[i] = 0x7E00u;
                }
            }
            one = 0x3C00u;
        }
    } else if dp.mode == 8u || dp.mode == 9u {
        // k_32_32_FLOAT reads as XYYY (xenon_texture convert::texel).
        let o = dp.offset + (tiled_b(x, y, dp.pitch, 3u) >> 2u);
        let lo = swap_endian(guest[o], dp.endian);
        let hi = swap_endian(guest[o + 1u], dp.endian);
        v = array<u32, 4>(lo, hi, hi, hi);
    } else {
        var w = swap_endian(guest[dp.offset + (tiled(x, y, dp.pitch) >> 2u)], dp.endian);
        if dp.mode == 3u || dp.mode == 4u {
            w = bitcast<u32>(unorm24_texel(w >> 8u));
        } else if dp.mode >= 5u {
            w = bitcast<u32>(from_20e4(w >> 8u));
        }
        v = array<u32, 4>(w, w, w, w);
    }
    var out: array<u32, 4>;
    for (var i = 0u; i < 4u; i++) {
        let s = (dp.swizzle >> (3u * i)) & 7u;
        if s < 4u {
            out[i] = v[s];
        } else if (s & 1u) != 0u {
            out[i] = one;
        } else {
            out[i] = 0u;
        }
    }
    if !is_f32_mode() && dp.mode != 2u && dp.mode != 7u {
        for (var i = 0u; i < 4u; i++) {
            out[i] = half_bits(out[i]);
        }
    }
    return vec4<u32>(out[0], out[1], out[2], out[3]);
}
