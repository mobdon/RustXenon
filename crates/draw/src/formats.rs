// The 7e3 conversions follow Xenia src/xenia/gpu/xenos.cc (Float7e3To32) and
// src/xenia/gpu/spirv_shader_translator_rb.cc (PreClampedFloat32To7e3,
// UnclampedFloat32To7e3). Host render target formats follow
// GetColorVulkanFormat in src/xenia/gpu/vulkan/vulkan_render_target_cache.cc
// and the D3D12 format table in d3d12/d3d12_render_target_cache.cc; colour
// clear values follow PerformTransfersAndResolveClears in
// vulkan/vulkan_render_target_cache.cc (the 64-bit clear value is
// RB_COLOR_CLEAR | RB_COLOR_CLEAR_LO << 32); the EDRAM packing of a 7e3
// host render target follows its render target dump shader (7e3 RGB, alpha
// saturated to 2 bits); the resolve conversion follows
// src/xenia/gpu/shaders/resolve.xesli (exponent bias factor, red/blue swap)
// and pixel_formats.xesli (XeUnpackR10G10B10A2Float, XePackR8G8B8A8UNorm,
// XePackR10G10B10A2UNorm, the 16_16_16_16_FLOAT packing); the output clamp
// of 7e3 targets follows GetPSIColorFormatInfo and AddPSIColorFormatFlags in
// src/xenia/gpu/render_target_cache.cc / .h; k_16_16 / k_16_16_16_16 follow
// the full-range snorm16 path of Xenia's host render targets (shader output
// divided by 32 in d3d12/d3d12_command_processor.cc, R16G16[B16A16]_SNORM in
// d3d12/d3d12_render_target_cache.cc, clears as raw 16-bit values in
// vulkan/vulkan_render_target_cache.cc) and XeUnpackR16G16Edram /
// XeUnpackR16G16B16A16Edram, XePackR16G16UNorm, XePackR16G16B16A16UNorm and
// the 16_16_FLOAT / 32_32_FLOAT packing in pixel_formats.xesli (BSD 3-Clause,
// see CREDITS.md).

//! Colour formats without the GPU: clear values, the EDRAM view of host
//! render target texels and the resolve packing into guest formats.

use crate::TargetFormat;

/// `xenos::ColorFormat` values a resolve can write.
pub const DEST_8_8_8_8: u32 = 6;
pub const DEST_2_10_10_10: u32 = 7;
pub const DEST_16_16: u32 = 25;
pub const DEST_16_16_16_16: u32 = 26;
pub const DEST_16_16_FLOAT: u32 = 31;
pub const DEST_16_16_16_16_FLOAT: u32 = 32;
pub const DEST_32_FLOAT: u32 = 36;
pub const DEST_32_32_FLOAT: u32 = 37;

/// k_16_16 and k_16_16_16_16 hold [-32, 32]; the snorm16 host target
/// holds the value / 32, as Xenia's full-range host render targets do.
pub const FIXED16_SCALE: f32 = 1.0 / 32.0;

/// A k_16_16 EDRAM value (signed 16 bits) as Xenia's resolve unpacks it:
/// x * 32 / 32767, floored at -1 (XeUnpackR16G16Edram).
pub fn fixed16_to_f32(bits: u16) -> f32 {
    (f32::from(bits as i16) * (32.0 / 32767.0)).max(-1.0)
}

/// Largest 7e3 value (exponent 7, mantissa 127).
pub const FLOAT7E3_MAX: f32 = 31.875;

/// Xenos 7e3 float in bits 0..10 to f32, not clamping (Xenia
/// Float7e3To32). The mantissa goes to f32 bits 16..23 as in Xenia's
/// shader version (XeUnpackR10G10B10A2Float); the C++ version in xenos.cc
/// shifts it by 3, which looks like a slip copied from the 20e4 code.
pub fn float7e3_to_f32(f10: u32) -> f32 {
    let f10 = f10 & 0x3FF;
    if f10 == 0 {
        return 0.0;
    }
    let mut mantissa = f10 & 0x7F;
    let mut exponent = f10 >> 7;
    if exponent == 0 {
        // Normalise the denormal: lzcnt of the mantissa within 8 bits.
        let lz = mantissa.leading_zeros() - (32 - 8);
        exponent = (1 - lz as i32) as u32;
        mantissa = (mantissa << lz) & 0x7F;
    }
    f32::from_bits((exponent.wrapping_add(124) << 23) | (mantissa << 16))
}

/// f32 to 7e3, clamped to [0, 31.875] (NaN and -0 to 0), rounded to the
/// nearest even (Xenia UnclampedFloat32To7e3).
pub fn f32_to_float7e3(f: f32) -> u32 {
    let f = if f > 0.0 { f.min(FLOAT7E3_MAX) } else { 0.0 };
    let u = f.to_bits();
    let biased = if u < 0x3E80_0000 {
        // Too small for a normal 7e3 number.
        ((u & 0x7F_FFFF) | 0x80_0000) >> (125 - (u >> 23)).min(24)
    } else {
        u - (124 << 23)
    };
    ((biased + 0x7FFF + ((biased >> 16) & 1)) >> 16) & 0x3FF
}

/// IEEE half to f32 (exact).
pub fn half_to_f32(h: u16) -> f32 {
    let h = u32::from(h);
    let sign = (h & 0x8000) << 16;
    let exp = (h >> 10) & 0x1F;
    let man = h & 0x3FF;
    let bits = match (exp, man) {
        (0, 0) => sign,
        (0, _) => {
            // Denormal: man * 2^-24, exact in f32.
            let v = man as f32 * (1.0 / 16_777_216.0);
            return if sign != 0 { -v } else { v };
        }
        (0x1F, 0) => sign | 0x7F80_0000,
        (0x1F, _) => sign | 0x7FC0_0000 | (man << 13),
        _ => sign | ((exp + 112) << 23) | (man << 13),
    };
    f32::from_bits(bits)
}

