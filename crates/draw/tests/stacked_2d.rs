//! A stacked texture (2D-or-stacked dimension, stacked bit set) sampled by
//! a plain 2D fetch draws slice 0 of its base, as the CPU decode of slice 0
//! gives it, and decodes and uploads that slice alone: the other slices are
//! never sampled. Stacked textures lay out no mips, so a mip page and level
//! range in the fetch constant change nothing.

mod common;

use common::*;
use xenon_gpu::regs::*;
use xenon_texture::{tile, TextureFetch};

const CLEAR: [u8; 4] = [10, 20, 30, 255];
const PRIM_QUAD_LIST: u32 = 13;
/// A mip page the fetch lists, filled with a colour no slice has.
const MIP: u32 = TEXTURE + 0x2_0000;
const N: u32 = 32;
const SLICES: u32 = 4;

/// Fetch constant of a tiled `N`x`N` stacked texture of `SLICES` slices
/// in `format` at TEXTURE, pitch `pitch` texels, endian none, swizzle
/// RGBA, point filters; with `mips`, mip levels 0 to 2 at MIP.
fn stacked_fetch(format: u32, pitch: u32, mips: bool) -> [u32; 6] {
    let swizzle_rgba = (1 << 3) | (2 << 6) | (3 << 9);
    [
        2 | (2 << 10) | (2 << 13) | ((pitch >> 5) << 22) | (1 << 31), // clamp, tiled
        format | (1 << 10) | TEXTURE,                                 // stacked
        (N - 1) | ((N - 1) << 13) | ((SLICES - 1) << 26),
        swizzle_rgba << 1,
        if mips { 2 << 6 } else { 0 },         // mip_max_level
        if mips { MIP } else { 0 } | (1 << 9), // 2D or stacked
    ]
}

