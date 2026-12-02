// ALU, control-flow and fetch semantics ported from Xenia
// src/xenia/gpu/spirv_shader_translator.cc, spirv_shader_translator_alu.cc,
// spirv_shader_translator_fetch.cc, shader_translator.cc and
// shader_interpreter.cc (BSD 3-Clause, see CREDITS.md), cross-checked with
// XenosRecomp shader_recompiler.cpp (MIT), whose pc-switch layout for
// non-structured control flow this follows. Pixel parameter generation
// follows Xenia's PsParamGen in spirv_shader_translator.cc and
// dxbc_shader_translator.cc, with the register layout documented at
// SQ_CONTEXT_MISC::param_gen_pos in registers.h.

//! Microcode to WGSL translation. See the crate docs for the binding contract.

use crate::ucode::*;
use std::fmt::{self, Write as _};

/// Which programmable stage a program is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderStage {
    Vertex,
    Pixel,
}

/// Pixel parameter generation (SQ_PROGRAM_CNTL.param_gen): the pixel
/// program finds the pixel's parameters in interpolator `register` instead
/// of a vertex shader output.
///
/// - |x|, |y|: the pixel position in render target pixels, rounded down
///   (0, 1, 2, ..., no half-pixel offset), as the Direct3D 9 VPOS; above
///   a drawing scale of 1, each host pixel's own position in guest pixels
///   (0, 0.5, 1, ... at 2x; see `param_gen_wgsl`).
/// - sign of x: set for a back-facing polygon.
/// - sign of y: set for a point.
/// - z: -0.0 for a line, else 0.0; w: 0.0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ParamGen {
    /// SQ_CONTEXT_MISC.param_gen_pos; 16 and above write nothing.
    pub register: u32,
    pub primitive: ParamGenPrimitive,
}

/// The primitive class the sign bits of [`ParamGen`] report (Xenia's
/// IsPrimitivePolygonal and IsPrimitiveLine).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ParamGenPrimitive {
    /// Triangles, quads and fans: the facing goes into the sign of x.
    Polygon,
    Line,
    Point,
    /// Rectangle lists: no flag set.
    Other,
}

/// Translation failure. Nothing is ever silently mistranslated: anything not
/// handled is reported here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The words are not a well-formed program.
    Malformed(String),
    /// A well-formed feature this translator does not handle yet.
    Unsupported(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Malformed(m) => write!(f, "malformed shader: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported shader feature: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Self {
        Error::Malformed(e.0)
    }
}

/// What a translated program uses, for building pipelines and bind groups.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShaderInfo {
    /// Bit n: texture fetch slot n is sampled (bindings 2n and 2n+1 of
    /// group 1 are declared).
    pub textures_used: u32,
    /// Bit n: slot n is fetched as 3D or stacked (a subset of
    /// [`Self::textures_used`]). Binding 2n is then a `texture_2d_array` (a
    /// stacked texture's slices) and binding [`TEXTURE_3D_BINDING`] + n a
    /// `texture_3d`; the fetch constant's dimension picks the one sampled,
    /// so the drawer binds zeros as the other.
    pub textures_3d_or_stacked: u32,
    /// Bit n: slot n is fetched as a cube (a subset of
    /// [`Self::textures_used`], none of [`Self::textures_3d_or_stacked`]).
    /// Binding 2n is then a `texture_cube` of the six faces.
    pub textures_cube: u32,
    /// Entry n: the mag, min, mip and aniso filter fields of slot n's
    /// fetches when they override the fetch constant's (3, 3, 3 and 7 keep
    /// its value); `None` when they all keep it. The drawer's sampler
    /// applies them.
    pub texture_filters: [Option<[u8; 4]>; 32],
    /// Bit n: fetches of slot n give different filter fields; the first
    /// fetch's are in [`Self::texture_filters`].
    pub texture_filter_conflicts: u32,
    /// Bit n: some fetch of slot n picks its LOD itself (a fixed or register
    /// LOD, or register gradients) instead of the hardware-computed one.
    pub texture_explicit_lod: u32,
    /// Bit n: some fetch of slot n adds a non-zero instruction LOD bias.
    pub texture_lod_bias: u32,
    /// Vertex stage: bit i means `@location(i)` is an output.
    pub interpolators_written: u16,
    /// Pixel stage: bit i means `@location(i)` is an input (copied to r<i>).
    /// A superset: every r0..r15 the program reads anywhere.
    pub interpolators_read: u16,
    /// Pixel stage: bit i means `@location(i)` colour output is declared.
    pub colour_targets_written: u8,
    /// Pixel stage: the program exports oDepth, so `PsOut` has a
    /// `@builtin(frag_depth) depth` member (oDepth.x clamped to [0, 1]).
    pub writes_depth: bool,
    /// Vertex stage: the program exports a position.
    pub writes_position: bool,
    /// Lowest and highest float constant read with an absolute index, in the
    /// stage's own numbering (0..=255; add [`PIXEL_FLOAT_CONST_BASE`] for the
    /// pixel stage's float constant registers).
    pub float_consts_used: Option<(u32, u32)>,
    /// Bit `i` of word `i / 64`: float constant `i` (the stage's own
    /// numbering) is read with an absolute index.
    pub float_consts_mask: [u64; 4],
    /// Some float constant is read relative to a0 or aL, so any of the
    /// stage's 256 may be read.
    pub float_consts_dynamic: bool,
    /// The program reads guest memory (binding 0 is declared).
    pub uses_vertex_fetch: bool,
    /// Bit n: vertex fetch constant n (0..=95) is read.
    pub vertex_fetch_consts: u128,
    /// Where the vertex fetches read, one entry per fetch constant, stride
    /// and index kind, so the drawer can upload only those words.
    pub vertex_fetch_reach: Vec<VertexFetchReach>,
    /// The program writes the point size / edge flag / kill-vertex export,
    /// which is dropped.
    pub point_size_export_ignored: bool,
    /// Vertex stage: the program exports to memory (eA / eM0..4). A module
    /// from [`translate`] drops those exports; the one from
    /// [`translate_memory_export`] performs them.
    pub memory_export: bool,
    /// The pixel program can discard.
    pub kills: bool,
}

impl ShaderInfo {
    /// The float constants the stage's `fc` binding holds, in ascending
    /// order, as a mask like [`Self::float_consts_mask`]: those read with
    /// an absolute index, or all 256 when any is read by a dynamic one.
    /// `None`: the stage reads none and declares no `fc`.
    pub fn float_consts_bound(&self) -> Option<[u64; 4]> {
        match (self.float_consts_dynamic, self.float_consts_mask) {
            (true, _) => Some([u64::MAX; 4]),
            (false, [0, 0, 0, 0]) => None,
            (false, mask) => Some(mask),
        }
    }
}

/// The guest words some vertex fetches of one fetch constant read: words
/// `[first, end)` past the constant's dword address plus `index * stride`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexFetchReach {
    pub fetch_const: u32,
    /// Words per index; 0 means every invocation reads the same words.
    pub stride: u32,
    /// The index is the vertex index the vertex shader starts with in r0.x
    /// (so within the draw's index range), or unused (stride 0). False: the
    /// fetches may read anywhere in the constant's buffer.
    pub bounded: bool,
    pub first: i32,
    pub end: i32,
}

/// Output of [`translate`].
#[derive(Clone, Debug)]
pub struct Translated {
    pub wgsl: String,
    pub info: ShaderInfo,
}

/// `@group(0)` binding of the vertex stage's float constants.
pub const VERTEX_FLOAT_CONSTS_BINDING: u32 = 4;
/// `@group(0)` binding of the pixel stage's float constants.
pub const PIXEL_FLOAT_CONSTS_BINDING: u32 = 5;
/// `@group(1)` binding of slot n's `texture_3d` is this plus n, for the
/// slots in [`ShaderInfo::textures_3d_or_stacked`]: past the 64 bindings of
/// the 32 slots' textures and samplers.
pub const TEXTURE_3D_BINDING: u32 = 64;

/// A fetch instruction's filter field that takes the fetch constant's.
const FILTER_FROM_FETCH_CONSTANT: u32 = 3;
/// `TextureFilter` linear.
const FILTER_LINEAR: u32 = 1;

/// How a module reads its draw's data in `@group(0)` (see the crate docs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Group0 {
    /// Each part (window, constants, float constants) at its own binding,
    /// which the drawer sets at dynamic offsets for every draw.
    #[default]
    Dynamic,
    /// Two read-only views of the whole draw arena, bound once: the draw's
    /// record, found by instance index, says where its parts are.
    Record,
}

/// Quad of a draw record (in [`Group0::Record`]) where its two quads of
/// part addresses begin; the drawer's epilogue comes before them.
pub const RECORD_ADDRESS_QUAD: u32 = 3;

/// Inter-stage location of the record's quad, passed flat from the vertex
/// to the pixel stage in [`Group0::Record`]: above the 16 interpolators.
pub const RECORD_LOCATION: u32 = 16;

/// The vertex entry point's first line in [`Group0::Dynamic`].
pub const DYNAMIC_VS_ENTRY: &str =
    "@vertex\nfn vs_main(@builtin(vertex_index) vertex_index: u32) -> VsOut {\n";

/// The vertex entry point's first lines in [`Group0::Record`]: the record's
/// quad is the instance index.
pub const RECORD_VS_ENTRY: &str = "@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, @builtin(instance_index) xe_instance: u32) -> VsOut {
    xe_rec_load(xe_instance);
";

/// Quad of `Consts` (see the crate docs) where each member begins, so
/// [`Group0::Record`] reads it from the arena as quads.
const BOOL_CONSTS_QUAD: u32 = 48;
const LOOP_CONSTS_QUAD: u32 = 50;
const SCALARS_QUAD: u32 = 58;
const VF_REBASE_QUAD: u32 = 59;

/// Number of the first pixel-shader float constant among the 512 float
/// constant registers (the vertex shader's come first).
/// The console's D3D runtime sets SQ_VS_CONST to base 0 and SQ_PS_CONST to
/// base 256, 256 constants each (Xenia asserts this split).
pub const PIXEL_FLOAT_CONST_BASE: u32 = 256;

/// The `PsOut` member and the store of a pixel shader that exports oDepth
/// ([`ShaderInfo::writes_depth`]); a pipeline without a depth attachment
/// must drop both lines.
pub const DEPTH_MEMBER: &str = "    @builtin(frag_depth) depth: f32,\n";
pub const DEPTH_STORE: &str = "    out.depth = clamp(o_depth.x, 0.0, 1.0);\n";

/// Control-flow steps a single invocation of a program that can run away
/// (see [`watchdog_steps`]) may take before it is cut short, and the fewest
/// any program gets.
///
/// Why this value: a runaway backward jump runs every pixel of a draw to the
/// limit, and Windows resets the GPU when one submission runs over 2 s. A
/// step is one control-flow instruction, and an exec in it can run several
/// ALU and fetch instructions. At 65536 one runaway full-screen pass at
/// 1280x720 was about 6e10 steps; at 4096 it is about 3.8e9 at drawing
/// scale 1 and 1.5e10 at scale 2, just under a 2^34 (1.7e10) budget. These
/// figures are for one pass only: several runaway draws in one submission
/// can still pass 2 s.
pub const WATCHDOG_STEPS: u32 = 4096;

/// Export register eA, the memory export address (stream constant plus
/// element index).
const EXPORT_ADDRESS: u32 = 32;
/// Export registers eM0..eM4, the memory export data.
const EXPORT_DATA_FIRST: u32 = 33;
const EXPORT_DATA_LAST: u32 = 37;
/// The `alloc` type of `alloc export` (Xenia ucode.h AllocType::kMemory).
const ALLOC_MEMORY: u32 = 3;

/// Entry point of a [`translate_memory_export`] module.
pub const MEMEXPORT_ENTRY: &str = "cs_main";
/// Invocations per workgroup of a [`translate_memory_export`] module.
pub const MEMEXPORT_WORKGROUP: u32 = 64;
/// Words before the first entry of the memory export log: word 0 counts
/// the entries the shader made (atomically; those past the capacity are
/// dropped, so a count above it means some were lost), word 1 is the
/// draw's index count, word 2 the quad of its record ([`Group0::Record`];
/// unused otherwise) and word 3 the log's capacity in entries. The drawer
/// writes words 1..4 and zeroes word 0 before the dispatch.
pub const MEMEXPORT_HEADER_WORDS: u32 = 4;
/// Words per log entry: the guest physical byte address of a dword (a
/// multiple of 4), the value whose little-endian bytes are the guest's,
/// and the mask of the value's bits written (narrower formats write part
/// of a dword).
pub const MEMEXPORT_ENTRY_WORDS: u32 = 3;

/// Most passes of one loop: the loop count is 8 bits.
const MAX_LOOP_PASSES: u64 = 255;

/// Depth of the translated loop stack and of the call stack.
const MAX_NESTING: u32 = 4;

/// The step limit of one program. A program that can run away (one with a
/// jump back, or loops that do not nest cleanly: see `can_run_away`) gets
/// [`WATCHDOG_STEPS`], or its length if longer, so a runaway is cut early;
/// its loops are cut there too, even when they would end. Any other program
/// gets an upper bound on the steps it can take, never less than
/// [`WATCHDOG_STEPS`]: it always ends before that bound, so the limit never
/// cuts it.
///
/// Why this bound: without a backward jump each call frame walks its
/// instructions forward once per pass of the loops around it. Loops nest at
/// most [`MAX_NESTING`] deep with at most [`MAX_LOOP_PASSES`] passes, and
/// calls nest at most [`MAX_NESTING`] deep, so a frame tree has at most
/// (calls + 1)^4 frames. A call can re-enter a loop from inside it, so with
/// calls every loop level is counted. The bound passes u32::MAX for two
/// loops and a call; that is why a program that can run away gets the
/// floor instead of it.
pub fn watchdog_steps(cf: &[CfInstr]) -> u32 {
    if can_run_away(cf) {
        return u32::try_from(cf.len())
            .unwrap_or(u32::MAX)
            .max(WATCHDOG_STEPS);
    }
    let loops = cf
        .iter()
        .filter(|c| matches!(c, CfInstr::LoopStart { .. }))
        .count() as u32;
    let calls = cf
        .iter()
        .filter(|c| matches!(c, CfInstr::CondCall { .. }))
        .count() as u64;
    let loop_levels = if calls == 0 {
        loops
    } else {
        loops.saturating_mul(MAX_NESTING)
    }
    .min(MAX_NESTING);
    let bound = (cf.len() as u64)
        .saturating_mul(MAX_LOOP_PASSES.pow(loop_levels))
        .saturating_mul((calls + 1).saturating_pow(MAX_NESTING));
    u32::try_from(bound).unwrap_or(u32::MAX).max(WATCHDOG_STEPS)
}