/// f32 to IEEE half, round to nearest even, overflow to infinity.
pub fn f32_to_half(f: f32) -> u16 {
    let u = f.to_bits();
    let sign = ((u >> 16) & 0x8000) as u16;
    let exp = ((u >> 23) & 0xFF) as i32;
    let man = u & 0x7F_FFFF;
    if exp == 0xFF {
        return sign | 0x7C00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1F {
        return sign | 0x7C00;
    }
    // Shift the 24-bit significand so the half's last kept bit is bit 0.
    let (sig, shift) = if e <= 0 {
        if e < -10 {
            return sign;
        }
        (man | 0x80_0000, (14 - e) as u32)
    } else {
        (man, 13)
    };
    let half_ulp = 1u32 << (shift - 1);
    let rest = sig & ((1 << shift) - 1);
    let mut h = sig >> shift;
    if rest > half_ulp || (rest == half_ulp && h & 1 != 0) {
        h += 1;
    }
    // For normals, a mantissa carry correctly bumps the exponent.
    let h = if e <= 0 { h } else { ((e as u32) << 10) + h };
    sign | h as u16
}

/// The 64-bit colour clear value of a resolve, as Xenia builds it.
pub fn clear_value(color_clear: u32, color_clear_lo: u32) -> u64 {
    u64::from(color_clear) | (u64::from(color_clear_lo) << 32)
}

/// The RGBA a colour clear writes into a host render target of `format`
/// (Xenia PerformTransfersAndResolveClears).
pub fn clear_color(format: TargetFormat, value: u64) -> [f32; 4] {
    let field = |shift: u32, bits: u32| ((value >> shift) as u32) & ((1 << bits) - 1);
    match format {
        TargetFormat::Rgba8 => [0, 8, 16, 24].map(|s| field(s, 8) as f32 * (1.0 / 255.0)),
        TargetFormat::Rgb10a2 => [
            field(0, 10) as f32 * (1.0 / 1023.0),
            field(10, 10) as f32 * (1.0 / 1023.0),
            field(20, 10) as f32 * (1.0 / 1023.0),
            field(30, 2) as f32 * (1.0 / 3.0),
        ],
        TargetFormat::Float7e3 => [
            float7e3_to_f32(field(0, 10)),
            float7e3_to_f32(field(10, 10)),
            float7e3_to_f32(field(20, 10)),
            field(30, 2) as f32 * (1.0 / 3.0),
        ],
        // Xenia clears these through a uint view with the half bits; the
        // half -> f32 -> half round trip of the clear shader is exact.
        TargetFormat::Rgba16Float => [0, 16, 32, 48].map(|s| half_to_f32(field(s, 16) as u16)),
        TargetFormat::Float32 => [f32::from_bits(value as u32), 0.0, 0.0, 0.0],
        // Xenia clears these with the raw 16-bit values: snorm x / 32767.
        // shortcut: 0x8000 clears as 0x8001 (snorm has two -1s), clear
        // through a uint view if a game clears to it.
        TargetFormat::Rg16Fixed | TargetFormat::Rgba16Fixed => {
            [0, 16, 32, 48].map(|s| (f32::from(field(s, 16) as u16 as i16) / 32767.0).max(-1.0))
        }
        TargetFormat::Rg16Float => [
            half_to_f32(field(0, 16) as u16),
            half_to_f32(field(16, 16) as u16),
            0.0,
            0.0,
        ],
        TargetFormat::Rg32Float => [
            f32::from_bits(value as u32),
            f32::from_bits((value >> 32) as u32),
            0.0,
            0.0,
        ],
        TargetFormat::D24S8 | TargetFormat::D24FS8 => [0.0; 4],
    }
}

/// Output clamp and scale of a pixel shader drawing into `format`:
/// `(rgb_high, alpha_high, scale)` with low bounds 0 (an infinite bound
/// does not clamp), or None. Xenia's EDRAM emulation clamps 7e3 outputs to
/// [0, 31.875] / [0, 1] when blending is off; with blending only the alpha
/// (fixed point in this format) is clamped, the colour is blended as float.
/// k_16_16 outputs are scaled by [`fixed16_output_scale`] into their
/// snorm16 host target, whose conversion clamps them to [-32, 32]; a blend
/// no scale makes exact gets the value / 32, as Xenia's host render
/// targets do.
pub fn output_clamp(
    format: TargetFormat,
    blend: Option<wgpu::BlendState>,
) -> Option<(f32, f32, f32)> {
    match format {
        TargetFormat::Float7e3 if blend.is_none() => Some((FLOAT7E3_MAX, 1.0, 1.0)),
        TargetFormat::Float7e3 => Some((f32::INFINITY, 1.0, 1.0)),
        TargetFormat::Rg16Fixed | TargetFormat::Rgba16Fixed => {
            let scale = fixed16_output_scale(format, blend).unwrap_or(FIXED16_SCALE);
            (scale != UNSCALED).then_some((f32::INFINITY, f32::INFINITY, scale))
        }
        _ => None,
    }
}

/// An output written as the shader computed it.
const UNSCALED: f32 = 1.0;

/// The scale of a pixel shader output into a k_16_16 or k_16_16_16_16
/// target of `format` with host blend `blend`, or None when no scale
/// blends exactly. The snorm16 host target holds the value / 32
/// ([`FIXED16_SCALE`]), so host blending sums terms right but takes a
/// factor read from a texel (`Src*`, `Dst*`) 32 times too small. A source
/// multiplied by the destination (`src * DstColor`: a light buffer
/// darkened by a shadow mask) or a destination multiplied by the source is
/// exact with the source unscaled: `s * (d / 32)` is the product / 32. Min
/// and max compare the value / 32 exactly. A k_16_16 target has no alpha:
/// its destination alpha is the constant 1, and its alpha blend writes
/// nothing.
pub fn fixed16_output_scale(format: TargetFormat, blend: Option<wgpu::BlendState>) -> Option<f32> {
    use wgpu::BlendFactor as B;
    use wgpu::BlendOperation as O;
    let no_alpha = format == TargetFormat::Rg16Fixed;
    let constant = |f: B| {
        matches!(f, B::Zero | B::One | B::Constant | B::OneMinusConstant)
            || (no_alpha && matches!(f, B::DstAlpha | B::OneMinusDstAlpha))
    };
    let from_source = |f: B| {
        matches!(
            f,
            B::Src | B::OneMinusSrc | B::SrcAlpha | B::OneMinusSrcAlpha
        )
    };
    // A factor that is the destination's texel, which the host holds / 32.
    let from_texel = |f: B| f == B::Dst || (!no_alpha && f == B::DstAlpha);
    let scaled_exact = |c: wgpu::BlendComponent| {
        matches!(c.operation, O::Min | O::Max) || (constant(c.src_factor) && constant(c.dst_factor))
    };
    let unscaled_exact = |c: wgpu::BlendComponent| {
        !matches!(c.operation, O::Min | O::Max)
            && (c.src_factor == B::Zero || from_texel(c.src_factor))
            && (constant(c.dst_factor) || from_source(c.dst_factor))
    };
    let Some(b) = blend else {
        return Some(FIXED16_SCALE);
    };
    if scaled_exact(b.color) && (no_alpha || scaled_exact(b.alpha)) {
        Some(FIXED16_SCALE)
    } else if unscaled_exact(b.color) && (no_alpha || unscaled_exact(b.alpha)) {
        // shortcut: an unscaled source outside [-1, 1] clamps where the
        // console's [-32, 32] range would not; emulate the blend in the
        // shader if a game multiplies by more than 1.
        Some(UNSCALED)
    } else {
        None
    }
}

/// A host texel of `format` as the EDRAM holds it, in RGBA f32. A 7e3
/// target is hosted as half floats; the EDRAM keeps 7e3 RGB and 2-bit
/// alpha, so the value is quantised like Xenia's dump of a host render
/// target into EDRAM.
pub fn edram_rgba(format: TargetFormat, texel: &[u8]) -> [f32; 4] {
    let word = |i: usize| u32::from_le_bytes([texel[i], texel[i + 1], texel[i + 2], texel[i + 3]]);
    let half = |i: usize| half_to_f32(u16::from_le_bytes([texel[2 * i], texel[2 * i + 1]]));
    match format {
        TargetFormat::Rgba8 => [0, 1, 2, 3].map(|i| f32::from(texel[i]) * (1.0 / 255.0)),
        TargetFormat::Rgb10a2 => {
            let p = word(0);
            [
                (p & 0x3FF) as f32 * (1.0 / 1023.0),
                ((p >> 10) & 0x3FF) as f32 * (1.0 / 1023.0),
                ((p >> 20) & 0x3FF) as f32 * (1.0 / 1023.0),
                (p >> 30) as f32 * (1.0 / 3.0),
            ]
        }
        TargetFormat::Float7e3 => {
            let q = |v: f32| float7e3_to_f32(f32_to_float7e3(v));
            let a = half(3);
            let a = if a > 0.0 { a.min(1.0) } else { 0.0 };
            let a2 = (a * 3.0 + 0.5) as u32;
            [q(half(0)), q(half(1)), q(half(2)), a2 as f32 * (1.0 / 3.0)]
        }
        TargetFormat::Rgba16Float => [half(0), half(1), half(2), half(3)],
        // XeResolveUnpack32bpp: red only.
        TargetFormat::Float32 => [f32::from_bits(word(0)), 0.0, 0.0, 0.0],
        // The snorm16 host bits are the EDRAM bits.
        TargetFormat::Rg16Fixed | TargetFormat::Rgba16Fixed => {
            let c = |i: usize| fixed16_to_f32(u16::from_le_bytes([texel[2 * i], texel[2 * i + 1]]));
            if format == TargetFormat::Rg16Fixed {
                [c(0), c(1), 0.0, 0.0]
            } else {
                [c(0), c(1), c(2), c(3)]
            }
        }
        TargetFormat::Rg16Float => [half(0), half(1), 0.0, 0.0],
        TargetFormat::Rg32Float => [f32::from_bits(word(0)), f32::from_bits(word(4)), 0.0, 0.0],
        TargetFormat::D24S8 | TargetFormat::D24FS8 => [0.0; 4],
    }
}

/// Bytes per texel of a resolve destination format, or None when the
/// drawer cannot write it.
pub fn dest_bytes(dest_format: u32) -> Option<usize> {
    match dest_format {
        DEST_8_8_8_8 | DEST_2_10_10_10 | DEST_16_16 | DEST_16_16_FLOAT | DEST_32_FLOAT => Some(4),
        DEST_16_16_16_16 | DEST_16_16_16_16_FLOAT | DEST_32_32_FLOAT => Some(8),
        _ => None,
    }
}

/// Resolve conversion of one pixel (Xenia's resolve shader): the
/// `2^exp_bias` factor, the red/blue swap, then the destination packing,
/// as little-endian words before the destination endian swap.
pub fn resolve_pixel(rgba: [f32; 4], exp_bias: i32, swap: bool, dest_format: u32, out: &mut [u8]) {
    let k = 2f32.powi(exp_bias);
    let mut p = rgba.map(|c| c * k);
    if swap {
        p.swap(0, 2);
    }
    // saturate then +0.5 and truncate; NaN saturates to 0.
    let unorm = |c: f32, max: f32| {
        let c = if c > 0.0 { c.min(1.0) } else { 0.0 };
        (c * max + 0.5) as u32
    };
    match dest_format {
        DEST_8_8_8_8 => {
            let n = p.map(|c| unorm(c, 255.0));
            out.copy_from_slice(&(n[0] | (n[1] << 8) | (n[2] << 16) | (n[3] << 24)).to_le_bytes());
        }
        DEST_2_10_10_10 => {
            let w = unorm(p[0], 1023.0)
                | (unorm(p[1], 1023.0) << 10)
                | (unorm(p[2], 1023.0) << 20)
                | (unorm(p[3], 3.0) << 30);
            out.copy_from_slice(&w.to_le_bytes());
        }
        // XePack32bpp: the red channel's bits, not saturated.
        DEST_32_FLOAT => out.copy_from_slice(&p[0].to_bits().to_le_bytes()),
        DEST_16_16 | DEST_16_16_16_16 => {
            for (o, c) in out.chunks_exact_mut(2).zip(p) {
                o.copy_from_slice(&(unorm(c, 65535.0) as u16).to_le_bytes());
            }
        }
        DEST_16_16_FLOAT | DEST_16_16_16_16_FLOAT => {
            for (o, c) in out.chunks_exact_mut(2).zip(p) {
                o.copy_from_slice(&f32_to_half(c).to_le_bytes());
            }
        }
        DEST_32_32_FLOAT => {
            out[..4].copy_from_slice(&p[0].to_bits().to_le_bytes());
            out[4..].copy_from_slice(&p[1].to_bits().to_le_bytes());
        }
        _ => unreachable!("checked by dest_bytes"),
    }
}

/// For a source format whose four channels are independent 16-bit halves
/// in the EDRAM texel (k_16_16_16_16_FLOAT, and 7e3 as the host keeps it)
/// and a 16-bit float destination: what [`resolve_pixel`] makes of each
/// half value with `exp_bias`, as `[colour, alpha]` halves indexed by the
/// source half's bits. None for other formats.
pub fn half_lut(format: TargetFormat, exp_bias: i32) -> Option<Vec<[u16; 2]>> {
    if !matches!(format, TargetFormat::Float7e3 | TargetFormat::Rgba16Float) {
        return None;
    }
    let lut = (0..=u16::MAX)
        .map(|h| {
            let b = h.to_le_bytes();
            let mut out = [0; 8];
            let rgba = edram_rgba(format, &[b, b, b, b].concat());
            resolve_pixel(rgba, exp_bias, false, DEST_16_16_16_16_FLOAT, &mut out);
            [
                u16::from_le_bytes([out[0], out[1]]),
                u16::from_le_bytes([out[6], out[7]]),
            ]
        })
        .collect();
    Some(lut)
}

/// [`resolve_pixel`] of an EDRAM texel to a 16-bit float destination
/// through a [`half_lut`] table of the texel's format.
pub fn resolve_half_pixel(lut: &[[u16; 2]], texel: &[u8], swap: bool, out: &mut [u8]) {
    for (i, o) in out.chunks_exact_mut(2).enumerate() {
        let j = if swap { [2, 1, 0, 3][i] } else { i };
        let h = u16::from_le_bytes([texel[2 * j], texel[2 * j + 1]]);
        o.copy_from_slice(&lut[h as usize][usize::from(j == 3)].to_le_bytes());
    }
}

/// The host sub-pixel, on each axis, that a point-sampled guest pixel
/// reads when targets are drawn at `s` host pixels per guest pixel:
/// `s / 2`, the host pixel whose area holds the guest pixel's centre. For
/// an odd `s` its centre is the guest centre; for an even `s` the guest
/// centre is the corner four sub-pixels share, and the half-open pixel
/// rule (a pixel holds its top and left edges) gives it to the one below
/// and right of it.
pub fn point_sub_pixel(s: u32) -> u32 {
    s / 2
}

/// Whether a guest read of a `format` target drawn at more than one host
/// pixel per guest pixel averages each guest pixel's host pixels (colour:
/// unorm, snorm and float) rather than point sampling one of them (depth
/// and stencil, whose values a mean would invent; integer colour formats
/// would too, but none is hosted).
pub fn box_averaged(format: TargetFormat) -> bool {
    !format.is_depth()
}

/// `w` x `h` guest pixels from the `w * s` x `h * s` host texels of a
/// `format` target (rows top to bottom, packed). Point sampled formats
/// read [`point_sub_pixel`]. Box averaged ones take each channel from the
/// `s * s` host texels as resolve.wgsl's `load_guest` does, so CPU and GPU
/// reads agree: a channel whose host values are all the same bits keeps
/// them; else unorm and snorm channels take the mean of their integers,
/// rounded to nearest with halves away from zero, and float channels the
/// f32 sum in row order times the f32 `1 / (s * s)`, rounded to the
/// texel's precision. A 7e3 target sums its host texels as [`edram_rgba`]
/// quantises them (7e3 RGB, 2-bit alpha), since a blended half can lie
/// outside what the EDRAM holds.
pub fn decimate(format: TargetFormat, host: &[u8], w: u32, h: u32, s: u32) -> Vec<u8> {
    let (w, h, s) = (w as usize, h as usize, s as usize);
    if s <= 1 || w == 0 || h == 0 {
        return host.to_vec();
    }
    let n = s * s;
    let texel = host.len() / (w * h * n);
    let at = |x: usize, y: usize| &host[(y * w * s + x) * texel..][..texel];
    let int_mean = |sum: i64| sum.signum() * ((sum.abs() + n as i64 / 2) / n as i64);
    let recip = 1.0 / n as f32;
    let mut out = Vec::with_capacity(w * h * texel);
    for y in 0..h {
        for x in 0..w {
            if !box_averaged(format) {
                let o = point_sub_pixel(s as u32) as usize;
                out.extend_from_slice(at(x * s + o, y * s + o));
                continue;
            }
            let subs = (0..n).map(|i| at(x * s + i % s, y * s + i / s));
            let u16_at = |t: &[u8], i: usize| u16::from_le_bytes([t[2 * i], t[2 * i + 1]]);
            let u32_at = |t: &[u8], i: usize| {
                u32::from_le_bytes([t[4 * i], t[4 * i + 1], t[4 * i + 2], t[4 * i + 3]])
            };
            let int = |v: &dyn Fn(&[u8]) -> i64| int_mean(subs.clone().map(v).sum());
            // A channel's bits when all host texels hold the same.
            let same = |v: &dyn Fn(&[u8]) -> u32| {
                let first = v(at(x * s, y * s));
                subs.clone().all(|t| v(t) == first).then_some(first)
            };
            let mean =
                |v: &dyn Fn(&[u8]) -> f32| subs.clone().fold(0.0f32, |a, t| a + v(t)) * recip;
            match format {
                TargetFormat::Rgba8 => {
                    for c in 0..4 {
                        out.push(int(&|t| i64::from(t[c])) as u8);
                    }
                }
                TargetFormat::Rgb10a2 => {
                    let mut p = 0u32;
                    for (shift, bits) in [(0, 10), (10, 10), (20, 10), (30, 2)] {
                        let k = int(&|t| i64::from((u32_at(t, 0) >> shift) & ((1 << bits) - 1)));
                        p |= (k as u32) << shift;
                    }
                    out.extend_from_slice(&p.to_le_bytes());
                }
                TargetFormat::Float7e3 | TargetFormat::Rgba16Float | TargetFormat::Rg16Float => {
                    // A 7e3 sub-pixel counts as the EDRAM holds it: blending
                    // leaves its half unclamped.
                    let value = |t: &[u8], c: usize| {
                        if format == TargetFormat::Float7e3 {
                            edram_rgba(format, t)[c]
                        } else {
                            half_to_f32(u16_at(t, c))
                        }
                    };
                    for c in 0..texel / 2 {
                        let h = same(&|t| u32::from(u16_at(t, c)))
                            .map_or_else(|| f32_to_half(mean(&|t| value(t, c))), |h| h as u16);
                        out.extend_from_slice(&h.to_le_bytes());
                    }
                }
                TargetFormat::Float32 | TargetFormat::Rg32Float => {
                    for c in 0..texel / 4 {
                        let f = same(&|t| u32_at(t, c))
                            .unwrap_or_else(|| mean(&|t| f32::from_bits(u32_at(t, c))).to_bits());
                        out.extend_from_slice(&f.to_le_bytes());
                    }
                }
                TargetFormat::Rg16Fixed | TargetFormat::Rgba16Fixed => {
                    for c in 0..texel / 2 {
                        let k = int(&|t| i64::from(u16_at(t, c) as i16));
                        out.extend_from_slice(&(k as i16).to_le_bytes());
                    }
                }
                TargetFormat::D24S8 | TargetFormat::D24FS8 => unreachable!("point sampled"),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table path gives resolve_pixel's bytes for both source formats,
    /// several biases, both swaps and both 16-bit float destinations,
    /// including NaN, infinity and denormal halves.
    #[test]
    fn half_lut_matches_resolve_pixel() {
        let halves = [
            0u16, 1, 0x3C00, 0x3555, 0x7BFF, 0x7C00, 0x7E01, 0x8001, 0xBC00, 0xFC00, 0x4B80, 0x0400,
        ];
        for format in [TargetFormat::Float7e3, TargetFormat::Rgba16Float] {
            for bias in [-5, 0, 3] {
                let lut = half_lut(format, bias).unwrap();
                for (k, &a) in halves.iter().enumerate() {
                    let texel: Vec<u8> = [
                        a,
                        halves[(k + 3) % 12],
                        halves[(k + 7) % 12],
                        halves[(k + 5) % 12],
                    ]
                    .iter()
                    .flat_map(|h| h.to_le_bytes())
                    .collect();
                    for swap in [false, true] {
                        for (dest, n) in [(DEST_16_16_16_16_FLOAT, 8), (DEST_16_16_FLOAT, 4)] {
                            let (mut want, mut got) = (vec![0; n], vec![0; n]);
                            resolve_pixel(edram_rgba(format, &texel), bias, swap, dest, &mut want);
                            resolve_half_pixel(&lut, &texel, swap, &mut got);
                            assert_eq!(got, want, "{format:?} {bias} {swap} {dest} {texel:?}");
                        }
                    }
                }
            }
        }
        assert_eq!(half_lut(TargetFormat::Rgba8, 0), None);
    }

    #[test]
    fn float7e3_known_values_and_round_trip() {
        assert_eq!(float7e3_to_f32(0), 0.0);
        assert_eq!(float7e3_to_f32(0x80), 0.25);
        assert_eq!(float7e3_to_f32(0x3FF), 31.875);
        assert_eq!(float7e3_to_f32(0x40), 0.125); // denormal
        assert_eq!(float7e3_to_f32(1), 0.25 / 128.0);
        for f10 in 0..0x400 {
            assert_eq!(f32_to_float7e3(float7e3_to_f32(f10)), f10, "{f10:#x}");
        }
        assert_eq!(f32_to_float7e3(-1.0), 0);
        assert_eq!(f32_to_float7e3(-0.0), 0);
        assert_eq!(f32_to_float7e3(f32::NAN), 0);
        assert_eq!(f32_to_float7e3(1000.0), 0x3FF);
        // Half way between 0x80 and 0x81 rounds to even, above it rounds up.
        let mid = 0.25 + 0.25 / 256.0;
        assert_eq!(f32_to_float7e3(mid), 0x80);
        assert_eq!(f32_to_float7e3(f32::from_bits(mid.to_bits() + 1)), 0x81);
    }

    #[test]
    fn half_round_trips_and_rounds_to_even() {
        for h in 0..=u16::MAX {
            let f = half_to_f32(h);
            if f.is_nan() {
                assert!(half_to_f32(f32_to_half(f)).is_nan());
            } else {
                assert_eq!(f32_to_half(f), h, "{h:#x}");
            }
        }
        assert_eq!(half_to_f32(0x3C00), 1.0);
        assert_eq!(half_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f32_to_half(65520.0), 0x7C00);
        assert_eq!(f32_to_half(65519.0), 0x7BFF);
        // 1 + 2^-11 is half way between 1 and the next half: to even (1).
        assert_eq!(f32_to_half(1.0 + 2f32.powi(-11)), 0x3C00);
        assert_eq!(f32_to_half(2f32.powi(-26)), 0);
        assert_eq!(f32_to_half(3.0 * 2f32.powi(-26)), 1);
    }

    #[test]
    fn clear_colors_per_format() {
        let v = clear_value(0x0403_0201, 0x0807_0605);
        assert_eq!(
            clear_color(TargetFormat::Rgba8, v),
            [1.0, 2.0, 3.0, 4.0].map(|x: f32| x * (1.0 / 255.0))
        );
        // 2.0, 0.375, 0.125 (denormal) and alpha 1 of 3.
        let c = 0x200 | (0x0C0 << 10) | (0x040 << 20) | (1 << 30);
        assert_eq!(
            clear_color(TargetFormat::Float7e3, clear_value(c, 0xFFFF_FFFF)),
            [2.0, 0.375, 0.125, 1.0 / 3.0]
        );
        // Half bits: R G from RB_COLOR_CLEAR, B A from RB_COLOR_CLEAR_LO.
        let h = clear_value(0x3800_3C00, 0x0000_4000);
        assert_eq!(
            clear_color(TargetFormat::Rgba16Float, h),
            [1.0, 0.5, 2.0, 0.0]
        );
        let u: u32 = 1023 | (3 << 30);
        assert_eq!(
            clear_color(TargetFormat::Rgb10a2, u64::from(u)),
            [1023.0 * (1.0 / 1023.0), 0.0, 0.0, 3.0 * (1.0 / 3.0)]
        );
    }

    #[test]
    fn resolve_packing_saturates_and_rounds_like_xenia() {
        let mut out = [0u8; 4];
        resolve_pixel([2.0, -1.0, 0.5, 1.0], 0, false, DEST_8_8_8_8, &mut out);
        assert_eq!(out, [255, 0, 128, 255]);
        resolve_pixel([2.0, -1.0, 0.5, 1.0], 0, true, DEST_8_8_8_8, &mut out);
        assert_eq!(out, [128, 0, 255, 255]);
        // Exponent bias -1 halves before packing.
        resolve_pixel([1.0, 0.5, 0.0, 1.0], -1, false, DEST_8_8_8_8, &mut out);
        assert_eq!(out, [128, 64, 0, 128]);
        for x in 0..=255u8 {
            let rgba = edram_rgba(TargetFormat::Rgba8, &[x, x, x, x]);
            resolve_pixel(rgba, 0, false, DEST_8_8_8_8, &mut out);
            assert_eq!(out, [x; 4]);
        }
        for x in 0..1024u32 {
            let w = x | (x << 10) | (x << 20) | ((x & 3) << 30);
            let rgba = edram_rgba(TargetFormat::Rgb10a2, &w.to_le_bytes());
            resolve_pixel(rgba, 0, false, DEST_2_10_10_10, &mut out);
            assert_eq!(u32::from_le_bytes(out), w);
        }
        let mut out8 = [0u8; 8];
        let texel = [0x00, 0x3C, 0x00, 0x38, 0x00, 0xC0, 0x00, 0x00];
        let rgba = edram_rgba(TargetFormat::Rgba16Float, &texel);
        resolve_pixel(rgba, 0, false, DEST_16_16_16_16_FLOAT, &mut out8);
        assert_eq!(out8, texel);
    }

    #[test]
    fn float7e3_edram_view_quantises() {
        let h = |v: f32| f32_to_half(v).to_le_bytes();
        let texel = |r: f32, g: f32, b: f32, a: f32| [h(r), h(g), h(b), h(a)].concat();
        // Clamped to [0, 31.875]; alpha to 2 bits (0.5 -> 2 of 3).
        assert_eq!(
            edram_rgba(TargetFormat::Float7e3, &texel(40.0, -1.0, 0.5, 0.5)),
            [31.875, 0.0, 0.5, 2.0 * (1.0 / 3.0)]
        );
        let mut out = [0u8; 4];
        resolve_pixel(
            [0.0, 0.0, 0.0, 2.0 * (1.0 / 3.0)],
            0,
            false,
            DEST_8_8_8_8,
            &mut out,
        );
        assert_eq!(out[3], 170);
        assert_eq!(output_clamp(TargetFormat::Rgba8, None), None);
    }

    #[test]
    fn fixed16_output_scale_keeps_blends_exact() {
        use wgpu::{BlendComponent as C, BlendFactor as F, BlendOperation as O};
        let both = |src, dst, operation| {
            let c = C {
                src_factor: src,
                dst_factor: dst,
                operation,
            };
            Some(wgpu::BlendState { color: c, alpha: c })
        };
        let rgba = |b| fixed16_output_scale(TargetFormat::Rgba16Fixed, b);
        // Replace, add and min / max work on the value / 32.
        assert_eq!(rgba(None), Some(FIXED16_SCALE));
        let add = both(F::One, F::One, O::Add);
        assert_eq!(rgba(add), Some(FIXED16_SCALE));
        let max = both(F::One, F::One, O::Max);
        assert_eq!(rgba(max), Some(FIXED16_SCALE));
        // src * dst (and dst * src, 2 * src * dst): the source unscaled.
        for (src, dst) in [(F::Dst, F::Zero), (F::Zero, F::Src), (F::Dst, F::Src)] {
            assert_eq!(rgba(both(src, dst, O::Add)), Some(UNSCALED));
        }
        // src * dst alpha: the alpha is a texel too.
        assert_eq!(rgba(both(F::DstAlpha, F::Zero, O::Add)), Some(UNSCALED));
        assert_eq!(
            output_clamp(TargetFormat::Rgba16Fixed, both(F::Dst, F::Zero, O::Add)),
            None
        );
        // Alpha blending and dst * dst: neither scale is exact.
        let alpha = both(F::SrcAlpha, F::OneMinusSrcAlpha, O::Add);
        assert_eq!(rgba(alpha), None);
        assert_eq!(rgba(both(F::Zero, F::Dst, O::Add)), None);
        // Colour multiplied, alpha added: one scale cannot serve both.
        let mixed = Some(wgpu::BlendState {
            color: C {
                src_factor: F::Dst,
                dst_factor: F::Zero,
                operation: O::Add,
            },
            alpha: C {
                src_factor: F::SrcAlpha,
                dst_factor: F::One,
                operation: O::Add,
            },
        });
        assert_eq!(rgba(mixed), None);
        assert_eq!(
            output_clamp(TargetFormat::Rgba16Fixed, alpha),
            Some((f32::INFINITY, f32::INFINITY, FIXED16_SCALE))
        );
    }

    /// k_16_16 has no alpha: the destination alpha is the constant 1 (not
    /// a texel held / 32), and the alpha blend writes nothing.
    #[test]
    fn fixed16_output_scale_of_a_target_without_alpha() {
        use wgpu::{BlendComponent as C, BlendFactor as F, BlendOperation as O};
        let blend = |color: (F, F), alpha: (F, F)| {
            let c = |(src_factor, dst_factor)| C {
                src_factor,
                dst_factor,
                operation: O::Add,
            };
            Some(wgpu::BlendState {
                color: c(color),
                alpha: c(alpha),
            })
        };
        let rg = |b| fixed16_output_scale(TargetFormat::Rg16Fixed, b);
        // s * 1 and s * (1 - 1) + d: constants, on the value / 32.
        let by_dst_alpha = blend((F::DstAlpha, F::Zero), (F::DstAlpha, F::Zero));
        assert_eq!(rg(by_dst_alpha), Some(FIXED16_SCALE));
        let by_one_minus = blend((F::OneMinusDstAlpha, F::One), (F::One, F::Zero));
        assert_eq!(rg(by_one_minus), Some(FIXED16_SCALE));
        // A colour multiply with the alpha replaced: only the colour counts.
        let multiply = blend((F::Dst, F::Zero), (F::One, F::Zero));
        assert_eq!(rg(multiply), Some(UNSCALED));
        assert_eq!(
            fixed16_output_scale(TargetFormat::Rgba16Fixed, multiply),
            None
        );
        // s * d + d * 1: the destination alpha as a constant factor.
        let plus_dst = blend((F::Dst, F::DstAlpha), (F::Zero, F::One));
        assert_eq!(rg(plus_dst), Some(UNSCALED));
        // Alpha blending still reads a texel factor.
        let alpha = blend(
            (F::SrcAlpha, F::OneMinusSrcAlpha),
            (F::SrcAlpha, F::OneMinusSrcAlpha),
        );
        assert_eq!(rg(alpha), None);
    }

    #[test]
    fn fixed16_and_two_channel_formats() {
        assert_eq!(fixed16_to_f32(0x7FFF), 32.0);
        assert_eq!(fixed16_to_f32(0), 0.0);
        // Floored at -1, as Xenia's resolve unpacks it.
        assert_eq!(fixed16_to_f32(0x8001), -1.0);
        assert_eq!(fixed16_to_f32(0xFC00), -1.0);
        assert_eq!(fixed16_to_f32(0xFF00), -256.0 * (32.0 / 32767.0));
        let v = clear_value(0xC000_7FFF, 0x8001_0000);
        assert_eq!(
            clear_color(TargetFormat::Rgba16Fixed, v),
            [1.0, -16384.0 / 32767.0, 0.0, -1.0]
        );
        assert_eq!(
            clear_color(
                TargetFormat::Rg32Float,
                clear_value(0x3F80_0000, 0x4000_0000)
            ),
            [1.0, 2.0, 0.0, 0.0]
        );
        let texel = [0x00, 0x3C, 0x00, 0xB8];
        assert_eq!(
            edram_rgba(TargetFormat::Rg16Float, &texel),
            [1.0, -0.5, 0.0, 0.0]
        );
        let mut out = [0u8; 8];
        resolve_pixel([1.0, 0.5, 2.0, -1.0], 0, true, DEST_16_16_16_16, &mut out);
        assert_eq!(out, [0xFF, 0xFF, 0x00, 0x80, 0xFF, 0xFF, 0x00, 0x00]);
        resolve_pixel([1.5, -2.0, 0.0, 0.0], 0, false, DEST_32_32_FLOAT, &mut out);
        assert_eq!(
            out,
            [1.5f32.to_le_bytes(), (-2.0f32).to_le_bytes()].concat()[..]
        );
    }

    /// Colour formats average the s * s host texels of a guest pixel,
    /// depth point samples the one at s / 2; flat pixels keep their bytes.
    #[test]
    fn decimation_box_averages_colour_and_point_samples_depth() {
        // 2x1 guest pixels at s = 2: host rows of 4 texels.
        let rgba8 = [
            [0u8, 10, 255, 7],
            [255, 10, 255, 7],
            [9, 9, 9, 9],
            [9, 9, 9, 9],
            [0, 11, 0, 7],
            [255, 11, 0, 7],
            [9, 9, 9, 9],
            [9, 9, 9, 9],
        ]
        .concat();
        // (0 + 255 + 0 + 255) / 4 = 127.5 rounds up; (10 + 10 + 11 + 11) / 4
        // = 10.5 too; the second pixel is flat.
        assert_eq!(
            decimate(TargetFormat::Rgba8, &rgba8, 2, 1, 2),
            [128, 11, 128, 7, 9, 9, 9, 9]
        );
        // 10:10:10:2 fields average on their own.
        let p = |r: u32, a: u32| (r | (a << 30)).to_le_bytes();
        let rgb10 = [p(1023, 3), p(0, 3), p(0, 0), p(1, 0)].concat();
        let out = decimate(TargetFormat::Rgb10a2, &rgb10, 1, 1, 2);
        assert_eq!(
            u32::from_le_bytes(out[..].try_into().unwrap()),
            256 | (2 << 30)
        );
        // Floats: f32 mean, halves rounded back; a flat NaN half keeps its
        // payload.
        let f32s: Vec<u8> = [1.0f32, 2.0, 3.0, 4.5]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        assert_eq!(
            decimate(TargetFormat::Float32, &f32s, 1, 1, 2),
            2.625f32.to_le_bytes()
        );
        let halves = |h: [u16; 2]| [h[0].to_le_bytes(), h[1].to_le_bytes()].concat();
        let rg16f = halves([0x3C00, 0x7E01]).repeat(4);
        assert_eq!(
            decimate(TargetFormat::Rg16Float, &rg16f, 1, 1, 2),
            halves([0x3C00, 0x7E01])
        );
        let rg16f = [
            halves([0x3C00, 0]),
            halves([0, 0]),
            halves([0, 0]),
            halves([0, 0]),
        ]
        .concat();
        assert_eq!(
            decimate(TargetFormat::Rg16Float, &rg16f, 1, 1, 2),
            halves([0x3400, 0])
        );
        // 7e3: blended halves outside the EDRAM range count as the EDRAM
        // holds them (31.875, 0; alpha 1) before the mean.
        let h4 = |v: [f32; 4]| v.map(|c| f32_to_half(c).to_le_bytes()).concat();
        let f7e3 = [
            h4([64.0, -4.0, 0.5, 2.0]),
            h4([0.0, 1.0, 0.5, 0.0]),
            h4([0.0, 1.0, 0.5, 0.0]),
            h4([0.0, 1.0, 0.5, 0.0]),
        ]
        .concat();
        assert_eq!(
            decimate(TargetFormat::Float7e3, &f7e3, 1, 1, 2),
            h4([31.875 / 4.0, 0.75, 0.5, 0.25])
        );
        // Snorm: signed mean, rounded to nearest.
        let sn = |v: i16| [v.to_le_bytes(), 0i16.to_le_bytes()].concat();
        let rg16 = [sn(-3), sn(-2), sn(0), sn(0)].concat();
        assert_eq!(decimate(TargetFormat::Rg16Fixed, &rg16, 1, 1, 2), sn(-1));
        // Depth: the texel at (s / 2, s / 2) of each guest pixel, for s 2
        // and 3, whatever the others hold.
        let depth: Vec<u8> = (0u32..16).flat_map(|i| i.to_le_bytes()).collect();
        assert_eq!(
            decimate(TargetFormat::D24S8, &depth, 2, 2, 2),
            [5u32, 7, 13, 15].map(u32::to_le_bytes).concat()
        );
        let depth: Vec<u8> = (0u32..9).flat_map(|i| i.to_le_bytes()).collect();
        assert_eq!(
            decimate(TargetFormat::D24FS8, &depth, 1, 1, 3),
            4u32.to_le_bytes()
        );
        assert!(box_averaged(TargetFormat::Rgba16Fixed) && !box_averaged(TargetFormat::D24FS8));
        // Scale 1 is the texels as they are.
        assert_eq!(decimate(TargetFormat::Rgba8, &rgba8, 4, 2, 1), rgba8);
    }
}
