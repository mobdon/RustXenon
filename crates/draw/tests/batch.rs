//! Draw batching: draws are recorded into one command buffer and submitted
//! at a resolve or the end of the replay, without changing what they draw.

mod common;

use common::*;
use xenon_draw::RenderTargetKey;
use xenon_gpu::regs::*;
use xenon_texture::{endian, tile};

const PRIM_RECT_LIST: u32 = 8;
const PRIM_QUAD_LIST: u32 = 13;
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

/// Writes a `vs_color` rectangle list rectangle (0,0)-(w,h) in `c` at `addr`.
fn rect(mem: &mut xenon_gpu::SliceMemory, addr: u32, w: f32, h: f32, c: [u8; 4]) {
    mem.write_words(
        addr,
        &color_verts(&[(0.0, 0.0, 0.0, c), (w, 0.0, 0.0, c), (0.0, h, 0.0, c)]),
    );
}

/// Fills the 64x64 8_8_8_8 texture at TEXTURE with green and writes, at
/// VERTS + 0x100, a `vs_uv` quad list quad (32,32)-(64,64) showing its
/// top-left quarter. Returns the texture fetch constant.
fn green_texture_quad(mem: &mut xenon_gpu::SliceMemory) -> [u32; 6] {
    let linear: Vec<u8> = (0..W * H).flat_map(|_| GREEN).collect();
    let mut tiled = tile::tile_2d(&linear, W, H, W, 4).unwrap();
    endian::swap_in_place(&mut tiled, xenon_texture::Endian::K8in32);
    mem.data[TEXTURE as usize..][..tiled.len()].copy_from_slice(&tiled);
    let quad: Vec<u32> = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
        .iter()
        .flat_map(|&(u, v): &(f32, f32)| {
            [
                f(32.0 + u * 32.0),
                f(32.0 + v * 32.0),
                f(0.0),
                f(u / 2.0),
                f(v / 2.0),
            ]
        })
        .collect();
    mem.write_words(VERTS + 0x100, &quad);
    let swizzle_rgba = (1 << 3) | (2 << 6) | (3 << 9);
    [
        2 | (2 << 10) | (2 << 13) | ((W >> 5) << 22) | (1 << 31), // clamp, tiled
        6 | (2 << 6) | TEXTURE,                                   // 8_8_8_8, k8in32
        (W - 1) | ((H - 1) << 13),
        swizzle_rgba << 1, // point filters
        0,
        1 << 9, // 2D
    ]
}

/// Draws to one target, another, then the first again: one submission for
/// the three draws (two render passes), in order.
#[test]
fn draws_until_the_end_share_one_submit() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, wf, wf, GREEN);
    rect(&mut mem, VERTS + 96, 32.0, 32.0, BLUE);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .regs(RB_COLOR_INFO, &[256])
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .regs(RB_COLOR_INFO, &[0])
        .vertex_fetch(0, VERTS + 96, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert_eq!(report.timings.submits, 1, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 10, 10), BLUE);
    assert_eq!(px(&img, W, 40, 40), RED);
    let other = RenderTargetKey {
        base_tiles: 256,
        ..COLOR_KEY
    };
    let img = d.read_render_target(other, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), GREEN);
}

/// A resolve submits the draws before it: its copy sees them and its clear
/// lands under the draws after it.
#[test]
fn resolve_sees_batched_draws() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, BLUE);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve(&mut mem, W, H, true, Some((rgba(GREEN), 0)))
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 1), "{report:?}");
    let t = &report.timings;
    assert_eq!(t.submits_by_site.iter().sum::<u32>(), t.submits, "{t:?}");
    // The copy and clears go into the batch with the draws.
    assert_eq!(t.submits_by_site[..3], [0, 0, 0], "{t:?}");
    // The resolve ends the first draw's pass; its clears share a pass on
    // the colour and depth targets, which the draw after them (no depth)
    // joins.
    assert_eq!(t.render_passes, 2, "{t:?}");
    assert!(t.queue <= t.submit, "{t:?}");
    let copy = detiled(&mem, DEST, W, H, W, 4);
    assert_eq!(px(&copy, W, 40, 40), RED);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 10, 10), BLUE);
    assert_eq!(px(&img, W, 40, 40), GREEN);
}

/// Each batch pass ends once and counts why: the resolve ends the first
/// draw pass, the clears the resolve's compute pass, the replay's flush
/// the clears' pass, which the draw after them (to fewer targets) joins.
#[test]
fn pass_ends_count_why_each_draw_pass_ended() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, BLUE);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve(&mut mem, W, H, true, Some((rgba(GREEN), 0)))
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    let t = &report.timings;
    let end = |name: &str| {
        let i = xenon_draw::PASS_END_NAMES.iter().position(|n| *n == name);
        t.pass_ends[i.expect("a pass end name")]
    };
    let passes = t.render_passes + t.compute_passes;
    assert_eq!(t.pass_ends.iter().sum::<u32>(), passes, "{t:?}");
    assert_eq!(
        (end("resolve"), end("clear"), end("key"), end("flush")),
        (1, 1, 0, 1),
        "{t:?}"
    );
    assert_eq!(t.compute_passes, 1, "{t:?}");
    // The colour and the depth clear share one.
    assert_eq!(t.clear_passes, 1, "{t:?}");
}