/// Whether `cf` can take steps without end, as the translation runs it.
///
/// Why these shapes: only a backward move of `pc` repeats steps. A call
/// returns to the instruction after it and nests at most [`MAX_NESTING`]
/// deep, and a loop's end jumps back at most [`MAX_LOOP_PASSES`] times per
/// count its start pushed. So a program runs away only through a jump, or
/// a loop's skip, to itself or earlier, or through a loop start reached
/// again and again with a fresh count. The second needs loops that do not
/// nest cleanly in program order (an end without a start, or one that
/// jumps outside its own body), or a jump, call or return across a body's
/// edge that skips a push or leaves a count where an enclosing loop, or a
/// caller's loop, counts it down instead of its own. Breaking out of an
/// outermost loop is safe unless a call sits in a loop body: then nothing
/// counts the left count down again.
fn can_run_away(cf: &[CfInstr]) -> bool {
    // Loop bodies: the instructions after a LoopStart up to its LoopEnd.
    let mut bodies: Vec<(usize, usize)> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    for (k, c) in cf.iter().enumerate() {
        match *c {
            CfInstr::CondJmp { address, .. } | CfInstr::LoopStart { address, .. }
                if address as usize <= k =>
            {
                return true;
            }
            CfInstr::LoopStart { .. } => open.push(k),
            CfInstr::LoopEnd { address, .. } => {
                let Some(start) = open.pop() else {
                    return true;
                };
                if address as usize <= start || address as usize > k {
                    return true;
                }
                bodies.push((start, k));
            }
            _ => {}
        }
    }
    if !open.is_empty() {
        return true;
    }
    let holds = |b: (usize, usize), k: usize| b.0 < k && k <= b.1;
    // The innermost body holding instruction `k`, if any.
    let body = |k: usize| {
        (bodies.iter().copied())
            .filter(|&b| holds(b, k))
            .min_by_key(|b| b.1 - b.0)
    };
    // A call in a loop body can run a subroutine's loop again and again.
    let looped_calls = (cf.iter().enumerate())
        .any(|(k, c)| matches!(c, CfInstr::CondCall { .. }) && body(k).is_some());
    let nested = |b: (usize, usize)| bodies.iter().any(|&o| o != b && o.0 < b.0 && b.1 <= o.1);
    // A move from `k` to `to` that enters a body from outside it, or leaves
    // a body whose count something then counts down.
    let crosses = |k: usize, to: usize| {
        let (from, into) = (body(k), body(to));
        from != into
            && (into.is_some_and(|b| !holds(b, k))
                || from.is_some_and(|b| looped_calls || nested(b)))
    };
    cf.iter().enumerate().any(|(k, c)| match *c {
        CfInstr::CondJmp { address, .. } => crosses(k, address as usize),
        // A skip to its own LoopEnd (some programs skip there) runs that end
        // without a push: it counts down the loop around it, which ends.
        CfInstr::LoopStart { address, .. } => {
            let own_end = bodies.iter().find(|b| b.0 == k).map(|b| b.1);
            own_end != Some(address as usize) && crosses(k, address as usize)
        }
        CfInstr::LoopEnd { address, .. } => body(address as usize) != body(k),
        // A subroutine starts outside every loop body, and returns outside
        // them too: a return from inside one leaves its count on the stack.
        CfInstr::CondCall { address, .. } => body(address as usize).is_some(),
        CfInstr::Return => body(k).is_some(),
        _ => false,
    })
}

/// Number of temporary registers addressable by a program (6-bit fields).
pub const TEMP_REGISTERS: u32 = 64;

const FLT_MAX: &str = "3.40282346638528859812e+38f";

const PRELUDE: &str = "struct Consts {
    fetch: array<vec4<u32>, 48>,
    bool_consts: array<vec4<u32>, 2>,
    loop_consts: array<vec4<u32>, 8>,
    window_base: u32,
    vertex_base: u32,
    alpha_ref: f32,
    alpha_to_mask: u32,
    vf_rebase: array<vec4<i32>, 24>,
}

var<private> r: array<vec4<f32>, 64>;
var<private> a0: i32;
var<private> p0: bool;
var<private> ps: f32;
var<private> loop_depth: u32;
var<private> loop_count: array<u32, 4>;
var<private> loop_al: array<i32, 4>;
var<private> call_depth: u32;
var<private> call_ret: array<u32, 4>;
var<private> vf_addr: i32;
// Register LOD and gradients set by setTexLOD / setGradientH / setGradientV.
var<private> tf_lod: f32;
var<private> tf_grad_h: vec3<f32>;
var<private> tf_grad_v: vec3<f32>;

// aL of the innermost loop, clamped to the sequencer's range.
fn al() -> i32 {
    if (loop_depth == 0u) {
        return 0;
    }
    return clamp(loop_al[loop_depth - 1u], -256, 256);
}

// Shader Model 3 multiply: 0 * anything (even inf or NaN) is 0.
fn mulz(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(a * b, vec4<f32>(0.0), min(abs(a), abs(b)) == vec4<f32>(0.0));
}

fn mulzs(a: f32, b: f32) -> f32 {
    return select(a * b, 0.0, min(abs(a), abs(b)) == 0.0);
}

// Max and min keep the first operand unless the comparison fails, like the
// console (and unlike IEEE max/min) for NaN.
fn vmax(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(b, a, a >= b);
}

fn vmin(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(b, a, a < b);
}

fn smax(a: f32, b: f32) -> f32 {
    return select(b, a, a >= b);
}

fn smin(a: f32, b: f32) -> f32 {
    return select(b, a, a < b);
}

// cube: input .z_xy (x = v.z, y = v.w, z = v.x); result is
// (t, s, 2 * major axis, face).
fn cube(v: vec4<f32>) -> vec4<f32> {
    let x = v.z;
    let y = v.w;
    let z = v.x;
    if (abs(z) >= abs(x) && abs(z) >= abs(y)) {
        return vec4<f32>(-y, select(x, -x, z < 0.0), 2.0 * z, select(4.0, 5.0, z < 0.0));
    }
    if (abs(y) >= abs(x)) {
        return vec4<f32>(select(z, -z, y < 0.0), x, 2.0 * y, select(2.0, 3.0, y < 0.0));
    }
    return vec4<f32>(-y, select(-z, z, x < 0.0), 2.0 * x, select(0.0, 1.0, x < 0.0));
}

// Clamps infinities to +-FLT_MAX (rcpc, rsqc).
fn clamp_inf(v: f32) -> f32 {
    return select(select(v, FLT_MAX, v > FLT_MAX), -FLT_MAX, v < -FLT_MAX);
}

// Clamps only -inf to -FLT_MAX (logc).
fn clamp_neg_inf(v: f32) -> f32 {
    return select(v, -FLT_MAX, v < -FLT_MAX);
}

// Turns infinities into signed zeros (the *f variants of rcp/rsq).
fn zero_inf(v: f32) -> f32 {
    return select(select(v, 0.0, v > FLT_MAX), bitcast<f32>(0x80000000u), v < -FLT_MAX);
}
";

// The accessors of `Consts` (see `record_consts_wgsl` for the record's).
const DYNAMIC_CONSTS: &str = "
@group(0) @binding(1) var<uniform> consts: Consts;

fn xe_fetch(q: u32) -> vec4<u32> {
    return consts.fetch[q];
}

fn xe_bool(q: u32) -> vec4<u32> {
    return consts.bool_consts[q];
}

fn xe_loop(q: u32) -> vec4<u32> {
    return consts.loop_consts[q];
}

fn xe_window_base() -> u32 {
    return consts.window_base;
}

fn xe_vertex_base() -> u32 {
    return consts.vertex_base;
}

fn xe_alpha_ref() -> f32 {
    return consts.alpha_ref;
}

fn xe_alpha_to_mask() -> u32 {
    return consts.alpha_to_mask;
}

fn xe_rebase(q: u32) -> vec4<i32> {
    return consts.vf_rebase[q];
}
";

/// The record's bindings, its addresses and the accessors of `Consts` over
/// them. `xe_rec` is set once on entry, so each read is one load.
fn record_consts_wgsl() -> String {
    let (a, b) = (RECORD_ADDRESS_QUAD, RECORD_ADDRESS_QUAD + 1);
    format!(
        "
@group(0) @binding(0) var<storage, read> xe_words: array<u32>;
@group(0) @binding(1) var<storage, read> xe_quads: array<vec4<u32>>;

// The draw record's addresses: (window word, window words, constants quad,
// rectangle indices word) and (vertex float constants quad, pixel float
// constants quad, 0, the record's own quad).
var<private> xe_rec: array<vec4<u32>, 2>;

fn xe_rec_load(at: u32) {{
    xe_rec = array<vec4<u32>, 2>(xe_quads[at + {a}u], xe_quads[at + {b}u]);
    xe_rec[1].w = at;
}}

fn xe_fetch(q: u32) -> vec4<u32> {{
    return xe_quads[xe_rec[0].z + q];
}}

fn xe_bool(q: u32) -> vec4<u32> {{
    return xe_quads[xe_rec[0].z + {BOOL_CONSTS_QUAD}u + q];
}}

fn xe_loop(q: u32) -> vec4<u32> {{
    return xe_quads[xe_rec[0].z + {LOOP_CONSTS_QUAD}u + q];
}}

fn xe_window_base() -> u32 {{
    return xe_quads[xe_rec[0].z + {SCALARS_QUAD}u].x;
}}

fn xe_vertex_base() -> u32 {{
    return xe_quads[xe_rec[0].z + {SCALARS_QUAD}u].y;
}}

fn xe_alpha_ref() -> f32 {{
    return bitcast<f32>(xe_quads[xe_rec[0].z + {SCALARS_QUAD}u].z);
}}

fn xe_alpha_to_mask() -> u32 {{
    return xe_quads[xe_rec[0].z + {SCALARS_QUAD}u].w;
}}

fn xe_rebase(q: u32) -> vec4<i32> {{
    return bitcast<vec4<i32>>(xe_quads[xe_rec[0].z + {VF_REBASE_QUAD}u + q]);
}}
"
    )
}

const DYNAMIC_GUEST: &str = "
@group(0) @binding(0) var<storage, read> guest: array<u32>;

fn xe_window_len() -> u32 {
    return arrayLength(&guest);
}

fn xe_guest(i: u32) -> u32 {
    return guest[i];
}
";

const RECORD_GUEST: &str = "
fn xe_window_len() -> u32 {
    return xe_rec[0].y;
}

fn xe_guest(i: u32) -> u32 {
    return xe_words[xe_rec[0].x + i];
}
";

const SWAP32_PRELUDE: &str = "
// Xenos endian modes: 0 none, 1 8in16, 2 8in32, 3 16in32.
fn swap32(v: u32, e: u32) -> u32 {
    var x = v;
    if (e == 1u || e == 2u) {
        x = ((x & 0x00FF00FFu) << 8u) | ((x >> 8u) & 0x00FF00FFu);
    }
    if (e == 2u || e == 3u) {
        x = (x << 16u) | (x >> 16u);
    }
    return x;
}
";

/// The export log and the memory export state of a
/// [`translate_memory_export`] module, and the export itself
/// (`xe_mx_flush`). Format numbers are Xenia's ColorFormat, packing follows
/// dxbc_shader_translator_memexport.cc.
const MEMEXPORT_PRELUDE: &str = "
@group(2) @binding(0) var<storage, read_write> xe_mx: array<atomic<u32>>;

// eA as written, eM0..4, and which eM were written since the last flush.
var<private> xe_ea: vec4<f32>;
var<private> xe_em: array<vec4<f32>, 5>;
var<private> xe_em_written: u32;

// Logs the `mask` bits of `value` for the dword at byte `addr`.
fn xe_mx_store(addr: u32, value: u32, mask: u32) {
    let e = atomicAdd(&xe_mx[0], 1u);
    if (e >= atomicLoad(&xe_mx[3])) {
        return;
    }
    let w = 4u + 3u * e;
    atomicStore(&xe_mx[w], addr);
    atomicStore(&xe_mx[w + 1u], value & mask);
    atomicStore(&xe_mx[w + 2u], mask);
}

// The components with a width as integers of that width (two's complement
// in the low bits when signed): NaN as 0, normalized values clamped and
// scaled (not 1-bit unorm or 2-bit snorm ones), integers clamped, then
// rounded half away from zero.
fn xe_mx_fixed(v: vec4<f32>, widths: vec4<u32>, signed: bool, integer: bool) -> vec4<u32> {
    var r = vec4<u32>(0u);
    for (var i = 0u; i < 4u; i++) {
        let w = widths[i];
        if (w == 0u) {
            continue;
        }
        var x = select(v[i], 0.0, v[i] != v[i]);
        if (signed) {
            let top = f32((1u << (w - 1u)) - 1u);
            if (integer) {
                x = clamp(x, -1.0 - top, top);
            } else {
                x = clamp(x, -1.0, 1.0);
                if (w > 2u) {
                    x = x * top;
                }
            }
            r[i] = bitcast<u32>(i32(x + select(0.5, -0.5, x < 0.0)));
        } else {
            let top = f32((1u << w) - 1u);
            if (integer) {
                x = clamp(x, 0.0, top);
            } else {
                x = saturate(x);
                if (w > 1u) {
                    x = x * top;
                }
            }
            r[i] = u32(x + 0.5);
        }
    }
    return r;
}

