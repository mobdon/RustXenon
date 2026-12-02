//! Audio calls: render clients are asked for frames at the console's rate,
//! paced by a host timer and never by the output device. Decoding, mixing,
//! the .wav and live playback are in [`super::sound`].

use super::*;

/// Name of a render client's host thread, before the client's number: the
/// thread report reads it to say what the thread runs.
pub const AUDIO_THREAD_PREFIX: &str = "audio-";

/// (callback record, driver out). The record holds the callback and its
/// argument. The callback is passed the address of a word holding that
/// argument, not the argument itself (as Xenia's audio system does). The
/// callback asks the title for the next 256-sample frame;
/// it runs on a thread of its own at the console's rate (48 kHz / 256, one
/// call every 5.33 ms). The first client with a callback also ticks the
/// mixer.
pub fn x_audio_register_render_driver_client(rt: &Runtime, c: &mut Context) {
    let (rec, out) = (arg(rt, c, 0), arg(rt, c, 1));
    let (f, user) = (rt.mem.read_u32(rec), rt.mem.read_u32(rec + 4));
    let n = CLIENTS.fetch_add(1, Ordering::Relaxed);
    if out != 0 {
        rt.mem.write_u32(out, 0x4155_0000 | n);
    }
    // Only the first client with a callback ticks the mixer.
    if f != 0 {
        let arg_cell = callback_arg_cell(rt, user);
        let ticks = !TICKING.swap(true, Ordering::Relaxed);
        let rt = crate::runtime();
        std::thread::Builder::new()
            .name(format!("{AUDIO_THREAD_PREFIX}{n}"))
            // It runs the title's render callback.
            .stack_size(xenon_rt::runtime::THREAD_STACK)
            .spawn(move || {
                let (base, _) = super::threads::new_context(&rt, 64 << 10);
                let period = std::time::Duration::from_nanos(5_333_333);
                let mut next = std::time::Instant::now();
                loop {
                    next += period;
                    std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
                    let mut c = base.clone();
                    c.r[3] = arg_cell as u64;
                    rt.call(&mut c, f);
                    if ticks {
                        super::sound::tick();
                    }
                }
            })
            .expect("cannot start a host thread");
    }
    ret(c, STATUS_SUCCESS);
}

/// A guest word holding a render callback's argument: what the callback
/// is passed.
pub fn callback_arg_cell(rt: &Runtime, user: u32) -> u32 {
    let cell = super::memory::physical(rt, 4, 4);
    rt.mem.write_u32(cell, user);
    cell
}

static CLIENTS: AtomicU32 = AtomicU32::new(0);
static TICKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn x_audio_unregister_render_driver_client(_: &Runtime, c: &mut Context) {
    ret(c, STATUS_SUCCESS);
}
pub fn x_audio_submit_render_driver_frame(rt: &Runtime, c: &mut Context) {
    super::sound::submit(rt, arg(rt, c, 0), arg(rt, c, 1));
    ret(c, STATUS_SUCCESS);
}

/// Starts writing the mixed sound to `path` (`--audio-wav`).
pub fn start_wav(path: &std::path::Path) -> std::io::Result<()> {
    super::sound::start_wav(path)
}

/// Mixes what is still queued and patches the .wav header.
pub fn finish_wav() {
    super::sound::finish();
}
pub fn x_audio_get_voice_category_volume_change_mask(rt: &Runtime, c: &mut Context) {
    rt.mem.write_u32(arg(rt, c, 1), 0);
    ret(c, STATUS_SUCCESS);
}
pub fn x_audio_get_voice_category_volume(rt: &Runtime, c: &mut Context) {
    rt.mem.write_u32(arg(rt, c, 1), 1f32.to_bits());
    ret(c, STATUS_SUCCESS);
}
/// Stereo speakers.
pub fn x_audio_get_speaker_config(rt: &Runtime, c: &mut Context) {
    rt.mem.write_u32(arg(rt, c, 0), 0x0001_0001);
    ret(c, STATUS_SUCCESS);
}

// ---- ducker ----------------------------------------------------------------