/// A resolve's colour clear of part of the target joins the open draw pass:
/// the draws before it stay under it and those after it land on top, all
/// in one render pass.
#[test]
fn clear_inside_open_pass_keeps_draws_before_and_after() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 16.0, 16.0, BLUE);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve_with(
            &mut mem,
            (32, 32),
            COPY_NULL | CLEAR_COLOR,
            (DEST, W | (H << 16), dest_info(6, 0, false)),
            [0, rgba(GREEN), 0],
        )
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 1), "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    let t = &report.timings;
    assert_eq!((t.render_passes, t.clear_passes), (1, 0), "{t:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), BLUE);
    assert_eq!(px(&img, W, 24, 24), GREEN);
    assert_eq!(px(&img, W, 40, 40), RED);
    assert_eq!(px(&img, W, 8, 40), RED);
}

/// A resolve's colour and depth clears share one pass on both targets,
/// which the depth-tested draws after them continue: they see the cleared
/// depth (0, so z 0.1 fails LESS where the first draw's 0.25 would pass)
/// and stencil (5, where a stencil-equal draw then shows), on `depth_info`.
fn clears_share_one_pass(depth_info: u32) {
    const PRIM_TRI_LIST: u32 = 4;
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let tri = |x1: f32, y1: f32, z: f32, c| [(0.0, 0.0, z, c), (x1, 0.0, z, c), (0.0, y1, z, c)];
    let verts: Vec<_> = [
        tri(128.0, 128.0, 0.25, RED),
        tri(128.0, 128.0, 0.1, BLUE),
        tri(128.0, 16.0, 0.9, WHITE),
    ]
    .concat();
    mem.write_words(VERTS, &color_verts(&verts));
    // RB_DEPTHCONTROL: bit 0 stencil test, 1 z test, 2 z write, the z
    // function from bit 4 (1 LESS, 7 ALWAYS), the stencil one from bit 8
    // (2 EQUAL).
    let always_write = 2 | 4 | (7 << 4);
    let depth_less = 2 | (1 << 4);
    let stencil_equal = 1 | (2 << 8);
    // RB_DEPTH_INFO bit 16 is kD24FS8, whose stencil the host may not keep.
    let stencil = d.float_stencil() || depth_info & (1 << 16) == 0;
    let mut s = Stream::default();
    s.setup()
        .regs(RB_DEPTH_INFO, &[depth_info])
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .regs(RB_DEPTHCONTROL, &[always_write])
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_TRI_LIST, 3)
        .resolve(&mut mem, W, H, true, Some((rgba(GREEN), 5)))
        .regs(RB_DEPTHCONTROL, &[depth_less])
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_TRI_LIST, 3);
    if stencil {
        s.regs(RB_STENCILREFMASK, &[5 | (0xFF << 8) | (0xFF << 16)])
            .regs(RB_DEPTHCONTROL, &[stencil_equal])
            .vertex_fetch(0, VERTS + 96, 12)
            .draw_auto(PRIM_TRI_LIST, 3);
    }
    let report = run(&mut d, &s, &mut mem);
    assert!(report.unsupported.is_empty(), "{report:?}");
    let t = &report.timings;
    // The first draw's pass, then the clears' pass the later draws join.
    assert_eq!((t.render_passes, t.clear_passes), (2, 1), "{t:?}");
    assert_eq!(px(&detiled(&mem, DEST, W, H, W, 4), W, 40, 40), RED);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), GREEN);
    if stencil {
        assert_eq!(px(&img, W, 4, 4), WHITE);
    }
}

#[test]
fn colour_and_depth_clears_share_one_pass_d24s8() {
    clears_share_one_pass(DEPTH_BASE);
}

#[test]
fn colour_and_depth_clears_share_one_pass_d24fs8() {
    clears_share_one_pass(DEPTH_BASE | (1 << 16));
}

