//! Translation tests on hand-assembled programs. Every successful output is
//! parsed and validated with naga.

mod common;

use common::{has, ok, Lcg};
use xenon_shader::asm::*;
use xenon_shader::ucode::*;
use xenon_shader::{
    translate, translate_memory_export, translate_with, watchdog_steps, Error, Group0, ParamGen,
    ParamGenPrimitive, ShaderStage, VertexFetchReach, WATCHDOG_STEPS,
};

use ShaderStage::{Pixel, Vertex};

fn exec(addr: u32, count: u32, end: bool) -> CfInstr {
    CfInstr::Exec(Exec::new(addr, count, end))
}

fn alu(a: AluInstr) -> Instr {
    Instr::Alu(a)
}

/// `mov` as the assembler writes it: `max dest, src, src`.
fn mov(dest: u32, m: u32, src: AluSrc) -> AluInstr {
    AluInstr::vector(VectorOp::Max, dest, m, &[src, src])
}

fn export(reg: u32, src: AluSrc) -> AluInstr {
    mov(reg, mask("xyzw"), src).exported(reg)
}

fn vfetch(v: VertexFetch) -> Instr {
    Instr::Fetch(FetchInstr::Vertex(v))
}

fn tfetch(t: TextureFetch) -> Instr {
    Instr::Fetch(FetchInstr::Texture(t))
}

fn r(n: u32) -> AluSrc {
    AluSrc::temp(n, SWZ_XYZW)
}

#[test]
fn passthrough_vertex_shader() {
    // r1 = position (3 floats), r2 = colour (8_8_8_8 unorm) from vf0 with a
    // 4-word stride; oPos = r1, o0 = r2.
    let mut pos = VertexFetch::full(1, 0, 0, VertexFormat::F32_32_32_FLOAT, 4, 0);
    pos.dest_swizzle = fetch_dest_swz("xyz1");
    let mut col = VertexFetch::full(2, 0, 0, VertexFormat::F8_8_8_8, 4, 3);
    col.mini = true;
    let words = assemble(
        &[exec(0, 4, true)],
        &[
            vfetch(pos),
            vfetch(col),
            alu(export(62, r(1))),
            alu(export(0, r(2))),
        ],
    );
    let t = ok(&words, Vertex);
    assert!(t.info.uses_vertex_fetch);
    assert!(t.info.writes_position);
    assert_eq!(t.info.interpolators_written, 0b1);
    assert_eq!(t.info.vertex_fetch_consts, 1);
    assert_eq!(t.info.textures_used, 0);
    has(
        &t,
        "fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VsOut",
    );
    has(
        &t,
        "r[0].x = f32((vertex_index + xe_vertex_base()) & 0xFFFFFFu);",
    );
    has(
        &t,
        "@group(0) @binding(0) var<storage, read> guest: array<u32>;",
    );
    has(&t, "let idx = i32(floor(r[0].x));");
    has(
        &t,
        "vf_addr = i32((xe_fetch(0u)[0u] >> 2u) & 0x07FFFFFFu) + idx * 4 + xe_rebase(0u)[0u];",
    );
    has(&t, "let e = xe_fetch(0u)[1u] & 3u;");
    has(&t, "r[1].w = 1.0;");
    has(&t, "let w0 = vword(vf_addr + 3, e);");
    has(&t, "f32(extractBits(w0, 24u, 8u)) * 0.003921569f");
    has(&t, "@location(0) o0: vec4<f32>,");
    has(&t, "out.pos = o_pos;");
}

#[test]
fn vertex_fetch_constant_layout() {
    // Fetch constant 7 is dwords 14 and 15: fetch[3][2] and fetch[3][3].
    let words = assemble(
        &[exec(0, 2, true)],
        &[
            vfetch(VertexFetch::full(1, 0, 7, VertexFormat::F32_FLOAT, 1, 0)),
            alu(export(62, r(1))),
        ],
    );
    let t = ok(&words, Vertex);
    has(&t, "xe_fetch(3u)[2u] >> 2u");
    has(&t, "xe_fetch(3u)[3u] & 3u");
    has(&t, "+ xe_rebase(1u)[3u];");
    assert_eq!(t.info.vertex_fetch_consts, 1 << 7);
}

#[test]
fn passthrough_pixel_shader() {
    let words = assemble(&[exec(0, 1, true)], &[alu(export(0, r(0)))]);
    let t = ok(&words, Pixel);
    assert_eq!(t.info.interpolators_read, 0b1);
    assert_eq!(t.info.colour_targets_written, 0b1);
    assert!(!t.info.uses_vertex_fetch);
    has(&t, "diagnostic(off, derivative_uniformity);");
    has(&t, "fn ps_main(input: PsIn) -> PsOut");
    has(&t, "r[0] = input.i0;");
    has(&t, "o_col[0].x = vr.x;");
    has(&t, "out.c0 = o_col[0];");
    assert!(!t.wgsl.contains("var<storage"));
}

/// SQ_PROGRAM_CNTL.param_gen: r1 holds the pixel parameters instead of an
/// interpolator; the sign bits carry facing, point and line.
#[test]
fn pixel_param_gen() {
    let words = assemble(
        &[exec(0, 2, true)],
        &[alu(export(0, r(0))), alu(export(1, r(1)))],
    );
    let plain = ok(&words, Pixel);
    assert_eq!(plain.info.interpolators_read, 0b11);
    assert!(!plain.wgsl.contains("xe_frag_coord"));
    assert!(!plain.wgsl.contains("xe_scale"));
    let gen = |primitive| {
        let t = translate_with(
            &words,
            Pixel,
            Some(ParamGen {
                register: 1,
                primitive,
            }),
            Group0::Dynamic,
        )
        .unwrap();
        common::validate(&t.wgsl);
        assert_eq!(t.info.interpolators_read, 0b01);
        has(&t, "@builtin(position) xe_frag_coord: vec4<f32>,");
        has(&t, "override xe_scale: f32 = 1.0;");
        has(&t, "let xy = floor(input.xe_frag_coord.xy) / xe_scale;");
        assert!(!t.wgsl.contains("r[1] = input.i1;"));
        t
    };
    let t = gen(ParamGenPrimitive::Polygon);
    has(&t, "@builtin(front_facing) xe_front_facing: bool,");
    has(
        &t,
        "r[1] = vec4<f32>(bitcast<f32>(bitcast<u32>(xy.x) | select(0x80000000u, 0u, input.xe_front_facing)), xy.y, 0.0, 0.0);",
    );
    let t = gen(ParamGenPrimitive::Line);
    assert!(!t.wgsl.contains("front_facing"));
    has(
        &t,
        "r[1] = vec4<f32>(xy.x, xy.y, bitcast<f32>(0x80000000u), 0.0);",
    );
    let t = gen(ParamGenPrimitive::Point);
    has(
        &t,
        "r[1] = vec4<f32>(xy.x, bitcast<f32>(bitcast<u32>(xy.y) | 0x80000000u), 0.0, 0.0);",
    );
    let t = gen(ParamGenPrimitive::Other);
    has(&t, "r[1] = vec4<f32>(xy.x, xy.y, 0.0, 0.0);");
    // Registers past the 16 interpolators and the vertex stage get nothing.
    let pg = |register| {
        Some(ParamGen {
            register,
            primitive: ParamGenPrimitive::Polygon,
        })
    };
    let t = translate_with(&words, Pixel, pg(16), Group0::Dynamic).unwrap();
    assert_eq!(t.wgsl, plain.wgsl);
    let v = assemble(&[exec(0, 1, true)], &[alu(export(62, r(0)))]);
    assert_eq!(
        translate_with(&v, Vertex, pg(0), Group0::Dynamic)
            .unwrap()
            .wgsl,
        translate(&v, Vertex).unwrap().wgsl
    );
}

#[test]
fn pixel_shader_texture_fetch() {
    let mut tf = TextureFetch::fetch_2d(1, 0, 5);
    tf.src_swizzle = 0b00_01; // r0.yx
    tf.offset = [1, -2, 0];
    tf.lod_bias = 8;
    tf.mag_filter = 1;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(1, r(1)))]);
    let t = ok(&words, Pixel);
    assert_eq!(t.info.textures_used, 1 << 5);
    assert_eq!(t.info.texture_filters[5], Some([1, 3, 3, 7]));
    assert_eq!(t.info.texture_filters[0], None);
    assert_eq!(t.info.texture_filter_conflicts, 0);
    // A second fetch of the slot with other filters is a conflict; the
    // first fetch's filters stay.
    let two = assemble(
        &[exec(0, 3, true)],
        &[
            tfetch(tf),
            tfetch(TextureFetch::fetch_2d(1, 0, 5)),
            alu(export(1, r(1))),
        ],
    );
    let t2 = ok(&two, Pixel);
    assert_eq!(t2.info.texture_filters[5], Some([1, 3, 3, 7]));
    assert_eq!(t2.info.texture_filter_conflicts, 1 << 5);
    assert_eq!(t.info.texture_explicit_lod, 0);
    assert_eq!(t.info.texture_lod_bias, 1 << 5);
    // A fixed LOD (no computed LOD) counts as explicit.
    let mut fixed = tf;
    fixed.use_computed_lod = false;
    let w = assemble(&[exec(0, 2, true)], &[tfetch(fixed), alu(export(1, r(1)))]);
    assert_eq!(ok(&w, Pixel).info.texture_explicit_lod, 1 << 5);
    assert_eq!(t.info.colour_targets_written, 0b10);
    has(&t, "@group(1) @binding(10) var tex5: texture_2d<f32>;");
    has(&t, "@group(1) @binding(11) var samp5: sampler;");
    // Slot 5's dwords 2 and 5 are fetch dwords 32 and 35.
    has(
        &t,
        "let size = xe_tfetch_size(xe_fetch(8u)[0u], xe_fetch(8u)[3u]);",
    );
    // The offset counts host texels when the host holds the texture scaled.
    has(
        &t,
        "let tsize = xe_host_texels(size, textureDimensions(tex5));",
    );
    has(&t, "let uv = r[0].yx + vec2<f32>(0.5f, -1.0f) / tsize;");
    // Slot 5's dword 4 is fetch dword 34: fetch[8][2].
    has(
        &t,
        "let lod = f32(extractBits(bitcast<i32>(xe_fetch(8u)[2u]), 12u, 10u)) / 32.0 + 0.5f;",
    );
    has(&t, "textureSampleBias(tex5, samp5, uv, lod)");
    has(&t, "@location(1) c1: vec4<f32>,");
}

