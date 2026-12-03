// float20e4 (Xenia src/xenia/gpu/xenos.cc Float20e4To32) lives in
// xenon-texture; the zero
// texture bound for a slot without a usable texture matches the null images
// (cleared to 0, 0, 0, 0) of src/xenia/gpu/vulkan/vulkan_texture_cache.cc; the
// 8_8_8_8 colour clear packing (red in the low byte) follows
// src/xenia/gpu/shaders/pixel_formats.xesli; render target formats and
// RB_*_INFO fields follow src/xenia/gpu/xenos.h and registers.h; resolve
// clears follow IsClearingColor in src/xenia/gpu/draw_util.h; the rectangle
// list fourth corner (longest edge, v3 = (v1 - v0) + v2 in strip order for
// the position and every interpolator) follows the kRectangleList geometry
// shader in src/xenia/gpu/vulkan/vulkan_pipeline_cache.cc, no face culling
// for rectangle lists follows IsPrimitivePolygonal in draw_util.h, and the
// surface pitch 0 skip follows IsRasterizationPotentiallyDone in
// draw_util.cc; pixel parameter generation setup follows
// Shader::GetInterpolatorInputMask in shader_translator.cc and the pixel
// shader modification in vulkan/vulkan_pipeline_cache.cc; EDRAM ownership
// transfers between colour and depth (and the per-bit stencil passes without
// stencil export) follow src/xenia/gpu/render_target_cache.cc and the
// transfer shaders of d3d12/d3d12_render_target_cache.cc (BSD 3-Clause, see
// CREDITS.md).

//! `xenon-draw`: a headless wgpu drawer for recorded Xenos command lists.
//!
//! [`Drawer::replay`] walks a [`xenon_gpu::Command`] list (from
//! [`xenon_gpu::Recorder`]) and draws it into offscreen render targets: it
//! keeps its own register file, translates the loaded shader programs with
//! [`xenon_shader::translate`], decodes textures with [`xenon_texture`],
//! performs EDRAM resolves into guest memory and turns swaps into [`Frame`]s
//! that can be written as PNG files. There is no window and no surface.
//!
//! # EDRAM model
//!
//! Every render target is its own wgpu texture keyed by
//! [`RenderTargetKey`]: EDRAM base tile, surface pitch and format. A target
//! is `pitch` pixels wide and [`RENDER_TARGET_HEIGHT`] pixels high (the
//! EDRAM holds 2048 rows of 1280 32-bit pixels). Its texture holds
//! [`Drawer::scale`] host pixels per guest pixel on each axis: draws,
//! clears and transfers address host pixels, resolves and readbacks
//! decimate them back to guest pixels ([`formats::decimate`]). Each GPU
//! resolve is also kept at the scale beside its guest bytes: a texture
//! fetch of its destination samples those host pixels, and with
//! [`Drawer::sharp_front`] a swap's frame is made from them.
//!
//! Each target records when it was last written (draw or clear; a transfer
//! gives the target its source's stamp, so neither is transferred back)
//! and with how many samples per pixel. Two targets at one base are on the
//! same EDRAM tiles when their rows are as wide in samples (pitch times
//! samples across), whatever their sample counts: a 4x MSAA surface at
//! half the pitch of a 2x one, as games clear a tile with a quarter of the
//! pixels. When a draw, clear or resolve uses a target and the newest
//! write to its tiles went to another such target, that one's pixels are
//! first transferred into it, as Xenia's render target cache transfers
//! EDRAM ownership: the EDRAM is one memory, so the newest write wins
//! whatever its format. Between `k_8_8_8_8` colour, kD24S8 and kD24FS8
//! the pixels are drawn as the shared 32-bit EDRAM word (colour `r | g <<
//! 8 | b << 16 | a << 24`; depth `depth24 << 8 | stencil`, converted like
//! the depth clear and the depth resolve) by the fullscreen passes of
//! `transfer.wgsl`, each destination pixel reading the source pixel of its
//! first sample, in the other 40-sample half of its tile between colour and
//! depth (Xenos stores depth tiles with their halves swapped). Between
//! `k_2_10_10_10` and its 7e3 form the word is `r | g << 10 | b << 20 |
//! a << 30`, 10-bit unorm or 7e3 per channel, so 7e3 colour resolved as
//! raw 2_10_10_10 keeps its bits. A depth target's word also reaches
//! those two and `k_16_16` (red the low 16 bits, as snorm16), since games
//! clear such colour targets with a depth-only draw at their base. Depth
//! destinations take `frag_depth`, then, without
//! shader stencil export, the stencil one bit per pass as Xenia does.
//! A resolve's colour clear also clears the colour targets of other
//! formats on the same words (one base, pitch, sample count and sample
//! size), each in its own format, before the resolve's own target.
//! Other aliasing is not modelled: each key keeps its own pixels. A newer
//! target on the same tiles that cannot be transferred (a colour format
//! other than `k_8_8_8_8`), a newer target at the same base and pitch
//! with rows of another width (64bpp), or a newer target at another base
//! or row width whose tiles overlap
//! (estimated from the rows written), is only reported in
//! [`Report::warnings`]; colour targets of different formats at one base
//! and pitch are not reported.
//!
//! At the end of a replay a target is dropped when a newer one on the same
//! tiles, whose words transfer to it, has written all its rows: used again,
//! it is made anew and takes that newer target's words. Past a bound on
//! their host memory the least recently written targets are dropped too
//! (see `Written::age`).
//!
//! Colour targets ([`TargetFormat`]; formats with one bit layout share a
//! key):
//!
//! - `k_8_8_8_8` and `k_8_8_8_8_GAMMA` as `Rgba8Unorm`. The gamma format is
//!   drawn and resolved as plain 8_8_8_8, without the piecewise-linear gamma
//!   conversion.
//! - `k_2_10_10_10` and `k_2_10_10_10_AS_10_10_10_10` as `Rgb10a2Unorm`.
//! - `k_2_10_10_10_FLOAT` and `k_2_10_10_10_FLOAT_AS_16_16_16_16` (7e3 RGB in
//!   [0, 31.875], 2-bit alpha) as `Rgba16Float`, as Xenia hosts them. The
//!   pixel shader's colour is clamped to [0, 31.875] and alpha to [0, 1]
//!   when blending is off; with blending only alpha is clamped, as Xenia's
//!   EDRAM emulation does. The blend result itself is not clamped and keeps
//!   half precision until a resolve quantises it (see below).
//! - `k_16_16_16_16_FLOAT` as `Rgba16Float`.
//! - `k_32_FLOAT` as `R32Float` and `k_32_32_FLOAT` as `Rg32Float`, drawn
//!   without blending (a warning) and resolvable to `k_32_FLOAT` /
//!   `k_32_32_FLOAT` with their float bits kept, unsaturated.
//! - `k_16_16_FLOAT` as `Rg16Float`.
//! - `k_16_16` and `k_16_16_16_16` (16-bit fixed point in [-32, 32]) as
//!   `Rg16Snorm` / `Rgba16Snorm` holding the value / 32, Xenia's full-range
//!   host path: the pixel shader's colour is divided by 32 (so blending
//!   works on the value / 32, as in Xenia) and a resolve unpacks the 16
//!   bits as `x * 32 / 32767`, floored at -1, like Xenia's resolve shader.
//!   They need a host that renders into 16-bit snorm
//!   ([`Drawer::snorm16`]) and are unsupported without one; where the
//!   host cannot blend snorm16 they are drawn without blending (a warning).
//!
//! All four render targets (`RB_COLOR_INFO_RT[0..4]`) are drawn, each with
//! its own `RB_COLOR_MASK` bits, `RB_BLENDCONTROL_RT` blend and output
//! clamp; a target is skipped when the pixel shader does not export it.
//! The pixel shader's colour is scaled by `2^color_exp_bias`
//! (`RB_COLOR_INFO` bits 20..25, signed) before the output clamp, as Xenia
//! does.
//! MSAA surfaces are drawn and resolved with one sample per pixel (a
//! warning).
//! Resolve clears decode the 64-bit value `RB_COLOR_CLEAR |
//! RB_COLOR_CLEAR_LO << 32` per format ([`formats::clear_color`]).
//! Depth targets: `kD24S8` as `Depth24PlusStencil8` and `kD24FS8` as
//! `Depth32FloatStencil8` where the host has it, else `Depth32Float` without
//! stencil (the 20e4 float is stored at f32 precision). A pixel shader's
//! oDepth export is the draw's depth (`frag_depth`); a draw with no depth
//! target drops it.
//!
//! # Resolves
//!
//! A colour copy reads the rectangle back, takes each texel as the EDRAM
//! holds it (a 7e3 texel is rounded to 7e3 and its alpha to 2 bits, like
//! Xenia's dump of a host render target into EDRAM), applies the exponent
//! bias `2^copy_dest_exp_bias` and the red/blue swap, packs it like Xenia's
//! resolve shader (unorm: saturate, `x * max + 0.5` truncated) into
//! `k_8_8_8_8`, `k_2_10_10_10`, `k_16_16`, `k_16_16_16_16` (unorm),
//! `k_16_16_FLOAT`, `k_16_16_16_16_FLOAT`, `k_32_FLOAT` or `k_32_32_FLOAT`,
//! and tiles it into guest memory with the destination endian. A copy that
//! cannot be done is reported and the resolve's clears still run. Copy
//! commands are described at `Drawer::resolve` (`Raw` and `Convert` alike,
//! `Null` clears only, `ConstantOne` unsupported).
//!
//! A depth copy writes the raw 32-bit EDRAM word whatever the destination
//! format, as Xenia's fast resolve does: depth in bits 8..31 (`kD24S8` as
//! 24-bit unorm, rounded to nearest even; `kD24FS8` as 20e4, truncated like
//! Xenia's default) and stencil in
//! bits 0..7 (0 for a `kD24FS8` hosted without stencil), with the destination
//! endian and no bias or swap.
//!
//! # Draws
//!
//! The vertex shader's position goes through a WGSL epilogue the drawer
//! appends ([`state::epilogue_wgsl`]): PA_CL_VTE_CNTL's W/XY/Z formats, the
//! PA_CL_VPORT scale and offset (scale 1 and offset 0 when disabled, so the
//! position is then in window pixels), the window offset and the Direct3D 9
//! half-pixel centre, then conversion to the host's NDC for a viewport that
//! covers the whole render target. Interpolators the pixel shader reads but
//! the vertex shader does not write are added to the vertex outputs as
//! zero. With SQ_PROGRAM_CNTL.param_gen the pixel shader's register
//! SQ_CONTEXT_MISC.param_gen_pos holds the pixel position and the
//! facing / point / line flags instead ([`xenon_shader::ParamGen`]; points
//! get no sprite coordinates). Quad lists and triangle fans are expanded
//! to triangle lists by index. Rectangle lists draw six host vertices per rectangle through a
//! wrapper around the translated vertex shader that makes the fourth corner
//! from the three guest vertices after the vertex shader, as Xenia's
//! geometry shader does (`rect_list_wgsl`); they are never face culled.
//! Point lists draw one-pixel host points: `PA_SU_POINT_SIZE` is not
//! applied.
//!
//! Draws are recorded into one command buffer, in one render pass while
//! their render targets stay the same, with their buffers as slices of one
//! upload arena; the batch is submitted before each resolve, before each
//! EDRAM ownership transfer and at the end of [`Drawer::replay`].
//!
//! Draws while RB_SURFACE_INFO's pitch is 0 rasterize nothing, as in Xenia
//! (`IsRasterizationPotentiallyDone`): Direct3D draws before its first
//! render target setup. They are skipped with a warning.

pub mod formats;
pub mod frame;
pub mod indices;
mod manifest;
mod memexport;
pub mod resolve;
mod spans;
pub mod state;
mod tick;
mod watch;

use std::collections::hash_map::DefaultHasher;
use std::collections::hash_map::Entry;
use std::collections::BTreeMap;

/// The drawer's maps are looked up several times per draw with keys it
/// makes itself; Fx hashing costs a fraction of std's SipHash there.
type HashMap<K, V> =
    std::collections::HashMap<K, V, std::hash::BuildHasherDefault<rustc_hash::FxHasher>>;
type HashSet<K> = std::collections::HashSet<K, std::hash::BuildHasherDefault<rustc_hash::FxHasher>>;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tick::Tick;

use xenon_gpu::regs;
use xenon_gpu::{
    Command, CopyCommand, Draw, FetchConstantType, GuestRead, RegisterFile, Resolve, ShaderStage,
    SliceMemory, PHYSICAL_MASK,
};
use xenon_shader::Group0;
use xenon_shader::{
    ParamGen, ParamGenPrimitive, ShaderInfo, Translated, VertexFetchReach, DEPTH_MEMBER,
    DEPTH_STORE,
};
use xenon_texture::convert::float20e4_to_f32 as float20e4;

pub use frame::Frame;

/// Height in pixels of every render target texture.
pub const RENDER_TARGET_HEIGHT: u32 = 2048;

/// Default bound on every GPU wait.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Guest memory the drawer reads (vertices, indices, textures, resolve
/// rectangles, front buffers) and writes (MEM_WRITE packets, resolves).
pub trait GuestMemory: GuestRead {
    /// Writes `bytes` at guest physical `addr`; false (and nothing written)
    /// if any byte is unmapped.
    fn write_bytes(&mut self, addr: u32, bytes: &[u8]) -> bool;

    /// The physical `[start, end)` ranges the CPU (or anything else) wrote
    /// since the last call, merged, with the record reset; `None` (the
    /// default) when writes are not recorded and any byte may have changed.
    /// Lets textures looked up in one replay be used in the next without
    /// reading their guest bytes again.
    fn take_written(&mut self) -> Option<Vec<(u64, u64)>> {
        None
    }
}

/// Guest memory that remembers the ranges written through it, so the
/// textures read from them are looked up again.
struct Tracked<'a> {
    mem: &'a mut dyn GuestMemory,
    /// Physical `[start, end)` ranges written since the last drain.
    written: Vec<(u64, u64)>,
}

impl GuestRead for Tracked<'_> {
    fn read_u32(&self, addr: u32) -> Option<u32> {
        self.mem.read_u32(addr)
    }
    fn read_bytes(&self, addr: u32, len: usize) -> Option<Vec<u8>> {
        self.mem.read_bytes(addr, len)
    }
    fn read_into(&self, addr: u32, out: &mut [u8]) -> bool {
        self.mem.read_into(addr, out)
    }
}

impl GuestMemory for Tracked<'_> {
    fn write_bytes(&mut self, addr: u32, bytes: &[u8]) -> bool {
        let start = u64::from(addr & PHYSICAL_MASK);
        self.written.push((start, start + bytes.len() as u64));
        self.mem.write_bytes(addr, bytes)
    }
}

impl Tracked<'_> {
    /// Writes bytes the drawer already holds on the GPU (a kept resolve's),
    /// without recording them as a change.
    fn write_back(&mut self, addr: u32, bytes: &[u8]) -> bool {
        self.mem.write_bytes(addr, bytes)
    }
}

/// A front buffer copy on its way back: the buffer, its submission, and
/// how to read it (width, height, pitch, endian, swizzle).
struct LateFront {
    /// The frame's RGBA8 rows, decoded on the GPU (byte order, tiling and
    /// fetch constant 0's swizzle, as [`detile_front`] does).
    buf: wgpu::Buffer,
    /// The submitter's batch number of the batch that decodes into `buf`.
    sent: u64,
    size: (u32, u32),
    /// Set when `buf` is mapped: the submit thread asks right after it
    /// submits that batch, and the poll thread waits for it.
    mapped: Mapped,
}

/// A map request's result, set by whichever thread's poll maps the buffer.
type Mapped = Arc<Mutex<Option<Result<(), wgpu::BufferAsyncError>>>>;

/// Asks for `buf` to be mapped for reading; see [`Drawer::read_mapped`].
fn map_later(buf: &wgpu::Buffer) -> Mapped {
    let slot: Mapped = Arc::default();
    map_to(buf, slot.clone());
    slot
}

/// Asks for `buf` to be mapped for reading, the result into `slot`.
fn map_to(buf: &wgpu::Buffer, slot: Mapped) {
    buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        if let Ok(mut s) = slot.lock() {
            *s = Some(r);
        }
    });
}

/// Guest bytes that GPU resolves wrote, kept in a GPU buffer so that
/// textures fetched from them are decoded on the GPU instead of read back,
/// hashed, decoded and uploaded. The buffer always holds what guest memory
/// holds (or, for the `dirty` range, will hold once written back) over
/// `[lo, hi)`: it starts as a copy of guest memory, resolves write into it,
/// and any other write to the range drops it.
struct Mirror {
    lo: u64,
    hi: u64,
    buf: wgpu::Buffer,
    /// Physical ranges written by resolves and not yet written back to
    /// guest memory, sorted, apart and not touching.
    dirty: Vec<(u64, u64)>,
    /// Hash of each [`KEPT_BLOCK`] bytes of the buffer from `lo`, as it held
    /// them when made from guest memory or last read back, to notice CPU
    /// writes to guest memory since; `None` until a resolve that covers
    /// the block writes it back.
    hashes: Vec<Option<u64>>,
    /// Blocks checked against guest memory (or made from it) this replay.
    checked: Vec<bool>,
    /// Textures decoded from the buffer, by [`decode_key`] of the fetch
    /// constant.
    views: HashMap<[u32; 6], Kept>,
    /// Resolve bind groups writing into the buffer, by source texture and
    /// `resolve_pipelines` entry, the parameters in the arena at a dynamic
    /// offset. They hold the buffer, so they go when it does; also dropped
    /// when the arena is replaced, and at the end of a replay for textures
    /// no longer kept.
    groups: HashMap<(wgpu::Texture, usize), wgpu::BindGroup>,
    /// Decode bind groups reading the buffer, by `decode_pipelines` entry
    /// and parameters, the buffer read (the mirror's, or a scaled copy's)
    /// and the texture written: the same kept resolves are decoded again
    /// every frame, and a parameter buffer and group each time was a
    /// twentieth of the draw thread.
    decodes: HashMap<(usize, [u32; 12], wgpu::Buffer, wgpu::Texture), wgpu::BindGroup>,
    /// Resolves into the buffer kept at the drawing scale too (see
    /// [`Scaled`]), apart from each other in guest bytes or as disjoint
    /// rectangles of one destination surface. In the mirror so
    /// that whatever drops the mirror (a CPU write, a failed check, the
    /// limit) drops them too.
    scaled: Vec<Scaled>,
}

/// A resolve as it would be with a guest pixel per host pixel at
/// [`Drawer::scale`]: the same conversion, tiling and endian, from every
/// host pixel instead of their mean (colour) or one of them (depth), so `s`
/// times the rectangle on each axis at `s` times the pitch. A texture
/// fetch of the destination samples it instead of the decimated guest
/// bytes ([`Drawer::kept_texture`]), and under [`Drawer::sharp_front`] the
/// window shows a front buffer from it.
struct Scaled {
    /// Guest bytes the resolve wrote; a later resolve over any of them
    /// drops the copy.
    lo: u64,
    hi: u64,
    /// Guest pixels resolved, and the destination pitch in guest texels.
    rect: resolve::Rect,
    pitch: u32,
    /// Bytes per destination texel.
    bytes: u32,
    /// A colour resolve's destination format: only a fetch of that format
    /// reads the copy's texels as the resolve wrote them. `None` for a
    /// depth resolve, whose words only depth fetches read.
    format: Option<u32>,
    buf: wgpu::Buffer,
    /// When it was made ([`Drawer::scaled_clock`]): past
    /// [`SCALED_LIMIT`] the oldest go first.
    stamp: u64,
}

/// The wall-clock time now in UTC, as `2026-12-01 03:27:34 UTC`: run logs
/// count seconds from the start, and a crash has to be matched to the
/// system event log.
pub fn utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    utc_text(secs)
}

/// `secs` since 1970 as a UTC date and time (the proleptic Gregorian
/// calendar, from H. Hinnant's days-from-civil inverse).
fn utc_text(secs: u64) -> String {
    let (days, s) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// Whether `outer` holds every pixel of `inner`.
fn rect_contains(outer: resolve::Rect, inner: resolve::Rect) -> bool {
    outer.x0 <= inner.x0 && outer.y0 <= inner.y0 && inner.x1 <= outer.x1 && inner.y1 <= outer.y1
}

/// The rectangle `a` and `b` make together, when they make one: one holds
/// the other, or they share both edges across and touch or overlap along.
fn rect_union(a: resolve::Rect, b: resolve::Rect) -> Option<resolve::Rect> {
    use resolve::Rect;
    if rect_contains(a, b) {
        return Some(a);
    }
    if rect_contains(b, a) {
        return Some(b);
    }
    let rows = (a.x0, a.x1) == (b.x0, b.x1) && a.y0 <= b.y1 && b.y0 <= a.y1;
    let columns = (a.y0, a.y1) == (b.y0, b.y1) && a.x0 <= b.x1 && b.x0 <= a.x1;
    (rows || columns).then(|| Rect {
        x0: a.x0.min(b.x0),
        y0: a.y0.min(b.y0),
        x1: a.x1.max(b.x1),
        y1: a.y1.max(b.y1),
    })
}

/// Bytes of [`Scaled`] copies kept, over every kept resolve.
const SCALED_LIMIT: u64 = 512 << 20;

/// Bounds on the buffers of dropped [`Scaled`] copies kept for reuse (see
/// [`Drawer::spare_scaled`]): a frame drops and remakes about ten, some
/// for a resolve of another size into the same surface.
const SPARE_SCALED: usize = 32;
const SPARE_SCALED_BYTES: u64 = 128 << 20;

/// One compute decode of [`Drawer::kept_texture`]: `rows` rows of `w`
/// texels into mip level `level` from its row `to_y`, out of tiled guest
/// bytes in `src` (`pitch` texels, from word `offset`). Each texel read
/// fills `up` x `up` texels, so `w`, `y0` and `rows` count texels written:
/// texture row `to_y + n` reads row `(y0 + n) / up` of `src`.
struct Decode {
    level: usize,
    w: u32,
    y0: u32,
    rows: u32,
    pitch: u32,
    offset: u32,
    up: u32,
    src: wgpu::Buffer,
    to_y: u32,
}

/// A texture decoded from a [`Mirror`].
struct Kept {
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    /// Guest bytes it was decoded from, and the bytes of one 32-row block.
    lo: u64,
    hi: u64,
    block: u64,
    /// Guest rows written by resolves since it was decoded, to decode again.
    stale: Option<(u32, u32)>,
    /// Texels per guest texel on each axis: [`Drawer::scale`] when decoded
    /// from [`Scaled`] copies, else 1.
    scale: u32,
}

/// Kept resolve buffers are written back and dropped past this many bytes.
const MIRROR_LIMIT: u64 = 256 << 20;

/// Bytes of a kept resolve buffer hashed (and read back) as one: a
/// write-back reads only the blocks a resolve wrote.
const KEPT_BLOCK: u64 = 4096;

impl GuestMemory for SliceMemory {
    fn write_bytes(&mut self, addr: u32, bytes: &[u8]) -> bool {
        let Some(start) = addr.checked_sub(self.base).map(|s| s as usize) else {
            return false;
        };
        let Some(end) = start.checked_add(bytes.len()) else {
            return false;
        };
        match self.data.get_mut(start..end) {
            Some(dst) => {
                dst.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

/// Failures that stop a replay or a drawer call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No Vulkan or GL adapter, hardware or software, was found.
    NoAdapter,
    /// The adapter refused a device, or lacks something the drawer needs.
    RequestDevice(String),
    /// A GPU wait or buffer map did not finish within the drawer's timeout.
    Timeout,
    /// wgpu reported an error (validation, out of memory, device lost).
    Gpu(String),
    /// A readback of something this drawer cannot read back.
    Unsupported(String),
    /// [`Drawer::read_render_target`] for a key that was never drawn to.
    NoRenderTarget(RenderTargetKey),
    Png(String),
    Io(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoAdapter => write!(f, "no Vulkan or GL adapter found"),
            Error::RequestDevice(m) => write!(f, "cannot create a device: {m}"),
            Error::Timeout => write!(f, "GPU wait timed out"),
            Error::Gpu(m) => write!(f, "GPU error: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::NoRenderTarget(k) => write!(f, "no render target {k:?}"),
            Error::Png(m) => write!(f, "PNG error: {m}"),
            Error::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// What a replay did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// One frame per swap, in order.
    pub frames: Vec<Frame>,
    /// Draws submitted to the GPU.
    pub draws: u32,
    /// Resolves performed (copy, clear or both).
    pub resolves: u32,
    /// Draws whose vertex shader's memory exports were run and written to
    /// guest memory.
    pub memory_exports: u32,
    /// Why draws or resolves were skipped, each reason once.
    pub unsupported: Vec<String>,
    /// Things done approximately or ignored, each once.
    pub warnings: Vec<String>,
    /// Where this replay's wall-clock time went.
    pub timings: Timings,
}

/// Wall-clock time per replay phase, to find what dominates a frame. With a
/// software driver (lavapipe) the GPU phases are CPU time too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timings {
    /// Shader translation, WGSL modules and pipeline creation (cache misses
    /// only cost here), plus fixed-function state decode.
    pub shaders: Duration,
    /// `shaders` split by step: shader lookup and state decode, guest
    /// indices, render target lookup, then modules and pipeline lookup.
    /// Sampled: one draw in 32 is timed and counts for 32, so the parts
    /// only approximate `shaders`; sampled draws that made a pipeline,
    /// target, transfer or shader are left out (see `pipeline`).
    pub setup_parts: [Duration; 4],
    /// Guest vertex window, constants and index buffers: reading guest
    /// memory and uploading it, per draw.
    pub guest_data: Duration,
    /// Texture decode (detile and convert) and upload, per draw.
    pub textures: Duration,
    /// Encoding and submitting draws (the GPU runs them asynchronously).
    pub submit: Duration,
    /// Of `submit`: a flush, which writes the staged bytes to the arena,
    /// finishes the encoders and calls `queue.submit`; the rest is
    /// recording draws.
    pub queue: Duration,
    /// Of `queue`: copying the staged draw buffers into upload memory.
    pub upload: Duration,
    /// Of `submit`, the draws' own recording by step: their bind groups
    /// (looked up or made), beginning their render passes, and the `set_*`
    /// and draw calls. Sampled like `setup_parts`.
    pub submit_parts: [Duration; 3],
    /// Commands other than draws, resolves and swaps (register writes,
    /// shader loads, MEM_WRITEs), and the upkeep after every command;
    /// timed by run, between the timed commands, not one by one.
    pub commands: Duration,
    /// The start and end of a replay outside the other phases: memo upkeep
    /// for the guest writes listed, and render target drops.
    pub edges: Duration,
    /// Shader loads replayed.
    pub shader_loads: u32,
    /// Submitting batches on the submit thread, alongside the drawer's
    /// own phases (not part of them).
    pub submit_thread: Duration,
    /// Of the submit thread's work, finishing batches' encoders (not
    /// counted in `submit_thread`).
    pub finish_thread: Duration,
    /// Kept resolve write-backs to guest memory: each waits for the GPU.
    pub writebacks: u32,
    /// Waiting for queued GPU work before a resolve readback: where the
    /// rendering itself shows up.
    pub gpu_wait: Duration,
    /// Copying resolve sources back from the GPU.
    pub readback: Duration,
    /// Resolve pixel conversion and tiling into guest memory, on the CPU.
    pub resolve_cpu: Duration,
    /// Clears.
    pub clears: Duration,
    /// Reading, swapping and detiling the front buffer at each swap.
    pub swap: Duration,
    /// EDRAM ownership transfers between colour and depth targets (also
    /// counted in the phase that needed the target).
    pub transfer: Duration,
    /// Of all the phases, the time spent in `create_render_pipeline` and
    /// `create_compute_pipeline` (where a driver compiles to machine
    /// code), including the pipelines' share of `shaders`.
    pub pipeline: Duration,
    /// Counts: pipelines and shader modules created, textures uploaded.
    pub pipelines_created: u32,
    /// Draws skipped because their shader translation or pipeline was
    /// still being made on the workers ([`Drawer::async_pipelines`]).
    pub draws_waiting: u32,
    /// Worker time spent making the pipelines taken in (not part of any
    /// drawer phase).
    pub pipeline_workers: Duration,
    pub textures_uploaded: u32,
    /// Submissions made during the replay. Batch flushes count one each,
    /// though the submit thread may merge queued ones into one
    /// `queue.submit`.
    pub submits: u32,
    /// `submits` by where they come from: resolve copies (GPU copies and
    /// CPU resolve readbacks), EDRAM transfers, kept resolve texture
    /// decodes with no draw to batch them with, and batch flushes and
    /// resolve write-backs. Resolve clears and texture decodes are
    /// recorded into the next batch.
    pub submits_by_site: [u32; 4],
    pub texture_bytes: u64,
    /// Guest vertex window bytes read (not those of reused windows).
    pub guest_bytes: u64,
    /// EDRAM transfers and their render passes.
    pub transfers: u32,
    pub transfer_passes: u32,
    /// Transfer pipelines, bind groups and views made, not kept from an
    /// earlier transfer between the same targets.
    pub transfer_setups: u32,
    /// Bytes read back from the GPU for resolves.
    pub readback_bytes: u64,
    /// Guest texture bytes read and hashed to look up the texture cache.
    pub hashed_bytes: u64,
    /// Texture lookups served from a resolve kept on the GPU (decoded
    /// there, or decoded earlier), each one a guest read, hash, decode and
    /// upload avoided; and the guest texture bytes they did not read.
    pub textures_kept: u32,
    pub kept_bytes: u64,
    /// Bytes hashed to check that guest memory under the kept resolves did
    /// not change between replays (at write-back, and at first use in the
    /// next replay).
    pub kept_hashed_bytes: u64,
    /// Of `textures_uploaded`, those the texture cache held before and
    /// evicted, and the textures it evicted.
    pub textures_reuploaded: u32,
    pub textures_evicted: u32,
    /// Of `textures_uploaded`, those decoded on the GPU from their guest
    /// bytes (detiled, endian swapped and converted there).
    pub textures_gpu_decoded: u32,
    /// `textures_uploaded` and `texture_bytes` by host format: `Rgba8Unorm`,
    /// BC blocks, `Rgba16Float`, `Rgba32Float`, other.
    pub uploads_by_format: [(u32, u64); 5],
    /// Draws whose vertex window lies in one already staged in the same
    /// batch, bound from there instead of read and staged again; and the
    /// guest bytes of their windows.
    pub windows_reused: u32,
    pub reused_bytes: u64,
    /// Vertex window parts copied on the GPU from a kept resolve that
    /// wrote them (a frame's particle states), instead of a write-back.
    pub kept_windows: u32,
    /// Draws whose constants block equals the last one staged in the same
    /// batch, bound from there instead of staged again.
    pub consts_reused: u32,
    /// Draws that set group 0: the first of each pass, and any whose group
    /// or offsets differ from those the pass has bound. Each costs a bind on
    /// the draw thread and its validation at submit.
    pub group0_binds: u32,
    /// Draws that bound indices staged earlier (by another draw of the same
    /// index buffer, in any replay since the arena last wrapped).
    pub indices_reused: u32,
    /// Draws that bound a texture bind group made earlier in their replay.
    pub texture_groups_reused: u32,
    /// Draws that bound a texture bind group found by their fetch
    /// constants, without looking each texture up.
    pub texture_sets_reused: u32,
    /// Of those, the draws that bound the set of the draw before them,
    /// found without a lookup.
    pub texture_sets_repeated: u32,
    /// Texture lookups whose guest bytes, read and hashed again after a
    /// write dropped their memo entry, found the texture already cached;
    /// and the bytes they hashed.
    pub rehash_hits: u32,
    pub rehash_hit_bytes: u64,
    /// Texture memo entries a guest write met only between their levels
    /// (in no level the texture reads).
    pub gap_writes: u32,
    /// Replays that found the texture memo at [`TEXTURE_MEMO_CAP`].
    pub memo_cap_hits: u32,
    /// Texture lookups whose memo entry a guest write dropped, found
    /// unchanged by hashing only the written pages of their guest bytes.
    pub textures_restored: u32,
    /// Render passes begun for draws and resolve clears: each change to
    /// targets the open pass does not hold, or a flush, ends one.
    pub render_passes: u32,
    /// Open batch passes ended, by why, in [`PASS_END_NAMES`] order.
    pub pass_ends: [u32; PASS_END_KINDS],
    /// Compute passes begun: resolves, their scaled copies, and texture
    /// and front buffer decodes.
    pub compute_passes: u32,
    /// Render passes begun for resolve clears (also in `render_passes`)
    /// and for clearing reused targets.
    pub clear_passes: u32,
    /// GPU time measured by timestamps around the batch's passes, with
    /// [`Drawer::enable_gpu_timestamps`] on (zero otherwise), indexed by
    /// the kind of call that began each pass: [`TIMED_DRAWS`],
    /// [`TIMED_CLEARS`] or [`TIMED_DISPATCHES`]. A shared pass is timed
    /// whole under the kind of the call that began it: draws after a
    /// resolve clear in its pass count as clear time, a clear in an open
    /// draw pass as draw time, and texture and front buffer decodes in a
    /// resolve's compute pass as dispatch time.
    pub gpu_passes: [Duration; TIMED_KINDS],
    /// Passes timed into `gpu_passes`.
    pub passes_timed: u32,
}

impl std::ops::AddAssign<&Timings> for Timings {
    /// Sums the phases and counts of several replays.
    fn add_assign(&mut self, t: &Timings) {
        self.shaders += t.shaders;
        for (a, b) in self.setup_parts.iter_mut().zip(t.setup_parts) {
            *a += b;
        }
        self.guest_data += t.guest_data;
        self.textures += t.textures;
        self.submit += t.submit;
        self.gpu_wait += t.gpu_wait;
        self.readback += t.readback;
        self.resolve_cpu += t.resolve_cpu;
        self.clears += t.clears;
        self.swap += t.swap;
        self.transfer += t.transfer;
        self.pipeline += t.pipeline;
        self.pipelines_created += t.pipelines_created;
        self.draws_waiting += t.draws_waiting;
        self.pipeline_workers += t.pipeline_workers;
        self.textures_uploaded += t.textures_uploaded;
        self.submits += t.submits;
        for (a, b) in self.submits_by_site.iter_mut().zip(t.submits_by_site) {
            *a += b;
        }
        self.texture_bytes += t.texture_bytes;
        self.guest_bytes += t.guest_bytes;
        self.transfers += t.transfers;
        self.transfer_passes += t.transfer_passes;
        self.transfer_setups += t.transfer_setups;
        self.readback_bytes += t.readback_bytes;
        self.hashed_bytes += t.hashed_bytes;
        self.textures_kept += t.textures_kept;
        self.kept_bytes += t.kept_bytes;
        self.kept_hashed_bytes += t.kept_hashed_bytes;
        self.textures_reuploaded += t.textures_reuploaded;
        self.textures_evicted += t.textures_evicted;
        self.textures_gpu_decoded += t.textures_gpu_decoded;
        for (a, b) in self.uploads_by_format.iter_mut().zip(t.uploads_by_format) {
            a.0 += b.0;
            a.1 += b.1;
        }
        self.windows_reused += t.windows_reused;
        self.reused_bytes += t.reused_bytes;
        self.kept_windows += t.kept_windows;
        self.consts_reused += t.consts_reused;
        self.group0_binds += t.group0_binds;
        self.indices_reused += t.indices_reused;
        self.texture_groups_reused += t.texture_groups_reused;
        self.texture_sets_reused += t.texture_sets_reused;
        self.texture_sets_repeated += t.texture_sets_repeated;
        self.rehash_hits += t.rehash_hits;
        self.rehash_hit_bytes += t.rehash_hit_bytes;
        self.gap_writes += t.gap_writes;
        self.memo_cap_hits += t.memo_cap_hits;
        self.textures_restored += t.textures_restored;
        self.queue += t.queue;
        self.upload += t.upload;
        for (a, b) in self.submit_parts.iter_mut().zip(t.submit_parts) {
            *a += b;
        }
        self.commands += t.commands;
        self.edges += t.edges;
        self.shader_loads += t.shader_loads;
        self.submit_thread += t.submit_thread;
        self.finish_thread += t.finish_thread;
        self.writebacks += t.writebacks;
        self.render_passes += t.render_passes;
        for (a, b) in self.pass_ends.iter_mut().zip(t.pass_ends) {
            *a += b;
        }
        self.compute_passes += t.compute_passes;
        self.clear_passes += t.clear_passes;
        for (a, b) in self.gpu_passes.iter_mut().zip(t.gpu_passes) {
            *a += b;
        }
        self.passes_timed += t.passes_timed;
    }
}

/// [`Timings::gpu_passes`] index of a pass begun for draws.
pub const TIMED_DRAWS: usize = 0;
/// [`Timings::gpu_passes`] index of a pass begun for a clear.
pub const TIMED_CLEARS: usize = 1;
/// [`Timings::gpu_passes`] index of a compute pass: resolves, their scaled
/// copies and decodes.
pub const TIMED_DISPATCHES: usize = 2;
/// Kinds of timed pass, the length of [`Timings::gpu_passes`].
pub const TIMED_KINDS: usize = TIMED_DISPATCHES + 1;

/// Kinds of [`PassEnd`], the length of [`Timings::pass_ends`]: taken from
/// its last variant, so a new one cannot index past the end.
pub const PASS_END_KINDS: usize = PassEnd::TargetClear as usize + 1;

/// Names of [`Timings::pass_ends`], in its order.
pub const PASS_END_NAMES: [&str; PASS_END_KINDS] = [
    "key",
    "flush",
    "clear",
    "transfer",
    "resolve",
    "decode",
    "copy",
    "present",
    "target clear",
];

/// Why the batch's open pass ended: the index of [`Timings::pass_ends`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PassEnd {
    /// A draw to other targets, or after a compute pass.
    Key,
    /// The batch was submitted.
    Flush,
    /// A resolve clear.
    Clear,
    /// An EDRAM transfer.
    Transfer,
    /// A resolve or its scaled copy.
    Resolve,
    /// A texture decode from a kept resolve.
    Decode,
    /// A buffer copy, which no pass can hold.
    Copy,
    /// A front buffer decode at a swap.
    Present,
    /// A reused target texture cleared to zero.
    TargetClear,
}

/// Copies queued out of kept resolves: the submission, and per kept
/// resolve its start, dirty ranges, buffer spans and readback buffer.
type WriteBack = (
    wgpu::SubmissionIndex,
    Vec<(u64, Vec<(u64, u64)>, Vec<(u64, u64)>, wgpu::Buffer)>,
);

/// Finishes and submits flushed batches on a thread of its own, one at a
/// time in order, so the drawer records the next batch meanwhile: wgpu
/// encodes the recorded passes for the driver at `finish`, and the driver
/// takes them at `submit`, which together cost tens of microseconds a draw
/// on some drivers. Both run on the one thread: with the finish on a
/// thread of its own, a batch ahead, NVIDIA's `vkQueueSubmit` sometimes
/// waited 20-230 ms on a driver lock while the next batch was encoded,
/// with the GPU idle.
struct Submitter {
    tx: Option<std::sync::mpsc::Sender<SubmitJob>>,
    rx: Mutex<std::sync::mpsc::Receiver<SubmitDone>>,
    /// Batches sent and not yet received back, and what came back: time
    /// spent, the first validation error and the last submission.
    state: Mutex<SubmitState>,
    /// The submit thread.
    threads: Vec<std::thread::JoinHandle<()>>,
    /// The last submissions and when the GPU was seen to finish each.
    ring: Arc<Mutex<watch::Ring<wgpu::SubmissionIndex>>>,
    /// Set when the device is lost: the threads stop polling it, since a
    /// poll of a lost device panics inside wgpu and that panic, not the
    /// loss, became the log's stop line.
    lost: Arc<AtomicBool>,
}

/// Finish time, submit time, the first validation error and the
/// submission of one batch, and its staged bytes' buffer to use again.
type SubmitDone = (
    Duration,
    Duration,
    Option<String>,
    wgpu::SubmissionIndex,
    Option<Vec<u8>>,
);

/// Staged-byte buffers kept to use again.
const SPARE_STAGED: usize = 8;

/// Staged bytes to write to `arena` at an offset before the encoders run,
/// the encoders, a buffer to map after the submit and what to run after it.
type SubmitJob = (
    Option<(wgpu::Buffer, u64, Vec<u8>)>,
    Vec<wgpu::CommandEncoder>,
    Option<(wgpu::Buffer, Mapped)>,
    Option<AfterSubmit>,
);

/// Run on the submit thread once its batch is submitted.
type AfterSubmit = Box<dyn FnOnce() + Send>;

/// Marks the submissions in `ring` the GPU has finished, oldest first,
/// without waiting, and returns the reports that are due: a new longest
/// one, or one still unfinished after [`watch::UNFINISHED`]. Asking for
/// each submission's own index (not a work-done callback, which wgpu puts
/// on the queue's latest submission of any thread) keeps the times exact
/// to [`watch::LATE_LOOK`]. `before` is the time the look before this one
/// returned (see [`watch::Ring::finished`]). Also returns this look's own
/// such time: taken just before the poll that found the oldest submission
/// unfinished, or before the check that found none open.
fn stamp_finished(
    device: &wgpu::Device,
    ring: &Mutex<watch::Ring<wgpu::SubmissionIndex>>,
    before: Instant,
) -> (Vec<String>, Instant) {
    let mut out = Vec::new();
    let seen = loop {
        // Before the check and the poll: what they find unfinished was
        // unfinished then, however long they stall.
        let asked = Instant::now();
        let Some((seq, index)) = ring.lock().ok().and_then(|r| r.oldest_unfinished()) else {
            break asked;
        };
        let wait = wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(Duration::ZERO),
        };
        if device.poll(wait).is_err() {
            break asked;
        }
        let Ok(mut r) = ring.lock() else { break asked };
        // Stamped after the poll: a stall inside it makes this finish late.
        out.extend(r.finished(seq, Instant::now(), before));
    };
    if let Ok(mut r) = ring.lock() {
        out.extend(r.late(Instant::now()));
    }
    (out, seen)
}

/// Takes each frame the drawer made on the GPU (see [`Drawer::present`]),
/// on the submit thread once the work that writes it is submitted: any
/// later submission on the drawer's queue sees the whole frame.
pub type Present = Arc<dyn Fn(wgpu::Texture) + Send + Sync>;

#[derive(Default)]
struct SubmitState {
    pending: usize,
    /// Batches sent since the start.
    sent: u64,
    queue: Duration,
    finish: Duration,
    error: Option<String>,
    last: Option<wgpu::SubmissionIndex>,
    /// Buffers of staged bytes the submit thread has written out.
    spare: Vec<Vec<u8>>,
}

impl Submitter {
    fn new(device: wgpu::Device, queue: wgpu::Queue) -> Submitter {
        let (tx, jobs) = std::sync::mpsc::channel::<SubmitJob>();
        let (done, rx) = std::sync::mpsc::channel();
        // Waits for the submissions of buffers asked to be mapped, so the
        // map callback and the retiring of finished work (a fifteenth of
        // the draw thread when it polled at each swap) happen here.
        let (poll_tx, polls) = std::sync::mpsc::channel::<wgpu::SubmissionIndex>();
        let ring: Arc<Mutex<watch::Ring<_>>> = Arc::default();
        let submits = ring.clone();
        let lost = Arc::new(AtomicBool::new(false));
        let (poll_lost, submit_lost) = (lost.clone(), lost.clone());
        let poller = device.clone();
        let poll_thread = std::thread::Builder::new()
            .name("xenon-draw poll".into())
            .spawn(move || {
                while let Ok(first) = polls.recv() {
                    let index = polls.try_iter().last().unwrap_or(first);
                    if poll_lost.load(Ordering::Relaxed) {
                        continue;
                    }
                    let _ = poller.poll(wgpu::PollType::Wait {
                        submission_index: Some(index),
                        timeout: Some(Duration::from_secs(5)),
                    });
                }
            })
            .expect("spawn poll thread");
        let thread = std::thread::Builder::new()
            .name("xenon-draw submit".into())
            .spawn(move || {
                // Mapped upload chunks, kept and reused: recalled after each
                // submit, so mapped again by the next upload.
                let mut belt = wgpu::util::StagingBelt::new(device.clone(), BELT_CHUNK);
                while let Ok(first) = jobs.recv() {
                    // Batches flushed meanwhile go in the same submit: each
                    // `queue.submit` has a fixed cost, and a run of resolves
                    // flushes many small batches close together.
                    let mut batch = vec![first];
                    batch.extend(jobs.try_iter().take(SUBMIT_MERGE_MAX - 1));
                    let merged = batch.len();
                    // Error scopes are per thread.
                    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
                    let mut finished = Vec::with_capacity(batch.len());
                    let mut maps = Vec::new();
                    let mut afters = Vec::new();
                    for (upload, encs, map, after) in batch {
                        maps.extend(map);
                        afters.extend(after);
                        let t = Instant::now();
                        let bufs: Vec<wgpu::CommandBuffer> =
                            encs.into_iter().map(|e| e.finish()).collect();
                        finished.push((upload, bufs, t.elapsed()));
                    }
                    let finish_error = block_on(scope.pop()).map(|e| e.to_string());
                    let t = Instant::now();
                    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
                    // Maps the chunks recalled after earlier submits whose
                    // work the GPU finished.
                    if !submit_lost.load(Ordering::Relaxed) {
                        let _ = device.poll(wgpu::PollType::Poll);
                    }
                    let mut cmds = Vec::new();
                    let mut dones = Vec::with_capacity(finished.len());
                    for (upload, bufs, finish) in finished {
                        let mut used = None;
                        if let Some((arena, base, bytes)) = upload {
                            let mut enc = device.create_command_encoder(&Default::default());
                            // In chunk-sized pieces: the belt makes a chunk
                            // as large as a write and never frees one, so
                            // batches of growing sizes kept adding larger
                            // chunks.
                            for (i, piece) in bytes.chunks(BELT_CHUNK as usize).enumerate() {
                                let size =
                                    wgpu::BufferSize::new(piece.len() as u64).expect("non-empty");
                                let at = base + i as u64 * BELT_CHUNK;
                                belt.write_buffer(&mut enc, &arena, at, size)
                                    .copy_from_slice(piece);
                            }
                            // Each upload ahead of its own batch, after the
                            // batches before it read the arena.
                            cmds.push(enc.finish());
                            used = Some(bytes);
                        }
                        cmds.extend(bufs);
                        dones.push((finish, used));
                    }
                    belt.finish();
                    let (at, buffers) = (Instant::now(), cmds.len());
                    let index = queue.submit(cmds);
                    if buffers > 0 {
                        if let Ok(mut r) = submits.lock() {
                            r.submitted(index.clone(), at, merged, buffers);
                        }
                    }
                    belt.recall();
                    for after in afters {
                        after();
                    }
                    if !maps.is_empty() {
                        for (buf, slot) in maps {
                            map_to(&buf, slot);
                        }
                        let _ = poll_tx.send(index.clone());
                    }
                    let error = finish_error.or(block_on(scope.pop()).map(|e| e.to_string()));
                    // The submit time goes to the first batch of the merge.
                    let mut busy = t.elapsed();
                    for (i, (finish, used)) in dones.into_iter().enumerate() {
                        let sent = done.send((
                            finish,
                            std::mem::take(&mut busy),
                            if i == 0 { error.clone() } else { None },
                            index.clone(),
                            used,
                        ));
                        if sent.is_err() {
                            return;
                        }
                    }
                }
            })
            .expect("spawn submit thread");
        Submitter {
            tx: Some(tx),
            rx: Mutex::new(rx),
            state: Mutex::new(SubmitState::default()),
            threads: vec![thread, poll_thread],
            ring,
            lost,
        }
    }

    fn send(
        &self,
        upload: Option<(wgpu::Buffer, u64, Vec<u8>)>,
        encs: Vec<wgpu::CommandEncoder>,
        map: Option<(wgpu::Buffer, Mapped)>,
        after: Option<AfterSubmit>,
    ) {
        let mut st = self.state.lock().expect("submit state");
        st.pending += 1;
        st.sent += 1;
        drop(st);
        self.tx
            .as_ref()
            .expect("submit thread")
            .send((upload, encs, map, after))
            .expect("submit thread alive");
    }

    /// Waits until every batch sent is submitted.
    fn drain(&self) {
        self.drain_to(0);
    }

    /// Waits until at most `n` batches sent are not yet submitted.
    fn drain_to(&self, n: usize) {
        let mut st = self.state.lock().expect("submit state");
        let rx = self.rx.lock().expect("submit results");
        loop {
            // Past `n`, only what is done already: its buffers come back.
            let got = match st.pending > n {
                true => rx.recv().expect("submit thread alive"),
                false => match rx.try_recv() {
                    Ok(got) => got,
                    Err(_) => break,
                },
            };
            let (f, e, error, index, used) = got;
            st.pending -= 1;
            st.finish += f;
            st.queue += e;
            if st.error.is_none() {
                st.error = error;
            }
            st.last = Some(index);
            if let Some(mut used) = used.filter(|_| st.spare.len() < SPARE_STAGED) {
                used.clear();
                st.spare.push(used);
            }
        }
    }

    /// An empty buffer for staged bytes holding at least `capacity`: one
    /// the submit thread is done with (its pages are mapped already), or
    /// a new one.
    fn spare(&self, capacity: usize) -> Vec<u8> {
        let mut st = self.state.lock().expect("submit state");
        match st.spare.iter().position(|v| v.capacity() >= capacity) {
            Some(i) => st.spare.swap_remove(i),
            None => {
                st.spare.pop();
                Vec::with_capacity(capacity)
            }
        }
    }

    /// Waits until batch number `sent` is submitted, and returns that
    /// submission or a later one.
    fn wait_for(&self, sent: u64) -> wgpu::SubmissionIndex {
        let pending = {
            let st = self.state.lock().expect("submit state");
            st.sent.saturating_sub(sent)
        };
        self.drain_to(pending as usize);
        let st = self.state.lock().expect("submit state");
        st.last.clone().expect("a batch was submitted")
    }

    /// The number of batches sent so far.
    fn sent(&self) -> u64 {
        self.state.lock().expect("submit state").sent
    }

    /// The finish and submit time and first error since the last call.
    fn take(&self) -> (Duration, Duration, Option<String>) {
        let mut st = self.state.lock().expect("submit state");
        let finish = std::mem::take(&mut st.finish);
        (finish, std::mem::take(&mut st.queue), st.error.take())
    }
}

impl Drop for Submitter {
    fn drop(&mut self) {
        drop(self.tx.take());
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Flushed batches the submit thread may hold before a flush waits, by
/// default; `XENON_SUBMITS_IN_FLIGHT` sets it.
const SUBMITS_IN_FLIGHT: usize = 4;

/// Most finished batches the submit thread merges into one submit.
const SUBMIT_MERGE_MAX: usize = 16;

/// Batch passes timed per flush; later ones in the same batch go untimed.
const GPU_CLOCK_PASSES: u64 = 1024;

/// Timestamp queries around the batch's passes, read back at each flush.
struct GpuClock {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    read: wgpu::Buffer,
    /// Kind of each timed pass in the batch, a [`Timings::gpu_passes`]
    /// index ([`TIMED_DRAWS`] and so on).
    kinds: Vec<usize>,
    /// Nanoseconds per tick.
    period: f32,
}

impl GpuClock {
    /// The query set and the begin and end indices for the next `kind`
    /// pass, or `None` when the batch has timed as many as fit.
    fn next(clock: &mut Option<GpuClock>, kind: usize) -> Option<(&wgpu::QuerySet, u32)> {
        let c = clock.as_mut()?;
        if c.kinds.len() as u64 >= GPU_CLOCK_PASSES {
            return None;
        }
        c.kinds.push(kind);
        Some((&c.set, 2 * (c.kinds.len() as u32 - 1)))
    }

    fn render(
        clock: &mut Option<GpuClock>,
        kind: usize,
    ) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        Self::next(clock, kind).map(|(query_set, i)| wgpu::RenderPassTimestampWrites {
            query_set,
            beginning_of_pass_write_index: Some(i),
            end_of_pass_write_index: Some(i + 1),
        })
    }

    fn compute(
        clock: &mut Option<GpuClock>,
        kind: usize,
    ) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
        Self::next(clock, kind).map(|(query_set, i)| wgpu::ComputePassTimestampWrites {
            query_set,
            beginning_of_pass_write_index: Some(i),
            end_of_pass_write_index: Some(i + 1),
        })
    }
}

impl Report {
    fn unsupported(&mut self, why: String) {
        if !self.unsupported.contains(&why) {
            self.unsupported.push(why);
        }
    }

    /// Allocates only for a warning not reported yet: some repeat per draw.
    fn warn(&mut self, why: impl AsRef<str> + Into<String>) {
        if !self.warnings.iter().any(|w| w == why.as_ref()) {
            self.warnings.push(why.into());
        }
    }
}

/// Render target pixel formats this drawer keeps. Guest formats with the
/// same EDRAM bit layout share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TargetFormat {
    /// `k_8_8_8_8` and `k_8_8_8_8_GAMMA`.
    Rgba8,
    /// `kD24S8`.
    D24S8,
    /// `kD24FS8`.
    D24FS8,
    /// `k_2_10_10_10` and `k_2_10_10_10_AS_10_10_10_10`, hosted as
    /// `Rgb10a2Unorm` (the same bit layout).
    Rgb10a2,
    /// `k_2_10_10_10_FLOAT` and `k_2_10_10_10_FLOAT_AS_16_16_16_16` (7e3
    /// RGB, 2-bit alpha), hosted as `Rgba16Float` like Xenia does.
    Float7e3,
    /// `k_16_16_16_16_FLOAT`, hosted as `Rgba16Float`.
    Rgba16Float,
    /// `k_32_FLOAT`, hosted as `R32Float`.
    Float32,
    /// `k_16_16`: 16-bit fixed point in [-32, 32], hosted as `Rg16Snorm`
    /// holding the value / 32 (Xenia's full-range snorm16 path).
    Rg16Fixed,
    /// `k_16_16_16_16`, as `Rg16Fixed` with four channels (`Rgba16Snorm`).
    Rgba16Fixed,
    /// `k_16_16_FLOAT`, hosted as `Rg16Float`.
    Rg16Float,
    /// `k_32_32_FLOAT`, hosted as `Rg32Float`.
    Rg32Float,
}

impl TargetFormat {
    fn wgpu(self) -> wgpu::TextureFormat {
        match self {
            TargetFormat::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
            TargetFormat::D24S8 => wgpu::TextureFormat::Depth24PlusStencil8,
            TargetFormat::D24FS8 => wgpu::TextureFormat::Depth32Float,
            TargetFormat::Rgb10a2 => wgpu::TextureFormat::Rgb10a2Unorm,
            TargetFormat::Float7e3 | TargetFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
            TargetFormat::Float32 => wgpu::TextureFormat::R32Float,
            TargetFormat::Rg16Fixed => wgpu::TextureFormat::Rg16Snorm,
            TargetFormat::Rgba16Fixed => wgpu::TextureFormat::Rgba16Snorm,
            TargetFormat::Rg16Float => wgpu::TextureFormat::Rg16Float,
            TargetFormat::Rg32Float => wgpu::TextureFormat::Rg32Float,
        }
    }

    /// The host format for `xenos::ColorRenderTargetFormat` `f`.
    pub fn color(f: u32) -> Option<TargetFormat> {
        Some(match f {
            0 | 1 => TargetFormat::Rgba8,
            2 | 10 => TargetFormat::Rgb10a2,
            3 | 12 => TargetFormat::Float7e3,
            14 => TargetFormat::Float32,
            4 => TargetFormat::Rg16Fixed,
            5 => TargetFormat::Rgba16Fixed,
            6 => TargetFormat::Rg16Float,
            7 => TargetFormat::Rgba16Float,
            15 => TargetFormat::Rg32Float,
            _ => return None,
        })
    }

    fn is_depth(self) -> bool {
        matches!(self, TargetFormat::D24S8 | TargetFormat::D24FS8)
    }

    /// Hosted as 16-bit snorm, which needs an optional wgpu feature.
    fn is_snorm16(self) -> bool {
        matches!(self, TargetFormat::Rg16Fixed | TargetFormat::Rgba16Fixed)
    }
}

/// Identity of a render target: EDRAM base (tiles, 12 bits), surface pitch
/// (pixels) and format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RenderTargetKey {
    pub base_tiles: u32,
    pub pitch: u32,
    pub format: TargetFormat,
}

impl RenderTargetKey {
    /// Colour render target `rt` (0..4) as the registers describe it.
    pub fn color(r: &RegisterFile, rt: usize) -> Result<Self, String> {
        let info = r.get(regs::RB_COLOR_INFO_RT[rt]);
        let f = (info >> 16) & 0xF;
        let format =
            TargetFormat::color(f).ok_or_else(|| format!("colour render target format {f}"))?;
        Ok(RenderTargetKey {
            base_tiles: info & 0xFFF,
            pitch: r.get(regs::RB_SURFACE_INFO) & 0x3FFF,
            format,
        })
    }

    /// The depth render target as the registers describe it.
    pub fn depth(r: &RegisterFile) -> Self {
        let info = r.get(regs::RB_DEPTH_INFO);
        RenderTargetKey {
            base_tiles: info & 0xFFF,
            pitch: r.get(regs::RB_SURFACE_INFO) & 0x3FFF,
            format: if info & (1 << 16) != 0 {
                TargetFormat::D24FS8
            } else {
                TargetFormat::D24S8
            },
        }
    }
}

/// A draw pipeline looked up in the cache ([`Drawer::cached_pipeline`]).
enum Cached {
    /// Made, with the texture bind group layout of its slots.
    Made(wgpu::RenderPipeline, wgpu::BindGroupLayout),
    /// Not made, and why.
    Failed(String),
    /// Neither made nor failed yet.
    Missing,
}

/// Why one draw or resolve was not done.
#[derive(Debug)]
enum Skip {
    Unsupported(String),
    Fatal(Error),
}

impl From<Error> for Skip {
    fn from(e: Error) -> Self {
        Skip::Fatal(e)
    }
}

fn unsupported<T>(why: impl Into<String>) -> Result<T, Skip> {
    Err(Skip::Unsupported(why.into()))
}

/// Words of resolve.wgsl's parameters (`ResolveParams`).
const RESOLVE_PARAMS: usize = 12;

/// The resolve.wgsl bind group of `resolve_pipelines` entry `entry` (0
/// colour, 1 depth, 2 depth and stencil) reading `tex` and writing `buf`,
/// its parameters in `arena` at a dynamic offset.
fn resolve_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    tex: &wgpu::Texture,
    entry: usize,
    buf: &wgpu::Buffer,
    arena: &wgpu::Buffer,
) -> wgpu::BindGroup {
    let aspect = |aspect| {
        tex.create_view(&wgpu::TextureViewDescriptor {
            aspect,
            ..Default::default()
        })
    };
    let views = match entry {
        0 => vec![(0, aspect(wgpu::TextureAspect::All))],
        1 => vec![(3, aspect(wgpu::TextureAspect::DepthOnly))],
        _ => vec![
            (3, aspect(wgpu::TextureAspect::DepthOnly)),
            (4, aspect(wgpu::TextureAspect::StencilOnly)),
        ],
    };
    let mut entries: Vec<_> = views
        .iter()
        .map(|(binding, view)| wgpu::BindGroupEntry {
            binding: *binding,
            resource: wgpu::BindingResource::TextureView(view),
        })
        .collect();
    entries.extend([
        wgpu::BindGroupEntry {
            binding: 1,
            resource: buf.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: arena,
                offset: 0,
                size: wgpu::BufferSize::new(4 * RESOLVE_PARAMS as u64),
            }),
        },
    ]);
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("resolve"),
        layout,
        entries: &entries,
    })
}

/// resolve.wgsl's `dest_format` code for a colour resolve destination, or
/// None for one it does not write.
fn gpu_dest(dest_format: u32) -> Option<u32> {
    Some(match dest_format {
        formats::DEST_8_8_8_8 => 0,
        formats::DEST_2_10_10_10 => 1,
        formats::DEST_32_FLOAT => 2,
        formats::DEST_16_16 => 3,
        formats::DEST_16_16_16_16_FLOAT => 4,
        formats::DEST_16_16_FLOAT => 5,
        formats::DEST_16_16_16_16 => 6,
        formats::DEST_32_32_FLOAT => 7,
        _ => return None,
    })
}

#[derive(Clone)]
struct Program {
    /// Shared, so a draw takes the loaded programs without copying them.
    words: Arc<[u32]>,
    hash: u64,
}

/// How a translated shader is patched beyond the epilogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
enum Variant {
    Plain,
    /// Vertex shader wrapped to make rectangle list corners.
    RectList,
    /// Pixel shader colour i scaled by 2^bias, clamped to [0, rgb] and
    /// [0, alpha], then multiplied by scale (f32 bits; an infinite bound
    /// does not clamp) where entry i is set.
    Output([Option<(u32, u32, i8, u32)>; 4]),
}

/// Serialized for the pipeline manifest ([`manifest`]).
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
struct PipelineKey {
    vs: u64,
    vs_extra: u16,
    vs_variant: Variant,
    ps: u64,
    /// Bit 0 when the pixel shader's depth export is dropped (no depth
    /// target), then the alpha test bits of [`alpha_extra`].
    ps_extra: u16,
    ps_variant: Variant,
    ps_param_gen: Option<ParamGen>,
    topology: wgpu::PrimitiveTopology,
    /// Colour target i: format, blend and write mask.
    color: [Option<(
        wgpu::TextureFormat,
        Option<wgpu::BlendState>,
        wgpu::ColorWrites,
    )>; 4],
    /// Format, depth write, depth compare and stencil.
    depth: Option<(
        wgpu::TextureFormat,
        bool,
        wgpu::CompareFunction,
        Option<wgpu::StencilState>,
    )>,
    cull: (wgpu::FrontFace, Option<wgpu::Face>),
    /// The texture slots, as [`key_bits`] gives them.
    textures: u128,
}

/// The [`Drawer::pipelines`] entry the last draw found, so the next draw
/// with the same key takes it without a lookup. Its draws stamp `used`, not
/// the entry: [`Drawer::settle_last_pipeline`] copies it to the entry when
/// the memo is replaced or before [`Drawer::drop_pipelines`] evicts, and
/// every change that removes entries drops the memo.
struct LastPipeline {
    key: PipelineKey,
    pipeline: wgpu::RenderPipeline,
    g1: wgpu::BindGroupLayout,
    used: u64,
    /// The stamp the entry holds, so a memo drawn only once is settled
    /// without hashing its key again.
    entry_used: u64,
}

const CLEAR_WGSL: &str = "
struct ClearValue {
    color: vec4<f32>,
    depth: vec4<f32>,
}

@group(0) @binding(0) var<uniform> clear_value: ClearValue;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, clear_value.depth.x, 1.0);
}

@fragment
fn ps_color() -> @location(0) vec4<f32> {
    return clear_value.color;
}

@fragment
fn ps_color1() -> @location(1) vec4<f32> {
    return clear_value.color;
}

@fragment
fn ps_color2() -> @location(2) vec4<f32> {
    return clear_value.color;
}

@fragment
fn ps_color3() -> @location(3) vec4<f32> {
    return clear_value.color;
}

@fragment
fn ps_depth() {
}
";

/// The last write to a render target.
#[derive(Clone, Copy, Default)]
struct Written {
    stamp: u64,
    /// Rows written so far, at least (scissor or rectangle bottom).
    rows: u32,
    /// RB_SURFACE_INFO msaa_samples of that write (0 1x, 1 2x, 2 4x).
    msaa: u32,
    /// The clock at the last write, by which the target cap drops targets.
    /// A draw or clear of the target sets it, and a transfer into it sets
    /// its source's; a draw that only reads the target does not, and nor
    /// does a resolve's clear of it as another format on the resolve's
    /// words ([`Drawer::clear_alias`]), which writes them without a use.
    age: u64,
}

/// Samples per pixel across and down for RB_SURFACE_INFO msaa_samples
/// (2x stacks its samples vertically, 4x is 2 by 2).
fn samples(msaa: u32) -> (u32, u32) {
    match msaa {
        0 => (1, 1),
        1 => (1, 2),
        _ => (2, 2),
    }
}

/// Width of one EDRAM row of `k`'s tiles, in 32-bit samples.
fn row_width(k: RenderTargetKey, msaa: u32) -> u32 {
    let bytes = match k.format {
        TargetFormat::Rgba16Float | TargetFormat::Rgba16Fixed | TargetFormat::Rg32Float => 2,
        _ => 1,
    };
    k.pitch * samples(msaa).0 * bytes
}

/// EDRAM tiles `[start, end)` that `k`, drawn with `msaa`, covers down to
/// row `rows`.
// shortcut: no wrap past tile 2048; wrap if a capture's overlap report
// needs to be exact.
fn edram_range(k: RenderTargetKey, rows: u32, msaa: u32) -> (u32, u32) {
    let len = row_width(k, msaa).div_ceil(80) * (rows * samples(msaa).1).div_ceil(16);
    (k.base_tiles, k.base_tiles + len)
}

/// Whether the EDRAM word of a target of format `a` can be transferred to
/// one of format `b`: between k_8_8_8_8 colour, kD24S8 and kD24FS8, from
/// a depth target to k_2_10_10_10, its 7e3 form or k_16_16, between
/// k_2_10_10_10 and k_2_10_10_10_FLOAT, and from a k_16_16 or
/// k_16_16_16_16 target to its own format at another pitch or sample count.
// shortcut: other colour formats (k_32_FLOAT, 16_16 to 16_16_16_16, ...)
// are not transferred, only reported; add their word conversions to
// transfer.wgsl when a capture aliases them.
fn transferable(a: TargetFormat, b: TargetFormat) -> bool {
    let word = |f: TargetFormat| f == TargetFormat::Rgba8 || f.is_depth();
    // Games clear colour targets (a G-buffer's 16_16 and 7e3 ones too)
    // with a depth-only draw of a depth target at their base, the clear
    // word as depth << 8 | stencil.
    // shortcut: not back from those formats to depth: the clear draw
    // overwrites the depth anyway, and each transfer to kD24S8 costs nine
    // passes; add it if a capture restores depth through them.
    let cleared_through_depth = a.is_depth()
        && matches!(
            b,
            TargetFormat::Rgb10a2 | TargetFormat::Float7e3 | TargetFormat::Rg16Fixed
        );
    // 2_10_10_10 and its 7e3 float form: one 10:10:10:2 word, which games
    // reinterpret in place (draw 7e3, resolve the raw bits as 2_10_10_10).
    // shortcut: only between the two formats, not 7e3 to 7e3 at another
    // pitch or sample count (which changed a captured frame once); widen
    // when a capture needs that resample: `a == b` takes the same-format
    // copy the fixed-point formats below use.
    let ten = |f: TargetFormat| matches!(f, TargetFormat::Rgb10a2 | TargetFormat::Float7e3);
    // A fixed-point target cleared through a 4x MSAA view at half its
    // pitch (one clear rectangle for most of a light buffer) must see the
    // clear: the texel copies as it is.
    let fixed16_resample = a == b && a.is_snorm16();
    (word(a) && word(b))
        || cleared_through_depth
        || (ten(a) && ten(b) && a != b)
        || fixed16_resample
}

/// Whether colour targets `a` and `b`, each with its msaa_samples, are one
/// set of EDRAM words pixel for pixel: one base, pitch, sample count and
/// sample size, in two formats. A clear of one writes the other's words.
fn shares_words((a, a_msaa): (RenderTargetKey, u32), (b, b_msaa): (RenderTargetKey, u32)) -> bool {
    a != b
        && !a.format.is_depth()
        && !b.format.is_depth()
        && a.base_tiles == b.base_tiles
        && a.pitch == b.pitch
        && a_msaa == b_msaa
        && row_width(a, a_msaa) == row_width(b, b_msaa)
}

/// Draw pipelines kept: a long run made about 300, each with its shaders
/// about 1.6 MB of driver memory.
const PIPELINE_CAP: usize = 1024;

/// A pipeline cache file past this size is not loaded, so the next save
/// holds only this build's pipelines: the driver keeps every pipeline it
/// loaded, so pipelines of old builds would pile up (about 10 MB a build).
const PIPELINE_CACHE_MAX: u64 = 64 << 20;

/// Replaces the file at `path` with `bytes` through a temporary file of its
/// own, `<path>.<pid>-<n>.tmp`, written to disk before the rename: a crash,
/// a power cut or another process saving to the same file leaves a whole
/// file (the last one renamed wins).
fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static SAVES: AtomicU32 = AtomicU32::new(0);
    let n = SAVES.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}-{n}.tmp", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    let r = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// A temporary save file this old is a leftover, not a save in flight.
const LEFTOVER_AGE: Duration = Duration::from_secs(60);

/// Removes the temporary files that saves of the file at `path` left
/// behind when the process ended mid-write (see [`replace_file`]).
fn remove_save_leftovers(path: &std::path::Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        // A younger one may be the save of another process writing right
        // now (the manifest folder is shared by every build): a save takes
        // well under a second.
        let old = (e.metadata().and_then(|m| m.modified()))
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= LEFTOVER_AGE));
        if n.starts_with(&prefix) && n.ends_with(".tmp") && old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A pipeline cache loaded from and saved to a file.
struct DiskCache {
    cache: wgpu::PipelineCache,
    path: std::path::PathBuf,
    /// Pipelines created since the file was last written.
    unsaved: u32,
    /// The last save's write of the file.
    writing: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

/// The pipeline manifest of this adapter ([`manifest`]): what this run adds
/// to it, and the pipelines of earlier runs it still has to make.
struct Manifest {
    file: std::path::PathBuf,
    shaders: std::path::PathBuf,
    /// Keys in the file or waiting to go into it.
    known: HashSet<PipelineKey>,
    /// Programs in `shaders` or waiting to go into it, by name.
    programs: HashSet<String>,
    /// Every known key with its line and whether the last run used it, in
    /// file order and then in the order this run noted them: a save writes
    /// them back, the used ones first.
    entries: Vec<(PipelineKey, String, bool)>,
    /// Whether keys were noted since the last save, or its write failed.
    unsaved: bool,
    /// How many keys the last run drew with ([`manifest::uses`]).
    last_drawn: usize,
    /// How the file on disk counts each entry: a save writes it again only
    /// when that changes, or when `unsaved`.
    saved: Vec<manifest::Use>,
    /// Programs for the next save, and those the last save's write took
    /// (given back if it failed).
    new_programs: Vec<(String, Arc<[u32]>)>,
    writing: Option<Vec<(String, Arc<[u32]>)>>,
    /// Pipelines of earlier runs not made or queued yet, in file order.
    warm: std::collections::VecDeque<(PipelineKey, Program, Program)>,
    /// Pipelines the warm-up queued, so they arrive as least recently used:
    /// a draw's use moves them up, and eviction takes unused ones first.
    warming: HashSet<PipelineKey>,
}

/// A draw's texture slot mask and its slots' views and samplers, in slot
/// order.
type TextureGroupKey = (u128, Vec<(wgpu::TextureView, wgpu::Sampler)>);

/// A draw's texture slot mask, and the fetch constants of those slots with
/// each slot's packed fetch filter overrides ([`pack_filters`]).
type TextureSetKey = (u128, Vec<([u32; 6], u32)>);

/// The [`Drawer::texture_sets`] entry the last draw bound: the next draw
/// with the same key binds it without a lookup while the entry is valid
/// (same memo epoch and kept flag) and its textures were marked used in
/// this replay.
struct LastTextureSet {
    key: TextureSetKey,
    group: wgpu::BindGroup,
    epoch: u64,
    kept: Arc<AtomicBool>,
    replay: u64,
}

impl LastTextureSet {
    /// The group, when this is `key`'s valid entry in `replay` at `epoch`.
    fn group(&self, key: &TextureSetKey, epoch: u64, replay: u64) -> Option<wgpu::BindGroup> {
        (self.key == *key
            && self.epoch == epoch
            && self.replay == replay
            && self.kept.load(Ordering::Relaxed))
        .then(|| self.group.clone())
    }
}

/// A [`Drawer::texture_sets`] entry.
type TextureSet = (
    wgpu::BindGroup,
    u64,
    Arc<AtomicBool>,
    Vec<([u32; 6], u64)>,
    u64,
);

/// The views group 1 binds for texture `view` in a slot of `kind`, as the
/// shaders declare them (see [`ShaderInfo::textures_3d_or_stacked`] and
/// [`ShaderInfo::textures_cube`]): a 2D slot's texture is a `texture_2d`
/// already ([`host_shape`]); a 3D-or-stacked slot binds a
/// `texture_2d_array` of every slice and a `texture_3d`, with `zeros` (a
/// 1x1 2D, a 1x1x1 3D and a 1x1 six-layer view) as the one the texture is
/// not; a cube slot binds a cube view of the six layers, or of the zeros'
/// when the texture is not six square layers ([`Drawer::texture`] gives it
/// zeros then).
fn slot_views(
    view: &wgpu::TextureView,
    kind: Slot,
    (zero, zero_volume, zero_cube): (&wgpu::TextureView, &wgpu::TextureView, &wgpu::TextureView),
) -> (wgpu::TextureView, Option<wgpu::TextureView>) {
    let as_view = |t: &wgpu::Texture, dimension| {
        t.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(dimension),
            ..Default::default()
        })
    };
    let texture = view.texture();
    match kind {
        Slot::Plane => (view.clone(), None),
        Slot::Cube => {
            let s = texture.size();
            let six = s.depth_or_array_layers == 6 && s.width == s.height;
            let t = if six { texture } else { zero_cube.texture() };
            (as_view(t, wgpu::TextureViewDimension::Cube), None)
        }
        Slot::Volume => match texture.dimension() {
            wgpu::TextureDimension::D3 => (
                as_view(zero.texture(), wgpu::TextureViewDimension::D2Array),
                Some(view.clone()),
            ),
            _ => (
                as_view(texture, wgpu::TextureViewDimension::D2Array),
                Some(zero_volume.clone()),
            ),
        },
    }
}

/// A fetch instruction's filter overrides as one word: 0 for none, else
/// bit 31 with mag, min, mip and aniso in bytes 0 to 3.
fn pack_filters(f: Option<[u8; 4]>) -> u32 {
    f.map_or(0, |f| 1 << 31 | u32::from_le_bytes(f))
}

/// A program's translation, or why it failed.
type Translation = Result<Arc<Translated>, String>;

/// Key of a shader module: program hash, vertex stage, extra vertex
/// outputs (pixel stage: bit 0 when the depth export is dropped, then the
/// alpha test bits of `alpha_extra`), variant and
/// pixel parameter generation.
type ModuleKey = (u64, bool, u16, Variant, Option<ParamGen>);

/// The vertex and pixel shader modules a pipeline is made from.
fn module_keys(k: &PipelineKey) -> [ModuleKey; 2] {
    [
        (k.vs, true, k.vs_extra, k.vs_variant, None),
        (k.ps, false, k.ps_extra, k.ps_variant, k.ps_param_gen),
    ]
}

/// The draw's use of translation `t` of a `vertex` (else pixel) shader:
/// the translation, or why it failed.
fn translated(t: &Translation, vertex: bool) -> Result<Option<Arc<Translated>>, Skip> {
    match t {
        Ok(t) => Ok(Some(t.clone())),
        Err(e) => unsupported(format!(
            "{} shader: {e}",
            if vertex { "vertex" } else { "pixel" }
        )),
    }
}

/// Translates shader microcode `words`.
fn translate_words(
    words: &[u32],
    vertex: bool,
    param_gen: Option<ParamGen>,
    group0: Group0,
) -> Translation {
    let s = if vertex {
        xenon_shader::ShaderStage::Vertex
    } else {
        xenon_shader::ShaderStage::Pixel
    };
    xenon_shader::translate_with(words, s, param_gen, group0)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

/// Bit `VOLUME_SLOTS_SHIFT + n` of a draw's texture mask: slot n is fetched
/// as 3D or stacked ([`ShaderInfo::textures_3d_or_stacked`]), so its group 1
/// bindings are a 2D array and a 3D texture. Bits 0..32 are the slots used.
const VOLUME_SLOTS_SHIFT: u32 = 32;

/// Bit `CUBE_SLOTS_SHIFT + n` of a draw's texture mask: slot n is fetched
/// as a cube ([`ShaderInfo::textures_cube`]), so its binding 2n is a cube.
const CUBE_SLOTS_SHIFT: u32 = 64;

/// How a draw's shaders fetch a texture slot, which decides its host
/// texture ([`host_shape`]) and group 1 bindings ([`slot_views`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    /// 2D.
    Plane,
    /// 3D or stacked.
    Volume,
    /// Cube.
    Cube,
}

/// The pipeline key's fields that come from the two stages' translations:
/// the interpolators the pixel stage reads and the vertex stage does not
/// write, and the texture slots either fetches (with
/// [`VOLUME_SLOTS_SHIFT`]'s and [`CUBE_SLOTS_SHIFT`]'s bits).
fn key_bits(vs: &ShaderInfo, ps: &ShaderInfo) -> (u16, u128) {
    let volume = vs.textures_3d_or_stacked | ps.textures_3d_or_stacked;
    let cube = vs.textures_cube | ps.textures_cube;
    (
        ps.interpolators_read & !vs.interpolators_written,
        u128::from(vs.textures_used | ps.textures_used)
            | u128::from(volume) << VOLUME_SLOTS_SHIFT
            | u128::from(cube) << CUBE_SLOTS_SHIFT,
    )
}

/// Whether `topology` is a strip (its indices may hold restart marks).
fn is_strip(topology: wgpu::PrimitiveTopology) -> bool {
    matches!(
        topology,
        wgpu::PrimitiveTopology::TriangleStrip | wgpu::PrimitiveTopology::LineStrip
    )
}

/// How texture mask `mask` ([`key_bits`]) has slot `n` fetched.
fn slot_kind(mask: u128, n: u32) -> Slot {
    if mask >> (CUBE_SLOTS_SHIFT + n) & 1 != 0 {
        Slot::Cube
    } else if mask >> (VOLUME_SLOTS_SHIFT + n) & 1 != 0 {
        Slot::Volume
    } else {
        Slot::Plane
    }
}

/// Whether a draw with these translations could ask for `key`: the key's
/// fields that come from them match (the rest come from registers).
fn key_fits(key: &PipelineKey, vs: &ShaderInfo, ps: &ShaderInfo) -> bool {
    let depth_dropped = ps.writes_depth && key.depth.is_none();
    let written = |rt: usize| ps.colour_targets_written & (1 << rt) != 0;
    key_bits(vs, ps) == (key.vs_extra, key.textures)
        && (key.ps_extra & 1 != 0) == depth_dropped
        && (0..4).all(|rt| key.color[rt].is_none() || written(rt))
}

/// Key of a shader translation: program hash, vertex stage and pixel
/// parameter generation.
type TranslationKey = (u64, bool, Option<ParamGen>);

/// A pipeline a worker made, with the shader modules it made for it, its
/// texture bind group layout and the time it took.
type Built = (
    wgpu::RenderPipeline,
    Vec<(ModuleKey, wgpu::ShaderModule)>,
    wgpu::BindGroupLayout,
    Duration,
);

/// What a pipeline worker sends back.
enum Made {
    Translation(TranslationKey, Translation),
    Pipeline(Box<(PipelineKey, Result<Built, String>)>),
}

/// Most translations and pipelines queued on the workers at once; a draw
/// that finds the queue full is skipped and queues its work at a later
/// replay.
const COMPILE_QUEUE: usize = 64;

/// A job for the pipeline workers.
type Job = Box<dyn FnOnce() + Send>;

/// Worker threads that translate shaders and make draw pipelines (wgpu's
/// device works from any thread), so no replay waits for a driver
/// compile: see [`Drawer::async_pipelines`].
struct Compiler {
    /// Worker threads: the manifest's warm-up queues work only while some
    /// are idle (see [`Drawer::warm_up`]).
    workers: usize,
    jobs: std::sync::mpsc::Sender<Job>,
    made: std::sync::mpsc::Sender<Made>,
    done: std::sync::mpsc::Receiver<Made>,
    translating: HashSet<TranslationKey>,
    building: HashSet<PipelineKey>,
}

impl Compiler {
    fn start() -> Compiler {
        let (jobs, rx) = std::sync::mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        // A few threads: a driver compiles one pipeline per thread, and the
        // guest and drawer threads need the other cores.
        let n = std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(1, 4));
        for _ in 0..n {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name("pipelines".into())
                .spawn(move || loop {
                    // The guard drops at the end of this statement, before
                    // the job runs.
                    let job = rx.lock().map(|r| r.recv());
                    match job {
                        Ok(Ok(job)) => job(),
                        _ => return,
                    }
                });
        }
        let (made, done) = std::sync::mpsc::channel();
        Compiler {
            workers: n,
            jobs,
            made,
            done,
            translating: HashSet::default(),
            building: HashSet::default(),
        }
    }

    fn full(&self) -> bool {
        self.queued() >= COMPILE_QUEUE
    }

    /// Translations and pipelines queued and not taken in yet.
    fn queued(&self) -> usize {
        self.translating.len() + self.building.len()
    }

    fn queue(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.jobs.send(Box::new(job));
    }
}

/// Runs `f` inside a validation error scope of this thread (wgpu keeps a
/// scope stack per thread); a validation error becomes `what: error`.
fn validated_on<T>(
    dev: &wgpu::Device,
    what: &str,
    f: impl FnOnce(&wgpu::Device) -> T,
) -> Result<T, String> {
    let scope = dev.push_error_scope(wgpu::ErrorFilter::Validation);
    let v = f(dev);
    match block_on(scope.pop()) {
        None => Ok(v),
        Some(e) => Err(format!("{what}: {e}")),
    }
}

/// The WGSL of a shader module: translation `t` patched for the module
/// key's extra outputs and variant.
fn module_source(
    vertex: bool,
    extra: u16,
    variant: Variant,
    t: &Translated,
    group0: Group0,
) -> Result<String, String> {
    match (vertex, variant) {
        (true, Variant::RectList) => patch_vertex_wgsl(&t.wgsl, extra, group0)
            .and_then(|vs| rect_list_wgsl(&vs, t.info.interpolators_written | extra, group0)),
        (true, _) => patch_vertex_wgsl(&t.wgsl, extra, group0),
        (false, _) if extra & 1 != 0 => drop_depth_wgsl(&t.wgsl),
        (false, _) => Ok(t.wgsl.clone()),
    }
    .and_then(|src| match vertex {
        false if extra >> 1 != 0 => alpha_test_wgsl(&src, extra),
        _ => Ok(src),
    })
    .and_then(|src| match variant {
        Variant::Output(c) if !vertex => {
            c.iter().enumerate().try_fold(src, |ps, (rt, c)| match c {
                Some((rgb, a, bias, k)) => output_pixel_wgsl(
                    &ps,
                    rt,
                    *bias,
                    f32::from_bits(*rgb),
                    f32::from_bits(*a),
                    f32::from_bits(*k),
                ),
                None => Ok(ps),
            })
        }
        _ => Ok(src),
    })
}

fn create_module(
    dev: &wgpu::Device,
    vertex: bool,
    src: String,
) -> Result<wgpu::ShaderModule, String> {
    validated_on(dev, "shader module", |d| {
        d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(if vertex { "vertex" } else { "pixel" }),
            source: wgpu::ShaderSource::Wgsl(src.into()),
        })
    })
}

/// Makes the draw pipeline of `k` from its shader modules, at drawing
/// scale `scale`.
fn draw_pipeline(
    dev: &wgpu::Device,
    k: &PipelineKey,
    layout: &wgpu::PipelineLayout,
    vs_mod: &wgpu::ShaderModule,
    ps_mod: &wgpu::ShaderModule,
    scale: u32,
    cache: Option<&wgpu::PipelineCache>,
) -> Result<wgpu::RenderPipeline, String> {
    let topology = k.topology;
    let strip = is_strip(topology);
    // Only a pixel shader with parameter generation declares xe_scale; at
    // scale 1 its default holds.
    let scale = [("xe_scale", f64::from(scale))];
    let ps_constants: &[(&str, f64)] = if k.ps_param_gen.is_some() && scale[0].1 != 1.0 {
        &scale
    } else {
        &[]
    };
    validated_on(dev, "render pipeline", |dev| {
        dev.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("draw"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: vs_mod,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology,
                strip_index_format: strip.then_some(wgpu::IndexFormat::Uint32),
                front_face: k.cull.0,
                cull_mode: k.cull.1,
                ..Default::default()
            },
            depth_stencil: k.depth.clone().map(|(format, write, compare, st)| {
                wgpu::DepthStencilState {
                    format,
                    depth_write_enabled: Some(write),
                    depth_compare: Some(compare),
                    stencil: st.unwrap_or_default(),
                    bias: Default::default(),
                }
            }),
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: ps_mod,
                entry_point: Some("ps_main"),
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: ps_constants,
                    ..Default::default()
                },
                targets: &k.color.map(|c| {
                    c.map(|(format, blend, write_mask)| wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask,
                    })
                }),
            }),
            multiview_mask: None,
            cache,
        })
    })
}

/// `blend` as the pipeline needs it with colour write mask `mask`: a
/// component whose channels are not written is left as replace, and a
/// state that is all replace is no blending.
fn pipeline_blend(
    blend: Option<wgpu::BlendState>,
    mask: wgpu::ColorWrites,
) -> Option<wgpu::BlendState> {
    let mut b = blend?;
    if !mask.contains(wgpu::ColorWrites::ALPHA) {
        b.alpha = wgpu::BlendComponent::REPLACE;
    }
    if !mask.intersects(wgpu::ColorWrites::COLOR) {
        b.color = wgpu::BlendComponent::REPLACE;
    }
    (b != wgpu::BlendState::REPLACE).then_some(b)
}

/// `st` as the pipeline needs it under `cull`: a culled face takes the
/// other's state, operations are keep when nothing is written, the read
/// mask is 0 when nothing compares, and a state that neither tests nor
/// writes is no stencil.
fn pipeline_stencil(
    mut st: wgpu::StencilState,
    cull: Option<wgpu::Face>,
) -> Option<wgpu::StencilState> {
    use wgpu::{CompareFunction as C, StencilOperation as Op};
    match cull {
        Some(wgpu::Face::Back) => st.back = st.front,
        Some(wgpu::Face::Front) => st.front = st.back,
        None => {}
    }
    for f in [&mut st.front, &mut st.back] {
        if st.write_mask == 0 {
            (f.fail_op, f.depth_fail_op, f.pass_op) = (Op::Keep, Op::Keep, Op::Keep);
        }
        if f.compare == C::Always {
            f.fail_op = Op::Keep;
        }
    }
    let always = st.front.compare == C::Always && st.back.compare == C::Always;
    if always {
        st.read_mask = 0;
    }
    let keeps = |f: &wgpu::StencilFaceState| f.depth_fail_op == Op::Keep && f.pass_op == Op::Keep;
    if always && keeps(&st.front) && keeps(&st.back) {
        return None;
    }
    if st.write_mask != 0
        && keeps(&st.front)
        && keeps(&st.back)
        && st.front.fail_op == Op::Keep
        && st.back.fail_op == Op::Keep
    {
        st.write_mask = 0;
    }
    Some(st)
}

/// Bytes of a texture, estimated from its size and format.
fn texture_bytes(t: &wgpu::Texture) -> u64 {
    let f = t.format();
    let texel = f.block_copy_size(None).map_or_else(
        // Depth + stencil formats: 4 or 8 bytes a texel.
        || if f.has_stencil_aspect() { 8 } else { 4 },
        u64::from,
    );
    let e = t.size();
    // Block-compressed formats count bytes per block, not per texel.
    let (bw, bh) = f.block_dimensions();
    texel
        * u64::from(
            e.width.div_ceil(bw)
                * e.height.div_ceil(bh)
                * e.depth_or_array_layers
                * t.sample_count(),
        )
}

/// Bound on the host memory of render targets (EDRAM is 10 MB; host
/// targets are 2048 rows and wider texels): past it the least recently
/// written ones (by `Written::age`) are dropped at the end of a replay.
const TARGET_CAP: u64 = 256 << 20;

/// Bounds on the spare render target textures kept for reuse (see
/// [`Spares`]): past either the oldest go.
const SPARE_TARGETS: usize = 32;
const SPARE_TARGET_BYTES: u64 = 128 << 20;

/// Usages of every render target texture.
const TARGET_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT
    .union(wgpu::TextureUsages::COPY_SRC)
    .union(wgpu::TextureUsages::COPY_DST)
    .union(wgpu::TextureUsages::TEXTURE_BINDING);

/// What a spare render target texture can stand in for: format, width,
/// height, samples and usages.
type SpareKey = (wgpu::TextureFormat, u32, u32, u32, wgpu::TextureUsages);

fn spare_key(t: &wgpu::Texture) -> SpareKey {
    (
        t.format(),
        t.width(),
        t.height(),
        t.sample_count(),
        t.usage(),
    )
}

/// Textures of dropped render targets, oldest first, kept for a new target
/// of the same description instead of making one: games drop and remake
/// several targets a frame. Bounded by count and bytes.
struct Spares<K, T> {
    items: std::collections::VecDeque<(K, u64, T)>,
    bytes: u64,
    max_count: usize,
    max_bytes: u64,
}

impl<K: PartialEq, T> Spares<K, T> {
    fn new(max_count: usize, max_bytes: u64) -> Self {
        Self {
            items: Default::default(),
            bytes: 0,
            max_count,
            max_bytes,
        }
    }

    /// Keeps `t` of `bytes` under `key`, freeing the oldest past the caps.
    fn put(&mut self, key: K, bytes: u64, t: T) {
        self.items.push_back((key, bytes, t));
        self.bytes += bytes;
        self.trim(self.max_count, self.max_bytes);
    }

    /// Frees the oldest until at most `max_count` of at most `max_bytes`
    /// are left.
    fn trim(&mut self, max_count: usize, max_bytes: u64) {
        while self.items.len() > max_count || self.bytes > max_bytes {
            let Some((_, b, _)) = self.items.pop_front() else {
                break;
            };
            self.bytes -= b;
        }
    }

    /// The newest spare kept under `key`, taken out.
    fn take(&mut self, key: &K) -> Option<T> {
        let i = self.items.iter().rposition(|(k, _, _)| k == key)?;
        let (_, b, t) = self.items.remove(i)?;
        self.bytes -= b;
        Some(t)
    }
}

/// Replays recorded command lists on a headless wgpu device.
pub struct Drawer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Adapter name, backend and device type (a software one is `Cpu`),
    /// for logs.
    pub adapter: String,
    /// Bound on every GPU wait and buffer map.
    pub timeout: Duration,
    regs: RegisterFile,
    vs: Option<Program>,
    ps: Option<Program>,
    /// The programs loaded last for each stage (vertex, pixel), newest
    /// last: a frame loads the same few thousands of times, and copying
    /// and hashing each load again was a twentieth of the draw thread.
    recent_programs: [Vec<Program>; 2],
    /// Shared, so a draw takes a translation without copying its WGSL.
    translated: HashMap<TranslationKey, Translation>,
    /// Keyed by program hash, stage, extra vertex outputs, variant (the
    /// rectangle list wrapper or the pixel output bias and clamp) and pixel parameter
    /// generation.
    modules: HashMap<ModuleKey, wgpu::ShaderModule>,
    /// With the use that last drew with each, for least recently used
    /// eviction past `pipeline_cap`, and the texture bind group layout of
    /// its key's slots.
    pipelines: HashMap<PipelineKey, (wgpu::RenderPipeline, u64, wgpu::BindGroupLayout)>,
    /// The [`Drawer::pipelines`] entry the last draw found (see
    /// [`LastPipeline`]).
    last_pipeline: Option<LastPipeline>,
    pipeline_uses: u64,
    pipeline_cap: usize,
    pipeline_drops: u64,
    texture_layouts: HashMap<u128, (wgpu::BindGroupLayout, wgpu::PipelineLayout)>,
    group0: wgpu::BindGroupLayout,
    clear_layout: wgpu::BindGroupLayout,
    clear_module: wgpu::ShaderModule,
    clear_pipelines: HashMap<ClearPipelineKey, wgpu::RenderPipeline>,
    targets: HashMap<RenderTargetKey, wgpu::Texture>,
    /// When each render target was last written (draw or clear; a transfer
    /// copies its source's stamp) and how many rows down, for EDRAM
    /// ownership transfers.
    written: HashMap<RenderTargetKey, Written>,
    clock: u64,
    /// Render targets dropped so far (see [`Drawer::drop_targets`]).
    target_drops: u64,
    target_cap: u64,
    /// Textures of dropped targets for new ones to reuse, and how many
    /// target textures were made and reused so far.
    spare_targets: Spares<SpareKey, wgpu::Texture>,
    targets_made: u64,
    targets_reused: u64,
    transfer_module: Option<wgpu::ShaderModule>,
    /// Keyed by source and destination host format and pass (stencil bit
    /// 0..8, or 8 for the depth or colour pass).
    transfer_pipelines:
        HashMap<(wgpu::TextureFormat, wgpu::TextureFormat, u32), wgpu::RenderPipeline>,
    /// Destination endian of the last 32bpp resolve to each guest address,
    /// so a swap reads its front buffer in the byte order it was written.
    resolved_endian: HashMap<u32, u32>,
    /// Decoded guest textures keyed by the decode fields of the fetch
    /// constant ([`decode_key`]) and a hash of the guest bytes they read, so
    /// an unchanged texture is not decoded again; with their size and the
    /// replay that last used them, for least recently used eviction.
    texture_cache: HashMap<([u32; 6], u64), (wgpu::TextureView, u64, u64)>,
    texture_cache_bytes: u64,
    /// The hash last uploaded for each decode key in `texture_cache`, so a
    /// new upload of the key drops the entry it replaces.
    texture_latest: HashMap<[u32; 6], u64>,
    /// Hashes of keys evicted from `texture_cache`, to count uploads of a
    /// texture the cache held before (cache too small) apart from new ones.
    texture_evicted: HashSet<u64>,
    /// Replays started, the clock of `texture_cache` uses.
    replays: u64,
    /// Textures already looked up by fetch constant, with the physical
    /// `[start, end)` guest range they were read from and their
    /// `texture_cache` key (none for kept-resolve decodes). Guest memory
    /// only changes at a resolve or MEM_WRITE during a replay, which drop
    /// the entries whose range they write, so later draws skip reading and
    /// hashing the guest bytes of the others. Cleared at each replay, unless
    /// guest memory lists the pages the CPU wrote between replays
    /// ([`GuestMemory::take_written`]): then only those entries go (a write
    /// between the levels of a texture keeps it), and past
    /// [`TEXTURE_MEMO_CAP`] the least recently used half.
    texture_memo: spans::SpanMap<TextureMemo>,
    /// Memo entries a guest write dropped, with the indices of their
    /// [`TextureMemo::pages`] the writes met since: the next lookup hashes
    /// only those pages, and if they still match, takes the entry back
    /// without reading and hashing the whole texture. (A write often leaves
    /// the bytes as they were: the CPU rewrites a page around a texture.)
    texture_suspect: spans::SpanMap<(TextureMemo, Vec<u32>)>,
    /// Guest texture bytes are read into this buffer, kept across lookups:
    /// a fresh one per texture costs zeroing and page faults every frame.
    texture_scratch: Vec<u8>,
    /// The memo keys a write may meet, kept across writes.
    memo_near: Vec<spans::Key>,
    samplers: HashMap<SamplerKey, wgpu::Sampler>,
    /// Draws recorded but not yet submitted (see [`Batch`]).
    batch: Option<Batch>,
    /// Texture bind groups by texture slot mask and the slots' views and
    /// samplers, with the replay that last bound each. Kept across flushes
    /// and replays (a new texture has a new view, so a stale entry never
    /// matches); at the end of a replay those not bound in it or the one
    /// before go, those binding a texture go when it is evicted, and all go
    /// past [`TEXTURE_GROUP_CAP`], so they keep dropped textures alive no
    /// longer than that. (Cleared at every replay's end, a frame made its
    /// thousands again: a tenth of the draw thread.)
    texture_groups: HashMap<TextureGroupKey, (wgpu::BindGroup, u64)>,
    /// A draw's texture bind group by its slot mask and the fetch constants
    /// of those slots, with the [`Drawer::texture_memo_epoch`] it was found
    /// in, a flag that stays set while the memo keeps its textures, and its
    /// textures' cache keys with the replay that last marked them used: a
    /// later draw with the same constants binds it without looking each
    /// texture up again.
    texture_sets: HashMap<TextureSetKey, TextureSet>,
    /// The flags of the sets each fetch constant is in: a guest write that
    /// drops the constant's memo entry clears them, so only the sets using
    /// that texture go (dropping them all made a third of draws miss).
    texture_set_flags: HashMap<[u32; 6], Vec<Arc<AtomicBool>>>,
    /// The fetch constants of a draw's texture set, kept so looking a set
    /// up does not allocate.
    texture_set_key: Vec<([u32; 6], u32)>,
    /// The last set a draw bound from [`Drawer::texture_sets`] (see
    /// [`LastTextureSet`]).
    last_texture_set: Option<LastTextureSet>,
    /// Counts the changes that drop all [`Drawer::texture_memo`] entries.
    texture_memo_epoch: u64,
    /// Whether a [`Drawer::texture_sets`] entry may have lost its kept flag
    /// or memo epoch since the sets were last pruned; until then every
    /// entry is valid and the end of a replay skips the pruning.
    texture_sets_stale: bool,
    /// Group 0 bind groups over `arena`, by the sizes of the four slices
    /// they bind (at dynamic offsets). Cleared when the arena is replaced.
    arena_groups: HashMap<[u64; 6], wgpu::BindGroup>,
    /// How draws read group 0; fixed for the device.
    group0_mode: Group0,
    /// Group 0 over the whole arena in [`Group0::Record`], made once an
    /// arena.
    record_group: Option<wgpu::BindGroup>,
    /// The memory export log and pipelines, made at the first exporting
    /// draw.
    memexport: Option<memexport::MemExport>,
    /// The clear bind group over `arena`, its value at a dynamic offset.
    /// Dropped when the arena is replaced.
    clear_group: Option<wgpu::BindGroup>,
    /// Views of render target textures for clears, kept as long as the
    /// target.
    target_views: HashMap<wgpu::Texture, wgpu::TextureView>,
    /// Draw buffers (guest window, constants, epilogue, indices) staged
    /// since the last flush, as slices of `arena` from `staged_base`,
    /// written to it at the next flush. The arena is a ring: flushes
    /// append, and staging starts again at 0 only when it is full.
    staged: Vec<u8>,
    staged_base: u64,
    /// This replay began with guest memory listing the pages written since
    /// the last ([`GuestMemory::take_written`]), so the arena and
    /// `window_memo` are kept across replays and dropped only where written.
    watching: bool,
    submitter: Submitter,
    /// Flushed batches the submit thread may hold (`SUBMITS_IN_FLIGHT`).
    submits_in_flight: usize,
    arena: Option<wgpu::Buffer>,
    arena_align: u64,
    /// Lists [`Self::guest_window`] and a draw fill and empty, kept so a
    /// draw does not allocate them again.
    window_scratch: WindowScratch,
    /// Vertex windows staged in the arena since it last wrapped: guest
    /// physical `lo` to `hi` and their (offset, size) in `arena`. Cleared
    /// when the arena wraps or grows and at the end of a replay, and
    /// dropped where guest memory changes (see `forget_guest`). No window
    /// holds another, so `hi` grows with `lo` and the one window that can
    /// hold a range is the last starting at or before it.
    window_memo: BTreeMap<u64, (u64, (u64, u64))>,
    /// At least the length of every window in `window_memo`, so a write
    /// looks only at the windows starting at most this far before it.
    window_memo_span: u64,
    /// Host indices of guest index buffers read this replay or, with
    /// guest writes listed, an earlier one: guest `lo`, `hi` and the
    /// indices. Dropped with the textures (see `forget_guest`).
    index_memo: HashMap<IndexKey, (u64, u64, Arc<HostIndices>)>,
    /// Bytes of the indices `index_memo` holds, counted as they go in.
    index_memo_bytes: usize,
    /// A guest range holding every `index_memo` entry's, so most writes
    /// skip visiting them all.
    index_memo_span: (u64, u64),
    /// See [`Drawer::transfer_setup`].
    transfer_setups: HashMap<TransferKey, Arc<TransferSetup>>,
    /// The last `Consts` block staged in the arena, as its prefix's
    /// [`Drawer::consts_gen`] and its suffix, and its (offset, size), bound
    /// again by a draw with the same bytes. Cleared with `window_memo` when
    /// the arena wraps or grows.
    staged_consts: Option<(u64, [u32; CONSTS_SUFFIX], (u64, u64))>,
    /// Counts the arena's wraps (from 1): a slice staged in an earlier
    /// epoch is overwritten (see [`HostIndices::staged`]).
    arena_epoch: u64,
    /// Counts the writes that change the vertex stage's float constant
    /// registers, and the pixel stage's (see [`writes_change`]).
    float_gens: [u64; 2],
    /// The float constants of each stage staged last, bound again by
    /// draws that read the same ones of unchanged registers.
    staged_floats: [StagedFloats; 2],
    /// Bumped by every register write that changes the constants a
    /// `Consts` block holds, so a draw rebuilds the block only after one.
    consts_gen: u64,
    /// Draws through pipeline lookup: those at multiples of
    /// [`PART_SAMPLE`] time their sub-phases. A sampled draw that took a
    /// slow path ([`Drawer::slow_work`]) is not counted, so the next draw
    /// takes its slot.
    part_draws: u32,
    /// The last `Consts` block prefix built, by generation: the same
    /// block while its registers hold the same words, so draws compare
    /// blocks by pointer.
    consts_built: Option<(u64, ConstsBlock)>,
    /// Kept-resolve texture decodes recorded since the last flush,
    /// submitted with (before) the batch's draws.
    pre: Option<wgpu::CommandEncoder>,
    /// A GPU resolve is recorded in the batch, not yet submitted: what
    /// reads kept resolve buffers on its own (write-back, decodes, which
    /// run before the batch) flushes first.
    resolve_pending: bool,
    max_buffer: u64,
    /// 1x1 texture of zeros bound for a slot without a usable texture.
    zero_texture: wgpu::TextureView,
    /// 1x1x1 3D texture of zeros, the 3D binding of a 3D-or-stacked slot
    /// whose texture is not 3D.
    zero_volume: wgpu::TextureView,
    /// 1x1 six-layer texture of zeros, bound as a cube in a cube slot
    /// without a usable cube texture ([`slot_views`]).
    zero_cube: wgpu::TextureView,
    zero_sampler: wgpu::Sampler,
    /// Whether `Rgba32Float` textures can be sampled with filtering; without
    /// it wide formats are uploaded as `Rgba16Float`.
    float32_filterable: bool,
    /// The device has `ADDRESS_MODE_CLAMP_TO_BORDER`; without it border
    /// clamps are drawn as edge clamps.
    clamp_to_border: bool,
    /// Compute pipeline of resolve.wgsl, made on the first GPU resolve.
    /// Colour, depth and depth + stencil entry points of resolve.wgsl.
    resolve_pipelines: [Option<wgpu::ComputePipeline>; 3],
    /// Their bind group and pipeline layouts.
    resolve_layouts: [(wgpu::BindGroupLayout, wgpu::PipelineLayout); 3],
    /// kD24FS8 is hosted as `Depth32FloatStencil8` (else `Depth32Float`).
    float_stencil: bool,
    /// `Rg16Snorm` and `Rgba16Snorm` can be render targets (k_16_16 and
    /// k_16_16_16_16 are refused without them).
    snorm16: bool,
    /// The snorm16 targets blend (else their blending is dropped).
    snorm16_blend: bool,
    /// [`formats::half_lut`] tables by source format and exponent bias, for
    /// CPU resolves to 16-bit float destinations.
    half_luts: HashMap<(TargetFormat, i32), Option<Vec<[u16; 2]>>>,
    /// Resolve destinations kept on the GPU, disjoint and not adjacent.
    mirrors: Vec<Mirror>,
    /// The [`DECODE_ENTRIES`] pipelines, made at first use.
    decode_pipelines: [Option<wgpu::ComputePipeline>; DECODE_ENTRIES.len()],
    /// Leave resolve results on the GPU at the end of a replay instead of
    /// writing them to guest memory (default false). The drawer still writes
    /// them back before it reads those bytes itself (a texture it cannot
    /// decode on the GPU, vertices, a front buffer, a MEM_WRITE or CPU
    /// resolve over them), but the guest CPU never sees them.
    ///
    /// Unsafe for games whose CPU reads resolved surfaces (a screenshot,
    /// a luminance readback, a resolve to vertex data read by the CPU): they
    /// read stale bytes. A CPU write to such a destination between replays
    /// drops the GPU copy (its pixels are lost).
    /// `XENON_RESOLVE_WRITEBACK=skip` turns it on at [`Drawer::new`]; the
    /// host turns it on unless that variable is `on` or `late`.
    pub skip_resolve_writeback: bool,
    /// Translate shaders and make draw pipelines on worker threads: a
    /// draw whose pipeline is not made yet is skipped (counted in
    /// [`Timings::draws_waiting`]) and drawn from a later replay on, so no
    /// frame waits for a driver compile. Off, each is made on the spot.
    /// The host turns it on unless `XENON_ASYNC_PIPELINES` is `0`.
    pub async_pipelines: bool,
    /// Record a draw in the open render pass when that pass holds all its
    /// targets and more, through a pipeline that neither writes nor tests
    /// the others, once that pipeline is made (until then the draw ends the
    /// pass as before). `XENON_SUPERSET_PASSES=0` turns it off.
    pub superset_passes: bool,
    compiler: Option<Compiler>,
    /// Pipelines the workers failed to make, and why.
    pipeline_errors: HashMap<PipelineKey, String>,
    /// Keys of the pipelines made or queued for [`Self::superset_pass`],
    /// counted in [`Self::memory_line`]; dropped with their pipeline.
    widened: HashSet<PipelineKey>,
    /// Queue the end-of-replay write-back of kept resolves without waiting
    /// for it, and write it to guest memory when the next replay starts:
    /// the CPU sees resolve output one frame late, in exchange for no GPU
    /// wait at the end of every replay. `XENON_RESOLVE_WRITEBACK=late`
    /// turns it on at [`Drawer::new`].
    pub late_writeback: bool,
    /// Copy each front buffer held by a kept resolve out on the GPU and
    /// hand it over at the next swap, so a swap never waits for the GPU to
    /// finish the frame; the frame image is then one swap late, and the
    /// first swap gives none. `XENON_LATE_FRAME=1` turns it on at
    /// [`Drawer::new`]; the host turns it on unless that variable is `0`.
    pub late_front_buffer: bool,
    /// The front buffer copy queued at the last swap, see
    /// [`Drawer::late_front_buffer`].
    late_front: Option<LateFront>,
    /// The read-back buffer last frame's late copy was read from, and the
    /// decode buffer, kept for the next swap of the same size: creating
    /// both every frame allocated 7 MB of GPU memory a frame at 720p.
    front_spare: Option<wgpu::Buffer>,
    /// The late front buffer copy the next flush's batch writes, for the
    /// submit thread to ask to map after it submits that batch.
    map_after: Option<(wgpu::Buffer, Mapped)>,
    /// What the submit thread runs after the next flush's batch: handing
    /// [`Drawer::present`] the frame it writes.
    after_submit: Option<AfterSubmit>,
    front_rows: Option<wgpu::Buffer>,
    /// Where a window shows frames from the GPU: when set, a swap whose
    /// front buffer a kept resolve holds decodes it into one of
    /// [`Drawer::front_textures`] and hands that over instead of reading
    /// it back, and its [`Frame`] in the report has no pixels. The window
    /// presents from the drawer's own device (see [`Drawer::gpu`]).
    pub present: Option<Present>,
    /// The textures frames for [`Drawer::present`] are decoded into, in
    /// turn, so the one a window still shows is not the one being written.
    front_textures: Vec<wgpu::Texture>,
    /// At a [`Drawer::scale`] above 1, keep each 32bpp colour resolve at
    /// the drawing scale too and make a swap's frame from the
    /// copy that holds its whole front buffer, unchanged since: the frame
    /// is then `scale` times the front buffer on each axis, and goes the
    /// [`Drawer::late_front_buffer`] way whether that is on or not. Guest
    /// memory is the same either way. Off by default, so frames stay at
    /// guest size (captures compare them); the host turns it on unless it
    /// writes captures.
    pub sharp_front: bool,
    /// Counts [`Scaled`] copies made, for their stamps.
    scaled_clock: u64,
    /// Buffers of dropped [`Scaled`] copies by size, for new copies
    /// instead of making (allocating and clearing) them each frame.
    spare_scaled: Spares<u64, wgpu::Buffer>,
    /// Buffers made for [`Scaled`] copies so far, spares aside.
    scaled_buffers: u64,
    /// Times [`MIRROR_LIMIT`] dropped every kept resolve, and the kept
    /// resolves dropped so, for the run log.
    limit_drops: [u64; 2],
    /// Memo entries [`Drawer::forget_dropped_kept`] dropped so far.
    kept_forgotten: u64,
    /// The scaled copies over the front buffer at the last swap that had a
    /// kept resolve but no whole-frame copy, for the run log.
    sharp_miss: String,
    /// Tiny float textures looked up from anything but a kept resolve, and
    /// the last one (see [`Drawer::texture`]), for the run log.
    tiny_misses: u64,
    tiny_last: String,
    /// Swaps under [`Drawer::sharp_front`] at a scale above 1: from a
    /// scaled copy, and at guest size because no kept resolve held the
    /// front buffer, because the CPU wrote it since, or because no scaled
    /// copy held all of it.
    sharp_frames: [u64; 4],
    /// Records kept-texture decodes after a resolve in the open batch
    /// instead of flushing it first: about a tenth of the drawer's time in
    /// a frame of thousands of draws. `XENON_DECODE_IN_BATCH=0` turns it
    /// off (it was off for a time: a machine hung twice with it on, and
    /// also hung the same way without it).
    decode_in_batch: bool,
    late: Option<(Vec<Vec<Option<u64>>>, WriteBack)>,
    /// Bytes of decoded guest textures the texture cache keeps before
    /// evicting the least recently used ones (default 512 MiB).
    pub texture_cache_limit: u64,
    /// Decoded guest textures the texture cache keeps however small
    /// (default [`TEXTURE_CACHE_COUNT`]).
    pub texture_cache_count: usize,
    /// Upload unsigned DXT textures as BC blocks for the host to decode
    /// (default: whether the adapter has BC textures). Turning it on
    /// without them makes those uploads fail.
    pub bc_textures: bool,
    /// Decode guest textures that [`gpu_plan`] takes on the GPU from their
    /// raw guest bytes instead of on the CPU (default on;
    /// `XENON_GPU_TEXTURE_DECODE=0` turns it off at [`Drawer::new`]).
    pub gpu_texture_decode: bool,
    /// Diagnostic: report a warning line per distinct texture a draw
    /// samples (see [`texture_log_line`]): for every pixel shader when
    /// `Some(None)`, for the pixel shader of that program hash when
    /// `Some(Some(hash))`. Default from `XENON_TEXTURE_LOG` (`all`, or the
    /// hash in hex); off without it. Draws whose shaders fail translation
    /// (such as a cube or 3D fetch) do not log.
    pub texture_log: Option<Option<u64>>,
    /// The least anisotropy linear/linear fetches get, 1 off (see
    /// [`sampler_diagnostics`]). Default from `XENON_ANISO`.
    pub force_aniso: u16,
    /// Diagnostic: every sampler's mag and min filters linear. Default from
    /// `XENON_FORCE_LINEAR=1`.
    pub force_linear: bool,
    /// Pixel shader float constants set for every draw with that shader,
    /// such as a game's distance blur turned off. Default from
    /// `XENON_PS_CONSTANTS` (see [`ps_constants_env`]).
    pub ps_constants: Vec<PsConstant>,
    timings: Timings,
    /// GPU timestamps around the batch's passes, when enabled.
    gpu_clock: Option<GpuClock>,
    /// File name for the pipeline cache of this adapter, when the device
    /// has `PIPELINE_CACHE` (Vulkan only).
    cache_key: Option<String>,
    disk_cache: Option<DiskCache>,
    manifest: Option<Manifest>,
    uncaptured: Arc<Mutex<Vec<String>>>,
    /// Set with the first error put in `uncaptured`, so the check after
    /// every command is one load while there is none.
    uncaptured_any: Arc<std::sync::atomic::AtomicBool>,
    max_dim: u32,
    max_storage: u64,
    /// Host pixels per guest pixel on each axis of every render target
    /// (see [`Drawer::set_scale`]).
    scale: u32,
    /// The adapter the device was made on, for a window's surface.
    gpu_adapter: wgpu::Adapter,
    /// Last, so it drops after the device and every resource made from it.
    instance: wgpu::Instance,
}

impl Drop for Drawer {
    fn drop(&mut self) {
        // The second call waits for the first's write.
        for _ in 0..2 {
            if let Err(e) = self.save_pipeline_cache() {
                eprintln!("[draw] pipeline cache not saved: {e}");
            }
        }
    }
}

/// Draws recorded into one command encoder, in one render pass while the
/// render targets stay the same, and the resolves, resolve clears and EDRAM
/// transfers between them: draws to fewer targets in the open pass when it
/// holds theirs too ([`Drawer::superset_passes`]), resolve clears in the
/// draws' pass when it holds their target, transfers in a pass of their
/// own, consecutive dispatches (resolves, their scaled copies, decodes) in
/// one compute pass. Submitted by [`Drawer::flush`] before anything that reads
/// the targets outside the batch (write-backs, readbacks) and at the end of
/// a replay.
struct Batch {
    /// Dropped (ended) before `enc` is finished.
    pass: Option<OpenPass>,
    enc: wgpu::CommandEncoder,
}

/// The pass a batch holds open: wgpu-core sets up every pass with a usage
/// scope sized to all live textures and buffers, so each pass not begun
/// saves microseconds of `finish` on a busy frame.
// One per batch, held in place: boxing would allocate at every pass.
#[allow(clippy::large_enum_variant)]
enum OpenPass {
    /// Draws to these targets, and the state they set.
    Render(PassKey, wgpu::RenderPass<'static>, Bound),
    /// Dispatches; wgpu orders their storage writes dispatch by dispatch.
    Compute(wgpu::ComputePass<'static>),
}

impl Batch {
    /// The batch in `slot`, begun on a new command encoder when none is
    /// recorded. It takes the slot, not the drawer, so callers keep the
    /// drawer's other fields borrowed.
    fn of<'a>(slot: &'a mut Option<Batch>, device: &wgpu::Device) -> &'a mut Batch {
        slot.get_or_insert_with(|| Batch {
            pass: None,
            enc: device.create_command_encoder(&Default::default()),
        })
    }
}

/// The state a render pass has set, so a draw sets only what changed:
/// wgpu validates and tracks every set call again at submit.
#[derive(Default)]
struct Bound {
    pipeline: Option<wgpu::RenderPipeline>,
    g0: Option<(wgpu::BindGroup, [u32; 6])>,
    g1: Option<wgpu::BindGroup>,
    /// The whole arena, so draws pick their indices by first index.
    index: Option<wgpu::Buffer>,
    viewport: Option<(u32, u32)>,
    scissor: Option<(u32, u32, u32, u32)>,
    stencil: Option<u32>,
    blend: Option<[u32; 4]>,
}

/// What a [`TransferSetup`] is made from. Textures, not target keys: a
/// dropped target's texture comes back from the spares for the same key,
/// about nine times a frame, and its setup with it.
#[derive(PartialEq, Eq, Hash)]
struct TransferKey {
    src: wgpu::Texture,
    src_msaa: u32,
    src_format: TargetFormat,
    src_pitch: u32,
    dst: wgpu::Texture,
    dst_msaa: u32,
    dst_format: TargetFormat,
}

/// What [`Drawer::transfer`] records for one pair of targets.
struct TransferSetup {
    pipelines: Vec<wgpu::RenderPipeline>,
    groups: Vec<wgpu::BindGroup>,
    view: wgpu::TextureView,
    to_depth: bool,
    stencil: bool,
}

/// Where a queue submission comes from: the index of
/// [`Timings::submits_by_site`].
#[derive(Clone, Copy)]
enum Site {
    Resolve,
    // Transfers ride in the batch now; the slot stays so the others keep
    // their indices on the `[draw]` line.
    #[allow(dead_code)]
    Transfer,
    Decode,
    Other,
}

/// Colour and depth targets of a render pass.
type PassKey = ([Option<RenderTargetKey>; 4], Option<RenderTargetKey>);

/// Whether a pass on `key`'s targets draws to `target`.
fn holds(key: &PassKey, target: RenderTargetKey) -> bool {
    key.0.contains(&Some(target)) || key.1 == Some(target)
}

/// Whether a pass on `open`'s targets holds every target of `draw` in the
/// same slot: the draw can be recorded in it through a pipeline that leaves
/// the pass's other targets alone.
fn covers(open: &PassKey, draw: &PassKey) -> bool {
    let colors = (open.0.iter().zip(&draw.0)).all(|(o, d)| d.is_none() || o == d);
    colors && (draw.1.is_none() || open.1 == draw.1)
}

/// The attachment of its pass a clear pipeline writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ClearSlot {
    Color(u8),
    Depth,
}

/// A clear pipeline: the host formats of its pass's attachments, and the
/// one it clears.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ClearPipelineKey {
    color: [Option<wgpu::TextureFormat>; 4],
    depth: Option<wgpu::TextureFormat>,
    slot: ClearSlot,
}

/// CLEAR_WGSL's colour entry points, by the colour slot they write.
const CLEAR_COLOR_ENTRIES: [&str; 4] = ["ps_color", "ps_color1", "ps_color2", "ps_color3"];

/// Group 0 bind groups kept for the arena, one per set of slice sizes.
const ARENA_GROUP_CAP: usize = 4096;

/// Texture bind groups kept between evictions and replay ends.
const TEXTURE_GROUP_CAP: usize = 4096;

/// Resolve bind groups one kept resolve buffer keeps between replay ends.
const RESOLVE_GROUP_CAP: usize = 1024;

/// Bytes of each upload staging chunk, and the most one belt write takes.
const BELT_CHUNK: u64 = 4 << 20;

/// Smallest draw upload arena; it grows to fit a larger draw.
const ARENA_MIN: u64 = 16 << 20;

/// Smallest arena while guest memory lists its writes: vertex windows then
/// stay staged across replays until written, so the arena holds several
/// frames of them instead of being refilled every frame.
const ARENA_WATCHED: u64 = 256 << 20;

/// Largest CPU-side staging capacity reserved up front.
const STAGED_RESERVE: u64 = 64 << 20;

/// Time since `t`, restarting `t`.
fn lap(t: &mut Tick) -> Duration {
    let now = Tick::now();
    let d = now - *t;
    *t = now;
    d
}

/// One draw in this many times the sub-phases of `shaders` and `submit`
/// ([`Timings::setup_parts`], [`Timings::submit_parts`]); their sums are
/// scaled by it. Each clock read costs tens of nanoseconds, too many per
/// draw for a split that only shows where a phase goes.
const PART_SAMPLE: u32 = 32;

/// Adds the spans between consecutive `marks` to `parts`, scaled by
/// [`PART_SAMPLE`] as only one draw in that many is timed.
fn add_sampled<T: Copy + std::ops::Sub<Output = Duration>>(parts: &mut [Duration], marks: &[T]) {
    for (p, w) in parts.iter_mut().zip(marks.windows(2)) {
        *p += (w[1] - w[0]) * PART_SAMPLE;
    }
}

/// Times a replay's plain commands (all but draws, resolves and swaps,
/// which time their own phases) and the upkeep after every command, with
/// clock reads only at the edges of the timed ones: a run of plain
/// commands costs no read of its own.
struct PlainTimer<T, F: FnMut() -> T> {
    now: F,
    mark: T,
}

impl<T: Copy + std::ops::Sub<Output = Duration>, F: FnMut() -> T> PlainTimer<T, F> {
    fn new(mut now: F) -> Self {
        let mark = now();
        Self { now, mark }
    }

    /// Before a timed command or at the end: charges the run since the
    /// last timed command to `commands`.
    fn charge(&mut self, commands: &mut Duration) {
        let now = (self.now)();
        *commands += now - self.mark;
        self.mark = now;
    }

    /// After a timed command: the next run starts here.
    fn restart(&mut self) {
        self.mark = (self.now)();
    }
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

/// The program of `words`: one of `recent` when it holds them, else a new
/// one, which joins `recent` (at most [`RECENT_PROGRAMS`], oldest out).
fn recent_program(recent: &mut Vec<Program>, words: &[u32]) -> Program {
    if let Some(p) = recent.iter().rev().find(|p| *p.words == *words) {
        return p.clone();
    }
    let p = Program {
        hash: program_hash(words),
        words: words.into(),
    };
    if recent.len() >= RECENT_PROGRAMS {
        recent.remove(0);
    }
    recent.push(p.clone());
    p
}

/// Programs per stage [`recent_program`] keeps.
const RECENT_PROGRAMS: usize = 32;

/// The hash that names the shader program of `words`: what the texture log
/// prints and a [`PsConstant`] holds.
pub fn program_hash(words: &[u32]) -> u64 {
    let mut h = DefaultHasher::new();
    words.hash(&mut h);
    h.finish()
}

/// Fast non-cryptographic hash of guest bytes for the texture cache. A
/// collision only shows a stale texture.
/// The fetch constant fields the decoded texels depend on: type, signs,
/// pitch and tiling (dword 0), format, endian and address (1), size (2),
/// swizzle (3), mip levels (4), and dimension, packed mips and mip address
/// (5), which pick the mip levels decoded. Clamp, filters, LOD bias,
/// exp_adjust and border only change sampling, so textures differing in
/// those share one decode.
fn decode_key(c: [u32; 6]) -> [u32; 6] {
    [
        c[0] & !(0x1FF << 10),
        c[1] & !(1 << 11),
        c[2],
        c[3] & (0xFFF << 1),
        c[4] & (0xFF << 2),
        c[5] & !0x1FF,
    ]
}

/// Bit of fetch constant dword 0 that [`memo_key`] sets: the low bit of
/// the fetch type, which is 2 in every texture fetch constant.
const VOLUME_MEMO_BIT: u32 = 1;

/// Bit of fetch constant dword 0 that [`memo_key`] clears: the high bit of
/// the fetch type.
const CUBE_MEMO_BIT: u32 = 2;

/// The [`Drawer::texture_memo`] key of fetch constant `c` in a slot of
/// `kind`. The kinds decode different textures of one stacked or cube
/// constant ([`host_shape`]), so a 3D-or-stacked fetch's key sets
/// [`VOLUME_MEMO_BIT`] and a cube fetch's clears [`CUBE_MEMO_BIT`], which
/// [`decode_key`] keeps for the texture cache. No 2D fetch's key has either
/// change: only texture fetch constants (type 2) are looked up.
fn memo_key(c: [u32; 6], kind: Slot) -> [u32; 6] {
    let mut key = c;
    match kind {
        Slot::Plane => {}
        Slot::Volume => key[0] |= VOLUME_MEMO_BIT,
        Slot::Cube => key[0] &= !CUBE_MEMO_BIT,
    }
    key
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    // Four independent lanes: one lane's multiply chain held the hash to
    // about 70% of the speed the CPU reads memory at (textures hash every
    // frame).
    let mut chunks = bytes.chunks_exact(32);
    let mut lanes = [bytes.len() as u64, 1, 2, 3];
    for c in &mut chunks {
        for (i, h) in lanes.iter_mut().enumerate() {
            let w = u64::from_le_bytes(c[i * 8..][..8].try_into().unwrap());
            *h = (h.rotate_left(5) ^ w).wrapping_mul(K);
        }
    }
    let mut h = lanes
        .iter()
        .fold(0, |a: u64, &x| (a.rotate_left(5) ^ x).wrapping_mul(K));
    for &b in chunks.remainder() {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
    }
    h
}

/// The physical byte range `[lo, hi)` vertex fetch constant `k`, at
/// physical byte address `a` with `size_dwords` words, has read by the
/// fetches in `reach` when the vertex shader's starting indices (index plus
/// VGT_INDX_OFFSET, 24 bits) lie in `indices`; `None` when they are not
/// known. Clipped to the constant's buffer, which is all of it for a fetch
/// with an unbounded index or a constant without a reach entry. The flag is
/// set when the draw may read past the buffer: some fetch's words were
/// clipped, or the whole buffer was taken because the reads are not known.
fn fetch_range(
    a: u64,
    size_dwords: u32,
    k: u32,
    reach: &[VertexFetchReach],
    indices: Option<(u32, u32)>,
) -> (u64, u64, bool) {
    let end = a + 4 * u64::from(size_dwords);
    let mut entries = reach.iter().filter(|r| r.fetch_const == k).peekable();
    if entries.peek().is_none() {
        return (a, end, true);
    }
    let (mut lo, mut hi, mut clipped) = (end, a, false);
    for r in entries {
        let (i0, i1) = match (r.stride, indices) {
            (0, _) => (0, 0),
            (_, Some(i)) if r.bounded => i,
            _ => return (a, end, true),
        };
        let stride = i64::from(r.stride);
        let first = a as i64 + 4 * (i64::from(i0) * stride + i64::from(r.first));
        let last = a as i64 + 4 * (i64::from(i1) * stride + i64::from(r.end));
        clipped |= first < a as i64 || last > end as i64;
        lo = lo.min(first.clamp(a as i64, end as i64) as u64);
        hi = hi.max(last.clamp(a as i64, end as i64) as u64);
    }
    (lo, hi.max(lo), clipped)
}

/// The smallest and largest index but the primitive reset (`u32::MAX`).
fn min_max(indices: &[u32]) -> Option<(u32, u32)> {
    let mut used = indices.iter().filter(|&&i| i != u32::MAX);
    let first = *used.next()?;
    Some(used.fold((first, first), |(lo, hi), &i| (lo.min(i), hi.max(i))))
}

/// The lowest and highest vertex index the vertex shader starts with for
/// indices with this [`min_max`] and index offset `offset`, as the shader
/// adds them in 32 bits and keeps 24; `None` when that wraps.
fn offset_range(min_max: Option<(u32, u32)>, offset: u32) -> Option<(u32, u32)> {
    let (lo, hi) = min_max?;
    let (lo, hi) = (lo.wrapping_add(offset), hi.wrapping_add(offset));
    (lo <= hi && lo >> 24 == hi >> 24).then_some((lo & 0xFF_FFFF, hi & 0xFF_FFFF))
}

/// A draw's guest index buffer and how its indices become host ones:
/// address, buffer length, format, endian, count, reset index (when on),
/// expansion and whether the topology is a strip.
type IndexKey = (u32, u32, u8, u8, u32, Option<u32>, u8, bool);

/// A draw's host indices, as staged, with their count and [`min_max`].
/// A draw's parts as staged ([`Drawer::stage_parts`]).
struct StagedParts {
    /// The arena slices of group 0's bindings, in binding order.
    slices: [(u64, u64); 6],
    record_slice: (u64, u64),
    index_slice: (u64, u64),
    /// The guest ranges read into the window (none when one staged before
    /// was bound again).
    read: Vec<(u64, u64)>,
    /// Submit time spent while staging (a full arena submits the batch).
    flushed: Duration,
}

struct HostIndices {
    bytes: Vec<u8>,
    len: u32,
    min_max: Option<(u32, u32)>,
    /// Where these bytes were staged last: the [`Drawer::arena_epoch`]
    /// then (0: never) and the arena offset. The slice holds them until
    /// the arena wraps, so draws of the same indices bind it again.
    staged: [std::sync::atomic::AtomicU64; 2],
}

impl HostIndices {
    /// The arena slice holding these bytes in `epoch`, if one does.
    fn staged_in(&self, epoch: u64) -> Option<(u64, u64)> {
        use std::sync::atomic::Ordering::Relaxed;
        (self.staged[0].load(Relaxed) == epoch)
            .then(|| (self.staged[1].load(Relaxed), self.bytes.len() as u64))
    }

    fn set_staged(&self, epoch: u64, offset: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.staged[1].store(offset, Relaxed);
        self.staged[0].store(epoch, Relaxed);
    }
}

/// [`Drawer::index_memo`] entries and index bytes held before it starts
/// over.
const INDEX_MEMO_CAP: usize = 1 << 14;
const INDEX_MEMO_BYTES: usize = 32 << 20;

/// Vertex data ranges closer than this share one window part; farther
/// ranges are staged apart, so the gap between them is not uploaded.
const WINDOW_GAP: u64 = 4096;

/// Longest span a draw that may read past a buffer stages as one part. A
/// title can pair a small vertex buffer with a table hundreds of MB away
/// read at unknown indices; one part over both copied ~190 MB per draw.
/// Beyond this the ranges are staged apart: a read past such a buffer then
/// finds the next part's words instead of the guest's.
const ONE_SPAN_MAX: u64 = 8 << 20;

/// The gap below which a draw's vertex ranges (`[lo, hi)`, sorted) share a
/// part: all of them when some fetch may read past its buffer (`clipped`),
/// unless that one span would be longer than [`ONE_SPAN_MAX`].
fn part_gap(clipped: bool, ranges: &[(u64, u64, u32)]) -> u64 {
    let span = match (ranges.first(), ranges.iter().map(|r| r.1).max()) {
        (Some(first), Some(hi)) => hi.saturating_sub(first.0),
        _ => 0,
    };
    if clipped && span <= ONE_SPAN_MAX {
        u64::MAX
    } else {
        WINDOW_GAP
    }
}

/// A [`Drawer::texture_memo`] entry.
struct TextureMemo {
    view: wgpu::TextureView,
    /// The physical guest range `[lo, hi)` spanning `levels`.
    span: (u64, u64),
    /// The physical guest ranges the texture was read from, one per level.
    levels: Vec<(u64, u64)>,
    /// The `texture_cache` key (none for kept-resolve decodes).
    key: Option<([u32; 6], u64)>,
    /// `[lo, hi)` and [`hash_bytes`] of each piece of the levels within
    /// one guest page, which together make the key's hash ([`page_hashes`]);
    /// empty unless they cover every level.
    pages: Vec<(u64, u64, u64)>,
    /// The replay that last looked it up.
    used: u64,
}

impl TextureMemo {
    fn new(
        view: wgpu::TextureView,
        levels: Vec<(u64, u64)>,
        key: Option<([u32; 6], u64)>,
        pages: Vec<(u64, u64, u64)>,
        used: u64,
    ) -> Self {
        let span = (levels.iter().copied())
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
            .unwrap_or_default();
        let paged: u64 = pages.iter().map(|p| p.1 - p.0).sum();
        let covered = paged == levels.iter().map(|&(a, b)| b - a).sum::<u64>();
        Self {
            view,
            span,
            levels,
            key,
            pages: if covered { pages } else { Vec::new() },
            used,
        }
    }
}

impl spans::Spanned for TextureMemo {
    fn span(&self) -> (u64, u64) {
        self.span
    }
}

impl spans::Spanned for (TextureMemo, Vec<u32>) {
    fn span(&self) -> (u64, u64) {
        self.0.span
    }
}

/// Splits each `(guest address, offset in bytes, length)` segment of
/// `bytes` at guest page boundaries and hashes each piece: the pieces for
/// [`TextureMemo::pages`] and a hash of their hashes for the cache key.
fn page_hashes(
    bytes: &[u8],
    segments: impl Iterator<Item = (u64, usize, usize)>,
) -> (Vec<(u64, u64, u64)>, u64) {
    let mut pages = Vec::new();
    let mut all = Vec::new();
    for (addr, at, len) in segments {
        let end = addr + len as u64;
        let mut lo = addr;
        while lo < end {
            let hi = ((lo | (TEXTURE_PAGE - 1)) + 1).min(end);
            let off = at + (lo - addr) as usize;
            let h = hash_bytes(&bytes[off..off + (hi - lo) as usize]);
            pages.push((lo, hi, h));
            all.extend_from_slice(&h.to_le_bytes());
            lo = hi;
        }
    }
    (pages, hash_bytes(&all))
}

/// The last-used replay at or below which entries go so that at most
/// `keep` of those with `ages` stay (fewer on ties); `None` when no more
/// than `keep` are there.
fn trim_cut(mut ages: Vec<u64>, keep: usize) -> Option<u64> {
    let i = ages.len().checked_sub(keep + 1)?;
    Some(*ages.select_nth_unstable(i).1)
}

/// The guest page size [`TextureMemo::pages`] split at: the write watch's.
const TEXTURE_PAGE: u64 = 4096;

/// Pushes the indices of the pages of `m` that meet `ranges` to `dirty`.
fn dirty_pages(m: &TextureMemo, ranges: &[(u64, u64)], dirty: &mut Vec<u32>) {
    let met = (m.pages.iter().enumerate()).filter(|(_, p)| meets(ranges, p.0, p.1));
    dirty.extend(met.map(|(i, _)| i as u32));
}

/// Whether the pages `dirty` lists (sorted and deduplicated here) hold over
/// half the bytes of `m`'s pages: a suspect entry is then looked up whole.
fn dirty_over_half(m: &TextureMemo, dirty: &mut Vec<u32>) -> bool {
    dirty.sort_unstable();
    dirty.dedup();
    let len = |i: &u32| m.pages[*i as usize].1 - m.pages[*i as usize].0;
    let total: u64 = m.pages.iter().map(|p| p.1 - p.0).sum();
    dirty.iter().map(len).sum::<u64>() * 2 > total
}

/// Entries [`Drawer::texture_memo`] holds before it starts over.
const TEXTURE_MEMO_CAP: usize = 1 << 14;

/// Cached textures past this many bytes are evicted, least recently used
/// first. Host memory, not guest: modest for small GPUs and lavapipe.
const TEXTURE_CACHE_LIMIT: u64 = 512 << 20;

/// Cached textures past this many are dropped too: small ones each cost a
/// texture and view in the driver however few bytes they hold.
const TEXTURE_CACHE_COUNT: usize = 8192;

fn to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 * words.len());
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// A built `Consts` block prefix ([`consts_prefix`]), held by value: a heap
/// block per draw was a twentieth of the draw thread.
type ConstsBlock = [u32; CONSTS_PREFIX];

/// Registers of one stage's 256 float constants (4 each): the vertex
/// stage's, then the pixel stage's.
const FLOAT_STAGE_REGS: u32 = 1024;
const _: () = assert!(xenon_shader::PIXEL_FLOAT_CONST_BASE * 4 == FLOAT_STAGE_REGS);

/// A stage's float constants staged in the arena: the generation of its
/// registers, the mask of the constants staged, and the slice.
type StagedFloats = Option<((u64, [u64; 4]), (u64, u64))>;

/// The float constants of `stage` (0 vertex, 1 pixel) that `mask` names,
/// in ascending order, written to `out` (16 bytes each) as the bytes of a
/// stage's `fc` binding; those `set` names (constant, value bits) take its
/// value instead of the register's.
fn float_consts(
    r: &regs::RegisterFile,
    stage: u32,
    mask: &[u64; 4],
    set: &[(u32, [u32; 4])],
    out: &mut [u8],
) {
    let all = r.slice(
        regs::SHADER_CONSTANT_FLOAT + FLOAT_STAGE_REGS * stage,
        FLOAT_STAGE_REGS,
    );
    // The set bits only, not a test of all 256 per draw.
    let read = (0..4).flat_map(|w| {
        let mut m = mask[w];
        std::iter::from_fn(move || {
            let b = m.trailing_zeros() as usize;
            m &= m.wrapping_sub(1);
            (b < 64).then_some(64 * w + b)
        })
    });
    for (o, i) in out.chunks_exact_mut(16).zip(read) {
        match set.iter().find(|s| s.0 as usize == i) {
            Some((_, v)) => words_into(v, o),
            None => words_into(&all[4 * i..4 * i + 4], o),
        }
    }
}

/// `words` as little-endian bytes into `out`, which holds them all.
fn words_into(words: &[u32], out: &mut [u8]) {
    for (o, w) in out.chunks_exact_mut(4).zip(words) {
        o.copy_from_slice(&w.to_le_bytes());
    }
}

/// The registers a `Consts` block is built from (see [`consts`]).
const CONSTS_REGS: [std::ops::Range<u32>; 3] = [
    regs::SHADER_CONSTANT_FETCH..regs::SHADER_CONSTANT_FETCH + 192,
    regs::SHADER_CONSTANT_BOOL..regs::SHADER_CONSTANT_BOOL + 8 + 32,
    regs::VGT_INDX_OFFSET..regs::VGT_INDX_OFFSET + 1,
];

/// Whether writing `values` from register `base` changes a register of
/// `range`, which lies in the register file: a write of the words they
/// hold changes none. As the write's end saturates at `u32::MAX`, a write
/// wrapping past it is matched on its part up to there.
fn writes_change(
    r: &regs::RegisterFile,
    base: u32,
    values: &[u32],
    range: std::ops::Range<u32>,
) -> bool {
    let end = u64::from(base) + values.len() as u64;
    let lo = base.max(range.start);
    let hi = end.min(u64::from(range.end)) as u32;
    lo < hi && r.slice(lo, hi - lo) != &values[(lo - base) as usize..(hi - base) as usize]
}

/// Words of a `Consts` block's suffix: the window base, the index offset,
/// RB_ALPHA_REF (the alpha test reference, f32 bits), RB_COLORCONTROL's
/// alpha to mask offsets (see [`ALPHA_TO_MASK_OFFSETS_SHIFT`]) and the 96
/// rebase words.
const CONSTS_SUFFIX: usize = 4 + 96;

/// RB_COLORCONTROL's alpha to mask offsets (ALPHA_TO_MASK_OFFSET0..3, two
/// bits each) start at this bit.
const ALPHA_TO_MASK_OFFSETS_SHIFT: u32 = 24;

/// Bytes of a `Consts` block: its prefix (see [`consts_prefix`]) and suffix.
const CONSTS_BYTES: usize = 4 * CONSTS_PREFIX + 4 * CONSTS_SUFFIX;

/// Words of a `Consts` block's prefix: fetch, bool and loop constants.
const CONSTS_PREFIX: usize = 192 + 8 + 32;

/// The `Consts` uniform of the shader binding contract is this prefix, the
/// fetch, bool and loop constants, which only register writes change, then
/// [`consts_suffix`]. (The float constants are bound apart, a span for
/// each stage: see [`FLOAT_STAGE_REGS`].)
fn consts_prefix(r: &regs::RegisterFile) -> ConstsBlock {
    // Bool and loop constants are adjacent.
    const _: () = assert!(regs::SHADER_CONSTANT_BOOL + 8 == regs::SHADER_CONSTANT_LOOP);
    let mut b = [0; CONSTS_PREFIX];
    b[..192].copy_from_slice(r.slice(regs::SHADER_CONSTANT_FETCH, 192));
    b[192..].copy_from_slice(r.slice(regs::SHADER_CONSTANT_BOOL, 8 + 32));
    b
}

/// The rest of a `Consts` block, which each draw's window sets: the window
/// base, the index offset, the alpha test reference, the alpha to mask
/// offsets and the 96 vertex fetch constants' rebase words.
fn consts_suffix(
    r: &regs::RegisterFile,
    window_base: u32,
    rebase: &[i32; 96],
) -> [u32; CONSTS_SUFFIX] {
    let mut s = [0; CONSTS_SUFFIX];
    s[..4].copy_from_slice(&[
        window_base,
        r.get(regs::VGT_INDX_OFFSET),
        r.get(regs::RB_ALPHA_REF),
        r.get(regs::RB_COLORCONTROL) >> ALPHA_TO_MASK_OFFSETS_SHIFT,
    ]);
    for (o, &w) in s[4..].iter_mut().zip(rebase) {
        *o = w as u32;
    }
    s
}

/// Quads of part addresses in a draw record (see [`Group0::Record`]).
const RECORD_ADDRESS_QUADS: usize = 2;

/// Words of a draw record: the epilogue, then its parts' addresses (see
/// [`Group0::Record`]). The dynamic form binds the same slice as its
/// epilogue, which it reads alone.
const RECORD_WORDS: usize = state::EPILOGUE_WORDS + 4 * RECORD_ADDRESS_QUADS;

const _: () = assert!(state::EPILOGUE_WORDS == 4 * xenon_shader::RECORD_ADDRESS_QUAD as usize);

/// The draw record of epilogue `epi` and the parts staged at the arena
/// slices given, (offset, size) in bytes: words for the window and
/// indices, quads for the rest. Offsets fit: the record form's arena is
/// at most [`Drawer::arena_cap`] (the dynamic form reads none of them).
fn record_words(
    epi: &[u32; state::EPILOGUE_WORDS],
    window: (u64, u64),
    consts: (u64, u64),
    index: (u64, u64),
    floats: [(u64, u64); 2],
) -> [u32; RECORD_WORDS] {
    let quad_bytes = u64::from(QUAD_BYTES);
    let (word, quad) = (|o: u64| (o / 4) as u32, |o: u64| (o / quad_bytes) as u32);
    let mut r = [0; RECORD_WORDS];
    r[..epi.len()].copy_from_slice(epi);
    r[epi.len()..].copy_from_slice(&[
        word(window.0),
        word(window.1),
        quad(consts.0),
        word(index.0),
        quad(floats[0].0),
        quad(floats[1].0),
        0,
        0,
    ]);
    r
}

/// Bytes in a quad: the record form ([`Group0::Record`]) addresses parts in
/// quads, so every part must start on one.
const QUAD_BYTES: u32 = 16;

/// Alignment of each part staged in the arena: the device's dynamic offset
/// alignments, and at least a quad. A driver may report 4 for both offset
/// alignments, which the dynamic form accepts but the record form's quad
/// addresses cannot express.
fn arena_align(limits: &wgpu::Limits) -> u64 {
    u64::from(
        limits
            .min_uniform_buffer_offset_alignment
            .max(limits.min_storage_buffer_offset_alignment)
            .max(QUAD_BYTES),
    )
}

/// The form of group 0 a device's draws read ([`Group0`]): the record,
/// bound once a pass, on Vulkan when the limits allow its whole-arena
/// binding and flat record varying, unless `env` (`XENON_G0`) is
/// `dynamic`. Elsewhere (GL draws by first instance through emulation, not
/// tested) the per-draw dynamic offsets.
fn group0_mode(backend: wgpu::Backend, limits: &wgpu::Limits, env: Option<&str>) -> Group0 {
    // Location RECORD_LOCATION must fit beside 16 interpolators after
    // wgpu takes one variable off for a point list's point size, or for a
    // pixel shader's front_facing.
    let record = backend == wgpu::Backend::Vulkan
        && limits.max_inter_stage_shader_variables > xenon_shader::RECORD_LOCATION + 1
        && limits.max_storage_buffer_binding_size >= ARENA_MIN
        && env.map(str::trim) != Some("dynamic");
    if record {
        Group0::Record
    } else {
        Group0::Dynamic
    }
}

/// Adds the epilogue and the extra outputs to a translated vertex shader.
fn patch_vertex_wgsl(wgsl: &str, extra: u16, group0: Group0) -> Result<String, String> {
    const POS_FIELD: &str = "    @builtin(position) pos: vec4<f32>,\n";
    const POS_STORE: &str = "    out.pos = o_pos;\n";
    if !wgsl.contains(POS_FIELD) || !wgsl.contains(POS_STORE) {
        return Err("vertex shader output layout not recognised".into());
    }
    let mut fields = POS_FIELD.to_string();
    let mut stores = "    out.pos = xe_epilogue(o_pos);\n".to_string();
    for i in 0..16 {
        if extra & (1 << i) != 0 {
            fields.push_str(&format!("    @location({i}) o{i}: vec4<f32>,\n"));
            stores.push_str(&format!("    out.o{i} = o_interp[{i}];\n"));
        }
    }
    Ok(wgsl
        .replacen(POS_FIELD, &fields, 1)
        .replacen(POS_STORE, &stores, 1)
        + &state::epilogue_wgsl(group0))
}

/// Turns a vertex shader already patched by [`patch_vertex_wgsl`] into a
/// rectangle list shader. Host vertex `6r + k` belongs to rectangle `r`,
/// whose three guest indices are `xe_rect(3r..3r + 3)` (`@group(0)
/// @binding(3)`, or from the record's address in [`Group0::Record`]). Corners 0..2 are the guest vertices in their
/// order (the first triangle). The translated body runs for all three
/// guest vertices at every host vertex; the corner opposite the longest edge
/// (squared clip-space XY lengths, ties as Xenia's geometry shader) is the
/// right angle `a`, its successors are `b` and `c`, and the second triangle
/// is `(c, b, d)` with the fourth vertex `d = (b - a) + c` for the position
/// and every output (Xenia's strip `a b c d`, written as a list so both
/// triangles keep the first one's winding). Positions are combined after
/// the epilogue, in host clip space, as Xenia's geometry shader combines
/// its vertex shader's clip-space output.
///
/// The translated `vs_main` becomes `xe_vs_body`, which first resets every
/// module-scope private variable to its zero value, so each call starts
/// like a fresh invocation; but the record's addresses (`xe_rec`), which
/// the wrapper loads once.
fn rect_list_wgsl(vs: &str, outputs: u16, group0: Group0) -> Result<String, String> {
    let (entry, rect) = match group0 {
        Group0::Dynamic => (
            xenon_shader::DYNAMIC_VS_ENTRY,
            "@group(0) @binding(3) var<storage, read> xe_rect_indices: array<u32>;\n\n\
             fn xe_rect(i: u32) -> u32 {\n    return xe_rect_indices[i];\n}\n",
        ),
        Group0::Record => (
            xenon_shader::RECORD_VS_ENTRY,
            "fn xe_rect(i: u32) -> u32 {\n    return xe_words[xe_rec[0].w + i];\n}\n",
        ),
    };
    // The wrapper keeps the entry's signature and record load, with the
    // host's vertex index renamed: the body takes the guest's.
    const VERTEX_INDEX: &str = "@builtin(vertex_index) vertex_index";
    let wrapper = entry
        .strip_prefix("@vertex\n")
        .filter(|e| e.contains(VERTEX_INDEX) && vs.contains(entry))
        .ok_or("vertex shader entry point not recognised")?
        .replacen(VERTEX_INDEX, "@builtin(vertex_index) host_index", 1);
    let mut body = "fn xe_vs_body(vertex_index: u32) -> VsOut {\n".to_string();
    for line in vs.lines() {
        if let Some(decl) = line.strip_prefix("var<private> ") {
            let Some((name, ty)) = decl.strip_suffix(';').and_then(|d| d.split_once(": ")) else {
                return Err(format!("private variable not recognised: {line}"));
            };
            if ty.contains('=') {
                return Err(format!("initialised private variable: {line}"));
            }
            if name != "xe_rec" {
                body.push_str(&format!("    {name} = {ty}();\n"));
            }
        }
    }
    let mut fourth = "    o.pos = (b.pos - a.pos) + c.pos;\n".to_string();
    for i in (0..16).filter(|i| outputs & (1 << i) != 0) {
        fourth.push_str(&format!("    o.o{i} = (b.o{i} - a.o{i}) + c.o{i};\n"));
    }
    if group0 == Group0::Record {
        fourth.push_str("    o.xe_rec_at = a.xe_rec_at;\n");
    }
    Ok(vs.replacen(entry, &body, 1)
        + &format!(
            "
{rect}
fn xe_len2(v: vec2<f32>) -> f32 {{
    return v.x * v.x + v.y * v.y;
}}

@vertex
{wrapper}    let first = (host_index / 6u) * 3u;
    let corner = host_index % 6u;
    // Every host vertex runs the body for all three guest vertices, so the
    // shared diagonal's two corners are bit-identical in both triangles
    // (no crack from the compiler optimising two call sites differently).
    var v = array<VsOut, 3>(
        xe_vs_body(xe_rect(first)),
        xe_vs_body(xe_rect(first + 1u)),
        xe_vs_body(xe_rect(first + 2u)),
    );
    // Squared edge lengths: 12, 20, 01.
    let l12 = xe_len2(v[2].pos.xy - v[1].pos.xy);
    let l20 = xe_len2(v[0].pos.xy - v[2].pos.xy);
    let l01 = xe_len2(v[1].pos.xy - v[0].pos.xy);
    var s = 2u;
    if (l12 > l20 && l12 > l01) {{
        s = 0u;
    }} else if (l20 > l01) {{
        s = 1u;
    }}
    let a = v[s];
    let b = v[(s + 1u) % 3u];
    let c = v[(s + 2u) % 3u];
    if (corner < 3u) {{
        return v[corner];
    }}
    if (corner == 3u) {{
        return c;
    }}
    if (corner == 4u) {{
        return b;
    }}
    var o: VsOut;
{fourth}    return o;
}}
"
        ))
}

/// Scales colour `rt` of a translated pixel shader by 2^`bias`
/// (RB_COLOR_INFO's colour exponent bias, all four components, before the
/// EDRAM format clamp), clamps it to [0, rgb] / [0, alpha], and multiplies
/// it by `scale` (the host storage scale of the target format).
fn output_pixel_wgsl(
    ps: &str,
    rt: usize,
    bias: i8,
    rgb: f32,
    alpha: f32,
    scale: f32,
) -> Result<String, String> {
    let store = format!("    out.c{rt} = o_col[{rt}];\n");
    if !ps.contains(&store) {
        return Err(format!("pixel shader colour output {rt} not recognised"));
    }
    let c = if bias == 0 {
        format!("o_col[{rt}]")
    } else {
        format!("(o_col[{rt}] * {:?})", 2f32.powi(bias.into()))
    };
    // An infinite bound leaves the component as it is (blending a 7e3
    // target takes the source colour unclamped, as a float).
    let rgb = if rgb.is_finite() {
        format!("clamp({c}.xyz, vec3<f32>(0.0), vec3<f32>({rgb:?}))")
    } else {
        format!("{c}.xyz")
    };
    let a = if alpha.is_finite() {
        format!("clamp({c}.w, 0.0, {alpha:?})")
    } else {
        format!("{c}.w")
    };
    let scaled = if scale == 1.0 {
        String::new()
    } else {
        format!(" * {scale:?}")
    };
    Ok(ps.replacen(
        &store,
        &format!("    out.c{rt} = vec4<f32>({rgb}, {a}){scaled};\n"),
        1,
    ))
}

/// The [`alpha_extra`] bit that turns on alpha to mask.
const ALPHA_TO_MASK_EXTRA: u16 = 1 << 5;

/// The pixel module extra bits of RB_COLORCONTROL's alpha test and alpha to
/// mask, as Xenia applies them: only to a shader that writes oC0, on its
/// alpha before the exponent bias, and only in edram mode 4 (`color_on`),
/// even with every colour channel masked off. Bit 1: alpha test on, bits
/// 2..5: its `xenos::CompareFunction`; bit 5: alpha to mask. (Bit 0 is the
/// dropped depth export.)
fn alpha_extra(colorcontrol: u32, writes_c0: bool, color_on: bool) -> u16 {
    // Xenia runs no pixel shader in depth-only mode (5), so it never alpha
    // tests there (IsPixelShaderNeededWithRasterization): games leave the
    // test on for depth clears whose oC0 alpha is 0, and discarding those
    // left stale depth that hid later HUD draws (the phone).
    // shortcut: mode 5 still runs the pixel shader's kills and depth
    // export, which Xenia skips too; drop them if a mode 5 draw uses them.
    if !writes_c0 || !color_on {
        return 0;
    }
    let func = colorcontrol & 7;
    let test = colorcontrol & 8 != 0 && func != 7;
    let mask = colorcontrol & 0x10 != 0;
    (if test { 2 | (func as u16) << 2 } else { 0 }) | if mask { ALPHA_TO_MASK_EXTRA } else { 0 }
}

/// A translated pixel shader that discards the pixels failing the alpha
/// test and alpha to mask of `extra` (see [`alpha_extra`]), compared with
/// `xe_alpha_ref()`.
fn alpha_test_wgsl(ps: &str, extra: u16) -> Result<String, String> {
    const STORE: &str = "    out.c0 = o_col[0];
";
    if !ps.contains(STORE) {
        return Err("pixel shader colour output 0 not recognised".into());
    }
    if extra & ALPHA_TO_MASK_EXTRA != 0 && !ps.contains(PS_ENTRY) {
        return Err("pixel shader entry point not recognised".into());
    }
    let mut test = String::new();
    if extra & 2 != 0 {
        let pass = match (extra >> 2) & 7 {
            0 => "false",
            1 => "o_col[0].w < xe_alpha_ref()",
            2 => "o_col[0].w == xe_alpha_ref()",
            3 => "o_col[0].w <= xe_alpha_ref()",
            4 => "o_col[0].w > xe_alpha_ref()",
            5 => "o_col[0].w != xe_alpha_ref()",
            _ => "o_col[0].w >= xe_alpha_ref()",
        };
        test += &format!(
            "    if !({pass}) {{ discard; }}
"
        );
    }
    let mut ps = ps.to_string();
    if extra & ALPHA_TO_MASK_EXTRA != 0 {
        // As Xenia's single-sample alpha to mask: each pixel of a 2x2 quad
        // (Y the low bit of the index, X the high one) picks a 2-bit offset
        // from RB_COLORCONTROL bits 24..32 and covers from alpha
        // 1 - offset / 4, an ordered dither in place of the console's
        // MSAA coverage. Without the dither every cut-out edge (foliage,
        // hair, fences) is a hard step at one threshold.
        // shortcut: the single-sample thresholds also for 2x and 4x guest
        // surfaces, which the drawer draws single-sampled; use Xenia's
        // per-sample ones if the drawer gets host MSAA.
        // Above drawing scale 1 the quad is in host pixels, so each guest
        // pixel holds a whole quad and is partly covered: the smoother edge
        // a higher drawing scale is for.
        let pos = if ps.contains(FRAG_COORD_MEMBER) {
            "input.xe_frag_coord"
        } else {
            ps = ps.replacen(PS_ENTRY, &format!("{PS_ENTRY}{A2M_POS_PARAM}, "), 1);
            "xe_a2m_pos"
        };
        test += &format!(
            "    let xe_a2m_px = vec2<u32>({pos}.xy) & vec2<u32>(1u);
    let xe_a2m_offset = extractBits(xe_alpha_to_mask(), xe_a2m_px.x * 4u + xe_a2m_px.y * 2u, 2u);
    if !(o_col[0].w >= 1.0 - f32(xe_a2m_offset) * 0.25) {{ discard; }}
"
        );
    }
    Ok(ps.replacen(STORE, &(test + STORE), 1))
}

/// The translated pixel shader's entry point, up to its parameters.
const PS_ENTRY: &str = "fn ps_main(";

/// The pixel position input of a translated pixel shader with parameter
/// generation, which alpha to mask reads instead of adding its own.
const FRAG_COORD_MEMBER: &str = "@builtin(position) xe_frag_coord: vec4<f32>,";

/// The pixel position parameter alpha to mask adds to a pixel shader
/// without one (WGSL allows the trailing comma it leaves when the entry
/// point had no parameters).
const A2M_POS_PARAM: &str = "@builtin(position) xe_a2m_pos: vec4<f32>";

/// A translated pixel shader without its oDepth output, for a pass with no
/// depth target (wgpu refuses a `frag_depth` output there).
fn drop_depth_wgsl(ps: &str) -> Result<String, String> {
    if !ps.contains(DEPTH_MEMBER) || !ps.contains(DEPTH_STORE) {
        return Err("pixel shader depth output not recognised".into());
    }
    Ok(ps
        .replacen(DEPTH_MEMBER, "", 1)
        .replacen(DEPTH_STORE, "", 1))
}

/// The address mode of a `ClampMode`, and whether it is exact. `border`:
/// the device has `ADDRESS_MODE_CLAMP_TO_BORDER`.
fn sampler_address(clamp: u8, border: bool) -> (wgpu::AddressMode, bool) {
    use wgpu::AddressMode as A;
    match clamp {
        0 => (A::Repeat, true),
        1 => (A::MirrorRepeat, true),
        2 => (A::ClampToEdge, true),
        6 if border => (A::ClampToBorder, true),
        // Xenia draws the mirror-once modes (to edge, half-way, border) as
        // mirror clamp to edge, which wgpu lacks.
        // shortcut: edge clamp, right for coordinates >= 0 and wrong for
        // negative ones (the guest mirrors them); upgrade when a trace shows
        // negative coordinates on a mirror-once fetch, with abs() on the
        // coordinate from a per-slot bit the translated fetch reads.
        3 | 5 | 7 => (A::ClampToEdge, false),
        // Half-way clamp is edge clamp, as in Xenia; border without the
        // feature too.
        _ => (A::ClampToEdge, false),
    }
}

/// What a guest sampler is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SamplerKey {
    address: [wgpu::AddressMode; 3],
    mag: wgpu::FilterMode,
    min: wgpu::FilterMode,
    mip: wgpu::MipmapFilterMode,
    /// 1 is off.
    anisotropy: u16,
    /// Only with a `ClampToBorder` address mode.
    border: Option<wgpu::SamplerBorderColor>,
    /// The first mip level the fetch samples: the lowest LOD.
    min_level: u32,
    /// Base map mip filter: LODs up to `min_level` + 0.25 only.
    base_map: bool,
}

/// The sampler of `fetch` with a fetch instruction's mag, min, mip and
/// aniso filter `overrides` (3, 3, 3 and 7 keep the constant's), as Xenia's
/// GetSamplerParameters and UseSampler. `border`: the device has
/// `ADDRESS_MODE_CLAMP_TO_BORDER`.
fn sampler_key(
    fetch: &xenon_texture::TextureFetch,
    overrides: Option<[u8; 4]>,
    border: bool,
) -> SamplerKey {
    let [mag, min, mip, aniso] = overrides.unwrap_or([3, 3, 3, 7]);
    let pick = |o: u8, keep: u8, f: u8| if o == keep { f } else { o };
    let (mag, min) = (
        pick(mag, 3, fetch.mag_filter),
        pick(min, 3, fetch.min_filter),
    );
    let (mip, aniso) = (
        pick(mip, 3, fetch.mip_filter),
        pick(aniso, 7, fetch.aniso_filter),
    );
    let address = fetch.clamp.map(|c| sampler_address(c, border).0);
    // As Xenia, any anisotropy (1:1 too) makes every filter linear, which
    // wgpu also needs for anisotropy. Xenia: border colours other than
    // opaque white are transparent black (CrYCb ones are not done).
    let (mag_f, min_f, mip_linear) = if aniso != 0 {
        (1, 1, true)
    } else {
        (mag, min, mip == 1)
    };
    SamplerKey {
        address,
        mag: filter(mag_f),
        min: filter(min_f),
        mip: if mip_linear {
            wgpu::MipmapFilterMode::Linear
        } else {
            wgpu::MipmapFilterMode::Nearest
        },
        anisotropy: match aniso {
            0 => 1,
            a => 1 << (a.min(5) - 1),
        },
        border: address
            .contains(&wgpu::AddressMode::ClampToBorder)
            .then_some(if fetch.border_color == 1 {
                wgpu::SamplerBorderColor::OpaqueWhite
            } else {
                wgpu::SamplerBorderColor::TransparentBlack
            }),
        min_level: fetch.mip_range().0,
        base_map: mip == 2,
    }
}

/// The diagnostic overrides on a guest sampler. `force_linear` makes mag
/// and min linear even for point fetches (diagnosis only: it breaks lookup
/// and data textures). `force_aniso` (1 is off) is a floor: linear/linear
/// fetches with less anisotropy get that much, with linear mip filtering.
/// Titles often ask for 4:1 on world textures, so only a floor sharpens
/// them. It never touches point filters, base maps or more anisotropy than
/// it gives.
fn sampler_diagnostics(mut k: SamplerKey, force_aniso: u16, force_linear: bool) -> SamplerKey {
    if force_linear {
        (k.mag, k.min) = (wgpu::FilterMode::Linear, wgpu::FilterMode::Linear);
    }
    if k.anisotropy < force_aniso
        && k.mag == wgpu::FilterMode::Linear
        && k.min == wgpu::FilterMode::Linear
        && !k.base_map
    {
        k.anisotropy = force_aniso;
        k.mip = wgpu::MipmapFilterMode::Linear;
    }
    k
}

/// One pixel shader float constant the player's settings set: the shader's
/// hash (as the texture log prints it), the constant (0..=255) and its value.
pub type PsConstant = (u64, u32, [f32; 4]);

/// `XENON_PS_CONSTANTS` for `list`: `<hash>:c<n>=<x>,<y>,<z>,<w>` entries
/// joined by `;`, which [`Drawer::new`] reads back.
pub fn ps_constants_env(list: &[PsConstant]) -> String {
    let entry = |(ps, c, [x, y, z, w]): &PsConstant| format!("{ps:016x}:c{c}={x},{y},{z},{w}");
    list.iter().map(entry).collect::<Vec<_>>().join(";")
}

/// The constants `XENON_PS_CONSTANTS` sets; an entry that is not
/// [`ps_constants_env`]'s form warns and is left out.
fn ps_constants_from(v: Option<&str>) -> Vec<PsConstant> {
    let parse = |e: &str| -> Option<PsConstant> {
        let (ps, rest) = e.split_once(":c")?;
        let (c, value) = rest.split_once('=')?;
        let (ps, c) = (u64::from_str_radix(ps, 16).ok()?, c.parse().ok()?);
        let value: Vec<f32> = value
            .split(',')
            .map(|x| x.parse().ok())
            .collect::<Option<_>>()?;
        (c < FLOAT_STAGE_REGS / 4).then_some((ps, c, value.try_into().ok()?))
    };
    let entries = v.into_iter().flat_map(|v| v.split(';')).map(str::trim);
    (entries.filter(|e| !e.is_empty()))
        .filter_map(|e| {
            let p = parse(e);
            if p.is_none() {
                eprintln!("XENON_PS_CONSTANTS entry {e:?} is not <16 hex digits>:c<0..255>=x,y,z,w; left out");
            }
            p
        })
        .collect()
}

/// `XENON_ANISO`: 2, 4, 8 or 16; anything else warns and is off (1).
fn force_aniso_from(v: Option<&str>) -> u16 {
    match v.map(str::trim) {
        None => 1,
        Some(s @ ("2" | "4" | "8" | "16")) => s.parse().unwrap_or(1),
        Some(s) => {
            eprintln!("XENON_ANISO={s:?} is not 2, 4, 8 or 16; forced anisotropy off");
            1
        }
    }
}

fn filter(f: u8) -> wgpu::FilterMode {
    if f == 1 {
        wgpu::FilterMode::Linear
    } else {
        wgpu::FilterMode::Nearest
    }
}

impl Drawer {
    /// Opens a headless device: Vulkan or GL, preferring the discrete GPU
    /// (a desktop's integrated one would otherwise be picked first), first
    /// without and then with `force_fallback_adapter`.
    pub fn new() -> Result<Drawer, Error> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        // wgpu's release default, whatever the build: it turns Vulkan
        // validation on in builds with debug assertions, which costs
        // microseconds a draw where the layer is installed.
        // WGPU_VALIDATION=1 and WGPU_DEBUG=1 still do.
        desc.flags = wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL.with_env();
        // Requested only when used, so the device is made as it was before
        // timestamps: runs with them (and the flags above) unused on it
        // held about 0.6 GB more host memory outside the Rust heap.
        let timestamps = std::env::var_os("XENON_GPU_TIMESTAMPS").is_some_and(|v| v != "0");
        let flags = desc.flags;
        let instance = wgpu::Instance::new(desc);
        let options = |force_fallback_adapter| wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter,
            compatible_surface: None,
            apply_limit_buckets: false,
        };
        let adapter = block_on(instance.request_adapter(&options(false)))
            .or_else(|_| block_on(instance.request_adapter(&options(true))))
            .map_err(|_| Error::NoAdapter)?;
        let caps = adapter.get_downlevel_capabilities();
        if !caps.flags.contains(wgpu::DownlevelFlags::VERTEX_STORAGE) {
            return Err(Error::RequestDevice(
                "the adapter has no storage buffers in vertex shaders".into(),
            ));
        }
        let info = adapter.get_info();
        let limits = adapter.limits();
        // kD24FS8 keeps its stencil only where the host has a float depth
        // format with stencil.
        let float_stencil = adapter
            .features()
            .contains(wgpu::Features::DEPTH32FLOAT_STENCIL8);
        // k_16_16 and k_16_16_16_16 render into snorm16, which WebGPU
        // only renders into with these features and the adapter's say-so.
        let snorm16_features = wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
            | wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
        let snorm16_all = |ok: &dyn Fn(wgpu::TextureFormatFeatures) -> bool| {
            adapter.features().contains(snorm16_features)
                && [
                    wgpu::TextureFormat::Rg16Snorm,
                    wgpu::TextureFormat::Rgba16Snorm,
                ]
                .iter()
                .all(|&f| ok(adapter.get_texture_format_features(f)))
        };
        let snorm16 = snorm16_all(&|f| {
            f.allowed_usages
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        });
        let snorm16_blend = snorm16
            && snorm16_all(&|f| f.flags.contains(wgpu::TextureFormatFeatureFlags::BLENDABLE));
        let mut required_features = adapter.features()
            & (wgpu::Features::FLOAT32_FILTERABLE | wgpu::Features::TEXTURE_COMPRESSION_BC);
        required_features.set(wgpu::Features::DEPTH32FLOAT_STENCIL8, float_stencil);
        required_features.set(snorm16_features, snorm16);
        required_features |= adapter.features()
            & (wgpu::Features::PIPELINE_CACHE | wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER);
        if timestamps {
            required_features |= adapter.features() & wgpu::Features::TIMESTAMP_QUERY;
        }
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("xenon-draw"),
            required_limits: limits.clone(),
            required_features,
            // 8-64 MB allocator blocks instead of 128-256 MB: with textures
            // evicted and uploaded all the time, big blocks fragment and stay
            // reserved (a 360 s run held 1,344 MB for 510 MB used).
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| Error::RequestDevice(e.to_string()))?;
        let uncaptured = Arc::new(Mutex::new(Vec::new()));
        let uncaptured_any = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sink, any) = (uncaptured.clone(), uncaptured_any.clone());
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
            if let Ok(mut v) = sink.lock() {
                v.push(e.to_string());
                any.store(true, std::sync::atomic::Ordering::Release);
            }
        }));
        let entry = |binding, visibility, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty,
            count: None,
        };
        // Compute too: memory export runs a vertex program as a compute
        // shader with the draw's group 0.
        let vf = wgpu::ShaderStages::VERTEX_FRAGMENT | wgpu::ShaderStages::COMPUTE;
        let vc = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::COMPUTE;
        // Arena slices are bound at dynamic offsets, so draws whose slices
        // have the same sizes share one bind group.
        let dynamic = |ty| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: true,
            min_binding_size: None,
        };
        let (dyn_storage, dyn_uniform) = (
            dynamic(wgpu::BufferBindingType::Storage { read_only: true }),
            dynamic(wgpu::BufferBindingType::Uniform),
        );
        let group0_mode = group0_mode(
            info.backend,
            &limits,
            std::env::var("XENON_G0").ok().as_deref(),
        );
        let whole = wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let record_entries = [entry(0, vf, whole), entry(1, vf, whole)];
        let dynamic_entries = [
            entry(0, vf, dyn_storage),
            entry(1, vf, dyn_uniform),
            entry(2, wgpu::ShaderStages::VERTEX, dyn_uniform),
            entry(3, vc, dyn_storage),
            entry(xenon_shader::VERTEX_FLOAT_CONSTS_BINDING, vc, dyn_uniform),
            entry(
                xenon_shader::PIXEL_FLOAT_CONSTS_BINDING,
                wgpu::ShaderStages::FRAGMENT,
                dyn_uniform,
            ),
        ];
        let group0 = device.create_bind_group_layout(&match group0_mode {
            // Words and quads of the whole arena (see xenon_shader::Group0).
            Group0::Record => wgpu::BindGroupLayoutDescriptor {
                label: Some("draw arena words and quads"),
                entries: &record_entries,
            },
            Group0::Dynamic => wgpu::BindGroupLayoutDescriptor {
                label: Some(
                    "guest window, constants, epilogue, rectangle indices, float constants",
                ),
                entries: &dynamic_entries,
            },
        });
        // Clear values and resolve parameters are staged in the arena too.
        let clear_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("clear"),
            entries: &[entry(0, vf, dyn_uniform)],
        });
        // resolve.wgsl's main, depth_main and depth_stencil_main: the
        // source (colour, depth, depth and stencil), the kept resolve
        // buffer and the parameters.
        let resolve_layouts = {
            let cs = wgpu::ShaderStages::COMPUTE;
            let texture = |sample_type| wgpu::BindingType::Texture {
                sample_type,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            };
            let dest = entry(
                1,
                cs,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            );
            let color = entry(
                0,
                cs,
                texture(wgpu::TextureSampleType::Float { filterable: false }),
            );
            let depth = entry(3, cs, texture(wgpu::TextureSampleType::Depth));
            let stencil = entry(4, cs, texture(wgpu::TextureSampleType::Uint));
            let params = entry(2, cs, dyn_uniform);
            [
                vec![color, dest, params],
                vec![dest, params, depth],
                vec![dest, params, depth, stencil],
            ]
            .map(|entries| {
                let group = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("resolve"),
                    entries: &entries,
                });
                let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("resolve"),
                    bind_group_layouts: &[Some(&group)],
                    immediate_size: 0,
                });
                (group, layout)
            })
        };
        let clear_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("clear"),
            source: wgpu::ShaderSource::Wgsl(CLEAR_WGSL.into()),
        });
        let zero_sampler = device.create_sampler(&Default::default());
        // wgpu zero-initialises new textures, so nothing is written.
        let zero = |dimension, depth_or_array_layers| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("zero texture"),
                    size: wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&Default::default())
        };
        let zero_texture = zero(wgpu::TextureDimension::D2, 1);
        let zero_volume = zero(wgpu::TextureDimension::D3, 1);
        let zero_cube = zero(wgpu::TextureDimension::D2, 6);
        let submitter = Submitter::new(device.clone(), queue.clone());
        let mut d = Drawer {
            gpu_adapter: adapter.clone(),
            instance,
            device,
            queue,
            adapter: format!(
                "{} ({:?}, {:?}, driver {} {}){}{}",
                info.name,
                info.backend,
                info.device_type,
                info.driver,
                info.driver_info,
                if flags.contains(wgpu::InstanceFlags::VALIDATION) {
                    ", validation on"
                } else {
                    ""
                },
                if cfg!(debug_assertions) {
                    ", built with debug assertions"
                } else {
                    ""
                }
            ),
            timeout: DEFAULT_TIMEOUT,
            regs: RegisterFile::default(),
            vs: None,
            ps: None,
            recent_programs: Default::default(),
            translated: HashMap::default(),
            modules: HashMap::default(),
            pipelines: HashMap::default(),
            last_pipeline: None,
            pipeline_uses: 0,
            pipeline_cap: PIPELINE_CAP,
            pipeline_drops: 0,
            texture_layouts: HashMap::default(),
            group0,
            clear_layout,
            clear_module,
            clear_pipelines: HashMap::default(),
            targets: HashMap::default(),
            written: HashMap::default(),
            target_drops: 0,
            target_cap: TARGET_CAP,
            spare_targets: Spares::new(SPARE_TARGETS, SPARE_TARGET_BYTES),
            targets_made: 0,
            targets_reused: 0,
            clock: 0,
            transfer_module: None,
            transfer_pipelines: HashMap::default(),
            resolved_endian: HashMap::default(),
            texture_cache: HashMap::default(),
            texture_cache_bytes: 0,
            texture_latest: HashMap::default(),
            texture_evicted: HashSet::default(),
            replays: 0,
            texture_memo: Default::default(),
            texture_suspect: Default::default(),
            texture_scratch: Vec::new(),
            memo_near: Vec::new(),
            samplers: HashMap::default(),
            batch: None,
            texture_groups: HashMap::default(),
            texture_sets: HashMap::default(),
            texture_set_flags: HashMap::default(),
            texture_set_key: Vec::new(),
            last_texture_set: None,
            texture_memo_epoch: 0,
            texture_sets_stale: false,
            arena_groups: HashMap::default(),
            group0_mode,
            record_group: None,
            memexport: None,
            clear_group: None,
            target_views: HashMap::default(),
            staged: Vec::new(),
            arena: None,
            window_memo: BTreeMap::new(),
            window_memo_span: 0,
            index_memo: HashMap::default(),
            index_memo_bytes: 0,
            index_memo_span: (u64::MAX, 0),
            transfer_setups: HashMap::default(),
            staged_consts: None,
            arena_epoch: 1,
            float_gens: [0; 2],
            staged_floats: [None; 2],
            consts_gen: 0,
            part_draws: 0,
            consts_built: None,
            staged_base: 0,
            watching: false,
            submitter,
            submits_in_flight: std::env::var("XENON_SUBMITS_IN_FLIGHT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(SUBMITS_IN_FLIGHT),
            pre: None,
            resolve_pending: false,
            window_scratch: WindowScratch::default(),
            arena_align: arena_align(&limits),
            max_buffer: limits.max_buffer_size,
            zero_texture,
            zero_volume,
            zero_cube,
            zero_sampler,
            float32_filterable: required_features.contains(wgpu::Features::FLOAT32_FILTERABLE),
            clamp_to_border: required_features
                .contains(wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER),
            resolve_pipelines: [None, None, None],
            resolve_layouts,
            float_stencil,
            snorm16,
            snorm16_blend,
            half_luts: HashMap::default(),
            mirrors: Vec::new(),
            decode_pipelines: Default::default(),
            async_pipelines: false,
            superset_passes: std::env::var("XENON_SUPERSET_PASSES").as_deref() != Ok("0"),
            compiler: None,
            pipeline_errors: HashMap::default(),
            widened: HashSet::default(),
            skip_resolve_writeback: std::env::var("XENON_RESOLVE_WRITEBACK").as_deref() == Ok("skip"),
            late_writeback: std::env::var("XENON_RESOLVE_WRITEBACK").as_deref() == Ok("late"),
            late_front_buffer: std::env::var("XENON_LATE_FRAME").as_deref() == Ok("1"),
            late_front: None,
            front_spare: None,
            map_after: None,
            after_submit: None,
            front_rows: None,
            present: None,
            front_textures: Vec::new(),
            sharp_front: false,
            scaled_clock: 0,
            spare_scaled: Spares::new(SPARE_SCALED, SPARE_SCALED_BYTES),
            scaled_buffers: 0,
            limit_drops: [0; 2],
            kept_forgotten: 0,
            sharp_miss: String::new(),
            tiny_misses: 0,
            tiny_last: String::new(),
            sharp_frames: [0; 4],
            decode_in_batch: std::env::var("XENON_DECODE_IN_BATCH").as_deref() != Ok("0"),
            late: None,
            texture_cache_limit: TEXTURE_CACHE_LIMIT,
            texture_cache_count: TEXTURE_CACHE_COUNT,
            bc_textures: required_features.contains(wgpu::Features::TEXTURE_COMPRESSION_BC),
            gpu_texture_decode: std::env::var("XENON_GPU_TEXTURE_DECODE").as_deref() != Ok("0"),
            texture_log: std::env::var("XENON_TEXTURE_LOG")
                .ok()
                .and_then(|v| match v.trim() {
                    "all" => Some(None),
                    h => {
                        let hex = h.trim_start_matches("0x").trim_start_matches("0X");
                        let r = u64::from_str_radix(hex, 16).ok().map(Some);
                        if r.is_none() {
                            eprintln!("XENON_TEXTURE_LOG={v:?} is not `all` or a hex hash; texture log off");
                        }
                        r
                    }
                }),
            force_aniso: force_aniso_from(std::env::var("XENON_ANISO").ok().as_deref()),
            force_linear: std::env::var("XENON_FORCE_LINEAR").as_deref() == Ok("1") && {
                eprintln!("XENON_FORCE_LINEAR=1: every sampler linear (diagnostic only; breaks lookup textures)");
                true
            },
            ps_constants: ps_constants_from(std::env::var("XENON_PS_CONSTANTS").ok().as_deref()),
            timings: Timings::default(),
            gpu_clock: None,
            cache_key: required_features
                .contains(wgpu::Features::PIPELINE_CACHE)
                .then(|| wgpu::util::pipeline_cache_key(&info))
                .flatten(),
            disk_cache: None,
            manifest: None,
            uncaptured,
            uncaptured_any,
            max_dim: limits.max_texture_dimension_2d,
            max_storage: limits.max_storage_buffer_binding_size,
            scale: 1,
        };
        if timestamps {
            d.enable_gpu_timestamps();
        }
        if let Ok(v) = std::env::var("XENON_SCALE") {
            let s = v.trim().parse().unwrap_or(0);
            if d.set_scale(s) != s {
                eprintln!(
                    "XENON_SCALE={v:?} is not 1 to 4 or too large for this GPU (2048 x scale rows past its {} texels); drawing at 1",
                    d.max_dim
                );
            }
        }
        Ok(d)
    }

    /// Draws render targets at `s` host pixels per guest pixel on each
    /// axis (1 to 4; default from `XENON_SCALE`, else 1). Everything the
    /// guest or a caller can see stays at guest size: viewports, scissors
    /// and clears are scaled up, and every read of a target into guest
    /// memory or out of [`Drawer::read_render_target_raw`] takes each guest
    /// pixel from its host pixels ([`formats::decimate`]). A scale outside
    /// 1..=4, or one whose 2048 x `s` rows the device cannot hold, is
    /// refused and the scale stays as it was. Drops every render target,
    /// so set it before replaying. Returns the scale now in use.
    pub fn set_scale(&mut self, s: u32) -> u32 {
        if !(1..=4).contains(&s) || RENDER_TARGET_HEIGHT * s > self.max_dim || s == self.scale {
            return self.scale;
        }
        self.scale = s;
        let s2 = u64::from(s * s);
        self.target_cap = TARGET_CAP * s2;
        self.spare_targets = Spares::new(SPARE_TARGETS, SPARE_TARGET_BYTES * s2);
        self.targets.clear();
        self.written.clear();
        self.transfer_setups.clear();
        self.target_views.clear();
        for m in &mut self.mirrors {
            m.groups.clear();
            m.scaled.clear();
        }
        // A queued frame would come out at the old scale.
        self.late_front = None;
        // Pixel shaders that read the pixel position take the scale as a
        // pipeline constant. The memo goes too, settled first so a kept
        // entry's place in the eviction order counts the memo's draws.
        self.settle_last_pipeline();
        self.pipelines.retain(|k, _| k.ps_param_gen.is_none());
        self.scale
    }

    /// Host pixels per guest pixel of every render target (see
    /// [`Drawer::set_scale`]).
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Guest rows of every render target: [`RENDER_TARGET_HEIGHT`], fewer
    /// where the device cannot hold them at the scale.
    fn target_rows(&self) -> u32 {
        RENDER_TARGET_HEIGHT.min(self.max_dim / self.scale)
    }

    /// Times the batch's draw, clear and resolve passes on the GPU with
    /// timestamp queries, into [`Timings::gpu_passes`]. Each flush then
    /// waits for its batch, so frames run slower and `submit` no longer
    /// includes time queued behind the GPU. Returns false where the device
    /// has no timestamp queries, which [`Drawer::new`] requests only with
    /// `XENON_GPU_TIMESTAMPS=1` (and then turns this on).
    pub fn enable_gpu_timestamps(&mut self) -> bool {
        if !self
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
        {
            return false;
        }
        let size = 16 * GPU_CLOCK_PASSES;
        let buffer = |usage| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("gpu clock"),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        self.gpu_clock = Some(GpuClock {
            set: self.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("gpu clock"),
                ty: wgpu::QueryType::Timestamp,
                count: 2 * GPU_CLOCK_PASSES as u32,
            }),
            resolve: buffer(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC),
            read: buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST),
            kinds: Vec::new(),
            period: self.queue.get_timestamp_period(),
        });
        true
    }

    /// Keeps compiled pipelines in a file under `dir` (made if missing),
    /// loaded now (unless past [`PIPELINE_CACHE_MAX`]) and written when
    /// the drawer drops and on [`Drawer::save_pipeline_cache`] (an owner that never
    /// drops the drawer calls it now and then), so pipelines compiled in
    /// earlier runs are not compiled again. Returns the file, or `None`
    /// where the device has no pipeline cache (GL). A file from another
    /// driver version, or unreadable, is replaced once a pipeline is made. Pipelines made before this call are not in the cache.
    pub fn set_pipeline_cache_dir(
        &mut self,
        dir: &std::path::Path,
    ) -> std::io::Result<Option<std::path::PathBuf>> {
        let Some(name) = self.cache_name() else {
            return Ok(None);
        };
        std::fs::create_dir_all(dir)?;
        let path = dir.join(name);
        remove_save_leftovers(&path);
        let too_big = std::fs::metadata(&path).is_ok_and(|m| m.len() > PIPELINE_CACHE_MAX);
        let data = match std::fs::read(&path) {
            _ if too_big => None,
            Ok(d) => Some(d),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let create = |data: Option<&[u8]>| {
            let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
            // SAFETY: the data was written by `get_data` (from the file named
            // by this adapter's cache key); wgpu checks its header, version
            // and adapter and falls back to an empty cache for a stale one.
            let cache = unsafe {
                self.device
                    .create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                        label: Some("pipelines"),
                        data,
                        fallback: true,
                    })
            };
            block_on(scope.pop()).is_none().then_some(cache)
        };
        // wgpu refuses data for another adapter even with `fallback` (a
        // copied file): start empty then.
        let cache = create(data.as_deref())
            .or_else(|| create(None))
            .ok_or_else(|| std::io::Error::other("could not create a pipeline cache"))?;
        self.disk_cache = Some(DiskCache {
            cache,
            path: path.clone(),
            unsaved: 0,
            writing: None,
        });
        Ok(Some(path))
    }

    /// Writes the pipeline cache file, if there is one (see
    /// [`Drawer::set_pipeline_cache_dir`]) and pipelines were created since
    /// it was last written, so it is cheap to call often. The write runs on
    /// a thread of its own (the next save waits for it and returns its
    /// error), through a temporary file of its own so a crash, or another process saving to the same directory,
    /// leaves a whole file (the last one renamed wins).
    pub fn save_pipeline_cache(&mut self) -> std::io::Result<()> {
        let Some(c) = &mut self.disk_cache else {
            return Ok(());
        };
        // The previous save's write, finished long ago at the host's 5 s
        // pace; its error is this call's.
        let previous = c.writing.take().map_or(Ok(()), |w| {
            w.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("cache writer panicked")))
        });
        if let Some(m) = &mut self.manifest {
            // A failed write is written again, with its programs: their
            // names are noted, so no later note would write them.
            if let (Some(sent), true) = (m.writing.take(), previous.is_err()) {
                m.new_programs.extend(sent);
                m.unsaved = true;
            }
        }
        let manifest = self.manifest_save().and_then(|(used, drawn, lines)| {
            let m = self.manifest.as_mut()?;
            let programs = std::mem::take(&mut m.new_programs);
            m.writing = Some(programs.clone());
            let counts = (used, drawn);
            Some((m.file.clone(), m.shaders.clone(), counts, lines, programs))
        });
        let Some(c) = &mut self.disk_cache else {
            return previous;
        };
        if c.unsaved == 0 && manifest.is_none() {
            return previous;
        }
        let new_pipelines = c.unsaved > 0;
        c.unsaved = 0;
        let path = c.path.clone();
        let cache = c.cache.clone();
        // The data is tens of MB (get_data took 12-16 ms for 28 MB): read
        // and written off the draw thread so a save does not stall a frame.
        // A Vulkan pipeline cache is internally synchronised.
        c.writing = Some(std::thread::spawn(move || {
            // The cache first: a manifest that cannot be written (its folder
            // gone) does not keep the cache from being saved.
            let data = new_pipelines.then(|| cache.get_data()).flatten();
            let r = data.map_or(Ok(()), |data| replace_file(&path, &data));
            // shortcut: programs of keys the cap dropped stay in `shaders`.
            let m = manifest.map_or(Ok(()), |(file, shaders, counts, lines, programs)| {
                manifest::write(&file, &shaders, counts, &lines, &programs)
            });
            r.and(m)
        }));
        previous
    }

    /// Logs through `log` each GPU submission still unfinished after a
    /// second and each new longest one from 250 ms (see [`watch`]), from a
    /// thread of its own that asks the GPU which submissions it finished,
    /// and every kept submission when the device is lost. The thread ends
    /// with the drawer.
    pub fn watch_submits(&self, log: fn(&str)) {
        let ring = Arc::downgrade(&self.submitter.ring);
        let lost = ring.clone();
        let (flag, watch_lost) = (self.submitter.lost.clone(), self.submitter.lost.clone());
        self.device.set_device_lost_callback(move |reason, why| {
            flag.store(true, Ordering::Relaxed);
            log(&format!(
                "[draw] GPU device lost ({reason:?}) at {}: {why}",
                utc_now()
            ));
            let Some(ring) = lost.upgrade() else { return };
            let Ok(r) = ring.lock() else { return };
            for l in r.dump(Instant::now()) {
                log(&format!("[draw]   {l}"));
            }
        });
        let device = self.device.clone();
        let _ = std::thread::Builder::new()
            .name("xenon-draw watch".into())
            .spawn(move || {
                let mut before = Instant::now();
                while let Some(ring) = ring.upgrade() {
                    if watch_lost.load(Ordering::Relaxed) {
                        break;
                    }
                    let lines;
                    (lines, before) = stamp_finished(&device, &ring, before);
                    // Not held while logging or asleep: the drawer may drop.
                    drop(ring);
                    for l in lines {
                        log(&format!("[draw] {l}"));
                    }
                    std::thread::sleep(watch::EVERY);
                }
            });
    }

    /// Submissions so far, and how many of the last ones the GPU has not
    /// finished. For tests.
    #[doc(hidden)]
    pub fn submissions(&self) -> (u64, usize) {
        stamp_finished(&self.device, &self.submitter.ring, Instant::now());
        self.submitter.ring.lock().map_or((0, 0), |r| r.counts())
    }

    /// The file name of this adapter's and group 0 form's pipeline cache,
    /// when the device has one. The forms' shaders differ, and both differ
    /// from those of builds before the forms: one file each, so none fills
    /// another's up to PIPELINE_CACHE_MAX with pipelines it never loads.
    fn cache_name(&self) -> Option<String> {
        let key = self.cache_key.as_ref()?;
        Some(match self.group0_mode {
            Group0::Dynamic => format!("{key}-dynamic"),
            Group0::Record => format!("{key}-record"),
        })
    }

    /// Keeps a manifest of the pipelines the title asks for in `dir`, and
    /// makes those of earlier runs on the pipeline workers from the next
    /// replay on, so draws need not wait for them (with
    /// [`Drawer::async_pipelines`] only: a replay that makes its own
    /// pipelines waits for each anyway). Returns how many it will make, or
    /// None on a device without a pipeline cache (the manifest goes by its
    /// file name: keys hold this device's formats). Call after
    /// [`Drawer::set_pipeline_cache_dir`], so they go into that cache.
    pub fn set_manifest_dir(&mut self, dir: &std::path::Path) -> std::io::Result<Option<usize>> {
        let Some(name) = self.cache_name() else {
            return Ok(None);
        };
        let shaders = dir.join("shaders");
        std::fs::create_dir_all(&shaders)?;
        let file = dir.join(format!("{name}.jsonl"));
        remove_save_leftovers(&file);
        // Lossy: a damaged byte spoils its line only (lines that do not parse
        // are skipped), not the whole manifest for every later run.
        let text = match std::fs::read(&file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut programs: HashMap<String, Option<Program>> = HashMap::default();
        let mut program = |name: String| {
            let p = programs.entry(name).or_insert_with_key(|name| {
                manifest::read_program(&shaders, name).map(|words| Program {
                    hash: program_hash(&words),
                    words,
                })
            });
            p.clone()
        };
        let mut known = HashSet::default();
        let mut entries = Vec::new();
        let mut warm = std::collections::VecDeque::new();
        // Every key is warmed up in file order (the last run's first, then
        // older runs', so the pipelines of a place the last run did not
        // visit are ready when this one gets there), and at most half the
        // cap, so the pipelines a run needs that the file lacks fit before
        // eviction reaches warmed ones: warmed pipelines stay resident, at
        // about 1.6 MB each. A replay that makes its own pipelines warms
        // nothing up (it waits for each anyway) but still notes keys.
        // shortcut: a key that fails to compile, or that a translator change
        // made stale, is tried once a run until the file's cap trims it; drop
        // such keys in manifest_save if failures show up in play logs.
        let most = if self.async_pipelines {
            self.pipeline_cap / 2
        } else {
            0
        };
        let (last_drawn, lines) = manifest::lines(&text);
        for (used, l) in lines {
            let Some((mut key, vs, ps)) = manifest::parse::<PipelineKey>(l) else {
                continue;
            };
            let (Some(vs), Some(ps)) = (program(vs), program(ps)) else {
                continue;
            };
            // This build's program hashes, not the writer's.
            (key.vs, key.ps) = (vs.hash, ps.hash);
            if !known.insert(key.clone()) {
                continue;
            }
            entries.push((key.clone(), l.to_string(), used));
            if warm.len() < most {
                warm.push_back((key, vs, ps));
            }
        }
        let n = warm.len();
        let loaded: Vec<(bool, bool)> = entries.iter().map(|e| (false, e.2)).collect();
        self.manifest = Some(Manifest {
            file,
            // A damaged program's name stays out, so its next note writes it.
            programs: programs
                .into_iter()
                .filter_map(|(n, p)| p.map(|_| n))
                .collect(),
            shaders,
            known,
            entries,
            unsaved: false,
            last_drawn,
            // As this file stands: a run that draws nothing writes nothing.
            saved: manifest::uses(&loaded, last_drawn),
            new_programs: Vec::new(),
            writing: None,
            warm,
            warming: HashSet::default(),
        });
        Ok(Some(n))
    }

    /// Adds `key` to the manifest, with its programs, when it is new.
    fn note_pipeline(&mut self, key: &PipelineKey, vs: &Program, ps: &Program) {
        let Some(m) = &mut self.manifest else { return };
        if !m.known.insert(key.clone()) {
            return;
        }
        let [vs, ps] = [vs, ps].map(|p| {
            let name = manifest::program_name(&p.words);
            if m.programs.insert(name.clone()) {
                m.new_programs.push((name.clone(), p.words.clone()));
            }
            name
        });
        m.entries
            .push((key.clone(), manifest::line(key, &vs, &ps), false));
        m.unsaved = true;
    }

    /// The manifest's next file, when it changed since the last save: its
    /// header counts and lines ([`manifest::uses`], [`manifest::order`]).
    fn manifest_save(&mut self) -> Option<(usize, usize, Vec<String>)> {
        let m = self.manifest.as_mut()?;
        // A pipeline that a draw used has a use stamp; a warmed one keeps 0
        // until a draw uses it.
        let this_run = |k: &PipelineKey| self.pipelines.get(k).is_some_and(|p| p.1 != 0);
        let keys: Vec<(bool, bool)> = (m.entries.iter())
            .map(|(k, _, last)| (this_run(k), *last))
            .collect();
        let uses = manifest::uses(&keys, m.last_drawn);
        if !m.unsaved && uses == m.saved {
            return None;
        }
        m.unsaved = false;
        let lines = m.entries.iter().zip(&uses).map(|(e, u)| (e.1.as_str(), *u));
        let file = manifest::order(lines, self.pipeline_cap);
        m.saved = uses;
        Some(file)
    }

    /// Queues the manifest's next pipelines on the workers while some are
    /// idle: their translations first, then the pipeline once both are in.
    ///
    /// Why only on idle workers: the workers take jobs first in, first out,
    /// so a warm job queued ahead of a draw's compile would delay that draw.
    /// On an idle worker it starts at once, and a draw's compile waits at
    /// most for one job a worker already runs (one warm pipeline can add a
    /// translation more than there are idle workers).
    fn warm_up(&mut self) {
        if !self.async_pipelines || self.manifest.is_none() {
            return;
        }
        // Finished work counts as queued until it is taken in; this also
        // takes in the last warmed pipelines once nothing is left to warm.
        self.take_made();
        let Some(mut warm) = self.manifest.as_mut().map(|m| std::mem::take(&mut m.warm)) else {
            return;
        };
        for _ in 0..warm.len() {
            let c = self.compiler();
            if c.queued() >= c.workers {
                break;
            }
            let Some((key, vs, ps)) = warm.pop_front() else {
                break;
            };
            if !self.warm_one(&key, &vs, &ps) {
                warm.push_back((key, vs, ps));
            }
        }
        if let Some(m) = &mut self.manifest {
            m.warm = warm;
        }
    }

    /// Moves one manifest pipeline on; true once it is made, queued, failed
    /// or stale (another translator's key: drawing never asks for it).
    fn warm_one(&mut self, key: &PipelineKey, vs: &Program, ps: &Program) -> bool {
        if self.pipelines.contains_key(key) || self.pipeline_errors.contains_key(key) {
            return true;
        }
        let (Ok(vs_t), Ok(ps_t)) = (
            self.translate(vs, ShaderStage::Vertex, None),
            self.translate(ps, ShaderStage::Pixel, key.ps_param_gen),
        ) else {
            return true;
        };
        let (Some(vs_t), Some(ps_t)) = (vs_t, ps_t) else {
            return false;
        };
        if !key_fits(key, &vs_t.info, &ps_t.info) {
            return true;
        }
        // Queued by a draw already: it arrives as that draw's, not warmed.
        // Translating may also have taken that draw's finished pipeline in.
        if self.pipelines.contains_key(key) || self.compiler().building.contains(key) {
            return true;
        }
        self.queue_pipeline(key.clone(), vs_t, ps_t);
        let queued = self.compiler().building.contains(key);
        if let (true, Some(m)) = (queued, &mut self.manifest) {
            m.warming.insert(key.clone());
        }
        queued
    }

    /// The pipeline cache, for pipeline descriptors.
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        self.disk_cache.as_ref().map(|c| &c.cache)
    }

    /// Marks that move when a draw takes a slow path: pipelines (any kind),
    /// EDRAM transfers, targets, shader translations and modules made. A
    /// sampled draw that moves them is left out of the sampled splits, as
    /// scaling a one-off compile by [`PART_SAMPLE`] would swamp them; that
    /// time is exact in `pipeline` and the phase totals.
    fn slow_work(&self) -> (Duration, u32, u64, usize, usize) {
        (
            self.timings.pipeline,
            self.timings.transfers,
            self.targets_made,
            self.translated.len(),
            self.modules.len(),
        )
    }

    /// Counts a pipeline created since `t0` for the next
    /// [`Drawer::save_pipeline_cache`] (not saved here: mid-replay).
    fn pipeline_made(&mut self, t0: Instant) {
        self.timings.pipeline += t0.elapsed();
        if let Some(c) = &mut self.disk_cache {
            c.unsaved += 1;
        }
    }

    /// The drawer's register file (the state after the commands replayed).
    pub fn registers(&self) -> &RegisterFile {
        &self.regs
    }

    /// Whether depth, 16-bit unorm and 32-bit float textures upload as
    /// `Rgba32Float` (full precision) rather than `Rgba16Float`.
    pub fn float32_textures(&self) -> bool {
        self.float32_filterable
    }

    /// Uploads those textures as `Rgba16Float` from now on, as on a host
    /// without filterable 32-bit floats, so tests can reach that path on
    /// any adapter. Call it before the first replay: cached textures keep
    /// their format.
    #[doc(hidden)]
    pub fn disable_float32_textures(&mut self) {
        self.float32_filterable = false;
    }

    /// What the drawer holds, for the run log: cached textures, render
    /// targets (bytes estimated from their size and format), the draw upload
    /// arena and its host staging copy, pipeline counts (with the distinct
    /// vertex and pixel shader pairs of the draw pipelines and how many were
    /// dropped), shader module counts, the translated shaders with the
    /// bytes of their WGSL, and the texture sets kept.
    pub fn memory_line(&self) -> String {
        let rt: u64 = self.targets.values().map(texture_bytes).sum();
        let kept: u64 = self.mirrors.iter().map(|m| m.buf.size()).sum::<u64>()
            + self
                .mirrors
                .iter()
                .flat_map(|m| m.views.values())
                .map(|k| texture_bytes(&k.tex))
                .sum::<u64>();
        let pairs: HashSet<(u64, u64)> = self.pipelines.keys().map(|k| (k.vs, k.ps)).collect();
        let wgsl: Vec<usize> = self
            .translated
            .values()
            .flatten()
            .map(|t| t.wgsl.len())
            .collect();
        format!(
            "draw: textures {} MB in {}, targets {} MB in {}, {} dropped, {} made, {} reused, {} spare ({} MB), kept resolves {} MB in {}, arena {} MB, staged {} MB, pipelines {} ({} vs/ps pairs, {} widened, {} dropped), shaders {}, translated {} ({} KB WGSL), texture sets {}",
            self.texture_cache_bytes >> 20,
            self.texture_cache.len(),
            rt >> 20,
            self.targets.len(),
            self.target_drops,
            self.targets_made,
            self.targets_reused,
            self.spare_targets.items.len(),
            self.spare_targets.bytes >> 20,
            kept >> 20,
            self.mirrors.len(),
            self.arena.as_ref().map_or(0, |b| b.size()) >> 20,
            self.staged.capacity() >> 20,
            self.pipelines.len() + self.clear_pipelines.len(),
            pairs.len(),
            (self.pipelines.keys())
                .filter(|k| self.widened.contains(k))
                .count(),
            self.pipeline_drops,
            self.modules.len(),
            wgsl.len(),
            wgsl.iter().sum::<usize>().div_ceil(1024),
            self.texture_sets.len(),
        ) + &format!(
            ", tiny float textures not from a kept resolve {}{}",
            self.tiny_misses,
            if self.tiny_last.is_empty() {
                String::new()
            } else {
                format!(" (last: {})", self.tiny_last)
            }
        ) + &self.sharp_line()
            + &self.wgpu_line()
    }

    /// At a scale above 1: the scaled copies kept, and how the swaps so far
    /// were shown under [`Drawer::sharp_front`].
    fn sharp_line(&self) -> String {
        if self.scale == 1 {
            return String::new();
        }
        let copies: Vec<u64> = (self.mirrors.iter())
            .flat_map(|m| &m.scaled)
            .map(|c| c.buf.size())
            .collect();
        let [hit, not_kept, written, no_copy] = self.sharp_frames;
        let [limits, limit_dropped] = self.limit_drops;
        format!(
            ", scaled resolves {} MB in {} ({} buffers made), frames {hit} scaled, at guest size {not_kept} not kept, {written} written by the CPU, {no_copy} no scaled copy, kept textures forgotten after their kept resolve went {}, kept resolves dropped at the limit {limit_dropped} in {limits} times",
            copies.iter().sum::<u64>() >> 20,
            copies.len(),
            self.scaled_buffers,
            self.kept_forgotten,
        ) + &if self.sharp_miss.is_empty() {
            String::new()
        } else {
            format!(" (last without one: {})", self.sharp_miss)
        }
    }

    /// What wgpu itself holds: live objects (a count that keeps rising is a
    /// leak) and the GPU allocator's reserved against allocated bytes (a gap
    /// that keeps widening is memory kept after frees).
    fn wgpu_line(&self) -> String {
        let h = self.device.get_internal_counters().hal;
        let alloc = self.device.generate_allocator_report().map_or_else(
            || "no allocator report".to_string(),
            |r| {
                format!(
                    "GPU memory {} MB used of {} MB reserved in {} blocks",
                    r.total_allocated_bytes >> 20,
                    r.total_reserved_bytes >> 20,
                    r.blocks.len()
                )
            },
        );
        format!(
            "; wgpu live: textures {} MB, buffers {} ({} MB), views {}, bind groups {}, pipelines {}, shaders {}; {alloc}",
            // hal's texture count misses some textures on Vulkan; its bytes do not.
            h.texture_memory.read() >> 20,
            h.buffers.read(),
            h.buffer_memory.read() >> 20,
            h.texture_views.read(),
            h.bind_groups.read(),
            h.render_pipelines.read() + h.compute_pipelines.read(),
            h.shader_modules.read(),
        )
    }

    /// What wgpu itself holds, beside what [`Drawer::memory_line`] counts:
    /// bytes in live allocations (where the backend reports them) and live
    /// textures, texture views, bind groups and buffers. For tests.
    #[doc(hidden)]
    pub fn gpu_live(&self) -> (Option<u64>, [usize; 4]) {
        let bytes = self
            .device
            .generate_allocator_report()
            .map(|r| r.total_allocated_bytes);
        let hub = self.instance.generate_report().map(|r| r.hub);
        let n = hub.map_or([0; 4], |h| {
            [h.textures, h.texture_views, h.bind_groups, h.buffers].map(|r| r.num_kept_from_user)
        });
        (bytes, n)
    }

    /// Sets how many draw pipelines are kept (least recently used ones
    /// past it are dropped, with the shaders only they used). For tests.
    #[doc(hidden)]
    pub fn set_pipeline_cap(&mut self, pipelines: usize) {
        self.pipeline_cap = pipelines;
        self.drop_pipelines();
    }

    /// The host format and texels of each level (none for levels left as
    /// zeros) that the guest path uploads for fetch constant `constant`
    /// from its guest bytes `bytes` (the base's when it reads the base,
    /// then each mip level's) for a 2D fetch, read back from the GPU (layer
    /// 0 of a 3D texture), with 32-bit float
    /// textures filterable or not (`float32`); and whether the GPU decoded
    /// them ([`Drawer::gpu_texture_decode`]). For tests.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn decode_guest_texture(
        &mut self,
        constant: [u32; 6],
        bytes: &[u8],
        float32: bool,
    ) -> Result<(wgpu::TextureFormat, Vec<Option<Vec<u8>>>, bool), String> {
        let fetch = xenon_texture::TextureFetch::decode(constant);
        let base = reads_base(&fetch);
        let base_len = match base {
            true => xenon_texture::bytes_needed(&fetch).map_err(|e| e.to_string())?,
            false => 0,
        };
        // As Drawer::texture_from splits them.
        let mut mips = Vec::new();
        let mut at = base_len;
        for m in xenon_texture::mip_fetches(&fetch) {
            let Some((a, b)) = level_range(&m) else { break };
            let len = (b - a) as usize;
            if bytes.len() < at + len {
                break;
            }
            mips.push((m, at, len));
            at += len;
        }
        let keep = std::mem::replace(&mut self.float32_filterable, float32);
        let shape = host_shape(&fetch, Slot::Plane);
        let decoded = self.decode_levels(&fetch, shape, bytes, base, base_len, &mips);
        self.float32_filterable = keep;
        let (host, levels, gpu) = decoded?;
        let tex = self.upload_levels(host, shape, bytes, &levels, wgpu::TextureUsages::COPY_SRC)?;
        let mut enc = (self.pre.take())
            .unwrap_or_else(|| self.device.create_command_encoder(&Default::default()));
        let (bw, bh) = host.block_dimensions();
        let block = host.block_copy_size(None).unwrap_or(4);
        let mut reads = Vec::new();
        for (level, (w, h, texels)) in levels.iter().enumerate() {
            if texels.is_none() {
                reads.push(None);
                continue;
            }
            let (row, rows) = (w.div_ceil(bw) * block, h.div_ceil(bh));
            let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("texture readback"),
                size: u64::from(padded) * u64::from(rows),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: level as u32,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded),
                        rows_per_image: Some(rows),
                    },
                },
                wgpu::Extent3d {
                    width: *w,
                    height: *h,
                    depth_or_array_layers: 1,
                },
            );
            reads.push(Some((buf, row, padded)));
        }
        let index = self.submit_now([enc.finish()]);
        self.check_uncaptured().map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for read in reads {
            out.push(match read {
                None => None,
                Some((buf, row, padded)) => {
                    let data = (self.map_read(&buf, index.clone())).map_err(|e| e.to_string())?;
                    let rows = data.chunks(padded as usize);
                    Some(rows.flat_map(|r| &r[..row as usize]).copied().collect())
                }
            });
        }
        Ok((host, out, gpu))
    }

    /// Drops the least recently used draw pipelines past the cap, and the
    /// shader modules and translations no kept pipeline uses.
    fn drop_pipelines(&mut self) {
        if self.pipelines.len() <= self.pipeline_cap {
            return;
        }
        self.settle_last_pipeline();
        while self.pipelines.len() > self.pipeline_cap {
            let Some(old) = self
                .pipelines
                .iter()
                .min_by_key(|(_, (_, used, _))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.pipelines.remove(&old);
            self.widened.remove(&old);
            self.pipeline_drops += 1;
            for m in module_keys(&old) {
                if self.pipelines.keys().any(|k| module_keys(k).contains(&m)) {
                    continue;
                }
                self.modules.remove(&m);
                let (hash, vertex, _, _, param_gen) = m;
                if !self
                    .modules
                    .keys()
                    .any(|n| (n.0, n.1, n.4) == (hash, vertex, param_gen))
                {
                    self.translated.remove(&(hash, vertex, param_gen));
                }
            }
        }
    }

    /// Keys of the render targets the drawer holds: every one created so
    /// far, less those dropped at the end of a replay (a newer target on
    /// the same EDRAM tiles holds their words, or targets were over their
    /// memory cap). Reading a dropped one gives [`Error::NoRenderTarget`].
    pub fn render_targets(&self) -> Vec<RenderTargetKey> {
        self.targets.keys().copied().collect()
    }

    /// Width and height of render target `key` in guest pixels (its host
    /// texture is [`Drawer::scale`] times that).
    pub fn render_target_size(&self, key: RenderTargetKey) -> Option<(u32, u32)> {
        let s = self.scale;
        self.targets
            .get(&key)
            .map(|t| (t.width() / s, t.height() / s))
    }

    /// Replays `commands` in order. Register writes, shader loads, draws,
    /// resolves, swaps and MEM_WRITE packets are executed; other commands
    /// (waits, events, interrupts, queries) are ignored.
    pub fn replay(
        &mut self,
        commands: &[Command],
        mem: &mut dyn GuestMemory,
    ) -> Result<Report, Error> {
        let mut report = Report::default();
        self.timings = Timings::default();
        let start = Instant::now();
        self.warm_up();
        let was_watching = self.watching;
        match mem.take_written() {
            Some(written) => {
                if self.texture_memo.len() >= TEXTURE_MEMO_CAP {
                    self.timings.memo_cap_hits += 1;
                    self.trim_texture_memo();
                }
                if self.texture_suspect.len() >= TEXTURE_MEMO_CAP {
                    self.texture_suspect.clear();
                }
                self.watching = true;
                if was_watching {
                    // Kept resolve blocks hashed against guest memory stay
                    // checked while nothing writes them: no hash again.
                    for m in &mut self.mirrors {
                        for (k, c) in m.checked.iter_mut().enumerate() {
                            *c &= m.hashes[k].is_some();
                        }
                    }
                }
                // One pass over the memos for all of them: a frame lists
                // thousands of written pages.
                let written = merge_ranges(written);
                self.forget_guest_in(&written);
                for &(lo, hi) in &written {
                    self.uncheck(lo, hi);
                }
            }
            None => {
                self.watching = false;
                self.texture_memo.clear();
                self.texture_suspect.clear();
                self.texture_memo_epoch += 1;
                self.texture_sets_stale = true;
                self.index_memo.clear();
                self.index_memo_bytes = 0;
                self.index_memo_span = (u64::MAX, 0);
                // Windows staged by a watched replay: anything may have
                // changed since.
                self.wrap();
            }
        }
        self.replays += 1;
        if !(was_watching && self.watching) {
            for m in &mut self.mirrors {
                m.checked.fill(false);
            }
        }
        let mut mem = Tracked {
            mem,
            written: Vec::new(),
        };
        self.timings.edges += start.elapsed();
        if let Some((before, w)) = self.late.take() {
            self.end_writeback(&mut mem, w, Some(before))?;
        }
        let done = self.replay_commands(commands, &mut mem, &mut report);
        // Submitted on an error too: the batch can hold resolve clears of
        // targets that outlive the failed replay, and the first error wins.
        let flushed = self.flush().map_err(|e| match e {
            Skip::Fatal(e) => e,
            Skip::Unsupported(why) => Error::Gpu(why),
        });
        let done = done.and(flushed);
        self.batch = None;
        self.pre = None;
        let t = Instant::now();
        let replay = self.replays;
        (self.texture_groups).retain(|_, &mut (_, used)| used + 1 >= replay);
        self.forget_dropped_kept();
        self.prune_texture_sets();
        // Its group may be one of those; it cannot bind in the next replay.
        self.last_texture_set = None;
        self.timings.edges += t.elapsed();
        if !self.watching || done.is_err() {
            self.wrap();
        }
        // Resolves done before an error still reach guest memory.
        let kept = self.finish_mirrors(&mut mem);
        done?;
        kept?;
        let t = Instant::now();
        self.drop_targets(&mut report);
        // Views, transfer setups and resolve groups hold their textures and
        // buffers: only those of kept targets and kept resolves stay, and
        // views and setups of spares, which come back as targets.
        let targets = &self.targets;
        let live = |tex: &wgpu::Texture| targets.values().any(|t| t == tex);
        let spares = &self.spare_targets.items;
        let target_or_spare =
            |tex: &wgpu::Texture| live(tex) || spares.iter().any(|(_, _, t)| t == tex);
        self.target_views.retain(|t, _| target_or_spare(t));
        (self.transfer_setups).retain(|k, _| target_or_spare(&k.src) && target_or_spare(&k.dst));
        for m in &mut self.mirrors {
            m.groups.retain(|(tex, _), _| live(tex));
        }
        // Again once this replay's draws queued their compiles: warm jobs
        // take the workers they left idle without waiting a replay.
        self.warm_up();
        self.timings.edges += t.elapsed();
        // Counts made where only the report is mutable (durations there
        // are zero).
        let mut t = std::mem::take(&mut self.timings);
        t += &report.timings;
        report.timings = t;
        Ok(report)
    }

    fn replay_commands(
        &mut self,
        commands: &[Command],
        tracked: &mut Tracked,
        report: &mut Report,
    ) -> Result<(), Error> {
        // Two clock reads per draw, resolve and swap, none for the commands
        // between them: a run of those is charged once, before the next
        // timed command (and at the end).
        let mut clock = PlainTimer::new(Tick::now);
        for c in commands {
            let mem = &mut *tracked;
            // Draws, resolves and swaps time their own phases; the rest,
            // and the upkeep below, count as `commands`.
            let own = matches!(
                c,
                Command::Draw(_) | Command::Resolve(_) | Command::Swap { .. }
            );
            if own {
                clock.charge(&mut self.timings.commands);
            }
            let done = match c {
                Command::WriteRegisters { base, values } => {
                    // Games write constants again with the words they hold:
                    // only a changed word makes draws stage them again. A
                    // generation nothing holds any more (the block built or
                    // floats staged are of an older one) needs no compare:
                    // draws rebuild from the registers anyway.
                    let regs = &self.regs;
                    let built = self.consts_built.as_ref().map(|(g, _)| *g);
                    if built == Some(self.consts_gen)
                        && (CONSTS_REGS.iter())
                            .any(|r| writes_change(regs, *base, values, r.clone()))
                    {
                        self.consts_gen += 1;
                    }
                    for (stage, written) in self.float_gens.iter_mut().enumerate() {
                        let lo = regs::SHADER_CONSTANT_FLOAT + FLOAT_STAGE_REGS * stage as u32;
                        let staged = self.staged_floats[stage].map(|((g, _), _)| g);
                        if staged == Some(*written)
                            && writes_change(regs, *base, values, lo..lo + FLOAT_STAGE_REGS)
                        {
                            *written += 1;
                        }
                    }
                    self.regs.set_many(*base, values);
                    Ok(())
                }
                Command::LoadShader {
                    stage,
                    start,
                    words,
                    ..
                } => {
                    if *start != 0 {
                        report.warn(format!(
                            "shader load at instruction offset {start} treated as 0"
                        ));
                    }
                    self.timings.shader_loads += 1;
                    let p = Some(recent_program(
                        &mut self.recent_programs[usize::from(*stage == ShaderStage::Pixel)],
                        words,
                    ));
                    match stage {
                        ShaderStage::Vertex => self.vs = p,
                        ShaderStage::Pixel => self.ps = p,
                    }
                    Ok(())
                }
                Command::Draw(d) => self.draw(d, mem, report).map(|drawn| {
                    report.draws += u32::from(drawn);
                }),
                Command::Resolve(r) => self.resolve(r, mem, report).map(|done| {
                    report.resolves += u32::from(done);
                }),
                Command::Swap {
                    signature_ok,
                    frontbuffer,
                    width,
                    height,
                } => {
                    if !signature_ok {
                        report.warn("swap packet without the SWAP signature");
                    }
                    let t = Instant::now();
                    let frame = self.front_buffer(*frontbuffer, *width, *height, mem);
                    self.timings.swap += t.elapsed();
                    match frame {
                        Ok(Ok(f)) => report.frames.push(f),
                        Ok(Err(e)) => report.warn(e),
                        Err(e) => return Err(e),
                    }
                    Ok(())
                }
                Command::MemWrite {
                    addr,
                    endian,
                    values,
                } => {
                    let a = u64::from(addr & PHYSICAL_MASK);
                    self.sync(mem, a, a + 4 * values.len() as u64)?;
                    for (i, &v) in values.iter().enumerate() {
                        let a = addr.wrapping_add(4 * i as u32);
                        if !mem.write_bytes(a, &endian.to_guest_bytes(v)) {
                            report.warn(format!("MEM_WRITE to unmapped 0x{a:08X}"));
                        }
                    }
                    Ok(())
                }
                _ => Ok(()),
            };
            if own {
                clock.restart();
            }
            // Per command, not per run: a MEM_WRITE's `sync` must not find a
            // kept copy an earlier write in the run made stale, and errors
            // stop the replay at the command they came after.
            // Merged first: a memory export writes one range per dword.
            for (lo, hi) in merge_ranges(std::mem::take(&mut tracked.written)) {
                self.forget_guest(lo, hi);
                // Any write but a resolve's makes a kept copy stale; the
                // writer wrote it back first (see `sync`).
                self.mirrors.retain(|m| {
                    debug_assert!(m.hi <= lo || hi <= m.lo || m.dirty.is_empty());
                    m.hi <= lo || hi <= m.lo
                });
            }
            match done {
                Ok(()) => {}
                Err(Skip::Unsupported(why)) => report.unsupported(why),
                Err(Skip::Fatal(e)) => return Err(e),
            }
            self.check_uncaptured()?;
        }
        clock.charge(&mut self.timings.commands);
        Ok(())
    }

    /// Drops the textures looked up this replay from guest bytes in
    /// `[lo, hi)`, which just changed.
    fn forget_guest(&mut self, lo: u64, hi: u64) {
        self.forget_guest_in(&[(lo, hi)]);
    }

    /// [`Self::forget_guest`] for every range of `ranges`, which
    /// [`merge_ranges`] made.
    fn forget_guest_in(&mut self, ranges: &[(u64, u64)]) {
        if ranges.is_empty() {
            return;
        }
        let mut near = std::mem::take(&mut self.memo_near);
        near.clear();
        self.texture_memo.meeting(ranges, &mut near);
        let mut gone = Vec::new();
        for c in &near {
            let m = &self.texture_memo[c];
            if !meets(ranges, m.span.0, m.span.1) {
                continue;
            }
            // Levels can lie far apart: a write between them changes none.
            if !m.levels.iter().any(|&(a, b)| meets(ranges, a, b)) {
                self.timings.gap_writes += 1;
                continue;
            }
            gone.push(*c);
        }
        near.clear();
        self.texture_suspect.meeting(ranges, &mut near);
        near.retain(|c| {
            let (m, dirty) = self.texture_suspect.get_mut(c).expect("indexed");
            if !meets(ranges, m.span.0, m.span.1) {
                return false;
            }
            dirty_pages(m, ranges, dirty);
            // Past half written the entry can never be restored: dropped
            // now, it no longer costs every later write.
            dirty_over_half(m, dirty)
        });
        for c in &near {
            self.texture_suspect.remove(c);
        }
        self.memo_near = near;
        for c in gone {
            // The sets that used those textures; the others stay bound.
            self.drop_texture_sets_of(&c);
            let m = self.texture_memo.remove(&c).expect("listed above");
            if m.key.is_some() && !m.pages.is_empty() {
                let mut dirty = Vec::new();
                dirty_pages(&m, ranges, &mut dirty);
                self.texture_suspect.insert(c, (m, dirty));
            }
        }
        // A few writes (a resolve's, a MEM_WRITE's) look up the windows
        // they can meet instead of visiting all of them each time.
        if ranges.len() < 16 {
            let span = self.window_memo_span;
            let mut met = Vec::new();
            for &(lo, hi) in ranges {
                met.extend(
                    (self.window_memo.range(lo.saturating_sub(span)..hi))
                        .filter(|&(_, &(b, _))| lo < b)
                        .map(|(&a, _)| a),
                );
            }
            for a in met {
                self.window_memo.remove(&a);
            }
        } else {
            for a in windows_met(&self.window_memo, ranges) {
                self.window_memo.remove(&a);
            }
        }
        if meets(ranges, self.index_memo_span.0, self.index_memo_span.1) {
            self.index_memo
                .retain(|_, &mut (a, b, _)| !meets(ranges, a, b));
        }
    }

    /// Marks the kept resolve blocks over `[lo, hi)` unchecked: guest
    /// memory there changed, so the next use hashes it again.
    fn uncheck(&mut self, lo: u64, hi: u64) {
        for m in self.mirrors.iter_mut().filter(|m| lo < m.hi && m.lo < hi) {
            let k0 = (lo.max(m.lo) - m.lo) / KEPT_BLOCK;
            let k1 = (hi.min(m.hi) - m.lo).div_ceil(KEPT_BLOCK);
            m.checked[k0 as usize..k1 as usize].fill(false);
        }
    }

    /// Hash of one [`KEPT_BLOCK`] of a kept resolve.
    fn block_hash(&mut self, bytes: &[u8]) -> u64 {
        self.timings.kept_hashed_bytes += bytes.len() as u64;
        hash_bytes(bytes)
    }

    /// Whether the blocks of kept resolve `i` over `[lo, hi)` still match
    /// guest memory, which the CPU may have written since the last replay.
    /// Only the blocks about to be used are checked, so a replay that uses
    /// one tile of a large buffer does not hash all of it. A mismatch drops
    /// it (in `skip_resolve_writeback` mode with its unwritten pixels, as
    /// the CPU wrote after them).
    fn verify(&mut self, i: usize, mem: &Tracked, lo: u64, hi: u64) -> bool {
        let ok = self.matches(i, mem, lo, hi);
        if !ok {
            self.mirrors.remove(i);
        }
        ok
    }

    /// [`Self::verify`] that loses no unwritten resolve pixels: on a
    /// mismatch it writes back the buffer's dirty ranges (which a texture
    /// read or a later resolve may not cover) and returns false without the
    /// drop, which the next check makes.
    fn verify_read(
        &mut self,
        i: usize,
        mem: &mut Tracked,
        lo: u64,
        hi: u64,
    ) -> Result<bool, Error> {
        let (m_lo, m_hi, dirty) = {
            let m = &self.mirrors[i];
            (m.lo, m.hi, !m.dirty.is_empty())
        };
        if !self.skip_resolve_writeback && dirty && !self.matches(i, mem, lo, hi) {
            self.sync(mem, m_lo, m_hi)?;
            return Ok(false);
        }
        Ok(self.verify(i, mem, lo, hi))
    }

    /// Whether the blocks of kept resolve `i` over `[lo, hi)` match guest
    /// memory, marking those that do checked; [`Self::verify`] without the
    /// drop.
    fn matches(&mut self, i: usize, mem: &Tracked, lo: u64, hi: u64) -> bool {
        let (m_lo, m_hi) = (self.mirrors[i].lo, self.mirrors[i].hi);
        let k0 = (lo.max(m_lo) - m_lo) / KEPT_BLOCK;
        let k1 = (hi.min(m_hi) - m_lo).div_ceil(KEPT_BLOCK);
        for k in k0 as usize..k1 as usize {
            if self.mirrors[i].checked[k] {
                continue;
            }
            let a = m_lo + k as u64 * KEPT_BLOCK;
            let b = (a + KEPT_BLOCK).min(m_hi);
            let now = mem
                .read_bytes(a as u32, (b - a) as usize)
                .map(|b| self.block_hash(&b));
            if now.is_none() || now != self.mirrors[i].hashes[k] {
                return false;
            }
            self.mirrors[i].checked[k] = true;
        }
        true
    }

    /// The kept resolve a draw copies its vertex data `[lo, hi)` from on
    /// the GPU instead of a write-back and its wait: one that holds all of
    /// it and has bytes there no write-back brought to guest memory yet,
    /// while its other bytes still match guest memory (else `None`: sync
    /// and read guest memory). A game drawing particles it simulated into
    /// a resolve each frame otherwise waits on the GPU every frame.
    fn kept_vertices(&mut self, mem: &Tracked, lo: u64, hi: u64) -> Option<usize> {
        let i = self.mirrors.iter().position(|m| {
            m.lo <= lo && hi <= m.hi && m.dirty.iter().any(|&(a, b)| a < hi && lo < b)
        })?;
        let align = wgpu::COPY_BUFFER_ALIGNMENT;
        let aligned =
            (lo - self.mirrors[i].lo).is_multiple_of(align) && (hi - lo).is_multiple_of(align);
        (aligned && self.matches(i, mem, lo, hi)).then_some(i)
    }

    /// Writes back to guest memory every kept resolve over `[lo, hi)` that
    /// has unwritten bytes, before the drawer reads or writes that range
    /// itself. One GPU wait for all of them.
    fn sync(&mut self, mem: &mut Tracked, lo: u64, hi: u64) -> Result<(), Error> {
        match self.start_writeback(mem, lo, hi)? {
            Some(w) => self.end_writeback(mem, w, None),
            None => Ok(()),
        }
    }

    /// Queues copies out of every kept resolve over `[lo, hi)` with
    /// unwritten bytes, for [`Drawer::end_writeback`].
    fn start_writeback(
        &mut self,
        mem: &mut Tracked,
        lo: u64,
        hi: u64,
    ) -> Result<Option<WriteBack>, Error> {
        let mut i = 0;
        let mut copies = Vec::new();
        let mut enc = None;
        while i < self.mirrors.len() {
            let m = &self.mirrors[i];
            if m.hi <= lo || hi <= m.lo || m.dirty.is_empty() {
                i += 1;
                continue;
            }
            // A failed check removed mirror i; the next one moved to i.
            let dirty = m.dirty.clone();
            if !dirty.iter().all(|&(a, b)| self.verify(i, mem, a, b)) {
                continue;
            }
            // Whole blocks come back, not only the dirty ranges: their
            // hashes must be of what the buffer holds, as guest memory may
            // have changed under it since it was made (a CPU write during
            // the replay), and then the next replay's check drops it.
            let m = &self.mirrors[i];
            let len = m.hi - m.lo;
            // Buffer offsets of the dirty blocks, merged.
            let mut spans: Vec<(u64, u64)> = Vec::new();
            for &(a, b) in &m.dirty {
                let s = (a - m.lo) / KEPT_BLOCK * KEPT_BLOCK;
                let e = ((b - m.lo).div_ceil(KEPT_BLOCK) * KEPT_BLOCK).min(len);
                match spans.last_mut() {
                    Some(l) if s <= l.1 => l.1 = l.1.max(e),
                    _ => spans.push((s, e)),
                }
            }
            let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("resolve write-back"),
                size: spans.iter().map(|(s, e)| e - s).sum(),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let enc =
                enc.get_or_insert_with(|| self.device.create_command_encoder(&Default::default()));
            let mut at = 0;
            for &(s, e) in &spans {
                enc.copy_buffer_to_buffer(&m.buf, s, &buf, at, e - s);
                at += e - s;
            }
            copies.push((m.lo, m.dirty.clone(), spans, buf));
            i += 1;
        }
        let Some(enc) = enc else {
            return Ok(None);
        };
        if self.resolve_pending {
            self.flush().map_err(|e| match e {
                Skip::Fatal(e) => e,
                Skip::Unsupported(why) => Error::Gpu(why),
            })?;
        }
        // No wait for idle first: the copies are queued after the work
        // that wrote the buffers, and the first map waits for them.
        self.timings.writebacks += 1;
        let index = self.submit_now([enc.finish()]);
        self.submitted(Site::Other);
        Ok(Some((index, copies)))
    }

    /// Hashes of guest memory under each copy's dirty ranges, to tell at
    /// a late write-back whether the CPU wrote there meanwhile.
    fn guest_hashes(&mut self, mem: &Tracked, w: &WriteBack) -> Vec<Vec<Option<u64>>> {
        w.1.iter()
            .map(|(_, dirty, _, _)| {
                dirty
                    .iter()
                    .map(|&(a, b)| {
                        mem.read_bytes(a as u32, (b - a) as usize)
                            .map(|b| self.block_hash(&b))
                    })
                    .collect()
            })
            .collect()
    }

    /// Waits for the copies of `w` and writes them to guest memory. With
    /// `before` (a late write-back: the guest hashes when it was queued),
    /// a copy whose ranges the CPU has written since is dropped with its
    /// kept resolve.
    fn end_writeback(
        &mut self,
        mem: &mut Tracked,
        w: WriteBack,
        before: Option<Vec<Vec<Option<u64>>>>,
    ) -> Result<(), Error> {
        let now = before.as_ref().map(|_| self.guest_hashes(mem, &w));
        let (index, copies) = w;
        let mut t = Tick::now();
        let mut first = true;
        for (k, (m_lo, dirty, spans, buf)) in copies.into_iter().enumerate() {
            if let (Some(before), Some(now)) = (&before, &now) {
                if before[k].iter().any(Option::is_none) || before[k] != now[k] {
                    self.mirrors.retain(|m| m.lo != m_lo);
                    continue;
                }
            }
            let data = self.map_read(&buf, index.clone())?;
            if std::mem::take(&mut first) {
                self.timings.gpu_wait += lap(&mut t);
            } else {
                self.timings.readback += lap(&mut t);
            }
            self.timings.readback_bytes += data.len() as u64;
            // Index in `data` of each span's first byte.
            let starts: Vec<u64> = spans
                .iter()
                .scan(0, |at, (s, e)| Some(std::mem::replace(at, *at + e - s)))
                .collect();
            let ok = dirty.iter().all(|&(a, b)| {
                let k = spans.partition_point(|&(_, e)| e <= a - m_lo);
                let from = (starts[k] + a - m_lo - spans[k].0) as usize;
                mem.write_back(a as u32, &data[from..from + (b - a) as usize])
            });
            let Some(i) = self.mirrors.iter().position(|m| m.lo == m_lo) else {
                continue;
            };
            self.mirrors[i].dirty.clear();
            if ok {
                for (&(s, e), &at) in spans.iter().zip(&starts) {
                    let span = &data[at as usize..(at + e - s) as usize];
                    for (j, block) in span.chunks(KEPT_BLOCK as usize).enumerate() {
                        let h = self.block_hash(block);
                        self.mirrors[i].hashes[(s / KEPT_BLOCK) as usize + j] = Some(h);
                    }
                }
            } else {
                // Readable when made, so not expected; the pixels are lost.
                self.mirrors.remove(i);
            }
            self.timings.resolve_cpu += lap(&mut t);
        }
        Ok(())
    }

    /// End of a replay: writes back every kept resolve (unless
    /// `skip_resolve_writeback`). A block left unhashed, made for a resolve
    /// that failed before writing to it, fails its next check: hashing
    /// guest memory now could miss a CPU write made after it was filled.
    /// With `late_writeback`, the copies are only queued, and the next
    /// replay writes them to guest memory when it starts.
    fn finish_mirrors(&mut self, mem: &mut Tracked) -> Result<(), Error> {
        if self.skip_resolve_writeback {
            return Ok(());
        }
        if self.late_writeback {
            self.late = self
                .start_writeback(mem, 0, u64::MAX)?
                .map(|w| (self.guest_hashes(mem, &w), w));
            return Ok(());
        }
        self.sync(mem, 0, u64::MAX)
    }

    /// Index of the kept resolve buffer holding `[lo, hi)`, which a resolve
    /// is about to write (`resolve`) or a texture to read, made from guest
    /// memory if there is none. Kept buffers it overlaps or touches are
    /// merged into it, so a texture over several resolves (tiles, one under
    /// the other) is in one buffer: on the GPU when they can be
    /// ([`Self::merge_on_gpu`]), else written back and made again from
    /// guest memory.
    fn mirror(
        &mut self,
        mem: &mut Tracked,
        lo: u64,
        hi: u64,
        resolve: bool,
    ) -> Result<Option<usize>, Error> {
        if let Some(i) = self.mirrors.iter().position(|m| m.lo <= lo && hi <= m.hi) {
            if self.verify_read(i, mem, lo, hi)? {
                return Ok(Some(i));
            }
        }
        let near = |m: &Mirror| m.lo <= hi && lo <= m.hi;
        let (mut a, mut b) = (lo, hi);
        for m in self.mirrors.iter().filter(|m| near(m)) {
            (a, b) = (a.min(m.lo), b.max(m.hi));
        }
        if b - a > self.max_storage {
            (a, b) = (lo, hi);
        }
        let total: u64 = self.mirrors.iter().map(|m| m.hi - m.lo).sum();
        // shortcut: past the limit every kept resolve is written back and
        // dropped, not the least recently used; track use if a capture
        // keeps more than 256 MB of resolve destinations.
        let all = total + (b - a) > MIRROR_LIMIT;
        if all {
            self.limit_drops[0] += 1;
            self.limit_drops[1] += self.mirrors.len() as u64;
        }
        // With write-back, the blocks the resolve covers are hashed when
        // it writes them back.
        let skip = self.skip_resolve_writeback;
        let covers = move |s: u64, e: u64| resolve && !skip && lo <= s && e <= hi;
        if !all {
            if let Some(i) = self.merge_on_gpu(mem, a, b, covers)? {
                return Ok(Some(i));
            }
        }
        let (sa, sb) = if all { (0, u64::MAX) } else { (a, b) };
        // Those touching [sa, sb) too.
        self.sync(mem, sa.saturating_sub(1), sb.saturating_add(1))?;
        // Written back, so the new buffer holds what they held, unless the
        // CPU wrote a clean one since: that only unchecked its blocks, and
        // the new buffer and hashes are made from guest memory as it is
        // now. So their scaled copies inside it go over only where guest
        // memory still matches; a failed check drops the kept resolve with
        // its copies, which the merge would drop anyway.
        if !all {
            let mut i = 0;
            while i < self.mirrors.len() {
                let m = &self.mirrors[i];
                let copies: Vec<(u64, u64)> = if m.hi < sa || sb < m.lo {
                    Vec::new()
                } else {
                    m.scaled.iter().map(|c| (c.lo, c.hi)).collect()
                };
                // A failed check removed mirror i; the next one moved to i.
                if copies.iter().all(|&(l, h)| self.verify(i, mem, l, h)) {
                    i += 1;
                }
            }
        }
        let mut scaled = Vec::new();
        self.mirrors.retain_mut(|m| {
            let keep = !all && (m.hi < sa || sb < m.lo);
            if !keep && !all {
                scaled.extend(m.scaled.drain(..).filter(|c| a <= c.lo && c.hi <= b));
            }
            keep
        });
        let Some(bytes) = mem.read_bytes(a as u32, (b - a) as usize) else {
            return Ok(None);
        };
        let covered: Vec<bool> = (0..(b - a).div_ceil(KEPT_BLOCK))
            .map(|k| {
                let s = a + k * KEPT_BLOCK;
                covers(s, (s + KEPT_BLOCK).min(b))
            })
            .collect();
        let hashes = bytes
            .chunks(KEPT_BLOCK as usize)
            .zip(&covered)
            .map(|(block, &c)| (!c).then(|| self.block_hash(block)))
            .collect();
        let checked = vec![true; covered.len()];
        let buf = self.buffer(
            "kept resolve",
            &bytes,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        self.mirrors.push(Mirror {
            lo: a,
            hi: b,
            buf,
            dirty: Vec::new(),
            hashes,
            checked,
            views: HashMap::default(),
            groups: HashMap::default(),
            decodes: HashMap::default(),
            scaled,
        });
        Ok(Some(self.mirrors.len() - 1))
    }

    /// [`Self::mirror`]'s merge into one kept buffer over `[a, b)` done on
    /// the GPU: the kept buffers inside it are copied into the new one,
    /// with their unwritten bytes, hashes and scaled copies, and only the
    /// bytes between them are read from guest memory, so there is no GPU
    /// wait, readback or hash of the whole range. `None` (nothing changed)
    /// when it cannot: a kept buffer reaches past `[a, b)`, no longer
    /// matches guest memory, or is not word aligned, or guest memory is
    /// not readable; then the caller writes back and merges from guest
    /// memory. `covers(s, e)`: the block `[s, e)` is hashed at write-back.
    fn merge_on_gpu(
        &mut self,
        mem: &mut Tracked,
        a: u64,
        b: u64,
        covers: impl Fn(u64, u64) -> bool,
    ) -> Result<Option<usize>, Error> {
        let parts: Vec<usize> = (0..self.mirrors.len())
            .filter(|&i| self.mirrors[i].lo < b && a < self.mirrors[i].hi)
            .collect();
        let word = |x: u64| x.is_multiple_of(4);
        if parts.is_empty() || !word(a) {
            return Ok(None);
        }
        for &i in &parts {
            let m = &self.mirrors[i];
            let (l, h) = (m.lo, m.hi);
            let aligned = word(l) && word(h) && m.dirty.iter().all(|&(x, y)| word(x) && word(y));
            // Copied as they are, so they must hold what guest memory
            // holds (or will, once written back); hashes only the blocks
            // not checked this replay.
            if l < a || b < h || !aligned || !self.matches(i, mem, l, h) {
                return Ok(None);
            }
        }
        // Each new block that is exactly a block of a kept buffer keeps its
        // bytes and hash; the others are made from guest memory now (their
        // unwritten bytes copied over after), as a hash of guest memory
        // must be of the bytes the buffer holds.
        let blocks = (b - a).div_ceil(KEPT_BLOCK) as usize;
        let mut from: Vec<Option<(usize, usize)>> = vec![None; blocks];
        for (p, &i) in parts.iter().enumerate() {
            let m = &self.mirrors[i];
            if !(m.lo - a).is_multiple_of(KEPT_BLOCK) {
                continue;
            }
            for j in 0..m.hashes.len() {
                let s = m.lo + j as u64 * KEPT_BLOCK;
                if (s + KEPT_BLOCK).min(m.hi) == (s + KEPT_BLOCK).min(b) {
                    from[((s - a) / KEPT_BLOCK) as usize] = Some((p, j));
                }
            }
        }
        let span = |k: usize| {
            let s = a + k as u64 * KEPT_BLOCK;
            (s, (s + KEPT_BLOCK).min(b))
        };
        // Runs of blocks made from guest memory, with their bytes.
        let mut guest: Vec<(u64, u64, Vec<u8>)> = Vec::new();
        let mut k = 0;
        while k < blocks {
            if from[k].is_some() {
                k += 1;
                continue;
            }
            let start = k;
            while k < blocks && from[k].is_none() {
                k += 1;
            }
            let (s, e) = (span(start).0, span(k - 1).1);
            let Some(bytes) = mem.read_bytes(s as u32, (e - s) as usize) else {
                return Ok(None);
            };
            guest.push((s, e, bytes));
        }
        // (part, source offset, destination offset, bytes) of each copy:
        // the runs of kept blocks, and the unwritten bytes in the blocks
        // made from guest memory.
        let mut copies: Vec<(usize, u64, u64, u64)> = Vec::new();
        for (k, f) in from.iter().enumerate() {
            let &Some((p, _)) = f else { continue };
            let (s, e) = span(k);
            let m_lo = self.mirrors[parts[p]].lo;
            match copies.last_mut() {
                Some(c) if c.0 == p && c.2 + c.3 == s - a => c.3 += e - s,
                _ => copies.push((p, s - m_lo, s - a, e - s)),
            }
        }
        for (p, &i) in parts.iter().enumerate() {
            let m = &self.mirrors[i];
            for &(x, y) in &m.dirty {
                for &(s, e, _) in &guest {
                    let (x, y) = (x.max(s), y.min(e));
                    if x < y {
                        copies.push((p, x - m.lo, x - a, y - x));
                    }
                }
            }
        }
        let mut hashes = vec![None; blocks];
        let mut checked = vec![true; blocks];
        for (k, f) in from.iter().enumerate() {
            if let &Some((p, j)) = f {
                let m = &self.mirrors[parts[p]];
                (hashes[k], checked[k]) = (m.hashes[j], m.checked[j]);
            }
        }
        let size = (b - a).max(4).next_multiple_of(4);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("kept resolve"),
            size,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        for (s, e, mut bytes) in guest {
            let k0 = ((s - a) / KEPT_BLOCK) as usize;
            for (k, block) in (k0..).zip(bytes.chunks(KEPT_BLOCK as usize)) {
                let (bs, be) = span(k);
                if !covers(bs, be) {
                    hashes[k] = Some(self.block_hash(block));
                }
            }
            bytes.resize((e - s).next_multiple_of(4) as usize, 0);
            // Staged writes land at the next submit, before the batch the
            // copies over them are in.
            self.queue.write_buffer(&buf, s - a, &bytes);
        }
        self.end_pass(PassEnd::Copy);
        let batch = Batch::of(&mut self.batch, &self.device);
        for &(p, src, dst, len) in &copies {
            let old = &self.mirrors[parts[p]].buf;
            batch.enc.copy_buffer_to_buffer(old, src, &buf, dst, len);
        }
        // The batch now writes a kept buffer: decodes from it go after.
        self.resolve_pending = true;
        let mut dirty: Vec<(u64, u64)> = Vec::new();
        let mut scaled = Vec::new();
        for &i in parts.iter().rev() {
            let m = self.mirrors.remove(i);
            dirty.extend(m.dirty);
            scaled.extend(m.scaled);
        }
        dirty.sort_unstable();
        // Apart and not touching, as a resolve keeps them.
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (x, y) in dirty {
            match merged.last_mut() {
                Some(l) if x <= l.1 => l.1 = l.1.max(y),
                _ => merged.push((x, y)),
            }
        }
        self.mirrors.push(Mirror {
            lo: a,
            hi: b,
            buf,
            dirty: merged,
            hashes,
            checked,
            views: HashMap::default(),
            groups: HashMap::default(),
            decodes: HashMap::default(),
            scaled,
        });
        Ok(Some(self.mirrors.len() - 1))
    }

    /// Counts one queue submission, made by `site`.
    fn submitted(&mut self, site: Site) {
        self.timings.submits += 1;
        self.timings.submits_by_site[site as usize] += 1;
    }

    /// Submits the recorded texture decodes and the batched draws, after
    /// writing the newly staged bytes to the arena. The windows and
    /// constants staged so far stay in the arena for later batches.
    fn flush(&mut self) -> Result<(), Skip> {
        // The arena upload counts as submit time too.
        let t = Instant::now();
        // A few batches in flight, so their staged copies stay few; the
        // drawer records on while the submit thread catches up. With one,
        // flushes close together waited on each other's submit.
        self.submitter.drain_to(self.submits_in_flight);
        let mut upload = None;
        if let (Some(arena), false) = (&self.arena, self.staged.is_empty()) {
            // The bytes go to the submit thread, which writes them to the
            // arena ahead of this batch and hands the buffer back: no copy
            // here, and `staged` keeps a reserve of the same size.
            let next = self.submitter.spare(self.staged.capacity());
            let bytes = std::mem::replace(&mut self.staged, next);
            self.staged_base += bytes.len() as u64;
            upload = Some((arena.clone(), self.staged_base - bytes.len() as u64, bytes));
        }
        self.timings.upload += t.elapsed();
        self.resolve_pending = false;
        self.end_pass(PassEnd::Flush);
        let (pre, batch) = (self.pre.take(), self.batch.take());
        if pre.is_none() && batch.is_none() && upload.is_none() {
            let e = t.elapsed();
            self.timings.submit += e;
            self.timings.queue += e;
            return self.take_submitted();
        }
        let site = if pre.is_some() && batch.is_none() {
            Site::Decode
        } else {
            Site::Other
        };
        // Decodes first: the draws sample what they write, and they read
        // kept resolves written by work submitted before.
        let clock = &self.gpu_clock;
        let encs = pre
            .into_iter()
            .chain(batch.map(|mut b| {
                if let Some(c) = clock.as_ref().filter(|c| !c.kinds.is_empty()) {
                    let n = c.kinds.len() as u64;
                    b.enc
                        .resolve_query_set(&c.set, 0..2 * n as u32, &c.resolve, 0);
                    b.enc
                        .copy_buffer_to_buffer(&c.resolve, 0, &c.read, 0, 16 * n);
                }
                b.enc
            }))
            .collect();
        self.submitter.send(
            upload,
            encs,
            self.map_after.take(),
            self.after_submit.take(),
        );
        self.submitted(site);
        // One reading for both, so `queue` never exceeds `submit`.
        let e = t.elapsed();
        self.timings.submit += e;
        self.timings.queue += e;
        if self.gpu_clock.as_ref().is_some_and(|c| !c.kinds.is_empty()) {
            self.submitter.drain();
            let index = self
                .submitter
                .state
                .lock()
                .expect("submit state")
                .last
                .clone();
            self.read_gpu_clock(index.expect("submitted"))?;
        }
        self.take_submitted()
    }

    /// Submits now, after the batches the submit thread holds.
    fn submit_now(
        &self,
        bufs: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> wgpu::SubmissionIndex {
        self.submitter.drain();
        self.queue.submit(bufs)
    }

    /// Adds the submit thread's time so far to the timings, and fails on
    /// the first validation error it met.
    fn take_submitted(&mut self) -> Result<(), Skip> {
        let (finish, busy, error) = self.submitter.take();
        self.timings.finish_thread += finish;
        self.timings.submit_thread += busy;
        match error {
            Some(e) => Err(Skip::Fatal(Error::Gpu(e))),
            None => Ok(()),
        }
    }

    /// Waits for the timestamps of the batch just submitted (`index`) and
    /// adds its passes' GPU time to the timings. The wait counts as GPU
    /// wait; it also stops submits from queueing up behind the GPU.
    fn read_gpu_clock(&mut self, index: wgpu::SubmissionIndex) -> Result<(), Skip> {
        let Some(kinds) = self
            .gpu_clock
            .as_mut()
            .filter(|c| !c.kinds.is_empty())
            .map(|c| std::mem::take(&mut c.kinds))
        else {
            return Ok(());
        };
        let t = Instant::now();
        let c = self.gpu_clock.as_ref().expect("clock");
        let data = self.map_read(&c.read, index).map_err(Skip::Fatal)?;
        let period = f64::from(c.period);
        for (i, &kind) in kinds.iter().enumerate() {
            let tick = |j: usize| u64::from_le_bytes(data[8 * j..][..8].try_into().unwrap());
            let ns = tick(2 * i + 1).saturating_sub(tick(2 * i)) as f64 * period;
            self.timings.gpu_passes[kind] += Duration::from_nanos(ns as u64);
        }
        self.timings.passes_timed += kinds.len() as u32;
        self.timings.gpu_wait += t.elapsed();
        Ok(())
    }

    /// Forgets what the arena holds, to stage from its start again: the
    /// staged windows and constants are no longer bound by later draws.
    /// Only after a flush, or once nothing will be submitted.
    fn wrap(&mut self) {
        // Index bytes staged before are overwritten from here.
        self.arena_epoch += 1;
        self.staged.clear();
        self.staged_base = 0;
        self.window_memo.clear();
        self.window_memo_span = 0;
        self.staged_consts = None;
        self.staged_floats = [None; 2];
    }

    /// Arena bytes a part of `len` bytes takes when [`Self::push`]ed: its
    /// size, then padding to the next part's alignment.
    fn staged_size(&self, len: u64) -> u64 {
        len.max(4)
            .next_multiple_of(4)
            .next_multiple_of(self.arena_align)
    }

    /// Makes room for `need` bytes of parts (see [`Self::staged_size`]) in
    /// the batch's staging area: submits the batch and wraps the arena
    /// first when it is full, and grows the arena when one draw does not
    /// fit. A grown arena is a new buffer: submitted draws keep the old one.
    fn reserve(&mut self, need: u64) -> Result<(), Skip> {
        let have = self.arena.as_ref().map_or(0, |b| b.size());
        if self.staged_base + self.staged.len() as u64 + need > have {
            self.flush()?;
            self.wrap();
            // A watched replay grows an arena made before it to keep windows.
            let cap = self.arena_cap();
            if need > have || (self.watching && have < ARENA_WATCHED.min(cap)) {
                if need > cap {
                    return unsupported(format!("{need} bytes of draw data"));
                }
                let min = if self.watching {
                    ARENA_WATCHED
                } else {
                    ARENA_MIN
                };
                let size = need.max(min).next_power_of_two().min(cap);
                // Flushed, so empty: the batch never stages more than the
                // arena holds, so it never grows past this (a Vec doubling
                // from an odd size would).
                self.staged = Vec::with_capacity(size.min(STAGED_RESERVE) as usize);
                self.arena_groups.clear();
                self.record_group = None;
                self.clear_group = None;
                self.mirrors.iter_mut().for_each(|m| m.groups.clear());
                self.arena = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("draw arena"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::UNIFORM
                        | wgpu::BufferUsages::INDEX
                        | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
        }
        Ok(())
    }

    /// The largest arena: in [`Group0::Record`] one storage binding views
    /// all of it, so it stays within that binding's limit (a power of two,
    /// as arenas are, so the quad view covers it whole).
    fn arena_cap(&self) -> u64 {
        match self.group0_mode {
            Group0::Dynamic => self.max_buffer,
            Group0::Record => 1 << self.max_buffer.min(self.max_storage).ilog2(),
        }
    }

    /// Appends a part of `len` bytes, which `fill` writes over zeros, to
    /// the staging area at an offset aligned for uniform and storage
    /// bindings, and returns its (offset, size) in the arena; `None`, with
    /// nothing appended, when `fill` fails. Only after [`Self::reserve`]
    /// made room for it.
    fn push(&mut self, len: usize, fill: impl FnOnce(&mut [u8]) -> bool) -> Option<(u64, u64)> {
        let off = self.staged.len();
        let size = (len as u64).max(4).next_multiple_of(4);
        self.staged.resize(off + size as usize, 0);
        if !fill(&mut self.staged[off..off + len]) {
            self.staged.truncate(off);
            return None;
        }
        let end = (off as u64 + size).next_multiple_of(self.arena_align);
        self.staged.resize(end as usize, 0);
        Some((self.staged_base + off as u64, size))
    }

    /// [`Self::push`] of `bytes`.
    fn push_bytes(&mut self, bytes: &[u8]) -> (u64, u64) {
        self.push(bytes.len(), |b| {
            b.copy_from_slice(bytes);
            true
        })
        .expect("bytes staged")
    }

    /// Stages `words` (a clear value or resolve parameters) for a uniform
    /// binding of the arena at a dynamic offset, and returns the offset.
    /// Submits the batch first when the arena is full, like a draw.
    fn stage_uniform(&mut self, words: &[u32]) -> Result<u32, Skip> {
        self.reserve(self.staged_size(4 * words.len() as u64))?;
        let (offset, _) = (self.push(4 * words.len(), |b| {
            words_into(words, b);
            true
        }))
        .expect("uniform staged");
        u32::try_from(offset)
            .map_err(|_| Skip::Unsupported("draw data past 4 GiB of the arena".into()))
    }

    /// Whether `need` bytes of parts can be staged without submitting the
    /// batch first.
    fn fits(&self, need: u64) -> bool {
        self.staged_base + self.staged.len() as u64 + need
            <= self.arena.as_ref().map_or(0, |b| b.size())
    }

    /// Ends the batch's open pass, counting `why` when one was open.
    fn end_pass(&mut self, why: PassEnd) {
        if let Some(pass) = self.batch.as_mut().and_then(|b| b.pass.take()) {
            drop(pass);
            self.timings.pass_ends[why as usize] += 1;
        }
    }

    /// The targets of the batch's open render pass.
    fn open_render_key(&self) -> Option<PassKey> {
        match self.batch.as_ref()?.pass.as_ref()? {
            OpenPass::Render(k, ..) => Some(*k),
            OpenPass::Compute(_) => None,
        }
    }

    /// Whether the batch's render pass is open on `key`'s targets.
    fn pass_open(&self, key: &PassKey) -> bool {
        self.open_render_key() == Some(*key)
    }

    /// The open render pass's targets and the pipeline that records `key`'s
    /// draw in it, when that pass covers the draw's targets `own` and more
    /// ([`covers`]) and that pipeline is made: it writes none of the
    /// pass's other colour targets and leaves its depth untested. Not made
    /// yet, it is queued on the workers (made here without
    /// [`Drawer::async_pipelines`]) and the draw goes on as before.
    fn superset_pass(
        &mut self,
        key: &PipelineKey,
        own: PassKey,
        vs_t: &Arc<Translated>,
        ps_t: &Arc<Translated>,
    ) -> Result<Option<(wgpu::RenderPipeline, PassKey)>, Skip> {
        let open = self.open_render_key();
        let Some(open) = open.filter(|o| self.superset_passes && *o != own && covers(o, &own))
        else {
            return Ok(None);
        };
        let mut wide = key.clone();
        for rt in 0..4 {
            if let (None, Some(k)) = (own.0[rt], open.0[rt]) {
                wide.color[rt] = Some((k.format.wgpu(), None, wgpu::ColorWrites::empty()));
            }
        }
        if let (None, Some(k)) = (own.1, open.1) {
            let format = self.host_format(k.format);
            wide.depth = Some((format, false, wgpu::CompareFunction::Always, None));
        }
        // Unlike the draw's own pipeline, a widened one that is missing or
        // failed is no reason to skip the draw: it keeps its own pass.
        match self.cached_pipeline(&wide) {
            Cached::Made(p, _) => return Ok(Some((p, open))),
            Cached::Failed(_) => return Ok(None),
            Cached::Missing => {}
        }
        self.widened.insert(wide.clone());
        if self.async_pipelines {
            self.queue_pipeline(wide, vs_t.clone(), ps_t.clone());
            return Ok(None);
        }
        match self.make_pipeline(wide.clone(), vs_t, ps_t) {
            Ok((p, _)) => Ok(Some((p, open))),
            Err(Skip::Unsupported(why)) => {
                // Not tried again.
                self.pipeline_failed(wide, why);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// `key`'s pipeline from the cache, stamped as used now, after taking
    /// in what the workers made; or why it could not be made.
    fn cached_pipeline(&mut self, key: &PipelineKey) -> Cached {
        // Looked up again only on a miss, after taking in the workers'
        // pipelines: a hit (almost every draw) hashes the key once.
        if let Some(c) = self.pipeline_hit(key) {
            return c;
        }
        if self.async_pipelines {
            self.take_made();
            if let Some(c) = self.pipeline_hit(key) {
                return c;
            }
        }
        match self.pipeline_errors.get(key) {
            Some(e) => Cached::Failed(e.clone()),
            None => Cached::Missing,
        }
    }

    /// A draw's own pipeline: [`Drawer::cached_pipeline`], or the last
    /// draw's when its key is the same (compared, not hashed: most draws
    /// follow one with the same state).
    fn own_pipeline(&mut self, key: &PipelineKey) -> Cached {
        if let Some(l) = self.last_pipeline.as_mut().filter(|l| l.key == *key) {
            l.used = self.pipeline_uses;
            return Cached::Made(l.pipeline.clone(), l.g1.clone());
        }
        let cached = self.cached_pipeline(key);
        if let Cached::Made(p, g1) = &cached {
            self.settle_last_pipeline();
            self.last_pipeline = Some(LastPipeline {
                key: key.clone(),
                pipeline: p.clone(),
                g1: g1.clone(),
                used: self.pipeline_uses,
                entry_used: self.pipeline_uses,
            });
        }
        cached
    }

    /// Takes the memo and copies its draws' stamp to its cache entry (they
    /// stamped only the memo), so the eviction order sees a run's last draw.
    fn settle_last_pipeline(&mut self) {
        let Some(l) = self.last_pipeline.take() else {
            return;
        };
        if l.used != l.entry_used {
            // Never back: a widened pass may have stamped the entry since.
            if let Some((_, used, _)) = self.pipelines.get_mut(&l.key) {
                *used = (*used).max(l.used);
            }
        }
    }

    /// `key`'s pipeline when the cache holds it, stamped as used now.
    fn pipeline_hit(&mut self, key: &PipelineKey) -> Option<Cached> {
        let (p, used, g1) = self.pipelines.get_mut(key)?;
        *used = self.pipeline_uses;
        Some(Cached::Made(p.clone(), g1.clone()))
    }

    /// Keeps why `key`'s pipeline could not be made, so it is not tried
    /// again; the record is cleared when it reaches [`PIPELINE_CAP`].
    fn pipeline_failed(&mut self, key: PipelineKey, why: String) {
        if self.pipeline_errors.len() >= PIPELINE_CAP {
            self.pipeline_errors.clear();
        }
        self.widened.remove(&key);
        self.pipeline_errors.insert(key, why);
    }

    /// Makes `key`'s draw pipeline here from its translated shaders and
    /// keeps it, with the texture bind group layout of its slots.
    fn make_pipeline(
        &mut self,
        key: PipelineKey,
        vs_t: &Translated,
        ps_t: &Translated,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), Skip> {
        let vs_mod = self.module(key.vs, true, key.vs_extra, key.vs_variant, None, vs_t)?;
        let ps_mod = self.module(
            key.ps,
            false,
            key.ps_extra,
            key.ps_variant,
            key.ps_param_gen,
            ps_t,
        )?;
        let (g1_layout, layout) = self.texture_layout(key.textures);
        let (scale, cache) = (self.scale, self.pipeline_cache());
        let t0 = Instant::now();
        let p = draw_pipeline(&self.device, &key, &layout, &vs_mod, &ps_mod, scale, cache)
            .map_err(Skip::Unsupported)?;
        self.pipeline_made(t0);
        let entry = (p.clone(), self.pipeline_uses, g1_layout.clone());
        self.pipelines.insert(key, entry);
        self.timings.pipelines_created += 1;
        self.drop_pipelines();
        Ok((p, g1_layout))
    }

    /// The batch's open compute pass, else one begun after ending the open
    /// render pass for `why`. Callers stage and make bind groups before
    /// this: staging may flush the batch, which ends the pass.
    fn compute_pass(&mut self, why: PassEnd) -> &mut wgpu::ComputePass<'static> {
        let open = self.batch.as_ref().and_then(|b| b.pass.as_ref());
        if !matches!(open, Some(OpenPass::Compute(_))) {
            self.end_pass(why);
            self.timings.compute_passes += 1;
            let timestamp_writes = GpuClock::compute(&mut self.gpu_clock, TIMED_DISPATCHES);
            let batch = Batch::of(&mut self.batch, &self.device);
            let pass = (batch.enc)
                .begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("batch dispatches"),
                    timestamp_writes,
                })
                .forget_lifetime();
            batch.pass = Some(OpenPass::Compute(pass));
        }
        match self.batch.as_mut().and_then(|b| b.pass.as_mut()) {
            Some(OpenPass::Compute(pass)) => pass,
            _ => unreachable!("compute pass begun above"),
        }
    }

    /// The textures of a draw's colour and depth targets, made current
    /// (see [`Self::target`]).
    #[allow(clippy::type_complexity)]
    fn targets_of(
        &mut self,
        (color, depth): PassKey,
        rows: u32,
        msaa: u32,
        report: &mut Report,
    ) -> Result<([Option<wgpu::Texture>; 4], Option<wgpu::Texture>), Skip> {
        let mut color_tex: [Option<wgpu::Texture>; 4] = Default::default();
        for rt in 0..4 {
            color_tex[rt] = color[rt]
                .map(|k| self.target(k, rows, msaa, report))
                .transpose()?;
        }
        let depth_tex = depth
            .map(|k| self.target(k, rows, msaa, report))
            .transpose()?;
        Ok((color_tex, depth_tex))
    }

    /// The batch's render pass, begun on `key`'s targets (and timed as a
    /// [`Timings::gpu_passes`] `kind` pass) unless the open pass already
    /// draws to them.
    fn pass(
        &mut self,
        key: PassKey,
        color: &[Option<wgpu::Texture>; 4],
        depth: Option<&wgpu::Texture>,
        kind: usize,
    ) -> (&mut wgpu::RenderPass<'static>, &mut Bound) {
        if !self.pass_open(&key) {
            self.end_pass(PassEnd::Key);
            let batch = Batch::of(&mut self.batch, &self.device);
            fn keep<V>() -> wgpu::Operations<V> {
                wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                }
            }
            // Kept per target texture: a view made per pass was a thirtieth
            // of the draw thread on busy frames.
            #[allow(clippy::mutable_key_type)]
            let views = &mut self.target_views;
            let mut view = |t: &wgpu::Texture| {
                (views.entry(t.clone()))
                    .or_insert_with(|| t.create_view(&Default::default()))
                    .clone()
            };
            let color_views = color.each_ref().map(|t| t.as_ref().map(&mut view));
            let depth_view = depth.map(|t| (t.format(), view(t)));
            self.timings.render_passes += 1;
            let timestamp_writes = GpuClock::render(&mut self.gpu_clock, kind);
            let pass = batch
                .enc
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("draw"),
                    timestamp_writes,
                    color_attachments: &color_views.each_ref().map(|v| {
                        v.as_ref().map(|view| wgpu::RenderPassColorAttachment {
                            view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: keep(),
                        })
                    }),
                    depth_stencil_attachment: depth_view.as_ref().map(|(format, view)| {
                        wgpu::RenderPassDepthStencilAttachment {
                            view,
                            depth_ops: Some(keep()),
                            stencil_ops: format.has_stencil_aspect().then(keep),
                        }
                    }),
                    ..Default::default()
                })
                .forget_lifetime();
            batch.pass = Some(OpenPass::Render(key, pass, Bound::default()));
        }
        match self.batch.as_mut().and_then(|b| b.pass.as_mut()) {
            Some(OpenPass::Render(_, pass, bound)) => (pass, bound),
            _ => unreachable!("render pass begun above"),
        }
    }

    fn check_uncaptured(&self) -> Result<(), Error> {
        use std::sync::atomic::Ordering;
        // A plain load first: this runs after every command, and a swap's
        // locked exchange each time was a fortieth of the draw thread.
        if !self.uncaptured_any.load(Ordering::Relaxed)
            || !self.uncaptured_any.swap(false, Ordering::Acquire)
        {
            return Ok(());
        }
        let mut v = self
            .uncaptured
            .lock()
            .map_err(|e| Error::Gpu(e.to_string()))?;
        if v.is_empty() {
            Ok(())
        } else {
            Err(Error::Gpu(std::mem::take(&mut *v).join("; ")))
        }
    }

    /// Reads `w` x `h` pixels at (`x`, `y`) of an 8_8_8_8 colour render
    /// target as RGBA8 rows. Other colour formats:
    /// [`Drawer::read_render_target_raw`].
    pub fn read_render_target(
        &self,
        key: RenderTargetKey,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, Error> {
        if key.format != TargetFormat::Rgba8 {
            return Err(Error::Unsupported(format!(
                "{:?} render target readback as RGBA8",
                key.format
            )));
        }
        self.read_render_target_raw(key, x, y, w, h)
    }

    /// Reads `w` x `h` pixels at (`x`, `y`) of a colour render target as
    /// host texels, rows top to bottom, little-endian: 4 bytes per pixel for
    /// `Rgba8` (R first) and `Rgb10a2` (one word, R in bits 0..10), 8 for
    /// `Float7e3` and `Rgba16Float` (four halves, R first); the other
    /// formats as their wgpu texels (`Float32` 4, `Rg16Fixed` and
    /// `Rg16Float` 4, `Rgba16Fixed` and `Rg32Float` 8, R first).
    /// Coordinates are guest pixels; at a [`Drawer::scale`] above 1 each
    /// is decimated from its host pixels ([`formats::decimate`]).
    pub fn read_render_target_raw(
        &self,
        key: RenderTargetKey,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, Error> {
        if key.format.is_depth() {
            return Err(Error::Unsupported("depth render target readback".into()));
        }
        let tex = self.targets.get(&key).ok_or(Error::NoRenderTarget(key))?;
        self.read_target(key.format, tex, x, y, w, h)
    }

    /// [`Self::read_texture`] of a render target texture of `format` in
    /// guest pixels, decimated from the host pixels at a scale above 1.
    fn read_target(
        &self,
        format: TargetFormat,
        tex: &wgpu::Texture,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, Error> {
        let s = self.scale;
        if s == 1 {
            return self.read_texture(tex, x, y, w, h);
        }
        let (gw, gh) = (tex.width() / s, tex.height() / s);
        if x.saturating_add(w) > gw || y.saturating_add(h) > gh {
            return Err(Error::Unsupported(format!(
                "readback {w}x{h} at ({x}, {y}) outside the {gw}x{gh} target"
            )));
        }
        let host = self.read_texture(tex, x * s, y * s, w * s, h * s)?;
        Ok(formats::decimate(format, &host, w, h, s))
    }

    /// Waits for all submitted GPU work, bounded by the drawer's timeout.
    fn wait_idle(&self) -> Result<(), Error> {
        self.submitter.drain();
        self.not_lost()?;
        match self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(self.timeout),
        }) {
            Ok(_) => Ok(()),
            Err(wgpu::PollError::Timeout) => Err(Error::Timeout),
            Err(e) => Err(Error::Gpu(e.to_string())),
        }
    }

    fn read_texture(
        &self,
        tex: &wgpu::Texture,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, Error> {
        if w == 0 || h == 0 {
            return Ok(Vec::new());
        }
        if x.saturating_add(w) > tex.width() || y.saturating_add(h) > tex.height() {
            return Err(Error::Unsupported(format!(
                "readback {w}x{h} at ({x}, {y}) outside the {}x{} target",
                tex.width(),
                tex.height()
            )));
        }
        let texel = tex.format().block_copy_size(None).unwrap_or(4);
        let row = w * texel;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(padded) * u64::from(h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let index = self.submit_now([enc.finish()]);
        let data = self.map_read(&buf, index)?;
        let mut out = Vec::with_capacity((row * h) as usize);
        for r in 0..h as usize {
            out.extend_from_slice(&data[r * padded as usize..][..row as usize]);
        }
        Ok(out)
    }

    /// Waits for submission `index` and copies out the mapped `buf`.
    fn map_read(&self, buf: &wgpu::Buffer, index: wgpu::SubmissionIndex) -> Result<Vec<u8>, Error> {
        self.submitter.drain();
        self.map_submitted(buf, index)
    }

    /// [`Drawer::map_read`] of a buffer that no batch still queued on the
    /// submit thread uses, so without waiting for those.
    fn map_submitted(
        &self,
        buf: &wgpu::Buffer,
        index: wgpu::SubmissionIndex,
    ) -> Result<Vec<u8>, Error> {
        let mapped = map_later(buf);
        self.read_mapped(buf, index, mapped)
    }

    /// Copies out `buf` once `mapped` (from [`map_later`]) reports it
    /// mapped. Another thread's poll may already have mapped it; if not,
    /// this thread polls for submission `index` itself.
    fn read_mapped(
        &self,
        buf: &wgpu::Buffer,
        index: wgpu::SubmissionIndex,
        mapped: Mapped,
    ) -> Result<Vec<u8>, Error> {
        let early = mapped.lock().map_err(|e| Error::Gpu(e.to_string()))?.take();
        match early {
            Some(r) => r.map_err(|e| Error::Gpu(e.to_string()))?,
            None => self.poll_mapped(index, &mapped)?,
        }
        let data = buf
            .slice(..)
            .get_mapped_range()
            .map_err(|e| Error::Gpu(e.to_string()))?;
        let out = data.to_vec();
        drop(data);
        buf.unmap();
        self.check_uncaptured()?;
        Ok(out)
    }

    /// An error once the device is lost: polling it then panics inside
    /// wgpu instead of returning one.
    fn not_lost(&self) -> Result<(), Error> {
        if self.submitter.lost.load(Ordering::Relaxed) {
            return Err(Error::Gpu("the GPU device was lost".into()));
        }
        Ok(())
    }

    /// Polls until `mapped` reports or the drawer's timeout passes.
    fn poll_mapped(&self, index: wgpu::SubmissionIndex, slot: &Mapped) -> Result<(), Error> {
        let deadline = Instant::now() + self.timeout;
        let mut poll = wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(self.timeout),
        };
        loop {
            self.not_lost()?;
            match self.device.poll(poll) {
                Ok(_) => {}
                Err(wgpu::PollError::Timeout) => return Err(Error::Timeout),
                Err(e) => return Err(Error::Gpu(e.to_string())),
            }
            match slot.lock().map_err(|e| Error::Gpu(e.to_string()))?.take() {
                Some(Ok(())) => break,
                Some(Err(e)) => return Err(Error::Gpu(e.to_string())),
                None if Instant::now() >= deadline => return Err(Error::Timeout),
                None => std::thread::sleep(Duration::from_millis(1)),
            }
            poll = wgpu::PollType::Poll;
        }
        Ok(())
    }

    /// The texture of render target `key`, drawn with `msaa` samples, made
    /// current first: when another target on the same EDRAM tiles was
    /// written after it, the newest one's pixels are transferred into it
    /// (the EDRAM holds one set of bytes for both). `rows` is how far down
    /// this use reaches, for the overlap report.
    fn target(
        &mut self,
        key: RenderTargetKey,
        rows: u32,
        msaa: u32,
        report: &mut Report,
    ) -> Result<wgpu::Texture, Skip> {
        let s = self.scale;
        if key.pitch == 0 || key.pitch > self.max_dim / s {
            return unsupported(format!("surface pitch {}", key.pitch));
        }
        if key.format.is_snorm16() && !self.snorm16 {
            return unsupported(format!(
                "{:?} render target: the host cannot render into 16-bit snorm",
                key.format
            ));
        }
        let tex = match self.targets.get(&key) {
            Some(t) => t.clone(),
            None => {
                let format = self.host_format(key.format);
                let (width, height) = (key.pitch * s, self.target_rows() * s);
                let spare = (format, width, height, 1, TARGET_USAGE);
                let tex = if let Some(t) = self.spare_targets.take(&spare) {
                    // A new target starts zeroed, as wgpu makes it.
                    self.clear_target(&t);
                    self.targets_reused += 1;
                    t
                } else {
                    self.targets_made += 1;
                    self.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("render target"),
                        size: wgpu::Extent3d {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: TARGET_USAGE,
                        view_formats: &[],
                    })
                };
                self.targets.insert(key, tex.clone());
                tex
            }
        };
        let own = self.written.get(&key).copied().unwrap_or_default();
        let range = edram_range(key, rows.max(own.rows), msaa);
        let mut newest: Option<(RenderTargetKey, Written)> = None;
        // Stamps come from `clock`, so a target stamped at the clock has no
        // newer one to find: the scan below would skip every entry. Most
        // draws go to the target drawn to last (4 ms a frame of scans).
        let others = if own.stamp < self.clock {
            self.written.len()
        } else {
            0
        };
        for (&k, &w) in self.written.iter().take(others) {
            if w.stamp <= own.stamp || k == key {
                continue;
            }
            let same_tiles = row_width(k, w.msaa) == row_width(key, msaa);
            if k.base_tiles == key.base_tiles && (k.pitch == key.pitch || same_tiles) {
                // shortcut: colour targets of different formats at one base
                // and pitch keep their own pixels, silently, but for resolve
                // clears (`shares_words`) and `transferable` pairs; transfer
                // others too if a capture reinterprets drawn colour in place.
                let with_depth = k.format.is_depth() || key.format.is_depth();
                if k.pitch == key.pitch && !with_depth && !transferable(k.format, key.format) {
                    continue;
                }
                // A transfer leaves both with one stamp: the one at the
                // same pitch holds the words without resampling.
                if newest.is_none_or(|(n, nw)| {
                    w.stamp > nw.stamp
                        || (w.stamp == nw.stamp && k.pitch == key.pitch && n.pitch != key.pitch)
                }) {
                    newest = Some((k, w));
                }
            } else {
                let other = edram_range(k, w.rows, w.msaa);
                // shortcut: partial overlaps (another base or pitch) are only
                // reported; transfer the overlapping tiles if a capture
                // needs them.
                if range.0 < other.1 && other.0 < range.1 {
                    report.warn(
                        "render target overlaps a newer one at another EDRAM base or pitch; not transferred",
                    );
                }
            }
        }
        if let Some((src, w)) = newest {
            let same_tiles = row_width(src, w.msaa) == row_width(key, msaa);
            if transferable(src.format, key.format) && same_tiles {
                // The rows of `key` whose first sample row is in `src`'s.
                let (src_down, dst_down) = (samples(w.msaa).1, samples(msaa).1);
                let rows = (w.rows * src_down)
                    .div_ceil(dst_down)
                    .min(self.target_rows());
                let t = Instant::now();
                self.transfer((src, w.msaa), (key, msaa), &tex, rows)?;
                self.timings.transfer += t.elapsed();
                // Both now hold the same words: the source's stamp, so
                // using the source again does not transfer them back.
                // A use of `key` too: its age moves up with the stamp.
                let own = self.written.entry(key).or_default();
                own.stamp = w.stamp;
                own.age = own.age.max(w.stamp);
                own.rows = own.rows.max(rows);
                own.msaa = msaa;
            } else {
                report.warn(format!(
                    "{:?} render target aliases a newer {:?} one at its EDRAM base; not transferred",
                    key.format, src.format
                ));
            }
        }
        Ok(tex)
    }

    /// Records a clear of every texel of `tex` to zero in the batch, as a
    /// new texture holds.
    fn clear_target(&mut self, tex: &wgpu::Texture) {
        let view = tex.create_view(&Default::default());
        let f = tex.format();
        let color_attachment = [Some(wgpu::RenderPassColorAttachment {
            view: &view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        })];
        self.end_pass(PassEnd::TargetClear);
        self.timings.clear_passes += 1;
        let batch = Batch::of(&mut self.batch, &self.device);
        let depth = f.is_depth_stencil_format();
        batch.enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear reused target"),
            color_attachments: if depth { &[] } else { &color_attachment },
            depth_stencil_attachment: depth.then(|| wgpu::RenderPassDepthStencilAttachment {
                view: &view,
                depth_ops: f.has_depth_aspect().then_some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: f.has_stencil_aspect().then_some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0),
                    store: wgpu::StoreOp::Store,
                }),
            }),
            ..Default::default()
        });
    }

    /// Drops the host textures of render targets that a newer target on
    /// the same EDRAM tiles, one their words transfer to, has written all
    /// the rows of, with no newer alias whose words do not transfer:
    /// their next use takes that target's words (or newer ones) as it
    /// would without the drop; their textures are kept as spares for new
    /// targets. Then frees the oldest spares past the cap on targets and
    /// spares together, and past it on targets alone drops the least
    /// recently written targets (by `Written::age`); one still holding
    /// the newest pixels of its tiles comes back cleared, as EDRAM garbage
    /// would, and is reported. Runs with no batch recorded.
    // shortcut: a dropped target used again at another MSAA mode (no
    // transfer then), or after a newer target that wrote fewer rows,
    // starts cleared where it kept its own stale pixels before; track
    // per-tile ownership if a capture needs those pixels.
    fn drop_targets(&mut self, report: &mut Report) {
        let rows_down = |w: Written| w.rows * samples(w.msaa).1;
        let dead: Vec<RenderTargetKey> = self
            .written
            .iter()
            .filter(|&(&k, &w)| {
                self.written.iter().any(|(&n, &nw)| {
                    nw.stamp > w.stamp
                        && n.base_tiles == k.base_tiles
                        && row_width(n, nw.msaa) == row_width(k, w.msaa)
                        && transferable(n.format, k.format)
                        && rows_down(nw) >= rows_down(w)
                        // `target` would pick a newer alias first and not
                        // transfer from it, so keep k's own words.
                        && !self.written.iter().any(|(&m, &mw)| {
                            mw.stamp > nw.stamp
                                && m.base_tiles == k.base_tiles
                                && !(transferable(m.format, k.format)
                                    && row_width(m, mw.msaa) == row_width(k, w.msaa))
                        })
                })
            })
            .map(|(&k, _)| k)
            .collect();
        for k in dead {
            self.written.remove(&k);
            if let Some(t) = self.targets.remove(&k) {
                self.spare_targets.put(spare_key(&t), texture_bytes(&t), t);
            }
            self.target_drops += 1;
        }
        let mut total: u64 = self.targets.values().map(texture_bytes).sum();
        // The spares count against the cap and go first; targets dropped
        // below are freed, not kept.
        let room = self.target_cap.saturating_sub(total);
        self.spare_targets.trim(usize::MAX, room);
        if total <= self.target_cap {
            return;
        }
        let mut by_age: Vec<(u64, RenderTargetKey)> = self
            .targets
            .keys()
            .map(|&k| (self.written.get(&k).map_or(0, |w| w.age), k))
            .collect();
        // Ties (a transfer shares its stamp, and so its age) in a fixed order.
        by_age.sort_unstable_by_key(|&(age, k)| (age, k.base_tiles, k.pitch, k.format as u8));
        for (_, k) in by_age {
            if total <= self.target_cap {
                break;
            }
            total -= self.targets.remove(&k).as_ref().map_or(0, texture_bytes);
            self.target_drops += 1;
            if self.written.remove(&k).is_some() {
                report.warn(
                    "render target memory over its cap: a target still holding its EDRAM tiles' newest pixels was dropped (it comes back cleared)",
                );
            }
        }
    }

    /// Records a write to `key`, drawn with `msaa`, down to row `rows`.
    fn mark_written(&mut self, key: RenderTargetKey, rows: u32, msaa: u32) {
        self.clock += 1;
        self.stamp_written(key, rows, msaa);
    }

    /// [`Self::mark_written`] at the current `clock`, for the targets of one
    /// draw.
    fn stamp_written(&mut self, key: RenderTargetKey, rows: u32, msaa: u32) {
        let w = self.written.entry(key).or_default();
        (w.stamp, w.age) = (self.clock, self.clock);
        w.rows = w.rows.max(rows);
        w.msaa = msaa;
    }

    /// The transfer pipeline from host format `src` to `dst`; `bit` 0..8 is
    /// a stencil bit pass, 8 the depth (or colour) pass.
    fn transfer_pipeline(
        &mut self,
        src: wgpu::TextureFormat,
        dst: wgpu::TextureFormat,
        bit: u32,
    ) -> Result<wgpu::RenderPipeline, Skip> {
        if let Some(p) = self.transfer_pipelines.get(&(src, dst, bit)) {
            return Ok(p.clone());
        }
        let device = &self.device;
        let module = &self
            .transfer_module
            .get_or_insert_with(|| {
                let wgsl = [include_str!("resolve.wgsl"), include_str!("transfer.wgsl")].concat();
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("transfer"),
                    source: wgpu::ShaderSource::Wgsl(wgsl.into()),
                })
            })
            .clone();
        let to_depth = dst.is_depth_stencil_format();
        let from = match src {
            _ if !src.is_depth_stencil_format() => "color",
            _ if src.has_stencil_aspect() => "depth_stencil",
            _ => "depth",
        };
        let to = match (to_depth, bit) {
            (true, 8) => "depth",
            (true, _) => "stencil",
            (false, _) => "color",
        };
        let entry = format!("{from}_to_{to}");
        let float20e4 = dst != wgpu::TextureFormat::Depth24PlusStencil8;
        let constants = [
            ("transfer_20e4", if float20e4 { 1.0 } else { 0.0 }),
            ("transfer_bit", f64::from(bit)),
        ];
        // transfer.wgsl's word layouts; Rgba16Float only hosts 7e3 and
        // Rg16Snorm only k_16_16 here (`transferable`). A target to one of
        // its own host format needs no word: the texel is copied as it is
        // (SAME_FORMAT).
        const SAME_FORMAT: f64 = 3.0;
        let word = |f: wgpu::TextureFormat| match f {
            _ if src == dst => SAME_FORMAT,
            wgpu::TextureFormat::Rgb10a2Unorm => 1.0,
            wgpu::TextureFormat::Rgba16Float => 2.0,
            wgpu::TextureFormat::Rg16Snorm => 4.0,
            _ => 0.0,
        };
        let color_constants = [("src_word", word(src)), ("dst_word", word(dst))];
        // The depth pass replaces the whole stencil with the reference 0;
        // bit pass i replaces only bit i, with the reference 0xFF.
        let face = wgpu::StencilFaceState {
            compare: wgpu::CompareFunction::Always,
            fail_op: wgpu::StencilOperation::Keep,
            depth_fail_op: wgpu::StencilOperation::Keep,
            pass_op: wgpu::StencilOperation::Replace,
        };
        let stencil = wgpu::StencilState {
            front: face,
            back: face,
            read_mask: 0xFF,
            write_mask: if bit == 8 { 0xFF } else { 1 << bit },
        };
        let color_target = [Some(wgpu::ColorTargetState {
            format: dst,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        })];
        let cache = self.pipeline_cache();
        let t0 = Instant::now();
        let p = self.validated("transfer pipeline", |dev| {
            dev.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("transfer"),
                layout: None,
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("transfer_vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: to_depth.then(|| wgpu::DepthStencilState {
                    format: dst,
                    depth_write_enabled: Some(bit == 8),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: if dst.has_stencil_aspect() {
                        stencil.clone()
                    } else {
                        Default::default()
                    },
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(&entry),
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: if to_depth {
                            &constants
                        } else {
                            &color_constants
                        },
                        ..Default::default()
                    },
                    targets: if to_depth { &[] } else { &color_target },
                }),
                multiview_mask: None,
                cache,
            })
        })?;
        self.pipeline_made(t0);
        self.transfer_pipelines.insert((src, dst, bit), p.clone());
        Ok(p)
    }

    /// EDRAM ownership transfer: draws target `src` into the first `rows`
    /// rows of `dst` (same tiles; k_8_8_8_8, kD24S8 or kD24FS8, each with
    /// its RB_SURFACE_INFO msaa_samples) as their shared 32-bit EDRAM
    /// word: colour `r | g << 8 | b << 16 | a << 24`, depth `depth24 << 8
    /// | stencil` (24-bit unorm for kD24S8, 20e4 for kD24FS8, converted as
    /// the depth clear and resolve do). A `dst` pixel takes the `src`
    /// pixel holding its first sample, the tile's halves swapped between
    /// colour and depth.
    fn transfer(
        &mut self,
        (src, src_msaa): (RenderTargetKey, u32),
        (dst, dst_msaa): (RenderTargetKey, u32),
        dst_tex: &wgpu::Texture,
        rows: u32,
    ) -> Result<(), Skip> {
        // Host rows: the pass works on host pixels.
        let rows = (rows * self.scale).min(dst_tex.height());
        if rows == 0 {
            return Ok(());
        }
        // Recorded in the batch after its draws, like a clear: its render
        // pass ends theirs, so the source's draws (and reads of `dst`) land
        // before it and later draws after it, with no submit of its own.
        let setup = self.transfer_setup((src, src_msaa), (dst, dst_msaa), dst_tex)?;
        let (view, to_depth) = (&setup.view, setup.to_depth);
        let color_attachment = [Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })];
        let keep = wgpu::Operations {
            load: wgpu::LoadOp::Load,
            store: wgpu::StoreOp::Store,
        };
        self.end_pass(PassEnd::Transfer);
        let batch = Batch::of(&mut self.batch, &self.device);
        {
            let mut pass = batch.enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("transfer"),
                color_attachments: if to_depth { &[] } else { &color_attachment },
                depth_stencil_attachment: to_depth.then(|| {
                    wgpu::RenderPassDepthStencilAttachment {
                        view,
                        depth_ops: Some(keep),
                        stencil_ops: setup.stencil.then_some(wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        }),
                    }
                }),
                ..Default::default()
            });
            pass.set_scissor_rect(0, 0, dst_tex.width(), rows);
            for (i, (p, g)) in setup.pipelines.iter().zip(&setup.groups).enumerate() {
                pass.set_pipeline(p);
                pass.set_bind_group(0, g, &[]);
                pass.set_stencil_reference(if i == 0 { 0 } else { 0xFF });
                pass.draw(0..3, 0..1);
            }
        }
        self.timings.transfers += 1;
        self.timings.transfer_passes += setup.pipelines.len() as u32;
        Ok(())
    }

    /// The pipelines, bind groups and `dst` view of a transfer from `src`
    /// to `dst`, made once per pair of textures (see [`TransferKey`]) and
    /// kept while both textures are targets or spares (the setup holds
    /// views of them; see [`Drawer::replay`]).
    fn transfer_setup(
        &mut self,
        (src, src_msaa): (RenderTargetKey, u32),
        (dst, dst_msaa): (RenderTargetKey, u32),
        dst_tex: &wgpu::Texture,
    ) -> Result<Arc<TransferSetup>, Skip> {
        let src_tex = self.targets[&src].clone();
        let key = TransferKey {
            src: src_tex.clone(),
            src_msaa,
            src_format: src.format,
            src_pitch: src.pitch,
            dst: dst_tex.clone(),
            dst_msaa,
            dst_format: dst.format,
        };
        if let Some(setup) = self.transfer_setups.get(&key) {
            return Ok(setup.clone());
        }
        let (sf, df) = (self.host_format(src.format), self.host_format(dst.format));
        let to_depth = df.is_depth_stencil_format();
        // Without a source stencil the depth pass's stencil 0 is the word's.
        let src_stencil = !sf.is_depth_stencil_format() || sf.has_stencil_aspect();
        let bits = if df.has_stencil_aspect() && src_stencil {
            0..8
        } else {
            0..0
        };
        let mut pipelines = vec![self.transfer_pipeline(sf, df, 8)?];
        for bit in bits {
            pipelines.push(self.transfer_pipeline(sf, df, bit)?);
        }
        // transfer.wgsl reads the samples per pixel from x0, y0 (`dst`) and
        // w, h (`src`), `src`'s pitch (guest pixels) from pitch and the host
        // pixels per guest pixel from px_scale; resolve.wgsl's depth_word
        // reads `src_format`. set_scale drops these setups.
        let mut params = [0u32; 12];
        (params[0], params[1]) = samples(dst_msaa);
        (params[2], params[3]) = samples(src_msaa);
        params[4] = src.pitch;
        params[5] = if src.format == TargetFormat::D24FS8 {
            6
        } else {
            5
        };
        params[11] = self.scale;
        let uniform = self.buffer(
            "transfer params",
            &to_bytes(&params),
            wgpu::BufferUsages::UNIFORM,
        );
        let aspect = |aspect| {
            src_tex.create_view(&wgpu::TextureViewDescriptor {
                aspect,
                ..Default::default()
            })
        };
        let views = if !sf.is_depth_stencil_format() {
            vec![(0, aspect(wgpu::TextureAspect::All))]
        } else if sf.has_stencil_aspect() {
            vec![
                (3, aspect(wgpu::TextureAspect::DepthOnly)),
                (4, aspect(wgpu::TextureAspect::StencilOnly)),
            ]
        } else {
            vec![(3, aspect(wgpu::TextureAspect::DepthOnly))]
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let groups: Vec<_> = pipelines
            .iter()
            .map(|p| {
                let mut entries: Vec<_> = views
                    .iter()
                    .map(|(binding, view)| wgpu::BindGroupEntry {
                        binding: *binding,
                        resource: wgpu::BindingResource::TextureView(view),
                    })
                    .collect();
                entries.push(wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                });
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("transfer"),
                    layout: &p.get_bind_group_layout(0),
                    entries: &entries,
                })
            })
            .collect();
        let view = dst_tex.create_view(&Default::default());
        if let Some(e) = block_on(scope.pop()) {
            return Err(Skip::Fatal(Error::Gpu(e.to_string())));
        }
        let setup = Arc::new(TransferSetup {
            pipelines,
            groups,
            view,
            to_depth,
            stencil: df.has_stencil_aspect(),
        });
        self.transfer_setups.insert(key, setup.clone());
        self.timings.transfer_setups += 1;
        Ok(setup)
    }

    /// Whether `kD24FS8` keeps its stencil (the host has
    /// `Depth32FloatStencil8`); without it the stencil test on such a
    /// target is skipped with a warning and resolves write stencil 0.
    pub fn float_stencil(&self) -> bool {
        self.float_stencil
    }

    /// Whether the host renders into 16-bit snorm, which `k_16_16` and
    /// `k_16_16_16_16` targets need (they are unsupported without it).
    pub fn snorm16(&self) -> bool {
        self.snorm16
    }

    /// The host texture format of a render target.
    fn host_format(&self, format: TargetFormat) -> wgpu::TextureFormat {
        match format {
            TargetFormat::D24FS8 if self.float_stencil => wgpu::TextureFormat::Depth32FloatStencil8,
            f => f.wgpu(),
        }
    }

    /// The translation of `p`, or None while a worker makes it (with
    /// [`Drawer::async_pipelines`]).
    fn translate(
        &mut self,
        p: &Program,
        stage: ShaderStage,
        param_gen: Option<ParamGen>,
    ) -> Result<Option<Arc<Translated>>, Skip> {
        let vertex = stage == ShaderStage::Vertex;
        let key = (p.hash, vertex, param_gen);
        // One lookup for the common case, a translation made earlier: this
        // runs twice a draw.
        if let Some(t) = self.translated.get(&key) {
            return translated(t, vertex);
        }
        if self.async_pipelines {
            self.take_made();
            if !self.translated.contains_key(&key) {
                let group0 = self.group0_mode;
                let c = self.compiler();
                if !c.translating.contains(&key) && !c.full() {
                    c.translating.insert(key);
                    let (words, made) = (p.words.clone(), c.made.clone());
                    c.queue(move || {
                        // A panic becomes an error, so the key is not left
                        // queued forever and its draws are reported.
                        let t = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            translate_words(&words, vertex, param_gen, group0)
                        }))
                        .unwrap_or_else(|_| Err("shader translation panicked".into()));
                        let _ = made.send(Made::Translation(key, t));
                    });
                }
                return Ok(None);
            }
        }
        let t = (self.translated)
            .entry(key)
            .or_insert_with(|| translate_words(&p.words, vertex, param_gen, self.group0_mode));
        translated(t, vertex)
    }

    /// The pipeline workers, started at first use.
    fn compiler(&mut self) -> &mut Compiler {
        self.compiler.get_or_insert_with(Compiler::start)
    }

    /// Takes in what the pipeline workers finished, without waiting.
    fn take_made(&mut self) {
        while let Some(m) = self.compiler.as_ref().and_then(|c| c.done.try_recv().ok()) {
            self.take(m);
        }
    }

    fn take(&mut self, m: Made) {
        let Some(c) = &mut self.compiler else { return };
        match m {
            Made::Translation(key, t) => {
                c.translating.remove(&key);
                self.translated.insert(key, t);
            }
            Made::Pipeline(b) => {
                let (key, r) = *b;
                c.building.remove(&key);
                match r {
                    Ok((p, modules, g1, took)) => {
                        for (k, m) in modules {
                            self.modules.entry(k).or_insert(m);
                        }
                        self.timings.pipeline_workers += took;
                        self.timings.pipelines_created += 1;
                        if let Some(c) = &mut self.disk_cache {
                            c.unsaved += 1;
                        }
                        let warmed =
                            (self.manifest.as_mut()).is_some_and(|m| m.warming.remove(&key));
                        let used = if warmed { 0 } else { self.pipeline_uses };
                        self.pipelines.insert(key, (p, used, g1));
                        self.drop_pipelines();
                    }
                    Err(e) => self.pipeline_failed(key, e),
                }
            }
        }
    }

    /// Queues pipeline `key` (and the shader modules it lacks) on the
    /// workers, unless it is queued already or the queue is full.
    fn queue_pipeline(&mut self, key: PipelineKey, vs_t: Arc<Translated>, ps_t: Arc<Translated>) {
        if self.compiler().building.contains(&key) || self.compiler().full() {
            return;
        }
        let keys = module_keys(&key);
        let have = keys.map(|k| self.modules.get(&k).cloned());
        let (g1, layout) = self.texture_layout(key.textures);
        let (dev, scale, group0) = (self.device.clone(), self.scale, self.group0_mode);
        let cache = self.pipeline_cache().cloned();
        let c = self.compiler();
        c.building.insert(key.clone());
        let made = c.made.clone();
        c.queue(move || {
            let t0 = Instant::now();
            let mut new = Vec::new();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                [(&have[0], &vs_t), (&have[1], &ps_t)]
                    .into_iter()
                    .zip(keys)
                    .map(|((m, t), k)| match m {
                        Some(m) => Ok(m.clone()),
                        None => {
                            let m = module_source(k.1, k.2, k.3, t, group0)
                                .and_then(|src| create_module(&dev, k.1, src))?;
                            new.push((k, m.clone()));
                            Ok(m)
                        }
                    })
                    .collect::<Result<Vec<_>, String>>()
                    .and_then(|m| {
                        draw_pipeline(&dev, &key, &layout, &m[0], &m[1], scale, cache.as_ref())
                    })
                    .map(|p| (p, new, g1, t0.elapsed()))
            }))
            .unwrap_or_else(|_| Err("pipeline creation panicked".into()));
            let _ = made.send(Made::Pipeline(Box::new((key, r))));
        });
    }

    /// How this device's draws read group 0; tests compare the forms.
    #[doc(hidden)]
    pub fn group0_form(&self) -> Group0 {
        self.group0_mode
    }

    /// Waits until the pipeline workers have finished everything queued
    /// and takes it in; tests use it to make the next replay draw what the
    /// last one skipped.
    #[doc(hidden)]
    pub fn wait_pipelines(&mut self) {
        while let Some(c) = &self.compiler {
            if c.translating.is_empty() && c.building.is_empty() {
                break;
            }
            let Ok(m) = c.done.recv() else { break };
            self.take(m);
        }
    }

    /// Runs `f` inside a validation error scope; a validation error becomes
    /// `Skip::Unsupported(what: error)`.
    fn validated<T>(&self, what: &str, f: impl FnOnce(&wgpu::Device) -> T) -> Result<T, Skip> {
        validated_on(&self.device, what, f).map_err(Skip::Unsupported)
    }

    fn module(
        &mut self,
        hash: u64,
        vertex: bool,
        extra: u16,
        variant: Variant,
        param_gen: Option<ParamGen>,
        t: &Translated,
    ) -> Result<wgpu::ShaderModule, Skip> {
        let key = (hash, vertex, extra, variant, param_gen);
        if let Some(m) = self.modules.get(&key) {
            return Ok(m.clone());
        }
        let m = module_source(vertex, extra, variant, t, self.group0_mode)
            .and_then(|src| create_module(&self.device, vertex, src))
            .map_err(Skip::Unsupported)?;
        self.modules.insert(key, m.clone());
        Ok(m)
    }

    /// The texture bind group layout of draws with texture mask `mask`
    /// ([`key_bits`]), and their pipeline layout.
    fn texture_layout(&mut self, mask: u128) -> (wgpu::BindGroupLayout, wgpu::PipelineLayout) {
        let (device, group0) = (&self.device, &self.group0);
        self.texture_layouts
            .entry(mask)
            .or_insert_with(|| {
                use wgpu::TextureViewDimension as V;
                // Compute too, for memory export (see `vf` at group 0).
                let vis = wgpu::ShaderStages::VERTEX_FRAGMENT | wgpu::ShaderStages::COMPUTE;
                let texture = |binding, view_dimension| wgpu::BindGroupLayoutEntry {
                    binding,
                    visibility: vis,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension,
                        multisampled: false,
                    },
                    count: None,
                };
                let mut entries = Vec::new();
                for n in (0..32).filter(|n| mask & (1 << n) != 0) {
                    match slot_kind(mask, n) {
                        Slot::Plane => entries.push(texture(2 * n, V::D2)),
                        Slot::Volume => {
                            entries.push(texture(2 * n, V::D2Array));
                            entries.push(texture(xenon_shader::TEXTURE_3D_BINDING + n, V::D3));
                        }
                        Slot::Cube => entries.push(texture(2 * n, V::Cube)),
                    }
                    entries.push(wgpu::BindGroupLayoutEntry {
                        binding: 2 * n + 1,
                        visibility: vis,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    });
                }
                let g1 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("textures"),
                    entries: &entries,
                });
                let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("draw"),
                    bind_group_layouts: &[Some(group0), Some(&g1)],
                    immediate_size: 0,
                });
                (g1, layout)
            })
            .clone()
    }

    /// The guest memory the vertex fetch constants in `mask` point at, as
    /// far as `reach` reads with vertex indices in `indices` (see
    /// [`fetch_range`]), made ready to read (kept resolves under it written
    /// back). Ranges less than [`WINDOW_GAP`] apart share one part (all of
    /// them when some fetch reads past its buffer); the parts are staged
    /// one after the other as one window. Returns the
    /// parts' physical `[lo, hi)` (none for no window), the window base and
    /// each constant's rebase words (see the shader binding contract); or,
    /// when the window is one part and a window staged in the arena holds
    /// it, no parts, that window's base and its memo entry, with this
    /// window's size.
    #[allow(clippy::type_complexity)]
    fn guest_window(
        &mut self,
        mask: u128,
        indices: Option<(u32, u32)>,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<
        (
            Vec<(u64, u64)>,
            u32,
            [i32; 96],
            Option<((u64, u64, (u64, u64)), u64)>,
        ),
        Skip,
    > {
        let mut scratch = std::mem::take(&mut self.window_scratch);
        let window = self.guest_window_in(&mut scratch, mask, indices, mem, report);
        self.window_scratch = scratch;
        window
    }

    /// [`Self::guest_window`] with `scratch.reach` as the reach.
    #[allow(clippy::type_complexity)]
    fn guest_window_in(
        &mut self,
        scratch: &mut WindowScratch,
        mask: u128,
        indices: Option<(u32, u32)>,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<
        (
            Vec<(u64, u64)>,
            u32,
            [i32; 96],
            Option<((u64, u64, (u64, u64)), u64)>,
        ),
        Skip,
    > {
        let WindowScratch {
            reach,
            ranges,
            part_of,
            at,
            parts,
        } = scratch;
        ranges.clear();
        part_of.clear();
        at.clear();
        let mut clipped = false;
        let mut bits = mask & ((1u128 << 96) - 1);
        while bits != 0 {
            let k = bits.trailing_zeros();
            bits &= bits - 1;
            let vf = self.regs.vertex_fetch(k);
            if vf.fetch_type != FetchConstantType::Vertex {
                report.warn(format!("vertex fetch constant {k} is not a vertex fetch"));
            }
            // Physical, as the translated shader masks fetch addresses.
            let a = u64::from(vf.address & PHYSICAL_MASK);
            let (lo, hi, c) = fetch_range(a, vf.size_dwords, k, reach, indices);
            clipped |= c;
            if lo < hi {
                ranges.push((lo, hi, k));
            }
        }
        ranges.sort_unstable();
        let mut parts = std::mem::take(parts);
        parts.clear();
        // A read past its constant's buffer must find the guest's word or 0,
        // not another part's, so such a draw stages one span with no rebase
        // (when that span is not huge, see [`ONE_SPAN_MAX`]).
        let gap = part_gap(clipped, ranges);
        for &(lo, hi, k) in ranges.iter() {
            match parts.last_mut() {
                Some(p) if lo <= p.1.saturating_add(gap) => p.1 = p.1.max(hi),
                _ => parts.push((lo, hi)),
            }
            part_of.push((k, parts.len() - 1));
        }
        let mut rebase = [0; 96];
        let Some(&(lo, hi)) = parts.first() else {
            return Ok((parts, 0, rebase, None));
        };
        if parts.len() == 1 {
            let memo = self.window_memo.range(..=lo).next_back();
            if let Some((&a, &(b, s))) = memo.filter(|(_, (b, _))| hi <= *b) {
                parts.clear();
                return Ok((parts, a as u32, rebase, Some(((a, b, s), hi - lo))));
            }
        }
        // Where each part lands in the window, as `stage` lays them out.
        let mut next = 0;
        for &(lo, hi) in &parts {
            at.push(next);
            next += (hi - lo)
                .max(4)
                .next_multiple_of(4)
                .next_multiple_of(self.arena_align);
        }
        let (last_lo, last_hi) = parts[parts.len() - 1];
        let size = at[at.len() - 1] + last_hi - last_lo;
        if size > self.max_storage {
            return unsupported(format!(
                "vertex data window of {size} bytes is larger than the storage buffer limit"
            ));
        }
        for &(k, p) in part_of.iter() {
            rebase[k as usize] = ((lo + at[p]) as i64 - parts[p].0 as i64) as i32 / 4;
        }
        for &(lo, hi) in &parts {
            if self.kept_vertices(mem, lo, hi).is_none() {
                self.sync(mem, lo, hi)?;
            }
        }
        Ok((parts, lo as u32, rebase, None))
    }

    /// Keeps `key`'s set `group`, valid while `kept`, as the last one bound
    /// (see [`LastTextureSet`]); the kept key's list is reused.
    fn remember_texture_set(
        &mut self,
        key: &TextureSetKey,
        group: &wgpu::BindGroup,
        kept: Arc<AtomicBool>,
    ) {
        let (epoch, replay) = (self.texture_memo_epoch, self.replays);
        let mut last_key = self
            .last_texture_set
            .take()
            .map(|l| l.key)
            .unwrap_or_default();
        last_key.0 = key.0;
        last_key.1.clear();
        last_key.1.extend_from_slice(&key.1);
        self.last_texture_set = Some(LastTextureSet {
            key: last_key,
            group: group.clone(),
            epoch,
            kept,
            replay,
        });
    }

    /// Clears the kept flags of the texture sets that use memo entry `c`,
    /// which is going: they bind no more, and the next prune frees them.
    fn drop_texture_sets_of(&mut self, c: &[u32; 6]) {
        for flag in self.texture_set_flags.remove(c).into_iter().flatten() {
            flag.store(false, Ordering::Relaxed);
            self.texture_sets_stale = true;
        }
    }

    /// Drops the memo entries of kept-resolve textures (no cache key) whose
    /// kept resolve is gone: merged into another, written back, dropped at
    /// [`MIRROR_LIMIT`] or after a CPU write. Their guest bytes did not
    /// change, but each one held its texture (tens of MB at a drawing scale
    /// above 1) and the sets using it until the memo was trimmed; looked up
    /// again, the texture comes from the kept resolve that holds the bytes
    /// now. Every drop path is covered by sweeping once per replay.
    fn forget_dropped_kept(&mut self) {
        let live: Vec<wgpu::TextureView> = (self.mirrors.iter())
            .flat_map(|m| m.views.values())
            .map(|k| k.view.clone())
            .collect();
        let gone: Vec<[u32; 6]> = (self.texture_memo.iter())
            .filter(|(_, m)| m.key.is_none() && !live.contains(&m.view))
            .map(|(c, _)| *c)
            .collect();
        self.kept_forgotten += gone.len() as u64;
        for c in gone {
            self.texture_memo.remove(&c);
            self.drop_texture_sets_of(&c);
        }
    }

    /// Frees the texture sets that can never bind again (an older memo
    /// epoch, or a kept flag cleared), once one may have gone stale: they
    /// still hold their old views (a resolve rewritten each frame is a new
    /// texture each frame).
    fn prune_texture_sets(&mut self) {
        if std::mem::take(&mut self.texture_sets_stale) {
            let epoch = self.texture_memo_epoch;
            (self.texture_sets)
                .retain(|_, (_, e, kept, ..)| *e == epoch && kept.load(Ordering::Relaxed));
        }
    }

    /// The texture bind group of `textures` at the slots of `mask`, from
    /// [`Drawer::texture_groups`] or made and kept there.
    fn texture_group(
        &mut self,
        tex_mask: u128,
        textures: Vec<(wgpu::TextureView, wgpu::Sampler)>,
        g1_layout: &wgpu::BindGroupLayout,
    ) -> wgpu::BindGroup {
        match self.texture_groups.entry((tex_mask, textures)) {
            Entry::Occupied(mut g) => {
                self.timings.texture_groups_reused += 1;
                g.get_mut().1 = self.replays;
                g.get().0.clone()
            }
            Entry::Vacant(v) => {
                let slots: Vec<u32> = (0..32).filter(|n| tex_mask & (1 << n) != 0).collect();
                let zeros = (&self.zero_texture, &self.zero_volume, &self.zero_cube);
                let views: Vec<_> = (slots.iter().zip(&v.key().1))
                    .map(|(&n, (view, _))| slot_views(view, slot_kind(tex_mask, n), zeros))
                    .collect();
                let mut entries = Vec::new();
                for ((&n, (_, sampler)), (view, view_3d)) in
                    slots.iter().zip(&v.key().1).zip(&views)
                {
                    entries.push(wgpu::BindGroupEntry {
                        binding: 2 * n,
                        resource: wgpu::BindingResource::TextureView(view),
                    });
                    entries.push(wgpu::BindGroupEntry {
                        binding: 2 * n + 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    });
                    if let Some(view_3d) = view_3d {
                        entries.push(wgpu::BindGroupEntry {
                            binding: xenon_shader::TEXTURE_3D_BINDING + n,
                            resource: wgpu::BindingResource::TextureView(view_3d),
                        });
                    }
                }
                let g = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("draw group 1"),
                    layout: g1_layout,
                    entries: &entries,
                });
                v.insert((g, self.replays)).0.clone()
            }
        }
    }

    /// The compute pipeline of entry point [`DECODE_ENTRIES`]`[entry]`,
    /// made at first use.
    fn decode_pipeline(&mut self, entry: usize) -> wgpu::ComputePipeline {
        let device = &self.device;
        let cache = self.disk_cache.as_ref().map(|c| &c.cache);
        let (i, entry) = (entry, DECODE_ENTRIES[entry]);
        // Set once the shader module is made, so it times the pipeline alone.
        let mut t0 = None;
        let pipeline = self.decode_pipelines[i]
            .get_or_insert_with(|| {
                // texture.wgsl uses resolve.wgsl's decode bindings and helpers.
                let source = concat!(include_str!("resolve.wgsl"), include_str!("texture.wgsl"));
                let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("texture decode"),
                    source: wgpu::ShaderSource::Wgsl(source.into()),
                });
                t0 = Some(Instant::now());
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: None,
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache,
                })
            })
            .clone();
        if let Some(t0) = t0 {
            self.pipeline_made(t0);
        }
        pipeline
    }

    fn buffer(&self, label: &str, bytes: &[u8], usage: wgpu::BufferUsages) -> wgpu::Buffer {
        let size = (bytes.len() as u64).max(4).next_multiple_of(4);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: usage | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut padded = bytes.to_vec();
        padded.resize(size as usize, 0);
        self.queue.write_buffer(&buf, 0, &padded);
        buf
    }

    /// Texture and sampler for fetch constant slot `n`. A slot without a
    /// texture fetch constant, or whose texture cannot be read or decoded,
    /// gets a 1x1 texture of zeros (as Xenia binds its null image) and a
    /// warning, so the draw still happens. `filters`: the fetch
    /// instruction's filter overrides of the slot; `kind`: how they fetch
    /// it ([`host_shape`]).
    fn texture(
        &mut self,
        n: u32,
        filters: Option<[u8; 4]>,
        kind: Slot,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<(wgpu::TextureView, wgpu::Sampler), Skip> {
        let raw = self.regs.fetch_constant(n);
        let fetch = xenon_texture::TextureFetch::decode(raw);
        if fetch.fetch_type != 2 {
            report.warn("texture slot without a texture fetch constant drawn with zeros");
            return Ok((self.zero_texture.clone(), self.zero_sampler.clone()));
        }
        let sampler = self.sampler(&fetch, filters, report);
        // Nothing of a 3D texture binds as 2D, so it is not decoded.
        if fetch.dimension == xenon_texture::Dimension::D3 && kind == Slot::Plane {
            report.warn("3D texture fetched as 2D drawn with zeros");
            return Ok((self.zero_texture.clone(), sampler));
        }
        // A cube view needs six square faces.
        let cube = fetch.dimension == xenon_texture::Dimension::Cube;
        if kind == Slot::Cube && !(cube && fetch.width() == fetch.height()) {
            report.warn("texture that is not a square cube fetched as a cube drawn with zeros");
            return Ok((self.zero_cube.clone(), sampler));
        }
        let shape = host_shape(&fetch, kind);
        let constant = memo_key(raw, kind);
        let suspect = self.texture_suspect.remove(&constant);
        if let Some(m) = self.texture_memo.get_mut(&constant) {
            m.used = self.replays;
            let view = m.view.clone();
            // Kept in use, so eviction does not take it for an old one.
            if let Some((_, _, used)) = m.key.and_then(|k| self.texture_cache.get_mut(&k)) {
                *used = self.replays;
            }
            return Ok((view, sampler));
        }
        let addr = u64::from(fetch.base_address & PHYSICAL_MASK);
        // A tiny float texture (an exposure or average-luminance value the
        // final pass reads) that does not come from a kept resolve is
        // counted for the run log, the last one named: a frame whose
        // brightness value came from stale guest bytes or zeros instead of
        // the GPU's resolve is drawn blown out or black.
        use xenon_texture::TextureFormat as F;
        let float = matches!(
            fetch.format.data_format(),
            F::K16Float
                | F::K16_16Float
                | F::K16_16_16_16Float
                | F::K32Float
                | F::K32_32Float
                | F::K32_32_32_32Float
        );
        let tiny = (float && fetch.width() <= 4 && fetch.height() <= 4).then(|| {
            format!(
                "{}x{} {:?} at {addr:08x} in replay {}",
                fetch.width(),
                fetch.height(),
                fetch.format.data_format(),
                self.replays
            )
        });
        let source = |me: &mut Self, what: &str| {
            if let Some(t) = &tiny {
                me.tiny_misses += 1;
                me.tiny_last = format!("{t} from {what}");
            }
        };
        if let Ok(len) = xenon_texture::bytes_needed(&fetch) {
            let end = addr + len as u64;
            // A kept view is one 2D layer whichever way it is fetched; a
            // cube's faces come from guest memory (synced below).
            // shortcut: a cube whose faces were resolves the drawer keeps
            // reads their written-back guest bytes, at guest resolution;
            // copy the kept views into the faces if a title draws to one.
            let kept = match kind {
                Slot::Cube => None,
                _ => self.kept_texture(&fetch, raw, addr, end, mem)?,
            };
            if let Some((view, lo, hi)) = kept {
                self.timings.textures_kept += 1;
                self.timings.kept_bytes += hi - lo;
                let m = TextureMemo::new(view.clone(), vec![(lo, hi)], None, vec![], self.replays);
                self.texture_memo.insert(constant, m);
                return Ok((view, sampler));
            }
            // One sync over the whole chain: at most one writeback wait.
            if let Some((lo, hi)) = chain_range(&fetch) {
                self.sync(mem, lo, hi)?;
            }
        }
        if let Some(view) = suspect.and_then(|s| self.restore_suspect(constant, s, mem, report)) {
            source(self, "a restored cache entry");
            return Ok((view, sampler));
        }
        let view = match self.guest_texture(constant, shape, &fetch, &*mem, report) {
            Ok(v) => {
                source(self, "guest memory");
                v
            }
            Err(why) => {
                source(self, "zeros");
                report.warn(format!("{why}; drawn with zeros"));
                self.zero_texture.clone()
            }
        };
        Ok((view, sampler))
    }

    /// The view of suspect memo entry `s` of fetch constant `constant`, back
    /// in the memo, if its texture is still cached and the pages written
    /// since it was dropped hash as they did; `None` for the full lookup.
    /// Not tried when the written pages are over half the texture: the
    /// full lookup hashes it all anyway.
    fn restore_suspect(
        &mut self,
        constant: [u32; 6],
        (mut m, mut dirty): (TextureMemo, Vec<u32>),
        mem: &Tracked,
        report: &mut Report,
    ) -> Option<wgpu::TextureView> {
        let key = m.key?;
        if !self.texture_cache.contains_key(&key) {
            return None;
        }
        if dirty_over_half(&m, &mut dirty) {
            return None;
        }
        let mut buf = std::mem::take(&mut self.texture_scratch);
        let same = dirty.iter().all(|&i| {
            let (lo, hi, h) = m.pages[i as usize];
            buf.resize((hi - lo) as usize, 0);
            report.timings.hashed_bytes += hi - lo;
            mem.read_into(lo as u32, &mut buf) && hash_bytes(&buf) == h
        });
        self.texture_scratch = buf;
        if !same {
            return None;
        }
        if let Some((_, _, used)) = self.texture_cache.get_mut(&key) {
            *used = self.replays;
        }
        report.timings.textures_restored += 1;
        m.used = self.replays;
        let view = m.view.clone();
        self.texture_memo.insert(constant, m);
        Some(view)
    }

    /// Drops the least recently used half (or more, on ties) of the texture
    /// memo, which reached [`TEXTURE_MEMO_CAP`]; only the sets binding the
    /// dropped entries go with them.
    fn trim_texture_memo(&mut self) {
        let cache = &self.texture_cache;
        // A set bound without a lookup marks only its textures' cache keys.
        let used = |m: &TextureMemo| {
            let cached = m.key.and_then(|k| cache.get(&k)).map_or(0, |e| e.2);
            m.used.max(cached)
        };
        let ages = self.texture_memo.values().map(used).collect();
        let Some(cut) = trim_cut(ages, TEXTURE_MEMO_CAP / 2) else {
            return;
        };
        let mut gone = Vec::new();
        self.texture_memo.retain(|c, m| {
            let keep = used(m) > cut;
            if !keep {
                gone.push(*c);
            }
            keep
        });
        for c in gone {
            self.drop_texture_sets_of(&c);
        }
    }

    /// The texture of `fetch` decoded on the GPU from a kept resolve holding
    /// all of its guest bytes `[addr, end)`, as [`Self::guest_texture`]
    /// would decode them; `None` for the guest path. Only tiled 2D layouts
    /// of the formats [`texel_decode`] takes (any endian, swizzle and
    /// resolve format, as the bytes are the guest's) are decoded here. Mip
    /// levels before the packed tail, up to
    /// the fetch's last one, that the same kept resolve holds are decoded
    /// too, so explicit and computed LODs reach them. Returns the view and
    /// the guest range it was decoded from.
    fn kept_texture(
        &mut self,
        fetch: &xenon_texture::TextureFetch,
        constant: [u32; 6],
        addr: u64,
        end: u64,
        mem: &mut Tracked,
    ) -> Result<Option<(wgpu::TextureView, u64, u64)>, Skip> {
        use xenon_texture::Dimension;
        if !self.mirrors.iter().any(|m| m.lo < end && addr < m.hi) {
            return Ok(None);
        }
        let (w, h) = (fetch.width(), fetch.height());
        let pitch = xenon_texture::tile::align_to_tile(fetch.pitch_texels());
        let host = host_texture_format(fetch.format, fetch.sign, self.float32_filterable);
        let Some((mode, guest_bytes, host_bytes)) = texel_decode(fetch, host) else {
            return Ok(None);
        };
        let guest_bytes = u64::from(guest_bytes);
        if !fetch.tiled
            || fetch.dimension != Dimension::D2OrStacked
            || fetch.stacked
            || pitch < w
            || w > self.max_dim
            || h > self.max_dim
        {
            return Ok(None);
        }
        // A texture over kept resolves and bytes no resolve wrote (resolves
        // into tiles of a larger surface) gets one kept buffer over all of
        // it and its mips, made from guest memory with the resolves merged
        // in, so it is decoded on the GPU too and later resolves into it
        // stay there.
        let i = match self
            .mirrors
            .iter()
            .position(|m| m.lo <= addr && end <= m.hi)
        {
            Some(i) => i,
            None => {
                let (lo, hi) =
                    chain_range(fetch).map_or((addr, end), |(a, b)| (a.min(addr), b.max(end)));
                if hi - lo > self.max_storage {
                    return Ok(None);
                }
                match self.mirror(mem, lo, hi, false)? {
                    Some(i) => i,
                    None => return Ok(None),
                }
            }
        };
        if !(addr - self.mirrors[i].lo).is_multiple_of(4) || !self.verify_read(i, mem, addr, end)? {
            return Ok(None);
        }
        // (width, height, pitch, guest address) of each level decoded.
        let mut levels = vec![(w, h, pitch, addr)];
        let (mut lo, mut hi) = (addr, end);
        // shortcut: the levels stop at the first one the kept resolve does
        // not hold (sampled LODs past it clamp to the last decoded level);
        // read those from guest memory if a capture keeps only some mips.
        for level in 1..=fetch.mip_range().1 {
            let Ok(m) = xenon_texture::mip_level(fetch, level) else {
                break;
            };
            let a = u64::from(fetch.mip_address & PHYSICAL_MASK) + m.offset as u64;
            let b = a + m.extent as u64;
            let mirror = &self.mirrors[i];
            if a < mirror.lo || mirror.hi < b || !(a - mirror.lo).is_multiple_of(4) {
                break;
            }
            if !self.verify_read(i, mem, a, b)? {
                return Ok(None);
            }
            levels.push((m.width, m.height, m.pitch_blocks, a));
            // shortcut: one range spans the base, the mips and any gap between
            // them, so a resolve into the gap re-decodes the chain; keep a
            // range per level if mips far from their base show up.
            (lo, hi) = (lo.min(a), hi.max(b));
        }
        // Only the rows resolves wrote since the last decode are decoded
        // again (all levels with mips). With a resolve in the open batch the
        // decode is recorded after it, so the batch's earlier draws sample
        // the old texels and later ones the new; otherwise it runs before
        // the batch (`pre`). A chain with a new mip count gets a new
        // texture, decoded whole, which no recorded draw can sample yet.
        // At a scale above 1 a base level that resolves wrote decodes from
        // their scaled copies instead: `s` times the texels, so draws at the
        // scale sample the drawn pixels, not their mean; rows no copy holds
        // (written before, or by another kind of resolve) are the guest
        // texels, each made `s` x `s`. Normalized coordinates and
        // xe_tfetch_size (the guest's size) need no change. A texture too
        // large for the host at the scale stays at the guest's size.
        let fits = w * self.scale <= self.max_dim && h * self.scale <= self.max_dim;
        // Two-float surfaces hold data (a frame's particle states, also read
        // as vertices), not colours: decoded at the guest's size, as the
        // guest path did. Mode numbers are per entry (`kept_entry`: 4
        // host bytes is kept_8888, else a kept_float one), so 8 and 9 mean
        // k_32_32_FLOAT only off kept_8888.
        let data = host_bytes != 4 && matches!(mode, 8 | 9);
        let bands = match levels.len() {
            1 if fits && !data => {
                let format = fetch.format.data_format() as u32;
                self.scaled_bands(i, (addr, pitch, guest_bytes, format), w, h)
            }
            _ => Vec::new(),
        };
        let scale = if bands.is_empty() { 1 } else { self.scale };
        let old = self.mirrors[i]
            .views
            .get(&decode_key(constant))
            .filter(|k| k.tex.mip_level_count() as usize == levels.len() && k.scale == scale);
        let (y0, y1) = match old {
            Some(k) => match k.stale {
                None => return Ok(Some((k.view.clone(), k.lo, k.hi))),
                Some(rows) => rows,
            },
            None => (0, h),
        };
        let tex = match old {
            Some(k) => k.tex.clone(),
            None => self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("kept resolve texture"),
                size: wgpu::Extent3d {
                    width: w * scale,
                    height: h * scale,
                    depth_or_array_layers: 1,
                },
                mip_level_count: levels.len() as u32,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: host,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
                view_formats: &[],
            }),
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let kept = kept_entry(host_bytes);
        let (entry, pipeline) = (DECODE_ENTRIES[kept], self.decode_pipeline(kept));
        // After a resolve recorded in the batch, the decode runs after it:
        // with `decode_in_batch` (the default) it is recorded in the batch,
        // after the resolve, so the batch's earlier draws still sample the
        // old texels first; without, the batch is flushed and the decode
        // runs before the next one (`pre`).
        if self.resolve_pending && !self.decode_in_batch {
            self.flush()?;
        }
        let mut pre = (!self.resolve_pending).then(|| {
            self.pre
                .take()
                .unwrap_or_else(|| self.device.create_command_encoder(&Default::default()))
        });
        let pipeline = &pipeline;
        let jobs = self.kept_decodes(i, &levels, &bands, scale, (y0, y1));
        for Decode {
            level,
            w: lw,
            y0: ly0,
            rows,
            pitch: lpitch,
            offset,
            up,
            src,
            to_y,
        } in jobs
        {
            let params = [
                lw,
                rows,
                lpitch,
                fetch.endian as u32,
                u32::from(fetch.swizzle),
                offset,
                // row_words: the kept_* entries store to the texture, not rows.
                0,
                ly0,
                mode,
                up,
                to_y,
                level as u32,
            ];
            // The level is in the parameters (in pad2, which the shader does
            // not read), so the texture names the view.
            let key = (kept, params, src.clone(), tex.clone());
            let bg = match self.mirrors[i].decodes.get(&key) {
                Some(bg) => bg.clone(),
                None => {
                    // The group holds the parameters, which never change.
                    let uniform = self.buffer(
                        "decode params",
                        &to_bytes(&params),
                        wgpu::BufferUsages::UNIFORM,
                    );
                    let view = tex.create_view(&wgpu::TextureViewDescriptor {
                        base_mip_level: level as u32,
                        mip_level_count: Some(1),
                        ..Default::default()
                    });
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some(entry),
                        layout: &pipeline.get_bind_group_layout(0),
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 5,
                                resource: src.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 7,
                                resource: uniform.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                // kept_rgba8, kept_rgba16f, kept_rgba32f.
                                binding: 8 + (kept - KEPT_ENTRY) as u32,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                        ],
                    });
                    // Keyed by the buffer's and texture's identity, which
                    // never changes.
                    let m = &mut self.mirrors[i];
                    // A group holds its texture and buffer: once either is
                    // no longer the mirror's (a kept texture made again at
                    // another scale, a scaled copy's buffer replaced), the
                    // group only keeps it alive, tens of MB at a drawing
                    // scale above 1.
                    if m.decodes.len() >= 8 {
                        let (views, scaled, buf) = (&m.views, &m.scaled, &m.buf);
                        m.decodes.retain(|(_, _, b, t), _| {
                            views.values().any(|k| k.tex == *t)
                                && (b == buf || scaled.iter().any(|c| c.buf == *b))
                        });
                    }
                    // Rows decoded again vary with the resolves: a bound.
                    if m.decodes.len() >= 64 {
                        m.decodes.clear();
                    }
                    m.decodes.insert(key, bg.clone());
                    bg
                }
            };
            let groups = (lw.div_ceil(8), rows.div_ceil(8));
            let dispatch = |pass: &mut wgpu::ComputePass<'_>| {
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &bg, &[]);
                pass.dispatch_workgroups(groups.0, groups.1, 1);
            };
            // In the batch the dispatch joins an open compute pass (the
            // resolve's).
            match pre.as_mut() {
                Some(enc) => {
                    dispatch(&mut enc.begin_compute_pass(&Default::default()));
                    self.timings.compute_passes += 1;
                }
                None => dispatch(self.compute_pass(PassEnd::Decode)),
            }
        }
        if pre.is_some() {
            self.pre = pre;
        }
        if let Some(e) = block_on(scope.pop()) {
            return Err(Skip::Fatal(Error::Gpu(e.to_string())));
        }
        let view = tex.create_view(&Default::default());
        // By the fields the texels depend on: draws that sample one resolve
        // with other clamps or filters (a frame did with three) share it.
        self.mirrors[i].views.insert(
            decode_key(constant),
            Kept {
                tex,
                view: view.clone(),
                lo,
                hi,
                block: u64::from(pitch) * 32 * guest_bytes,
                stale: None,
                scale,
            },
        );
        Ok(Some((view, lo, hi)))
    }

    /// Host texture of `fetch`, memo key `constant` ([`memo_key`]), in
    /// `shape` ([`host_shape`]), from the cache or decoded.
    /// Formats whose values do not fit 8-bit unorm, and fetches with a signed
    /// component, upload as floats; unsigned DXT1..5 as BC blocks where
    /// [`bc_blocks`] takes them. The cache key holds the whole fetch
    /// constant (sign bits included), so signed and unsigned views of the
    /// same bytes are separate textures. The mip levels of
    /// [`xenon_texture::mip_fetches`] are read after the base (left out
    /// when [`reads_base`] is false), up to the first that cannot be read.
    fn guest_texture(
        &mut self,
        constant: [u32; 6],
        shape: (wgpu::TextureDimension, u32),
        fetch: &xenon_texture::TextureFetch,
        mem: &dyn GuestMemory,
        report: &mut Report,
    ) -> Result<wgpu::TextureView, String> {
        let addr = fetch.base_address & PHYSICAL_MASK;
        let base = reads_base(fetch);
        let len = match base {
            true => xenon_texture::bytes_needed(fetch).map_err(|e| e.to_string())?,
            false => 0,
        };
        let mut bytes = std::mem::take(&mut self.texture_scratch);
        bytes.resize(len, 0);
        let read = !base || mem.read_into(addr, &mut bytes);
        if read {
            for (a, b) in xenon_texture::mip_fetches(fetch).map_while(|m| level_range(&m)) {
                let at = bytes.len();
                bytes.resize(at + (b - a) as usize, 0);
                if !mem.read_into(a as u32, &mut bytes[at..]) {
                    bytes.truncate(at);
                    break;
                }
            }
        }
        let view = if read {
            self.texture_from(constant, shape, fetch, &bytes, report)
        } else {
            Err(xenon_texture::Error::TooShort {
                needed: len,
                got: 0,
            }
            .to_string())
        };
        self.texture_scratch = bytes;
        view
    }

    /// [`Self::guest_texture`] from the guest bytes `bytes` of `fetch`: the
    /// base level's when [`reads_base`], then each mip level's in turn.
    fn texture_from(
        &mut self,
        constant: [u32; 6],
        shape: (wgpu::TextureDimension, u32),
        fetch: &xenon_texture::TextureFetch,
        bytes: &[u8],
        report: &mut Report,
    ) -> Result<wgpu::TextureView, String> {
        let base = reads_base(fetch);
        let base_len = match base {
            true => xenon_texture::bytes_needed(fetch).map_err(|e| e.to_string())?,
            false => 0,
        };
        let ranges = level_ranges(fetch);
        if ranges.is_empty() {
            return Err("texture without levels to read".into());
        }
        // (fetch, offset in `bytes`, length) of each mip level read.
        let mut mips = Vec::new();
        let mut at = base_len;
        for m in xenon_texture::mip_fetches(fetch) {
            let Some((a, b)) = level_range(&m) else { break };
            let len = (b - a) as usize;
            if bytes.len() < at + len {
                break;
            }
            mips.push((m, at, len));
            at += len;
        }
        if !base && mips.is_empty() {
            return Err("texture without its base or a mip level read".into());
        }
        report.timings.hashed_bytes += bytes.len() as u64;
        // Hashed a page at a time, so a later write is checked page by page.
        let at_base = u64::from(fetch.base_address & PHYSICAL_MASK);
        let segments = (base.then_some((at_base, 0, base_len)).into_iter()).chain(
            mips.iter()
                .filter_map(|(m, at, len)| Some((level_range(m)?.0, *at, *len))),
        );
        let (pages, hash) = page_hashes(bytes, segments);
        let key = (decode_key(constant), hash);
        if let Some((view, _, used)) = self.texture_cache.get_mut(&key) {
            *used = self.replays;
            let view = view.clone();
            report.timings.rehash_hits += 1;
            report.timings.rehash_hit_bytes += bytes.len() as u64;
            self.texture_memo.insert(
                constant,
                TextureMemo::new(view.clone(), ranges, Some(key), pages, self.replays),
            );
            return Ok(view);
        }
        let (host, levels, on_gpu) =
            self.decode_levels(fetch, shape, bytes, base, base_len, &mips)?;
        let (width, height) = (levels[0].0, levels[0].1);
        if !fits_host(shape, width, height, &self.device.limits()) {
            return Err(format!("texture {width}x{height}x{}", shape.1));
        }
        // GPU bytes, the levels left as zeros included (a layered texture
        // has its base alone: mip_fetches lays out only single-slice 2D
        // chains).
        let (bw, bh) = host.block_dimensions();
        let block = u64::from(host.block_copy_size(None).unwrap_or(4)) * u64::from(shape.1);
        let blocks = |w: u32, h: u32| u64::from(w.div_ceil(bw)) * u64::from(h.div_ceil(bh));
        let len: u64 = levels.iter().map(|&(w, h, _)| blocks(w, h) * block).sum();
        // Host texel bytes of the levels with texels, decoded here or there.
        let uploaded: u64 = levels
            .iter()
            .map(|(w, h, t)| match t {
                Some(Texels::Cpu(d)) => d.len() as u64,
                Some(Texels::Gpu(..)) => blocks(*w, *h) * block,
                None => 0,
            })
            .sum();
        report.timings.textures_uploaded += 1;
        report.timings.textures_gpu_decoded += u32::from(on_gpu);
        report.timings.texture_bytes += uploaded;
        let bucket = match host {
            wgpu::TextureFormat::Rgba8Unorm => 0,
            _ if host.is_compressed() => 1,
            wgpu::TextureFormat::Rgba16Float => 2,
            wgpu::TextureFormat::Rgba32Float => 3,
            _ => 4,
        };
        let by = &mut report.timings.uploads_by_format[bucket];
        by.0 += 1;
        by.1 += uploaded;
        let tex = self.upload_levels(host, shape, bytes, &levels, wgpu::TextureUsages::empty())?;
        let view = tex.create_view(&Default::default());
        let key_hash = hash_bytes(&to_bytes(&key.0)) ^ key.1;
        if self.texture_evicted.remove(&key_hash) {
            report.timings.textures_reuploaded += 1;
        }
        self.texture_cache_bytes -=
            drop_stale(&mut self.texture_latest, &mut self.texture_cache, key);
        let limit = self.texture_cache_limit;
        if self.texture_cache_bytes + len > limit
            || self.texture_cache.len() >= self.texture_cache_count
        {
            self.evict_textures(limit.saturating_sub(len), report);
        }
        self.texture_cache_bytes += len;
        self.texture_cache
            .insert(key, (view.clone(), len, self.replays));
        self.texture_memo.insert(
            constant,
            TextureMemo::new(view.clone(), ranges, Some(key), pages, self.replays),
        );
        Ok(view)
    }

    /// The host format and levels (width, height, texels; the base
    /// first) of the guest texture `fetch` in `shape` ([`host_shape`]) from
    /// its guest bytes `bytes`: the base's `base_len` when `base`
    /// ([`reads_base`]), then each of `mips` (fetch, offset in `bytes`,
    /// length). Decoded on the GPU where [`gpu_plan`] takes the whole chain
    /// (single-layer 2D textures), else on the CPU; and whether on the GPU.
    #[allow(clippy::type_complexity)]
    fn decode_levels(
        &self,
        fetch: &xenon_texture::TextureFetch,
        shape: (wgpu::TextureDimension, u32),
        bytes: &[u8],
        base: bool,
        base_len: usize,
        mips: &[(xenon_texture::TextureFetch, usize, usize)],
    ) -> Result<(wgpu::TextureFormat, Vec<(u32, u32, Option<Texels>)>, bool), String> {
        let mut bc = self.bc_textures && !fetch.sign.contains(&1);
        let float32 = self.float32_filterable;
        let gpu = match self.gpu_texture_decode && base && bytes.len() as u64 <= self.max_storage {
            true => gpu_plan(fetch, base_len, mips, bc, float32, self.max_storage),
            false => None,
        };
        let on_gpu = gpu.is_some();
        // Width, height and texels of each level; no texels for levels no
        // LOD samples (the base not read, levels below the first sampled),
        // which stay wgpu's zeros.
        let (host, levels) = match gpu {
            Some((host, plan)) => {
                let levels = plan
                    .into_iter()
                    .map(|(w, h, p)| (w, h, p.map(|(e, p)| Texels::Gpu(e, p))))
                    .collect();
                (host, levels)
            }
            None => {
                let mut levels = Vec::new();
                let mut host = None;
                if base {
                    let (h, width, height, data) =
                        decode_level(fetch, &bytes[..base_len], shape, bc, float32)
                            .map_err(|e| e.to_string())?;
                    host = Some(h);
                    levels.push((width, height, Some(Texels::Cpu(data))));
                } else {
                    // A BC texture's base is whole blocks, written or not.
                    bc &= fetch.width().is_multiple_of(4) && fetch.height().is_multiple_of(4);
                    levels.push((fetch.width(), fetch.height(), None));
                }
                let first = fetch.mip_range().0 as usize;
                for (level, &(m, at, len)) in (1..).zip(mips) {
                    if level < first {
                        levels.push((m.width(), m.height(), None));
                        continue;
                    }
                    // shortcut: the chain stops at a level that does not decode to
                    // the first level's host format (a DXT level not whole blocks)
                    // or at all; sampled LODs past it clamp to the last level kept.
                    let bc = bc && host.is_none_or(|h| h.is_compressed());
                    match decode_level(&m, &bytes[at..at + len], PLANE, bc, float32) {
                        Ok((h, w, hh, d)) if host.is_none_or(|host| host == h) => {
                            host = Some(h);
                            levels.push((w, hh, Some(Texels::Cpu(d))));
                        }
                        _ => break,
                    }
                }
                // A cut chain ends at a level with texels, which LODs past it reach.
                while levels.last().is_some_and(|l| l.2.is_none()) {
                    levels.pop();
                }
                let Some(host) = host else {
                    return Err("texture whose first sampled mip level does not decode".into());
                };
                (host, levels)
            }
        };
        Ok((host, levels, on_gpu))
    }

    /// A `host` texture of `levels` (width, height, texels), the first one
    /// the base: CPU-decoded texels written with the queue, GPU ones
    /// decoded from `bytes` (the guest bytes [`Drawer::texture_from`]
    /// takes) by compute passes recorded in `pre`, which runs before the
    /// open batch: the texture is new, so no draw recorded yet samples it.
    /// `shape`: the dimension and depth or array layers ([`host_shape`]),
    /// which each level's CPU texels hold one after another. `usage` adds
    /// to the texture's usages.
    fn upload_levels(
        &mut self,
        host: wgpu::TextureFormat,
        (dimension, layers): (wgpu::TextureDimension, u32),
        bytes: &[u8],
        levels: &[(u32, u32, Option<Texels>)],
        usage: wgpu::TextureUsages,
    ) -> Result<wgpu::Texture, String> {
        if layers > 1 && levels.len() > 1 {
            return Err(format!("{layers}-layer texture with mip levels"));
        }
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("guest texture"),
            size: wgpu::Extent3d {
                width: levels[0].0,
                height: levels[0].1,
                depth_or_array_layers: layers,
            },
            mip_level_count: levels.len() as u32,
            sample_count: 1,
            dimension,
            format: host,
            usage: usage | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        // The guest bytes once, for every GPU level.
        let mut guest = None;
        for (level, (w, h, texels)) in levels.iter().enumerate() {
            let size = wgpu::Extent3d {
                width: *w,
                height: *h,
                depth_or_array_layers: layers,
            };
            let at = wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: level as u32,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            };
            match texels {
                None => {}
                Some(Texels::Cpu(data)) => {
                    // Rows of blocks: a BC row holds four rows of texels.
                    let rows = h / host.block_dimensions().1;
                    let layout = wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(data.len() as u32 / (rows * layers)),
                        rows_per_image: Some(rows),
                    };
                    self.queue.write_texture(at, data, layout, size);
                }
                Some(Texels::Gpu(entry, params)) => {
                    if guest.is_none() {
                        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("guest texture bytes"),
                            size: (bytes.len() as u64).next_multiple_of(4).max(4),
                            usage: wgpu::BufferUsages::STORAGE,
                            mapped_at_creation: true,
                        });
                        let mut view = buf
                            .slice(..)
                            .get_mapped_range_mut()
                            .map_err(|e| e.to_string())?;
                        view.slice(..bytes.len()).copy_from_slice(bytes);
                        drop(view);
                        buf.unmap();
                        guest = Some(buf);
                    }
                    let guest = guest.clone().expect("made above");
                    let pipeline = self.decode_pipeline(*entry);
                    let (cols, rows, row_words) = (params[0], params[1], params[6]);
                    let uniform = self.buffer(
                        "decode params",
                        &to_bytes(params),
                        wgpu::BufferUsages::UNIFORM,
                    );
                    let out = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("decoded texels"),
                        size: u64::from(row_words) * 4 * u64::from(rows),
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                        mapped_at_creation: false,
                    });
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some(DECODE_ENTRIES[*entry]),
                        layout: &pipeline.get_bind_group_layout(0),
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 5,
                                resource: guest.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 6,
                                resource: out.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 7,
                                resource: uniform.as_entire_binding(),
                            },
                        ],
                    });
                    let enc = self.pre.get_or_insert_with(|| {
                        self.device.create_command_encoder(&Default::default())
                    });
                    {
                        let mut pass = enc.begin_compute_pass(&Default::default());
                        pass.set_pipeline(&pipeline);
                        pass.set_bind_group(0, &bg, &[]);
                        pass.dispatch_workgroups(cols.div_ceil(8), rows.div_ceil(8), 1);
                    }
                    self.timings.compute_passes += 1;
                    let layout = wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row_words * 4),
                        rows_per_image: Some(rows),
                    };
                    let src = wgpu::TexelCopyBufferInfo {
                        buffer: &out,
                        layout,
                    };
                    enc.copy_buffer_to_texture(src, at, size);
                }
            }
        }
        Ok(tex)
    }

    /// Evicts least recently used textures until the cache holds at most
    /// 3/4 of `room` bytes and of `texture_cache_count` textures, so
    /// evictions come in batches, not per upload.
    /// Views still bound in the open batch stay alive through their clones.
    fn evict_textures(&mut self, room: u64, report: &mut Report) {
        let goal = room / 4 * 3;
        let mut by_age: Vec<_> = self
            .texture_cache
            .iter()
            .map(|(k, &(_, len, used))| (used, len, *k))
            .collect();
        by_age.sort_unstable_by_key(|e| e.0);
        // shortcut: the evicted-key set only feeds a counter; cleared
        // when large, which undercounts re-uploads after that.
        if self.texture_evicted.len() > 1 << 16 {
            self.texture_evicted.clear();
        }
        // A view hashes by its id, which never changes.
        #[allow(clippy::mutable_key_type)]
        let mut gone = HashSet::default();
        for (_, len, k) in by_age {
            if self.texture_cache_bytes <= goal
                && self.texture_cache.len() <= self.texture_cache_count * 3 / 4
            {
                break;
            }
            if let Some((view, _, _)) = self.texture_cache.remove(&k) {
                gone.insert(view);
            }
            self.texture_cache_bytes -= len;
            if self.texture_latest.get(&k.0) == Some(&k.1) {
                self.texture_latest.remove(&k.0);
            }
            self.texture_evicted
                .insert(hash_bytes(&to_bytes(&k.0)) ^ k.1);
            report.timings.textures_evicted += 1;
        }
        // Only the memo entries, sets and groups holding evicted views go:
        // dropping them all made every later draw hash and bind again.
        let mut dropped = Vec::new();
        self.texture_memo.retain(|c, m| {
            let keep = !gone.contains(&m.view);
            if !keep {
                dropped.push(*c);
            }
            keep
        });
        for c in dropped {
            self.drop_texture_sets_of(&c);
        }
        (self.texture_suspect).retain(|_, (m, _)| !gone.contains(&m.view));
        self.prune_texture_sets();
        // It may hold an evicted view; the next draw looks its set up.
        self.last_texture_set = None;
        (self.texture_groups).retain(|(_, slots), _| !slots.iter().any(|(v, _)| gone.contains(v)));
    }

    fn sampler(
        &mut self,
        fetch: &xenon_texture::TextureFetch,
        overrides: Option<[u8; 4]>,
        report: &mut Report,
    ) -> wgpu::Sampler {
        for c in fetch.clamp {
            let (m, exact) = sampler_address(c, self.clamp_to_border);
            if !exact {
                report.warn(format!("texture clamp mode {c} drawn as {m:?}"));
            }
        }
        let k = sampler_diagnostics(
            sampler_key(fetch, overrides, self.clamp_to_border),
            self.force_aniso,
            self.force_linear,
        );
        let device = &self.device;
        // As Xenia's sampler: LODs from the first mip level the fetch
        // samples; base map mip filtering is point at that level (+0.25
        // keeps magnification apart from minification).
        self.samplers
            .entry(k)
            .or_insert_with(|| {
                device.create_sampler(&wgpu::SamplerDescriptor {
                    label: Some("guest sampler"),
                    address_mode_u: k.address[0],
                    address_mode_v: k.address[1],
                    address_mode_w: k.address[2],
                    mag_filter: k.mag,
                    min_filter: k.min,
                    mipmap_filter: k.mip,
                    lod_min_clamp: k.min_level as f32,
                    lod_max_clamp: if k.base_map {
                        k.min_level as f32 + 0.25
                    } else {
                        32.0
                    },
                    anisotropy_clamp: k.anisotropy,
                    border_color: k.border,
                    ..Default::default()
                })
            })
            .clone()
    }

    /// Pixel parameter generation of the draw: SQ_PROGRAM_CNTL.param_gen
    /// (bit 18) into register SQ_CONTEXT_MISC.param_gen_pos (bits 8..16),
    /// as Xenia's GetInterpolatorInputMask and pipeline caches set it up.
    // shortcut: any register below 16 is written, where Xenia also requires
    // it below the program's register count (static bound or ps_num_reg);
    // differs only for a program that reads registers it never declares.
    fn param_gen(&self, topology: wgpu::PrimitiveTopology, polygonal: bool) -> Option<ParamGen> {
        use wgpu::PrimitiveTopology as T;
        if self.regs.get(regs::SQ_PROGRAM_CNTL) & (1 << 18) == 0 {
            return None;
        }
        let register = (self.regs.get(regs::SQ_CONTEXT_MISC) >> 8) & 0xFF;
        let primitive = match topology {
            _ if polygonal => ParamGenPrimitive::Polygon,
            T::LineList | T::LineStrip => ParamGenPrimitive::Line,
            T::PointList => ParamGenPrimitive::Point,
            _ => ParamGenPrimitive::Other,
        };
        (register < 16).then_some(ParamGen {
            register,
            primitive,
        })
    }

    /// Stages the parts of a draw in the arena, or finds them staged: the
    /// guest window the stages' vertex fetches read (`vf_mask`), the
    /// constants, each stage's float constants (none for the pixel stage
    /// without `ps`, its translation and program hash), the indices and the
    /// draw record. Returns the slices in group 0 binding order.
    #[allow(clippy::too_many_arguments)]
    fn stage_parts(
        &mut self,
        vs_t: &Translated,
        ps: Option<(&Translated, u64)>,
        vf_mask: u128,
        idx: &HostIndices,
        rect_list: bool,
        (w, h): (u32, u32),
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<StagedParts, Skip> {
        let reach = &mut self.window_scratch.reach;
        reach.clear();
        reach.extend(&vs_t.info.vertex_fetch_reach);
        if let Some((ps_t, _)) = ps {
            reach.extend(&ps_t.info.vertex_fetch_reach);
        }
        let indices = offset_range(idx.min_max, self.regs.get(regs::VGT_INDX_OFFSET));
        let (mut read, window_base, rebase, staged) =
            self.guest_window(vf_mask, indices, mem, report)?;
        let gen = self.consts_gen;
        let consts = match &self.consts_built {
            Some((g, c)) if *g == gen => *c,
            _ => {
                let c = consts_prefix(&self.regs);
                self.consts_built = Some((gen, c));
                c
            }
        };
        let suffix = consts_suffix(&self.regs, window_base, &rebase);
        let epi = state::epilogue(&self.regs, w, h, self.scale);
        // The indices are staged once and bound again by later draws of
        // them until the arena wraps: a frame draws the same meshes many
        // times, kilobytes of indices each. (Rectangle lists read them in
        // the vertex shader, binding 3, and draw without an index buffer.)
        let mut kept_index = idx.staged_in(self.arena_epoch);
        // The window and constants staged earlier (in this batch or one
        // submitted since) are bound again, unless the arena wrapped since
        // (it is then overwritten) or would wrap to stage the rest.
        let mut kept_window =
            staged.filter(|((a, b, s), _)| self.window_memo.get(a) == Some(&(*b, *s)));
        let mut kept_consts = (self.staged_consts.as_ref())
            .filter(|(g, s, _)| *g == gen && *s == suffix)
            .map(|&(_, _, s)| s);
        // Each stage's float constants: those it reads, staged again only
        // when one of the stage's registers was written since.
        let float_masks = [Some(&vs_t.info), ps.map(|(ps_t, _)| &ps_t.info)]
            .map(|info| info.and_then(ShaderInfo::float_consts_bound));
        let float_keys = [0, 1].map(|i| float_masks[i].map(|m| (self.float_gens[i], m)));
        // The player's pixel shader constants for this shader: staged anew
        // and never kept, as the registers no longer say what was staged.
        let ps_set: Vec<(u32, [u32; 4])> = (self.ps_constants.iter())
            .filter(|p| ps.is_some_and(|(_, hash)| p.0 == hash))
            .map(|p| (p.1, p.2.map(f32::to_bits)))
            .collect();
        let mut kept_floats = [0, 1].map(|i| {
            (self.staged_floats[i].zip(float_keys[i]))
                .filter(|((k, _), key)| k == key && (i == 0 || ps_set.is_empty()))
                .map(|((_, s), _)| s)
        });
        // Whether all of it fits is decided on the sizes alone: a stage's
        // float constants are written only once it is known to stage them.
        let float_len = [0, 1].map(|i| {
            float_masks[i].map(|m| 16 * m.iter().map(|w| w.count_ones() as usize).sum::<usize>())
        });
        // The arena bytes of each part, staged in this order: the window
        // (its parts, the kept window read again, or one empty part for no
        // window), constants, float constants, indices and the record
        // (the epilogue, then where the others are).
        let window_need = match staged {
            Some(((lo, hi, _), _)) => self.staged_size(hi - lo),
            None if read.is_empty() => self.staged_size(0),
            None => (read.iter())
                .map(|&(lo, hi)| self.staged_size(hi - lo))
                .sum(),
        };
        let consts_need = self.staged_size(CONSTS_BYTES as u64);
        let float_need = float_len.map(|n| n.map_or(0, |n| self.staged_size(n as u64)));
        let epi_need = self.staged_size(4 * RECORD_WORDS as u64);
        let index_need = self.staged_size(idx.bytes.len() as u64);
        // Of the parts, those staged (not kept).
        let need = |window: bool, consts: bool, floats: [bool; 2], index: bool| {
            let part = |staged: bool, n: u64| if staged { n } else { 0 };
            part(window, window_need)
                + part(consts, consts_need)
                + part(floats[0], float_need[0])
                + part(floats[1], float_need[1])
                + epi_need
                + part(index, index_need)
        };
        let any_kept = kept_window.is_some()
            || kept_consts.is_some()
            || kept_floats != [None; 2]
            || kept_index.is_some();
        if any_kept
            && !self.fits(need(
                kept_window.is_none(),
                kept_consts.is_none(),
                kept_floats.map(|k| k.is_none()),
                kept_index.is_none(),
            ))
        {
            // Staging all of it submits the batch in `reserve`; a kept
            // window is read again below.
            (kept_window, kept_consts, kept_floats, kept_index) = (None, None, [None; 2], None);
        }
        if let (Some(((lo, hi, _), _)), None) = (staged, kept_window) {
            if self.kept_vertices(mem, lo, hi).is_none() {
                self.sync(mem, lo, hi)?;
            }
            read = vec![(lo, hi)];
        }
        if kept_window.is_none() {
            report.timings.guest_bytes += read.iter().map(|(lo, hi)| hi - lo).sum::<u64>();
        }
        // A full arena submits the batch in `reserve`: submit time, not
        // guest data.
        let submit = self.timings.submit;
        self.reserve(need(
            kept_window.is_none(),
            kept_consts.is_none(),
            kept_floats.map(|k| k.is_none()),
            kept_index.is_none(),
        ))?;
        let window_slice = match kept_window {
            Some((w, len)) => {
                self.timings.windows_reused += 1;
                self.timings.reused_bytes += len;
                w.2
            }
            None => {
                // The window's parts are read straight into the staging
                // area; the parts after the first end the window's binding.
                let mut first_last = None;
                for &(lo, hi) in &read {
                    let kept = self.kept_vertices(mem, lo, hi);
                    // A kept part is zeros here, then copied from the kept
                    // resolve after the batch's upload of them.
                    let Some(s) = self.push((hi - lo) as usize, |b| {
                        kept.is_some() || mem.read_into(lo as u32, b)
                    }) else {
                        return unsupported(format!(
                            "vertex data at 0x{lo:08X}..0x{hi:08X} not readable"
                        ));
                    };
                    if let Some(i) = kept {
                        // In the batch before the draw's pass, which a copy ends.
                        self.end_pass(PassEnd::Copy);
                        let (m, arena) = (&self.mirrors[i], self.arena.as_ref().expect("staged"));
                        let batch = Batch::of(&mut self.batch, &self.device);
                        (batch.enc).copy_buffer_to_buffer(&m.buf, lo - m.lo, arena, s.0, hi - lo);
                        self.timings.kept_windows += 1;
                    }
                    first_last = Some((first_last.map_or(s, |(f, _)| f), s));
                }
                let (first, last) = first_last.unwrap_or_else(|| {
                    let s = self.push_bytes(&[]);
                    (s, s)
                });
                if let [(lo, hi)] = read[..] {
                    // None holds this window (it was read), so those it
                    // holds are the ones from `lo` that end by `hi`.
                    let inside: Vec<u64> = (self.window_memo.range(lo..))
                        .take_while(|(_, (b, _))| *b <= hi)
                        .map(|(&a, _)| a)
                        .collect();
                    for a in inside {
                        self.window_memo.remove(&a);
                    }
                    self.window_memo.insert(lo, (hi, first));
                    self.window_memo_span = self.window_memo_span.max(hi - lo);
                }
                (first.0, last.0 + last.1 - first.0)
            }
        };
        let consts_slice = match kept_consts {
            Some(s) => {
                self.timings.consts_reused += 1;
                s
            }
            None => {
                let s = (self.push(CONSTS_BYTES, |b| {
                    let (prefix, rest) = b.split_at_mut(4 * consts.len());
                    words_into(&consts, prefix);
                    words_into(&suffix, rest);
                    true
                }))
                .expect("constants staged");
                self.staged_consts = Some((gen, suffix, s));
                s
            }
        };
        // A stage that reads no float constant declares no binding for
        // them: the group still needs one, so the constants' first words.
        let mut float_slices = [(consts_slice.0, 16); 2];
        for i in 0..2 {
            let Some(key) = float_keys[i] else { continue };
            float_slices[i] = match kept_floats[i] {
                Some(s) => s,
                None => {
                    let len = float_len[i].expect("float constants read");
                    let s = self.push(len, |_| true).expect("float constants staged");
                    let at = (s.0 - self.staged_base) as usize;
                    let set = if i == 1 { &ps_set[..] } else { &[] };
                    float_consts(
                        &self.regs,
                        i as u32,
                        &key.1,
                        set,
                        &mut self.staged[at..at + len],
                    );
                    self.staged_floats[i] = set.is_empty().then_some((key, s));
                    s
                }
            };
        }
        let index_slice = match kept_index {
            Some(s) => {
                self.timings.indices_reused += 1;
                s
            }
            None => {
                let s = self.push_bytes(&idx.bytes);
                idx.set_staged(self.arena_epoch, s.0);
                s
            }
        };
        let record = record_words(&epi, window_slice, consts_slice, index_slice, float_slices);
        let record_slice = (self.push(4 * record.len(), |b| {
            words_into(&record, b);
            true
        }))
        .expect("draw record staged");
        // Binding 3 is unused but for rectangle lists: then the indices.
        let rect_slice = if rect_list { index_slice } else { record_slice };
        // In binding order.
        let slices = [
            window_slice,
            consts_slice,
            record_slice,
            rect_slice,
            float_slices[0],
            float_slices[1],
        ];
        Ok(StagedParts {
            slices,
            record_slice,
            index_slice,
            read,
            flushed: self.timings.submit - submit,
        })
    }

    /// Group 0 of a draw whose parts are at `slices` ([`StagedParts`]), its
    /// dynamic offsets (all 0 in [`Group0::Record`]) and the arena.
    fn group0_of(
        &mut self,
        slices: &[(u64, u64); 6],
    ) -> Result<(wgpu::BindGroup, [u32; 6], wgpu::Buffer), Skip> {
        let arena = self.arena.clone().expect("staged");
        let mut offsets = [0u32; 6];
        for (o, &(offset, _)) in offsets.iter_mut().zip(slices) {
            *o = u32::try_from(offset)
                .map_err(|_| Skip::Unsupported("draw data past 4 GiB of the arena".into()))?;
        }
        let g0 = if self.group0_mode == Group0::Record {
            // One group for every draw: their records say where their parts
            // are.
            offsets = [0; 6];
            let (device, group0) = (&self.device, &self.group0);
            (self.record_group.get_or_insert_with(|| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("draw group 0 (record)"),
                    layout: group0,
                    entries: &[0, 1].map(|binding| wgpu::BindGroupEntry {
                        binding,
                        resource: arena.as_entire_binding(),
                    }),
                })
            }))
            .clone()
        } else {
            let mut sizes = slices.map(|s| s.1);
            // The float constant bindings at a power of two of at least their
            // size (the shader declares its count; the words past it go
            // unread), so draws of different shaders share a bind group: exact
            // sizes made thousands, past the cap that drops them all.
            for i in [4, 5] {
                let up = sizes[i].max(16).next_power_of_two();
                if slices[i].0 + up <= arena.size() {
                    sizes[i] = up;
                }
            }
            // Window sizes vary without end over a long run; start over past a
            // cap rather than keep every one.
            if self.arena_groups.len() >= ARENA_GROUP_CAP {
                self.arena_groups.clear();
            }
            let (device, group0) = (&self.device, &self.group0);
            self.arena_groups
                .entry(sizes)
                .or_insert_with(|| {
                    device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("draw group 0"),
                        layout: group0,
                        entries: &[0, 1, 2, 3, 4, 5].map(|i| wgpu::BindGroupEntry {
                            binding: i,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &arena,
                                offset: 0,
                                size: wgpu::BufferSize::new(sizes[i as usize]),
                            }),
                        }),
                    })
                })
                .clone()
        };
        Ok((g0, offsets, arena))
    }

    /// The host indices of draw `d` (expanded by `expand`; `strip`: restart
    /// marks are allowed), from the memo when its guest indices were
    /// looked up before and not written since.
    fn host_indices(
        &mut self,
        d: &Draw,
        expand: indices::Expand,
        strip: bool,
        mem: &mut Tracked,
    ) -> Result<Arc<HostIndices>, Skip> {
        let reset_on = self.regs.get(regs::PA_SU_SC_MODE_CNTL) & (1 << 21) != 0;
        let key = match d.source {
            xenon_gpu::IndexSource::Dma {
                address,
                buffer_indices,
                format,
                endian,
            } => Some((
                address,
                buffer_indices,
                format as u8,
                endian as u8,
                d.index_count,
                reset_on.then(|| self.regs.get(regs::VGT_MULTI_PRIM_IB_RESET_INDX)),
                expand as u8,
                strip,
            )),
            _ => None,
        };
        let memo = key
            .and_then(|k| self.index_memo.get(&k))
            .map(|e| e.2.clone());
        let idx = match memo {
            Some(idx) => idx,
            None => {
                let mut guest = (0, 0);
                if let xenon_gpu::IndexSource::Dma {
                    address, format, ..
                } = &d.source
                {
                    let a = u64::from(*address & PHYSICAL_MASK);
                    let len = u64::from(d.index_count) * format.bytes() as u64;
                    self.sync(mem, a, a + len)?;
                    guest = (a, a + len);
                }
                let mut idx = indices::guest_indices(&*mem, &d.source, d.index_count)
                    .map_err(Skip::Unsupported)?;
                if reset_on
                    && matches!(d.source, xenon_gpu::IndexSource::Dma { .. })
                    && indices::mark_resets(
                        &mut idx,
                        self.regs.get(regs::VGT_MULTI_PRIM_IB_RESET_INDX),
                    )
                    && !strip
                {
                    return unsupported("primitive reset outside strips");
                }
                let idx = indices::expand(idx, expand);
                let host = Arc::new(HostIndices {
                    bytes: to_bytes(&idx),
                    len: idx.len() as u32,
                    min_max: min_max(&idx),
                    staged: Default::default(),
                });
                if let Some(k) = key {
                    // Entries dropped by forget_guest still count until
                    // this clears them all.
                    self.index_memo_bytes += host.bytes.len();
                    if self.index_memo.len() >= INDEX_MEMO_CAP
                        || self.index_memo_bytes > INDEX_MEMO_BYTES
                    {
                        self.index_memo.clear();
                        self.index_memo_bytes = host.bytes.len();
                        self.index_memo_span = (u64::MAX, 0);
                    }
                    self.index_memo.insert(k, (guest.0, guest.1, host.clone()));
                    // Indices in the packet (no guest range) meet no write.
                    if guest.0 < guest.1 {
                        let span = &mut self.index_memo_span;
                        *span = (span.0.min(guest.0), span.1.max(guest.1));
                    }
                }
                host
            }
        };
        Ok(idx)
    }

    /// Draws `d`; Ok(false) when the state makes it draw nothing.
    fn draw(&mut self, d: &Draw, mem: &mut Tracked, report: &mut Report) -> Result<bool, Skip> {
        let mut t = Tick::now();
        let color_on = match self.regs.get(regs::RB_MODECONTROL) & 7 {
            4 => true,
            5 => false,
            0 => return self.export_only(d, mem, report),
            m => return unsupported(format!("draw with edram_mode {m}")),
        };
        // Xenia does not rasterize with surface pitch 0
        // (IsRasterizationPotentiallyDone in draw_util.cc); Direct3D leaves
        // RB_SURFACE_INFO at 0 until its first render target setup.
        if self.regs.get(regs::RB_SURFACE_INFO) & 0x3FFF == 0 {
            report.warn("draws with surface pitch 0 skipped (no rasterization, as Xenia)");
            return self.export_only(d, mem, report);
        }
        if self.regs.get(regs::VGT_OUTPUT_PATH_CNTL) & 3 != 0 {
            return unsupported("tessellated draws");
        }
        let (topology, expand) = indices::topology(d.primitive).map_err(Skip::Unsupported)?;
        let (Some(vs), Some(ps)) = (self.vs.clone(), self.ps.clone()) else {
            return unsupported("draw without both shaders loaded");
        };
        let rect_list = expand == indices::Expand::Rects;
        // Rectangle lists are not polygonal for Xenia (IsPrimitivePolygonal):
        // no face culling.
        let polygonal = !rect_list
            && matches!(
                topology,
                wgpu::PrimitiveTopology::TriangleList | wgpu::PrimitiveTopology::TriangleStrip
            );
        let param_gen = self.param_gen(topology, polygonal);
        let (vs_t, ps_t) = (
            self.translate(&vs, ShaderStage::Vertex, None)?,
            self.translate(&ps, ShaderStage::Pixel, param_gen)?,
        );
        // Before anything that skips the draw: exports run even when it
        // draws nothing (see `memexport`).
        if let Some(t) = vs_t.as_ref().filter(|t| t.info.memory_export) {
            self.export_memory(d, &vs, t, expand, is_strip(topology), mem, report)?;
        }
        let (Some(vs_t), Some(ps_t)) = (vs_t, ps_t) else {
            self.timings.draws_waiting += 1;
            return Ok(false);
        };
        // The shortcuts of `indices::topology` and the vertex translator,
        // named when a title takes them, so a wrong picture says why.
        if topology == wgpu::PrimitiveTopology::PointList {
            report.warn("point lists drawn as 1-pixel points (PA_SU_POINT_SIZE ignored)");
        }
        if vs_t.info.point_size_export_ignored {
            report.warn("vertex shader point size / edge flag / kill-vertex export dropped");
        }
        if !vs_t.info.writes_position {
            report.warn("vertex shader without a position export: its draws stay at position 0 and show nothing");
        }
        let surface = self.regs.get(regs::RB_SURFACE_INFO);
        // shortcut: MSAA targets are drawn with one sample per pixel (the
        // resolve then copies that sample); add samples if edges matter.
        if (surface >> 16) & 3 != 0 {
            report.warn("MSAA surfaces drawn and resolved single-sampled");
        }
        // Render target i is drawn when the pixel shader writes oC<i> and
        // RB_COLOR_MASK enables any of its channels (Xenia
        // GetNormalizedColorMask).
        let color_mask = self.regs.get(regs::RB_COLOR_MASK);
        let mut color: [Option<RenderTargetKey>; 4] = [None; 4];
        for rt in 0..4 {
            let written = ps_t.info.colour_targets_written & (1 << rt) != 0;
            if !color_on || !written || state::write_mask(color_mask, rt as u32).is_empty() {
                continue;
            }
            let key = RenderTargetKey::color(&self.regs, rt).map_err(Skip::Unsupported)?;
            if color
                .iter()
                .flatten()
                .any(|k| k.base_tiles == key.base_tiles)
            {
                report.warn("two render targets of one draw at the same EDRAM base; the later one is not drawn");
                continue;
            }
            color[rt] = Some(key);
        }
        let depth_control = self.regs.get(regs::RB_DEPTHCONTROL);
        let depth = state::depth(depth_control);
        let depth_key = depth.used().then(|| RenderTargetKey::depth(&self.regs));
        if color.iter().all(Option::is_none) && depth_key.is_none() {
            return Ok(false);
        }
        let cull = match state::cull(self.regs.get(regs::PA_SU_SC_MODE_CNTL)) {
            Some(c) if polygonal => c,
            Some(c) => (c.0, None),
            None if polygonal => return Ok(false),
            None => (wgpu::FrontFace::Ccw, None),
        };
        let mut stencil = state::stencil(
            depth_control,
            self.regs.get(regs::RB_STENCILREFMASK),
            self.regs.get(regs::RB_STENCILREFMASK_BF),
            polygonal,
            cull.1 == Some(wgpu::Face::Front),
        );
        let depth_format = depth_key.map(|k| self.host_format(k.format));
        if stencil.is_some() && !depth_format.is_some_and(|f| f.has_stencil_aspect()) {
            // shortcut: no host float depth format with stencil; needs
            // DEPTH32FLOAT_STENCIL8 or a separate stencil emulation.
            report.warn("stencil test on a 20e4 depth target without host stencil ignored");
            stencil = None;
        }
        let mut blends = [None; 4];
        for rt in (0..4).filter(|&rt| color[rt].is_some()) {
            blends[rt] = state::blend(self.regs.get(regs::RB_BLENDCONTROL_RT[rt]))
                .map_err(Skip::Unsupported)?;
            // shortcut: wgpu blends R32Float only with FLOAT32_BLENDABLE;
            // request it if a game blends into a 32-bit float target.
            if blends[rt].is_some()
                && matches!(
                    color[rt].map(|k| k.format),
                    Some(TargetFormat::Float32 | TargetFormat::Rg32Float)
                )
            {
                report.warn("blending into a 32-bit float render target drawn without blending");
                blends[rt] = None;
            }
            // shortcut: no blending into snorm16 where the host cannot (e.g.
            // lavapipe); emulate it in the shader if a game relies on it.
            if blends[rt].is_some()
                && !self.snorm16_blend
                && color[rt].is_some_and(|k| k.format.is_snorm16())
            {
                report.warn("blending into a 16-bit snorm render target drawn without blending");
                blends[rt] = None;
            }
            // shortcut: other blends whose factors read a texel (alpha
            // blending, SrcAlpha / OneMinusSrcAlpha, as a captured shadow
            // and blur chain draws) run on the value / 32 and take the
            // factor 32 times too small; emulate the blend in the shader
            // (Xenia's ROV path) if a game depends on it.
            if color[rt].is_some_and(|k| {
                k.format.is_snorm16()
                    && formats::fixed16_output_scale(k.format, blends[rt]).is_none()
            }) {
                report.warn("16-bit fixed-point blend of texel factors drawn on values / 32");
            }
        }
        let outputs: [Option<(u32, u32, i8, u32)>; 4] = std::array::from_fn(|rt| {
            let k = color[rt]?;
            // RB_COLOR_INFO bits 20..25: signed colour exponent bias.
            let bias = ((self.regs.get(regs::RB_COLOR_INFO_RT[rt]) << 6) as i32 >> 26) as i8;
            let clamp = formats::output_clamp(k.format, blends[rt]);
            if bias == 0 && clamp.is_none() {
                return None;
            }
            let (rgb, a, scale) = clamp.unwrap_or((f32::INFINITY, f32::INFINITY, 1.0));
            Some((rgb.to_bits(), a.to_bits(), bias, scale.to_bits()))
        });
        let ps_variant = if outputs.iter().any(Option::is_some) {
            Variant::Output(outputs)
        } else {
            Variant::Plain
        };
        let vs_variant = if rect_list {
            Variant::RectList
        } else {
            Variant::Plain
        };
        // One blend constant for the pass: from the first blended target.
        let blend_rt = (0..4).find(|&rt| blends[rt].is_some()).unwrap_or(0);
        let (blend_rgba, exact) = state::blend_constant(
            self.regs.get(regs::RB_BLENDCONTROL_RT[blend_rt]),
            [
                regs::RB_BLEND_RED,
                regs::RB_BLEND_GREEN,
                regs::RB_BLEND_BLUE,
                regs::RB_BLEND_ALPHA,
            ]
            .map(|r| f32::from_bits(self.regs.get(r))),
        );
        if blends[blend_rt].is_some() && !exact {
            report.warn("blend uses the constant colour and its alpha in the colour channel; drawn with the colour");
        }

        let sample = self.part_draws.is_multiple_of(PART_SAMPLE);
        let stamp = || sample.then(Tick::now);
        let slow0 = sample.then(|| self.slow_work());
        let t_state = stamp();
        let idx = self.host_indices(d, expand, is_strip(topology), mem)?;
        if idx.len == 0 {
            return Ok(false);
        }

        // Every target of a draw has the surface pitch and the same height.
        let t_indices = stamp();
        let (w, h) = (surface & 0x3FFF, self.target_rows());
        let (sx, sy, sw, sh) = state::scissor(&self.regs, w, h);
        let rows = sy + sh;
        let msaa = (surface >> 16) & 3;
        // The open pass draws to these targets and they were written last:
        // `target` would transfer and make nothing, and the pass needs no
        // textures, so the lookups and handle copies are skipped (most draws
        // follow one to the same targets).
        let pass_key = (color, depth_key);
        let open = self.open_render_key();
        // Or the open pass holds them and more (see `covers`): the draw is
        // recorded there once its widened pipeline is made, and until then
        // gets its textures below and a pass of its own.
        let current = open
            .is_some_and(|o| o == pass_key || (self.superset_passes && covers(&o, &pass_key)))
            && (color.iter().flatten().chain(&depth_key))
                .all(|k| self.written.get(k).is_some_and(|w| w.stamp == self.clock));
        let mut color_tex: [Option<wgpu::Texture>; 4] = Default::default();
        let mut depth_tex = None;
        if !current {
            (color_tex, depth_tex) = self.targets_of(pass_key, rows, msaa, report)?;
        }
        if sw == 0 || sh == 0 {
            return Ok(false);
        }

        let t_targets = stamp();
        let vf_mask = vs_t.info.vertex_fetch_consts | ps_t.info.vertex_fetch_consts;
        let (extra, tex_mask) = key_bits(&vs_t.info, &ps_t.info);
        // Each slot has one sampler: the vertex stage's filters, else the
        // pixel stage's.
        let (vs_i, ps_i) = (&vs_t.info, &ps_t.info);
        let filters =
            |n: u32| vs_i.texture_filters[n as usize].or(ps_i.texture_filters[n as usize]);
        let both = vs_i.textures_used & ps_i.textures_used;
        if both & (vs_i.textures_3d_or_stacked ^ ps_i.textures_3d_or_stacked) != 0
            || both & (vs_i.textures_cube ^ ps_i.textures_cube) != 0
        {
            return unsupported(
                "texture slot fetched as 2D by one stage, 3D or stacked by the other, or as a cube by one",
            );
        }
        let differ = (0..32)
            .any(|n| both & (1 << n) != 0 && vs_i.texture_filters[n] != ps_i.texture_filters[n]);
        if differ || (vs_i.texture_filter_conflicts | ps_i.texture_filter_conflicts) != 0 {
            report.warn("texture fetches of one slot with different filters drawn with one");
        }
        let ps_extra = u16::from(ps_t.info.writes_depth && depth_format.is_none())
            | alpha_extra(
                self.regs.get(regs::RB_COLORCONTROL),
                ps_t.info.colour_targets_written & 1 != 0,
                color_on,
            );

        let key_stencil = stencil
            .as_ref()
            .and_then(|s| pipeline_stencil(s.0.clone(), cull.1));
        // The winding only matters to culling, two-sided stencil and the
        // facing flag of polygon parameter generation.
        let facing = cull.1.is_some()
            || key_stencil.as_ref().is_some_and(|s| s.front != s.back)
            || param_gen.is_some_and(|p| p.primitive == ParamGenPrimitive::Polygon);
        let key = PipelineKey {
            vs: vs.hash,
            vs_extra: extra,
            vs_variant,
            ps: ps.hash,
            ps_extra,
            ps_variant,
            ps_param_gen: param_gen,
            topology,
            color: std::array::from_fn(|rt| {
                color[rt].map(|k| {
                    let mask = state::write_mask(color_mask, rt as u32);
                    (k.format.wgpu(), pipeline_blend(blends[rt], mask), mask)
                })
            }),
            depth: depth_format.map(|f| (f, depth.write, depth.compare, key_stencil)),
            cull: (if facing { cull.0 } else { wgpu::FrontFace::Ccw }, cull.1),
            textures: tex_mask,
        };
        self.pipeline_uses += 1;
        // The key names the modules and the texture layout: a cached
        // pipeline needs neither looked up.
        let (pipeline, g1_layout) = match self.own_pipeline(&key) {
            Cached::Made(p, g1) => (p, g1),
            Cached::Failed(e) => return unsupported(e),
            Cached::Missing if self.async_pipelines => {
                // Drawn from a later replay on, once a worker made it.
                self.note_pipeline(&key, &vs, &ps);
                self.queue_pipeline(key, vs_t, ps_t);
                self.timings.draws_waiting += 1;
                return Ok(false);
            }
            Cached::Missing => {
                self.note_pipeline(&key, &vs, &ps);
                self.make_pipeline(key.clone(), &vs_t, &ps_t)?
            }
        };
        let wide = self.superset_pass(&key, pass_key, &vs_t, &ps_t)?;
        let t0 = t;
        self.timings.shaders += lap(&mut t);
        let slow = slow0.is_some_and(|s| s != self.slow_work());
        if !slow {
            self.part_draws = self.part_draws.wrapping_add(1);
        }
        if let (false, Some(a), Some(b), Some(c)) = (slow, t_state, t_indices, t_targets) {
            add_sampled(&mut self.timings.setup_parts, &[t0, a, b, c, t]);
        }

        let StagedParts {
            slices,
            record_slice,
            index_slice,
            read,
            flushed,
        } = self.stage_parts(
            &vs_t,
            Some((&ps_t, ps.hash)),
            vf_mask,
            &idx,
            rect_list,
            (w, h),
            mem,
            report,
        )?;
        self.timings.guest_data += lap(&mut t).saturating_sub(flushed);
        if self
            .texture_log
            .is_some_and(|h| h.is_none_or(|h| h == ps.hash))
        {
            let lod = vs_t.info.texture_explicit_lod | ps_t.info.texture_explicit_lod;
            let bias = vs_t.info.texture_lod_bias | ps_t.info.texture_lod_bias;
            for n in (0..32).filter(|n| tex_mask & (1 << n) != 0) {
                let c = self.regs.fetch_constant(n);
                let (lod, bias) = (lod & (1 << n) != 0, bias & (1 << n) != 0);
                report.warn(texture_log_line(ps.hash, n, c, lod, bias));
            }
        }
        // shortcut: a set found here does not report its textures'
        // warnings again; the first draw of the set in each memo epoch does.
        // The key is built in a kept list: a new one only when a set is
        // recorded below.
        let mut key = (tex_mask, std::mem::take(&mut self.texture_set_key));
        key.1.clear();
        let regs = &self.regs;
        (key.1).extend(
            (0..32)
                .filter(|n| tex_mask & (1 << n) != 0)
                .map(|n| (regs.fetch_constant(n), pack_filters(filters(n)))),
        );
        // Consecutive draws often bind one set: the last draw's, compared
        // without hashing.
        let (epoch, replay) = (self.texture_memo_epoch, self.replays);
        let repeated = (self.last_texture_set.as_ref()).and_then(|l| l.group(&key, epoch, replay));
        self.timings.texture_sets_repeated += u32::from(repeated.is_some());
        let set = repeated.or_else(|| {
            let (g, _, kept, keys, used) = (self.texture_sets.get_mut(&key))
                .filter(|(_, e, kept, _, _)| *e == epoch && kept.load(Ordering::Relaxed))?;
            // Once a replay: eviction would take its textures for old ones.
            if *used != replay {
                *used = replay;
                for k in keys.iter() {
                    if let Some((_, _, u)) = self.texture_cache.get_mut(k) {
                        *u = replay;
                    }
                }
            }
            let (g, kept) = (g.clone(), kept.clone());
            self.remember_texture_set(&key, &g, kept);
            Some(g)
        });
        self.texture_set_key = key.1;
        let mut textures = Vec::new();
        if set.is_none() {
            for n in (0..32).filter(|n| tex_mask & (1 << n) != 0) {
                let kind = slot_kind(tex_mask, n);
                textures.push(self.texture(n, filters(n), kind, mem, report)?);
            }
        }
        self.timings.textures += lap(&mut t);
        let (g0, offsets, arena) = self.group0_of(&slices)?;
        let record_form = self.group0_mode == Group0::Record;
        if self.texture_groups.len() >= TEXTURE_GROUP_CAP {
            self.texture_groups.clear();
        }
        let g1 = if let Some(g) = set {
            self.timings.texture_sets_reused += 1;
            g
        } else {
            let g = self.texture_group(tex_mask, textures, &g1_layout);
            if self.texture_sets.len() >= TEXTURE_GROUP_CAP {
                self.texture_sets.clear();
                self.texture_set_flags.clear();
                // Its kept flag is no longer cleared by guest writes.
                self.last_texture_set = None;
            }
            let constants: Vec<([u32; 6], u32)> = (0..32)
                .filter(|n| tex_mask & (1 << n) != 0)
                .map(|n| (self.regs.fetch_constant(n), pack_filters(filters(n))))
                .collect();
            // Only a set whose textures all came from the texture memo: a
            // texture that could not be read or decoded is drawn as zeros
            // with no memo entry, so no guest write would move the epoch
            // and the set would keep its zeros after the data is fixed.
            // (Slots without a texture fetch constant read no memory.)
            let memo_keys: Vec<[u32; 6]> = (0..32)
                .filter(|n| tex_mask & (1 << n) != 0)
                .map(|n| memo_key(self.regs.fetch_constant(n), slot_kind(tex_mask, n)))
                .collect();
            let found = constants.iter().zip(&memo_keys).all(|((c, _), k)| {
                xenon_texture::TextureFetch::decode(*c).fetch_type != 2
                    || self.texture_memo.contains_key(k)
            });
            if found {
                let kept = Arc::new(AtomicBool::new(true));
                for c in memo_keys
                    .iter()
                    .filter(|c| self.texture_memo.contains_key(*c))
                {
                    let flags = self.texture_set_flags.entry(*c).or_default();
                    // A set made again after its flag was cleared leaves the
                    // old one here: drop those as the list grows.
                    if flags.len() >= 64 {
                        flags.retain(|f| f.load(Ordering::Relaxed));
                    }
                    flags.push(kept.clone());
                }
                let keys = (memo_keys.iter())
                    .filter_map(|c| self.texture_memo.get(c).and_then(|m| m.key))
                    .collect();
                let epoch = self.texture_memo_epoch;
                let key = (tex_mask, constants);
                self.remember_texture_set(&key, &g, kept.clone());
                let set = (g.clone(), epoch, kept, keys, self.replays);
                (self.texture_sets).insert(key, set);
            }
            g
        };
        let t_groups = stamp();
        // The open pass on more targets, unless staging flushed the batch
        // and ended it.
        let (pipeline, use_key) = match wide {
            Some((p, open)) if self.pass_open(&open) => (p, open),
            _ => (pipeline, pass_key),
        };
        // Staging may have flushed the batch, ending the pass (or the open
        // pass holds more targets than the draw, with no pipeline for
        // that): then a pass begins on the draw's targets and needs them.
        if current && !self.pass_open(&use_key) {
            (color_tex, depth_tex) = self.targets_of(pass_key, rows, msaa, report)?;
        }
        let s = self.scale;
        let (pass, bound) = self.pass(use_key, &color_tex, depth_tex.as_ref(), TIMED_DRAWS);
        let t_pass = stamp();
        if bound.pipeline.as_ref() != Some(&pipeline) {
            pass.set_pipeline(&pipeline);
            bound.pipeline = Some(pipeline);
        }
        let bind_g0 = (bound.g0.as_ref()).is_none_or(|(g, o)| *g != g0 || *o != offsets);
        if bind_g0 {
            let dynamic: &[u32] = if record_form { &[] } else { &offsets };
            pass.set_bind_group(0, &g0, dynamic);
            bound.g0 = Some((g0, offsets));
        }
        if bound.g1.as_ref() != Some(&g1) {
            pass.set_bind_group(1, &g1, &[]);
            bound.g1 = Some(g1);
        }
        if bound.index.as_ref() != Some(&arena) {
            pass.set_index_buffer(arena.slice(..), wgpu::IndexFormat::Uint32);
            bound.index = Some(arena.clone());
        }
        // Bound in guest pixels, set in host ones.
        if bound.viewport != Some((w, h)) {
            pass.set_viewport(0.0, 0.0, (w * s) as f32, (h * s) as f32, 0.0, 1.0);
            bound.viewport = Some((w, h));
        }
        if bound.scissor != Some((sx, sy, sw, sh)) {
            pass.set_scissor_rect(sx * s, sy * s, sw * s, sh * s);
            bound.scissor = Some((sx, sy, sw, sh));
        }
        if let Some(&(_, reference)) = stencil.as_ref().filter(|s| bound.stencil != Some(s.1)) {
            pass.set_stencil_reference(reference);
            bound.stencil = Some(reference);
        }
        let blend = blend_rgba.map(f32::to_bits);
        if bound.blend != Some(blend) {
            pass.set_blend_constant(wgpu::Color {
                r: f64::from(blend_rgba[0]),
                g: f64::from(blend_rgba[1]),
                b: f64::from(blend_rgba[2]),
                a: f64::from(blend_rgba[3]),
            });
            bound.blend = Some(blend);
        }
        // The record form's shaders find the record by instance index.
        let instances = if record_form {
            let at = (record_slice.0 / u64::from(QUAD_BYTES)) as u32;
            at..at + 1
        } else {
            0..1
        };
        if rect_list {
            pass.draw(0..idx.len * 2, instances);
        } else {
            // Staged at the arena's alignment, so a whole u32 index.
            let first = (index_slice.0 / 4) as u32;
            pass.draw_indexed(first..first + idx.len, 0, instances);
        }
        // Recorded, not yet submitted: everything else that touches the
        // targets flushes the batch first, so stamps follow submit order.
        // The targets of one draw share its stamp: none is newer than
        // another, and the next draw to any of them finds no newer target.
        self.timings.group0_binds += u32::from(bind_g0);
        self.clock += 1;
        for k in color.into_iter().flatten() {
            self.stamp_written(k, rows, msaa);
        }
        if let Some(k) = depth_key.filter(|_| depth.write || stencil.is_some()) {
            self.stamp_written(k, rows, msaa);
        }
        let t0 = t;
        self.timings.submit += lap(&mut t);
        let slow = slow0.is_some_and(|s| s != self.slow_work());
        if let (false, Some(a), Some(b)) = (slow, t_groups, t_pass) {
            add_sampled(&mut self.timings.submit_parts, &[t0, a, b, t]);
        }
        self.window_scratch.parts = read;
        Ok(true)
    }

    /// The pipeline that clears `key.slot` of a render pass on `key`'s
    /// attachments, leaving the others as they are.
    fn clear_pipeline(&mut self, key: ClearPipelineKey) -> Result<wgpu::RenderPipeline, Skip> {
        if let Some(p) = self.clear_pipelines.get(&key) {
            return Ok(p.clone());
        }
        let layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("clear"),
                bind_group_layouts: &[Some(&self.clear_layout)],
                immediate_size: 0,
            });
        let clears_depth = key.slot == ClearSlot::Depth;
        let stencil_face = wgpu::StencilFaceState {
            compare: wgpu::CompareFunction::Always,
            fail_op: wgpu::StencilOperation::Replace,
            depth_fail_op: wgpu::StencilOperation::Replace,
            pass_op: wgpu::StencilOperation::Replace,
        };
        let module = &self.clear_module;
        // Only the cleared slot is written; wgpu takes targets the shader
        // has no output for.
        let color_targets: [Option<wgpu::ColorTargetState>; 4] = std::array::from_fn(|rt| {
            key.color[rt].map(|format| wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: if key.slot == ClearSlot::Color(rt as u8) {
                    wgpu::ColorWrites::ALL
                } else {
                    wgpu::ColorWrites::empty()
                },
            })
        });
        let entry = match key.slot {
            ClearSlot::Color(rt) => CLEAR_COLOR_ENTRIES[usize::from(rt)],
            // Depth clears still get a fragment shader, with no outputs.
            ClearSlot::Depth => "ps_depth",
        };
        let cache = self.pipeline_cache();
        let t0 = Instant::now();
        let p = self.validated("clear pipeline", |dev| {
            dev.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("clear"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                // A depth target the clear leaves is neither tested nor
                // written.
                depth_stencil: key.depth.map(|format| wgpu::DepthStencilState {
                    format,
                    depth_write_enabled: Some(clears_depth),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: if clears_depth && format.has_stencil_aspect() {
                        wgpu::StencilState {
                            front: stencil_face,
                            back: stencil_face,
                            read_mask: 0xFF,
                            write_mask: 0xFF,
                        }
                    } else {
                        Default::default()
                    },
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &color_targets,
                }),
                multiview_mask: None,
                cache,
            })
        })?;
        self.pipeline_made(t0);
        self.clear_pipelines.insert(key, p.clone());
        Ok(p)
    }

    /// Clears `rect` of a render target drawn with `msaa` samples. `color`
    /// is RGBA 0..1; for depth targets `depth` and `stencil` are used.
    /// Drawn in the batch's open render pass when that holds the target,
    /// else in a pass begun on `with`'s targets (which hold it), so draws
    /// to those targets after the clear continue in its pass.
    #[allow(clippy::too_many_arguments)]
    fn clear(
        &mut self,
        (key, msaa): (RenderTargetKey, u32),
        rect: resolve::Rect,
        color: [f32; 4],
        depth: f32,
        stencil: u32,
        with: PassKey,
        report: &mut Report,
    ) -> Result<(), Skip> {
        debug_assert!(holds(&with, key), "{with:?} without {key:?}");
        let tex = self.target(key, rect.y1, msaa, report)?;
        // Clamped in guest pixels, drawn in host ones.
        let s = self.scale;
        let (gw, gh) = (tex.width() / s, tex.height() / s);
        let rect = resolve::Rect {
            x0: rect.x0.min(gw),
            y0: rect.y0.min(gh),
            x1: rect.x1.min(gw),
            y1: rect.y1.min(gh),
        };
        if rect.is_empty() {
            return Ok(());
        }
        let c = color.map(f32::to_bits);
        let value = [c[0], c[1], c[2], c[3], depth.to_bits(), 0, 0, 0];
        // Staging may flush the batch, ending its pass: before the pass is
        // chosen.
        let offset = self.stage_uniform(&value)?;
        let (device, layout) = (&self.device, &self.clear_layout);
        let arena = self.arena.as_ref().expect("staged");
        let bg = (self.clear_group.get_or_insert_with(|| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("clear"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: arena,
                        offset: 0,
                        size: wgpu::BufferSize::new(4 * value.len() as u64),
                    }),
                }],
            })
        }))
        .clone();
        // Recorded into the batch, which the resolve copy before it was
        // submitted ahead of: it lands after the draws before it and under
        // those after it, and anything else that reads the target flushes
        // the batch first.
        let open = self.open_render_key().filter(|k| holds(k, key));
        let pass_key = open.unwrap_or(with);
        let (mut color_tex, mut depth_tex) = Default::default();
        if open.is_none() {
            // The other targets are made current too, as a draw to them
            // would (their transfers end the batch's pass first).
            (color_tex, depth_tex) = self.targets_of(pass_key, rect.y1, msaa, report)?;
        }
        let host = |k: Option<RenderTargetKey>| k.map(|k| self.host_format(k.format));
        let slot = match pass_key.0.iter().position(|k| *k == Some(key)) {
            Some(rt) => ClearSlot::Color(rt as u8),
            None => ClearSlot::Depth,
        };
        let pipeline = self.clear_pipeline(ClearPipelineKey {
            color: pass_key.0.map(host),
            depth: host(pass_key.1),
            slot,
        })?;
        if !self.pass_open(&pass_key) {
            self.end_pass(PassEnd::Clear);
            self.timings.clear_passes += 1;
        }
        let (pass, bound) = self.pass(pass_key, &color_tex, depth_tex.as_ref(), TIMED_CLEARS);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bg, &[offset]);
        // Over the whole target, as a pass begins, whatever a draw set.
        pass.set_viewport(0.0, 0.0, tex.width() as f32, tex.height() as f32, 0.0, 1.0);
        pass.set_scissor_rect(
            rect.x0 * s,
            rect.y0 * s,
            rect.width() * s,
            rect.height() * s,
        );
        if slot == ClearSlot::Depth {
            pass.set_stencil_reference(stencil);
        }
        pass.draw(0..3, 0..1);
        // Another layout's pipeline and group: the next draw sets all again.
        *bound = Bound::default();
        self.mark_written(key, rect.y1, msaa);
        Ok(())
    }

    /// Clears colour target `k`, drawn with `msaa`, which is on the words of
    /// a resolve's cleared target, to the clear `value` read in its own
    /// format. Its words change but no draw uses it: it keeps its age, so it
    /// can still leave under the target cap. It joins the open pass when that
    /// holds `k`; else it takes a pass of its own (and the resolve's own clear
    /// then another, when its pass was open).
    fn clear_alias(
        &mut self,
        (k, msaa): (RenderTargetKey, u32),
        rect: resolve::Rect,
        value: u64,
        report: &mut Report,
    ) -> Result<(), Skip> {
        let age = self.written.get(&k).map_or(0, |w| w.age);
        let color = formats::clear_color(k.format, value);
        let with = ([Some(k), None, None, None], None);
        self.clear((k, msaa), rect, color, 0.0, 0, with, report)?;
        if let Some(w) = self.written.get_mut(&k) {
            w.age = age;
        }
        Ok(())
    }

    /// Performs a resolve: copy, then the colour and depth clears (also when
    /// the copy is unsupported); the colour clear reaches the targets of
    /// other formats on its words too. Ok(false) when the rectangle is empty.
    ///
    /// Copy commands: `Raw` and `Convert` both convert from the source to
    /// the destination format, as in Xenia, whose resolve shaders do not
    /// read the command (the copy is bit-exact anyway when the formats
    /// share a layout and the exponent bias is 0). `Null` copies nothing
    /// and still clears; Xenia's GetResolveInfo refuses `Null` and
    /// `ConstantOne` and drops the whole resolve, clears included. This
    /// drawer reports `ConstantOne` as unsupported and does nothing for it.
    fn resolve(
        &mut self,
        r: &Resolve,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<bool, Skip> {
        // The copy and clears are recorded after every draw before them (a
        // CPU copy flushes first).
        let v = u64::from(r.vertex_fetch0.address & PHYSICAL_MASK);
        self.sync(mem, v, v + 24)?;
        if r.msaa_samples != 0 {
            report.warn("MSAA surfaces drawn and resolved single-sampled");
        }
        let height = self.target_rows();
        let (rect, from_vertices) = resolve::rect(r, &self.regs, &*mem, height);
        if !from_vertices {
            report.warn("resolve rectangle taken from the window scissor (vertex fetch 0 is not a 6-dword rectangle)");
        }
        if rect.is_empty() {
            report.warn("resolve with an empty rectangle skipped (no copy, no clears)");
            return Ok(false);
        }
        let copied = match r.copy_command {
            CopyCommand::Raw | CopyCommand::Convert => self.resolve_copy(r, rect, mem, report),
            CopyCommand::Null => Ok(()),
            CopyCommand::ConstantOne => return unsupported("resolve copy command ConstantOne"),
        };
        // A copy this drawer cannot do still clears, as Xenia always would;
        // the copy is reported after the clears.
        if let Err(Skip::Fatal(_)) = copied {
            return copied.map(|()| true);
        }
        // A depth resolve never clears colour (Xenia draw_util.h
        // IsClearingColor).
        let color_key = (r.color_clear_enable && !r.is_depth)
            .then(|| RenderTargetKey::color(&self.regs, r.src_select as usize))
            .transpose()
            .map_err(|e| Skip::Unsupported(format!("resolve clear of {e}")))?;
        let depth_key = r
            .depth_clear_enable
            .then(|| RenderTargetKey::depth(&self.regs));
        // Both clears in one pass on both targets, which the draws after
        // them to the same targets continue; targets at one EDRAM base
        // get a pass each (the second clear's transfer orders them).
        let share_pass = matches!(
            (color_key, depth_key),
            (Some(c), Some(d)) if c.base_tiles != d.base_tiles
        );
        let mut colors = [None; 4];
        if let Some(key) = color_key {
            // A colour resolve's source, so a colour slot.
            colors[r.src_select as usize] = Some(key);
            let value = formats::clear_value(r.color_clear, r.color_clear_lo);
            let t = Instant::now();
            // Targets of other formats on the same words take the clear in
            // their format, else a pass drawing only part of one keeps its
            // older image in the rest. Before `key`, so `key` stays the
            // newest write a transfer to depth reads.
            let cleared = (key, r.msaa_samples);
            let aliases: Vec<_> = self
                .targets
                .keys()
                .map(|&k| (k, self.written.get(&k).map_or(0, |w| w.msaa)))
                .filter(|&other| shares_words(cleared, other))
                .collect();
            for alias in aliases {
                self.clear_alias(alias, rect, value, report)?;
            }
            self.clear(
                cleared,
                rect,
                formats::clear_color(key.format, value),
                0.0,
                0,
                (colors, depth_key.filter(|_| share_pass)),
                report,
            )?;
            self.timings.clears += t.elapsed();
        }
        if let Some(key) = depth_key {
            let d = r.depth_clear >> 8;
            let depth = match key.format {
                TargetFormat::D24FS8 => float20e4(d),
                // Not Xenia's UNorm24To32: n / 0xFFFFFF is the value the
                // depth resolve's round(d * 0xFFFFFF) gives back exactly for
                // every 24-bit n, as the EDRAM keeps it.
                _ => (f64::from(d) / f64::from(0xFF_FFFFu32)) as f32,
            };
            let t = Instant::now();
            self.clear(
                (key, r.msaa_samples),
                rect,
                [0.0; 4],
                depth,
                r.depth_clear & 0xFF,
                (if share_pass { colors } else { [None; 4] }, Some(key)),
                report,
            )?;
            self.timings.clears += t.elapsed();
        }
        copied.map(|()| true)
    }

    /// Colour copy: reads the rectangle back, converts each pixel as
    /// Xenia's resolve shader does ([`formats::edram_rgba`],
    /// [`formats::resolve_pixel`]: exponent bias, red/blue swap, saturate
    /// and round for unorm destinations) and tiles it into guest memory with
    /// the destination endian.
    fn resolve_copy(
        &mut self,
        r: &Resolve,
        rect: resolve::Rect,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<(), Skip> {
        let format = if r.is_depth {
            if r.src_format & 1 != 0 {
                TargetFormat::D24FS8
            } else {
                TargetFormat::D24S8
            }
        } else {
            let Some(format) = TargetFormat::color(r.src_format) else {
                return unsupported(format!("resolve copy from colour format {}", r.src_format));
            };
            format
        };
        // A depth copy always writes 32bpp words whatever the destination
        // format says (Xenia GetResolveInfo replaces it with k_24_8).
        let dest_bytes = if r.is_depth {
            Some(4)
        } else {
            formats::dest_bytes(r.dest_format)
        };
        let Some(dest_bytes) = dest_bytes else {
            return unsupported(format!(
                "resolve copy to destination format {}",
                r.dest_format
            ));
        };
        if r.dest_array {
            return unsupported("resolve copy to a 3D / array destination");
        }
        // 8in64 is the one endian past 16in32 that write_tiled_texels
        // handles, and only for 64bpp texels.
        if r.dest_endian > 3 && !(dest_bytes == 8 && r.dest_endian == 4) {
            return unsupported(format!("resolve destination endian {}", r.dest_endian));
        }
        if r.dest_pitch == 0 {
            return unsupported("resolve destination pitch 0");
        }
        let key = RenderTargetKey {
            base_tiles: r.src_edram_base,
            pitch: r.surface_pitch,
            format,
        };
        let tex = self.target(key, rect.y1, r.msaa_samples, report)?;
        let pitch = xenon_texture::tile::align_to_tile(r.dest_pitch);
        let rect = resolve::Rect {
            x1: rect.x1.min(pitch).min(tex.width() / self.scale),
            ..rect
        };
        if rect.is_empty() {
            report.warn("resolve copy skipped: its rectangle starts at or past the destination pitch or the target width");
            return Ok(());
        }
        // The CPU path below stays for a destination resolve.wgsl does not
        // write (none of those formats::dest_bytes takes today).
        if r.is_depth || gpu_dest(r.dest_format).is_some() {
            self.resolve_gpu(r, rect, format, dest_bytes as u32, &tex, mem)?;
            if dest_bytes == 4 {
                self.resolved_endian
                    .insert(r.dest_base & PHYSICAL_MASK, r.dest_endian);
            }
            return Ok(());
        }
        // write_tiled_texels reads and writes the whole tiled extent.
        let base = u64::from(r.dest_base & PHYSICAL_MASK);
        if let Ok(extent) =
            xenon_texture::tile::tiled_extent_2d(rect.x1, rect.y1, pitch, dest_bytes as u32)
        {
            self.sync(mem, base, base + u64::from(extent))?;
        }
        self.flush()?;
        let mut t = Tick::now();
        self.wait_idle()?;
        self.timings.gpu_wait += lap(&mut t);
        let px = self.read_target(format, &tex, rect.x0, rect.y0, rect.width(), rect.height())?;
        self.submitted(Site::Resolve);
        self.timings.readback += lap(&mut t);
        self.timings.readback_bytes += px.len() as u64;
        let src_bytes = px.len() / (rect.width() * rect.height()) as usize;
        let mut out = vec![0; px.len() / src_bytes * dest_bytes];
        let half_dest = matches!(
            r.dest_format,
            formats::DEST_16_16_FLOAT | formats::DEST_16_16_16_16_FLOAT
        );
        let lut = if half_dest {
            self.half_luts
                .entry((format, r.dest_exp_bias))
                .or_insert_with(|| formats::half_lut(format, r.dest_exp_bias))
                .as_ref()
        } else {
            None
        };
        for (src, dst) in px
            .chunks_exact(src_bytes)
            .zip(out.chunks_exact_mut(dest_bytes))
        {
            match lut {
                Some(lut) => formats::resolve_half_pixel(lut, src, r.dest_swap, dst),
                None => {
                    let rgba = formats::edram_rgba(format, src);
                    formats::resolve_pixel(rgba, r.dest_exp_bias, r.dest_swap, r.dest_format, dst);
                }
            }
        }
        let done = resolve::write_tiled_texels(
            mem,
            r.dest_base & PHYSICAL_MASK,
            r.dest_pitch,
            rect,
            &out,
            dest_bytes.trailing_zeros(),
            r.dest_endian,
        )
        .map_err(Skip::Unsupported);
        // Only a resolve that wrote its texels sets the byte order a swap reads.
        if done.is_ok() && dest_bytes == 4 {
            self.resolved_endian
                .insert(r.dest_base & PHYSICAL_MASK, r.dest_endian);
        }
        self.timings.resolve_cpu += lap(&mut t);
        done
    }

    /// Colour or depth copy on the GPU: resolve.wgsl converts, tiles and
    /// swaps each pixel into the destination's guest bytes kept on the GPU
    /// (see [`Mirror`]). Same result as the CPU path in
    /// [`Self::resolve_copy`]. Nothing waits here: the bytes reach guest
    /// memory at the end of the replay, or before the drawer reads them.
    fn resolve_gpu(
        &mut self,
        r: &Resolve,
        rect: resolve::Rect,
        format: TargetFormat,
        dest_bytes: u32,
        tex: &wgpu::Texture,
        mem: &mut Tracked,
    ) -> Result<(), Skip> {
        // `rect` is in guest pixels; resolve.wgsl reads each one's host
        // pixels at the scale in the last parameter.
        let s = self.scale;
        if rect.y1 > tex.height() / s {
            return Err(Error::Unsupported(format!(
                "readback {}x{} at ({}, {}) outside the {}x{} target",
                rect.width(),
                rect.height(),
                rect.x0,
                rect.y0,
                tex.width() / s,
                tex.height() / s
            ))
            .into());
        }
        let mut t = Tick::now();
        let base = r.dest_base & PHYSICAL_MASK;
        if !base.is_multiple_of(4) {
            return unsupported(format!("resolve destination 0x{base:08X} not word aligned"));
        }
        let pitch = xenon_texture::tile::align_to_tile(r.dest_pitch);
        let extent = xenon_texture::tile::tiled_extent_2d(rect.x1, rect.y1, pitch, dest_bytes)
            .map_err(|e| Skip::Unsupported(format!("resolve destination: {e}")))?;
        if u64::from(extent) > self.max_storage {
            return unsupported(format!("resolve destination of {extent} bytes"));
        }
        let (lo, hi) = (u64::from(base), u64::from(base) + u64::from(extent));
        let Some(i) = self.mirror(mem, lo, hi, true)? else {
            return unsupported(format!("resolve destination 0x{base:08X} is not readable"));
        };
        let src_format = match format {
            TargetFormat::Rgba8 => 0,
            TargetFormat::Rgb10a2 => 1,
            TargetFormat::Float7e3 => 2,
            TargetFormat::Rgba16Float => 3,
            TargetFormat::Float32 => 4,
            TargetFormat::D24S8 => 5,
            TargetFormat::D24FS8 => 6,
            TargetFormat::Rg16Fixed => 7,
            TargetFormat::Rgba16Fixed => 8,
            TargetFormat::Rg16Float => 9,
            TargetFormat::Rg32Float => 10,
        };
        let entry = match format {
            _ if !format.is_depth() => 0,
            _ if self.host_format(format).has_stencil_aspect() => 2,
            _ => 1,
        };
        let params = [
            rect.x0,
            rect.y0,
            rect.width(),
            rect.height(),
            pitch,
            src_format,
            // A depth copy writes raw words whatever this says.
            gpu_dest(r.dest_format).unwrap_or(2),
            u32::from(r.dest_swap),
            r.dest_endian,
            2f32.powi(r.dest_exp_bias).to_bits(),
            ((lo - self.mirrors[i].lo) / 4) as u32,
            s,
        ];
        let offset = self.stage_uniform(&params)?;
        let device = &self.device;
        let cache = self.disk_cache.as_ref().map(|c| &c.cache);
        let layouts = &self.resolve_layouts[entry];
        // Set once the shader module is made, so it times the pipeline alone.
        let mut t0 = None;
        let pipeline = self.resolve_pipelines[entry].get_or_insert_with(|| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("resolve"),
                source: wgpu::ShaderSource::Wgsl(include_str!("resolve.wgsl").into()),
            });
            t0 = Some(Instant::now());
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("resolve"),
                layout: Some(&layouts.1),
                module: &module,
                entry_point: Some(["main", "depth_main", "depth_stencil_main"][entry]),
                compilation_options: Default::default(),
                cache,
            })
        });
        let pipeline = &pipeline.clone();
        if let Some(t0) = t0 {
            self.pipeline_made(t0);
        }
        // The source's aspect views and the buffer, made once for each
        // pair: a frame resolves the same targets into the same buffers.
        let (device, layouts) = (&self.device, &self.resolve_layouts[entry]);
        let arena = self.arena.as_ref().expect("staged");
        let Mirror { buf, groups, .. } = &mut self.mirrors[i];
        if groups.len() >= RESOLVE_GROUP_CAP {
            groups.clear();
        }
        let bg = (groups.entry((tex.clone(), entry)))
            .or_insert_with(|| resolve_group(device, &layouts.0, tex, entry, buf, arena))
            .clone();
        // Recorded in the batch after its draws, which end their render
        // pass here (a resolve right after another shares its pass);
        // submitted with them.
        let pass = self.compute_pass(PassEnd::Resolve);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bg, &[offset]);
        pass.dispatch_workgroups(rect.width().div_ceil(8), rect.height().div_ceil(8), 1);
        self.resolve_pending = true;
        self.timings.resolve_cpu += lap(&mut t);
        let m = &mut self.mirrors[i];
        let (mut a, mut b) = (lo, hi);
        m.dirty.retain(|&(x, y)| {
            let apart = y < a || b < x;
            if !apart {
                (a, b) = (a.min(x), b.max(y));
            }
            apart
        });
        m.dirty.push((a, b));
        m.dirty.sort_unstable();
        for k in m.views.values_mut().filter(|k| lo < k.hi && k.lo < hi) {
            let rows = k.tex.height() / k.scale;
            if k.tex.mip_level_count() > 1 {
                k.stale = Some((0, rows));
                continue;
            }
            // Tiled rows 32n..32n+32 are bytes block*n..block*(n+1).
            let y0 = (lo.saturating_sub(k.lo) / k.block * 32) as u32;
            let y1 = ((hi - k.lo).div_ceil(k.block) * 32).min(u64::from(rows)) as u32;
            k.stale = Some(k.stale.map_or((y0, y1), |(a, b)| (a.min(y0), b.max(y1))));
        }
        // A scaled copy under this resolve is stale; its buffer may serve
        // the new one. One of another rectangle of the same destination
        // surface (a band of a tiled frame) holds other texels and stays.
        // One that holds this rectangle among others of the surface (bands
        // joined by resolve_scaled) stays too: the resolve rewrites its part
        // in place, so a surface drawn in bands keeps one copy and no buffer
        // is made for a band each frame.
        let spares = &mut self.spare_scaled;
        m.scaled.retain(|c| {
            let same = (c.lo, c.pitch, c.bytes) == (lo, pitch, dest_bytes);
            let other_texels = same
                && (c.rect.y1 <= rect.y0
                    || rect.y1 <= c.rect.y0
                    || c.rect.x1 <= rect.x0
                    || rect.x1 <= c.rect.x0);
            let holds = same && s > 1 && rect_contains(c.rect, rect) && c.rect != rect;
            let apart = other_texels || holds || c.hi <= lo || hi <= c.lo;
            if !apart {
                spares.put(c.buf.size(), c.buf.size(), c.buf.clone());
            }
            apart
        });
        // Kept for every resolve at a scale above 1: a later draw samples
        // the drawn pixels instead of their mean (see kept_texture), and a
        // swap may show them (sharp_front).
        let scaled = if s > 1 {
            let format = (entry == 0).then_some(r.dest_format);
            let at = (rect, pitch, dest_bytes, format);
            self.resolve_scaled(params, at, (tex, entry), pipeline, i, (lo, hi))
        } else {
            Ok(())
        };
        // The resolve is recorded and kept views are marked stale, so the
        // memos of those bytes go even when the scaled copy failed.
        self.forget_guest(lo, hi);
        scaled?;
        self.timings.resolve_cpu += lap(&mut t);
        Ok(())
    }

    /// The decodes of [`Self::kept_texture`] from mirror `i`: rows `y0..y1`
    /// (guest rows) of the base, then each mip level of `levels` (width,
    /// height, pitch, guest address) whole. At `scale` above 1 (a single
    /// level) rows `bands` hold come from those scaled copies, the others
    /// from the mirror, each texel made `scale` x `scale`.
    fn kept_decodes(
        &self,
        i: usize,
        levels: &[(u32, u32, u32, u64)],
        bands: &[(wgpu::Buffer, u32, u32, u32)],
        scale: u32,
        (y0, y1): (u32, u32),
    ) -> Vec<Decode> {
        let m = &self.mirrors[i];
        let from_mirror = |level: usize, ly0: u32, rows: u32| {
            let (lw, _, lpitch, la) = levels[level];
            Decode {
                level,
                w: lw * scale,
                y0: ly0 * scale,
                rows: rows * scale,
                pitch: lpitch,
                offset: ((la - m.lo) / 4) as u32,
                up: scale,
                src: m.buf.clone(),
                to_y: ly0 * scale,
            }
        };
        if scale == 1 {
            let mut jobs = vec![from_mirror(0, y0, y1 - y0)];
            jobs.extend((1..levels.len()).map(|l| from_mirror(l, 0, levels[l].1)));
            return jobs;
        }
        let (w, pitch, s) = (levels[0].0, levels[0].2, scale);
        let mut jobs = Vec::new();
        let mut next = y0;
        for (buf, at, a, b) in bands {
            let (a, b) = ((*a).max(y0), (*b).min(y1));
            if a >= b {
                continue;
            }
            if next < a {
                jobs.push(from_mirror(0, next, a - next));
            }
            jobs.push(Decode {
                level: 0,
                w: s * w,
                y0: s * (a - at),
                rows: s * (b - a),
                pitch: s * pitch,
                offset: 0,
                up: 1,
                src: buf.clone(),
                to_y: s * a,
            });
            next = b;
        }
        if next < y1 {
            jobs.push(from_mirror(0, next, y1 - next));
        }
        jobs
    }

    /// The [`Scaled`] copies of mirror `i` that together hold a `w` x `h`
    /// texture at guest address `addr` of `pitch` texels and `bytes` per
    /// texel, fetched as `format`: resolves to that format (another reads
    /// the bits otherwise, so the drawn pixels are not its texels) of whole
    /// rows to that address or to a later 32-row block of it (a band of a
    /// tiled frame), at the same pitch. As
    /// (buffer, texture row of the copy's row 0, first row, end row) in
    /// guest rows, apart and by first row; empty at scale 1.
    fn scaled_bands(
        &self,
        i: usize,
        (addr, pitch, bytes, format): (u64, u32, u64, u32),
        w: u32,
        h: u32,
    ) -> Vec<(wgpu::Buffer, u32, u32, u32)> {
        if self.scale == 1 {
            return Vec::new();
        }
        // Tiled rows 32n..32n+32 are bytes block*n..block*(n+1).
        let block = u64::from(pitch) * 32 * bytes;
        let mut bands: Vec<_> = (self.mirrors[i].scaled.iter())
            .filter(|c| {
                (c.pitch, u64::from(c.bytes)) == (pitch, bytes)
                    && c.format.is_none_or(|f| f == format)
                    && c.lo >= addr
                    && (c.lo - addr).is_multiple_of(block)
                    && c.rect.x0 == 0
                    && c.rect.x1 >= w
            })
            .filter_map(|c| {
                let at = u32::try_from((c.lo - addr) / block * 32).ok()?;
                let (a, b) = (at + c.rect.y0, (at + c.rect.y1).min(h));
                (a < b).then(|| (c.buf.clone(), at, a, b))
            })
            .collect();
        // Resolves over a copy's rows drop it, so they are apart.
        bands.sort_by_key(|b| b.2);
        bands
    }

    /// A buffer of at least `size` bytes for a [`Scaled`] copy: a spare of
    /// up to twice that (a joined copy's buffer serves its bands), else a
    /// new one. Copyable, so a joined copy can grow.
    fn scaled_buffer(&mut self, size: u64) -> wgpu::Buffer {
        let fit =
            (self.spare_scaled.items.iter()).rposition(|(k, _, _)| (size..=2 * size).contains(k));
        if let Some((_, b, buf)) = fit.and_then(|n| self.spare_scaled.items.remove(n)) {
            self.spare_scaled.bytes -= b;
            return buf;
        }
        self.scaled_buffers += 1;
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("scaled resolve"),
            size,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// The [`Scaled`] copy of the resolve [`Self::resolve_gpu`] just
    /// recorded with `params` from `tex` by `resolve_pipelines` entry
    /// `entry`: the same shader over the host pixels, one per guest pixel,
    /// into a buffer (a spare one if kept) of `dest_bytes` per texel, or
    /// into the copy of the surface's other bands. Kept in mirror `i`, the
    /// oldest copies dropped past [`SCALED_LIMIT`].
    fn resolve_scaled(
        &mut self,
        mut params: [u32; RESOLVE_PARAMS],
        (rect, pitch, dest_bytes, format): (resolve::Rect, u32, u32, Option<u32>),
        (tex, entry): (&wgpu::Texture, usize),
        pipeline: &wgpu::ComputePipeline,
        i: usize,
        (lo, hi): (u64, u64),
    ) -> Result<(), Skip> {
        let s = self.scale;
        let Ok(extent) =
            xenon_texture::tile::tiled_extent_2d(s * rect.x1, s * rect.y1, s * pitch, dest_bytes)
        else {
            return Ok(());
        };
        let size = u64::from(extent);
        if size > self.max_storage {
            return Ok(());
        }
        params[..5].copy_from_slice(&[
            s * rect.x0,
            s * rect.y0,
            s * rect.width(),
            s * rect.height(),
            s * pitch,
        ]);
        // From the start of its own buffer, a host pixel per guest pixel.
        params[10] = 0;
        params[11] = 1;
        let offset = self.stage_uniform(&params)?;
        // A copy of the same surface holding this rectangle, or beside it
        // making one rectangle with it (bands of one frame): the resolve
        // writes into that copy, so a surface drawn in bands ends in one
        // copy from (0, 0), the form a swap shows (sharp_front), and the
        // next frame's bands rewrite it in place.
        let joined = (self.mirrors[i].scaled.iter())
            .position(|c| {
                (c.lo, c.pitch, c.bytes, c.format) == (lo, pitch, dest_bytes, format)
                    && rect_union(c.rect, rect).is_some()
            })
            .and_then(|j| {
                let c = &self.mirrors[i].scaled[j];
                let u = rect_union(c.rect, rect)?;
                let need =
                    xenon_texture::tile::tiled_extent_2d(s * u.x1, s * u.y1, s * pitch, dest_bytes)
                        .ok()?;
                let need = u64::from(need);
                (need <= self.max_storage).then(|| (j, u, need, c.buf.clone()))
            });
        let buf = match &joined {
            Some((_, _, need, old)) if old.size() >= *need => old.clone(),
            Some((_, _, need, old)) => {
                // Grown: the rows so far are a prefix of the tiled layout
                // at the same pitch, so they copy over as they are.
                let buf = self.scaled_buffer(*need);
                self.end_pass(PassEnd::Copy);
                let batch = Batch::of(&mut self.batch, &self.device);
                batch.enc.copy_buffer_to_buffer(old, 0, &buf, 0, old.size());
                self.spare_scaled.put(old.size(), old.size(), old.clone());
                buf
            }
            None => self.scaled_buffer(size),
        };
        let arena = self.arena.as_ref().expect("staged");
        let layout = &self.resolve_layouts[entry].0;
        let bg = resolve_group(&self.device, layout, tex, entry, &buf, arena);
        // Staging may have submitted the batch with the resolve: then after
        // it, in the next.
        let pass = self.compute_pass(PassEnd::Resolve);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bg, &[offset]);
        pass.dispatch_workgroups(params[2].div_ceil(8), params[3].div_ceil(8), 1);
        // Kept textures decode from the copy: if staging flushed the batch,
        // this one now writes it, so their decodes must go after it too.
        self.resolve_pending = true;
        self.scaled_clock += 1;
        let stamp = self.scaled_clock;
        match joined {
            Some((j, u, _, _)) => {
                let c = &mut self.mirrors[i].scaled[j];
                (c.rect, c.hi, c.buf, c.stamp) = (u, c.hi.max(hi), buf, stamp);
            }
            None => self.mirrors[i].scaled.push(Scaled {
                lo,
                hi,
                rect,
                pitch,
                bytes: dest_bytes,
                format,
                buf,
                stamp,
            }),
        }
        loop {
            let all = self.mirrors.iter().flat_map(|m| &m.scaled);
            let total: u64 = all.clone().map(|c| c.buf.size()).sum();
            match all.map(|c| c.stamp).min() {
                Some(oldest) if total > SCALED_LIMIT => {
                    for m in &mut self.mirrors {
                        let spares = &mut self.spare_scaled;
                        m.scaled.retain(|c| {
                            if c.stamp == oldest {
                                spares.put(c.buf.size(), c.buf.size(), c.buf.clone());
                            }
                            c.stamp != oldest
                        });
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    /// Reads the front buffer: a 32x32-tiled 8_8_8_8 surface (2_10_10_10
    /// when fetch constant 0 says so, see `front_buffer_read`), pitch = width
    /// rounded up to 32, R in the low byte. Its byte order is the destination
    /// endian of the last resolve to that address (a game may resolve with
    /// any of them), else k8in32.
    fn front_buffer(
        &mut self,
        addr: u32,
        width: u32,
        height: u32,
        mem: &mut Tracked,
    ) -> Result<Result<Frame, String>, Error> {
        use xenon_texture::tile;
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Ok(Err(format!("front buffer size {width}x{height}")));
        }
        let pitch = tile::align_to_tile(width);
        let extent = match tile::tiled_extent_2d(width, height, pitch, 4) {
            Ok(e) => e,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let addr = addr & PHYSICAL_MASK;
        let (lo, hi) = (u64::from(addr), u64::from(addr) + u64::from(extent));
        let s = self.scale;
        let sharp = s > 1 && self.sharp_front;
        let late = self.late_front_buffer || sharp || self.present.is_some();
        let mut kept = self.mirrors.iter().position(|m| m.lo <= lo && hi <= m.hi);
        let found = kept.is_some();
        // A CPU write to the front buffer since the resolve drops the kept
        // copy, as the synchronous path's check does.
        if let Some(i) = kept.filter(|_| late) {
            if !self.verify(i, mem, lo, hi) {
                kept = None;
            }
        }
        // The scaled copy of the whole front buffer, if one is kept.
        let scaled = kept.filter(|_| sharp).and_then(|i| {
            let size = u64::from(s * width) * u64::from(s * height) * 4;
            (self.mirrors[i].scaled.iter())
                .find(|c| {
                    c.lo == lo
                        && c.pitch == pitch
                        && c.bytes == 4
                        && (c.rect.x0, c.rect.y0) == (0, 0)
                        && c.rect.x1 >= width
                        && c.rect.y1 >= height
                })
                .filter(|_| size <= self.max_storage)
                .map(|c| c.buf.clone())
        });
        if sharp {
            let why = match (found, kept, &scaled) {
                (_, _, Some(_)) => 0,
                (false, _, _) => 1,
                (true, None, _) => 2,
                _ => 3,
            };
            self.sharp_frames[why] += 1;
            if let (3, Some(i)) = (why, kept) {
                // What the kept resolve held instead, for the run log: the
                // copies over the front buffer by their start past it.
                let copies: Vec<String> = (self.mirrors[i].scaled.iter())
                    .filter(|c| c.lo < hi && lo < c.hi)
                    .map(|c| {
                        let r = c.rect;
                        format!(
                            "{:+} rows {}..{} cols {}..{} pitch {} bytes {}",
                            c.lo as i64 - lo as i64,
                            r.y0,
                            r.y1,
                            r.x0,
                            r.x1,
                            c.pitch,
                            c.bytes
                        )
                    })
                    .collect();
                self.sharp_miss = format!(
                    "{width}x{height} pitch {pitch}: {}",
                    if copies.is_empty() {
                        "no copy".to_string()
                    } else {
                        copies.join("; ")
                    }
                );
            }
        }
        if let (true, Some(i)) = (late, kept) {
            // The GPU decodes the frame (byte order, tiling, swizzle) into
            // RGBA8 rows, so the CPU only reads them back: untiling a 720p
            // frame on the draw thread was a tenth of its time.
            let (width, height, pitch, src, offset) = match scaled {
                Some(buf) => (s * width, s * height, s * pitch, buf, 0),
                None => {
                    let m = &self.mirrors[i];
                    (
                        width,
                        height,
                        pitch,
                        m.buf.clone(),
                        ((lo - m.lo) / 4) as u32,
                    )
                }
            };
            if let Some(present) = self.present.clone() {
                self.present_front(present, (width, height, pitch), src, offset, addr)?;
                // No older late copy is waiting: none is made meanwhile.
                self.late_front = None;
                return Ok(Ok(Frame {
                    width,
                    height,
                    rgba8: Vec::new(),
                }));
            }
            let size = u64::from(width) * u64::from(height) * 4;
            let usage = |u| wgpu::BufferDescriptor {
                label: Some("front buffer"),
                size,
                usage: u,
                mapped_at_creation: false,
            };
            let take = |b: Option<wgpu::Buffer>| b.filter(|b| b.size() == size);
            let buf = take(self.front_spare.take()).unwrap_or_else(|| {
                (self.device).create_buffer(&usage(
                    wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                ))
            });
            // One decode buffer serves every frame: the queue runs each
            // frame's copy out of it before the next frame's decode.
            let rows = take(self.front_rows.take()).unwrap_or_else(|| {
                (self.device).create_buffer(&usage(
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                ))
            });
            let (endian, swizzle, ten) = self.front_buffer_read(addr);
            let pipeline = self.decode_pipeline(0);
            let params = [
                width,
                height,
                pitch,
                endian as u32,
                // x, y, z, w from themselves: none.
                u32::from(swizzle.unwrap_or((1 << 3) | (2 << 6) | (3 << 9))),
                offset,
                width,
                0,
                // decode_8888 mode 1: k_2_10_10_10 texels.
                u32::from(ten),
                0,
                0,
                0,
            ];
            let uniform = self.buffer(
                "front params",
                &to_bytes(&params),
                wgpu::BufferUsages::UNIFORM,
            );
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("front buffer decode"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: src.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: rows.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: uniform.as_entire_binding(),
                    },
                ],
            });
            // At the end of the batch, after this frame's resolves, through
            // the submit thread: the swap does not wait for the queued
            // batches, only for last frame's decode below.
            let pass = self.compute_pass(PassEnd::Present);
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
            self.end_pass(PassEnd::Copy);
            let b = Batch::of(&mut self.batch, &self.device);
            b.enc.copy_buffer_to_buffer(&rows, 0, &buf, 0, size);
            self.front_rows = Some(rows);
            let mapped = Mapped::default();
            self.map_after = Some((buf.clone(), mapped.clone()));
            self.flush().map_err(|e| match e {
                Skip::Fatal(e) => e,
                Skip::Unsupported(why) => Error::Gpu(why),
            })?;
            let sent = self.submitter.sent();
            let new = LateFront {
                buf,
                sent,
                size: (width, height),
                mapped,
            };
            let Some(old) = self.late_front.replace(new) else {
                return Ok(Err("first late front buffer: no frame yet".into()));
            };
            // A frame later, its batch is most likely submitted already.
            let index = self.submitter.wait_for(old.sent);
            let rgba8 = self.read_mapped(&old.buf, index, old.mapped)?;
            self.front_spare = Some(old.buf);
            let (width, height) = old.size;
            return Ok(Ok(Frame {
                width,
                height,
                rgba8,
            }));
        }
        // An older late copy would come out of order after this one.
        self.late_front = None;
        self.sync(mem, lo, hi)?;
        let raw = mem
            .read_bytes(addr, extent as usize)
            .ok_or_else(|| format!("front buffer at 0x{addr:08X} not readable"));
        let (endian, swizzle, ten) = self.front_buffer_read(addr);
        Ok(raw.and_then(|raw| detile_front(raw, width, height, pitch, endian, swizzle, ten)))
    }

    /// The device, its adapter and queue and the instance they came from,
    /// for a window that presents [`Drawer::present`]'s frames on the same
    /// device.
    pub fn gpu(&self) -> (wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue) {
        (
            self.instance.clone(),
            self.gpu_adapter.clone(),
            self.device.clone(),
            self.queue.clone(),
        )
    }

    /// Decodes the front buffer at word `offset` of `src` (`width` x
    /// `height`, rows `pitch` apart, tiled) into the next of
    /// [`Drawer::front_textures`] at the end of the batch, flushes, and has
    /// the submit thread hand the texture to `present` once submitted. The
    /// swap waits for neither the GPU nor a read-back.
    fn present_front(
        &mut self,
        present: Present,
        (width, height, pitch): (u32, u32, u32),
        src: wgpu::Buffer,
        offset: u32,
        addr: u32,
    ) -> Result<(), Error> {
        // Rows of a buffer to texture copy are 256 bytes apart.
        let row_words = width.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT / 4);
        let size = u64::from(row_words) * u64::from(height) * 4;
        let rows = (self.front_rows.take())
            .filter(|b| b.size() == size)
            .unwrap_or_else(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("front buffer"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                })
            });
        // In turn: two queued in the window (its frame queue), one it took
        // and is presenting, one written, and two more so that a frame the
        // queue drops while the window is still presenting cannot hand the
        // presented texture back to be written over.
        const TEXTURES: usize = 6;
        let fits = |t: &wgpu::Texture| (t.width(), t.height()) == (width, height);
        if !self.front_textures.iter().all(fits) {
            self.front_textures.clear();
        }
        let tex = if self.front_textures.len() < TEXTURES {
            let t = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("presented frame"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                // Copied out only by tests.
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            self.front_textures.push(t.clone());
            t
        } else {
            self.front_textures.rotate_left(1);
            self.front_textures[TEXTURES - 1].clone()
        };
        let (endian, swizzle, ten) = self.front_buffer_read(addr);
        let pipeline = self.decode_pipeline(0);
        let params = [
            width,
            height,
            pitch,
            endian as u32,
            // x, y, z, w from themselves: none.
            u32::from(swizzle.unwrap_or((1 << 3) | (2 << 6) | (3 << 9))),
            offset,
            row_words,
            0,
            // decode_8888 mode 1: k_2_10_10_10 texels.
            u32::from(ten),
            0,
            0,
            0,
        ];
        let uniform = self.buffer(
            "front params",
            &to_bytes(&params),
            wgpu::BufferUsages::UNIFORM,
        );
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("front buffer decode"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: src.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: rows.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        let pass = self.compute_pass(PassEnd::Present);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
        self.end_pass(PassEnd::Copy);
        let b = Batch::of(&mut self.batch, &self.device);
        b.enc.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &rows,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_words * 4),
                    rows_per_image: Some(height),
                },
            },
            tex.as_image_copy(),
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.front_rows = Some(rows);
        self.after_submit = Some(Box::new(move || present(tex)));
        self.flush().map_err(|e| match e {
            Skip::Fatal(e) => e,
            Skip::Unsupported(why) => Error::Gpu(why),
        })
    }

    /// The endian the front buffer at `addr` was resolved with, the swizzle
    /// scan-out reads it through, and whether its texels are k_2_10_10_10
    /// rather than k_8_8_8_8: fetch constant 0's swizzle and format, as
    /// Xenia's swap texture, when it is a texture fetch of this address (the
    /// swizzle undoes a red/blue swap the final resolve put in with
    /// copy_dest_swap).
    fn front_buffer_read(&self, addr: u32) -> (xenon_texture::Endian, Option<u16>, bool) {
        let endian = match self.resolved_endian.get(&addr) {
            Some(&e) if e <= 3 => xenon_texture::Endian::from_bits(e),
            _ => xenon_texture::Endian::K8in32,
        };
        let f = xenon_texture::TextureFetch::decode(self.regs.fetch_constant(0));
        let own = f.fetch_type == 2 && f.base_address & PHYSICAL_MASK == addr;
        let ten = own && f.format.data_format() == xenon_texture::TextureFormat::K2_10_10_10;
        (endian, own.then_some(f.swizzle), ten)
    }
}

/// See [`Drawer::window_scratch`].
#[derive(Default)]
struct WindowScratch {
    /// The vertex fetches the draw's shaders reach, vertex shader first.
    reach: Vec<VertexFetchReach>,
    /// Each fetch constant's `[lo, hi)` and number, sorted.
    ranges: Vec<(u64, u64, u32)>,
    /// Each fetch constant's part.
    part_of: Vec<(u32, usize)>,
    /// Where each part lands in the window.
    at: Vec<u64>,
    /// The parts list a draw gave back, for the next to fill.
    parts: Vec<(u64, u64)>,
}

/// `ranges` sorted by start, with those that touch or overlap made one.
fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        match out.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// Whether `[a, b)` shares a byte with one of `ranges`, which
/// [`merge_ranges`] made (or is a single range).
fn meets(ranges: &[(u64, u64)], a: u64, b: u64) -> bool {
    // Ends are sorted like starts: the first range ending past `a`.
    let i = ranges.partition_point(|&(_, hi)| hi <= a);
    ranges.get(i).is_some_and(|&(lo, _)| lo < b)
}

/// The starts of the windows of `memo` (start to end, and more) that share
/// a byte with one of `ranges`, which [`merge_ranges`] made: what
/// [`meets`] finds of each window, in one walk of both in order (the first
/// range ending past a window's start only moves forward) instead of a
/// search a window.
fn windows_met<V>(memo: &BTreeMap<u64, (u64, V)>, ranges: &[(u64, u64)]) -> Vec<u64> {
    let mut met = Vec::new();
    let mut i = 0;
    for (&a, (b, _)) in memo {
        while ranges.get(i).is_some_and(|&(_, hi)| hi <= a) {
            i += 1;
        }
        // No range ends past this window's start: none meets a later one.
        let Some(&(lo, _)) = ranges.get(i) else { break };
        if lo < *b {
            met.push(a);
        }
    }
    met
}

/// A tiled front buffer's bytes as a frame: k_8_8_8_8 texels, or
/// k_2_10_10_10 ones with `ten`.
fn detile_front(
    mut raw: Vec<u8>,
    width: u32,
    height: u32,
    pitch: u32,
    endian: xenon_texture::Endian,
    swizzle: Option<u16>,
    ten: bool,
) -> Result<Frame, String> {
    xenon_texture::endian::swap_in_place(&mut raw, endian);
    let mut rgba8 =
        xenon_texture::tile::detile_2d(&raw, width, height, pitch, 4).map_err(|e| e.to_string())?;
    if ten {
        let f = xenon_texture::TextureFormat::K2_10_10_10;
        rgba8 = xenon_texture::convert::to_rgba8(f, &rgba8, width, height)
            .map_err(|e| e.to_string())?;
    }
    if let Some(s) = swizzle {
        xenon_texture::apply_swizzle(&mut rgba8, s);
    }
    Ok(Frame {
        width,
        height,
        rgba8,
    })
}

impl Drawer {}

/// Records `key` as the latest upload of its decode key and removes the
/// cache entry of the hash it replaces (a texture the guest rewrote, such as
/// a render target resolved every frame), returning that entry's bytes.
/// Views still bound in the open batch stay alive through their clones.
fn drop_stale<V>(
    latest: &mut HashMap<[u32; 6], u64>,
    cache: &mut HashMap<([u32; 6], u64), (V, u64, u64)>,
    key: ([u32; 6], u64),
) -> u64 {
    match latest.insert(key.0, key.1) {
        Some(old) if old != key.1 => cache.remove(&(key.0, old)).map_or(0, |e| e.1),
        _ => 0,
    }
}

/// The base level of `fetch` from its guest bytes as host texels: host
/// format, width, height and texel bytes (every layer of `shape`,
/// [`host_shape`], one after another). BC blocks when `bc` and
/// [`bc_blocks`] takes them (2D textures: WebGPU takes BC 2D arrays, but a
/// BC 3D texture needs BC_SLICED_3D); Rgba8Unorm, or floats where
/// [`host_texture_format`] picks them (32-bit ones with `float32`).
fn decode_level(
    fetch: &xenon_texture::TextureFetch,
    bytes: &[u8],
    (dimension, layers): (wgpu::TextureDimension, u32),
    bc: bool,
    float32: bool,
) -> Result<(wgpu::TextureFormat, u32, u32, Vec<u8>), xenon_texture::Error> {
    // shortcut: 3D and stacked textures get only this base level
    // (xenon_texture::mip_level refuses them), so their LODs past 0 sample
    // it; decode their mips when a title's volume or array texture has them.
    if bc && dimension == wgpu::TextureDimension::D2 {
        if let Some((format, blocks)) = bc_blocks(fetch, bytes, layers)? {
            return Ok((format, fetch.width(), fetch.height(), blocks));
        }
    }
    let host = host_texture_format(fetch.format, fetch.sign, float32);
    if host == wgpu::TextureFormat::Rgba8Unorm {
        let img = xenon_texture::decode_layers(fetch, bytes, layers)?;
        return Ok((host, img.width, img.height, img.rgba8));
    }
    use xenon_texture::TextureFormat as F;
    let half = matches!(
        fetch.format.data_format(),
        F::K16Float | F::K16_16Float | F::K16_16_16_16Float
    );
    if half && host == wgpu::TextureFormat::Rgba16Float {
        // Halves straight through: the f32 round trip is the identity for them.
        let rgba = xenon_texture::decode_layers_f16(fetch, bytes, layers)?;
        let data = rgba.iter().flat_map(|h| h.to_le_bytes()).collect();
        return Ok((host, fetch.width(), fetch.height(), data));
    }
    let img = xenon_texture::decode_layers_f32(fetch, bytes, layers)?;
    let data = if host == wgpu::TextureFormat::Rgba32Float {
        img.rgba.iter().flat_map(|v| v.to_le_bytes()).collect()
    } else {
        img.rgba
            .iter()
            .flat_map(|&v| formats::f32_to_half(v).to_le_bytes())
            .collect()
    };
    Ok((host, img.width, img.height, data))
}

/// The [`host_shape`] of a single 2D layer: a 2D fetch's texture and every
/// mip level's.
const PLANE: (wgpu::TextureDimension, u32) = (wgpu::TextureDimension::D2, 1);

/// Whether a host texture of `shape` ([`host_shape`]) at `width` x
/// `height` fits the device `limits`: a 3D one in each of its three
/// dimensions (downlevel adapters allow as few as 256 texels), a 2D one in
/// width, height and array layers.
fn fits_host(
    (dimension, layers): (wgpu::TextureDimension, u32),
    width: u32,
    height: u32,
    limits: &wgpu::Limits,
) -> bool {
    match dimension {
        wgpu::TextureDimension::D3 => {
            width.max(height).max(layers) <= limits.max_texture_dimension_3d
        }
        _ => {
            width.max(height) <= limits.max_texture_dimension_2d
                && layers <= limits.max_texture_array_layers
        }
    }
}

/// The host texture a slot of `kind` decodes `fetch` to: its dimension
/// and depth or array layers. A 3D texture is 3D with its depth slices. A
/// stacked texture is a 2D array of every slice for a 3D-or-stacked fetch,
/// and a cube texture the six faces for a cube fetch; a 2D fetch reads
/// only slice or face 0, so for it the texture is that layer alone
/// ([`PLANE`]), as it was before 3D, stacked and cube fetches were bound.
/// Guest sizes (at most 2048 x 2048 x 1024, 64 slices) fit a full WebGPU
/// adapter's limits, not every downlevel one: [`fits_host`] checks before
/// upload.
fn host_shape(fetch: &xenon_texture::TextureFetch, kind: Slot) -> (wgpu::TextureDimension, u32) {
    use xenon_texture::Dimension;
    match (fetch.dimension, kind) {
        (Dimension::D3, _) => (wgpu::TextureDimension::D3, fetch.depth()),
        (Dimension::D2OrStacked, Slot::Volume) | (Dimension::Cube, Slot::Cube) => {
            (wgpu::TextureDimension::D2, fetch.depth())
        }
        _ => PLANE,
    }
}

/// Whether the guest path reads the base level of `fetch`: not when its
/// base page is 0 and it lists a mip level, as Xenia skips it there (its
/// [`xenon_texture::TextureFetch::mip_range`] then starts at 1, so no LOD
/// samples the base).
fn reads_base(fetch: &xenon_texture::TextureFetch) -> bool {
    fetch.base_address & 0x1FFF_F000 != 0 || xenon_texture::mip_fetches(fetch).next().is_none()
}

/// The physical guest range `[lo, hi)` spanning the levels of `fetch` the
/// guest path reads: the base when [`reads_base`], then each of
/// [`xenon_texture::mip_fetches`] that [`level_range`] places; `None` when
/// there are none.
fn chain_range(fetch: &xenon_texture::TextureFetch) -> Option<(u64, u64)> {
    (level_ranges(fetch).into_iter()).reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
}

/// The physical guest ranges `[lo, hi)` of the levels [`chain_range`] spans,
/// one per level.
fn level_ranges(fetch: &xenon_texture::TextureFetch) -> Vec<(u64, u64)> {
    let base = level_range(fetch).filter(|_| reads_base(fetch));
    let mips = xenon_texture::mip_fetches(fetch).map_while(|m| level_range(&m));
    base.into_iter().chain(mips).collect()
}

/// The physical guest range `[lo, hi)` the base level of `fetch` reads.
fn level_range(fetch: &xenon_texture::TextureFetch) -> Option<(u64, u64)> {
    let a = u64::from(fetch.base_address & PHYSICAL_MASK);
    let len = xenon_texture::bytes_needed(fetch).ok()?;
    Some((a, a + len as u64))
}

/// The base level's first `layers` array slices of an unsigned DXT1,
/// DXT2/3 or DXT4/5 `fetch` as linear BC1, BC2 or BC3 blocks, slice after
/// slice (endian swapped and detiled, as the CPU decoder reads them),
/// which the host decodes to the CPU decoder's texels (up to its rounding
/// of interpolated ones); `None` for the CPU path. Only the identity
/// swizzle passes (a wgpu view cannot swizzle), and only whole blocks: a
/// padded host texture would move normalised coordinates and clamping. DXN
/// stays on the CPU path, which repeats Y into Z and W where BC5 gives 0
/// and 1.
fn bc_blocks(
    fetch: &xenon_texture::TextureFetch,
    bytes: &[u8],
    layers: u32,
) -> Result<Option<(wgpu::TextureFormat, Vec<u8>)>, xenon_texture::Error> {
    use xenon_texture::{tile, TextureFormat as F};
    let (format, bpb) = match fetch.format.data_format() {
        F::Dxt1 => (wgpu::TextureFormat::Bc1RgbaUnorm, 8),
        F::Dxt2_3 => (wgpu::TextureFormat::Bc2RgbaUnorm, 16),
        F::Dxt4_5 => (wgpu::TextureFormat::Bc3RgbaUnorm, 16),
        _ => return Ok(None),
    };
    let (w, h) = (fetch.width(), fetch.height());
    if fetch.swizzle & 0xFFF != IDENTITY_SWIZZLE || w % 4 != 0 || h % 4 != 0 {
        return Ok(None);
    }
    let (wb, hb) = (w / 4, h / 4);
    let pitch = tile::align_to_tile(fetch.pitch_texels().div_ceil(4));
    let extent = if fetch.tiled {
        tile::tiled_extent_2d(wb, hb, pitch, bpb)? as usize
    } else {
        ((pitch * (hb - 1) + wb) * bpb) as usize
    };
    // Slice 0 alone needs no stride (nor the layout checks behind it).
    let stride = match layers {
        1 => 0,
        _ => xenon_texture::slice_stride(fetch)?,
    };
    let mut blocks = Vec::new();
    for at in (0..layers as usize).map(|layer| layer * stride) {
        let Some(raw) = bytes.get(at..at + extent) else {
            return Err(xenon_texture::Error::TooShort {
                needed: at + extent,
                got: bytes.len(),
            });
        };
        let mut raw = raw.to_vec();
        xenon_texture::endian::swap_in_place(&mut raw, fetch.endian);
        if fetch.tiled {
            blocks.extend(tile::detile_2d(&raw, wb, hb, pitch, bpb)?);
        } else {
            // Index rows rather than chunk by pitch: a single linear row may
            // have a pitch below its width, even 0.
            let (row, pitch) = ((wb * bpb) as usize, (pitch * bpb) as usize);
            blocks.extend((0..hb as usize).flat_map(|y| &raw[y * pitch..][..row]));
        }
    }
    Ok(Some((format, blocks)))
}

/// The XYZW fetch swizzle that keeps each component.
const IDENTITY_SWIZZLE: u16 = (1 << 3) | (2 << 6) | (3 << 9);

/// Compute entry points that decode guest texture bytes, by the index
/// [`Drawer::decode_pipeline`] and [`Texels::Gpu`] take; the last three
/// write kept-resolve textures in place ([`KEPT_ENTRY`]).
const DECODE_ENTRIES: [&str; 6] = [
    "decode_8888",
    "decode_float",
    "detile_bc",
    "kept_8888",
    "kept_float16",
    "kept_float32",
];

/// The [`DECODE_ENTRIES`] index of the entry writing a kept-resolve
/// texture of `host_bytes` per texel (Rgba8Unorm, Rgba16Float or
/// Rgba32Float).
const fn kept_entry(host_bytes: u32) -> usize {
    match host_bytes {
        4 => KEPT_ENTRY,
        8 => KEPT_ENTRY + 1,
        _ => KEPT_ENTRY + 2,
    }
}

/// Index of `kept_8888` in [`DECODE_ENTRIES`].
const KEPT_ENTRY: usize = 3;

/// The texels of one level of a guest texture upload.
enum Texels {
    /// Decoded on the CPU ([`decode_level`]).
    Cpu(Vec<u8>),
    /// Decoded on the GPU from the guest bytes: the [`DECODE_ENTRIES`]
    /// index and its `DecodeParams` (resolve.wgsl), as [`gpu_level`] makes
    /// them.
    Gpu(usize, [u32; 12]),
}

/// How the GPU decodes guest level `f`, whose bytes start `at` bytes into
/// the texture's guest bytes and run `len`, to the texels [`decode_level`]
/// makes of them (`bc` and `float32` as it takes them): the host format,
/// the [`DECODE_ENTRIES`] index and its `DecodeParams` (blocks wide and
/// high, pitch in blocks, endian, swizzle, word offset, words per output
/// row padded to `COPY_BYTES_PER_ROW_ALIGNMENT`, first row 0, decode_float
/// mode or for detile_bc the log2 of the block bytes). `None` where the
/// CPU decodes it: linear, 3D or stacked fetches, formats (and signs) the
/// kernels lack, a DXT level `bc_blocks` refuses, bytes short of the level
/// or unaligned, or an output buffer over `limit` bytes.
fn gpu_level(
    f: &xenon_texture::TextureFetch,
    at: usize,
    len: usize,
    bc: bool,
    float32: bool,
    limit: u64,
) -> Option<(wgpu::TextureFormat, usize, [u32; 12])> {
    use wgpu::TextureFormat as H;
    use xenon_texture::{tile, Dimension, TextureFormat as F};
    if !f.tiled || f.dimension != Dimension::D2OrStacked || f.stacked || !at.is_multiple_of(4) {
        return None;
    }
    // (host format, entry, mode, guest and host bytes per block, block size)
    let (host, entry, mode, bpb, host_bytes, block) = match (f.format.data_format(), bc) {
        (F::Dxt1, true) => (H::Bc1RgbaUnorm, 2, 3, 8, 8, 4),
        (F::Dxt2_3, true) => (H::Bc2RgbaUnorm, 2, 4, 16, 16, 4),
        (F::Dxt4_5, true) => (H::Bc3RgbaUnorm, 2, 4, 16, 16, 4),
        _ => {
            let host = host_texture_format(f.format, f.sign, float32);
            let (mode, bpb, host_bytes) = texel_decode(f, host)?;
            // decode_8888 or decode_float.
            let entry = usize::from(host != H::Rgba8Unorm);
            (host, entry, mode, bpb, host_bytes, 1)
        }
    };
    let (w, h) = (f.width(), f.height());
    if block == 4 && (f.swizzle & 0xFFF != IDENTITY_SWIZZLE || w % 4 != 0 || h % 4 != 0) {
        return None;
    }
    let (wb, hb) = (w.div_ceil(block), h.div_ceil(block));
    let pitch = tile::align_to_tile(f.pitch_texels().div_ceil(block));
    if pitch < wb || len < tile::tiled_extent_2d(wb, hb, pitch, bpb).ok()? as usize {
        return None;
    }
    let row_words = (wb * host_bytes).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) / 4;
    if u64::from(row_words) * 4 * u64::from(hb) > limit {
        return None;
    }
    let params = [
        wb,
        hb,
        pitch,
        f.endian as u32,
        u32::from(f.swizzle),
        u32::try_from(at / 4).ok()?,
        row_words,
        0,
        mode,
        0,
        0,
        0,
    ];
    Some((host, entry, params))
}

/// The first decode_float mode of the 16-bit fixed-point formats; the
/// `FIXED16_*` bits added to it pick the variant. resolve.wgsl defines the
/// same constants with the same values: change both together.
const FIXED16_MODE: u32 = 10;
/// Fixed-point mode bit: every field read as snorm, not unorm.
const FIXED16_SNORM: u32 = 1;
/// Fixed-point mode bit: k_16_16 (two fields, read as XYYY), not
/// k_16_16_16_16.
const FIXED16_TWO_FIELDS: u32 = 2;
/// Fixed-point mode bit: to `Rgba16Float`, not `Rgba32Float`.
const FIXED16_TO_HALF: u32 = 4;

/// How resolve.wgsl decodes a texel of `fetch` to `host` (its
/// [`host_texture_format`]) as the CPU path does: the mode of the entry
/// `host` picks (decode_8888 or kept_8888 for `Rgba8Unorm`, else
/// decode_float or a kept_float one), and the guest and host bytes per
/// texel; `None` where only the CPU decodes it. Fetch signs matter only to
/// the 16-bit fixed-point formats (the float and depth formats ignore
/// them, and a signed k_8_8_8_8 or k_2_10_10_10 hosts as floats, which no
/// entry here takes).
fn texel_decode(
    fetch: &xenon_texture::TextureFetch,
    host: wgpu::TextureFormat,
) -> Option<(u32, u32, u32)> {
    use wgpu::TextureFormat as H;
    use xenon_texture::TextureFormat as F;
    // The CPU reads a 16-bit field signed where its sign is 1.
    // shortcut: fetches with only some components signed decode on the
    // CPU; give the snorm modes a sign mask if one shows up.
    let snorm = fetch.sign == [1; 4];
    let fixed = snorm || !fetch.sign.contains(&1);
    let fixed16 = |variant: u32| FIXED16_MODE + variant + if snorm { FIXED16_SNORM } else { 0 };
    Some(match (fetch.format.data_format(), host) {
        (F::K8_8_8_8, H::Rgba8Unorm) => (0, 4, 4),
        // shortcut: k_2_10_10_10 (scene copies too) hosts as Rgba8Unorm, so
        // each 10-bit channel loses its 2 low bits here as on the CPU path;
        // host it as Rgb10a2Unorm on both paths if banding shows in them.
        (F::K2_10_10_10, H::Rgba8Unorm) => (1, 4, 4),
        (F::K32Float, H::Rgba32Float) => (0, 4, 16),
        (F::K32Float, H::Rgba16Float) => (1, 4, 8),
        (F::K16_16_16_16Float, H::Rgba16Float) => (2, 8, 8),
        (F::K16_16Float, H::Rgba16Float) => (7, 4, 8),
        (F::K32_32Float, H::Rgba32Float) => (8, 8, 16),
        (F::K32_32Float, H::Rgba16Float) => (9, 8, 8),
        (F::K24_8, H::Rgba32Float) => (3, 4, 16),
        (F::K24_8, H::Rgba16Float) => (4, 4, 8),
        (F::K24_8Float, H::Rgba32Float) => (5, 4, 16),
        (F::K24_8Float, H::Rgba16Float) => (6, 4, 8),
        (F::K16_16_16_16, H::Rgba32Float) if fixed => (fixed16(0), 8, 16),
        (F::K16_16, H::Rgba32Float) if fixed => (fixed16(FIXED16_TWO_FIELDS), 4, 16),
        (F::K16_16_16_16, H::Rgba16Float) if fixed => (fixed16(FIXED16_TO_HALF), 8, 8),
        (F::K16_16, H::Rgba16Float) if fixed => {
            (fixed16(FIXED16_TWO_FIELDS | FIXED16_TO_HALF), 4, 8)
        }
        _ => return None,
    })
}

/// [`gpu_level`] of the base of `fetch` (its first `base_len` bytes) and
/// of each of `mips` ([`Drawer::texture_from`]'s: fetch, offset, length),
/// as the levels the CPU path of [`Drawer::texture_from`] uploads: the
/// host format and per level its size and decode, none for levels below
/// the first sampled one. A DXT chain stops before a level not whole
/// blocks, as the CPU path's does; `None` (all on the CPU) when any other
/// level is not one [`gpu_level`] takes.
#[allow(clippy::type_complexity)]
fn gpu_plan(
    fetch: &xenon_texture::TextureFetch,
    base_len: usize,
    mips: &[(xenon_texture::TextureFetch, usize, usize)],
    bc: bool,
    float32: bool,
    limit: u64,
) -> Option<(
    wgpu::TextureFormat,
    Vec<(u32, u32, Option<(usize, [u32; 12])>)>,
)> {
    let (host, e, p) = gpu_level(fetch, 0, base_len, bc, float32, limit)?;
    let mut levels = vec![(fetch.width(), fetch.height(), Some((e, p)))];
    let first = fetch.mip_range().0 as usize;
    for (level, (m, at, len)) in (1..).zip(mips) {
        if level < first {
            levels.push((m.width(), m.height(), None));
            continue;
        }
        if host.is_compressed() && (m.width() % 4 != 0 || m.height() % 4 != 0) {
            break;
        }
        match gpu_level(m, *at, *len, bc, float32, limit)? {
            (h, e, p) if h == host => levels.push((m.width(), m.height(), Some((e, p)))),
            _ => return None,
        }
    }
    while levels.last().is_some_and(|l| l.2.is_none()) {
        levels.pop();
    }
    Some((host, levels))
}

/// What every [`texture_log_line`] starts with: tells the opt-in texture
/// log apart from the drawer's other warnings.
pub const TEXTURE_LOG_PREFIX: &str = "texture log: ";

/// The [`Drawer::texture_log`] line of fetch constant `c` in slot `n` of a
/// draw with pixel shader `ps`: the fields that change sampled values
/// (format, size, swizzle as source per output channel, X Y Z W signs
/// 0 unsigned / 1 signed / 2 biased / 3 gamma, exp_adjust, endian), the mip
/// fields (the drawer uploads the base level only), the fetch constant's
/// LOD bias (1/32 steps), whether a fetch of the slot adds its own non-zero
/// LOD bias (`instr_bias 1`), whether one picks its own LOD (`explicit`)
/// and the raw dwords.
pub fn texture_log_line(
    ps: u64,
    n: u32,
    c: [u32; 6],
    explicit_lod: bool,
    instr_bias: bool,
) -> String {
    let f = xenon_texture::TextureFetch::decode(c);
    let swizzle: String = (0..4)
        .map(|i| b"xyzw0101"[usize::from((f.swizzle >> (3 * i)) & 7)] as char)
        .collect();
    let sign: String = f.sign.iter().map(|s| char::from(b'0' + s)).collect();
    format!(
        "{TEXTURE_LOG_PREFIX}ps {ps:016x} t{n} type {} {:?} {}x{} at {:08x} swizzle {swizzle} sign {sign} exp_adjust {} endian {:?} num_format {} mips {}-{}{} at {:08x} lod_bias {} instr_bias {} {} lod | {:08x} {:08x} {:08x} {:08x} {:08x} {:08x}",
        f.fetch_type,
        f.format,
        f.width(),
        f.height(),
        f.base_address,
        f.exp_adjust,
        f.endian,
        f.num_format,
        f.mip_min_level,
        f.mip_max_level,
        if f.packed_mips { " packed" } else { "" },
        f.mip_address,
        f.lod_bias,
        u8::from(instr_bias),
        if explicit_lod { "explicit" } else { "computed" },
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
    )
}

/// Host format of a guest texture: `Rgba16Float` for half floats,
/// `Rgba32Float` for depth, 16-bit unorm and 32-bit floats (16-bit unorm and
/// 24-bit depth need more than a half's 11 bits), `Rgba8Unorm` for the rest.
/// Without filterable 32-bit floats the wide formats fall back to
/// `Rgba16Float`. That keeps the [-1, 1] range of 16-bit unorm and 24-bit
/// depth but not their precision. 32-bit floats also lose range: values with
/// a magnitude of 65520 or more become infinity and values below about 2^-25
/// flush to zero.
///
/// A fetch sign of 1 (signed) on any component moves the 8-bit formats to
/// a float format too: the decoder writes signed values in -1..1, which the
/// host then filters directly. With every component signed that is
/// `Rgba16Float`: n/127 (and the other fields of 11 bits or less) round by
/// at most 2^-12 relative, far below a step. Otherwise it is the wide
/// format, so the texture's unsigned components keep their 8-bit values
/// exactly (a half would not, and the biased and gamma conversions in the
/// shader would carry the rounding to the result).
fn host_texture_format(
    format: xenon_texture::TextureFormat,
    sign: [u8; 4],
    float32: bool,
) -> wgpu::TextureFormat {
    use xenon_texture::TextureFormat as F;
    let signed = sign.contains(&1);
    let wide = if float32 {
        wgpu::TextureFormat::Rgba32Float
    } else {
        wgpu::TextureFormat::Rgba16Float
    };
    match format.data_format() {
        F::K16Float | F::K16_16Float | F::K16_16_16_16Float => wgpu::TextureFormat::Rgba16Float,
        F::K24_8
        | F::K24_8Float
        | F::K16
        | F::K16_16
        | F::K16_16_16_16
        | F::K32Float
        | F::K32_32Float
        | F::K32_32_32Float
        | F::K32_32_32_32Float => wide,
        _ if sign == [1; 4] => wgpu::TextureFormat::Rgba16Float,
        _ if signed => wide,
        _ => wgpu::TextureFormat::Rgba8Unorm,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A depth-only clear reaches the 32-bit colour formats games clear
    /// that way, not 64-bit ones, and those colour formats do not go back
    /// to depth.
    #[test]
    fn depth_clears_transfer_to_32_bit_colour_only() {
        use TargetFormat::*;
        for depth in [D24S8, D24FS8] {
            for colour in [Rgba8, Rgb10a2, Float7e3, Rg16Fixed] {
                assert!(transferable(depth, colour), "{depth:?} to {colour:?}");
            }
            for colour in [Rgba16Float, Rgba16Fixed, Rg32Float, Float32, Rg16Float] {
                assert!(!transferable(depth, colour), "{depth:?} to {colour:?}");
            }
            for colour in [Rgb10a2, Float7e3, Rg16Fixed] {
                assert!(!transferable(colour, depth), "{colour:?} to {depth:?}");
            }
        }
    }

    #[test]
    fn deep_3d_textures_past_the_host_limit_do_not_fit() {
        use wgpu::TextureDimension::{D2, D3};
        let limits = wgpu::Limits::downlevel_defaults();
        let d3 = limits.max_texture_dimension_3d;
        assert!(fits_host((D3, d3), d3, d3, &limits));
        // Depth alone over the 3D limit, though the 2D limit is far higher.
        assert!(d3 < limits.max_texture_dimension_2d);
        assert!(!fits_host((D3, d3 + 1), 64, 64, &limits));
        assert!(!fits_host((D3, 4), d3 + 1, 64, &limits));
        assert!(fits_host((D2, 1), d3 + 1, 64, &limits));
        let layers = limits.max_texture_array_layers;
        assert!(fits_host((D2, layers), 64, 64, &limits));
        assert!(!fits_host((D2, layers + 1), 64, 64, &limits));
    }

    #[test]
    fn utc_text_is_the_calendar_date() {
        assert_eq!(utc_text(0), "1970-01-01 00:00:00 UTC");
        // A leap day, and the end of a century year that is not one.
        assert_eq!(utc_text(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_text(4_107_542_399), "2100-02-28 23:59:59 UTC");
        assert_eq!(utc_text(1_796_095_654), "2026-12-01 03:27:34 UTC");
    }

    #[test]
    fn bands_of_one_surface_join_into_one_rectangle() {
        let r = |x0, y0, x1, y1| resolve::Rect { x0, y0, x1, y1 };
        let (top, bottom) = (r(0, 0, 1280, 368), r(0, 368, 1280, 720));
        assert_eq!(rect_union(top, bottom), Some(r(0, 0, 1280, 720)));
        assert_eq!(rect_union(bottom, top), Some(r(0, 0, 1280, 720)));
        // Side by side, and one inside the other.
        assert_eq!(
            rect_union(r(0, 0, 640, 720), r(640, 0, 1280, 720)),
            Some(r(0, 0, 1280, 720))
        );
        assert_eq!(
            rect_union(r(0, 0, 1280, 720), top),
            Some(r(0, 0, 1280, 720))
        );
        // A gap, or edges that do not line up, make no rectangle.
        assert_eq!(rect_union(r(0, 0, 1280, 300), bottom), None);
        assert_eq!(rect_union(r(0, 0, 1000, 368), bottom), None);
        assert!(rect_contains(r(0, 0, 1280, 720), bottom));
        assert!(!rect_contains(bottom, top));
    }

    /// A manifest key fits only the translations a draw would build it
    /// from: a translator change to any field it takes from them makes it
    /// stale, so warm-up drops it instead of making a pipeline no draw uses.
    #[test]
    fn manifest_keys_fit_only_their_translations() {
        let vs = ShaderInfo {
            interpolators_written: 0b0011,
            textures_used: 0b01,
            ..Default::default()
        };
        let ps = ShaderInfo {
            interpolators_read: 0b0111,
            textures_used: 0b10,
            colour_targets_written: 0b0001,
            writes_depth: true,
            ..Default::default()
        };
        let (vs_extra, textures) = key_bits(&vs, &ps);
        let key = PipelineKey {
            vs: 1,
            vs_extra,
            vs_variant: Variant::Plain,
            ps: 2,
            // No depth target, so the depth export is dropped: bit 0.
            ps_extra: 1,
            ps_variant: Variant::Plain,
            ps_param_gen: None,
            topology: wgpu::PrimitiveTopology::TriangleList,
            color: [
                Some((
                    wgpu::TextureFormat::Rgba8Unorm,
                    None,
                    wgpu::ColorWrites::ALL,
                )),
                None,
                None,
                None,
            ],
            depth: None,
            cull: (wgpu::FrontFace::Ccw, None),
            textures,
        };
        assert!(key_fits(&key, &vs, &ps));
        let stale_ps = [
            ShaderInfo {
                interpolators_read: 0b1111,
                ..ps.clone()
            },
            ShaderInfo {
                textures_used: 0b100,
                ..ps.clone()
            },
            ShaderInfo {
                writes_depth: false,
                ..ps.clone()
            },
            ShaderInfo {
                colour_targets_written: 0,
                ..ps.clone()
            },
        ];
        for ps in &stale_ps {
            assert!(!key_fits(&key, &vs, ps), "{ps:?}");
        }
        let vs_writes_more = ShaderInfo {
            interpolators_written: 0b0111,
            ..vs.clone()
        };
        assert!(!key_fits(&key, &vs_writes_more, &ps));
        // With a depth target the export is kept: bit 0 must be clear.
        let depth = Some((
            wgpu::TextureFormat::Depth24PlusStencil8,
            true,
            wgpu::CompareFunction::Less,
            None,
        ));
        let with_depth = PipelineKey {
            depth,
            ..key.clone()
        };
        assert!(!key_fits(&with_depth, &vs, &ps));
        assert!(key_fits(
            &PipelineKey {
                ps_extra: 0,
                ..with_depth
            },
            &vs,
            &ps
        ));
    }

    /// A colour clear reaches the other targets on its EDRAM words only:
    /// one base, pitch, sample count and sample size, another format.
    #[test]
    fn clears_share_words_at_one_base_pitch_and_sample() {
        let at = |base_tiles, pitch, format| RenderTargetKey {
            base_tiles,
            pitch,
            format,
        };
        use TargetFormat::*;
        let rgba8 = (at(720, 1280, Rgba8), 0);
        for other in [(at(720, 1280, Float7e3), 0), (at(720, 1280, Float32), 0)] {
            assert!(shares_words(rgba8, other), "{other:?}");
        }
        // Itself; another base, pitch or sample count; 64-bit samples; depth.
        for other in [
            rgba8,
            (at(721, 1280, Float7e3), 0),
            (at(720, 640, Float7e3), 0),
            (at(720, 1280, Float7e3), 1),
            (at(720, 1280, Rgba16Float), 0),
            (at(720, 1280, D24S8), 0),
        ] {
            assert!(!shares_words(rgba8, other), "{other:?}");
        }
        // 64-bit samples share with each other, at 4x too.
        let rgba16f = (at(0, 640, Rgba16Float), 2);
        assert!(shares_words(rgba16f, (at(0, 640, Rg32Float), 2)));
    }

    /// A full memo loses its least recently used entries only: those of
    /// the replays still drawing stay.
    #[test]
    fn memo_cap_trims_the_oldest() {
        let cap = TEXTURE_MEMO_CAP;
        // Half used in replay 10 and earlier, half in replays 20 and 21.
        let ages: Vec<u64> = (0..cap as u64)
            .map(|i| if i % 2 == 0 { i % 11 } else { 20 + i % 2 })
            .collect();
        let cut = trim_cut(ages.clone(), cap / 2).unwrap();
        let kept = ages.iter().filter(|&&a| a > cut).count();
        assert_eq!((cut, kept), (10, cap / 2));
        assert_eq!(trim_cut(vec![1, 2, 3], 3), None);
        // All from one replay: none can be told apart, all go.
        assert_eq!(trim_cut(vec![5; 8], 4), Some(5));
    }

    /// Pages split at guest page boundaries per level, in level order, and
    /// the key hash follows any page's bytes.
    #[test]
    fn page_hashes_split_levels_at_guest_pages() {
        let bytes: Vec<u8> = (0..0x3000u32).map(|i| (i * 7) as u8).collect();
        // A level from 0x1800 for 0x2000 bytes, then one at 0x9000 for 0x1000.
        let segs = [(0x1800, 0, 0x2000), (0x9000, 0x2000, 0x1000)];
        let (pages, h) = page_hashes(&bytes, segs.into_iter());
        let spans: Vec<_> = pages.iter().map(|p| (p.0, p.1)).collect();
        assert_eq!(
            spans,
            [
                (0x1800, 0x2000),
                (0x2000, 0x3000),
                (0x3000, 0x3800),
                (0x9000, 0xA000)
            ]
        );
        assert_eq!(pages[1].2, hash_bytes(&bytes[0x800..0x1800]));
        let mut other = bytes.clone();
        other[0x2FFF] ^= 1;
        assert_ne!(page_hashes(&other, segs.into_iter()).1, h);
        assert_eq!(page_hashes(&bytes, segs.into_iter()).1, h);
    }

    /// Plain commands are charged by run, timed ones not at all, with two
    /// clock reads per timed command and none per plain one.
    #[test]
    fn plain_timer_charges_runs_between_timed_commands() {
        use std::cell::Cell;
        let base = Instant::now();
        let (now, reads) = (Cell::new(0u64), Cell::new(0u32));
        let clock = || {
            reads.set(reads.get() + 1);
            base + Duration::from_micros(now.get())
        };
        let mut timer = PlainTimer::new(clock);
        let mut commands = Duration::ZERO;
        // (timed, microseconds of work): runs of plain commands between
        // draws, as the replay loop sees them.
        let list = [(false, 3), (false, 4), (true, 100), (false, 5), (true, 200)];
        for (timed, work) in list {
            if timed {
                timer.charge(&mut commands);
            }
            now.set(now.get() + work);
            if timed {
                timer.restart();
            }
            // Upkeep after the command, charged as plain.
            now.set(now.get() + 1);
        }
        timer.charge(&mut commands);
        assert_eq!(commands, Duration::from_micros(3 + 4 + 5 + 5));
        assert_eq!(reads.get(), 1 + 2 * 2 + 1);
    }

    #[test]
    fn sampled_parts_scale_by_the_sample_rate() {
        let t = Instant::now();
        let us = |n| t + Duration::from_micros(n);
        let mut parts = [Duration::ZERO; 3];
        add_sampled(&mut parts, &[t, us(1), us(3), us(6)]);
        let n = PART_SAMPLE;
        assert_eq!(
            parts.map(|p| p.as_micros()),
            [1, 2, 3].map(|p| p * u128::from(n))
        );
    }

    /// A fetch constant with clamp modes, filters (mag, min, mip, aniso)
    /// and border colour.
    fn sampler_fetch(clamp: [u32; 3], f: [u32; 4], border: u32) -> xenon_texture::TextureFetch {
        let w0 = 2 | clamp[0] << 10 | clamp[1] << 13 | clamp[2] << 16;
        let w3 = f[0] << 19 | f[1] << 21 | f[2] << 23 | f[3] << 25;
        xenon_texture::TextureFetch::decode([w0, 0, 0, w3, 0, border])
    }

    /// Every clamp mode, with and without the border feature.
    #[test]
    fn sampler_key_address_modes() {
        use wgpu::AddressMode as A;
        let want = [
            (A::Repeat, A::Repeat),
            (A::MirrorRepeat, A::MirrorRepeat),
            (A::ClampToEdge, A::ClampToEdge),
            (A::ClampToEdge, A::ClampToEdge),
            (A::ClampToEdge, A::ClampToEdge),
            (A::ClampToEdge, A::ClampToEdge),
            (A::ClampToEdge, A::ClampToBorder),
            (A::ClampToEdge, A::ClampToEdge),
        ];
        for (c, &(plain, border)) in want.iter().enumerate() {
            let f = sampler_fetch([c as u32, 0, 2], [1, 1, 0, 0], 1);
            let k = sampler_key(&f, None, false);
            assert_eq!(k.address, [plain, A::Repeat, A::ClampToEdge], "mode {c}");
            assert_eq!(k.border, None, "mode {c}");
            let k = sampler_key(&f, None, true);
            assert_eq!(k.address[0], border, "mode {c}");
            let colour = (c == 6).then_some(wgpu::SamplerBorderColor::OpaqueWhite);
            assert_eq!(k.border, colour, "mode {c}");
            let exact = sampler_address(c as u8, true).1;
            assert_eq!(exact, matches!(c, 0 | 1 | 2 | 6), "mode {c}");
        }
        // Other border colours are transparent black, as in Xenia.
        let f = sampler_fetch([6, 6, 6], [0; 4], 0);
        let k = sampler_key(&f, None, true);
        assert_eq!(k.border, Some(wgpu::SamplerBorderColor::TransparentBlack));
    }

    /// Instruction filter fields override the fetch constant's unless 3
    /// (aniso 7); any anisotropy makes every filter linear, as in Xenia.
    #[test]
    fn sampler_key_filters_and_anisotropy() {
        use wgpu::FilterMode::{Linear, Nearest};
        use wgpu::MipmapFilterMode as M;
        let point = sampler_fetch([0; 3], [0, 0, 0, 0], 0);
        let k = sampler_key(&point, None, false);
        assert_eq!(
            (k.mag, k.min, k.mip, k.anisotropy),
            (Nearest, Nearest, M::Nearest, 1)
        );
        assert_eq!(sampler_key(&point, Some([3, 3, 3, 7]), false), k);
        let k = sampler_key(&point, Some([1, 3, 1, 7]), false);
        assert_eq!((k.mag, k.min, k.mip), (Linear, Nearest, M::Linear));
        let k = sampler_key(&point, Some([1, 1, 2, 7]), false);
        assert!(k.base_map);
        for (aniso, want) in [(0, 1), (1, 1), (2, 2), (3, 4), (4, 8), (5, 16), (6, 16)] {
            let f = sampler_fetch([0; 3], [1, 1, 1, aniso], 0);
            assert_eq!(
                sampler_key(&f, None, false).anisotropy,
                want,
                "aniso {aniso}"
            );
            // The instruction's aniso over point filters: linear filters
            // with it, point ones without.
            let k = sampler_key(&point, Some([3, 3, 3, aniso as u8]), false);
            let (f_want, m_want) = if aniso != 0 {
                (Linear, M::Linear)
            } else {
                (Nearest, M::Nearest)
            };
            assert_eq!(
                (k.mag, k.min, k.mip, k.anisotropy),
                (f_want, f_want, m_want, want),
                "aniso {aniso} over point"
            );
            // A base map mip filter stays one under anisotropy.
            let k = sampler_key(&point, Some([0, 0, 2, aniso as u8]), false);
            assert!(k.base_map, "aniso {aniso}");
        }
        // The instruction turns the constant's anisotropy off.
        let f = sampler_fetch([0; 3], [1, 1, 1, 5], 0);
        assert_eq!(sampler_key(&f, Some([3, 3, 3, 0]), false).anisotropy, 1);

        // Diagnostic overrides: forced anisotropy reaches linear/linear
        // fetches only; off keeps every key.
        let linear = sampler_key(&sampler_fetch([0; 3], [1, 1, 0, 0], 0), None, false);
        let k = sampler_diagnostics(linear, 8, false);
        assert_eq!((k.anisotropy, k.mip), (8, M::Linear));
        let base = sampler_key(&point, Some([1, 1, 2, 0]), false);
        let guest = sampler_key(&sampler_fetch([0; 3], [1, 1, 1, 3], 0), None, false);
        let mixed = sampler_key(&point, Some([1, 3, 3, 7]), false);
        for k in [
            k,
            linear,
            base,
            guest,
            mixed,
            sampler_key(&point, None, false),
        ] {
            assert_eq!(sampler_diagnostics(k, 1, false), k);
        }
        for k in [base, mixed, sampler_key(&point, None, false)] {
            assert_eq!(sampler_diagnostics(k, 16, false), k);
        }
        // Forced anisotropy is a floor: the guest's 4:1 rises to 16, and
        // the guest's 16:1 stays under a floor of 4 (and of 16).
        assert_eq!(guest.anisotropy, 4);
        assert_eq!(sampler_diagnostics(guest, 16, false).anisotropy, 16);
        assert_eq!(sampler_diagnostics(guest, 4, false), guest);
        let sharp = sampler_key(&sampler_fetch([0; 3], [1, 1, 1, 5], 0), None, false);
        assert_eq!(sharp.anisotropy, 16);
        assert_eq!(sampler_diagnostics(sharp, 4, false), sharp);
        assert_eq!(sampler_diagnostics(sharp, 16, false), sharp);
        // Forced linear turns point filters linear, and then forced
        // anisotropy applies.
        let k = sampler_diagnostics(sampler_key(&point, None, false), 4, true);
        assert_eq!((k.mag, k.min, k.anisotropy), (Linear, Linear, 4));
        assert_eq!(force_aniso_from(None), 1);
        assert_eq!(force_aniso_from(Some("16")), 16);
        assert_eq!(force_aniso_from(Some("3")), 1);
    }

    /// Packed filter overrides tell no override from all-zero ones and
    /// keep every field.
    #[test]
    fn packed_filters_differ() {
        assert_eq!(pack_filters(None), 0);
        assert_ne!(pack_filters(Some([0; 4])), 0);
        let base = pack_filters(Some([1, 2, 3, 4]));
        for i in 0..4 {
            let mut f = [1, 2, 3, 4];
            f[i] = 0;
            assert_ne!(pack_filters(Some(f)), base, "field {i}");
        }
    }

    /// `meets` over merged ranges agrees with checking every range.
    #[test]
    fn merged_ranges_meet_what_any_range_overlaps() {
        let raw = vec![(40, 50), (0, 4), (4, 8), (20, 30), (25, 35), (90, 91)];
        let merged = merge_ranges(raw.clone());
        assert_eq!(merged, [(0, 8), (20, 35), (40, 50), (90, 91)]);
        for a in 0..100u64 {
            for b in a + 1..=100 {
                let any = raw.iter().any(|&(lo, hi)| lo < b && a < hi);
                assert_eq!(meets(&merged, a, b), any, "[{a}, {b})");
            }
        }
        assert!(!meets(&[], 0, 10));
        assert!(merge_ranges(Vec::new()).is_empty());
    }

    /// The walk finds the windows `meets` finds, on windows of every
    /// placement around merged ranges (inside, across, between, past the
    /// last, none at all).
    #[test]
    fn windows_met_agrees_with_meets() {
        // A fixed-seed LCG (Knuth's MMIX constants): the same windows each run.
        const LCG_MUL: u64 = 6364136223846793005;
        const LCG_INC: u64 = 1442695040888963407;
        const WINDOWS: usize = 400;
        // Starts run past the last range's end (70); lengths up to this.
        const STARTS: u64 = 90;
        const MAX_LEN: u64 = 25;
        let ranges = merge_ranges(vec![(10, 20), (30, 31), (50, 70)]);
        let mut memo = BTreeMap::new();
        let mut seed = 7u64;
        for _ in 0..WINDOWS {
            seed = seed.wrapping_mul(LCG_MUL).wrapping_add(LCG_INC);
            // High bits: an LCG's low bits repeat with a short period.
            let a = (seed >> 33) % STARTS;
            let len = 1 + (seed >> 20) % MAX_LEN;
            memo.insert(a, (a + len, ()));
        }
        let want: Vec<u64> = (memo.iter())
            .filter(|&(&a, &(b, _))| meets(&ranges, a, b))
            .map(|(&a, _)| a)
            .collect();
        assert!(!want.is_empty() && want.len() < memo.len());
        assert_eq!(windows_met(&memo, &ranges), want);
        assert!(windows_met(&memo, &[]).is_empty());
        assert!(windows_met(&BTreeMap::<u64, (u64, ())>::new(), &ranges).is_empty());
    }

    /// Every byte, in every lane and in the tail, and the length change
    /// the hash.
    #[test]
    fn hash_sees_every_byte() {
        let base: Vec<u8> = (0..77u8).collect();
        let h = hash_bytes(&base);
        for i in 0..base.len() {
            let mut b = base.clone();
            b[i] ^= 1;
            assert_ne!(hash_bytes(&b), h, "byte {i}");
        }
        assert_ne!(hash_bytes(&base[..76]), h);
        assert_ne!(hash_bytes(&[0; 32]), hash_bytes(&[0; 64]));
    }

    /// The constants block holds each register of its four blocks in
    /// order, then the window base and the index offset.
    /// The named float constants, in order, whatever the mask's words.
    #[test]
    fn float_consts_reads_the_masked_constants_in_order() {
        let mut r = regs::RegisterFile::default();
        for i in 0..2 * FLOAT_STAGE_REGS {
            r.set(regs::SHADER_CONSTANT_FLOAT + i, 0x1000_0000 + i);
        }
        let picked = [0usize, 5, 63, 64, 130, 255];
        let mut mask = [0u64; 4];
        for &i in &picked {
            mask[i / 64] |= 1 << (i % 64);
        }
        for stage in 0..2 {
            let mut out = vec![0; 16 * picked.len()];
            float_consts(&r, stage, &mask, &[], &mut out);
            let want: Vec<u32> = (picked.iter())
                .flat_map(|&i| {
                    (0..4).map(move |c| 0x1000_0000 + FLOAT_STAGE_REGS * stage + 4 * i as u32 + c)
                })
                .collect();
            assert_eq!(out, to_bytes(&want), "stage {stage}");
        }
        let mut none = [7u8; 16];
        float_consts(&r, 0, &[0; 4], &[], &mut none);
        assert_eq!(none, [7; 16]);
        // A set constant takes its value in its own place; one the mask
        // leaves out is not written.
        let mut out = vec![0; 16 * picked.len()];
        float_consts(&r, 1, &mask, &[(130, [1, 2, 3, 4]), (7, [9; 4])], &mut out);
        let got = |n: usize| &out[16 * n..16 * n + 16];
        assert_eq!(got(4), to_bytes(&[1u32, 2, 3, 4]), "c130, the fifth picked");
        let c64 = FLOAT_STAGE_REGS + 4 * 64;
        assert_eq!(
            got(3),
            to_bytes(&[
                0x1000_0000 + c64,
                0x1000_0001 + c64,
                0x1000_0002 + c64,
                0x1000_0003 + c64
            ])
        );
    }

    /// Hook files in git name shaders by this hash: a toolchain whose hasher
    /// gives other values has to fail here, not turn their entries off.
    #[test]
    fn program_hash_stays_what_hook_files_hold() {
        assert_eq!(program_hash(&[1, 2, 3]), 0xBC87_EB5A_F6D7_0CEA);
    }

    /// `XENON_PS_CONSTANTS` reads back what [`ps_constants_env`] writes, and
    /// a bad entry is skipped, not the rest.
    #[test]
    fn ps_constants_round_trip_and_skip_bad_entries() {
        let list = [
            (0xF3B6_8FA3_E0C8_C045, 211, [0.0, -0.25, 1.5, 0.0]),
            (1, 0, [1.0; 4]),
        ];
        let env = ps_constants_env(&list);
        assert_eq!(
            env,
            "f3b68fa3e0c8c045:c211=0,-0.25,1.5,0;0000000000000001:c0=1,1,1,1"
        );
        assert_eq!(ps_constants_from(Some(&env)), list);
        assert_eq!(ps_constants_from(None), []);
        let bad = "zz:c1=0,0,0,0;0000000000000002:c256=0,0,0,0;0000000000000003:c1=0,0,0;\
                   0000000000000004:c5=1,2,3,4";
        assert_eq!(ps_constants_from(Some(bad)), [(4, 5, [1.0, 2.0, 3.0, 4.0])]);
    }

    /// A program loaded again is the one made before (same words, so the
    /// same hash), and the list keeps only the newest.
    #[test]
    fn recent_program_reuses_and_bounds() {
        let mut recent = Vec::new();
        let a = recent_program(&mut recent, &[1, 2, 3]);
        let b = recent_program(&mut recent, &[4, 5]);
        let a2 = recent_program(&mut recent, &[1, 2, 3]);
        assert!(Arc::ptr_eq(&a.words, &a2.words));
        assert_eq!(a.hash, program_hash(&[1, 2, 3]));
        assert_eq!(b.hash, program_hash(&[4, 5]));
        assert_eq!(recent.len(), 2);
        for n in 0..2 * RECENT_PROGRAMS as u32 {
            let p = recent_program(&mut recent, &[n, 99]);
            assert_eq!(*p.words, [n, 99]);
        }
        assert_eq!(recent.len(), RECENT_PROGRAMS);
        let a3 = recent_program(&mut recent, &[1, 2, 3]);
        assert!(!Arc::ptr_eq(&a.words, &a3.words));
        assert_eq!(a3.hash, a.hash);
    }

    #[test]
    fn consts_block_is_the_registers_in_order() {
        let mut r = regs::RegisterFile::default();
        for i in 0x3F00..0x4A00 {
            r.set(i, i.wrapping_mul(0x9E37_79B9));
        }
        r.set(regs::VGT_INDX_OFFSET, 77);
        r.set(regs::RB_ALPHA_REF, 0x3F00_0000);
        // Dithered alpha to mask offsets 3,1,0,2 in the top byte; the
        // low bits must not reach the word.
        r.set(regs::RB_COLORCONTROL, 0x8700_0015);
        let r = &r;
        let block = |base: u32, n: u32| (0..n).map(move |i| r.get(base + i));
        let mut want: Vec<u32> = block(regs::SHADER_CONSTANT_FETCH, 192)
            .chain(block(regs::SHADER_CONSTANT_BOOL, 8))
            .chain(block(regs::SHADER_CONSTANT_LOOP, 32))
            .collect();
        want.extend([0x1234_5678, 77, 0x3F00_0000, 0x87]);
        let rebase = std::array::from_fn(|k| k as i32 - 3);
        want.extend(rebase.map(|w: i32| w as u32));
        let mut got = to_bytes(&consts_prefix(r));
        got.extend(to_bytes(&consts_suffix(r, 0x1234_5678, &rebase)));
        assert_eq!(got, to_bytes(&want));
        assert_eq!(got.len(), CONSTS_BYTES);
    }

    #[test]
    fn writes_change_only_on_a_changed_word_in_the_range() {
        let mut r = regs::RegisterFile::default();
        r.set_many(100, &[1, 2, 3, 4]);
        let range = 101..103;
        // The same words, and changed words outside the range, change none.
        assert!(!writes_change(&r, 100, &[1, 2, 3, 4], range.clone()));
        assert!(!writes_change(&r, 100, &[9, 2, 3, 9], range.clone()));
        // A changed word at either end of the range does.
        assert!(writes_change(&r, 101, &[5], range.clone()));
        assert!(writes_change(&r, 102, &[9, 4], range.clone()));
        // Writes that end before it or start after it, and empty ones.
        assert!(!writes_change(&r, 90, &[7; 11], range.clone()));
        assert!(!writes_change(&r, 103, &[7], range.clone()));
        assert!(!writes_change(&r, 101, &[], range.clone()));
        // One wrapping past u32::MAX is matched up to there.
        assert!(!writes_change(&r, u32::MAX, &[7; 200], range));
    }

    /// A drawer on the test adapter, held under one lock so the unit tests
    /// never have two devices at once (lavapipe crashes when they do, as
    /// tests/common does for the integration tests), or None without an
    /// adapter (unless XENON_REQUIRE_GPU=1).
    fn gpu() -> Option<TestDrawer> {
        static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = GPU.lock().unwrap_or_else(|e| e.into_inner());
        match Drawer::new() {
            Ok(drawer) => Some(TestDrawer {
                drawer,
                _lock: lock,
            }),
            Err(Error::NoAdapter) if std::env::var("XENON_REQUIRE_GPU").as_deref() != Ok("1") => {
                None
            }
            Err(e) => panic!("{e}"),
        }
    }

    struct TestDrawer {
        drawer: Drawer,
        // Declared after `drawer`, so the device is gone before the next test.
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl std::ops::Deref for TestDrawer {
        type Target = Drawer;
        fn deref(&self) -> &Drawer {
            &self.drawer
        }
    }

    impl std::ops::DerefMut for TestDrawer {
        fn deref_mut(&mut self) -> &mut Drawer {
            &mut self.drawer
        }
    }

    fn target(base_tiles: u32, format: TargetFormat) -> Option<RenderTargetKey> {
        Some(RenderTargetKey {
            base_tiles,
            pitch: 64,
            format,
        })
    }

    #[test]
    fn covers_takes_the_same_targets_in_the_same_slots_and_more() {
        let (c0, c1) = (
            target(0, TargetFormat::Rgba8),
            target(100, TargetFormat::Rgba8),
        );
        let d = target(200, TargetFormat::D24S8);
        let open: PassKey = ([c0, c1, None, None], d);
        assert!(covers(&open, &open), "equal");
        assert!(covers(&open, &([c0, None, None, None], d)), "colour subset");
        assert!(covers(&open, &([c0, c1, None, None], None)), "no depth");
        assert!(covers(&open, &([None; 4], d)), "depth only");
        assert!(covers(&open, &([None; 4], None)), "empty");
        assert!(!covers(&open, &([c1, None, None, None], d)), "other slot");
        let e = target(300, TargetFormat::Rgba8);
        assert!(!covers(&open, &([e, None, None, None], None)), "disjoint");
        let other_depth = target(400, TargetFormat::D24S8);
        assert!(
            !covers(&open, &([c0, None, None, None], other_depth)),
            "depth"
        );
        assert!(!covers(&([c0, None, None, None], None), &open), "superset");
    }

    /// Ending a pass counts its reason only when a pass was open.
    #[test]
    fn end_pass_counts_only_an_open_pass() {
        let Some(mut d) = gpu() else { return };
        d.end_pass(PassEnd::Clear);
        assert_eq!(d.timings.pass_ends, [0; PASS_END_KINDS]);
        let tex = d.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let key = RenderTargetKey {
            base_tiles: 0,
            pitch: 4,
            format: TargetFormat::Rgba8,
        };
        let color = [Some(tex), None, None, None];
        d.pass(
            ([Some(key), None, None, None], None),
            &color,
            None,
            TIMED_DRAWS,
        );
        d.end_pass(PassEnd::Clear);
        d.end_pass(PassEnd::Flush);
        let mut want = [0; PASS_END_KINDS];
        want[PassEnd::Clear as usize] = 1;
        assert_eq!(d.timings.pass_ends, want);
        d.batch = None;
    }

    /// The `[draw]` line's pass end names are in [`PassEnd`] order, each
    /// once, so a count looked up by name is that kind's; no GPU needed.
    #[test]
    fn pass_end_names_follow_the_kinds() {
        assert_eq!(PASS_END_NAMES[PassEnd::Key as usize], "key");
        assert_eq!(PASS_END_NAMES[PassEnd::Clear as usize], "clear");
        assert_eq!(
            PASS_END_NAMES[PassEnd::TargetClear as usize],
            "target clear"
        );
        for (i, name) in PASS_END_NAMES.iter().enumerate() {
            assert!(!PASS_END_NAMES[..i].contains(name), "{name} twice");
        }
    }

    /// transfer.wgsl's `word_depth` makes exactly the depth the depth clear
    /// makes: n / 0xFFFFFF rounded to the nearest f32 for kD24S8 (a host
    /// that keeps Depth24PlusStencil8 as 32-bit float stores it as is;
    /// lavapipe's 24-bit store would hide a mismatch), float20e4 for kD24FS8.
    #[test]
    fn transfer_word_depth_matches_the_clear() {
        let Some(d) = gpu() else { return };
        // Odd n (the ones a reciprocal multiply gets wrong) across 24 bits.
        const N: u32 = 1 << 20;
        let n = |i: u32| (i << 4) | 15;
        let wgsl = [
            include_str!("resolve.wgsl"),
            include_str!("transfer.wgsl"),
            "@compute @workgroup_size(64)\n\
             fn word_depth_test(@builtin(global_invocation_id) id: vec3<u32>) {\n\
             \x20   dest[id.x] = bitcast<u32>(word_depth((id.x << 4u) | 15u));\n}\n",
        ]
        .concat();
        let module = d.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(wgsl.into()),
        });
        for float in [false, true] {
            let pipeline = d
                .device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: None,
                    layout: None,
                    module: &module,
                    entry_point: Some("word_depth_test"),
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &[("transfer_20e4", if float { 1.0 } else { 0.0 })],
                        ..Default::default()
                    },
                    cache: None,
                });
            let buffer = |usage| {
                d.device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: u64::from(N) * 4,
                    usage,
                    mapped_at_creation: false,
                })
            };
            let out = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
            let read = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
            let group = d.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 1,
                    resource: out.as_entire_binding(),
                }],
            });
            let mut enc = d.device.create_command_encoder(&Default::default());
            {
                let mut pass = enc.begin_compute_pass(&Default::default());
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(N / 64, 1, 1);
            }
            enc.copy_buffer_to_buffer(&out, 0, &read, 0, None);
            let data = d.map_read(&read, d.queue.submit([enc.finish()])).unwrap();
            for i in 0..N {
                let got = u32::from_le_bytes(data[i as usize * 4..][..4].try_into().unwrap());
                let want = if float {
                    float20e4(n(i))
                } else {
                    (f64::from(n(i)) / f64::from(0xFF_FFFFu32)) as f32
                };
                assert_eq!(got, want.to_bits(), "{float} {:06X}", n(i));
            }
        }
    }

    /// Staging that fills the arena in uneven steps keeps its host copy
    /// within the arena's size (doubling from 3 MB would reach 24 MB).
    #[test]
    fn staged_capacity_stays_within_the_arena() {
        let Some(mut d) = gpu() else { return };
        let stage = |d: &mut Drawer, part: &[u8]| {
            d.reserve(d.staged_size(part.len() as u64)).unwrap();
            d.push_bytes(part)
        };
        let part = vec![7u8; 3 << 20];
        for _ in 0..12 {
            stage(&mut d, &part);
            let arena = d.arena.as_ref().unwrap().size();
            assert!(
                d.staged.capacity() as u64 <= arena,
                "{}",
                d.staged.capacity()
            );
        }
        let big = vec![1u8; 20 << 20];
        stage(&mut d, &big);
        stage(&mut d, &part);
        assert_eq!(d.arena.as_ref().unwrap().size(), 32 << 20);
        assert!(d.staged.capacity() <= 32 << 20, "{}", d.staged.capacity());
        d.flush().unwrap();
    }

    /// Each part is padded with zeros to a multiple of 4 (at least 4) and
    /// starts at the arena's alignment; a part whose fill fails leaves
    /// nothing behind.
    #[test]
    fn pushed_parts_are_padded_and_aligned() {
        let Some(mut d) = gpu() else { return };
        d.wrap();
        let align = d.arena_align as usize;
        assert_eq!(d.push_bytes(&[1, 2, 3, 4, 5]), (0, 8));
        assert_eq!(d.staged.len(), align);
        assert_eq!(d.staged[..8], [1, 2, 3, 4, 5, 0, 0, 0]);
        assert_eq!(d.push(12, |_| false), None);
        assert_eq!(d.staged.len(), align);
        assert_eq!(d.push_bytes(&[]), (align as u64, 4));
        let s = d.push(3, |b| {
            b.copy_from_slice(&[9; 3]);
            true
        });
        assert_eq!(s, Some((2 * align as u64, 4)));
        assert_eq!(d.staged[2 * align..2 * align + 4], [9, 9, 9, 0]);
        assert_eq!(d.staged_size(5), align as u64);
        d.wrap();
    }

    /// Past the cap the least recently written targets go first, and
    /// dropping one that still held its tiles' newest pixels is reported;
    /// it comes back as a new, cleared target.
    #[test]
    fn target_cap_drops_the_least_recently_written() {
        let Some(mut d) = gpu() else { return };
        let key = |base_tiles| RenderTargetKey {
            base_tiles,
            pitch: 64,
            format: TargetFormat::Rgba8,
        };
        let mut report = Report::default();
        for base in [0, 100, 200] {
            d.target(key(base), 64, 0, &mut report).unwrap();
            d.mark_written(key(base), 64, 0);
        }
        // 64 x 2048 x 4 bytes each at scale 1; a target holds scale^2 host
        // pixels per guest pixel, and the drawer's own cap scales the same.
        let s2 = u64::from(d.scale() * d.scale());
        d.target_cap = (2 << 20) * s2;
        d.drop_targets(&mut report);
        assert!(report.warnings.is_empty(), "{report:?}");
        d.target_cap = (1 << 20) * s2;
        d.drop_targets(&mut report);
        let mut left = d.render_targets();
        left.sort_by_key(|k| k.base_tiles);
        assert_eq!(left, [key(100), key(200)]);
        assert!(!d.written.contains_key(&key(0)));
        let m = d.memory_line();
        assert!(
            m.contains(&format!("targets {s2} MB in 2, 1 dropped,")),
            "{m}"
        );
        assert_eq!(report.warnings.len(), 1, "{report:?}");
    }

    /// A transfer into a target is a use of it: it takes the source's
    /// stamp as its age, so an older target leaves first under the cap.
    #[test]
    fn a_transfer_moves_the_target_age_up() {
        let Some(mut d) = gpu() else { return };
        let at = |base_tiles, format| RenderTargetKey {
            base_tiles,
            pitch: 64,
            format,
        };
        let older = at(100, TargetFormat::Rgba8);
        let depth = at(0, TargetFormat::D24S8);
        let colour = at(0, TargetFormat::Rgba8);
        let mut report = Report::default();
        for k in [older, depth] {
            d.target(k, 64, 0, &mut report).unwrap();
            d.mark_written(k, 64, 0);
        }
        // Made current on the depth target's words: a transfer, no write.
        d.target(colour, 64, 0, &mut report).unwrap();
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(d.written[&colour].age, d.written[&depth].stamp);
        let total: u64 = d.targets.values().map(texture_bytes).sum();
        d.target_cap = total - 1;
        d.drop_targets(&mut report);
        let left = d.render_targets();
        assert!(!left.contains(&older), "{left:?}");
        assert!(left.contains(&colour) && left.contains(&depth), "{left:?}");
    }

    /// A resolve's clear of another format on its words is no use of that
    /// target: it keeps its age and still leaves first under the cap.
    #[test]
    fn an_alias_clear_keeps_the_target_age() {
        let Some(mut d) = gpu() else { return };
        let at = |base_tiles, format| RenderTargetKey {
            base_tiles,
            pitch: 64,
            format,
        };
        let (alias, newer) = (at(0, TargetFormat::Float7e3), at(100, TargetFormat::Rgba8));
        let mut report = Report::default();
        for k in [alias, newer] {
            d.target(k, 64, 0, &mut report).unwrap();
            d.mark_written(k, 64, 0);
        }
        let rect = resolve::Rect {
            x0: 0,
            y0: 0,
            x1: 64,
            y1: 64,
        };
        d.clear_alias((alias, 0), rect, 0, &mut report).unwrap();
        assert!(report.unsupported.is_empty(), "{report:?}");
        assert_eq!(d.written[&alias].stamp, d.clock, "its words are newest");
        // 1 MB at scale 1: the alias (8 bytes a pixel, 64 x 2048) and the
        // newer target (4 bytes a pixel) do not both fit.
        d.target_cap = (1 << 20) * u64::from(d.scale() * d.scale());
        d.drop_targets(&mut report);
        assert_eq!(d.render_targets(), [newer]);
    }

    #[test]
    fn spares_take_the_newest_match_and_free_the_oldest_past_the_caps() {
        let mut s = Spares::new(3, 10);
        s.put('a', 2, 1);
        s.put('b', 2, 2);
        s.put('a', 2, 3);
        assert_eq!(s.take(&'a'), Some(3));
        assert_eq!(s.take(&'c'), None);
        assert_eq!(s.bytes, 4);
        // Past the count the oldest goes (1), then past the bytes (2).
        s.put('c', 2, 4);
        s.put('c', 2, 5);
        assert_eq!(s.take(&'a'), None);
        s.put('d', 6, 6);
        assert_eq!(s.take(&'b'), None);
        assert_eq!((s.items.len(), s.bytes), (3, 10));
        s.put('d', 1, 7);
        assert_eq!((s.take(&'c'), s.take(&'c')), (Some(5), None));
        // One bigger than the byte cap is not kept.
        s.put('e', 11, 7);
        assert_eq!((s.items.len(), s.bytes), (0, 0));
        s.put('f', 1, 8);
        s.put('g', 2, 9);
        s.trim(usize::MAX, 2);
        assert_eq!((s.take(&'f'), s.bytes), (None, 2));
        s.trim(usize::MAX, 0);
        assert_eq!((s.take(&'g'), s.bytes), (None, 0));
    }

    /// The spares count against the target cap: past it with the live
    /// targets under it, the oldest spares go and the targets stay.
    #[test]
    fn target_cap_counts_the_spares() {
        let Some(mut d) = gpu() else { return };
        let key = |base_tiles| RenderTargetKey {
            base_tiles,
            pitch: 64,
            format: TargetFormat::Rgba8,
        };
        let mut report = Report::default();
        for base in [0, 100, 200, 300, 400] {
            d.target(key(base), 64, 0, &mut report).unwrap();
        }
        for base in [0, 100, 200] {
            d.mark_written(key(base), 64, 0);
        }
        for base in [300, 400] {
            let tex = d.targets.remove(&key(base)).unwrap();
            d.spare_targets
                .put(spare_key(&tex), texture_bytes(&tex), tex);
        }
        // 64 x 2048 x 4 bytes each at scale 1 (scale^2 times that above):
        // three live and two spare are 2.5 MB.
        d.target_cap = (2 << 20) * u64::from(d.scale() * d.scale());
        d.drop_targets(&mut report);
        assert_eq!(d.render_targets().len(), 3);
        assert_eq!(d.spare_targets.items.len(), 1);
        let live: u64 = d.targets.values().map(texture_bytes).sum();
        assert!(live + d.spare_targets.bytes <= d.target_cap);
        assert!(report.warnings.is_empty(), "{report:?}");
        d.flush().unwrap();
    }

    /// A new target that takes a dropped one's texture starts zeroed, as
    /// a made one does, not with the old pixels.
    #[test]
    fn reused_target_texture_starts_cleared() {
        let Some(mut d) = gpu() else { return };
        let key = |base_tiles| RenderTargetKey {
            base_tiles,
            pitch: 64,
            format: TargetFormat::Rgba8,
        };
        let mut report = Report::default();
        let tex = d.target(key(0), 64, 0, &mut report).unwrap();
        d.flush().unwrap();
        d.queue.write_texture(
            tex.as_image_copy(),
            // The texture's own width: 64 guest pixels at the drawer's scale.
            &vec![0xAB; (tex.width() * 4 * tex.height()) as usize],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(tex.width() * 4),
                rows_per_image: None,
            },
            tex.size(),
        );
        assert_eq!(d.read_render_target(key(0), 0, 0, 1, 1).unwrap(), [0xAB; 4]);
        let tex = d.targets.remove(&key(0)).unwrap();
        d.spare_targets
            .put(spare_key(&tex), texture_bytes(&tex), tex);
        d.target(key(100), 64, 0, &mut report).unwrap();
        d.flush().unwrap();
        assert!(d.spare_targets.items.is_empty());
        assert_eq!(d.read_render_target(key(100), 0, 0, 2, 2).unwrap(), [0; 16]);
        let m = d.memory_line();
        assert!(m.contains(", 1 made, 1 reused, 0 spare (0 MB),"), "{m}");
    }

    /// Texel (0, 0) of a depth target: depth (loaded in a compute pass, as
    /// Depth24PlusStencil8 depth cannot be copied out) and stencil (0
    /// without a stencil aspect).
    fn read_depth_stencil(d: &Drawer, tex: &wgpu::Texture) -> (f32, u8) {
        let module = d.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(
                "@group(0) @binding(0) var depth: texture_depth_2d;\n\
                 @group(0) @binding(1) var<storage, read_write> out: array<f32>;\n\
                 @compute @workgroup_size(1)\n\
                 fn main() { out[0] = textureLoad(depth, vec2<i32>(0, 0), 0); }\n"
                    .into(),
            ),
        });
        let pipeline = d
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: None,
                layout: None,
                module: &module,
                entry_point: Some("main"),
                compilation_options: Default::default(),
                cache: None,
            });
        let buffer = |usage| {
            d.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 256 + 256 * u64::from(tex.height()),
                usage,
                mapped_at_creation: false,
            })
        };
        let out = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        let read = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
        let view = tex.create_view(&wgpu::TextureViewDescriptor {
            aspect: wgpu::TextureAspect::DepthOnly,
            ..Default::default()
        });
        let group = d.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: out.as_entire_binding(),
                },
            ],
        });
        let mut enc = d.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
        enc.copy_buffer_to_buffer(&out, 0, &read, 0, Some(4));
        if tex.format().has_stencil_aspect() {
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::StencilOnly,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &read,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 256,
                        bytes_per_row: Some(256),
                        rows_per_image: None,
                    },
                },
                // Depth and stencil copies take the whole texture.
                tex.size(),
            );
        }
        let scope = d.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let cmd = enc.finish();
        if let Some(e) = block_on(scope.pop()) {
            panic!("{e}");
        }
        let data = d.map_read(&read, d.submit_now([cmd])).unwrap();
        (f32::from_le_bytes(data[..4].try_into().unwrap()), data[256])
    }

    /// A depth target that takes a dropped one's texture starts with depth
    /// and stencil 0, and its clear passes validation.
    #[test]
    fn reused_depth_target_texture_starts_cleared() {
        let Some(mut d) = gpu() else { return };
        for format in [TargetFormat::D24S8, TargetFormat::D24FS8] {
            let key = |base_tiles| RenderTargetKey {
                base_tiles,
                pitch: 64,
                format,
            };
            let mut report = Report::default();
            let tex = d.target(key(0), 64, 0, &mut report).unwrap();
            d.flush().unwrap();
            let stencil = tex.format().has_stencil_aspect();
            let view = tex.create_view(&Default::default());
            let mut enc = d.device.create_command_encoder(&Default::default());
            enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.75),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: stencil.then_some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0x5A),
                        store: wgpu::StoreOp::Store,
                    }),
                }),
                ..Default::default()
            });
            d.submit_now([enc.finish()]);
            let want = if stencil { 0x5A } else { 0 };
            assert_eq!(read_depth_stencil(&d, &tex), (0.75, want), "{format:?}");
            let tex = d.targets.remove(&key(0)).unwrap();
            d.spare_targets
                .put(spare_key(&tex), texture_bytes(&tex), tex);
            let tex = d.target(key(100), 64, 0, &mut report).unwrap();
            d.flush().unwrap();
            assert!(d.spare_targets.items.is_empty(), "{format:?}");
            assert_eq!(read_depth_stencil(&d, &tex), (0.0, 0), "{format:?}");
            // A validation error on the submit thread comes out here.
            d.flush().unwrap();
            assert!(report.warnings.is_empty(), "{report:?}");
            d.targets.clear();
        }
    }

    #[test]
    fn drop_keeps_a_target_whose_newest_alias_does_not_transfer() {
        let Some(mut d) = gpu() else { return };
        let key = |format| RenderTargetKey {
            base_tiles: 0,
            pitch: 64,
            format,
        };
        let mut report = Report::default();
        // (format, msaa) in write order; the last one transferable but at
        // another row width does not transfer either.
        for (formats, kept) in [
            (
                &[
                    (TargetFormat::D24S8, 0),
                    (TargetFormat::Rgba8, 0),
                    (TargetFormat::Rgba16Float, 0),
                ][..],
                true,
            ),
            (
                &[
                    (TargetFormat::D24S8, 0),
                    (TargetFormat::Rgba8, 0),
                    (TargetFormat::D24FS8, 2),
                ][..],
                true,
            ),
            (
                &[(TargetFormat::D24S8, 0), (TargetFormat::Rgba8, 0)][..],
                false,
            ),
        ] {
            d.targets.clear();
            d.written.clear();
            for &(f, msaa) in formats {
                d.target(key(f), 64, msaa, &mut report).unwrap();
                d.mark_written(key(f), 64, msaa);
            }
            d.drop_targets(&mut report);
            let depth = key(TargetFormat::D24S8);
            assert_eq!(d.render_targets().contains(&depth), kept, "{formats:?}");
            assert_eq!(d.written.contains_key(&depth), kept, "{formats:?}");
        }
    }

    #[test]
    fn slice_memory_writes_inside_only() {
        let mut m = SliceMemory {
            base: 0x10,
            data: vec![0; 4],
        };
        assert!(m.write_bytes(0x12, &[1, 2]));
        assert!(!m.write_bytes(0x13, &[1, 2]));
        assert!(!m.write_bytes(0x0F, &[1]));
        assert_eq!(m.data, vec![0, 0, 1, 2]);
    }

    /// The half fast path of `decode_level` gives the bytes of the f32
    /// round trip it replaces: random halves, denormals, infinities, NaNs,
    /// constant swizzles, on the base and each mip level.
    #[test]
    fn half_textures_decode_as_through_f32() {
        use xenon_texture::{Endian, TextureFetch, TextureFormat as F};
        let specials = [
            0x0000, 0x8000, 0x0001, 0x8001, 0x03FF, 0x0400, 0x3C00, 0x7BFF, 0x7C00, 0xFC00, 0x7C01,
            0x7E00, 0x7FFF, 0xFC01, 0xFFFF,
        ];
        let mut seed = 0x9E37_79B9u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let swz = |s: [u32; 4]| s[0] | s[1] << 3 | s[2] << 6 | s[3] << 9;
        for format in [
            F::K16Float,
            F::K16_16Float,
            F::K16_16_16_16Float,
            F::K16_16Expand,
        ] {
            for swizzle in [swz([0, 1, 2, 3]), swz([0, 1, 5, 5]), swz([2, 4, 0, 5])] {
                let words = [
                    2 | (64 >> 5) << 22 | 1 << 31,
                    format as u32 | (Endian::K8in32 as u32) << 6 | 0x1234 << 12,
                    63 | 31 << 13,
                    swizzle << 1,
                    3 << 6,
                    1 << 9 | 0x0008_0000,
                ];
                let base = TextureFetch::decode(words);
                let levels: Vec<_> = std::iter::once(base)
                    .chain(xenon_texture::mip_fetches(&base))
                    .collect();
                assert_eq!(levels.len(), 4);
                for fetch in levels {
                    let len = xenon_texture::bytes_needed(&fetch).unwrap();
                    let bytes: Vec<u8> = (0..len / 2)
                        .flat_map(|_| {
                            let r = next();
                            let h = match r % 4 {
                                0 => specials[(r >> 8) as usize % specials.len()],
                                _ => (r >> 16) as u16,
                            };
                            h.to_le_bytes()
                        })
                        .collect();
                    let img = xenon_texture::decode_base_level_f32(&fetch, &bytes).unwrap();
                    let want: Vec<u8> = img
                        .rgba
                        .iter()
                        .flat_map(|&v| formats::f32_to_half(v).to_le_bytes())
                        .collect();
                    for float32 in [false, true] {
                        let (host, w, h, data) =
                            decode_level(&fetch, &bytes, PLANE, false, float32).unwrap();
                        assert_eq!(host, wgpu::TextureFormat::Rgba16Float);
                        assert_eq!((w, h), (img.width, img.height));
                        assert!(data == want, "{format:?} swizzle {swizzle:#x} {w}x{h}");
                    }
                }
            }
        }
    }

    /// A decode key uploaded with new bytes drops the entry of its last
    /// hash, and only that one.
    #[test]
    fn new_upload_of_a_key_drops_its_stale_entry() {
        let mut latest = HashMap::default();
        let mut cache: HashMap<([u32; 6], u64), ((), u64, u64)> = HashMap::default();
        let (a, b) = ([1; 6], [2; 6]);
        let mut bytes = 0;
        for (key, len) in [((a, 10), 100), ((b, 10), 7), ((a, 11), 100), ((a, 12), 100)] {
            bytes -= drop_stale(&mut latest, &mut cache, key);
            bytes += len;
            cache.insert(key, ((), len, 0));
        }
        assert_eq!(bytes, 107);
        let mut keys: Vec<_> = cache.keys().copied().collect();
        keys.sort();
        assert_eq!(keys, [(a, 12), (b, 10)]);
        // An entry evicted already frees nothing more.
        cache.remove(&(a, 12));
        assert_eq!(drop_stale(&mut latest, &mut cache, (a, 13)), 0);
        assert_eq!(drop_stale(&mut latest, &mut cache, (b, 10)), 0);
    }

    /// A 64x64 fetch of `format` (tiled or not, endian 8in32, mips 1 to
    /// `max` after the base).
    fn plan_fetch(format: u32, tiled: bool, max: u32) -> xenon_texture::TextureFetch {
        xenon_texture::TextureFetch::decode([
            2 | (2 << 22) | (u32::from(tiled) << 31),
            format | (2 << 6) | 0x4_0000,
            63 | (63 << 13),
            u32::from(IDENTITY_SWIZZLE) << 1,
            max << 6,
            0x8_0000 | (1 << 9),
        ])
    }

    /// The DecodeParams of each kernel: blocks, tiled pitch in blocks,
    /// word offset and output rows padded to 256 bytes.
    #[test]
    fn gpu_level_params() {
        use wgpu::TextureFormat as H;
        let swizzle = u32::from(IDENTITY_SWIZZLE);
        let rgba8 = plan_fetch(6, true, 0);
        let p = gpu_level(&rgba8, 64, 16384, false, true, u64::MAX).unwrap();
        assert_eq!(
            p,
            (
                H::Rgba8Unorm,
                0,
                [64, 64, 64, 2, swizzle, 16, 64, 0, 0, 0, 0, 0]
            )
        );
        // k_32_FLOAT to Rgba32Float: 16 host bytes per texel.
        let p = gpu_level(&plan_fetch(36, true, 0), 0, 16384, false, true, u64::MAX).unwrap();
        assert_eq!((p.0, p.1, p.2[6], p.2[8]), (H::Rgba32Float, 1, 256, 0));
        let p = gpu_level(&plan_fetch(36, true, 0), 0, 16384, false, false, u64::MAX).unwrap();
        assert_eq!((p.0, p.2[6], p.2[8]), (H::Rgba16Float, 128, 1));
        // DXT1: 16x16 blocks of 8 bytes, a 32-block pitch, 128 bytes a row
        // padded to 256.
        let p = gpu_level(&plan_fetch(18, true, 0), 0, 8192, true, true, u64::MAX).unwrap();
        assert_eq!(
            p,
            (
                H::Bc1RgbaUnorm,
                2,
                [16, 16, 32, 2, swizzle, 0, 64, 0, 3, 0, 0, 0]
            )
        );
        // DXT without BC textures, linear, unaligned, short or over the
        // limit: the CPU's.
        assert_eq!(
            gpu_level(&plan_fetch(18, true, 0), 0, 4096, false, true, u64::MAX),
            None
        );
        assert_eq!(
            gpu_level(&plan_fetch(6, false, 0), 0, 16384, false, true, u64::MAX),
            None
        );
        assert_eq!(gpu_level(&rgba8, 2, 16384, false, true, u64::MAX), None);
        assert_eq!(gpu_level(&rgba8, 0, 16383, false, true, u64::MAX), None);
        assert_eq!(gpu_level(&rgba8, 0, 16384, false, true, 16383), None);
        // Signs: float formats ignore them, 16-bit fixed point reads as
        // snorm when every component is signed and on the CPU when only
        // some are.
        let mode = |format, sign| {
            let f = xenon_texture::TextureFetch {
                sign,
                ..plan_fetch(format, true, 0)
            };
            gpu_level(&f, 0, 32768, false, true, u64::MAX).map(|p| p.2[8])
        };
        assert_eq!(mode(36, [0, 1, 0, 0]), Some(0));
        assert_eq!(mode(26, [1; 4]), Some(FIXED16_MODE + FIXED16_SNORM));
        assert_eq!(mode(26, [0, 1, 0, 0]), None);
    }

    /// A plan covers the levels the CPU path uploads: a DXT chain stops
    /// before its first level that is not whole blocks.
    #[test]
    fn gpu_plan_levels() {
        let mips_of = |f: &xenon_texture::TextureFetch| {
            let mut at = xenon_texture::bytes_needed(f).unwrap();
            let base = at;
            let mips: Vec<_> = xenon_texture::mip_fetches(f)
                .map(|m| {
                    let len = xenon_texture::bytes_needed(&m).unwrap();
                    at += len;
                    (m, at - len, len)
                })
                .collect();
            (base, mips)
        };
        let bc = plan_fetch(20, true, 6);
        let (base, mips) = mips_of(&bc);
        let (host, levels) = gpu_plan(&bc, base, &mips, true, true, u64::MAX).unwrap();
        assert_eq!(host, wgpu::TextureFormat::Bc3RgbaUnorm);
        let sizes: Vec<_> = levels.iter().map(|l| (l.0, l.1)).collect();
        assert_eq!(sizes, [(64, 64), (32, 32), (16, 16), (8, 8), (4, 4)]);
        let offsets: Vec<_> = levels
            .iter()
            .map(|l| l.2.unwrap().1[5] as usize * 4)
            .collect();
        assert_eq!(
            offsets[1..],
            mips[..4].iter().map(|m| m.1).collect::<Vec<_>>()[..]
        );
        let rgba8 = xenon_texture::TextureFetch {
            mip_min_level: 2,
            ..plan_fetch(6, true, 6)
        };
        let (base, mips) = mips_of(&rgba8);
        let (_, levels) = gpu_plan(&rgba8, base, &mips, true, true, u64::MAX).unwrap();
        let decoded: Vec<_> = levels.iter().map(|l| l.2.is_some()).collect();
        assert_eq!(decoded, [true, false, true, true, true, true, true]);
        // A level the GPU cannot take puts the whole chain on the CPU.
        let mut unaligned = mips.clone();
        unaligned[1].1 += 2;
        assert!(gpu_plan(&rgba8, base, &unaligned, true, true, u64::MAX).is_none());
    }

    #[test]
    fn host_texture_formats() {
        use wgpu::TextureFormat as H;
        use xenon_texture::TextureFormat as F;
        let (unsigned, signed, mixed) = ([0; 4], [1; 4], [1, 0, 3, 1]);
        assert_eq!(
            host_texture_format(F::K8_8_8_8, unsigned, true),
            H::Rgba8Unorm
        );
        assert_eq!(
            host_texture_format(F::K8_8_8_8, signed, true),
            H::Rgba16Float
        );
        assert_eq!(
            host_texture_format(F::K8_8_8_8, mixed, true),
            H::Rgba32Float
        );
        assert_eq!(host_texture_format(F::Dxt1, signed, true), H::Rgba16Float);
        assert_eq!(host_texture_format(F::Dxt1, mixed, false), H::Rgba16Float);
        assert_eq!(host_texture_format(F::Dxt1, unsigned, true), H::Rgba8Unorm);
        assert_eq!(
            host_texture_format(F::K16Expand, unsigned, true),
            H::Rgba16Float
        );
        assert_eq!(
            host_texture_format(F::K24_8Float, unsigned, true),
            H::Rgba32Float
        );
        assert_eq!(
            host_texture_format(F::K24_8Float, unsigned, false),
            H::Rgba16Float
        );
        assert_eq!(
            host_texture_format(F::K16_16, unsigned, true),
            H::Rgba32Float
        );
        assert_eq!(host_texture_format(F::K16_16, signed, true), H::Rgba32Float);
    }

    #[test]
    fn vertex_patch_adds_epilogue_and_outputs() {
        let src =
            "struct VsOut {\n    @builtin(position) pos: vec4<f32>,\n}\n    out.pos = o_pos;\n";
        let p = patch_vertex_wgsl(src, 0b100, Group0::Dynamic).unwrap();
        assert!(p.contains("@location(2) o2: vec4<f32>,"));
        assert!(p.contains("out.pos = xe_epilogue(o_pos);\n    out.o2 = o_interp[2];"));
        assert!(p.contains("fn xe_epilogue"));
        assert!(patch_vertex_wgsl("nothing", 0, Group0::Dynamic).is_err());
    }

    #[test]
    fn arena_parts_start_on_a_quad() {
        let limits = |uniform, storage| wgpu::Limits {
            min_uniform_buffer_offset_alignment: uniform,
            min_storage_buffer_offset_alignment: storage,
            ..Default::default()
        };
        assert_eq!(arena_align(&limits(4, 4)), 16);
        assert_eq!(arena_align(&limits(64, 16)), 64);
        assert_eq!(arena_align(&limits(4, 256)), 256);
    }

    #[test]
    fn group0_record_needs_vulkan_its_limits_and_no_switch() {
        let limits = wgpu::Limits {
            max_inter_stage_shader_variables: 18,
            max_storage_buffer_binding_size: ARENA_MIN,
            ..Default::default()
        };
        let vk = wgpu::Backend::Vulkan;
        assert_eq!(group0_mode(vk, &limits, None), Group0::Record);
        assert_eq!(group0_mode(vk, &limits, Some("record")), Group0::Record);
        assert_eq!(group0_mode(vk, &limits, Some(" dynamic")), Group0::Dynamic);
        assert_eq!(
            group0_mode(wgpu::Backend::Gl, &limits, None),
            Group0::Dynamic
        );
        let few = wgpu::Limits {
            max_inter_stage_shader_variables: 17,
            ..limits.clone()
        };
        assert_eq!(group0_mode(vk, &few, None), Group0::Dynamic);
        let small = wgpu::Limits {
            max_storage_buffer_binding_size: ARENA_MIN - 4,
            ..limits
        };
        assert_eq!(group0_mode(vk, &small, None), Group0::Dynamic);
    }

    #[test]
    fn record_words_follow_the_epilogue() {
        let epi = std::array::from_fn(|i| 100 + i as u32);
        let r = record_words(
            &epi,
            (0x1000, 0x40),
            (0x2000, 1328),
            (0x3004, 12),
            [(0x4000, 16), (0x5000, 64)],
        );
        assert_eq!(r[..state::EPILOGUE_WORDS], epi);
        assert_eq!(
            r[state::EPILOGUE_WORDS..],
            [0x400, 0x10, 0x200, 0xC01, 0x400, 0x500, 0, 0]
        );
    }

    #[test]
    fn record_rect_list_keeps_the_record() {
        let src = format!(
            "var<private> r: array<vec4<f32>, 64>;
var<private> xe_rec: array<vec4<u32>, 2>;
{}",
            xenon_shader::RECORD_VS_ENTRY
        );
        let w = rect_list_wgsl(&src, 0b1, Group0::Record).unwrap();
        assert!(w.contains(
            "fn xe_vs_body(vertex_index: u32) -> VsOut {
    r = "
        ));
        assert!(!w.contains("xe_rec = "), "{w}");
        assert!(w.contains(
            "@vertex
fn vs_main(@builtin(vertex_index) host_index: u32, @builtin(instance_index) xe_instance: u32) -> VsOut {
    xe_rec_load(xe_instance);
    let first"
        ));
        assert!(w.contains("o.xe_rec_at = a.xe_rec_at;"));
        assert!(w.contains("return xe_words[xe_rec[0].w + i];"));
        assert!(!w.contains("@binding(3)"));
        // The dynamic entry is not the record's.
        assert!(rect_list_wgsl(&src, 0, Group0::Dynamic).is_err());
        let p = patch_vertex_wgsl(
            "    @builtin(position) pos: vec4<f32>,
    out.pos = o_pos;
",
            0,
            Group0::Record,
        )
        .unwrap();
        assert!(p.contains("xe_quads[at + 2u]") && !p.contains("@binding(2)"));
    }

    #[test]
    fn rect_list_wrapper_resets_privates_and_makes_the_fourth_corner() {
        let src = "var<private> r: array<vec4<f32>, 64>;\nvar<private> a0: i32;\n\
            @vertex\nfn vs_main(@builtin(vertex_index) vertex_index: u32) -> VsOut {\n";
        let w = rect_list_wgsl(src, 0b101, Group0::Dynamic).unwrap();
        // The wrapper takes the host's vertex index; the body the guest's.
        assert!(w.contains(
            "@vertex\nfn vs_main(@builtin(vertex_index) host_index: u32) -> VsOut {\n    let first"
        ));
        assert!(w.contains(
            "fn xe_vs_body(vertex_index: u32) -> VsOut {\n    \
             r = array<vec4<f32>, 64>();\n    a0 = i32();\n"
        ));
        assert!(w.contains("o.o0 = (b.o0 - a.o0) + c.o0;\n    o.o2 = (b.o2 - a.o2) + c.o2;"));
        assert!(!w.contains("o.o1 ="));
        assert!(rect_list_wgsl("var<private> x: i32 = 1;\n", 0, Group0::Dynamic).is_err());
        let ps = output_pixel_wgsl("    out.c0 = o_col[0];\n", 0, 0, 31.875, 1.0, 1.0).unwrap();
        assert!(ps.contains("vec3<f32>(31.875)), clamp(o_col[0].w, 0.0, 1.0));"));
        assert!(output_pixel_wgsl("", 0, 0, 1.0, 1.0, 1.0).is_err());
        let ps =
            output_pixel_wgsl("    out.c2 = o_col[2];\n", 2, 0, f32::INFINITY, 1.0, 1.0).unwrap();
        assert!(ps.contains("out.c2 = vec4<f32>(o_col[2].xyz, clamp(o_col[2].w, 0.0, 1.0));"));
        let inf = f32::INFINITY;
        let ps = output_pixel_wgsl("    out.c1 = o_col[1];\n", 1, -2, inf, inf, 1.0).unwrap();
        assert!(ps.contains("out.c1 = vec4<f32>((o_col[1] * 0.25).xyz, (o_col[1] * 0.25).w);"));
        let ps = output_pixel_wgsl("    out.c3 = o_col[3];\n", 3, 1, inf, inf, 0.03125).unwrap();
        assert!(
            ps.contains("out.c3 = vec4<f32>((o_col[3] * 2.0).xyz, (o_col[3] * 2.0).w) * 0.03125;")
        );
        let ps = format!("struct PsOut {{\n{DEPTH_MEMBER}}}\n{DEPTH_STORE}    return out;\n");
        assert_eq!(
            drop_depth_wgsl(&ps).unwrap(),
            "struct PsOut {\n}\n    return out;\n"
        );
        assert!(drop_depth_wgsl(DEPTH_MEMBER).is_err());
    }

    /// RB_COLORCONTROL's alpha test needs bit 3 and a function other than
    /// always, and both it and alpha to mask need a shader writing oC0 in
    /// edram mode 4.
    #[test]
    fn alpha_test_bits_and_wgsl() {
        // Greater (4), test on: bit 1 and the function in bits 2..5.
        assert_eq!(alpha_extra(0x0C, true, true), 2 | 4 << 2);
        assert_eq!(alpha_extra(0x0C, false, true), 0);
        assert_eq!(alpha_extra(0x0C, true, false), 0, "depth only");
        assert_eq!(
            alpha_extra(0x10, true, false),
            0,
            "depth only, alpha to mask"
        );
        assert_eq!(alpha_extra(0x04, true, true), 0, "test off");
        assert_eq!(alpha_extra(0x0F, true, true), 0, "always");
        assert_eq!(alpha_extra(0x08, true, true), 2, "never");
        assert_eq!(alpha_extra(0x10, true, true), 1 << 5, "alpha to mask");
        let store = "    out.c0 = o_col[0];
";
        let ps = alpha_test_wgsl(store, alpha_extra(0x0E, true, true)).unwrap();
        assert_eq!(
            ps,
            "    if !(o_col[0].w >= xe_alpha_ref()) { discard; }
    out.c0 = o_col[0];
"
        );
        // Alpha to mask adds a pixel position parameter to an entry point
        // with none or with an input struct, and reads parameter
        // generation's position when the shader has it.
        let entry = |params: &str| {
            format!(
                "fn ps_main({params}) -> PsOut {{
{store}"
            )
        };
        let mask = alpha_extra(0x08 | 0x10, true, true);
        let ps = alpha_test_wgsl(&entry(""), mask).unwrap();
        assert!(ps.starts_with(&format!(
            "fn ps_main({A2M_POS_PARAM}, ) -> PsOut {{
"
        )));
        assert!(ps.contains(
            "    if !(false) { discard; }
    let xe_a2m_px = vec2<u32>(xe_a2m_pos.xy) & vec2<u32>(1u);"
        ));
        assert!(ps.contains("1.0 - f32(xe_a2m_offset) * 0.25"));
        let ps = alpha_test_wgsl(&entry("input: PsIn"), mask).unwrap();
        assert!(ps.starts_with(&format!("fn ps_main({A2M_POS_PARAM}, input: PsIn)")));
        let with_coord = format!(
            "struct PsIn {{
    {FRAG_COORD_MEMBER}
}}
{}",
            entry("input: PsIn")
        );
        let ps = alpha_test_wgsl(&with_coord, mask).unwrap();
        assert!(!ps.contains("xe_a2m_pos"), "{ps}");
        assert!(ps.contains("vec2<u32>(input.xe_frag_coord.xy)"));
        assert!(alpha_test_wgsl(store, mask).is_err(), "no entry point");
        // The same on what the translator writes for a pixel shader with
        // parameter generation: its text still holds PS_ENTRY and
        // FRAG_COORD_MEMBER, so alpha to mask adds no second position input
        // (WGSL refuses two).
        use xenon_shader::asm;
        use xenon_shader::ucode::{AluInstr, AluSrc, CfInstr, Exec, Instr, VectorOp};
        let r1 = AluSrc::temp(1, asm::SWZ_XYZW);
        let export = AluInstr::vector(VectorOp::Max, 0, asm::mask("xyzw"), &[r1, r1]);
        let words = asm::assemble(
            &[CfInstr::Exec(Exec::new(0, 1, true))],
            &[Instr::Alu(export.exported(0))],
        );
        let param_gen = ParamGen {
            register: 1,
            primitive: ParamGenPrimitive::Other,
        };
        let t = translate_words(&words, false, Some(param_gen), Group0::Dynamic).unwrap();
        let ps = alpha_test_wgsl(&t.wgsl, mask).unwrap();
        assert!(ps.contains("vec2<u32>(input.xe_frag_coord.xy)"), "{ps}");
        assert!(!ps.contains(A2M_POS_PARAM), "{ps}");
        assert!(alpha_test_wgsl(
            "    out.c1 = o_col[1];
",
            2
        )
        .is_err());
    }

    #[test]
    fn index_range_skips_resets_and_applies_the_offset() {
        let range = |i: &[u32], o| offset_range(min_max(i), o);
        assert_eq!(range(&[7, u32::MAX, 3, 9], 0), Some((3, 9)));
        assert_eq!(range(&[u32::MAX], 0), None);
        assert_eq!(range(&[1, 2], 10), Some((11, 12)));
        // The shader keeps 24 bits of the 32-bit sum.
        assert_eq!(range(&[1, 2], 0xFF00_0000), Some((1, 2)));
        assert_eq!(range(&[0, 5], 0xFF_FFFE), None);
        assert_eq!(range(&[0, 5], u32::MAX - 1), None);
        assert_eq!(range(&[3, 5], u32::MAX - 1), Some((1, 3)));
    }

    #[test]
    fn fetch_range_bounds_clips_and_falls_back() {
        let r = |stride, bounded, first, end| VertexFetchReach {
            fetch_const: 2,
            stride,
            bounded,
            first,
            end,
        };
        let a = 0x1000;
        // Vertices 4..=6 of stride 4, words 0..3 and 1..4.
        let reach = [r(4, true, 0, 3), r(4, true, 1, 4)];
        assert_eq!(
            fetch_range(a, 256, 2, &reach, Some((4, 6))),
            (a + 64, a + 112, false)
        );
        // Another constant's reach, or unknown indices: the whole buffer,
        // which such a fetch may read past.
        let whole = (a, a + 1024, true);
        assert_eq!(fetch_range(a, 256, 3, &reach, Some((4, 6))), whole);
        assert_eq!(fetch_range(a, 256, 2, &reach, None), whole);
        assert_eq!(
            fetch_range(a, 256, 2, &[r(4, false, 0, 1)], Some((0, 0))),
            whole
        );
        // Stride 0 needs no indices; a negative offset and an end past the
        // buffer are clipped.
        assert_eq!(
            fetch_range(a, 256, 2, &[r(0, true, 5, 7)], None),
            (a + 20, a + 28, false)
        );
        assert_eq!(
            fetch_range(a, 16, 2, &[r(4, true, -2, 1)], Some((0, 9))),
            (a, a + 64, true)
        );
        // Entirely past the buffer: nothing, and clipped.
        let (lo, hi, clipped) = fetch_range(a, 16, 2, &[r(4, true, 0, 1)], Some((20, 30)));
        assert_eq!((lo == hi, clipped), (true, true));
    }

    /// A draw that may read past a buffer stages one span, unless that
    /// span would be huge (a buffer far from the others).
    #[test]
    fn part_gap_merges_clipped_draws_unless_the_span_is_huge() {
        let near = [(0x1000, 0x2000, 0), (0x9000, 0xA000, 1)];
        assert_eq!(part_gap(false, &near), WINDOW_GAP);
        assert_eq!(part_gap(true, &near), u64::MAX);
        let far = [
            (0x0F4A_C500, 0x0F4B_8E6C, 95),
            (0x1AF7_0000, 0x1AFF_0000, 91),
        ];
        assert_eq!(part_gap(true, &far), WINDOW_GAP);
        assert_eq!(part_gap(true, &[]), u64::MAX);
    }

    /// Every destination the drawer writes resolves on the GPU, with the
    /// texel size resolve.wgsl writes for its code.
    #[test]
    fn every_resolve_destination_is_on_the_gpu() {
        for f in 0..64 {
            let Some(bytes) = formats::dest_bytes(f) else {
                assert_eq!(gpu_dest(f), None, "{f}");
                continue;
            };
            let code = gpu_dest(f).unwrap_or_else(|| panic!("{f}"));
            assert_eq!(bytes == 8, matches!(code, 4 | 6 | 7), "{f}");
        }
    }
}