/// Draws to (colour, depth), depth only, colour only, then (colour, depth)
/// again; then a depth resolve. Returns the colour target, the resolved
/// depth words and the render passes of a second replay.
fn superset_draws(superset: bool) -> Option<(Vec<u8>, Vec<u8>, u32, String)> {
    const PRIM_TRI_LIST: u32 = 4;
    let mut d = drawer()?;
    d.superset_passes = superset;
    let mut mem = memory();
    let tri = |x1: f32, y1: f32, z: f32, c| [(0.0, 0.0, z, c), (x1, 0.0, z, c), (0.0, y1, z, c)];
    let verts: Vec<_> = [
        tri(128.0, 128.0, 0.5, RED),
        tri(64.0, 64.0, 0.3, RED),
        tri(128.0, 32.0, 0.9, BLUE),
        tri(128.0, 128.0, 0.4, GREEN),
    ]
    .concat();
    mem.write_words(VERTS, &color_verts(&verts));
    let always_write = 2 | 4 | (7 << 4);
    let less = 2 | (1 << 4);
    let mut s = Stream::default();
    s.setup()
        .regs(RB_DEPTH_INFO, &[DEPTH_BASE])
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .regs(RB_DEPTHCONTROL, &[always_write])
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_TRI_LIST, 3)
        .regs(RB_COLOR_MASK, &[0])
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_TRI_LIST, 3)
        .regs(RB_COLOR_MASK, &[0xF])
        .regs(RB_DEPTHCONTROL, &[0])
        .vertex_fetch(0, VERTS + 96, 12)
        .draw_auto(PRIM_TRI_LIST, 3)
        .regs(RB_DEPTHCONTROL, &[less])
        .vertex_fetch(0, VERTS + 144, 12)
        .draw_auto(PRIM_TRI_LIST, 3)
        .regs(RB_DEPTHCONTROL, &[0])
        .resolve_with(
            &mut mem,
            (W, H),
            4 | COPY_RAW,
            (DEST, W | (H << 16), dest_info(6, 0, false)),
            [0; 3],
        );
    let first = run(&mut d, &s, &mut mem);
    assert_eq!(first.draws, 4, "{first:?}");
    assert!(first.unsupported.is_empty(), "{first:?}");
    let again = run(&mut d, &s, &mut mem);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    let words = mem.data[DEST as usize..][..(W * H * 4) as usize].to_vec();
    Some((img, words, again.timings.render_passes, d.memory_line()))
}

/// Draws to fewer targets than the open pass are recorded in it, through
/// pipelines that leave the other targets alone: the same colour and depth
/// as a pass per change of targets, in one render pass instead of four.
/// Both pipelines widened are counted: the depth-only draw's (a colour slot
/// left unwritten) and the colour-only draw's (a depth left untested).
#[test]
fn draws_join_a_pass_on_more_targets() {
    let Some((img, words, passes, memory)) = superset_draws(true) else {
        return;
    };
    let (want_img, want_words, apart, own_memory) = superset_draws(false).expect("a drawer");
    assert_eq!((passes, apart), (1, 4));
    assert!(memory.contains(" 2 widened,"), "{memory}");
    assert!(own_memory.contains(" 0 widened,"), "{own_memory}");
    assert_eq!(img, want_img);
    assert_eq!(words, want_words);
    // Blue on top where no later draw passed the depth test (z 0.3 left).
    assert_eq!(px(&img, W, 8, 8), BLUE);
    assert_eq!(px(&img, W, 8, 48), RED);
    assert_eq!(px(&img, W, 48, 48), GREEN);
}

/// A texture read again after a resolve rewrote its guest memory shows the
/// new texels: the per-replay texture lookup memo is dropped at resolves
/// that write its bytes.
#[test]
fn resolve_into_a_texture_is_sampled_by_later_draws() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    let fetch = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &fetch)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4);
    // The target (red, the quad green) becomes the texture.
    s.resolve_with(
        &mut mem,
        (W, H),
        COPY_CONVERT,
        (TEXTURE, W | (H << 16), dest_info(6, 0, false)),
        [0; 3],
    )
    .vertex_fetch(0, VERTS + 0x100, 20)
    .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (3, 1), "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 10, 10), RED);
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// A resolve to memory that no texture of the replay reads keeps their
/// lookups: the texture is read and hashed once for the draws on both
/// sides of it, and both draw it.
#[test]
fn resolve_elsewhere_keeps_the_texture_lookup() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let fetch = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &fetch)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .resolve(&mut mem, W, H, true, Some((rgba(BLUE), 0)))
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 1), "{report:?}");
    assert_eq!(
        report.timings.hashed_bytes,
        u64::from(W * H * 4),
        "{report:?}"
    );
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    // The resolve cleared to blue; the second draw drew green over it.
    assert_eq!(px(&img, W, 10, 10), BLUE);
    assert_eq!(px(&img, W, 40, 40), GREEN);
    let resolved = detiled(&mem, DEST, W, H, W, 4);
    assert_eq!(px(&resolved, W, 40, 40), GREEN);
}

/// A MEM_WRITE over a texture's guest memory between two draws with the
/// same fetch constant shows the new texels: the memo is dropped there too.
#[test]
fn mem_write_into_a_texture_is_sampled_by_later_draws() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let fetch = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &fetch)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4);
    s.0.extend(red_texture_mem_write());
    s.draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 2, "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// A MEM_WRITE packet storing the texture at TEXTURE in red, as the words
/// MEM_WRITE (endian 0) stores.
fn red_texture_mem_write() -> Vec<u32> {
    let linear: Vec<u8> = (0..W * H).flat_map(|_| RED).collect();
    let mut tiled = tile::tile_2d(&linear, W, H, W, 4).unwrap();
    endian::swap_in_place(&mut tiled, xenon_texture::Endian::K8in32);
    let mut packet = vec![TEXTURE];
    packet.extend(
        tiled
            .chunks(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap())),
    );
    xenon_gpu::pm4::build::type3(xenon_gpu::pm4::PM4_MEM_WRITE, &packet)
}