#[test]
fn texture_fetch_variants() {
    // Unnormalized coordinates, vertex stage (explicit LOD), predicated,
    // partial destination swizzle.
    let mut tf = TextureFetch::fetch_2d(2, 3, 0);
    tf.unnormalized = true;
    tf.dest_swizzle = fetch_dest_swz("x_01");
    tf.predicate = Some(true);
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(62, r(2)))]);
    let t = ok(&words, Vertex);
    // The size is the guest's, from slot 0's dwords 2 and 5, not the host
    // texture's.
    has(
        &t,
        "let size = xe_tfetch_size(xe_fetch(0u)[2u], xe_fetch(1u)[1u]);",
    );
    assert!(!t.wgsl.contains("textureDimensions"));
    has(&t, "let uv = (r[3].xy) / size;");
    has(&t, "textureSampleLevel(tex0, samp0, uv, lod)");
    has(&t, "r[2].z = 0.0;");
    has(&t, "r[2].w = 1.0;");
    assert!(!t.wgsl.contains("r[2].y ="));
    // Pixel stage without computed LOD also uses an explicit level.
    let mut tf = TextureFetch::fetch_2d(0, 0, 1);
    tf.use_computed_lod = false;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(0)))]);
    let t = ok(&words, Pixel);
    has(&t, "textureSampleLevel(tex1, samp1, uv, lod)");
    // The implicit-LOD case still applies the fetch constant's bias.
    let words = assemble(
        &[exec(0, 2, true)],
        &[
            tfetch(TextureFetch::fetch_2d(0, 0, 1)),
            alu(export(0, r(0))),
        ],
    );
    has(
        &ok(&words, Pixel),
        "textureSampleBias(tex1, samp1, uv, lod)",
    );
}