// The components packed from bit 0 up, each `widths` bits wide.
fn xe_mx_bits(c: vec4<u32>, widths: vec4<u32>) -> u32 {
    var x = 0u;
    var at = 0u;
    for (var i = 0u; i < 4u; i++) {
        x = insertBits(x, c[i], at, widths[i]);
        at += widths[i];
    }
    return x;
}

// IEEE half of `f`, rounded to nearest even (inf past the half range, NaN
// kept). By hand: pack2x16float needs an optional capability in naga.
fn xe_f16(f: f32) -> u32 {
    let b = bitcast<u32>(f);
    let sign = (b >> 16u) & 0x8000u;
    let a = b & 0x7FFFFFFFu;
    if (a > 0x7F800000u) {
        return sign | 0x7E00u;
    }
    // 65520 and up round to infinity.
    if (a >= 0x477FF000u) {
        return sign | 0x7C00u;
    }
    // Below 2^-14 the half is denormal: its mantissa counts 2^-24 steps.
    if (a < 0x38800000u) {
        return sign | u32(round(abs(f) * 16777216.0));
    }
    let e = a - 0x38000000u;
    return sign | ((e + 0xFFFu + ((e >> 13u) & 1u)) >> 13u);
}

// An element packed to its words and the log2 of its bytes; 0xFFFFFFFF
// for a format memory export cannot write.
struct XeMxPacked {
    words: vec4<u32>,
    size_log2: u32,
}

fn xe_mx_pack(v: vec4<f32>, format: u32, signed: bool, integer: bool) -> XeMxPacked {
    var widths = vec4<u32>(0u);
    var size_log2 = 2u;
    switch format {
        case 2u, 8u, 9u: {
            widths = vec4<u32>(8u, 0u, 0u, 0u);
            size_log2 = 0u;
        }
        case 3u: {
            widths = vec4<u32>(5u, 5u, 5u, 1u);
            size_log2 = 1u;
        }
        case 4u: {
            widths = vec4<u32>(5u, 6u, 5u, 0u);
            size_log2 = 1u;
        }
        case 5u: {
            widths = vec4<u32>(5u, 5u, 6u, 0u);
            size_log2 = 1u;
        }
        case 6u, 14u, 50u: {
            widths = vec4<u32>(8u, 8u, 8u, 8u);
        }
        case 7u, 54u: {
            widths = vec4<u32>(10u, 10u, 10u, 2u);
        }
        case 10u: {
            widths = vec4<u32>(8u, 8u, 0u, 0u);
            size_log2 = 1u;
        }
        case 15u: {
            widths = vec4<u32>(4u, 4u, 4u, 4u);
            size_log2 = 1u;
        }
        case 16u, 55u: {
            widths = vec4<u32>(11u, 11u, 10u, 0u);
        }
        case 17u, 56u: {
            widths = vec4<u32>(10u, 11u, 11u, 0u);
        }
        case 24u: {
            widths = vec4<u32>(16u, 0u, 0u, 0u);
            size_log2 = 1u;
        }
        case 25u: {
            widths = vec4<u32>(16u, 16u, 0u, 0u);
        }
        case 26u: {
            let c = xe_mx_fixed(v, vec4<u32>(16u), signed, integer);
            let words = vec4<u32>(insertBits(c.x, c.y, 16u, 16u), insertBits(c.z, c.w, 16u, 16u), 0u, 0u);
            return XeMxPacked(words, 3u);
        }
        case 30u: {
            return XeMxPacked(vec4<u32>(xe_f16(v.x), 0u, 0u, 0u), 1u);
        }
        case 31u: {
            return XeMxPacked(vec4<u32>(xe_f16(v.x) | (xe_f16(v.y) << 16u), 0u, 0u, 0u), 2u);
        }
        case 32u: {
            let words = vec2<u32>(xe_f16(v.x) | (xe_f16(v.y) << 16u), xe_f16(v.z) | (xe_f16(v.w) << 16u));
            return XeMxPacked(vec4<u32>(words, 0u, 0u), 3u);
        }
        case 36u: {
            return XeMxPacked(bitcast<vec4<u32>>(v), 2u);
        }
        case 37u: {
            return XeMxPacked(bitcast<vec4<u32>>(v), 3u);
        }
        case 38u: {
            return XeMxPacked(bitcast<vec4<u32>>(v), 4u);
        }
        default: {
            return XeMxPacked(vec4<u32>(0u), 0xFFFFFFFFu);
        }
    }
    let c = xe_mx_fixed(v, widths, signed, integer);
    return XeMxPacked(vec4<u32>(xe_mx_bits(c, widths), 0u, 0u, 0u), size_log2);
}

// Exports the eM written since the last flush to the stream eA names.
fn xe_mx_flush() {
    let written = xe_em_written;
    let em = xe_em;
    xe_em_written = 0u;
    xe_em = array<vec4<f32>, 5>();
    if (written == 0u) {
        return;
    }
    // x: the base dword address under 0b01; y, z, w: integers added to 2^23.
    let ea = bitcast<vec4<u32>>(xe_ea);
    if (any((ea >> vec4<u32>(30u, 23u, 23u, 23u)) != vec4<u32>(1u, 0x96u, 0x96u, 0x96u))) {
        return;
    }
    let base = ea.x << 2u;
    let index = ea.y & 0x7FFFFFu;
    let count = ea.w & 0x7FFFFFu;
    let endian = extractBits(ea.z, 0u, 3u);
    let format = extractBits(ea.z, 8u, 6u);
    let signed = extractBits(ea.z, 16u, 1u) == 1u;
    let integer = extractBits(ea.z, 17u, 1u) == 1u;
    let swap_rb = extractBits(ea.z, 19u, 1u) == 1u;
    for (var i = 0u; i < 5u; i++) {
        if ((written & (1u << i)) == 0u || index + i >= count) {
            continue;
        }
        var v = em[i];
        if (swap_rb) {
            v = v.zyxw;
        }
        let p = xe_mx_pack(v, format, signed, integer);
        if (p.size_log2 > 4u) {
            return;
        }
        // 8in64 and 8in128 swap the dwords, then the bytes as 8in32.
        var words = p.words;
        var e = endian;
        if (e == 4u) {
            words = words.yxwz;
            e = 2u;
        } else if (e == 5u) {
            words = words.wzyx;
            e = 2u;
        }
        for (var k = 0u; k < 4u; k++) {
            words[k] = swap32(words[k], e);
        }
        let addr = base + ((index + i) << p.size_log2);
        if (p.size_log2 < 2u) {
            let shift = (addr & 3u) * 8u;
            let mask = ((1u << (8u << p.size_log2)) - 1u) << shift;
            xe_mx_store(addr & ~3u, words.x << shift, mask);
        } else {
            for (var k = 0u; k < (1u << (p.size_log2 - 2u)); k++) {
                xe_mx_store(addr + 4u * k, words[k], 0xFFFFFFFFu);
            }
        }
    }
}
";

const GUEST_PRELUDE: &str = "
// Console half float: exponent 31 is an ordinary exponent (no inf or NaN).
// Done by hand because unpack2x16float needs an optional capability in naga.
fn half(h: u32) -> f32 {
    let e = (h >> 10u) & 0x1Fu;
    let m = h & 0x3FFu;
    var v = f32(m) * 5.9604645e-8f;
    if (e != 0u) {
        v = ldexp(f32(m | 0x400u), i32(e) - 25);
    }
    return select(v, -v, (h & 0x8000u) != 0u);
}

// Word at guest dword address `addr`, or 0 outside the uploaded window.
fn vword(addr: i32, e: u32) -> u32 {
    let i = addr - i32(xe_window_base() >> 2u);
    if (i < 0 || u32(i) >= xe_window_len()) {
        return 0u;
    }
    return swap32(xe_guest(u32(i)), e);
}
";

// Texture fetch result. The host texture already holds the swizzled texels
// with signed components (sign 1) converted at upload, so only the biased
// sign (2: x * 2 - 1) and gamma (3) remain. The sign of an output component
// is the sign of the source component its swizzle select picks (fetch dword
// 0 bits 2..9, swizzle in dword 3 bits 1..12); constant 0 / 1 selects take
// none. The result is then scaled by 2^exp_adjust (dword 3 bits 13..18,
// signed).
//
// Gamma is the console's piecewise-linear 8-bit curve: on the 0..255 input
// scale it has breakpoints at 64, 96 and 192 with slopes 1, 2, 4 and 8 to a
// 10-bit linear value, plus a slope-scaled correction that stretches the
// top of the curve to reach 1023.
const TFETCH_PRELUDE: &str = "
fn xe_pwl_gamma_to_linear(g: f32) -> f32 {
    let x = clamp(g, 0.0, 1.0) * 255.0;
    let seg = u32(x >= 64.0) + u32(x >= 96.0) + u32(x >= 192.0);
    var seg_start = array<f32, 4>(0.0, 64.0, 96.0, 192.0);
    var seg_linear = array<f32, 4>(0.0, 64.0, 128.0, 512.0);
    let slope = f32(1u << seg);
    let l = seg_linear[seg] + slope * (x - seg_start[seg]);
    // Multiply by the reciprocal: WGSL division is allowed 2.5 ulp of error,
    // and the console curve scales by 1/1023 this way.
    return (l + floor(l * slope / 1024.0)) * (1.0 / 1023.0);
}

fn xe_tfetch_sign_bias(v: vec4<f32>, w0: u32, w3: u32) -> vec4<f32> {
    var r = v;
    for (var i = 0u; i < 4u; i++) {
        let s = extractBits(w3, 1u + 3u * i, 3u);
        if (s > 3u) {
            continue;
        }
        let sign = extractBits(w0, 2u + 2u * s, 2u);
        if (sign == 2u) {
            r[i] = v[i] * 2.0 - 1.0;
        } else if (sign == 3u) {
            r[i] = xe_pwl_gamma_to_linear(v[i]);
        }
    }
    return r * ldexp(1.0, extractBits(bitcast<i32>(w3), 13u, 6u));
}

// The guest base level size of fetch constant dwords 2 and 5 (size by
// dimension, as xe_gpu_texture_fetch_t), not the host texture's, so a host
// texture at another resolution keeps the guest texel coordinates.
fn xe_tfetch_size(w2: u32, w5: u32) -> vec2<f32> {
    let dim = extractBits(w5, 9u, 2u);
    if (dim == 0u) {
        return vec2<f32>(f32(extractBits(w2, 0u, 24u) + 1u), 1.0);
    }
    let b = select(13u, 11u, dim == 2u);
    return vec2<f32>(vec2<u32>(extractBits(w2, 0u, b), extractBits(w2, b, b)) + 1u);
}

// The size in texels of a texture the host holds at a whole multiple k > 1
// of its guest `size` on both axes (a resolve kept at the drawing scale),
// else `size`. The drawer makes every other texture at its guest size.
fn xe_host_texels(size: vec2<f32>, host: vec2<u32>) -> vec2<f32> {
    let h = vec2<f32>(host);
    let k = h.x / size.x;
    let scaled = k > 1.0 && k == floor(k) && h.y == size.y * k;
    return select(size, h, scaled);
}
";

// The 3D-or-stacked fetches' helpers. The fetch instruction cannot tell a
// 3D texture from a stacked one; the fetch constant's dimension (dword 5
// bits 9..10) can, as in Xenia's 3D-or-stacked fetch.
// shortcut: slices past a stack clamp to its ends whatever the fetch
// constant's z clamp mode (wrap included); apply the mode if a title wraps
// its slices.
const VOLUME_TFETCH_PRELUDE: &str = "
fn xe_tfetch_is_3d(w5: u32) -> bool {
    return extractBits(w5, 9u, 2u) == 2u;
}

// The guest base level width, height and depth of fetch constant dwords 1,
// 2 and 5: xe_tfetch_size's width and height, and a 3D texture's depth
// (10 bits), else a stacked one's slices (6 bits), 1 when dword 1's stacked
// bit is clear, as the drawer uploads it (xe_gpu_texture_fetch_t).
fn xe_tfetch_size_3d(w1: u32, w2: u32, w5: u32) -> vec3<f32> {
    let stack = select(0u, extractBits(w2, 26u, 6u), extractBits(w1, 10u, 1u) == 1u);
    let depth = select(stack, extractBits(w2, 22u, 10u), xe_tfetch_is_3d(w5));
    return vec3<f32>(xe_tfetch_size(w2, w5), f32(depth + 1u));
}

// The two slices of a stacked texture a fetch at normalized depth z blends,
// and the second one's weight: with a linear volume filter the slices whose
// centres are either side of z * depth, else the slice z * depth falls in
// (twice, weight 0). Slices past the stack clamp to its ends.
fn xe_stacked_layers(z: f32, depth: f32, linear: bool) -> vec3<f32> {
    let last = depth - 1.0;
    if (!linear) {
        let l = clamp(floor(z * depth), 0.0, last);
        return vec3<f32>(l, l, 0.0);
    }
    let t = z * depth - 0.5;
    let l = floor(t);
    return vec3<f32>(clamp(l, 0.0, last), clamp(l + 1.0, 0.0, last), t - l);
}
";

/// A texture fetch's sampling call (`Gen::tfetch`'s `sample`):
/// texture, coordinates, horizontal and vertical register gradients, and
/// the size texel coordinates divide by.
type Sample<'a> = dyn Fn(&str, &str, (&str, &str), &str) -> String + 'a;