// The ducker lowers the title's sound while a player talks over voice chat.
// There is no voice chat here, so it never acts, and its settings are fixed
// at these defaults. The console's own defaults and the settings' types
// (integer or float) are not known: zero reads as 0 and as 0.0 alike.
const DUCKER_LEVEL: u32 = 0;
const DUCKER_THRESHOLD: u32 = 0;
const DUCKER_ATTACK_TIME: u32 = 0;
const DUCKER_RELEASE_TIME: u32 = 0;
const DUCKER_HOLD_TIME: u32 = 0;

/// (enable): accepted; there is no voice chat, so nothing is ever ducked.
pub fn x_audio_enable_ducker(_: &Runtime, c: &mut Context) {
    ret(c, STATUS_SUCCESS);
}

/// Writes one ducker setting to the out-parameter in r3.
fn ducker_setting(rt: &Runtime, c: &mut Context, value: u32) {
    let out = arg(rt, c, 0);
    if out == 0 {
        return ret(c, E_INVALIDARG);
    }
    rt.mem.write_u32(out, value);
    ret(c, STATUS_SUCCESS);
}

/// (level out): the fixed default.
pub fn x_audio_get_ducker_level(rt: &Runtime, c: &mut Context) {
    ducker_setting(rt, c, DUCKER_LEVEL);
}
/// (threshold out): the fixed default.
pub fn x_audio_get_ducker_threshold(rt: &Runtime, c: &mut Context) {
    ducker_setting(rt, c, DUCKER_THRESHOLD);
}
/// (time out): the fixed default.
pub fn x_audio_get_ducker_attack_time(rt: &Runtime, c: &mut Context) {
    ducker_setting(rt, c, DUCKER_ATTACK_TIME);
}
/// (time out): the fixed default.
pub fn x_audio_get_ducker_release_time(rt: &Runtime, c: &mut Context) {
    ducker_setting(rt, c, DUCKER_RELEASE_TIME);
}
/// (time out): the fixed default.
pub fn x_audio_get_ducker_hold_time(rt: &Runtime, c: &mut Context) {
    ducker_setting(rt, c, DUCKER_HOLD_TIME);
}

// ---- audio decoder contexts ------------------------------------------------

/// Decoder contexts: 64-byte records in physical memory that the title
/// fills (input buffers, output ring) and the decoder hardware drains.
const CONTEXTS: u32 = 320;
/// Bytes of one context.
const CONTEXT_BYTES: u32 = 64;
/// The decoder's register block: plain memory, but for the stores below.
pub const REGISTERS: u32 = 0x7FEA_0000;
pub const REGISTER_BYTES: u32 = 0x1_0000;
/// Register offsets the title uses (names as in Xenia's register table,
/// facts only): the physical address of context 0, which the title reads
/// once to number its contexts; then kick (decode one pass of a context),
/// lock (the title is about to copy it; counted only) and clear (reset its
/// decoder state), each a run of words with one bit per context, 32 to a
/// word, written with byte-reversed stores.
const CONTEXT_ARRAY: u32 = 0x1800;
const KICK: u32 = 0x1940;
const LOCK: u32 = 0x1A40;
const CLEAR: u32 = 0x1A80;
const MASK_WORDS: u32 = CONTEXTS.div_ceil(32);

/// The decoder contexts handed out. The title copies a context into a
/// shadow (after a lock store, or with none when it only reads it), may
/// keep the copy for many callbacks while it edits it, writes it back and
/// kicks the context when it wants more decoded. The hardware then decodes
/// one pass (a few subframes,
/// [`xenon_audio::xma::Context::subframes_per_pass`]) and waits for the
/// next kick. So the host decodes the pass at the kick store itself, inside
/// the title's own lock on the voice: a copy taken at any other time is
/// never stale, and a write-back never undoes a decode.
struct Contexts {
    base: u32,
    used: Vec<bool>,
}

/// Kick and lock stores seen, for the once-a-second line.
static KICKS: AtomicU64 = AtomicU64::new(0);
static LOCKS: AtomicU64 = AtomicU64::new(0);