/// The last draw's texture set binds again only in its own replay: the
/// first draw of the next replay looks its set up (marking its textures
/// used in that replay), and only the draw after it binds the set without
/// a lookup.
#[test]
fn last_texture_set_does_not_bind_across_replays() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let fetch = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &fetch)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .draw_auto(PRIM_QUAD_LIST, 4);
    for _ in 0..2 {
        let report = run(&mut d, &s, &mut mem);
        assert_eq!(report.draws, 2, "{report:?}");
        assert_eq!(report.timings.texture_sets_repeated, 1, "{report:?}");
    }
}

/// A draw with the last draw's texture set binds it without a lookup, but
/// not once a guest write has invalidated it: that draw samples the new
/// texels.
#[test]
fn last_texture_set_binds_again_until_a_write() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let fetch = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &fetch)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .draw_auto(PRIM_QUAD_LIST, 4);
    s.0.extend(red_texture_mem_write());
    s.draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    // Only the second draw: the third's set lost its kept flag.
    assert_eq!(report.timings.texture_sets_repeated, 1, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// A guest write over one texture drops only the texture sets that use it:
/// a draw of another texture binds its set again, a draw of the written
/// one looks it up anew and samples the new texels.
#[test]
fn a_guest_write_drops_only_the_sets_of_its_texture() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let green = green_texture_quad(&mut mem);
    // A second texture, red, 64 KiB further on.
    let other = TEXTURE + 0x1_0000;
    let linear: Vec<u8> = (0..W * H).flat_map(|_| RED).collect();
    let mut tiled = tile::tile_2d(&linear, W, H, W, 4).unwrap();
    endian::swap_in_place(&mut tiled, xenon_texture::Endian::K8in32);
    mem.data[other as usize..][..tiled.len()].copy_from_slice(&tiled);
    let mut red = green;
    red[1] = (red[1] & 0xFFF) | other;
    // One black texel word over the red texture's first block.
    let packet = [other, 0];
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .vertex_fetch(0, VERTS + 0x100, 20)
        .regs(SHADER_CONSTANT_FETCH + 6, &green)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .regs(SHADER_CONSTANT_FETCH + 6, &red)
        .draw_auto(PRIM_QUAD_LIST, 4);
    s.0.extend(xenon_gpu::pm4::build::type3(
        xenon_gpu::pm4::PM4_MEM_WRITE,
        &packet,
    ));
    s.regs(SHADER_CONSTANT_FETCH + 6, &green)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    // The green set survives the write over the red texture.
    assert_eq!(report.timings.texture_sets_reused, 1, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), GREEN);

    // The red set does not: its texture is looked up and drawn anew.
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .vertex_fetch(0, VERTS + 0x100, 20)
        .regs(SHADER_CONSTANT_FETCH + 6, &red)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.timings.texture_sets_reused, 0, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// With guest writes listed, a texture set stays kept across replays that
/// write none of its textures, and is freed at the end of the replay whose
/// listed write drops its texture.
#[test]
fn a_texture_set_is_freed_after_a_write_over_its_texture() {
    let Some(mut d) = drawer() else { return };
    let (cmds, mem) = one_textured_draw();
    let mut w = Watched {
        mem,
        written: Some(vec![]),
    };
    assert_eq!(sets(&mut d, &mut w, &cmds), "1");
    // Nothing written: kept.
    assert_eq!(sets(&mut d, &mut w, &[]), "1");
    // A write elsewhere keeps it too.
    let far = u64::from(TEXTURE) + 0x8_0000;
    w.written = Some(vec![(far, far + 8)]);
    assert_eq!(sets(&mut d, &mut w, &[]), "1");
    // A write over the texture frees it.
    let at = u64::from(TEXTURE);
    w.written = Some(vec![(at, at + 8)]);
    assert_eq!(sets(&mut d, &mut w, &[]), "0");
}

/// Without a list of writes every replay starts a new texture memo epoch,
/// so the sets of the replay before are freed.
#[test]
fn a_texture_set_is_freed_by_the_next_unwatched_replay() {
    let Some(mut d) = drawer() else { return };
    let (cmds, mut mem) = one_textured_draw();
    assert_eq!(sets(&mut d, &mut mem, &cmds), "1");
    assert_eq!(sets(&mut d, &mut mem, &[]), "0");
}

/// A textured quad's commands, and the memory they read.
fn one_textured_draw() -> (Vec<xenon_gpu::Command>, xenon_gpu::SliceMemory) {
    let mut mem = memory();
    let green = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .vertex_fetch(0, VERTS + 0x100, 20)
        .regs(SHADER_CONSTANT_FETCH + 6, &green)
        .draw_auto(PRIM_QUAD_LIST, 4);
    (commands(&s, &mut mem), mem)
}

