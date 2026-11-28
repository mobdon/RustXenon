//! The two forms of group 0 draw the same pixels: the record, bound once a
//! pass, and the per-draw dynamic offsets it replaces (`XENON_G0=dynamic`).
//! The whole suite also runs under either form; these compare them byte
//! for byte on draws that mix what each form reads differently.

mod common;

use common::*;
use xenon_draw::{Drawer, Report};
use xenon_gpu::regs::*;
use xenon_shader::Group0;

const PRIM_TRIANGLE_LIST: u32 = 4;
const PRIM_RECT_LIST: u32 = 8;
const CLEAR: [u8; 4] = [10, 20, 30, 255];

/// A `size` square at (`x`, `y`) of `vs_color` vertices at `addr`: a
/// rectangle list's three corners, or a triangle list's two triangles.
fn square(mem: &mut xenon_gpu::SliceMemory, addr: u32, (x, y): (f32, f32), size: f32, rect: bool) {
    let c = [200, 100, 50, 255];
    let (a, b, d) = ((x, y), (x + size, y), (x, y + size));
    let e = (x + size, y + size);
    let mut v = vec![a, b, d];
    if !rect {
        v.extend([b, e, d]);
    }
    let v: Vec<_> = v.into_iter().map(|(x, y)| (x, y, 0.0, c)).collect();
    mem.write_words(addr, &color_verts(&v));
}

/// Draws `scene` with a drawer of each form and returns their reports,
/// after checking the targets match byte for byte; None without an
/// adapter, or on one that falls back to the dynamic form (comparing it
/// with itself would test nothing).
fn both(scene: impl Fn(&mut Drawer, &mut xenon_gpu::SliceMemory) -> Report) -> Option<[Report; 2]> {
    let mut out = Vec::new();
    for dynamic in [false, true] {
        let mut d = if dynamic {
            drawer_with_dynamic_group0()?
        } else {
            drawer()?
        };
        if !dynamic && d.group0_form() != Group0::Record {
            eprintln!("skipped: this adapter has no record form of group 0");
            return None;
        }
        assert!(!dynamic || d.group0_form() == Group0::Dynamic);
        let mut mem = memory();
        let report = scene(&mut d, &mut mem);
        assert!(report.unsupported.is_empty(), "{report:?}");
        let img = d.read_render_target(COLOR_KEY, 0, 0, W, H).unwrap();
        out.push((report, img));
    }
    let (b, a) = (out.pop().unwrap(), out.pop().unwrap());
    assert!(a.1 == b.1, "the forms drew different pixels");
    Some([a.0, b.0])
}

/// Rectangle lists and indexed triangle lists in one pass, each draw with
/// its own window, pixel constant and shaders (one of each stage reading
/// float constants by a dynamic index): every part sits at another address
/// a draw, so the record form binds group 0 once and the dynamic form for
/// every draw.
#[test]
fn mixed_draws_in_one_pass_match() {
    let draws = 8;
    let Some([record, dynamic]) = both(|d, mem| {
        let mut s = Stream::default();
        s.setup().resolve(mem, W, H, false, Some((rgba(CLEAR), 0)));
        for i in 0..draws {
            let rect = i % 2 == 0;
            let at = VERTS + 0x100 * i;
            let xy = ((i % 4) as f32 * 16.0, (i / 4) as f32 * 16.0);
            square(mem, at, xy, 12.0, rect);
            let (vs, ps) = match i % 4 {
                0 => (vs_color(), ps_interp()),
                1 => (vs_color_all_consts(), ps_const()),
                2 => (vs_color(), ps_interp_all_consts()),
                _ => (vs_color_all_consts(), ps_const_n(7)),
            };
            let shade = f32::from(i as u8) / 8.0;
            s.shader(false, &vs)
                .shader(true, &ps)
                .regs(
                    SHADER_CONSTANT_FLOAT + 256 * 4,
                    &[f(shade), f(0.5), f(1.0 - shade), f(1.0)],
                )
                .regs(
                    SHADER_CONSTANT_FLOAT + 263 * 4,
                    &[f(0.25), f(shade), f(0.75), f(1.0)],
                )
                .vertex_fetch(0, at, if rect { 12 } else { 24 });
            if rect {
                s.draw_auto(PRIM_RECT_LIST, 3);
            } else {
                s.draw_auto(PRIM_TRIANGLE_LIST, 6);
            }
        }
        run(d, &s, mem)
    }) else {
        return;
    };
    assert_eq!(record.draws, draws, "{record:?}");
    assert_eq!(record.timings.group0_binds, 1, "{record:?}");
    assert_eq!(dynamic.timings.group0_binds, draws, "{dynamic:?}");
}

/// A draw after a resolve clear (another pipeline and group in the pass)
/// binds group 0 again, in both forms.
#[test]
fn draws_across_passes_match() {
    let Some([record, dynamic]) = both(|d, mem| {
        square(mem, VERTS, (0.0, 0.0), 40.0, true);
        square(mem, VERTS + 0x100, (24.0, 24.0), 40.0, true);
        let mut s = Stream::default();
        s.setup()
            .resolve(mem, W, H, false, Some((rgba(CLEAR), 0)))
            .shader(false, &vs_color())
            .shader(true, &ps_interp())
            .vertex_fetch(0, VERTS, 12)
            .draw_auto(PRIM_RECT_LIST, 3)
            .resolve(mem, W, H, false, Some((rgba(CLEAR), 0)))
            .vertex_fetch(0, VERTS + 0x100, 12)
            .draw_auto(PRIM_RECT_LIST, 3);
        run(d, &s, mem)
    }) else {
        return;
    };
    assert_eq!((record.draws, dynamic.draws), (2, 2));
    assert_eq!(record.timings.group0_binds, 2, "{record:?}");
}
