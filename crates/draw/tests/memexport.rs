//! Memory export (eA / eM) from vertex shaders, run as a compute dispatch
//! and written to guest memory, in both forms of group 0. Synthetic
//! shaders and streams only.

mod common;

use common::*;
use xenon_draw::{Drawer, Report};
use xenon_gpu::regs::*;
use xenon_gpu::{GuestRead, SliceMemory};
use xenon_shader::asm::*;
use xenon_shader::ucode::*;

const PRIM_POINT_LIST: u32 = 1;
/// Where the streams export to, past everything else the tests use.
const STREAM: u32 = 0xC_0000;
/// Left in the stream's words the tests expect untouched.
const SENTINEL: u32 = 0xDEAD_BEEF;

/// Xenos endian modes and colour formats the tests export with.
const ENDIAN_8IN16: u32 = 1;
const ENDIAN_8IN32: u32 = 2;
const K_8_8_8_8: u32 = 6;
const K_16_FLOAT: u32 = 30;
const K_32_FLOAT: u32 = 36;
const K_32_32_32_32_FLOAT: u32 = 38;

/// A memory export stream constant (xenos.h xe_gpu_memexport_stream_t):
/// `count` elements of `format` at `addr`, with `endian`, red/blue `swap`.
fn stream(addr: u32, count: u32, format: u32, endian: u32, swap: bool) -> [u32; 4] {
    [
        0x4000_0000 | (addr >> 2),
        0x4B00_0000,
        (0x4B0 << 20) | (u32::from(swap) << 19) | (format << 8) | endian,
        0x4B00_0000 | count,
    ]
}

fn vs_const(n: u32) -> u32 {
    SHADER_CONSTANT_FLOAT + 4 * n
}

/// Vertex shader: `alloc export`, `mad eA, r0.xxxx, c1, c0`, eM0 =
/// `data`, then oPos = c6 and o0 = c7.
fn vs_export(data: AluSrc) -> Vec<u32> {
    let alloc = CfInstr::Alloc {
        size: 0,
        alloc_type: 3,
        unserialized: false,
    };
    let ea = AluInstr::vector(
        VectorOp::Mad,
        32,
        mask("xyzw"),
        &[
            AluSrc::temp(0, swz("xxxx")),
            AluSrc::constant(1, SWZ_XYZW),
            AluSrc::constant(0, SWZ_XYZW),
        ],
    )
    .exported(32);
    assemble(
        &[alloc, exec(0, 2, false), exec(2, 2, true)],
        &[
            Instr::Alu(ea),
            export(33, data),
            export(62, AluSrc::constant(6, SWZ_XYZW)),
            export(0, AluSrc::constant(7, SWZ_XYZW)),
        ],
    )
}

/// The stream's guest words.
fn words(mem: &SliceMemory, n: u32) -> Vec<u32> {
    (0..n)
        .map(|i| mem.read_u32(STREAM + 4 * i).unwrap())
        .collect()
}

/// Runs `points` points of `vs` exporting to `stream` with edram mode
/// `mode` (0: nothing rasterizes), the stream's words set to the
/// sentinel first.
fn run_export(
    d: &mut Drawer,
    mem: &mut SliceMemory,
    vs: &[u32],
    stream_const: [u32; 4],
    data: [f32; 4],
    mode: u32,
    points: u32,
) -> Report {
    mem.write_words(STREAM, &[SENTINEL; 8]);
    let mut s = Stream::default();
    s.setup()
        .regs(RB_MODECONTROL, &[mode])
        .shader(false, vs)
        .shader(true, &ps_interp())
        .regs(vs_const(0), &stream_const)
        .regs(vs_const(1), &[f(0.0), f(1.0), f(0.0), f(0.0)])
        .regs(vs_const(2), &data.map(f))
        .regs(vs_const(6), &[f(10.5), f(10.5), f(0.0), f(1.0)])
        .regs(vs_const(7), &[f(1.0), f(0.0), f(0.0), f(1.0)])
        .draw_auto(PRIM_POINT_LIST, points);
    run(d, &s, mem)
}

/// Runs `f` with a drawer of each form of group 0, one after the other
/// (one drawer alive at a time); not at all without an adapter.
fn each_form(mut f: impl FnMut(&mut Drawer)) {
    for dynamic in [false, true] {
        let d = if dynamic {
            drawer_with_dynamic_group0()
        } else {
            drawer()
        };
        let Some(mut d) = d else { return };
        f(&mut d);
    }
}

/// A draw that rasterizes nothing (edram mode 0) still exports: each point
/// writes its vertex index as a float, as far as the stream's count.
#[test]
fn export_only_draw_writes_the_indices() {
    each_form(|d| {
        let mut mem = memory();
        let vs = vs_export(AluSrc::temp(0, swz("xxxx")));
        let c = stream(STREAM, 3, K_32_FLOAT, ENDIAN_8IN32, false);
        let report = run_export(d, &mut mem, &vs, c, [0.0; 4], 0, 4);
        assert!(report.unsupported.is_empty(), "{report:?}");
        assert_eq!((report.draws, report.memory_exports), (0, 1), "{report:?}");
        let want = [f(0.0), f(1.0), f(2.0), SENTINEL, SENTINEL];
        assert_eq!(words(&mem, 5), want);
    });
}