/// (kicks, locks) the title has written since the start.
pub fn register_counts() -> (u64, u64) {
    (KICKS.load(Ordering::Relaxed), LOCKS.load(Ordering::Relaxed))
}

static XMA: Mutex<Option<Contexts>> = Mutex::new(None);

impl Contexts {
    fn new(rt: &Runtime) -> Self {
        Self {
            base: super::memory::physical(rt, CONTEXTS * CONTEXT_BYTES, 256),
            used: vec![false; CONTEXTS as usize],
        }
    }

    fn index(&self, ctx: u32) -> Option<usize> {
        let i = ctx.checked_sub(self.base)? / CONTEXT_BYTES;
        (i < CONTEXTS).then_some(i as usize)
    }

    /// A store of `v` at register offset `off`: the contexts handed out
    /// that it kicks, and those it clears.
    fn write(&self, off: u32, v: u32) -> (Vec<u32>, Vec<u32>) {
        let (mut kicked, mut cleared) = (vec![], vec![]);
        let Some((reg, word)) = [KICK, LOCK, CLEAR].into_iter().find_map(|r| {
            (r..r + 4 * MASK_WORDS)
                .contains(&off)
                .then(|| (r, (off - r) / 4))
        }) else {
            return (kicked, cleared);
        };
        let ctxs = (0..32)
            .filter(|b| v >> b & 1 != 0)
            .map(|b| (word * 32 + b) as usize)
            .filter(|&i| i < self.used.len() && self.used[i])
            .map(|i| self.base + CONTEXT_BYTES * i as u32);
        match reg {
            KICK => kicked.extend(ctxs.inspect(|_| {
                KICKS.fetch_add(1, Ordering::Relaxed);
            })),
            LOCK => {
                LOCKS.fetch_add(ctxs.count() as u64, Ordering::Relaxed);
            }
            _ => cleared.extend(ctxs),
        }
        (kicked, cleared)
    }
}

/// Sets up the decoder contexts and their registers: the title reads where
/// context 0 sits from the register block (byte-reversed) and numbers its
/// contexts from it; its kick, lock and clear stores reach
/// [`register_write`].
pub fn install(rt: &mut Runtime) {
    let x = Contexts::new(rt);
    rt.mem.write_u32(
        REGISTERS + CONTEXT_ARRAY,
        super::memory::physical_address(x.base).swap_bytes(),
    );
    *XMA.lock().unwrap() = Some(x);
    rt.mmio_range = (REGISTERS, REGISTERS + REGISTER_BYTES - 1);
    rt.mmio_write = Some(register_write);
}

/// A byte-reversed store into the decoder's registers: a clear forgets a
/// context's decoder state, a kick decodes one pass of it now, on the
/// thread that kicks (see [`Contexts`]).
fn register_write(rt: &Runtime, addr: u32, v: u32) {
    let (kicked, cleared) = XMA
        .lock()
        .unwrap()
        .as_ref()
        .map_or_else(Default::default, |x| x.write(addr - REGISTERS, v));
    for c in cleared {
        super::sound::forget(c);
    }
    for c in kicked {
        drain(rt, c);
    }
}