/// The direction a cube fetch samples: the cube instruction undone, as
/// Xenia's spirv_shader_translator_fetch.cc does. Face 0..5 is +X, -X, +Y,
/// -Y, +Z, -Z, the host cube's layer order too.
const CUBE_TFETCH_PRELUDE: &str = "
// The direction to face `face` (floored, clamped to 0..5) at the cube
// instruction's sc and tc (-1..1 across the face), with major axis
// magnitude `major`: 1 for a direction, 0 for the step of sc and tc steps.
fn xe_cube_dir(st: vec2<f32>, face: f32, major: f32) -> vec3<f32> {
    let f = u32(clamp(floor(face), 0.0, 5.0));
    let neg = (f & 1u) != 0u;
    let ma = select(major, -major, neg);
    let axis = f >> 1u;
    if (axis == 0u) {
        return vec3<f32>(ma, -st.y, select(-st.x, st.x, neg));
    }
    if (axis == 1u) {
        return vec3<f32>(st.x, ma, select(st.y, -st.y, neg));
    }
    return vec3<f32>(select(st.x, -st.x, neg), -st.y, ma);
}
";

/// Translates one vertex or pixel program to a WGSL module with entry point
/// `vs_main` or `ps_main`.
pub fn translate(words: &[u32], stage: ShaderStage) -> Result<Translated, Error> {
    translate_with(words, stage, None, Group0::Dynamic)
}

/// [`translate`] with pixel parameter generation (ignored for the vertex
/// stage), reading group 0 as `group0` says. The generated register is not
/// an input: its bit is left out of [`ShaderInfo::interpolators_read`].
pub fn translate_with(
    words: &[u32],
    stage: ShaderStage,
    param_gen: Option<ParamGen>,
    group0: Group0,
) -> Result<Translated, Error> {
    translate_as(words, stage, param_gen, group0, false)
}

/// The memory export module of a vertex program whose
/// [`ShaderInfo::memory_export`] is set: the program run as a compute
/// shader, entry [`MEMEXPORT_ENTRY`] with [`MEMEXPORT_WORKGROUP`]
/// invocations per workgroup, one invocation per index of the draw, that
/// only performs its memory exports. Group 0 and 1 are those of the vertex
/// module (`group0`), with the draw's host indices (u32, a strip restart
/// as `0xFFFFFFFF`) where a rectangle list's are: `@group(0) @binding(3)`
/// in [`Group0::Dynamic`], the record's rectangle indices word in
/// [`Group0::Record`]. `@group(2) @binding(0)` is the export log
/// `xe_mx: array<atomic<u32>>`, laid out as [`MEMEXPORT_HEADER_WORDS`] says.
///
/// An export follows Xenia's memexport (xenos.h xe_gpu_memexport_stream_t
/// and dxbc_shader_translator_memexport.cc): eA is the stream constant with
/// the element index added to y; an alloc instruction, and the end of the
/// program, writes each eM written since, eM`i` to element index + `i`,
/// unless eA is malformed or the element is past the stream's count. The
/// value is packed to the stream's colour format (red and blue swapped if
/// asked, NaN as 0, normalized values clamped, scaled and rounded as
/// Direct3D does), then endian-swapped.
pub fn translate_memory_export(words: &[u32], group0: Group0) -> Result<Translated, Error> {
    let t = translate_as(words, ShaderStage::Vertex, None, group0, true)?;
    if !t.info.memory_export {
        return Err(Error::Malformed(
            "memory export module of a program that exports no memory".into(),
        ));
    }
    Ok(t)
}

fn translate_as(
    words: &[u32],
    stage: ShaderStage,
    param_gen: Option<ParamGen>,
    group0: Group0,
    memexport: bool,
) -> Result<Translated, Error> {
    let prog = Program::parse(words)?;
    let param_gen = param_gen.filter(|p| stage == ShaderStage::Pixel && p.register < 16);
    let mut g = Gen {
        stage,
        info: ShaderInfo::default(),
        body: String::new(),
        live_fulls: Vec::new(),
        cond_exec: false,
        forward_jump: false,
        r0x_written: false,
        nonlinear: false,
        has_mini: false,
        float_min_max: None,
        param_gen,
        group0,
        size_prelude: false,
        volume_prelude: false,
        memexport,
    };
    g.info.interpolators_read = prog.interpolators_read(stage);
    if let Some(p) = param_gen {
        g.info.interpolators_read &= !(1 << p.register);
    }
    for (k, cf) in prog.cf.iter().enumerate() {
        g.cf(k as u32, cf, &prog)?;
    }
    g.info.float_consts_used = g.float_min_max;
    // shortcut: with loops, calls or backward jumps a fetch may run after a
    // later r0 write, and a vfetch_mini after another vfetch_full than the
    // program-order one; no index bound then. Track per path if it matters.
    if g.nonlinear && (g.r0x_written || g.has_mini) {
        for r in &mut g.info.vertex_fetch_reach {
            r.bounded &= r.stride == 0 && !g.has_mini;
        }
    }
    Ok(Translated {
        wgsl: g.finish(prog.cf.len() as u32, watchdog_steps(&prog.cf)),
        info: g.info,
    })
}

/// The statement writing the pixel parameters to their register. The host
/// fragment position is the pixel centre (x.5), so rounding down gives
/// Xenia's .0 position. At a scaled resolution that host position divided
/// by the scale (as Xenia does) gives each host pixel its own position in
/// guest pixels, k and k + 0.5 at 2x: rounded down it is still the guest
/// pixel, so a pass doing whole-pixel maths on it (per-tile addressing)
/// keeps working, and a pass reading a screen-sized target at it reads
/// each host pixel's own texel. Dividing before rounding down gave the four
/// host pixels of a guest pixel one position, so such passes (lighting,
/// shadow, the final composite) worked at guest size, with 2-pixel steps
/// on the edges they draw. A centre less half a guest pixel (k -+ 0.25)
/// was tried too: per-tile passes then drew a 1-pixel seam every 40 guest
/// pixels.
/// shortcut: a pass that adds half a pixel before a point-filtered read
/// reads its host texel one to the right and down; a per-title rounding
/// would fix that if a title shows a 1-pixel shift.
/// The flags are set as sign bits with bitcasts so a
/// zero coordinate keeps its sign.
fn param_gen_wgsl(p: ParamGen) -> String {
    const SIGN: &str = "0x80000000u";
    let x = match p.primitive {
        ParamGenPrimitive::Polygon => {
            format!("bitcast<f32>(bitcast<u32>(xy.x) | select({SIGN}, 0u, input.xe_front_facing))")
        }
        _ => "xy.x".into(),
    };
    let y = match p.primitive {
        // shortcut: points are one host pixel without sprite coordinates
        // (zw stay 0); expand points to sprites when a game draws them.
        ParamGenPrimitive::Point => format!("bitcast<f32>(bitcast<u32>(xy.y) | {SIGN})"),
        _ => "xy.y".into(),
    };
    let z = match p.primitive {
        ParamGenPrimitive::Line => format!("bitcast<f32>({SIGN})"),
        _ => "0.0".into(),
    };
    format!(
        "    {{\n        let xy = floor(input.xe_frag_coord.xy) / xe_scale;\n        r[{}] = vec4<f32>({x}, {y}, {z}, 0.0);\n    }}\n",
        p.register
    )
}

struct Program {
    cf: Vec<CfInstr>,
    /// Decoded instructions by slot.
    instrs: Vec<Option<Instr>>,
}

impl Program {
    fn parse(words: &[u32]) -> Result<Self, Error> {
        if words.is_empty() || words.len() % 3 != 0 {
            return Err(Error::Malformed(format!(
                "program length {} is not a positive multiple of 3 words",
                words.len()
            )));
        }
        let slots = (words.len() / 3) as u32;
        let pair = |i: u32| {
            let i = i as usize * 3;
            decode_cf_pair([words[i], words[i + 1], words[i + 2]])
        };
        // Like Xenia (after freedreno): the control-flow area ends at the
        // first slot an exec points to.
        let mut bound = slots;
        let mut i = 0;
        while i < bound {
            for cf in pair(i) {
                if let CfInstr::Exec(e) = cf {
                    if e.count > 0 {
                        bound = bound.min(e.address);
                    }
                }
            }
            i += 1;
        }
        if bound == 0 {
            return Err(Error::Malformed(
                "exec points into the control-flow area at slot 0".into(),
            ));
        }
        let cf: Vec<CfInstr> = (0..bound).flat_map(pair).collect();
        let n = cf.len() as u32;
        let mut instrs = vec![None; slots as usize];
        for (k, c) in cf.iter().enumerate() {
            match *c {
                CfInstr::Exec(e) => {
                    if e.address + e.count > slots {
                        return Err(Error::Malformed(format!(
                            "exec {k} reads slots {}..{} past the end ({slots})",
                            e.address,
                            e.address + e.count
                        )));
                    }
                    for j in 0..e.count {
                        let s = (e.address + j) as usize;
                        let w = [words[s * 3], words[s * 3 + 1], words[s * 3 + 2]];
                        let fetch = (e.sequence >> (2 * j)) & 1 != 0;
                        let ins = decode_instr(w, fetch)?;
                        if instrs[s].is_some_and(|old| old != ins) {
                            return Err(Error::Malformed(format!(
                                "slot {s} used as both ALU and fetch"
                            )));
                        }
                        instrs[s] = Some(ins);
                    }
                }
                CfInstr::LoopStart { address, .. }
                | CfInstr::LoopEnd { address, .. }
                | CfInstr::CondCall { address, .. }
                | CfInstr::CondJmp { address, .. }
                    if address > n =>
                {
                    return Err(Error::Malformed(format!(
                        "control flow {k} targets {address}, past the end ({n})"
                    )));
                }
                _ => {}
            }
        }
        Ok(Program { cf, instrs })
    }

    /// Registers r0..r15 the program reads anywhere (all 16 if any read is
    /// loop-relative). Only meaningful for the pixel stage.
    fn interpolators_read(&self, stage: ShaderStage) -> u16 {
        if stage != ShaderStage::Pixel {
            return 0;
        }
        let mut m = 0u32;
        let mut temp = |reg: u32, rel: bool| {
            if rel {
                m |= 0xFFFF;
            } else if reg < 16 {
                m |= 1 << reg;
            }
        };
        for ins in self.instrs.iter().flatten() {
            match ins {
                Instr::Fetch(FetchInstr::Vertex(v)) => temp(v.src, v.src_relative),
                Instr::Fetch(FetchInstr::Texture(t)) => temp(t.src, t.src_relative),
                Instr::Alu(a) => {
                    let n = a.vector_op.operand_count();
                    for s in &a.src[..n] {
                        if s.is_temp {
                            temp(s.reg & 0x3F, s.reg & 0x40 != 0);
                        }
                    }
                    match a.scalar_op.operand_count() {
                        1 if a.src[2].is_temp => {
                            temp(a.src[2].reg & 0x3F, a.src[2].reg & 0x40 != 0)
                        }
                        2 => temp(a.scalar_const_op_temp_reg(), false),
                        _ => {}
                    }
                }
            }
        }
        m as u16
    }
}

struct Gen {
    stage: ShaderStage,
    info: ShaderInfo,
    body: String,
    /// Fetch constant, stride and index kind of each vfetch_full whose
    /// address a following vfetch_mini may read through, last in program
    /// order last (its constant gives the mini's endianness, as Xenia tracks
    /// it). A full that may be skipped (predicated, in a conditional exec,
    /// or after a forward jump) leaves the earlier ones live.
    live_fulls: Vec<(u32, u32, bool)>,
    /// The exec being translated has a condition.
    cond_exec: bool,
    /// A forward jump came earlier in program order, so later instructions
    /// may be skipped.
    forward_jump: bool,
    /// Some instruction so far in program order may write r0.x.
    r0x_written: bool,
    has_mini: bool,
    /// Control flow can run an instruction after one later in program order
    /// (loops, calls, backward jumps).
    nonlinear: bool,
    float_min_max: Option<(u32, u32)>,
    param_gen: Option<ParamGen>,
    group0: Group0,
    /// A getWeights reads a fetch constant's size: the size helpers are
    /// declared without a texture binding.
    size_prelude: bool,
    /// As `size_prelude`, for a 3D-or-stacked size.
    volume_prelude: bool,
    /// The memory export module ([`translate_memory_export`]): exports to
    /// eA / eM are kept and flushed to `xe_mx`.
    memexport: bool,
}

fn comp(c: u32) -> char {
    ['x', 'y', 'z', 'w'][c as usize & 3]
}

fn flit(v: f32) -> String {
    format!("{v:?}f")
}

fn bool_const(index: u32) -> String {
    format!(
        "(((xe_bool({}u)[{}u] >> {}u) & 1u) != 0u)",
        index >> 7,
        (index >> 5) & 3,
        index & 31
    )
}

fn loop_const(id: u32) -> String {
    format!("xe_loop({}u)[{}u]", id >> 2, id & 3)
}

fn fetch_dword(n: u32) -> String {
    format!("xe_fetch({}u)[{}u]", n / 4, n % 4)
}

fn temp_ref(reg: u32, rel: bool) -> String {
    if rel {
        format!("r[u32({reg} + al()) & 63u]")
    } else {
        format!("r[{reg}]")
    }
}

impl Gen {
    fn line(&mut self, s: &str) {
        self.body.push_str("            ");
        self.body.push_str(s);
        self.body.push('\n');
    }

    fn unsupported<T>(what: impl Into<String>) -> Result<T, Error> {
        Err(Error::Unsupported(what.into()))
    }

    fn cond(c: BranchCond) -> String {
        match c {
            BranchCond::Always => "true".into(),
            BranchCond::Bool { index, value } => format!("({} == {value})", bool_const(index)),
            BranchCond::Predicate(v) => format!("(p0 == {v})"),
        }
    }