/// Replays `cmds` and returns the texture set count of the memory line.
fn sets(
    d: &mut xenon_draw::Drawer,
    mem: &mut dyn xenon_draw::GuestMemory,
    cmds: &[xenon_gpu::Command],
) -> String {
    d.replay(cmds, mem).unwrap();
    let m = d.memory_line();
    let n = m
        .split(", texture sets ")
        .nth(1)
        .expect("texture sets listed");
    n.split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .to_string()
}

/// More draw data than the 16 MiB upload arena holds submits the batch
/// part-way and reuses the arena; the draws still land in order.
#[test]
fn a_full_upload_arena_submits_and_continues() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, wf, wf, GREEN);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color_all_consts())
        .shader(true, &ps_interp_all_consts());
    // Both stages read a float constant by a dynamic index, so a draw after
    // a write to a stage's constants stages all 256 of it. Only the vertex
    // ones are written each draw: the arena fills on a draw that binds the
    // pixel constants staged before, which are then staged again. 3601
    // draws of about 6 KiB need two arena fills.
    s.regs(SHADER_CONSTANT_FLOAT + 1024, &[1]);
    for i in 0..3601 {
        s.regs(SHADER_CONSTANT_FLOAT, &[i])
            .vertex_fetch(0, VERTS + 48 * (i % 2), 12)
            .draw_auto(PRIM_RECT_LIST, 3);
    }
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3601, "{report:?}");
    assert_eq!(report.timings.submits, 2, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// Draws whose vertex window lies in one staged in the same batch bind
/// that one (from its base) instead of staging the bytes again.
#[test]
fn vertex_window_in_a_staged_one_is_reused() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, GREEN);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 24)
        // Both rectangles, so the window holds the second one's vertices.
        .draw_auto(PRIM_RECT_LIST, 6)
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert_eq!(report.timings.windows_reused, 2, "{report:?}");
    assert_eq!(report.timings.reused_bytes, 96, "{report:?}");
    // Only the first window is read from guest memory.
    assert_eq!(report.timings.guest_bytes, 96, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), GREEN);
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// A MEM_WRITE into a staged window between two draws makes the second
/// read the new vertices.
#[test]
fn mem_write_into_a_staged_window_reads_it_again() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, RED);
    let green = color_verts(&[
        (0.0, 0.0, 0.0, GREEN),
        (32.0, 0.0, 0.0, GREEN),
        (0.0, 32.0, 0.0, GREEN),
    ]);
    let mut write = vec![VERTS | 2]; // k8in32
    write.extend(green);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    s.0.extend(xenon_gpu::pm4::build::type3(
        xenon_gpu::pm4::PM4_MEM_WRITE,
        &write,
    ));
    s.draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 2, "{report:?}");
    assert_eq!(report.timings.windows_reused, 0, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), GREEN);
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// A resolve into a staged window between two draws makes the second draw
/// stage it again and read the resolved bytes: all its vertices are the
/// clear colour's word, so it draws nothing over the cleared target.
#[test]
fn resolve_into_a_staged_window_reads_it_again() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, DEST, W as f32, H as f32, RED);
    let clear = [10, 20, 30, 255];
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, DEST, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve(&mut mem, W, H, false, Some((rgba(clear), 0)))
        .resolve(&mut mem, W, H, true, None)
        .vertex_fetch(0, DEST, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 2, "{report:?}");
    assert_eq!(report.timings.windows_reused, 0, "{report:?}");
    assert!(report.timings.submits >= 2, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), clear);
    assert_eq!(px(&img, W, 40, 40), clear);
}

/// A window staged before a resolve elsewhere is bound again after it: the
/// resolve submits the batch, but the arena keeps the window.
#[test]
fn vertex_window_is_reused_across_a_resolve() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, GREEN);
    let clear = [10, 20, 30, 255];
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 24)
        // Both rectangles, so the window holds the second draw's vertices.
        .draw_auto(PRIM_RECT_LIST, 6)
        .resolve(&mut mem, W, H, true, Some((rgba(clear), 0)))
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 1), "{report:?}");
    assert_eq!(report.timings.windows_reused, 1, "{report:?}");
    assert_eq!(report.timings.guest_bytes, 96, "{report:?}");
    let copy = detiled(&mem, DEST, W, H, W, 4);
    assert_eq!(px(&copy, W, 40, 40), RED);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), GREEN);
    assert_eq!(px(&img, W, 40, 40), clear);
}

/// A staged window that starts before a resolve destination and runs into
/// it is read again after the resolve: the draw from the destination sees
/// the resolved words (one point, drawing nothing), not the old red
/// rectangle there.
#[test]
fn vertex_window_over_a_resolve_destination_reads_it_again() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, DEST - 48, 32.0, 32.0, GREEN);
    rect(&mut mem, DEST, W as f32, H as f32, RED);
    let clear = [10, 20, 30, 255];
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, DEST - 48, 24)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve(&mut mem, W, H, false, Some((rgba(clear), 0)))
        .resolve(&mut mem, W, H, true, None)
        .vertex_fetch(0, DEST, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 2), "{report:?}");
    assert_eq!(report.timings.windows_reused, 0, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), clear);
    assert_eq!(px(&img, W, 40, 40), clear);
}