/// Context words (each a big-endian word; bit numbers from the low end):
/// word 0: input buffer 0 valid (bit 20) and 1 valid (21), output block
/// count (22..27) and write offset (27..32); word 1: output valid (31);
/// word 2: input read offset (0..26); word 4: current input buffer (31);
/// word 7: output buffer; word 9: output read offset (0..5).
///
/// With FFmpeg loaded, [`super::sound::decode`] does the pass. Without it
/// each pass consumes the current input buffer at once and fills the
/// output ring with silence, so streams move on as if played.
fn drain(rt: &Runtime, ctx: u32) {
    let w0 = rt.mem.read_u32(ctx);
    let w1 = rt.mem.read_u32(ctx + 4);
    if std::env::var_os("XENON_TRACE_XMA").is_some() {
        static LAST: Mutex<Vec<(u32, [u32; 10])>> = Mutex::new(Vec::new());
        let words: [u32; 10] = std::array::from_fn(|i| rt.mem.read_u32(ctx + 4 * i as u32));
        let mut l = LAST.lock().unwrap();
        let prev = l.iter_mut().find(|x| x.0 == ctx);
        let changed = prev.as_ref().map_or(true, |p| p.1 != words);
        if changed {
            crate::log(&format!(
                "[xma] {ctx:#x}: {}",
                words
                    .iter()
                    .map(|w| format!("{w:08x}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
            match prev {
                Some(p) => p.1 = words,
                None => l.push((ctx, words)),
            }
        }
    }
    if w1 >> 31 == 0 || super::sound::decode(rt, ctx) {
        return;
    }
    let mut w0n = w0;
    let w4 = rt.mem.read_u32(ctx + 16);
    let cur = w4 >> 31;
    let consumed = w0 >> (20 + cur) & 1 != 0;
    if consumed {
        w0n &= !(1 << (20 + cur));
        rt.mem.write_u32(ctx + 16, w4 ^ 1 << 31);
        rt.mem
            .write_u32(ctx + 8, rt.mem.read_u32(ctx + 8) & !0x03FF_FFFF);
    }
    // Output only comes from input: with no input left the stream ends,
    // and the title sees its output ring stop filling.
    let blocks = w0 >> 22 & 31;
    if consumed && blocks > 0 {
        let read = rt.mem.read_u32(ctx + 36) & 31;
        let full = (read + blocks - 1) % blocks;
        let out = super::gpu::gpu_to_cpu(rt.mem.read_u32(ctx + 28));
        let mut wr = w0 >> 27 & 31;
        while wr != full {
            fill(rt, out + 256 * wr, 256, 0);
            wr = (wr + 1) % blocks;
        }
        w0n = (w0n & !(31 << 27)) | wr << 27;
    }
    if w0n != w0 {
        rt.mem.write_u32(ctx, w0n);
    }
}

/// (context out): a free context, zeroed.
pub fn xma_create_context(rt: &Runtime, c: &mut Context) {
    let out = arg(rt, c, 0);
    let mut x = XMA.lock().unwrap();
    let x = x.get_or_insert_with(|| Contexts::new(rt));
    let Some(i) = x.used.iter().position(|u| !u) else {
        return ret(c, STATUS_NO_MEMORY);
    };
    x.used[i] = true;
    let a = x.base + CONTEXT_BYTES * i as u32;
    fill(rt, a, CONTEXT_BYTES, 0);
    super::sound::forget(a);
    rt.mem.write_u32(out, a);
    ret(c, STATUS_SUCCESS);
}

pub fn xma_release_context(rt: &Runtime, c: &mut Context) {
    let a = arg(rt, c, 0);
    if let Some(x) = XMA.lock().unwrap().as_mut() {
        if let Some(i) = x.index(a) {
            x.used[i] = false;
            super::sound::forget(a);
        }
    }
    ret(c, STATUS_SUCCESS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kicks_and_clears_name_contexts_handed_out() {
        let mut x = Contexts {
            base: 0xA010_0000,
            used: vec![true; CONTEXTS as usize],
        };
        let ctx = |i: u32| 0xA010_0000 + CONTEXT_BYTES * i;
        // Word 1 holds contexts 32..63.
        assert_eq!(
            x.write(KICK + 4, 1 << 1 | 1 << 2),
            (vec![ctx(33), ctx(34)], vec![])
        );
        assert_eq!(
            x.write(CLEAR + 4 * 9, 1 << 31 | 1 << 2),
            (vec![], vec![ctx(290), ctx(319)])
        );
        // A lock only counts; past the last word and other registers do nothing.
        assert_eq!(x.write(LOCK, 1), (vec![], vec![]));
        assert_eq!(x.write(KICK + 4 * MASK_WORDS, 1), (vec![], vec![]));
        assert_eq!(x.write(KICK - 4, u32::MAX), (vec![], vec![]));
        // A context not handed out is not decoded.
        x.used[33] = false;
        assert_eq!(x.write(KICK + 4, 1 << 1), (vec![], vec![]));
        assert_eq!(
            (x.index(ctx(319)), x.index(ctx(CONTEXTS))),
            (Some(319), None)
        );
    }
}