    fn cf(&mut self, k: u32, cf: &CfInstr, prog: &Program) -> Result<(), Error> {
        self.nonlinear |= match *cf {
            CfInstr::LoopEnd { .. } | CfInstr::CondCall { .. } | CfInstr::Return => true,
            CfInstr::CondJmp { address, .. } => address <= k,
            _ => false,
        };
        self.forward_jump |= matches!(*cf, CfInstr::CondJmp { address, .. } if address > k + 1);
        let _ = writeln!(self.body, "        case {k}u: {{");
        self.line(&format!("pc = {}u;", k + 1));
        match *cf {
            CfInstr::Alloc { alloc_type, .. } if self.memexport => {
                // An alloc ends the open memory export (Xenia's
                // ProcessAllocInstruction); `alloc export` starts one with
                // no address yet.
                self.line("xe_mx_flush();");
                if alloc_type == ALLOC_MEMORY {
                    self.line("xe_ea = vec4<f32>(0.0);");
                }
            }
            CfInstr::Nop | CfInstr::Alloc { .. } | CfInstr::MarkVsFetchDone => {}
            CfInstr::Exec(e) => {
                let cond = match e.cond {
                    ExecCond::Always { .. } => "true".to_string(),
                    ExecCond::Bool { index, value, .. } => {
                        format!("({} == {value})", bool_const(index))
                    }
                    ExecCond::Predicate { value, .. } => format!("(p0 == {value})"),
                };
                self.line(&format!("if {cond} {{"));
                self.cond_exec = !matches!(e.cond, ExecCond::Always { .. });
                for j in 0..e.count {
                    let ins = prog.instrs[(e.address + j) as usize].expect("decoded in parse");
                    match ins {
                        Instr::Alu(a) => self.alu(&a)?,
                        Instr::Fetch(FetchInstr::Vertex(v)) => self.vfetch(&v)?,
                        Instr::Fetch(FetchInstr::Texture(t)) => self.tfetch(&t)?,
                    }
                }
                if e.end {
                    self.line("pc = 0xFFFFFFFFu;");
                }
                self.line("}");
            }
            CfInstr::LoopStart {
                address,
                repeat,
                loop_id,
            } => {
                self.line(&format!("let lc = {};", loop_const(loop_id)));
                self.line("if (loop_depth >= 4u || (lc & 0xFFu) == 0u) {");
                self.line(&format!("pc = {address}u;"));
                self.line("} else {");
                let start = if repeat {
                    "al()".to_string()
                } else {
                    "i32((lc >> 8u) & 0xFFu)".to_string()
                };
                self.line(&format!("let start = {start};"));
                self.line("loop_count[loop_depth] = lc & 0xFFu;");
                self.line("loop_al[loop_depth] = start;");
                self.line("loop_depth += 1u;");
                self.line("}");
            }
            CfInstr::LoopEnd {
                address,
                loop_id,
                predicated_break,
            } => {
                let brk = match predicated_break {
                    Some(v) => format!(" && p0 != {v}"),
                    None => String::new(),
                };
                self.line("if (loop_depth > 0u) {");
                self.line("let d = loop_depth - 1u;");
                self.line("loop_count[d] -= 1u;");
                self.line(&format!("if (loop_count[d] != 0u{brk}) {{"));
                self.line(&format!(
                    "loop_al[d] += extractBits(bitcast<i32>({}), 16u, 8u);",
                    loop_const(loop_id)
                ));
                self.line(&format!("pc = {address}u;"));
                self.line("} else {");
                self.line("loop_depth = d;");
                self.line("}");
                self.line("}");
            }
            CfInstr::CondCall { address, cond } => {
                self.line(&format!("if ({} && call_depth < 4u) {{", Self::cond(cond)));
                self.line(&format!("call_ret[call_depth] = {}u;", k + 1));
                self.line("call_depth += 1u;");
                self.line(&format!("pc = {address}u;"));
                self.line("}");
            }
            CfInstr::Return => {
                self.line("if (call_depth > 0u) {");
                self.line("call_depth -= 1u;");
                self.line("pc = call_ret[call_depth];");
                self.line("}");
            }
            CfInstr::CondJmp { address, cond, .. } => {
                self.line(&format!("if {} {{", Self::cond(cond)));
                self.line(&format!("pc = {address}u;"));
                self.line("}");
            }
        }
        self.body.push_str("        }\n");
        Ok(())
    }

    /// Notes a write of temporary `reg` (relative or not) whose x component
    /// is written when `x`.
    fn note_write(&mut self, reg: u32, rel: bool, x: bool) {
        self.r0x_written |= x && (rel || reg == 0);
    }

    fn note_float_const(&mut self, idx: u32) {
        self.info.float_consts_mask[(idx / 64) as usize % 4] |= 1 << (idx % 64);
        self.float_min_max = Some(match self.float_min_max {
            None => (idx, idx),
            Some((lo, hi)) => (lo.min(idx), hi.max(idx)),
        });
    }

    fn const_ref(&mut self, idx: u32, relative: bool, a0_relative: bool) -> String {
        if relative {
            self.info.float_consts_dynamic = true;
            let off = if a0_relative { "a0" } else { "al()" };
            format!("cnst({idx} + {off})")
        } else {
            self.note_float_const(idx);
            format!("xe_fc(FC{idx})")
        }
    }

    /// Operand `i` (0-based) of a vector operation as a vec4 expression.
    fn vec_src(&mut self, a: &AluInstr, i: usize) -> String {
        let s = a.src[i];
        let (base, abs) = if s.is_temp {
            (temp_ref(s.reg & 0x3F, s.reg & 0x40 != 0), s.reg & 0x80 != 0)
        } else {
            let rel = a.src_const_relative(i + 1);
            (
                self.const_ref(s.reg, rel, a.const_relative_a0),
                a.abs_constants,
            )
        };
        let sw: String = (0..4)
            .map(|c| comp(alu_swizzle_component(s.swizzle, c)))
            .collect();
        let mut e = if sw == "xyzw" {
            base
        } else {
            format!("{base}.{sw}")
        };
        if abs {
            e = format!("abs({e})");
        }
        if s.negate {
            e = format!("(-{e})");
        }
        e
    }

    /// The `a` (W swizzle) and `b` (X swizzle) components of src3.
    fn scalar_src(&mut self, a: &AluInstr) -> (String, String) {
        let s = a.src[2];
        let (base, abs) = if s.is_temp {
            (temp_ref(s.reg & 0x3F, s.reg & 0x40 != 0), s.reg & 0x80 != 0)
        } else {
            let rel = a.src_const_relative(3);
            (
                self.const_ref(s.reg, rel, a.const_relative_a0),
                a.abs_constants,
            )
        };
        let one = |c: u32| {
            let mut e = format!("{base}.{}", comp(alu_swizzle_component(s.swizzle, c)));
            if abs {
                e = format!("abs({e})");
            }
            if s.negate {
                e = format!("(-{e})");
            }
            e
        };
        (one(3), one(0))
    }

    fn export_target(&mut self, reg: u32) -> Result<Option<String>, Error> {
        match (self.stage, reg) {
            (ShaderStage::Vertex, EXPORT_ADDRESS..=EXPORT_DATA_LAST) => {
                self.info.memory_export = true;
                Ok(self.memexport.then(|| match reg {
                    EXPORT_ADDRESS => "xe_ea".to_string(),
                    _ => format!("xe_em[{}]", reg - EXPORT_DATA_FIRST),
                }))
            }
            // shortcut: memory export from a pixel shader needs one export
            // per guest pixel at a drawing scale above 1 (as Xenia picks one
            // host pixel); translate it when a title exports from pixels.
            (ShaderStage::Pixel, EXPORT_ADDRESS..=EXPORT_DATA_LAST) => {
                Self::unsupported(format!("memory export (eA/eM{reg}) from a pixel shader"))
            }
            (ShaderStage::Vertex, 0..=15) => {
                self.info.interpolators_written |= 1 << reg;
                Ok(Some(format!("o_interp[{reg}]")))
            }
            (ShaderStage::Vertex, 62) => {
                self.info.writes_position = true;
                Ok(Some("o_pos".into()))
            }
            (ShaderStage::Vertex, 63) => {
                self.info.point_size_export_ignored = true;
                Ok(None)
            }
            (ShaderStage::Pixel, 0..=3) => {
                self.info.colour_targets_written |= 1 << reg;
                Ok(Some(format!("o_col[{reg}]")))
            }
            (ShaderStage::Pixel, 61) => {
                self.info.writes_depth = true;
                Ok(Some("o_depth".into()))
            }
            (stage, _) => Err(Error::Malformed(format!(
                "export register {reg} is invalid for {stage:?}"
            ))),
        }
    }

    fn kill(&mut self, cond: &str) -> Result<(), Error> {
        if self.stage != ShaderStage::Pixel {
            return Self::unsupported("kill in a vertex shader");
        }
        self.info.kills = true;
        self.line(&format!("if {cond} {{ discard; }}"));
        Ok(())
    }