/// Without write-back, a draw whose vertices a resolve just wrote copies
/// them from the kept resolve on the GPU: no write-back and no wait, guest
/// memory keeps its old red rectangle, and the draw sees the resolved words
/// (one point, drawing nothing), not that rectangle.
#[test]
fn vertex_window_from_a_kept_resolve_takes_no_write_back() {
    let Some(mut d) = drawer() else { return };
    d.skip_resolve_writeback = true;
    let mut mem = memory();
    rect(&mut mem, DEST, W as f32, H as f32, RED);
    let old = mem.data[DEST as usize..][..48].to_vec();
    let clear = [10, 20, 30, 255];
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .resolve(&mut mem, W, H, false, Some((rgba(clear), 0)))
        .resolve(&mut mem, W, H, true, None)
        .vertex_fetch(0, DEST, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (1, 2), "{report:?}");
    let t = &report.timings;
    assert_eq!((t.writebacks, t.kept_windows), (0, 1), "{report:?}");
    assert_eq!(mem.data[DEST as usize..][..48], old[..]);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), clear);
}

/// A draw with the same constants as the one before it in the batch binds
/// that block again; one whose pixel constant changed stages its own, and
/// each draw shows its own colour.
#[test]
fn equal_constants_are_staged_once_per_batch() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, RED);
    let c = |v: [u8; 4]| v.map(|x| f(f32::from(x) / 255.0));
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_const())
        .vertex_fetch(0, VERTS, 24)
        .regs(SHADER_CONSTANT_FLOAT + 256 * 4, &c(GREEN))
        .draw_auto(PRIM_RECT_LIST, 3)
        .draw_auto(PRIM_RECT_LIST, 3)
        .regs(SHADER_CONSTANT_FLOAT + 256 * 4, &c(BLUE))
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert_eq!(report.timings.consts_reused, 1, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), BLUE);
    assert_eq!(px(&img, W, 40, 40), GREEN);
}

/// Constants registers written again with the words they held leave the
/// block bound again; a changed bool constant stages a new one.
#[test]
fn rewritten_constants_bind_the_block_while_their_words_stay() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, RED);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 24)
        .draw_auto(PRIM_RECT_LIST, 3)
        .vertex_fetch(0, VERTS, 24)
        .regs(SHADER_CONSTANT_BOOL, &[0])
        .draw_auto(PRIM_RECT_LIST, 3)
        .regs(SHADER_CONSTANT_BOOL, &[1])
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert_eq!(report.timings.consts_reused, 1, "{report:?}");
}

/// A pixel float constant written again with its words keeps the draws
/// after it on that colour; a changed word gives the next draw its own.
#[test]
fn rewritten_float_constants_draw_their_words() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, RED);
    rect(&mut mem, VERTS + 96, 16.0, 16.0, RED);
    let c = |v: [u8; 4]| v.map(|x| f(f32::from(x) / 255.0));
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_const())
        .vertex_fetch(0, VERTS, 24)
        .regs(SHADER_CONSTANT_FLOAT + 256 * 4, &c(GREEN))
        .draw_auto(PRIM_RECT_LIST, 3)
        .regs(SHADER_CONSTANT_FLOAT + 256 * 4, &c(GREEN))
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        // The second write lands after a first changed the words.
        .regs(SHADER_CONSTANT_FLOAT + 256 * 4, &c(RED))
        .regs(SHADER_CONSTANT_FLOAT + 256 * 4, &c(BLUE))
        .vertex_fetch(0, VERTS + 96, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), BLUE);
    assert_eq!(px(&img, W, 24, 24), GREEN);
    assert_eq!(px(&img, W, 40, 40), GREEN);
}

/// A pixel constant the player set shows in every draw with its shader,
/// whatever the registers hold, and in no other shader's draws: the draws
/// before and after one read the same constant and keep the game's value.
#[test]
fn a_set_pixel_constant_reaches_its_shader_only() {
    use xenon_shader::asm::*;
    use xenon_shader::ucode::*;
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, BLUE);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, BLUE);
    rect(&mut mem, VERTS + 96, 16.0, 16.0, BLUE);
    // Reads c0 alone, as `ps_const` does, so both stage the same block;
    // green is the same colour with x and z swapped.
    let ps_other = assemble(
        &[exec(0, 1, true)],
        &[export(0, AluSrc::constant(0, swz("zyxw")))],
    );
    d.ps_constants = vec![(
        xenon_draw::program_hash(&ps_const()),
        0,
        [1.0, 0.0, 0.0, 1.0],
    )];
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_const())
        .vertex_fetch(0, VERTS, 24)
        .regs(
            SHADER_CONSTANT_FLOAT + 256 * 4,
            &GREEN.map(|x| f(f32::from(x) / 255.0)),
        )
        .draw_auto(PRIM_RECT_LIST, 3)
        .shader(true, &ps_other)
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .shader(true, &ps_const())
        .vertex_fetch(0, VERTS + 96, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), RED, "the shader named, first draw");
    assert_eq!(px(&img, W, 24, 24), GREEN, "another shader, same constant");
    assert_eq!(px(&img, W, 8, 8), RED, "the shader named again");
}