/// Draws slot 1 with a plain 2D fetch over an `N`x`N` quad at (0, 0) and
/// an 8x8 one (LOD 2) at (40, 0); returns the image and the report.
fn draw(
    d: &mut TestDrawer,
    mem: &mut xenon_gpu::SliceMemory,
    fetch: [u32; 6],
) -> (Vec<u8>, xenon_draw::Report) {
    let quad = |x0: f32, q: f32| -> Vec<u32> {
        [
            (0.0, 0.0, 0.0, 0.0),
            (q, 0.0, 1.0, 0.0),
            (q, q, 1.0, 1.0),
            (0.0, q, 0.0, 1.0),
        ]
        .iter()
        .flat_map(|&(x, y, u, v)| [f(x0 + x), f(y), f(0.0), f(u), f(v)])
        .collect()
    };
    mem.write_words(VERTS, &quad(0.0, N as f32));
    mem.write_words(VERTS + 0x100, &quad(40.0, 8.0));
    let mut s = Stream::default();
    s.setup()
        .resolve(mem, W, H, false, Some((rgba(CLEAR), 0)))
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &fetch)
        .vertex_fetch(0, VERTS, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(d, &s, mem);
    assert_eq!(report.draws, 2, "{report:?}");
    assert!(report.warnings.is_empty(), "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    (img, report)
}

/// Checks `img` is slice 0 of `fetch` as the CPU decodes it from `guest`:
/// texel for texel in the `N`x`N` quad, and in the 8x8 quad one of the
/// texels around each sample point (every fourth texel, LOD 2 clamped to
/// the base). Slice 1 differs, so a wrong slice fails.
fn assert_slice0(img: &[u8], fetch: [u32; 6], guest: &[u8]) {
    let f = TextureFetch::decode(fetch);
    assert_eq!(f.depth(), SLICES);
    let slice0 = xenon_texture::decode_base_level(&f, guest).unwrap().rgba8;
    let texel = |x: u32, y: u32| px(&slice0, N, x, y);
    for y in 0..N {
        for x in 0..N {
            let got = px(img, W, x, y);
            assert_eq!(got, texel(x, y), "({x}, {y})");
            assert_ne!(got, [0; 4], "({x}, {y}) is zeros");
        }
    }
    for y in 0..8 {
        for x in 0..8 {
            let got = px(img, W, 40 + x, y);
            let near_sample = (1..=2)
                .flat_map(|j| (1..=2).map(move |i| (4 * x + i, 4 * y + j)))
                .any(|(tx, ty)| got == texel(tx, ty));
            assert!(near_sample, "LOD 2 ({x}, {y}): {got:?}");
        }
    }
    assert_eq!(px(img, W, N, N), CLEAR);
}

/// Writes `SLICES` tiled k_8_8_8_8 slices, 4 KB apart, each texel
/// (x * 8, y * 8, 40 + 60 * slice, 255); returns the guest bytes.
fn rgba8_slices(mem: &mut xenon_gpu::SliceMemory, fetch: [u32; 6]) -> Vec<u8> {
    let len = xenon_texture::bytes_needed(&TextureFetch::decode(fetch)).unwrap();
    for z in 0..SLICES {
        let linear: Vec<u8> = (0..N * N)
            .flat_map(|i| {
                [
                    (i % N * 8) as u8,
                    (i / N * 8) as u8,
                    (40 + 60 * z) as u8,
                    255,
                ]
            })
            .collect();
        let tiled = tile::tile_2d(&linear, N, N, N, 4).unwrap();
        mem.data[(TEXTURE + z * 0x1000) as usize..][..tiled.len()].copy_from_slice(&tiled);
    }
    mem.data[TEXTURE as usize..][..len].to_vec()
}

fn stacked_rgba8(mips: bool) {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    // k_8_8_8_8. Mip levels, if any were laid out, would be magenta.
    let fetch = stacked_fetch(6, N, mips);
    let magenta: Vec<u8> = (0..0x4000).flat_map(|_| [255, 0, 255, 255]).collect();
    mem.data[MIP as usize..][..magenta.len()].copy_from_slice(&magenta);
    let guest = rgba8_slices(&mut mem, fetch);
    let (img, report) = draw(&mut d, &mut mem, fetch);
    assert_slice0(&img, fetch, &guest);
    assert_eq!(px(&img, W, 3, 5), [24, 40, 40, 255]);
    // Slice 0 alone is decoded and uploaded, a one-layer RGBA8 texture.
    let t = &report.timings;
    assert_eq!(t.textures_uploaded, 1, "{report:?}");
    assert_eq!(t.texture_bytes, u64::from(N * N * 4), "{report:?}");
    assert_eq!(
        t.uploads_by_format[0],
        (1, u64::from(N * N * 4)),
        "{report:?}"
    );
}

/// k_8_8_8_8, four slices, no mips.
#[test]
fn stacked_texture_fetched_as_2d_draws_slice_0() {
    stacked_rgba8(false);
}

/// k_8_8_8_8, four slices, with a mip page and levels up to 2: no stacked
/// texture lays out mips, so every LOD samples slice 0's base.
#[test]
fn stacked_texture_with_mips_fetched_as_2d_draws_slice_0() {
    stacked_rgba8(true);
}

/// A stacked DXT1 texture fetched as 2D uploads slice 0 as BC1 blocks
/// (when the adapter has BC textures), drawn as the CPU decodes it.
#[test]
fn stacked_dxt1_fetched_as_2d_uploads_bc_blocks_of_slice_0() {
    let Some(mut d) = drawer() else { return };
    if !d.bc_textures {
        println!("skip: the adapter has no BC textures");
        return;
    }
    let mut mem = memory();
    // Tiled pitch of 32 blocks: 128 texels; slices are 32 * 256 bytes apart.
    let fetch = stacked_fetch(18, 128, false); // k_DXT1
    let f = TextureFetch::decode(fetch);
    let len = xenon_texture::bytes_needed(&f).unwrap();
    let blocks = N / 4;
    for z in 0..SLICES {
        // One solid colour per block (colour 1 black, indices 0): exact in
        // BC1 and on the CPU. Slices differ in blue.
        let linear: Vec<u8> = (0..blocks * blocks)
            .flat_map(|i| {
                let (bx, by) = (i % blocks, i / blocks);
                let c0 = ((bx * 4 + 1) << 11) | ((by * 8 + 1) << 5) | (z * 8 + 3);
                let mut b = (c0 as u16).to_le_bytes().to_vec();
                b.extend([0; 6]);
                b
            })
            .collect();
        let tiled = tile::tile_2d(&linear, blocks, blocks, 32, 8).unwrap();
        mem.data[(TEXTURE + z * 0x2000) as usize..][..tiled.len()].copy_from_slice(&tiled);
    }
    let guest = mem.data[TEXTURE as usize..][..len].to_vec();
    let (img, report) = draw(&mut d, &mut mem, fetch);
    assert_slice0(&img, fetch, &guest);
    let t = &report.timings;
    assert_eq!(t.textures_uploaded, 1, "{report:?}");
    assert_eq!(
        t.uploads_by_format[1],
        (1, u64::from(N * N / 2)),
        "{report:?}"
    );
    assert_eq!(t.texture_bytes, u64::from(N * N / 2), "{report:?}");
}
