//! Texture instructions that sample nothing, drawn: getWeights. Synthetic
//! shaders and streams only.

mod common;

use common::*;
use xenon_gpu::regs::*;
use xenon_shader::asm::*;
use xenon_shader::ucode::*;

const PRIM_TRI_LIST: u32 = 4;
/// The fetch constant the weights read: past vertex fetch constant 0's.
const SLOT: u32 = 5;
/// Its guest texture size.
const TEX_W: u32 = 4;
const TEX_H: u32 = 8;

/// Pixel shader: oC0 = getWeights of texture slot `SLOT` at interpolator
/// 0's xy.
fn ps_weights() -> Vec<u32> {
    let mut tf = TextureFetch::fetch_2d(1, 0, SLOT);
    tf.op = TextureOp::GetWeights;
    assemble(
        &[exec(0, 2, true)],
        &[
            Instr::Fetch(FetchInstr::Texture(tf)),
            export(0, AluSrc::temp(1, SWZ_XYZW)),
        ],
    )
}

/// getWeights at (7/16, 13/32) of a 4x8 texture: the coordinates in texels
/// (1.75, 3.25) less half a texel, fractional part (0.25, 0.75); z and w
/// are 0. No texture is bound for it.
#[test]
fn get_weights_draws_the_texel_fraction() {
    let Some(mut d) = drawer() else { return };
    let mut mem = memory();
    let (u, v) = (7.0 / 16.0, 13.0 / 32.0);
    let vert = |x: f32, y: f32| [f(x), f(y), f(0.0), f(u), f(v)];
    let verts: Vec<u32> = [vert(0.0, 0.0), vert(64.0, 0.0), vert(0.0, 64.0)].concat();
    mem.write_words(VERTS, &verts);
    // A 2D texture fetch constant: type 2, size (dword 2), dimension 2D.
    let size = (TEX_W - 1) | ((TEX_H - 1) << 13);
    let mut s = Stream::default();
    s.setup()
        .shader(false, &vs_uv())
        .shader(true, &ps_weights())
        .regs(
            SHADER_CONSTANT_FETCH + 6 * SLOT,
            &[2, 0, size, 0, 0, 1 << 9],
        )
        .vertex_fetch(0, VERTS, 15)
        .draw_auto(PRIM_TRI_LIST, 3);
    let report = run(&mut d, &s, &mut mem);
    assert!(report.unsupported.is_empty(), "{report:?}");
    assert_eq!(report.draws, 1, "{report:?}");
    let px = d.read_render_target(COLOR_KEY, 4, 4, 1, 1).unwrap();
    let want = [64, 191, 0, 0];
    assert!(
        px.iter().zip(want).all(|(&p, w)| p.abs_diff(w) <= 1),
        "{px:?}, want {want:?}"
    );
}