/// Draws in one batch that sample the same texture share one texture bind
/// group; one that samples another texture gets its own.
#[test]
fn texture_bind_groups_follow_the_textures() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let green = green_texture_quad(&mut mem);
    // The same texture in red, one texture further on.
    let red_base = TEXTURE + W * H * 4;
    let linear: Vec<u8> = (0..W * H).flat_map(|_| RED).collect();
    let mut tiled = tile::tile_2d(&linear, W, H, W, 4).unwrap();
    endian::swap_in_place(&mut tiled, xenon_texture::Endian::K8in32);
    mem.data[red_base as usize..][..tiled.len()].copy_from_slice(&tiled);
    let mut red = green;
    red[1] = 6 | (2 << 6) | red_base;
    // Quads (0,0)-(32,32) and (0,32)-(32,64), after the one at (32,32).
    for (i, y) in [0.0, 32.0].into_iter().enumerate() {
        let quad: Vec<u32> = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
            .iter()
            .flat_map(|&(u, v): &(f32, f32)| {
                [f(u * 32.0), f(y + v * 32.0), f(0.0), f(u / 2.0), f(v / 2.0)]
            })
            .collect();
        mem.write_words(VERTS + 0x200 + 0x100 * i as u32, &quad);
    }
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &green)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .regs(SHADER_CONSTANT_FETCH + 6, &red)
        .vertex_fetch(0, VERTS + 0x200, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .regs(SHADER_CONSTANT_FETCH + 6, &green)
        .vertex_fetch(0, VERTS + 0x300, 20)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 3, "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    // The texture set (its fetch constants) found again binds its group
    // without the textures being looked up.
    let t = &report.timings;
    assert_eq!(
        (t.texture_sets_reused, t.texture_groups_reused),
        (1, 0),
        "{report:?}"
    );
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), GREEN);
    assert_eq!(px(&img, W, 8, 8), RED);
    assert_eq!(px(&img, W, 8, 40), GREEN);
}

/// Draws whose arena slices have the same sizes share one group 0 bind
/// group at their own offsets, and none outlives the arena: after a draw
/// grows it, a draw of the old sizes binds the new one.
#[test]
fn arena_bind_groups_bind_each_draws_data() {
    let Some(mut d) = drawer() else { return };
    let mut mem = xenon_gpu::SliceMemory {
        base: 0,
        data: vec![0; 20 << 20],
    };
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, GREEN);
    rect(&mut mem, VERTS + 96, 8.0, 8.0, RED);
    rect(&mut mem, VERTS + 144, 16.0, 16.0, BLUE);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        // A 17 MiB window: more than the 16 MiB arena, which is replaced.
        .vertex_fetch(0, VERTS + 144, (17 << 20) / 4)
        .draw_auto(PRIM_RECT_LIST, 3)
        // Not in the large window, so not bound from it.
        .vertex_fetch(0, VERTS + 96, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 4, "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 4, 4), RED);
    assert_eq!(px(&img, W, 12, 12), BLUE);
    assert_eq!(px(&img, W, 24, 24), GREEN);
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// A draw whose vertex window is not in guest memory is skipped, with the
/// window in the report, and the draws staged around it still land.
#[test]
fn unreadable_vertex_window_skips_only_its_draw() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    rect(&mut mem, VERTS, W as f32, H as f32, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, GREEN);
    let outside = mem.data.len() as u32;
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .vertex_fetch(0, outside, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!(report.draws, 2, "{report:?}");
    let why = format!(
        "vertex data at 0x{outside:08X}..0x{:08X} not readable",
        outside + 48
    );
    assert!(
        report.unsupported.iter().any(|u| u.contains(&why)),
        "{report:?}"
    );
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 8, 8), GREEN);
    assert_eq!(px(&img, W, 40, 40), RED);
}

/// Resolve clears are recorded into the next batch instead of submitted on
/// their own: after the copy that reads the target, before the draws after
/// them, and seen by the next resolve's copy.
#[test]
fn resolve_clears_join_the_next_batch() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, BLUE);
    let dest2 = DEST + 0x4000;
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        // Copies red, then clears colour to green and depth.
        .resolve(&mut mem, W, H, true, Some((rgba(GREEN), 0)))
        // Copies the cleared target, clears nothing.
        .resolve_with(
            &mut mem,
            (W, H),
            COPY_RAW,
            (dest2, W | (H << 16), dest_info(6, 0, false)),
            [0; 3],
        )
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 2), "{report:?}");
    let copy = detiled(&mem, DEST, W, H, W, 4);
    assert_eq!(px(&copy, W, 40, 40), RED);
    let copy = detiled(&mem, dest2, W, H, W, 4);
    assert_eq!(px(&copy, W, 8, 8), GREEN);
    assert_eq!(px(&copy, W, 40, 40), GREEN);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 10, 10), BLUE);
    assert_eq!(px(&img, W, 40, 40), GREEN);
    // The copies and clears are recorded in the batch, and the second
    // destination, touching the first, joins its kept buffer on the GPU:
    // a flush and a write-back, where a submit per copy and a flush before
    // each made 7, and a write-back before the merge 4.
    let t = &report.timings;
    assert_eq!(t.submits_by_site, [0, 0, 0, 2], "{t:?}");
    assert_eq!(t.submits, 2, "{t:?}");
}