    fn alu(&mut self, a: &AluInstr) -> Result<(), Error> {
        use ScalarOp as S;
        use VectorOp as V;
        let export = a.export;
        let vmask = if export {
            a.vector_write_mask & !a.scalar_write_mask
        } else {
            a.vector_write_mask
        };
        let smask = if export {
            a.scalar_write_mask & !a.vector_write_mask
        } else {
            a.scalar_write_mask
        };
        let zero_mask = if export && a.scalar_dest_relative {
            0xF & !(a.vector_write_mask | a.scalar_write_mask)
        } else {
            0
        };
        let one_mask = if export {
            a.vector_write_mask & a.scalar_write_mask
        } else {
            0
        };
        let vector_side_effect = matches!(
            a.vector_op,
            V::SetpEqPush
                | V::SetpNePush
                | V::SetpGtPush
                | V::SetpGePush
                | V::KillEq
                | V::KillGt
                | V::KillGe
                | V::KillNe
                | V::MaxA
        );
        let do_vector = vmask != 0 || vector_side_effect;
        let do_scalar = a.scalar_op != S::RetainPrev;
        let writes_any = vmask | smask | zero_mask | one_mask != 0;
        if !do_vector && !do_scalar && !writes_any {
            return Ok(());
        }
        // Resolve destinations first so invalid exports fail early.
        let export_target = if export {
            Some(self.export_target(a.vector_dest)?)
        } else {
            None
        };
        if let Some(v) = a.predicate {
            self.line(&format!("if (p0 == {v}) {{"));
        } else {
            self.line("{");
        }
        // All operands are read before either operation writes anything.
        if do_vector {
            for i in 0..a.vector_op.operand_count() {
                let e = self.vec_src(a, i);
                self.line(&format!("let v{i} = {e};"));
            }
        }
        match a.scalar_op.operand_count() {
            1 => {
                let (sa, sb) = self.scalar_src(a);
                self.line(&format!("let sa = {sa};"));
                self.line(&format!("let sb = {sb};"));
            }
            2 => {
                let s = a.src[2];
                let c = self.const_ref(s.reg, a.src_const_relative(3), a.const_relative_a0);
                let fix = |mut e: String| {
                    if a.abs_constants {
                        e = format!("abs({e})");
                    }
                    if s.negate {
                        e = format!("(-{e})");
                    }
                    e
                };
                let sa = fix(format!("{c}.{}", comp(alu_swizzle_component(s.swizzle, 3))));
                let sb = fix(format!(
                    "r[{}].{}",
                    a.scalar_const_op_temp_reg(),
                    comp(alu_swizzle_component(s.swizzle, 0))
                ));
                self.line(&format!("let sa = {sa};"));
                self.line(&format!("let sb = {sb};"));
            }
            _ => {}
        }

        if do_vector {
            let cmp = |op: V| match op {
                V::Seq | V::CndEq | V::SetpEqPush | V::KillEq => "==",
                V::Sgt | V::CndGt | V::SetpGtPush | V::KillGt => ">",
                V::Sge | V::CndGe | V::SetpGePush | V::KillGe => ">=",
                _ => "!=",
            };
            let expr = match a.vector_op {
                V::Add => "v0 + v1".to_string(),
                V::Mul => "mulz(v0, v1)".into(),
                V::Max => "vmax(v0, v1)".into(),
                V::Min => "vmin(v0, v1)".into(),
                V::Seq | V::Sgt | V::Sge | V::Sne => {
                    format!(
                        "select(vec4<f32>(0.0), vec4<f32>(1.0), v0 {} v1)",
                        cmp(a.vector_op)
                    )
                }
                V::Frc => "fract(v0)".into(),
                V::Trunc => "trunc(v0)".into(),
                V::Floor => "floor(v0)".into(),
                V::Mad => "mulz(v0, v1) + v2".into(),
                V::CndEq | V::CndGe | V::CndGt => {
                    format!("select(v2, v1, v0 {} vec4<f32>(0.0))", cmp(a.vector_op))
                }
                V::Dp4 => "vec4<f32>(dot_p.x + dot_p.y + dot_p.z + dot_p.w)".into(),
                V::Dp3 => "vec4<f32>(dot_p.x + dot_p.y + dot_p.z)".into(),
                V::Dp2Add => "vec4<f32>(dot_p.x + dot_p.y + v2.x)".into(),
                V::Cube => "cube(v0)".into(),
                V::Max4 => "vec4<f32>(max(max(max(v0.x, v0.y), v0.z), v0.w))".into(),
                V::SetpEqPush | V::SetpNePush | V::SetpGtPush | V::SetpGePush => {
                    let c = cmp(a.vector_op);
                    self.line(&format!("p0 = v0.w == 0.0 && v1.w {c} 0.0;"));
                    format!("vec4<f32>(select(v0.x, -1.0, v0.x == 0.0 && v1.x {c} 0.0) + 1.0)")
                }
                V::KillEq | V::KillGt | V::KillGe | V::KillNe => {
                    self.kill(&format!("(any(v0 {} v1))", cmp(a.vector_op)))?;
                    "vec4<f32>(0.0)".into()
                }
                V::Dst => "vec4<f32>(1.0, mulzs(v0.y, v1.y), v0.z, v1.w)".into(),
                V::MaxA => {
                    self.line("a0 = i32(clamp(floor(v0.w + 0.5), -256.0, 255.0));");
                    "vmax(v0, v1)".into()
                }
            };
            if matches!(a.vector_op, V::Dp4 | V::Dp3 | V::Dp2Add) {
                self.line("let dot_p = mulz(v0, v1);");
            }
            let expr = if a.vector_saturate {
                format!("saturate({expr})")
            } else {
                expr
            };
            self.line(&format!("let vr = {expr};"));
        }

        if do_scalar {
            let cmp = |op: S| match op {
                S::Seqs | S::SetpEq | S::KillsEq => "==",
                S::Sgts | S::SetpGt | S::KillsGt => ">",
                S::Sges | S::SetpGe | S::KillsGe => ">=",
                _ => "!=",
            };
            let expr: String = match a.scalar_op {
                S::Adds => "sa + sb".into(),
                S::AddsPrev => "sa + ps".into(),
                S::Muls => "mulzs(sa, sb)".into(),
                S::MulsPrev => "mulzs(sa, ps)".into(),
                S::MulsPrev2 => format!(
                    "select(-{FLT_MAX}, mulzs(sa, ps), ps != -{FLT_MAX} && abs(ps) <= {FLT_MAX} && abs(sb) <= {FLT_MAX} && sb > 0.0)"
                ),
                S::Maxs => "smax(sa, sb)".into(),
                S::Mins => "smin(sa, sb)".into(),
                S::MaxAs => {
                    self.line("a0 = i32(clamp(floor(sa + 0.5), -256.0, 255.0));");
                    "smax(sa, sb)".into()
                }
                S::MaxAsf => {
                    self.line("a0 = i32(clamp(floor(sa), -256.0, 255.0));");
                    "smax(sa, sb)".into()
                }
                S::Seqs | S::Sgts | S::Sges | S::Snes => {
                    format!("select(0.0, 1.0, sa {} 0.0)", cmp(a.scalar_op))
                }
                S::Frcs => "fract(sa)".into(),
                S::Truncs => "trunc(sa)".into(),
                S::Floors => "floor(sa)".into(),
                S::Exp => "exp2(sa)".into(),
                S::Log => "log2(sa)".into(),
                // Only -inf is clamped (log of 0); +inf stays (Xenia ucode.h kLogc).
                S::Logc => "clamp_neg_inf(log2(sa))".into(),
                S::Rcp => "1.0 / sa".into(),
                S::Rcpc => "clamp_inf(1.0 / sa)".into(),
                S::Rcpf => "zero_inf(1.0 / sa)".into(),
                S::Rsq => "inverseSqrt(sa)".into(),
                S::Rsqc => "clamp_inf(inverseSqrt(sa))".into(),
                S::Rsqf => "zero_inf(inverseSqrt(sa))".into(),
                S::Subs => "sa - sb".into(),
                S::SubsPrev => "sa - ps".into(),
                S::SetpEq | S::SetpNe | S::SetpGt | S::SetpGe => {
                    self.line(&format!("p0 = sa {} 0.0;", cmp(a.scalar_op)));
                    "select(1.0, 0.0, p0)".into()
                }
                S::SetpInv => {
                    self.line("p0 = sa == 1.0;");
                    "select(select(sa, 1.0, sa == 0.0), 0.0, p0)".into()
                }
                S::SetpPop => {
                    self.line("let pop = sa - 1.0;");
                    self.line("p0 = pop <= 0.0;");
                    "select(pop, 0.0, p0)".into()
                }
                S::SetpClr => {
                    self.line("p0 = false;");
                    FLT_MAX.into()
                }
                S::SetpRstr => {
                    self.line("p0 = sa == 0.0;");
                    "select(sa, 0.0, p0)".into()
                }
                S::KillsEq | S::KillsGt | S::KillsGe | S::KillsNe => {
                    self.kill(&format!("(sa {} 0.0)", cmp(a.scalar_op)))?;
                    "0.0".into()
                }
                S::KillsOne => {
                    self.kill("(sa == 1.0)")?;
                    "0.0".into()
                }
                S::Sqrt => "sqrt(sa)".into(),
                S::Sin => "sin(sa)".into(),
                S::Cos => "cos(sa)".into(),
                S::Mulsc0 | S::Mulsc1 => "mulzs(sa, sb)".into(),
                S::Addsc0 | S::Addsc1 => "sa + sb".into(),
                S::Subsc0 | S::Subsc1 => "sa - sb".into(),
                S::RetainPrev => unreachable!(),
            };
            self.line(&format!("let sr: f32 = {expr};"));
            // ps keeps the unsaturated result, as in Xenia.
            self.line("ps = sr;");
        }

        // Writes.
        if export_target.is_none() {
            self.note_write(a.vector_dest, a.vector_dest_relative, vmask & 1 != 0);
            self.note_write(a.scalar_dest, a.scalar_dest_relative, smask & 1 != 0);
        }
        let (vdst, sdst) = match &export_target {
            Some(None) => (None, None),
            Some(Some(t)) => (Some(t.clone()), Some(t.clone())),
            None => (
                Some(temp_ref(a.vector_dest, a.vector_dest_relative)),
                Some(temp_ref(a.scalar_dest, a.scalar_dest_relative)),
            ),
        };
        if let Some(d) = vdst {
            for c in 0..4 {
                if vmask & (1 << c) != 0 {
                    self.line(&format!("{d}.{0} = vr.{0};", comp(c)));
                }
            }
        }
        if let Some(d) = sdst {
            let val = if a.scalar_saturate {
                "saturate(ps)"
            } else {
                "ps"
            };
            for c in 0..4 {
                if smask & (1 << c) != 0 {
                    self.line(&format!("{d}.{} = {val};", comp(c)));
                }
            }
            if export {
                for c in 0..4 {
                    if zero_mask & (1 << c) != 0 {
                        self.line(&format!("{d}.{} = 0.0;", comp(c)));
                    } else if one_mask & (1 << c) != 0 {
                        self.line(&format!("{d}.{} = 1.0;", comp(c)));
                    }
                }
            }
        }
        // An eM written (even partly) is exported at the next flush.
        let data = EXPORT_DATA_FIRST..=EXPORT_DATA_LAST;
        if self.memexport && export && data.contains(&a.vector_dest) && writes_any {
            let bit = 1 << (a.vector_dest - EXPORT_DATA_FIRST);
            self.line(&format!("xe_em_written |= {bit}u;"));
        }
        self.line("}");
        Ok(())
    }

    /// Stores `v` (a vec4) into a fetch destination by its 3-bit swizzle.
    fn fetch_store(&mut self, dest: u32, rel: bool, swizzle: u32) {
        self.note_write(dest, rel, swizzle & 7 != 7);
        let d = temp_ref(dest, rel);
        for c in 0..4 {
            let src = match (swizzle >> (3 * c)) & 7 {
                s @ 0..=3 => format!("v.{}", comp(s)),
                5 => "1.0".into(),
                7 => continue,
                // 4 is 0.0; Xenia also treats the invalid 6 as 0.0.
                _ => "0.0".into(),
            };
            self.line(&format!("{d}.{} = {src};", comp(c)));
        }
    }

    fn vfetch(&mut self, f: &VertexFetch) -> Result<(), Error> {
        let (fc, _, _) = if f.mini {
            self.has_mini = true;
            *self.live_fulls.last().ok_or_else(|| {
                Error::Malformed("vfetch_mini without a preceding vfetch_full".into())
            })?
        } else {
            let vertex_index = self.stage == ShaderStage::Vertex
                && f.src == 0
                && !f.src_relative
                && f.src_swizzle == 0
                && !self.r0x_written;
            let full = (f.fetch_const, f.stride, f.stride == 0 || vertex_index);
            if f.predicate.is_none() && !self.cond_exec && !self.forward_jump {
                self.live_fulls.clear();
            }
            self.live_fulls.retain(|&l| l != full);
            self.live_fulls.push(full);
            full
        };
        let (words, comps) = vertex_format_decode(f)?;
        self.info.uses_vertex_fetch = true;
        let (first, end) = (f.offset, f.offset + words as i32);
        let sources = if f.mini {
            self.live_fulls.clone()
        } else {
            vec![*self.live_fulls.last().expect("pushed above")]
        };
        for (fc, stride, bounded) in sources {
            self.info.vertex_fetch_consts |= 1u128 << fc;
            let reach = &mut self.info.vertex_fetch_reach;
            match reach
                .iter_mut()
                .find(|r| (r.fetch_const, r.stride, r.bounded) == (fc, stride, bounded))
            {
                Some(r) => (r.first, r.end) = (r.first.min(first), r.end.max(end)),
                None => reach.push(VertexFetchReach {
                    fetch_const: fc,
                    stride,
                    bounded,
                    first,
                    end,
                }),
            }
        }
        if let Some(v) = f.predicate {
            self.line(&format!("if (p0 == {v}) {{"));
        } else {
            self.line("{");
        }
        if !f.mini {
            // Physical dword address, as Xenia masks fetch addresses (0x1FFFFFFF bytes).
            let mut addr = format!("i32(({} >> 2u) & 0x07FFFFFFu)", fetch_dword(fc * 2));
            if f.stride != 0 {
                let round = if f.index_rounded { " + 0.5" } else { "" };
                let src = temp_ref(f.src, f.src_relative);
                self.line(&format!(
                    "let idx = i32(floor({src}.{}{round}));",
                    comp(f.src_swizzle)
                ));
                let _ = write!(addr, " + idx * {}", f.stride);
            }
            let rebase = format!("xe_rebase({}u)[{}u]", fc / 4, fc % 4);
            self.line(&format!("vf_addr = {addr} + {rebase};"));
        }
        self.line(&format!("let e = {} & 3u;", fetch_dword(fc * 2 + 1)));
        for w in 0..words {
            self.line(&format!(
                "let w{w} = vword(vf_addr + {}, e);",
                f.offset + w as i32
            ));
        }
        let mut v: Vec<String> = comps;
        if f.exp_adjust != 0 {
            let scale = flit(2f32.powi(f.exp_adjust));
            v = v.into_iter().map(|c| format!("({c}) * {scale}")).collect();
        }
        v.resize(4, "0.0".into());
        self.line(&format!("let v = vec4<f32>({});", v.join(", ")));
        self.fetch_store(f.dest, f.dest_relative, f.dest_swizzle);
        self.line("}");
        Ok(())
    }

    /// The texture instructions that only move values: setTexLOD,
    /// setGradientH/V and getGradients, as Xenia's
    /// ProcessTextureFetchInstruction handles them.
    fn texture_register_op(&mut self, t: &TextureFetch) -> Result<(), Error> {
        if t.op == TextureOp::GetGradients && self.stage != ShaderStage::Pixel {
            return Self::unsupported("getGradients outside a pixel shader");
        }
        if let Some(v) = t.predicate {
            self.line(&format!("if (p0 == {v}) {{"));
        } else {
            self.line("{");
        }
        let src = temp_ref(t.src, t.src_relative);
        let sw = |n: u32| -> String {
            (0..n)
                .map(|c| comp((t.src_swizzle >> (2 * c)) & 3))
                .collect()
        };
        match t.op {
            TextureOp::SetLod => self.line(&format!("tf_lod = {src}.{};", sw(1))),
            TextureOp::SetGradientsHorz => self.line(&format!("tf_grad_h = {src}.{};", sw(3))),
            TextureOp::SetGradientsVert => self.line(&format!("tf_grad_v = {src}.{};", sw(3))),
            _ => {
                // Coarse derivatives in Xenia's order: x = ddx(s0),
                // y = ddy(s0), z = ddx(s1), w = ddy(s1).
                self.line(&format!("let g = {src}.{};", sw(2)));
                self.line(
                    "let v = vec4<f32>(dpdxCoarse(g.x), dpdyCoarse(g.x), dpdxCoarse(g.y), dpdyCoarse(g.y));",
                );
                self.fetch_store(t.dest, t.dest_relative, t.dest_swizzle);
            }
        }
        self.line("}");
        Ok(())
    }

    /// getWeights: the bilinear weights a fetch at the coordinates would
    /// blend with, as Xenia's translators compute them: each coordinate in
    /// guest texels (unnormalized ones already are), plus the instruction
    /// offset, less half a texel, fractional part. Like Xenia it ignores the
    /// LOD and the filters: w (the mip weight) is 0 and the weights are those
    /// of the base level. The fetch samples nothing, so the slot is not bound.
    fn texture_weights(&mut self, t: &TextureFetch) -> Result<(), Error> {
        let n = t.slot;
        let (count, size) = match t.dim {
            TextureDim::D1 | TextureDim::D2 => {
                self.size_prelude = true;
                let size = format!(
                    "xe_tfetch_size({}, {})",
                    fetch_dword(n * 6 + 2),
                    fetch_dword(n * 6 + 5)
                );
                if t.dim == TextureDim::D1 {
                    (1, format!("{size}.x"))
                } else {
                    (2, size)
                }
            }
            TextureDim::D3OrStacked => {
                self.size_prelude = true;
                self.volume_prelude = true;
                let size = format!(
                    "xe_tfetch_size_3d({}, {}, {})",
                    fetch_dword(n * 6 + 1),
                    fetch_dword(n * 6 + 2),
                    fetch_dword(n * 6 + 5)
                );
                (3, size)
            }
            // shortcut: cube weights need the face coordinates the cube
            // fetch work defines; add them with cube fetches.
            TextureDim::Cube => return Self::unsupported("getWeights of a cube texture"),
        };
        if let Some(v) = t.predicate {
            self.line(&format!("if (p0 == {v}) {{"));
        } else {
            self.line("{");
        }
        let mut texels = Self::fetch_coord(t, count);
        if !t.unnormalized {
            texels = format!("({texels}) * {size}");
        }
        // Offsets are in half texels; the half texel off makes the fraction
        // the linear filter's weight of the second texel.
        let shift: Vec<String> = (0..count as usize)
            .map(|c| flit(t.offset[c] as f32 * 0.5 - 0.5))
            .collect();
        let w = if count == 1 {
            format!("fract({texels} + {})", shift[0])
        } else {
            format!("fract({texels} + vec{count}<f32>({}))", shift.join(", "))
        };
        let pad = ["0.0"].repeat(4 - count as usize).join(", ");
        self.line(&format!("let v = vec4<f32>({w}, {pad});"));
        self.fetch_store(t.dest, t.dest_relative, t.dest_swizzle);
        self.line("}");
        Ok(())
    }