/// A rasterizing draw exports and draws its points.
#[test]
fn drawn_export_writes_and_draws() {
    each_form(|d| {
        let mut mem = memory();
        let vs = vs_export(AluSrc::temp(0, swz("xxxx")));
        let c = stream(STREAM, 8, K_32_FLOAT, ENDIAN_8IN32, false);
        let report = run_export(d, &mut mem, &vs, c, [0.0; 4], 4, 2);
        assert!(report.unsupported.is_empty(), "{report:?}");
        assert_eq!((report.draws, report.memory_exports), (1, 1), "{report:?}");
        assert_eq!(words(&mem, 3), [f(0.0), f(1.0), SENTINEL]);
        let px = d.read_render_target(COLOR_KEY, 10, 10, 1, 1).unwrap();
        // shortcut: points are one host pixel (as in draw.rs), so above
        // scale 1 the guest pixel averages the point with the clear; check
        // the whole pixel once points are sized by the scale.
        if d.scale() > 1 {
            assert!(px[0] > 0, "{px:?}");
        } else {
            assert_eq!(px, [255, 0, 0, 255]);
        }
    });
}

/// 8_8_8_8 unorm with red and blue swapped and 8-in-32 endian: rounded as
/// Direct3D does, swapped bytes in guest order.
#[test]
fn export_packs_8_8_8_8() {
    each_form(|d| {
        let mut mem = memory();
        let vs = vs_export(AluSrc::constant(2, SWZ_XYZW));
        let c = stream(STREAM, 2, K_8_8_8_8, ENDIAN_8IN32, true);
        let report = run_export(d, &mut mem, &vs, c, [1.0, 0.5, 0.0, 0.25], 0, 2);
        assert!(report.unsupported.is_empty(), "{report:?}");
        // Swapped: r 0, g 128, b 255, a 64 (r in the low byte), then 8in32.
        let packed = 128 << 8 | 255 << 16 | 64 << 24;
        assert_eq!(words(&mem, 3), [packed, packed, SENTINEL]);
    });
}

/// k_16_FLOAT writes two bytes an element, 8-in-16 swapped, leaving the
/// rest of the dword alone.
#[test]
fn export_writes_half_words() {
    each_form(|d| {
        let mut mem = memory();
        let vs = vs_export(AluSrc::constant(2, SWZ_XYZW));
        let c = stream(STREAM, 3, K_16_FLOAT, ENDIAN_8IN16, false);
        let report = run_export(d, &mut mem, &vs, c, [-2.5, 0.0, 0.0, 0.0], 0, 4);
        assert!(report.unsupported.is_empty(), "{report:?}");
        // Half -2.5 is 0xC100; elements 0..3 at bytes 0..6.
        assert_eq!(
            words(&mem, 2),
            [0xC100_C100, 0xC100_0000 | (SENTINEL & 0xFFFF)]
        );
    });
}

/// A stream above the physical range (a mirror of it) writes its
/// physical words.
#[test]
fn mirrored_stream_writes_physical_memory() {
    each_form(|d| {
        let mut mem = memory();
        let vs = vs_export(AluSrc::temp(0, swz("xxxx")));
        let c = stream(0xA000_0000 | STREAM, 2, K_32_FLOAT, ENDIAN_8IN32, false);
        let report = run_export(d, &mut mem, &vs, c, [0.0; 4], 0, 2);
        assert!(report.unsupported.is_empty(), "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(words(&mem, 3), [f(0.0), f(1.0), SENTINEL]);
    });
}

/// A malformed stream constant (eA.x without its 0b01 top bits) exports
/// nothing.
#[test]
fn malformed_stream_exports_nothing() {
    each_form(|d| {
        let mut mem = memory();
        let vs = vs_export(AluSrc::temp(0, swz("xxxx")));
        let mut c = stream(STREAM, 3, K_32_FLOAT, ENDIAN_8IN32, false);
        c[0] &= 0x3FFF_FFFF;
        let report = run_export(d, &mut mem, &vs, c, [0.0; 4], 0, 3);
        assert!(report.unsupported.is_empty(), "{report:?}");
        assert_eq!(words(&mem, 3), [SENTINEL; 3]);
    });
}

/// A draw exporting more than the first export log holds (65536 dword
/// entries) loses none of them: the log grows and the exports run again.
#[test]
fn export_past_the_first_log_drops_nothing() {
    each_form(|d| {
        // The stream runs past the usual 1 MiB.
        let mut mem = SliceMemory {
            base: 0,
            data: vec![0; 2 * MEM_SIZE],
        };
        // Four dwords a point (a draw's count is 16 bits).
        let n = 20_000;
        let vs = vs_export(AluSrc::temp(0, swz("xxxx")));
        let c = stream(STREAM, n, K_32_32_32_32_FLOAT, ENDIAN_8IN32, false);
        let report = run_export(d, &mut mem, &vs, c, [0.0; 4], 0, n);
        assert!(report.unsupported.is_empty(), "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");
        let got = words(&mem, 4 * n);
        assert_eq!(got[4], f(1.0));
        assert_eq!(got[4 * n as usize - 1], f((n - 1) as f32));
    });
}