/// A 3D-or-stacked fetch declares its slot as a 2D array (binding 2n) and a
/// 3D texture (TEXTURE_3D_BINDING + n) and samples the one the fetch
/// constant's dimension names: the 3D texture at (x, y, z), else the
/// slices `xe_stacked_layers` picks at depth z, blended by the volume
/// magnification filter (the fetch constant's bit 0 of dword 4 unless the
/// instruction sets it).
#[test]
fn volume_texture_fetch_forms() {
    let mut tf = TextureFetch::fetch_2d(1, 0, 4);
    tf.dim = TextureDim::D3OrStacked;
    tf.src_swizzle = 0b10_01_00; // x, y, z
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    assert_eq!(t.info.textures_used, 1 << 4);
    assert_eq!(t.info.textures_3d_or_stacked, 1 << 4);
    assert_eq!(xenon_shader::TEXTURE_3D_BINDING, 64);
    has(&t, "@group(1) @binding(8) var tex4: texture_2d_array<f32>;");
    has(&t, "@group(1) @binding(9) var samp4: sampler;");
    has(&t, "@group(1) @binding(68) var tex3d4: texture_3d<f32>;");
    // Slot 4's dwords 1, 2, 4 and 5 are fetch dwords 25, 26, 28 and 29.
    has(
        &t,
        "let size = xe_tfetch_size_3d(xe_fetch(6u)[1u], xe_fetch(6u)[2u], xe_fetch(7u)[1u]);",
    );
    has(&t, "let uvw = r[0].xyz;");
    has(&t, "if (xe_tfetch_is_3d(xe_fetch(7u)[1u])) {");
    // The fetch constant's volume filter: a point one samples the slice
    // centre, as the host sampler would blend slices.
    has(
        &t,
        "let uvw_3d = vec3<f32>(uvw.xy, select((floor(uvw.z * size.z) + 0.5) / size.z, uvw.z, extractBits(xe_fetch(7u)[0u], 0u, 1u) == 1u));",
    );
    has(&t, "tv = textureSampleBias(tex3d4, samp4, uvw_3d, lod);");
    has(
        &t,
        "let layers = xe_stacked_layers(uvw.z, size.z, extractBits(xe_fetch(7u)[0u], 0u, 1u) == 1u);",
    );
    has(
        &t,
        "tv = mix(textureSampleBias(tex4, samp4, uvw.xy, i32(layers.x), lod), textureSampleBias(tex4, samp4, uvw.xy, i32(layers.y), lod), layers.z);",
    );
    has(
        &t,
        "let v = xe_tfetch_sign_bias(tv, xe_fetch(6u)[0u], xe_fetch(6u)[3u]);",
    );

    // Vertex stage: explicit LOD; texel coordinates and offsets over the
    // guest size; the instruction's linear volume filter.
    tf.unnormalized = true;
    tf.offset = [1, -2, 3];
    tf.vol_mag_filter = 1;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(62, r(1)))]);
    let t = ok(&words, Vertex);
    has(
        &t,
        "let uvw = (r[0].xyz) / size + vec3<f32>(0.5f, -1.0f, 1.5f) / size;",
    );
    has(&t, "let uvw_3d = uvw;");
    has(&t, "tv = textureSampleLevel(tex3d4, samp4, uvw_3d, lod);");
    has(&t, "let layers = xe_stacked_layers(uvw.z, size.z, true);");
    has(
        &t,
        "textureSampleLevel(tex4, samp4, uvw.xy, i32(layers.y), lod)",
    );

    // Register gradients: all three for the 3D texture, two per slice, in
    // texels divided by the guest size. The instruction's point volume
    // filter samples one slice.
    tf.use_register_gradients = true;
    tf.vol_mag_filter = 0;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    has(
        &t,
        "tv = textureSampleGrad(tex3d4, samp4, uvw_3d, tf_grad_h * exp2(lod) / size, tf_grad_v * exp2(lod) / size);",
    );
    has(
        &t,
        "let uvw_3d = vec3<f32>(uvw.xy, (floor(uvw.z * size.z) + 0.5) / size.z);",
    );
    has(&t, "let layers = xe_stacked_layers(uvw.z, size.z, false);");
    has(
        &t,
        "tv = textureSampleGrad(tex4, samp4, uvw.xy, i32(layers.x), tf_grad_h.xy * exp2(lod) / size.xy, tf_grad_v.xy * exp2(lod) / size.xy);",
    );
    assert!(!t.wgsl.contains("layers.y"), "{}", t.wgsl);

    // A 2D fetch leaves the volume helpers out.
    let words = assemble(
        &[exec(0, 2, true)],
        &[
            tfetch(TextureFetch::fetch_2d(1, 0, 4)),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    assert_eq!(t.info.textures_3d_or_stacked, 0);
    assert!(!t.wgsl.contains("xe_stacked_layers"), "{}", t.wgsl);
    has(&t, "@group(1) @binding(8) var tex4: texture_2d<f32>;");
}

/// A cube fetch declares its slot as a `texture_cube` and samples the
/// direction `xe_cube_dir` makes of the face coordinates (s and t in 1..2,
/// the face index); register gradients become steps of that direction.
#[test]
fn cube_texture_fetch_forms() {
    let mut tf = TextureFetch::fetch_2d(1, 0, 3);
    tf.dim = TextureDim::Cube;
    tf.src_swizzle = 0b11_01_00; // x, y, w
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    assert_eq!(t.info.textures_used, 1 << 3);
    assert_eq!(t.info.textures_cube, 1 << 3);
    assert_eq!(t.info.textures_3d_or_stacked, 0);
    has(&t, "@group(1) @binding(6) var tex3: texture_cube<f32>;");
    has(&t, "@group(1) @binding(7) var samp3: sampler;");
    assert!(!t.wgsl.contains("tex3d3"), "{}", t.wgsl);
    has(&t, "fn xe_cube_dir(");
    has(&t, "let uvw = r[0].xyw;");
    has(&t, "let dir = xe_cube_dir(uvw.xy * 2.0 - 3.0, uvw.z, 1.0);");
    has(
        &t,
        "let v = xe_tfetch_sign_bias(textureSampleBias(tex3, samp3, dir, lod),",
    );

    // Vertex stage: explicit LOD.
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(62, r(1)))]);
    has(
        &ok(&words, Vertex),
        "textureSampleLevel(tex3, samp3, dir, lod)",
    );

    // Register gradients.
    tf.use_register_gradients = true;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    has(
        &ok(&words, Pixel),
        "textureSampleGrad(tex3, samp3, dir, xe_cube_dir(2.0 * tf_grad_h.xy, uvw.z, 0.0) * exp2(lod), xe_cube_dir(2.0 * tf_grad_v.xy, uvw.z, 0.0) * exp2(lod))",
    );

    // A 2D fetch leaves the cube helper out.
    let words = assemble(
        &[exec(0, 2, true)],
        &[
            tfetch(TextureFetch::fetch_2d(1, 0, 3)),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    assert_eq!(t.info.textures_cube, 0);
    assert!(!t.wgsl.contains("xe_cube_dir"), "{}", t.wgsl);
}

/// A texture instruction of `op` reading `src` with `swizzle`, writing
/// `dest` (for the ones with a result).
fn tex_op(op: TextureOp, dest: u32, src: u32, swizzle: u32) -> TextureFetch {
    let mut tf = TextureFetch::fetch_2d(dest, src, 0);
    tf.op = op;
    tf.src_swizzle = swizzle;
    tf
}

#[test]
fn set_lod_feeds_register_lod_fetch() {
    // setTexLOD r2.z; tfetch2D with register LOD and no computed LOD samples
    // that level (plus the fetch constant's and the instruction's bias).
    let mut tf = TextureFetch::fetch_2d(1, 0, 3);
    tf.use_computed_lod = false;
    tf.use_register_lod = true;
    tf.lod_bias = -8;
    let words = assemble(
        &[exec(0, 3, true)],
        &[
            tfetch(tex_op(TextureOp::SetLod, 0, 2, 2)),
            tfetch(tf),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    has(&t, "tf_lod = r[2].z;");
    has(
        &t,
        "let lod = f32(extractBits(bitcast<i32>(xe_fetch(5u)[2u]), 12u, 10u)) / 32.0 + tf_lod + -0.5f;",
    );
    has(&t, "textureSampleLevel(tex3, samp3, uv, lod)");
    // setTexLOD has no result and samples nothing.
    assert_eq!(t.info.textures_used, 1 << 3);
    // With computed LOD the register LOD is a bias.
    let mut tf = TextureFetch::fetch_2d(1, 0, 0);
    tf.use_register_lod = true;
    let words = assemble(
        &[exec(0, 3, true)],
        &[
            tfetch(tex_op(TextureOp::SetLod, 0, 4, 0)),
            tfetch(tf),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    has(&t, "tf_lod = r[4].x;");
    has(&t, "/ 32.0 + tf_lod + 0.0f;");
    has(&t, "textureSampleBias(tex0, samp0, uv, lod)");
    // Register LOD works in the vertex stage too.
    let mut tf = TextureFetch::fetch_2d(1, 0, 0);
    tf.use_register_lod = true;
    let words = assemble(
        &[exec(0, 3, true)],
        &[
            tfetch(tex_op(TextureOp::SetLod, 0, 4, 1)),
            tfetch(tf),
            alu(export(62, r(1))),
        ],
    );
    let t = ok(&words, Vertex);
    has(&t, "tf_lod = r[4].y;");
    has(&t, "textureSampleLevel(tex0, samp0, uv, lod)");
}

#[test]
fn get_gradients_writes_coarse_derivatives() {
    // getGradients r1, r0.zx: x = ddx(r0.z), y = ddy(r0.z), z = ddx(r0.x),
    // w = ddy(r0.x), through the destination swizzle.
    let mut tf = tex_op(TextureOp::GetGradients, 1, 0, 0b00_10);
    tf.dest_swizzle = fetch_dest_swz("wz_1");
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    has(&t, "let g = r[0].zx;");
    has(
        &t,
        "let v = vec4<f32>(dpdxCoarse(g.x), dpdyCoarse(g.x), dpdxCoarse(g.y), dpdyCoarse(g.y));",
    );
    has(&t, "r[1].x = v.w;");
    has(&t, "r[1].y = v.z;");
    has(&t, "r[1].w = 1.0;");
    assert!(!t.wgsl.contains("r[1].z ="));
    assert_eq!(t.info.textures_used, 0);
    // Predicated, relative source.
    let mut tf = tex_op(TextureOp::GetGradients, 1, 2, 0b01_00);
    tf.src_relative = true;
    tf.predicate = Some(false);
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    has(&t, "if (p0 == false) {");
    has(&t, "let g = r[u32(2 + al()) & 63u].xy;");
}

#[test]
fn register_gradients_fetch() {
    // setGradientH r3.xyz, setGradientV r4.yzw, then a computed-LOD fetch
    // with register gradients samples with them, scaled by 2^lod.
    let mut tf = TextureFetch::fetch_2d(1, 0, 2);
    tf.use_register_gradients = true;
    let words = assemble(
        &[exec(0, 4, true)],
        &[
            tfetch(tex_op(TextureOp::SetGradientsHorz, 0, 3, 0b10_01_00)),
            tfetch(tex_op(TextureOp::SetGradientsVert, 0, 4, 0b11_10_01)),
            tfetch(tf),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    has(&t, "tf_grad_h = r[3].xyz;");
    has(&t, "tf_grad_v = r[4].yzw;");
    has(
        &t,
        "textureSampleGrad(tex2, samp2, uv, tf_grad_h.xy * exp2(lod), tf_grad_v.xy * exp2(lod))",
    );
    // The vertex stage gets a computed LOD from register gradients, and
    // unnormalized coordinates normalize them.
    tf.unnormalized = true;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(62, r(1)))]);
    let t = ok(&words, Vertex);
    has(
        &t,
        "textureSampleGrad(tex2, samp2, uv, tf_grad_h.xy * exp2(lod) / size, tf_grad_v.xy * exp2(lod) / size)",
    );
    // Without computed LOD register gradients are ignored.
    tf.use_computed_lod = false;
    let words = assemble(&[exec(0, 2, true)], &[tfetch(tf), alu(export(0, r(1)))]);
    has(
        &ok(&words, Pixel),
        "textureSampleLevel(tex2, samp2, uv, lod)",
    );
}

#[test]
fn float_constants() {
    // VS: r1 = c3 + c[5 + a0]; oPos = r1 * c[2 + aL].
    let mut add = AluInstr::vector(
        VectorOp::Add,
        1,
        mask("xyzw"),
        &[AluSrc::constant(3, SWZ_XYZW), AluSrc::constant(5, SWZ_XYZW)],
    );
    // src1 is a constant, so src2 uses const1_relative.
    add.const1_relative = true;
    add.const_relative_a0 = true;
    let mut mul = AluInstr::vector(
        VectorOp::Mul,
        62,
        mask("xyzw"),
        &[r(1), AluSrc::constant(2, swz("wzyx"))],
    )
    .exported(62);
    // src1 is a temporary, so src2 is the first constant: const0_relative.
    mul.const0_relative = true;
    let words = assemble(&[exec(0, 2, true)], &[alu(add), alu(mul)]);
    let t = ok(&words, Vertex);
    has(&t, "let v0 = xe_fc(FC3);");
    has(&t, "let v1 = cnst(5 + a0);");
    has(&t, "let v1 = cnst(2 + al()).wzyx;");
    has(&t, "return xe_fc(u32(i));");
    assert_eq!(t.info.float_consts_used, Some((3, 3)));
    assert!(t.info.float_consts_dynamic);
    // A dynamic index may read any of the stage's 256: all are bound.
    assert_eq!(t.info.float_consts_bound(), Some([u64::MAX; 4]));
    has(&t, "const FC3: u32 = 3u;");
    has(
        &t,
        "@group(0) @binding(4) var<uniform> fc: array<vec4<f32>, 256>;",
    );

    // The pixel stage binds the constants it reads, c7 alone here, at
    // binding 5.
    let mut a = mov(0, mask("xyzw"), AluSrc::constant(7, SWZ_XYZW)).exported(0);
    a.abs_constants = true;
    let words = assemble(&[exec(0, 1, true)], &[alu(a)]);
    let t = ok(&words, Pixel);
    has(&t, "abs(xe_fc(FC7))");
    assert_eq!(t.info.float_consts_bound(), Some([1 << 7, 0, 0, 0]));
    has(&t, "const FC7: u32 = 0u;");
    has(
        &t,
        "@group(0) @binding(5) var<uniform> fc: array<vec4<f32>, 1>;",
    );
    assert_eq!(t.info.interpolators_read, 0);
    has(&t, "fn ps_main() -> PsOut");
}

#[test]
fn source_modifiers_and_saturate() {
    let mut a = AluInstr::vector(
        VectorOp::Add,
        3,
        mask("xz"),
        &[r(1).abs().negated(), AluSrc::temp(2, swz("yyyy")).rel()],
    );
    a.vector_saturate = true;
    a.scalar_op = ScalarOp::Adds;
    a.scalar_dest = 4;
    a.scalar_write_mask = mask("w");
    a.scalar_saturate = true;
    a.src[2] = AluSrc::temp(5, swz("yzwx")).negated();
    let words = assemble(&[exec(0, 2, true)], &[alu(a), alu(export(62, r(3)))]);
    let t = ok(&words, Vertex);
    has(&t, "let v0 = (-abs(r[1]));");
    has(&t, "let v1 = r[u32(2 + al()) & 63u].yyyy;");
    has(&t, "let vr = saturate(v0 + v1);");
    has(&t, "r[3].x = vr.x;");
    has(&t, "r[3].z = vr.z;");
    assert!(!t.wgsl.contains("r[3].y = vr.y;"));
    // Scalar `a` is the W swizzle slot (x here), `b` the X slot (y).
    has(&t, "let sa = (-r[5].x);");
    has(&t, "let sb = (-r[5].y);");
    has(&t, "r[4].w = saturate(ps);");
}

#[test]
fn export_constant_writes() {
    // Vector writes xy, scalar writes yz: y becomes 1.0 (both), w becomes
    // 0.0 when scalar_dest_relative is set on an export.
    let mut a = AluInstr::vector(VectorOp::Max, 0, mask("xy"), &[r(1), r(1)]);
    a.scalar_op = ScalarOp::Maxs;
    a.scalar_write_mask = mask("yz");
    a.src[2] = r(2);
    a = a.exported(62);
    a.scalar_dest_relative = true;
    let words = assemble(&[exec(0, 1, true)], &[alu(a)]);
    let t = ok(&words, Vertex);
    has(&t, "o_pos.x = vr.x;");
    has(&t, "o_pos.z = ps;");
    has(&t, "o_pos.y = 1.0;");
    has(&t, "o_pos.w = 0.0;");
}

#[test]
fn predicated_exec_and_instructions() {
    // setp_gt sets p0; a predicated exec runs; a predicated ALU inside.
    let setp = AluInstr::scalar(ScalarOp::SetpGt, 0, 0, r(0));
    let cf = [
        exec(0, 1, false),
        CfInstr::Exec(Exec::new(1, 2, false).with_cond(ExecCond::Predicate {
            value: true,
            predicate_clean: false,
        })),
        exec(3, 1, true),
    ];
    let words = assemble(
        &cf,
        &[
            alu(setp),
            alu(mov(1, mask("xyzw"), r(0)).predicated(true)),
            alu(mov(1, mask("x"), r(2)).predicated(false)),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    has(&t, "p0 = sa > 0.0;");
    has(&t, "if (p0 == true) {");
    has(&t, "if (p0 == false) {");
    assert_eq!(t.info.interpolators_read, 0b111);
}

#[test]
fn loop_with_loop_constant_and_relative_registers() {
    // loop i3 { r[aL+4] = r[aL+4] + c0 } then export r4.
    let mut body = AluInstr::vector(
        VectorOp::Add,
        4,
        mask("xyzw"),
        &[
            AluSrc::temp(4, SWZ_XYZW).rel(),
            AluSrc::constant(0, SWZ_XYZW),
        ],
    );
    body.vector_dest_relative = true;
    let cf = [
        CfInstr::LoopStart {
            address: 3,
            repeat: false,
            loop_id: 3,
        },
        exec(0, 1, false),
        CfInstr::LoopEnd {
            address: 1,
            loop_id: 3,
            predicated_break: Some(true),
        },
        exec(1, 1, true),
    ];
    let words = assemble(&cf, &[alu(body), alu(export(62, r(4)))]);
    let t = ok(&words, Vertex);
    has(&t, "let lc = xe_loop(0u)[3u];");
    has(&t, "let start = i32((lc >> 8u) & 0xFFu);");
    has(&t, "if (loop_count[d] != 0u && p0 != true) {");
    has(
        &t,
        "loop_al[d] += extractBits(bitcast<i32>(xe_loop(0u)[3u]), 16u, 8u);",
    );
    has(&t, "r[u32(4 + al()) & 63u].x = vr.x;");
    has(&t, &format!("steps >= {}u", watchdog_steps(&cf)));
    // A repeat loop keeps the enclosing aL.
    let cf = [
        CfInstr::LoopStart {
            address: 3,
            repeat: true,
            loop_id: 9,
        },
        exec(0, 1, false),
        CfInstr::LoopEnd {
            address: 1,
            loop_id: 9,
            predicated_break: None,
        },
        exec(1, 1, true),
    ];
    let words = assemble(&cf, &[alu(body), alu(export(62, r(4)))]);
    let t = ok(&words, Vertex);
    has(&t, "let start = al();");
    has(&t, "xe_loop(2u)[1u]");
}

#[test]
fn conditional_jump_call_and_return() {
    let cf = [
        // 0: if b37 is false skip to 3.
        CfInstr::CondJmp {
            address: 3,
            cond: BranchCond::Bool {
                index: 37,
                value: false,
            },
            direction: false,
        },
        // 1: call the function at 5.
        CfInstr::CondCall {
            address: 5,
            cond: BranchCond::Always,
        },
        // 2: predicated call.
        CfInstr::CondCall {
            address: 5,
            cond: BranchCond::Predicate(false),
        },
        // 3: export and end.
        exec(1, 1, true),
        CfInstr::Nop,
        // 5: function body, then return.
        exec(0, 1, false),
        CfInstr::Return,
    ];
    let words = assemble(
        &cf,
        &[
            alu(AluInstr::vector(
                VectorOp::Add,
                1,
                mask("xyzw"),
                &[r(1), r(0)],
            )),
            alu(export(0, r(1))),
        ],
    );
    let t = ok(&words, Pixel);
    // b37 is bit 5 of word 1: bool_consts[0][1].
    has(&t, "if ((((xe_bool(0u)[1u] >> 5u) & 1u) != 0u) == false) {");
    has(&t, "if (true && call_depth < 4u) {");
    has(&t, "if ((p0 == false) && call_depth < 4u) {");
    has(&t, "call_ret[call_depth] = 2u;");
    has(&t, "pc = call_ret[call_depth];");
}

#[test]
fn conditional_execs_on_bool_constants() {
    let cf = [
        CfInstr::Exec(Exec::new(0, 1, false).with_cond(ExecCond::Bool {
            index: 200,
            value: true,
            predicate_clean: false,
        })),
        CfInstr::Exec(Exec::new(1, 1, true).with_cond(ExecCond::Bool {
            index: 200,
            value: false,
            predicate_clean: true,
        })),
        exec(0, 1, true),
    ];
    let words = assemble(&cf, &[alu(export(0, r(0))), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    // b200: word 6 -> bool_consts[1][2], bit 8.
    has(&t, "if ((((xe_bool(1u)[2u] >> 8u) & 1u) != 0u) == true) {");
    has(&t, "if ((((xe_bool(1u)[2u] >> 8u) & 1u) != 0u) == false) {");
}

fn stage_for_vector(op: VectorOp) -> ShaderStage {
    match op {
        VectorOp::KillEq | VectorOp::KillGt | VectorOp::KillGe | VectorOp::KillNe => Pixel,
        _ => Vertex,
    }
}

#[test]
fn every_vector_opcode() {
    for &op in VectorOp::ALL {
        let a = AluInstr::vector(
            op,
            5,
            mask("xyzw"),
            &[
                AluSrc::temp(1, swz("zxyw")),
                r(2),
                AluSrc::constant(4, swz("x")),
            ],
        );
        let stage = stage_for_vector(op);
        let out = if stage == Pixel { 0 } else { 62 };
        let words = assemble(&[exec(0, 2, true)], &[alu(a), alu(export(out, r(5)))]);
        let t = ok(&words, stage);
        has(&t, "r[5].w = vr.w;");
        let expect = match op {
            VectorOp::Add => "let vr = v0 + v1;",
            VectorOp::Mul => "let vr = mulz(v0, v1);",
            VectorOp::Max => "let vr = vmax(v0, v1);",
            VectorOp::Min => "let vr = vmin(v0, v1);",
            VectorOp::Seq => "v0 == v1",
            VectorOp::Sgt => "v0 > v1",
            VectorOp::Sge => "v0 >= v1",
            VectorOp::Sne => "v0 != v1",
            VectorOp::Frc => "fract(v0)",
            VectorOp::Trunc => "trunc(v0)",
            VectorOp::Floor => "floor(v0)",
            VectorOp::Mad => "mulz(v0, v1) + v2",
            VectorOp::CndEq => "select(v2, v1, v0 == vec4<f32>(0.0))",
            VectorOp::CndGe => "select(v2, v1, v0 >= vec4<f32>(0.0))",
            VectorOp::CndGt => "select(v2, v1, v0 > vec4<f32>(0.0))",
            VectorOp::Dp4 => "dot_p.x + dot_p.y + dot_p.z + dot_p.w",
            VectorOp::Dp3 => "vec4<f32>(dot_p.x + dot_p.y + dot_p.z)",
            VectorOp::Dp2Add => "dot_p.x + dot_p.y + v2.x",
            VectorOp::Cube => "cube(v0)",
            VectorOp::Max4 => "max(max(max(v0.x, v0.y), v0.z), v0.w)",
            VectorOp::SetpEqPush => "p0 = v0.w == 0.0 && v1.w == 0.0;",
            VectorOp::SetpNePush => "p0 = v0.w == 0.0 && v1.w != 0.0;",
            VectorOp::SetpGtPush => "p0 = v0.w == 0.0 && v1.w > 0.0;",
            VectorOp::SetpGePush => "p0 = v0.w == 0.0 && v1.w >= 0.0;",
            VectorOp::KillEq => "if (any(v0 == v1)) { discard; }",
            VectorOp::KillGt => "if (any(v0 > v1)) { discard; }",
            VectorOp::KillGe => "if (any(v0 >= v1)) { discard; }",
            VectorOp::KillNe => "if (any(v0 != v1)) { discard; }",
            VectorOp::Dst => "vec4<f32>(1.0, mulzs(v0.y, v1.y), v0.z, v1.w)",
            VectorOp::MaxA => "a0 = i32(clamp(floor(v0.w + 0.5), -256.0, 255.0));",
        };
        has(&t, expect);
        has(&t, "let v0 = r[1].zxyw;");
        if stage == Pixel {
            assert!(t.info.kills);
        }
    }
}

#[test]
fn every_scalar_opcode() {
    for &op in ScalarOp::ALL {
        let stage = match op {
            ScalarOp::KillsEq
            | ScalarOp::KillsGt
            | ScalarOp::KillsGe
            | ScalarOp::KillsNe
            | ScalarOp::KillsOne => Pixel,
            _ => Vertex,
        };
        let src = if op.operand_count() == 2 {
            AluSrc::constant(9, swz("xyzw"))
        } else {
            AluSrc::temp(3, swz("wzyx"))
        };
        let a = AluInstr::scalar(op, 6, mask("xyzw"), src);
        let out = if stage == Pixel { 0 } else { 62 };
        let words = assemble(&[exec(0, 2, true)], &[alu(a), alu(export(out, r(6)))]);
        let t = ok(&words, stage);
        has(&t, "r[6].y = ps;");
        let expect = match op {
            ScalarOp::Adds => "sa + sb",
            ScalarOp::AddsPrev => "sa + ps",
            ScalarOp::Muls => "mulzs(sa, sb)",
            ScalarOp::MulsPrev => "mulzs(sa, ps)",
            ScalarOp::MulsPrev2 => "mulzs(sa, ps), ps != -",
            ScalarOp::Maxs => "smax(sa, sb)",
            ScalarOp::Mins => "smin(sa, sb)",
            ScalarOp::Seqs => "select(0.0, 1.0, sa == 0.0)",
            ScalarOp::Sgts => "select(0.0, 1.0, sa > 0.0)",
            ScalarOp::Sges => "select(0.0, 1.0, sa >= 0.0)",
            ScalarOp::Snes => "select(0.0, 1.0, sa != 0.0)",
            ScalarOp::Frcs => "fract(sa)",
            ScalarOp::Truncs => "trunc(sa)",
            ScalarOp::Floors => "floor(sa)",
            ScalarOp::Exp => "exp2(sa)",
            ScalarOp::Logc => "clamp_neg_inf(log2(sa))",
            ScalarOp::Log => "= log2(sa)",
            ScalarOp::Rcpc => "clamp_inf(1.0 / sa)",
            ScalarOp::Rcpf => "zero_inf(1.0 / sa)",
            ScalarOp::Rcp => "= 1.0 / sa",
            ScalarOp::Rsqc => "clamp_inf(inverseSqrt(sa))",
            ScalarOp::Rsqf => "zero_inf(inverseSqrt(sa))",
            ScalarOp::Rsq => "= inverseSqrt(sa)",
            ScalarOp::MaxAs => "a0 = i32(clamp(floor(sa + 0.5), -256.0, 255.0));",
            ScalarOp::MaxAsf => "a0 = i32(clamp(floor(sa), -256.0, 255.0));",
            ScalarOp::Subs => "sa - sb",
            ScalarOp::SubsPrev => "sa - ps",
            ScalarOp::SetpEq => "p0 = sa == 0.0;",
            ScalarOp::SetpNe => "p0 = sa != 0.0;",
            ScalarOp::SetpGt => "p0 = sa > 0.0;",
            ScalarOp::SetpGe => "p0 = sa >= 0.0;",
            ScalarOp::SetpInv => "p0 = sa == 1.0;",
            ScalarOp::SetpPop => "p0 = pop <= 0.0;",
            ScalarOp::SetpClr => "p0 = false;",
            ScalarOp::SetpRstr => "select(sa, 0.0, p0)",
            ScalarOp::KillsEq => "if (sa == 0.0) { discard; }",
            ScalarOp::KillsGt => "if (sa > 0.0) { discard; }",
            ScalarOp::KillsGe => "if (sa >= 0.0) { discard; }",
            ScalarOp::KillsNe => "if (sa != 0.0) { discard; }",
            ScalarOp::KillsOne => "if (sa == 1.0) { discard; }",
            ScalarOp::Sqrt => "sqrt(sa)",
            ScalarOp::Mulsc0 | ScalarOp::Mulsc1 => "mulzs(sa, sb)",
            ScalarOp::Addsc0 | ScalarOp::Addsc1 => "sa + sb",
            ScalarOp::Subsc0 | ScalarOp::Subsc1 => "sa - sb",
            ScalarOp::Sin => "sin(sa)",
            ScalarOp::Cos => "cos(sa)",
            ScalarOp::RetainPrev => "r[6].x = ps;",
        };
        has(&t, expect);
        match op.operand_count() {
            1 => {
                has(&t, "let sa = r[3].x;");
                has(&t, "let sb = r[3].w;");
            }
            2 => {
                // Constant `a` from c9.w, temporary `b` from the register
                // number packed into the opcode and swizzle bits.
                let reg = (op as u32 & 1) | (swz("xyzw") & 0x3C);
                has(&t, "let sa = xe_fc(FC9).w;");
                has(&t, &format!("let sb = r[{reg}].x;"));
            }
            _ => {}
        }
    }
}

#[test]
fn scalar_constant_ops_pick_the_temp_register() {
    // muls_c1 with src3 select = temp: register = 1 | 2 | (swizzle & 0x3C).
    let mut a = AluInstr::scalar(
        ScalarOp::Mulsc1,
        1,
        mask("x"),
        AluSrc::constant(4, 0b0011_0100),
    );
    a.src[2].is_temp = true;
    assert_eq!(a.scalar_const_op_temp_reg(), 1 | 2 | 0x34);
    let words = assemble(&[exec(0, 2, true)], &[alu(a), alu(export(62, r(1)))]);
    let t = ok(&words, Vertex);
    has(&t, "let sb = r[55]");
}

fn fetch_one(f: VertexFetch) -> Result<xenon_shader::Translated, Error> {
    let words = assemble(&[exec(0, 2, true)], &[vfetch(f), alu(export(62, r(1)))]);
    translate(&words, Vertex)
}

#[test]
fn every_vertex_format() {
    let formats = [
        (VertexFormat::F8_8_8_8, 1),
        (VertexFormat::F2_10_10_10, 1),
        (VertexFormat::F10_11_11, 1),
        (VertexFormat::F11_11_10, 1),
        (VertexFormat::F16_16, 1),
        (VertexFormat::F16_16_16_16, 2),
        (VertexFormat::F16_16_FLOAT, 1),
        (VertexFormat::F16_16_16_16_FLOAT, 2),
        (VertexFormat::F32, 1),
        (VertexFormat::F32_32, 2),
        (VertexFormat::F32_32_32_32, 4),
        (VertexFormat::F32_FLOAT, 1),
        (VertexFormat::F32_32_FLOAT, 2),
        (VertexFormat::F32_32_32_32_FLOAT, 4),
        (VertexFormat::F32_32_32_FLOAT, 3),
    ];
    for (format, words) in formats {
        for flags in 0..8u32 {
            let mut f = VertexFetch::full(1, 2, 4, format, 7, -2);
            f.signed = flags & 1 != 0;
            f.normalized = flags & 2 != 0;
            f.signed_rf_no_zero = flags & 4 != 0;
            f.exp_adjust = if flags == 3 { -4 } else { 0 };
            f.index_rounded = flags == 5;
            let t = fetch_one(f).unwrap_or_else(|e| panic!("{format:?}: {e}"));
            common::validate(&t.wgsl);
            has(
                &t,
                &format!("let w{} = vword(vf_addr + {}, e);", words - 1, words - 3),
            );
            assert!(!t.wgsl.contains(&format!("let w{words} ")));
            if flags == 3 {
                has(&t, "* 0.0625f");
            }
            if flags == 5 {
                has(&t, "floor(r[2].x + 0.5)");
            }
        }
    }
    // Spot checks of the conversions.
    let mut f = VertexFetch::full(1, 0, 0, VertexFormat::F2_10_10_10, 1, 0);
    f.signed = true;
    has(
        &fetch_one(f).unwrap(),
        "max(f32(extractBits(bitcast<i32>(w0), 30u, 2u)) * 1.0f, -1.0)",
    );
    f.signed_rf_no_zero = true;
    has(
        &fetch_one(f).unwrap(),
        "f32(extractBits(bitcast<i32>(w0), 10u, 10u)) * 0.0019550342f + 0.0009775171f",
    );
    let f = VertexFetch::full(1, 0, 0, VertexFormat::F16_16_16_16_FLOAT, 1, 0);
    has(&fetch_one(f).unwrap(), "half(extractBits(w1, 16u, 16u))");
    let mut f = VertexFetch::full(1, 0, 0, VertexFormat::F32_32, 1, 0);
    f.normalized = false;
    f.signed = true;
    has(
        &fetch_one(f).unwrap(),
        "vec4<f32>(f32(bitcast<i32>(w0)), f32(bitcast<i32>(w1)), 0.0, 0.0)",
    );
    // Stride 0 does not read the index register.
    let f = VertexFetch::full(1, 0, 0, VertexFormat::F32_FLOAT, 0, 0);
    let t = fetch_one(f).unwrap();
    assert!(!t.wgsl.contains("let idx"));
    has(
        &t,
        "vf_addr = i32((xe_fetch(0u)[0u] >> 2u) & 0x07FFFFFFu) + xe_rebase(0u)[0u];",
    );
}

#[test]
fn unsupported_vertex_format_is_an_error() {
    let f = VertexFetch::full(1, 0, 0, VertexFormat(12), 1, 0);
    assert!(matches!(fetch_one(f), Err(Error::Unsupported(_))));
}

#[test]
fn vfetch_mini_without_full_is_an_error() {
    let mut f = VertexFetch::full(1, 0, 0, VertexFormat::F32_FLOAT, 1, 0);
    f.mini = true;
    assert!(matches!(fetch_one(f), Err(Error::Malformed(_))));
}

#[test]
fn unsupported_features_are_errors() {
    let unsupported = |words: Vec<u32>, stage| match translate(&words, stage) {
        Err(Error::Unsupported(m)) => m,
        other => panic!("expected Unsupported, got {other:?}"),
    };
    // Memory export from a pixel shader.
    let m = unsupported(
        assemble(&[exec(0, 1, true)], &[alu(export(32, r(0)))]),
        Pixel,
    );
    assert!(m.contains("memory export"), "{m}");
    // 1D fetches and the texture ops still unsupported.
    let mut tf = TextureFetch::fetch_2d(0, 0, 0);
    tf.dim = TextureDim::D1;
    unsupported(assemble(&[exec(0, 1, true)], &[tfetch(tf)]), Pixel);
    // One slot fetched as 2D and as 3D or stacked would need two textures
    // at one binding.
    let mut volume = TextureFetch::fetch_2d(1, 0, 0);
    volume.dim = TextureDim::D3OrStacked;
    let m = unsupported(
        assemble(
            &[exec(0, 2, true)],
            &[tfetch(TextureFetch::fetch_2d(0, 0, 0)), tfetch(volume)],
        ),
        Pixel,
    );
    assert!(m.contains("slot 0"), "{m}");
    // So would one fetched as 2D and as a cube.
    let mut cube = TextureFetch::fetch_2d(1, 0, 0);
    cube.dim = TextureDim::Cube;
    let m = unsupported(
        assemble(
            &[exec(0, 2, true)],
            &[tfetch(TextureFetch::fetch_2d(0, 0, 0)), tfetch(cube)],
        ),
        Pixel,
    );
    assert!(m.contains("slot 0"), "{m}");
    for op in [TextureOp::GetBorderColorFrac, TextureOp::GetComputedLod] {
        let mut tf = TextureFetch::fetch_2d(0, 0, 0);
        tf.op = op;
        let m = unsupported(assemble(&[exec(0, 1, true)], &[tfetch(tf)]), Pixel);
        assert!(m.contains(&format!("{op:?}")), "{m}");
    }
    // No derivatives outside the pixel stage.
    let mut tf = TextureFetch::fetch_2d(0, 0, 0);
    tf.op = TextureOp::GetGradients;
    unsupported(assemble(&[exec(0, 1, true)], &[tfetch(tf)]), Vertex);
    // Kill in a vertex shader.
    let a = AluInstr::scalar(ScalarOp::KillsEq, 0, 0, r(0));
    unsupported(assemble(&[exec(0, 1, true)], &[alu(a)]), Vertex);
}

/// oDepth becomes `@builtin(frag_depth)`: its x clamped to [0, 1], with or
/// without a colour export.
#[test]
fn depth_export_writes_frag_depth() {
    let words = assemble(&[exec(0, 1, true)], &[alu(export(61, r(1)))]);
    let t = ok(&words, Pixel);
    assert!(t.info.writes_depth);
    assert_eq!(t.info.colour_targets_written, 0);
    has(&t, "fn ps_main(input: PsIn) -> PsOut");
    has(&t, "o_depth.x = vr.x;");
    has(&t, xenon_shader::DEPTH_MEMBER);
    has(&t, xenon_shader::DEPTH_STORE);

    let words = assemble(
        &[exec(0, 2, true)],
        &[alu(export(0, r(0))), alu(export(61, r(1)))],
    );
    let t = ok(&words, Pixel);
    assert!(t.info.writes_depth);
    assert_eq!(t.info.colour_targets_written, 1);
    has(&t, "out.c0 = o_col[0];");
    has(&t, "out.depth = clamp(o_depth.x, 0.0, 1.0);");

    let t = ok(
        &assemble(&[exec(0, 1, true)], &[alu(export(0, r(0)))]),
        Pixel,
    );
    assert!(!t.info.writes_depth);
    assert!(!t.wgsl.contains("frag_depth"));
}

#[test]
fn point_size_export_is_reported() {
    let words = assemble(
        &[exec(0, 2, true)],
        &[alu(export(63, r(1))), alu(export(62, r(0)))],
    );
    let t = ok(&words, Vertex);
    assert!(t.info.point_size_export_ignored);
    assert!(t.info.writes_position);
}

#[test]
fn malformed_programs_are_errors() {
    let malformed = |words: &[u32]| {
        assert!(
            matches!(translate(words, Pixel), Err(Error::Malformed(_))),
            "{words:08x?}"
        )
    };
    malformed(&[]);
    malformed(&[0, 0]);
    // Exec past the end of the program.
    let mut words = assemble(&[exec(0, 1, true)], &[alu(export(0, r(0)))]);
    words.truncate(3);
    malformed(&words);
    // Invalid vector opcode inside an exec.
    let mut words = assemble(&[exec(0, 1, true)], &[alu(export(0, r(0)))]);
    words[5] |= 31 << 24;
    malformed(&words);
    // Jump past the end.
    let words = assemble(
        &[
            CfInstr::CondJmp {
                address: 40,
                cond: BranchCond::Always,
                direction: false,
            },
            exec(0, 1, true),
        ],
        &[alu(export(0, r(0)))],
    );
    malformed(&words);
    // Invalid export register.
    malformed(&assemble(&[exec(0, 1, true)], &[alu(export(20, r(0)))]));
}

/// Random programs: translation never panics, and every program it accepts
/// is valid WGSL.
#[test]
fn random_programs_never_panic() {
    let mut g = Lcg(99);
    let mut accepted = 0;
    for i in 0..400 {
        let len = 3 * (1 + g.next() as usize % 12);
        let mut words: Vec<u32> = (0..len).map(|_| g.next()).collect();
        // Make most programs at least start with a plausible exec so the
        // translator gets past the control-flow scan.
        if i % 2 == 0 {
            let n = (len / 3) as u32;
            let (lo, hi) = encode_cf(&CfInstr::Exec(Exec {
                sequence: g.next() & 0xFFF,
                ..Exec::new(1, (n - 1).min(6), g.next() & 1 != 0)
            }));
            words[0] = lo;
            words[1] = (words[1] & 0xFFFF_0000) | hi;
        }
        let stage = if g.next() & 1 != 0 { Pixel } else { Vertex };
        if let Ok(t) = translate(&words, stage) {
            common::validate(&t.wgsl);
            accepted += 1;
        }
    }
    assert!(accepted > 0, "fuzzing never produced a valid program");
}

/// Builds well-formed random ALU programs (every opcode mix, export, modifiers)
/// and checks they all validate.
#[test]
fn random_alu_programs_validate() {
    let mut g = Lcg(7);
    for _ in 0..300 {
        let stage = if g.next() & 1 != 0 { Pixel } else { Vertex };
        let mut instrs = Vec::new();
        for _ in 0..6 {
            let vops = VectorOp::ALL;
            let sops = ScalarOp::ALL;
            let mut a = AluInstr::nop();
            a.vector_op = vops[g.next() as usize % vops.len()];
            a.scalar_op = sops[g.next() as usize % sops.len()];
            let is_kill = |a: &AluInstr| {
                matches!(
                    a.vector_op,
                    VectorOp::KillEq | VectorOp::KillGt | VectorOp::KillGe | VectorOp::KillNe
                ) || matches!(
                    a.scalar_op,
                    ScalarOp::KillsEq
                        | ScalarOp::KillsGt
                        | ScalarOp::KillsGe
                        | ScalarOp::KillsNe
                        | ScalarOp::KillsOne
                )
            };
            if stage == Vertex && is_kill(&a) {
                continue;
            }
            for s in &mut a.src {
                *s = AluSrc {
                    reg: g.next() & 0xFF,
                    is_temp: g.next() & 1 != 0,
                    swizzle: g.next() & 0xFF,
                    negate: g.next() & 1 != 0,
                };
            }
            a.vector_dest = g.next() & 63;
            a.scalar_dest = g.next() & 63;
            a.vector_dest_relative = g.next() & 1 != 0;
            a.scalar_dest_relative = g.next() & 1 != 0;
            a.vector_write_mask = g.next() & 15;
            a.scalar_write_mask = g.next() & 15;
            a.vector_saturate = g.next() & 1 != 0;
            a.scalar_saturate = g.next() & 1 != 0;
            a.abs_constants = g.next() & 1 != 0;
            a.const0_relative = g.next() & 1 != 0;
            a.const1_relative = g.next() & 1 != 0;
            a.const_relative_a0 = g.next() & 1 != 0;
            a.predicate = if g.next() & 1 != 0 {
                Some(g.next() & 1 != 0)
            } else {
                None
            };
            if g.next() % 3 == 0 {
                let reg = match stage {
                    Vertex => [0, 5, 15, 62, 63][g.next() as usize % 5],
                    Pixel => g.next() % 4,
                };
                a = a.exported(reg);
            }
            instrs.push(alu(a));
        }
        if instrs.is_empty() {
            continue;
        }
        let words = assemble(&[exec(0, instrs.len() as u32, true)], &instrs);
        ok(&words, stage);
    }
}

fn reach(fetch_const: u32, stride: u32, bounded: bool, first: i32, end: i32) -> VertexFetchReach {
    VertexFetchReach {
        fetch_const,
        stride,
        bounded,
        first,
        end,
    }
}

/// A vfetch_mini reads through its vfetch_full's constant and stride, so
/// their words merge into one reach.
#[test]
fn vertex_fetch_reach_merges_full_and_mini() {
    let pos = VertexFetch::full(1, 0, 3, VertexFormat::F32_32_32_FLOAT, 6, -1);
    let mut col = VertexFetch::full(2, 0, 0, VertexFormat::F16_16_16_16, 1, 4);
    col.mini = true;
    let other = VertexFetch::full(3, 0, 9, VertexFormat::F32_FLOAT, 0, 2);
    let words = assemble(
        &[exec(0, 4, true)],
        &[
            vfetch(pos),
            vfetch(col),
            vfetch(other),
            alu(export(62, r(1))),
        ],
    );
    let t = ok(&words, Vertex);
    assert_eq!(
        t.info.vertex_fetch_reach,
        [reach(3, 6, true, -1, 6), reach(9, 0, true, 2, 3)]
    );
}

/// Only an index that is still the starting vertex index is bounded by the
/// draw's indices; stride 0 needs no index.
#[test]
fn vertex_fetch_reach_bounds_only_the_vertex_index() {
    let f = |src| VertexFetch::full(1, src, 0, VertexFormat::F32_FLOAT, 2, 0);
    let bounded = |instrs: &[Instr], stage| {
        let words = assemble(&[exec(0, instrs.len() as u32, true)], instrs);
        let t = ok(&words, stage);
        t.info
            .vertex_fetch_reach
            .iter()
            .map(|r| r.bounded)
            .collect::<Vec<_>>()
    };
    let out = alu(export(62, r(1)));
    assert_eq!(bounded(&[vfetch(f(0)), out], Vertex), [true]);
    // Another register, or r0 after a write to r0.x.
    assert_eq!(bounded(&[vfetch(f(2)), out], Vertex), [false]);
    let write_r0 = alu(mov(0, mask("x"), r(1)));
    assert_eq!(bounded(&[write_r0, vfetch(f(0)), out], Vertex), [false]);
    // A write to r0.y, or to r0 after the fetch, leaves r0.x alone.
    let write_r0y = alu(mov(0, mask("y"), r(1)));
    assert_eq!(bounded(&[write_r0y, vfetch(f(0)), out], Vertex), [true]);
    assert_eq!(bounded(&[vfetch(f(0)), write_r0, out], Vertex), [true]);
    // A fetch into r0.x before the next fetch.
    let mut into_r0 = VertexFetch::full(0, 0, 1, VertexFormat::F32_FLOAT, 1, 0);
    into_r0.dest_swizzle = fetch_dest_swz("xyzw");
    assert_eq!(
        bounded(&[vfetch(into_r0), vfetch(f(0)), out], Vertex),
        [true, false]
    );
    // A relative index, or another component.
    let mut rel = f(0);
    rel.src_relative = true;
    assert_eq!(bounded(&[vfetch(rel), out], Vertex), [false]);
    let mut y = f(0);
    y.src_swizzle = 1;
    assert_eq!(bounded(&[vfetch(y), out], Vertex), [false]);
    // Stride 0 reads the same words whatever the index.
    let mut flat = f(2);
    flat.stride = 0;
    assert_eq!(bounded(&[vfetch(flat), out], Vertex), [true]);
    // r0 of a pixel shader is an interpolator.
    assert_eq!(
        bounded(&[vfetch(f(0)), alu(export(0, r(1)))], Pixel),
        [false]
    );
}

/// A backward jump can run the fetch after the later r0 write.
#[test]
fn vertex_fetch_reach_with_a_backward_jump() {
    let jump_back = CfInstr::CondJmp {
        address: 0,
        cond: BranchCond::Bool {
            index: 0,
            value: true,
        },
        direction: true,
    };
    let instrs = [
        vfetch(VertexFetch::full(1, 0, 0, VertexFormat::F32_FLOAT, 2, 0)),
        alu(mov(0, mask("x"), r(1))),
        alu(export(62, r(1))),
    ];
    let t = ok(
        &assemble(&[exec(0, 2, false), jump_back, exec(2, 1, true)], &instrs),
        Vertex,
    );
    assert_eq!(t.info.vertex_fetch_reach, [reach(0, 2, false, 0, 1)]);
    // Without the r0 write the jump changes nothing.
    let instrs = [instrs[0], alu(mov(2, mask("x"), r(1))), instrs[2]];
    let t = ok(
        &assemble(&[exec(0, 2, false), jump_back, exec(2, 1, true)], &instrs),
        Vertex,
    );
    assert_eq!(t.info.vertex_fetch_reach, [reach(0, 2, true, 0, 1)]);
}

/// A vfetch_mini reads through whichever vfetch_full ran last. When the
/// program-order one may be skipped (predicated, conditional exec or after a
/// forward jump), the mini's words also reach the earlier full's constant.
#[test]
fn vertex_fetch_reach_mini_after_a_skippable_full() {
    let a = VertexFetch::full(1, 0, 1, VertexFormat::F32_FLOAT, 4, 0);
    let b = VertexFetch::full(1, 0, 2, VertexFormat::F32_FLOAT, 4, 0);
    let mut mini = VertexFetch::full(2, 0, 0, VertexFormat::F32_FLOAT, 4, 3);
    mini.mini = true;
    let out = alu(export(62, r(1)));
    let both = [reach(1, 4, true, 0, 4), reach(2, 4, true, 0, 4)];

    // Predicated full.
    let mut pb = b;
    pb.predicate = Some(true);
    let instrs = [vfetch(a), vfetch(pb), vfetch(mini), out];
    let t = ok(&assemble(&[exec(0, 4, true)], &instrs), Vertex);
    assert_eq!(t.info.vertex_fetch_reach, both);

    // Full in a conditional exec.
    let cond = CfInstr::Exec(Exec::new(1, 1, false).with_cond(ExecCond::Bool {
        index: 0,
        value: true,
        predicate_clean: true,
    }));
    let instrs = [vfetch(a), vfetch(b), vfetch(mini), out];
    let cf = [exec(0, 1, false), cond, exec(2, 2, true)];
    let t = ok(&assemble(&cf, &instrs), Vertex);
    assert_eq!(t.info.vertex_fetch_reach, both);

    // Full after a forward jump that can pass over it.
    let jump = CfInstr::CondJmp {
        address: 3,
        cond: BranchCond::Bool {
            index: 0,
            value: true,
        },
        direction: false,
    };
    let cf = [exec(0, 1, false), jump, exec(1, 1, false), exec(2, 2, true)];
    let t = ok(&assemble(&cf, &instrs), Vertex);
    assert_eq!(t.info.vertex_fetch_reach, both);

    // An unconditional full replaces the earlier one.
    let t = ok(&assemble(&[exec(0, 4, true)], &instrs), Vertex);
    assert_eq!(
        t.info.vertex_fetch_reach,
        [reach(1, 4, true, 0, 1), reach(2, 4, true, 0, 4)]
    );
}

/// Steps a runaway program may take over one draw before Windows' 2 s GPU
/// timeout is at risk: about 2^34 control-flow steps.
const RUNAWAY_DRAW_STEP_BUDGET: u64 = 1 << 34;

/// Pixels of a full-screen pass at 1280x720 and drawing scale 2.
const FULL_SCREEN_PIXELS_AT_SCALE_2: u64 = 2560 * 1440;

#[test]
fn watchdog_floor_keeps_a_runaway_full_screen_pass_under_the_gpu_timeout() {
    // A long drive hit a GPU reset; at 65536 steps one runaway full-screen
    // pass at scale 2 was 2.4e11 steps, over the budget. At 4096 it is
    // 1.5e10, a margin of only about 1.1x: a bigger scale needs a lower limit.
    // A program that can run away gets this floor; any other gets a higher
    // limit from watchdog_steps that it never reaches.
    let runaway = u64::from(WATCHDOG_STEPS) * FULL_SCREEN_PIXELS_AT_SCALE_2;
    assert!(
        runaway <= RUNAWAY_DRAW_STEP_BUDGET,
        "{runaway} steps per runaway full-screen pass"
    );
}

/// `n` no-op control-flow instructions, to pad a loop body.
fn nops(n: usize) -> Vec<CfInstr> {
    vec![CfInstr::Nop; n]
}

fn loop_start(address: u32) -> CfInstr {
    CfInstr::LoopStart {
        address,
        repeat: false,
        loop_id: 0,
    }
}

fn loop_end(address: u32) -> CfInstr {
    CfInstr::LoopEnd {
        address,
        loop_id: 0,
        predicated_break: None,
    }
}

#[test]
fn a_program_without_loops_or_calls_gets_the_floor() {
    assert_eq!(watchdog_steps(&[exec(0, 1, true)]), WATCHDOG_STEPS);
    assert_eq!(watchdog_steps(&[]), WATCHDOG_STEPS);
    assert_eq!(watchdog_steps(&nops(5000)), 5000);
}

#[test]
fn a_full_loop_with_a_long_body_fits_its_limit() {
    // 255 passes of 20 body steps plus LoopEnd: over the 4096 floor.
    let mut cf = vec![loop_start(22)];
    cf.extend(nops(20));
    cf.push(loop_end(1));
    cf.push(exec(0, 1, true));
    let needed = 1 + 255 * 21 + 1;
    assert!(watchdog_steps(&cf) >= needed, "{}", watchdog_steps(&cf));
}

#[test]
fn nested_full_loops_fit_their_limit() {
    // loop { loop { 3 steps } }: 255 * (1 + 255 * 4 + 1) steps and more.
    let cf = [
        loop_start(6),
        loop_start(5),
        CfInstr::Nop,
        CfInstr::Nop,
        CfInstr::Nop,
        loop_end(2),
        loop_end(1),
        exec(0, 1, true),
    ];
    let needed = 1 + 255 * (1 + 255 * 4 + 1) + 1;
    assert!(watchdog_steps(&cf) >= needed, "{}", watchdog_steps(&cf));
}

#[test]
fn a_call_counts_every_loop_level() {
    // A loop in a subroutine that calls itself nests 4 loops deep.
    let call = CfInstr::CondCall {
        address: 1,
        cond: BranchCond::Always,
    };
    let cf = [
        exec(0, 1, true),
        loop_start(5),
        call,
        loop_end(2),
        CfInstr::Return,
    ];
    assert_eq!(watchdog_steps(&cf), u32::MAX);
}

#[test]
fn calls_without_loops_scale_by_the_call_frames() {
    // One call site and no loop: up to (1 + 1)^4 frames, each walking all
    // 302 instructions once.
    let mut cf = nops(300);
    cf.push(CfInstr::CondCall {
        address: 0,
        cond: BranchCond::Always,
    });
    cf.push(CfInstr::Return);
    assert_eq!(watchdog_steps(&cf), 302 * 16);
}

#[test]
fn the_limit_saturates_instead_of_overflowing() {
    // Four nested loops around one step: 9 x 255^4 steps.
    let cf = [
        loop_start(9),
        loop_start(8),
        loop_start(7),
        loop_start(6),
        CfInstr::Nop,
        loop_end(4),
        loop_end(3),
        loop_end(2),
        loop_end(1),
    ];
    assert_eq!(watchdog_steps(&cf), u32::MAX);
}

/// A loop around a call whose subroutine holds a loop: a bound past u32::MAX.
fn loops_and_a_call() -> Vec<CfInstr> {
    let call = CfInstr::CondCall {
        address: 4,
        cond: BranchCond::Always,
    };
    vec![
        loop_start(3),
        call,
        loop_end(1),
        exec(0, 1, true),
        loop_start(6),
        loop_end(5),
        CfInstr::Return,
    ]
}

#[test]
fn a_runaway_with_loops_and_a_call_gets_the_floor() {
    let mut cf = loops_and_a_call();
    assert_eq!(watchdog_steps(&cf), u32::MAX);
    // A jump back to the start whenever b0 holds.
    cf.push(CfInstr::CondJmp {
        address: 0,
        cond: BranchCond::Bool {
            index: 0,
            value: true,
        },
        direction: true,
    });
    assert_eq!(watchdog_steps(&cf), WATCHDOG_STEPS);
    let runaway = u64::from(watchdog_steps(&cf)) * FULL_SCREEN_PIXELS_AT_SCALE_2;
    assert!(runaway <= RUNAWAY_DRAW_STEP_BUDGET, "{runaway}");
}

#[test]
fn a_loop_that_skips_backward_gets_the_floor() {
    // With a zero count, or the loop stack full, LoopStart goes to itself.
    let mut cf = loops_and_a_call();
    cf[4] = loop_start(4);
    assert_eq!(watchdog_steps(&cf), WATCHDOG_STEPS);
}

/// `when b0` jump to `address`.
fn jump(address: u32) -> CfInstr {
    CfInstr::CondJmp {
        address,
        cond: BranchCond::Bool {
            index: 0,
            value: true,
        },
        direction: false,
    }
}

#[test]
fn loops_that_push_a_fresh_count_again_and_again_get_the_floor() {
    let call = CfInstr::CondCall {
        address: 4,
        cond: BranchCond::Always,
    };
    for (what, cf) in [
        // An end with no start pops, falls into a start that pushes a fresh
        // count, and a later end jumps back to the first.
        (
            "an end without a start",
            vec![
                loop_end(1),
                loop_start(2),
                loop_end(0),
                call,
                CfInstr::Return,
            ],
        ),
        // The inner end jumps back before its own start.
        (
            "an end that leaves its body",
            vec![loop_start(4), loop_end(1), loop_start(3), loop_end(1)],
        ),
        // The outer end jumps into the inner body, past the inner start.
        (
            "an end that lands in an inner body",
            vec![
                loop_start(5),
                loop_start(4),
                CfInstr::Nop,
                loop_end(2),
                loop_end(2),
            ],
        ),
        // Out of an inner loop: the outer end counts the inner count down
        // and the inner start pushes a fresh one each pass.
        (
            "a break out of a nested loop",
            vec![
                loop_start(6),
                loop_start(5),
                jump(5),
                CfInstr::Nop,
                loop_end(3),
                loop_end(1),
            ],
        ),
        // A top-level break in a subroutine a loop calls: the caller's end
        // counts the subroutine's count down instead of its own.
        (
            "a break with calls",
            vec![
                loop_start(3),
                call,
                loop_end(1),
                exec(0, 1, true),
                loop_start(7),
                jump(7),
                loop_end(5),
                CfInstr::Return,
            ],
        ),
        (
            "a jump into a body",
            padded(vec![jump(2), loop_start(4), CfInstr::Nop, loop_end(2)]),
        ),
        // Called from a loop: the return leaves its count for the caller's
        // end to count down.
        (
            "a return inside a body",
            vec![
                loop_start(3),
                call,
                loop_end(1),
                exec(0, 1, true),
                loop_start(7),
                CfInstr::Return,
                loop_end(5),
            ],
        ),
        (
            "a start without an end",
            padded(vec![loop_start(2), CfInstr::Nop]),
        ),
        (
            "a call into a body",
            padded(vec![
                CfInstr::CondCall {
                    address: 3,
                    cond: BranchCond::Always,
                },
                exec(0, 1, true),
                loop_start(5),
                CfInstr::Nop,
                loop_end(3),
                CfInstr::Return,
            ]),
        ),
        // The first loop's skip lands in the second loop's body.
        (
            "a skip into another body",
            padded(vec![
                loop_start(4),
                CfInstr::Nop,
                loop_end(1),
                loop_start(6),
                CfInstr::Nop,
                loop_end(4),
            ]),
        ),
    ] {
        assert_eq!(watchdog_steps(&cf), WATCHDOG_STEPS, "{what}");
    }
    assert_eq!(watchdog_steps(&padded(Vec::new())), u32::MAX, "the tail");
}

/// `cf` with a loop around a call after it, so that unless it can run away
/// its bound is u32::MAX, far above the floor.
fn padded(mut cf: Vec<CfInstr>) -> Vec<CfInstr> {
    let n = cf.len() as u32;
    let sub = n + 4;
    cf.extend([
        loop_start(n + 3),
        CfInstr::CondCall {
            address: sub,
            cond: BranchCond::Always,
        },
        loop_end(n + 1),
        exec(0, 1, true),
        CfInstr::Return,
    ]);
    cf
}

#[test]
fn clean_jumps_around_loops_keep_the_bound() {
    // A call outside every loop body, then a break out of an outermost
    // loop, and a loop that skips to its own end.
    let call = CfInstr::CondCall {
        address: 9,
        cond: BranchCond::Always,
    };
    let cf = [
        call,
        loop_start(5),
        jump(5),
        CfInstr::Nop,
        loop_end(2),
        loop_start(6),
        loop_end(6),
        exec(0, 1, true),
        CfInstr::Nop,
        CfInstr::Return,
    ];
    assert_eq!(watchdog_steps(&cf), u32::MAX);
    // An if around the loop, a skip past it inside the loop's body, and a
    // break out of an outermost loop in a program without calls.
    let cf = [
        jump(5),
        loop_start(5),
        jump(3),
        CfInstr::Nop,
        loop_end(2),
        loop_start(8),
        jump(8),
        loop_end(6),
        exec(0, 1, true),
    ];
    assert!(
        watchdog_steps(&cf) > WATCHDOG_STEPS,
        "{}",
        watchdog_steps(&cf)
    );
}

#[test]
fn a_long_runaway_may_still_walk_its_instructions_once() {
    let mut cf = nops(5000);
    cf.push(CfInstr::CondJmp {
        address: 0,
        cond: BranchCond::Always,
        direction: true,
    });
    assert_eq!(watchdog_steps(&cf), 5001);
}

#[test]
fn a_looping_program_is_translated_with_its_own_limit() {
    let mut cf = vec![loop_start(22)];
    cf.extend(nops(20));
    cf.push(loop_end(1));
    cf.push(exec(0, 1, true));
    // Control flow is assembled in pairs; an even count keeps it as is.
    cf.push(CfInstr::Nop);
    let t = ok(&assemble(&cf, &[alu(export(0, r(1)))]), Pixel);
    has(&t, &format!("steps >= {}u", watchdog_steps(&cf)));
}

#[test]
fn a_backward_jump_that_always_loops_is_cut_by_the_watchdog() {
    // exec; jump back to 0 whenever b0 holds (a bad constant never clears it).
    let cf = [
        exec(0, 1, false),
        CfInstr::CondJmp {
            address: 0,
            cond: BranchCond::Bool {
                index: 0,
                value: true,
            },
            direction: true,
        },
        exec(1, 1, true),
    ];
    let words = assemble(&cf, &[alu(mov(1, mask("x"), r(1))), alu(export(0, r(1)))]);
    let t = ok(&words, Pixel);
    has(&t, &format!("steps >= {WATCHDOG_STEPS}u"));
    has(&t, "pc = 0u;");
}

#[test]
fn record_group0_takes_the_record_on_entry() {
    let v = assemble(&[exec(0, 1, true)], &[alu(export(62, r(0)))]);
    let vs = translate_with(&v, Vertex, None, Group0::Record).unwrap();
    common::validate(&vs.wgsl);
    has(&vs, xenon_shader::RECORD_VS_ENTRY);
    has(&vs, "@location(16) @interpolate(flat) xe_rec_at: u32,");
    has(&vs, "out.xe_rec_at = xe_rec[1].w;");
    assert_eq!(vs.wgsl.matches("instance_index").count(), 1);
    assert!(!translate(&v, Vertex)
        .unwrap()
        .wgsl
        .contains("instance_index"));
    // A pixel shader with no interpolators still takes the record.
    let p = assemble(
        &[exec(0, 1, true)],
        &[alu(export(0, AluSrc::constant(3, SWZ_XYZW)))],
    );
    let ps = translate_with(&p, Pixel, None, Group0::Record).unwrap();
    common::validate(&ps.wgsl);
    assert_eq!(ps.info.interpolators_read, 0);
    has(&ps, "fn ps_main(input: PsIn)");
    has(&ps, "    xe_rec_load(input.xe_rec_at);\n");
    has(&ps, "xe_quads[xe_rec[1].y + i]");
    has(&ps, "xe_fc(FC3)");
}

/// A getWeights of `dim` with `unnormalized` coordinates and offsets.
fn weights(dim: TextureDim, unnormalized: bool, offset: [i32; 3]) -> xenon_shader::Translated {
    let mut tf = TextureFetch::fetch_2d(0, 1, 5);
    tf.op = TextureOp::GetWeights;
    tf.dim = dim;
    tf.unnormalized = unnormalized;
    tf.offset = offset;
    // x, y, z: two bits per component.
    tf.src_swizzle = 0b10_01_00;
    ok(&assemble(&[exec(0, 1, true)], &[tfetch(tf)]), Pixel)
}

/// getWeights is the fraction of the coordinates in guest texels less half
/// a texel (Xenia's translators), with no texture bound.
#[test]
fn get_weights_is_the_texel_fraction() {
    let t = weights(TextureDim::D2, false, [0; 3]);
    assert_eq!(t.info.textures_used, 0);
    has(&t, "xe_tfetch_size(");
    has(&t, "fract((r[1].xy) * xe_tfetch_size(");
    has(&t, "vec2<f32>(-0.5f, -0.5f))");
    has(&t, ", 0.0, 0.0);");

    // Unnormalized coordinates are texels already; offsets are half texels.
    let t = weights(TextureDim::D2, true, [2, -1, 0]);
    has(&t, "fract(r[1].xy + vec2<f32>(0.5f, -1.0f))");

    let t = weights(TextureDim::D1, false, [0; 3]);
    has(&t, "fract((r[1].x) * xe_tfetch_size(");
    has(&t, ".x + -0.5f), 0.0, 0.0, 0.0);");

    let t = weights(TextureDim::D3OrStacked, false, [0, 0, 1]);
    assert_eq!(t.info.textures_3d_or_stacked, 0);
    has(&t, "fract((r[1].xyz) * xe_tfetch_size_3d(");
    has(&t, "vec3<f32>(-0.5f, -0.5f, 0.0f))");

    // Vertex shaders too: no derivatives needed.
    let mut tf = TextureFetch::fetch_2d(0, 1, 5);
    tf.op = TextureOp::GetWeights;
    ok(&assemble(&[exec(0, 1, true)], &[tfetch(tf)]), Vertex);
}

/// `alloc export`, then `mad eA, r0.xxxx, c1, c0` and eM0 = r1, eM1 = r2
/// (predicated), and an export of position.
fn memexport_program() -> Vec<u32> {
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
        &[alloc, exec(0, 4, false), alloc, exec(4, 1, true)],
        &[
            alu(ea),
            alu(export(33, r(1))),
            alu(export(34, r(2)).predicated(true)),
            alu(export(62, r(0))),
            alu(export(33, r(3))),
        ],
    )
}

/// The vertex module drops memory exports; the memory export module keeps
/// them, flushing at each alloc and at the end, in both group 0 forms.
#[test]
fn memory_export_module() {
    let words = memexport_program();
    let t = ok(&words, Vertex);
    assert!(t.info.memory_export);
    assert!(t.info.writes_position);
    for name in ["xe_mx", "xe_ea", "xe_em"] {
        assert!(!t.wgsl.contains(name), "{name} in:\n{}", t.wgsl);
    }
    for group0 in [Group0::Dynamic, Group0::Record] {
        let m = translate_memory_export(&words, group0).expect("memory export module");
        common::validate(&m.wgsl);
        assert!(m.info.memory_export);
        let m = |needle: &str| {
            assert!(
                m.wgsl.contains(needle),
                "missing `{needle}` in:\n{}",
                m.wgsl
            )
        };
        m(&format!(
            "@compute @workgroup_size({})\nfn {}(",
            xenon_shader::MEMEXPORT_WORKGROUP,
            xenon_shader::MEMEXPORT_ENTRY
        ));
        m("@group(2) @binding(0) var<storage, read_write> xe_mx: array<atomic<u32>>;");
        m("xe_ea.x = vr.x;");
        m("xe_em[0].x = vr.x;");
        m("xe_em[1].x = vr.x;");
        m("xe_em_written |= 1u;");
        m("xe_em_written |= 2u;");
        m("xe_mx_flush();\n            xe_ea = vec4<f32>(0.0);");
        m("    xe_mx_flush();\n}");
        m(match group0 {
            Group0::Dynamic => "@group(0) @binding(3) var<storage, read> xe_indices: array<u32>;",
            Group0::Record => "xe_rec_load(atomicLoad(&xe_mx[2]));",
        });
    }
    // A program without memory export has no export module.
    let plain = assemble(&[exec(0, 1, true)], &[alu(export(62, r(0)))]);
    assert!(matches!(
        translate_memory_export(&plain, Group0::Dynamic),
        Err(Error::Malformed(_))
    ));
}