    fn tfetch(&mut self, t: &TextureFetch) -> Result<(), Error> {
        match t.op {
            TextureOp::Fetch => {}
            TextureOp::SetLod
            | TextureOp::SetGradientsHorz
            | TextureOp::SetGradientsVert
            | TextureOp::GetGradients => return self.texture_register_op(t),
            TextureOp::GetWeights => return self.texture_weights(t),
            _ => return Self::unsupported(format!("texture instruction {:?}", t.op)),
        }
        let (volume, cube) = match t.dim {
            TextureDim::D2 => (false, false),
            TextureDim::D3OrStacked => (true, false),
            TextureDim::Cube => (false, true),
            // shortcut: 1D fetches fail, so their draws are skipped;
            // translate them when a title needs them.
            TextureDim::D1 => {
                return Self::unsupported(
                    "1D texture fetch (only 2D, 3D, stacked and cube are handled)",
                )
            }
        };
        // As Xenia: register gradients only count with computed LOD; they
        // also give the vertex stage a computed LOD.
        let grad_lod = t.use_computed_lod && t.use_register_gradients;
        let n = t.slot;
        let slot_bit = 1 << n;
        if self.info.textures_used & slot_bit != 0
            && ((self.info.textures_3d_or_stacked & slot_bit != 0) != volume
                || (self.info.textures_cube & slot_bit != 0) != cube)
        {
            return Self::unsupported(format!(
                "texture slot {n} fetched as more than one of 2D, 3D or stacked, and cube"
            ));
        }
        // shortcut: the volume filters reach only the blend between a stacked
        // texture's slices (see volume_sample); the sampler filters a 3D
        // texture's depth as its width. Key samplers on them if a title
        // filters depth apart from width.
        let filters = [t.mag_filter, t.min_filter, t.mip_filter, t.aniso_filter].map(|f| f as u8);
        let filters = (filters != [3, 3, 3, 7]).then_some(filters);
        let slot = &mut self.info.texture_filters[n as usize];
        if self.info.textures_used & slot_bit == 0 {
            *slot = filters;
        } else if *slot != filters {
            self.info.texture_filter_conflicts |= slot_bit;
        }
        self.info.textures_used |= slot_bit;
        if volume {
            self.info.textures_3d_or_stacked |= slot_bit;
        }
        if cube {
            self.info.textures_cube |= slot_bit;
        }
        if let Some(v) = t.predicate {
            self.line(&format!("if (p0 == {v}) {{"));
        } else {
            self.line("{");
        }
        if volume {
            self.volume_coord(t);
        } else if cube {
            self.cube_coord(t);
        } else {
            self.plane_coord(t);
        }
        // LOD bias: the fetch constant's (dword 4 bits 12..21, signed, 1/32
        // steps; Xenia xenos.h xe_gpu_texture_fetch_t), the register LOD if
        // used, then the instruction's (1/16 steps), as
        // spirv_shader_translator_fetch.cc adds them.
        self.line(&format!(
            "let lod = f32(extractBits(bitcast<i32>({}), 12u, 10u)) / 32.0{} + {};",
            fetch_dword(n * 6 + 4),
            if t.use_register_lod { " + tf_lod" } else { "" },
            flit(t.lod_bias as f32 / 16.0)
        ));
        if grad_lod
            || t.use_register_lod
            || !(t.use_computed_lod && self.stage == ShaderStage::Pixel)
        {
            self.info.texture_explicit_lod |= slot_bit;
        }
        if t.lod_bias != 0 {
            self.info.texture_lod_bias |= slot_bit;
        }
        let pixel = self.stage == ShaderStage::Pixel;
        // The sampling call of `tex` at `coords`; register gradients are
        // `grad` and, with coordinates in texels, are divided by `size`.
        let sample = |tex: &str, coords: &str, (h, v): (&str, &str), size: &str| {
            if grad_lod {
                // Register gradients scaled by 2^lod (Xenia's gradient form
                // of the bias), normalized when the coordinates are in texels.
                let norm = if t.unnormalized {
                    format!(" / {size}")
                } else {
                    String::new()
                };
                format!(
                    "textureSampleGrad({tex}, samp{n}, {coords}, {h} * exp2(lod){norm}, {v} * exp2(lod){norm})"
                )
            } else if t.use_computed_lod && pixel {
                format!("textureSampleBias({tex}, samp{n}, {coords}, lod)")
            } else {
                // No derivatives in the vertex stage; without computed LOD
                // the bias is the LOD.
                format!("textureSampleLevel({tex}, samp{n}, {coords}, lod)")
            }
        };
        let sampled = if volume {
            self.volume_sample(t, &sample);
            "tv".to_string()
        } else if cube {
            // Register gradients in face coordinates (1..2 across a face)
            // turned into steps of the direction, as `dir` is made.
            let h = "xe_cube_dir(2.0 * tf_grad_h.xy, uvw.z, 0.0)";
            let v = "xe_cube_dir(2.0 * tf_grad_v.xy, uvw.z, 0.0)";
            sample(&format!("tex{n}"), "dir", (h, v), "")
        } else {
            sample(
                &format!("tex{n}"),
                "uv",
                ("tf_grad_h.xy", "tf_grad_v.xy"),
                "size",
            )
        };
        self.line(&format!(
            "let v = xe_tfetch_sign_bias({sampled}, {}, {});",
            fetch_dword(n * 6),
            fetch_dword(n * 6 + 3)
        ));
        self.fetch_store(t.dest, t.dest_relative, t.dest_swizzle);
        self.line("}");
        Ok(())
    }

    /// The source swizzle's first `count` components of a texture fetch's
    /// coordinate register.
    fn fetch_coord(t: &TextureFetch, count: u32) -> String {
        let sw: String = (0..count)
            .map(|c| comp((t.src_swizzle >> (2 * c)) & 3))
            .collect();
        format!("{}.{sw}", temp_ref(t.src, t.src_relative))
    }

    /// Writes `uv`, a 2D fetch's normalized coordinates (and `size`, the
    /// guest size, when the fetch needs it).
    fn plane_coord(&mut self, t: &TextureFetch) {
        let n = t.slot;
        let mut coord = Self::fetch_coord(t, 2);
        let needs_size = t.unnormalized || t.offset[0] != 0 || t.offset[1] != 0;
        if needs_size {
            self.line(&format!(
                "let size = xe_tfetch_size({}, {});",
                fetch_dword(n * 6 + 2),
                fetch_dword(n * 6 + 5)
            ));
        }
        if t.unnormalized {
            coord = format!("({coord}) / size");
        }
        if t.offset[0] != 0 || t.offset[1] != 0 {
            // The offset is in texels of the texture as the host holds it: a
            // resolve kept at the drawing scale is a whole multiple of its
            // guest size, and a pass drawn at that scale then samples its
            // neighbours as the console does at 1x (half-texel offsets blend
            // the centre texel in) instead of `scale` host texels away.
            self.line(&format!(
                "let tsize = xe_host_texels(size, textureDimensions(tex{n}));"
            ));
            coord = format!(
                "{coord} + vec2<f32>({}, {}) / tsize",
                flit(t.offset[0] as f32 * 0.5),
                flit(t.offset[1] as f32 * 0.5)
            );
        }
        self.line(&format!("let uv = {coord};"));
    }

    /// Writes `size`, the guest width, height and depth, and `uvw`, the
    /// normalized coordinates of a 3D-or-stacked fetch, with offsets in
    /// guest texels.
    // shortcut: a 2D texture this fetches that the drawer holds at the
    // drawing scale (a kept resolve; stacked and 3D ones never are) steps
    // its offsets by `scale` host texels, where plane_coord steps one; size
    // them with xe_host_texels if a title offsets such a fetch.
    fn volume_coord(&mut self, t: &TextureFetch) {
        let n = t.slot;
        self.line(&format!(
            "let size = xe_tfetch_size_3d({}, {}, {});",
            fetch_dword(n * 6 + 1),
            fetch_dword(n * 6 + 2),
            fetch_dword(n * 6 + 5)
        ));
        let mut coord = Self::fetch_coord(t, 3);
        if t.unnormalized {
            coord = format!("({coord}) / size");
        }
        if t.offset != [0; 3] {
            let [x, y, z] = t.offset.map(|o| flit(o as f32 * 0.5));
            coord = format!("{coord} + vec3<f32>({x}, {y}, {z}) / size");
        }
        self.line(&format!("let uvw = {coord};"));
    }

    /// Writes `uvw`, a cube fetch's face coordinates (s and t, 1..2 across
    /// the face, as the cube instruction's results scaled by the major axis
    /// and offset by 1.5 give them) and face index, and `dir`, the direction
    /// `texture_cube` samples ([`CUBE_TFETCH_PRELUDE`]).
    // shortcut: unnormalized coordinates and offsets of a cube fetch are
    // ignored, as no title is known to use them; Xenia scales them by the
    // face size.
    fn cube_coord(&mut self, t: &TextureFetch) {
        self.line(&format!("let uvw = {};", Self::fetch_coord(t, 3)));
        self.line("let dir = xe_cube_dir(uvw.xy * 2.0 - 3.0, uvw.z, 1.0);");
    }

    /// Writes `tv`, the texels a 3D-or-stacked fetch samples with `sample`
    /// (see [`Self::tfetch`]): from `tex3d<n>` when the fetch constant is
    /// 3D, else from the slices of `tex<n>` that `xe_stacked_layers` picks.
    fn volume_sample(&mut self, t: &TextureFetch, sample: &Sample) {
        let n = t.slot;
        // shortcut: the slices blend by the magnification volume filter,
        // also when minifying (WGSL cannot query the LOD that picks one);
        // pick by an estimated LOD if a title sets the two apart.
        let linear = match t.vol_mag_filter {
            FILTER_FROM_FETCH_CONSTANT => {
                format!("extractBits({}, 0u, 1u) == 1u", fetch_dword(n * 6 + 4))
            }
            f => (f == FILTER_LINEAR).to_string(),
        };
        self.line("var tv: vec4<f32>;");
        self.line(&format!(
            "if (xe_tfetch_is_3d({})) {{",
            fetch_dword(n * 6 + 5)
        ));
        // The sampler's filter blends depth slices too: a point volume
        // filter reads the centre of the slice the coordinate is in.
        let centre = "(floor(uvw.z * size.z) + 0.5) / size.z";
        self.line(&match linear.as_str() {
            "true" => "let uvw_3d = uvw;".to_string(),
            "false" => format!("let uvw_3d = vec3<f32>(uvw.xy, {centre});"),
            l => format!("let uvw_3d = vec3<f32>(uvw.xy, select({centre}, uvw.z, {l}));"),
        });
        let solid = sample(
            &format!("tex3d{n}"),
            "uvw_3d",
            ("tf_grad_h", "tf_grad_v"),
            "size",
        );
        self.line(&format!("tv = {solid};"));
        self.line("} else {");
        self.line(&format!(
            "let layers = xe_stacked_layers(uvw.z, size.z, {linear});"
        ));
        let slice = |layer: char| {
            let coords = format!("uvw.xy, i32(layers.{layer})");
            let grad = ("tf_grad_h.xy", "tf_grad_v.xy");
            sample(&format!("tex{n}"), &coords, grad, "size.xy")
        };
        // A point volume filter in the instruction reads one slice: the
        // second sample would only be mixed in at weight 0.
        if t.vol_mag_filter != FILTER_FROM_FETCH_CONSTANT && t.vol_mag_filter != FILTER_LINEAR {
            self.line(&format!("tv = {};", slice('x')));
        } else {
            self.line(&format!(
                "tv = mix({}, {}, layers.z);",
                slice('x'),
                slice('y')
            ));
        }
        self.line("}");
    }