/// A 64bpp resolve copy (16_16_16_16 destination) runs on the GPU: no
/// readback of its own, so no resolve submit.
#[test]
fn resolve_to_64bpp_takes_no_readback() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve_with(
            &mut mem,
            (W, H),
            COPY_RAW,
            (DEST, W | (H << 16), dest_info(26, 0, false)),
            [0; 3],
        );
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (1, 1), "{report:?}");
    let t = &report.timings;
    assert_eq!(t.submits_by_site.iter().sum::<u32>(), t.submits, "{t:?}");
    assert_eq!(t.submits_by_site[0], 0, "{t:?}");
}

/// A texture bind group outlives the replay: the next replay drawing the
/// same texture binds it again, and draws the same.
#[test]
fn texture_bind_group_is_reused_by_the_next_replay() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let green = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &green)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let first = run(&mut d, &s, &mut mem);
    assert_eq!(first.timings.texture_groups_reused, 0, "{first:?}");
    let second = run(&mut d, &s, &mut mem);
    assert_eq!(second.draws, 1, "{second:?}");
    assert!(second.unsupported.is_empty(), "{second:?}");
    assert_eq!(second.timings.texture_groups_reused, 1, "{second:?}");
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), GREEN);
}

/// A texture bind group outlives the batch: draws on either side of a
/// resolve that sample the same texture share it.
#[test]
fn texture_bind_group_is_reused_across_a_resolve() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let green = green_texture_quad(&mut mem);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_texture(1))
        .regs(SHADER_CONSTANT_FETCH + 6, &green)
        .vertex_fetch(0, VERTS + 0x100, 20)
        .draw_auto(PRIM_QUAD_LIST, 4)
        .resolve(&mut mem, W, H, true, None)
        .draw_auto(PRIM_QUAD_LIST, 4);
    let report = run(&mut d, &s, &mut mem);
    assert_eq!((report.draws, report.resolves), (2, 1), "{report:?}");
    assert!(report.unsupported.is_empty(), "{report:?}");
    // The texture set (its fetch constants) found again binds its group
    // without the textures being looked up.
    let t = &report.timings;
    assert_eq!(
        (t.texture_sets_reused, t.texture_groups_reused),
        (1, 0),
        "{report:?}"
    );
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 40, 40), GREEN);
}

#[test]
fn gpu_timestamps_time_each_batch_pass() {
    // Not requested unless asked for.
    if std::env::var_os("XENON_GPU_TIMESTAMPS").is_none() {
        let Some(mut plain) = drawer() else { return };
        assert!(!plain.enable_gpu_timestamps());
    }
    let Some(mut d) = drawer_with_gpu_timestamps() else {
        return;
    };
    if !d.enable_gpu_timestamps() {
        eprintln!("skipped: no timestamp queries on this device");
        return;
    }
    let mut mem = memory();
    let wf = W as f32;
    rect(&mut mem, VERTS, wf, wf, RED);
    rect(&mut mem, VERTS + 48, 32.0, 32.0, BLUE);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_color())
        .shader(true, &ps_interp())
        .vertex_fetch(0, VERTS, 12)
        .draw_auto(PRIM_RECT_LIST, 3)
        .resolve(&mut mem, W, H, true, Some((rgba(GREEN), 0)))
        .vertex_fetch(0, VERTS + 48, 12)
        .draw_auto(PRIM_RECT_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    let t = &report.timings;
    eprintln!("{:?} over {} passes", t.gpu_passes, t.passes_timed);
    // The first draw's pass, the resolve's compute pass, and the clears'
    // pass the second draw joins.
    assert!(t.passes_timed >= 3, "{t:?}");
    assert!(
        t.gpu_passes[xenon_draw::TIMED_DRAWS] > std::time::Duration::ZERO,
        "{t:?}"
    );
    // Timing changes nothing drawn.
    let copy = detiled(&mem, DEST, W, H, W, 4);
    assert_eq!(px(&copy, W, 40, 40), RED);
    let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
    assert_eq!(px(&img, W, 10, 10), BLUE);
    assert_eq!(px(&img, W, 40, 40), GREEN);
    // A second replay reads only its own passes.
    let again = run(&mut d, &s, &mut mem).timings;
    assert_eq!(again.passes_timed, t.passes_timed, "{again:?}");
}