    fn finish(&self, cf_count: u32, max_steps: u32) -> String {
        let mut s = String::new();
        if self.stage == ShaderStage::Pixel {
            // The pc-switch dispatch is never uniform control flow as far as
            // WGSL can tell, so implicit-LOD sampling needs this.
            s.push_str("diagnostic(off, derivative_uniformity);\n\n");
        }
        let _ = writeln!(s, "const FLT_MAX: f32 = {FLT_MAX};\n");
        s.push_str(PRELUDE);
        let record = self.group0 == Group0::Record;
        if record {
            s.push_str(&record_consts_wgsl());
        } else {
            s.push_str(DYNAMIC_CONSTS);
        }
        if let Some(bound) = self.info.float_consts_bound() {
            let binding = match self.stage {
                ShaderStage::Vertex => VERTEX_FLOAT_CONSTS_BINDING,
                ShaderStage::Pixel => PIXEL_FLOAT_CONSTS_BINDING,
            };
            let count: u32 = bound.iter().map(|w| w.count_ones()).sum();
            if record {
                let base = match self.stage {
                    ShaderStage::Vertex => 'x',
                    ShaderStage::Pixel => 'y',
                };
                let _ = write!(
                    s,
                    "
// The {count} float constants the stage reads, in ascending order.
fn xe_fc(i: u32) -> vec4<f32> {{
    return bitcast<vec4<f32>>(xe_quads[xe_rec[1].{base} + i]);
}}
"
                );
            } else {
                let _ = write!(
                    s,
                    "
// The float constants the stage reads, in ascending order.
@group(0) @binding({binding}) var<uniform> fc: array<vec4<f32>, {count}>;

fn xe_fc(i: u32) -> vec4<f32> {{
    return fc[i];
}}
"
                );
            }
            // Where each constant read by an absolute index is in `fc`.
            let is = |m: &[u64; 4], i: u32| m[(i / 64) as usize] >> (i % 64) & 1 != 0;
            let bound_ones = (0..256u32).filter(|&i| is(&bound, i));
            for (at, i) in bound_ones.enumerate() {
                if is(&self.info.float_consts_mask, i) {
                    let _ = writeln!(s, "const FC{i}: u32 = {at}u;");
                }
            }
        }
        if self.info.float_consts_dynamic {
            s.push_str(
                "
// Float constant by dynamic index; out of range reads 0.
fn cnst(i: i32) -> vec4<f32> {
    if (i < 0 || i > 255) {
        return vec4<f32>(0.0);
    }
    return xe_fc(u32(i));
}
",
            );
        }
        if self.info.uses_vertex_fetch || self.memexport {
            s.push_str(SWAP32_PRELUDE);
        }
        if self.info.uses_vertex_fetch {
            s.push_str(if record { RECORD_GUEST } else { DYNAMIC_GUEST });
            s.push_str(GUEST_PRELUDE);
        }
        if self.memexport {
            s.push_str(MEMEXPORT_PRELUDE);
            s.push_str(if record {
                "\nfn xe_index(i: u32) -> u32 {\n    return xe_words[xe_rec[0].w + i];\n}\n"
            } else {
                "\n@group(0) @binding(3) var<storage, read> xe_indices: array<u32>;\n\nfn xe_index(i: u32) -> u32 {\n    return xe_indices[i];\n}\n"
            });
        }
        if self.info.textures_used != 0 || self.size_prelude {
            s.push_str(TFETCH_PRELUDE);
        }
        if self.info.textures_3d_or_stacked != 0 || self.volume_prelude {
            s.push_str(VOLUME_TFETCH_PRELUDE);
        }
        if self.info.textures_cube != 0 {
            s.push_str(CUBE_TFETCH_PRELUDE);
        }
        for n in 0..32 {
            if self.info.textures_used & (1 << n) != 0 {
                let volume = self.info.textures_3d_or_stacked & (1 << n) != 0;
                let kind = if volume {
                    "texture_2d_array"
                } else if self.info.textures_cube & (1 << n) != 0 {
                    "texture_cube"
                } else {
                    "texture_2d"
                };
                let _ = write!(
                    s,
                    "\n@group(1) @binding({}) var tex{n}: {kind}<f32>;\n@group(1) @binding({}) var samp{n}: sampler;\n",
                    2 * n,
                    2 * n + 1
                );
                if volume {
                    let binding = TEXTURE_3D_BINDING + n;
                    let _ = writeln!(
                        s,
                        "@group(1) @binding({binding}) var tex3d{n}: texture_3d<f32>;"
                    );
                }
            }
        }
        s.push('\n');
        let (entry, ret) = match self.stage {
            ShaderStage::Vertex if self.memexport => {
                // The exports are all it does: the outputs go nowhere.
                s.push_str("var<private> o_pos: vec4<f32>;\nvar<private> o_interp: array<vec4<f32>, 16>;\n\n");
                let mut entry = format!(
                    "@compute @workgroup_size({MEMEXPORT_WORKGROUP})
fn {MEMEXPORT_ENTRY}(@builtin(global_invocation_id) xe_id: vec3<u32>) {{
    if (xe_id.x >= atomicLoad(&xe_mx[1])) {{
        return;
    }}
"
                );
                if record {
                    entry.push_str("    xe_rec_load(atomicLoad(&xe_mx[2]));\n");
                }
                entry.push_str(
                    "    let vertex_index = xe_index(xe_id.x);
    if (vertex_index == 0xFFFFFFFFu) {
        return;
    }
    r[0].x = f32((vertex_index + xe_vertex_base()) & 0xFFFFFFu);
",
                );
                (entry, "    xe_mx_flush();\n".to_string())
            }
            ShaderStage::Vertex => {
                s.push_str("var<private> o_pos: vec4<f32>;\nvar<private> o_interp: array<vec4<f32>, 16>;\n\n");
                s.push_str("struct VsOut {\n    @builtin(position) pos: vec4<f32>,\n");
                if record {
                    let _ = writeln!(
                        s,
                        "    @location({RECORD_LOCATION}) @interpolate(flat) xe_rec_at: u32,"
                    );
                }
                for i in 0..16 {
                    if self.info.interpolators_written & (1 << i) != 0 {
                        let _ = writeln!(s, "    @location({i}) o{i}: vec4<f32>,");
                    }
                }
                s.push_str("}\n\n");
                let mut ret = "    var out: VsOut;\n    out.pos = o_pos;\n".to_string();
                for i in 0..16 {
                    if self.info.interpolators_written & (1 << i) != 0 {
                        let _ = writeln!(ret, "    out.o{i} = o_interp[{i}];");
                    }
                }
                if record {
                    ret.push_str("    out.xe_rec_at = xe_rec[1].w;\n");
                }
                ret.push_str("    return out;\n");
                let mut entry = if record {
                    RECORD_VS_ENTRY
                } else {
                    DYNAMIC_VS_ENTRY
                }
                .to_string();
                entry
                    .push_str("    r[0].x = f32((vertex_index + xe_vertex_base()) & 0xFFFFFFu);\n");
                (entry, ret)
            }
            ShaderStage::Pixel => {
                s.push_str("var<private> o_col: array<vec4<f32>, 4>;\n");
                if self.info.writes_depth {
                    s.push_str("var<private> o_depth: vec4<f32>;\n");
                }
                s.push('\n');
                let reads = self.info.interpolators_read;
                let pg = self.param_gen;
                let has_input = reads != 0 || pg.is_some() || record;
                if pg.is_some() {
                    s.push_str(
                        "// Host pixels per guest pixel on each axis; 1 draws at guest resolution.\noverride xe_scale: f32 = 1.0;\n\n",
                    );
                }
                if has_input {
                    s.push_str("struct PsIn {\n");
                    if record {
                        let _ = writeln!(
                            s,
                            "    @location({RECORD_LOCATION}) @interpolate(flat) xe_rec_at: u32,"
                        );
                    }
                    for i in 0..16 {
                        if reads & (1 << i) != 0 {
                            let _ = writeln!(s, "    @location({i}) i{i}: vec4<f32>,");
                        }
                    }
                    if let Some(p) = pg {
                        s.push_str("    @builtin(position) xe_frag_coord: vec4<f32>,\n");
                        if p.primitive == ParamGenPrimitive::Polygon {
                            s.push_str("    @builtin(front_facing) xe_front_facing: bool,\n");
                        }
                    }
                    s.push_str("}\n\n");
                }
                let cols = self.info.colour_targets_written;
                let has_output = cols != 0 || self.info.writes_depth;
                let mut ret = String::new();
                if has_output {
                    s.push_str("struct PsOut {\n");
                    ret.push_str("    var out: PsOut;\n");
                    for i in 0..4 {
                        if cols & (1 << i) != 0 {
                            let _ = writeln!(s, "    @location({i}) c{i}: vec4<f32>,");
                            let _ = writeln!(ret, "    out.c{i} = o_col[{i}];");
                        }
                    }
                    if self.info.writes_depth {
                        // shortcut: no 20e4 rounding of the exported depth
                        // (Xenia's float24 conversion); add it if depth
                        // tests against a kD24FS8 target flicker.
                        s.push_str(DEPTH_MEMBER);
                        ret.push_str(DEPTH_STORE);
                    }
                    s.push_str("}\n\n");
                    ret.push_str("    return out;\n");
                }
                let mut entry = format!(
                    "@fragment\nfn ps_main({}){} {{\n",
                    if has_input { "input: PsIn" } else { "" },
                    if has_output { " -> PsOut" } else { "" }
                );
                if record {
                    entry.push_str("    xe_rec_load(input.xe_rec_at);\n");
                }
                for i in 0..16 {
                    if reads & (1 << i) != 0 {
                        let _ = writeln!(entry, "    r[{i}] = input.i{i};");
                    }
                }
                if let Some(p) = pg {
                    entry.push_str(&param_gen_wgsl(p));
                }
                (entry, ret)
            }
        };
        s.push_str(&entry);
        let _ = write!(
            s,
            "    var pc: u32 = 0u;
    var steps: u32 = 0u;
    loop {{
        if (pc >= {cf_count}u || steps >= {max_steps}u) {{
            break;
        }}
        steps += 1u;
        switch pc {{
{}        default: {{
            pc = 0xFFFFFFFFu;
        }}
        }}
    }}
{ret}}}
",
            self.body
        );
        s
    }
}

/// Words to load and the per-component f32 expressions (over `w0..w3`) for
/// a vertex fetch's format.
fn vertex_format_decode(f: &VertexFetch) -> Result<(u32, Vec<String>), Error> {
    type F = VertexFormat;
    let fields: &[(u32, u32, u32)] = match f.format {
        F::F8_8_8_8 => &[(0, 0, 8), (0, 8, 8), (0, 16, 8), (0, 24, 8)],
        F::F2_10_10_10 => &[(0, 0, 10), (0, 10, 10), (0, 20, 10), (0, 30, 2)],
        F::F10_11_11 => &[(0, 0, 11), (0, 11, 11), (0, 22, 10)],
        F::F11_11_10 => &[(0, 0, 10), (0, 10, 11), (0, 21, 11)],
        F::F16_16 => &[(0, 0, 16), (0, 16, 16)],
        F::F16_16_16_16 => &[(0, 0, 16), (0, 16, 16), (1, 0, 16), (1, 16, 16)],
        F::F16_16_FLOAT | F::F16_16_16_16_FLOAT => {
            let n = f.format.component_count().unwrap_or(0);
            let comps = (0..n)
                .map(|i| format!("half(extractBits(w{}, {}u, 16u))", i / 2, 16 * (i % 2)))
                .collect();
            return Ok((n / 2, comps));
        }
        F::F32_FLOAT | F::F32_32_FLOAT | F::F32_32_32_FLOAT | F::F32_32_32_32_FLOAT => {
            let n = f.format.component_count().unwrap_or(0);
            return Ok((n, (0..n).map(|i| format!("bitcast<f32>(w{i})")).collect()));
        }
        F::F32 | F::F32_32 | F::F32_32_32_32 => {
            let n = f.format.component_count().unwrap_or(0);
            let comps = (0..n)
                .map(|i| {
                    let x = if f.signed {
                        format!("f32(bitcast<i32>(w{i}))")
                    } else {
                        format!("f32(w{i})")
                    };
                    match (f.normalized, f.signed, f.signed_rf_no_zero) {
                        (false, _, _) => x,
                        (true, false, _) => format!("{x} * {}", flit(1.0 / 4294967295.0)),
                        (true, true, false) => format!("{x} * {}", flit(1.0 / 2147483647.0)),
                        (true, true, true) => format!(
                            "{x} * {} + {}",
                            flit(1.0 / 2147483647.5),
                            flit(0.5 / 2147483647.5)
                        ),
                    }
                })
                .collect();
            return Ok((n, comps));
        }
        other => return Err(Error::Unsupported(format!("vertex format {}", other.0))),
    };
    let words = fields.iter().map(|&(w, _, _)| w + 1).max().unwrap_or(1);
    let comps = fields
        .iter()
        .map(|&(w, off, width)| {
            let x = if f.signed {
                format!("f32(extractBits(bitcast<i32>(w{w}), {off}u, {width}u))")
            } else {
                format!("f32(extractBits(w{w}, {off}u, {width}u))")
            };
            if !f.normalized {
                return x;
            }
            if !f.signed {
                return format!("{x} * {}", flit(1.0 / ((1u64 << width) - 1) as f32));
            }
            let max = ((1u32 << (width - 1)) - 1) as f32;
            if f.signed_rf_no_zero {
                let s = 1.0 / (max + 0.5);
                format!("{x} * {} + {}", flit(s), flit(0.5 * s))
            } else {
                format!("max({x} * {}, -1.0)", flit(1.0 / max))
            }
        })
        .collect();
    Ok((words, comps))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The drawer reads the export log by the published layout constants;
    /// the prelude writes entries at hand-written word offsets.
    #[test]
    fn memexport_log_matches_the_prelude_layout() {
        let at = format!("let w = {MEMEXPORT_HEADER_WORDS}u + {MEMEXPORT_ENTRY_WORDS}u * e;");
        assert!(MEMEXPORT_PRELUDE.contains(&at));
    }

    /// The record form reads `Consts` members at hand-written quads; they
    /// must be where the dynamic form's uniform struct puts them.
    #[test]
    fn consts_quads_match_the_prelude_layout() {
        let end = PRELUDE.find("}\n").expect("Consts ends") + 2;
        let module = naga::front::wgsl::parse_str(&PRELUDE[..end]).expect("Consts parses");
        let consts = module
            .types
            .iter()
            .find(|(_, t)| t.name.as_deref() == Some("Consts"))
            .expect("Consts declared")
            .1;
        let naga::TypeInner::Struct { members, .. } = &consts.inner else {
            panic!("Consts is not a struct");
        };
        let offset = |name: &str| {
            members
                .iter()
                .find(|m| m.name.as_deref() == Some(name))
                .unwrap_or_else(|| panic!("no member {name}"))
                .offset
        };
        let quad = 16;
        assert_eq!(offset("bool_consts"), BOOL_CONSTS_QUAD * quad);
        assert_eq!(offset("loop_consts"), LOOP_CONSTS_QUAD * quad);
        assert_eq!(offset("window_base"), SCALARS_QUAD * quad);
        assert_eq!(offset("vertex_base"), SCALARS_QUAD * quad + 4);
        assert_eq!(offset("alpha_ref"), SCALARS_QUAD * quad + 8);
        assert_eq!(offset("alpha_to_mask"), SCALARS_QUAD * quad + 12);
        assert_eq!(offset("vf_rebase"), VF_REBASE_QUAD * quad);
    }
}
