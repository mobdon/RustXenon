//! Audio calls: render clients are asked for frames at the console's rate,
//! paced by a host timer and never by the output device. Decoding, mixing,
//! the .wav and live playback are in [`super::sound`].

use super::*;

/// (callback record, driver out). The record holds the callback and its
/// argument. The callback asks the title for the next 256-sample frame;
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
        let ticks = !TICKING.swap(true, Ordering::Relaxed);
        let rt = crate::runtime();
        std::thread::Builder::new()
            .name(format!("audio-{n}"))
            .spawn(move || {
                let (base, _) = super::threads::new_context(&rt, 64 << 10);
                let period = std::time::Duration::from_nanos(5_333_333);
                let mut next = std::time::Instant::now();
                loop {
                    next += period;
                    std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
                    let mut c = base.clone();
                    c.r[3] = user as u64;
                    {
                        let _apu = APU.lock().unwrap();
                        rt.call(&mut c, f);
                    }
                    // The title kicks the contexts it wants decoded during
                    // the callback: decode them now, not on the next poll.
                    let (kicked, wake) = &DECODE_NOW;
                    *kicked.lock().unwrap() = true;
                    wake.notify_one();
                    if ticks {
                        super::sound::tick();
                    }
                }
            })
            .expect("cannot start a host thread");
    }
    ret(c, STATUS_SUCCESS);
}

static CLIENTS: AtomicU32 = AtomicU32::new(0);
static TICKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Held while a render client's callback runs and while one decoder context
/// is drained. While the callback runs (itself, or a guest thread it waits
/// for) the title locks the contexts it updates (see [`Contexts`]), copies
/// each out, edits the copy and writes all of it back. A decoder round in
/// between would be undone by that write-back (the old read offset comes
/// back and the same sound is decoded twice), so decoding waits for the
/// callback.
static APU: Mutex<()> = Mutex::new(());

/// Set after each render callback: the decoder thread runs a round at once.
static DECODE_NOW: (Mutex<bool>, std::sync::Condvar) =
    (Mutex::new(false), std::sync::Condvar::new());
/// A decoder round runs at least this often, callbacks or not.
const DECODE_POLL: std::time::Duration = std::time::Duration::from_millis(5);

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

// ---- audio decoder contexts ------------------------------------------------

/// Decoder contexts: 64-byte records in physical memory that the title
/// fills (input buffers, output ring) and the decoder hardware drains.
const CONTEXTS: u32 = 320;
/// Bytes of one context.
const CONTEXT_BYTES: u32 = 64;
/// The decoder's register block, plain memory but for the stores below.
pub const REGISTERS: u32 = 0x7FEA_0000;
const REGISTERS_END: u32 = REGISTERS + 0xFFFF;
/// Register offsets the title uses (names as in Xenia's register table,
/// facts only): the physical address of context 0, which the title reads
/// once to number its contexts; then kick (decode one pass of the context),
/// lock (the title is editing it; the decoder keeps off) and clear (reset
/// its decoder state), each a run of words with one bit per context, 32 to
/// a word, written with byte-reversed stores.
const CONTEXT_ARRAY: u32 = 0x1800;
const KICK: u32 = 0x1940;
const LOCK: u32 = 0x1A40;
const CLEAR: u32 = 0x1A80;
const MASK_WORDS: u32 = CONTEXTS.div_ceil(32);

/// The decoder contexts: where they sit, which are handed out, which the
/// title has locked and which it has kicked. A title locks a context and
/// may hold it for many callbacks, editing a copy, and kicks it once it
/// wants more decoded. The hardware decodes a kicked context for one pass
/// (a few subframes, [`xenon_audio::xma::Context::subframes_per_pass`]) and
/// waits for the next kick; nothing decodes a locked context, and a
/// write-back of the copy would undo anything that did.
struct Contexts {
    base: u32,
    used: Vec<bool>,
    locked: Vec<bool>,
    kicked: Vec<bool>,
    decoding: bool,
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
            locked: vec![false; CONTEXTS as usize],
            kicked: vec![false; CONTEXTS as usize],
            decoding: false,
        }
    }

    fn index(&self, ctx: u32) -> Option<usize> {
        let i = ctx.checked_sub(self.base)? / CONTEXT_BYTES;
        (i < CONTEXTS).then_some(i as usize)
    }

    /// Whether the decoder may work on the context at `ctx` now.
    fn runnable(&self, ctx: u32) -> bool {
        self.index(ctx)
            .is_some_and(|i| self.used[i] && self.kicked[i] && !self.locked[i])
    }

    /// The decoder made its pass over `ctx`: it waits for the next kick.
    fn passed(&mut self, ctx: u32) {
        if let Some(i) = self.index(ctx) {
            self.kicked[i] = false;
        }
    }

    /// Contexts handed out, kicked and not locked.
    fn all_runnable(&self) -> Vec<u32> {
        (0..CONTEXTS)
            .map(|i| self.base + CONTEXT_BYTES * i)
            .filter(|&c| self.runnable(c))
            .collect()
    }

    /// A store of `v` at register offset `off`; returns the contexts it
    /// clears.
    fn write(&mut self, off: u32, v: u32) -> Vec<u32> {
        let mut cleared = vec![];
        let Some((reg, word)) = [KICK, LOCK, CLEAR].into_iter().find_map(|r| {
            (r..r + 4 * MASK_WORDS)
                .contains(&off)
                .then(|| (r, (off - r) / 4))
        }) else {
            return cleared;
        };
        for bit in (0..32).filter(|b| v >> b & 1 != 0) {
            let i = (word * 32 + bit) as usize;
            if i >= CONTEXTS as usize {
                break;
            }
            match reg {
                KICK => {
                    (self.kicked[i], self.locked[i]) = (true, false);
                    KICKS.fetch_add(1, Ordering::Relaxed);
                }
                LOCK => {
                    self.locked[i] = true;
                    LOCKS.fetch_add(1, Ordering::Relaxed);
                }
                _ => {
                    self.kicked[i] = false;
                    cleared.push(self.base + CONTEXT_BYTES * i as u32);
                }
            }
        }
        cleared
    }
}

/// Sets up the decoder contexts and their registers: the title reads where
/// context 0 sits from the register block (byte-reversed) and numbers its
/// contexts from it; its kick, lock and clear stores reach
/// [`register_write`].
pub fn install(rt: &mut Runtime) {
    let x = Contexts::new(rt);
    let phys = x.base & 0x1FFF_FFFF; // as MmGetPhysicalAddress gives it
    rt.mem
        .write_u32(REGISTERS + CONTEXT_ARRAY, phys.swap_bytes());
    *XMA.lock().unwrap() = Some(x);
    rt.mmio_range = (REGISTERS, REGISTERS_END);
    rt.mmio_write = Some(register_write);
}

/// A byte-reversed store into the decoder's registers (see [`Contexts`]).
fn register_write(_: &Runtime, addr: u32, v: u32) {
    let cleared = XMA
        .lock()
        .unwrap()
        .as_mut()
        .map_or(vec![], |x| x.write(addr - REGISTERS, v));
    for c in cleared {
        super::sound::forget(c);
    }
}

/// Context words (each a big-endian word; bit numbers from the low end):
/// word 0: input buffer 0 valid (bit 20) and 1 valid (21), output block
/// count (22..27) and write offset (27..32); word 1: output valid (31);
/// word 2: input read offset (0..26); word 4: current input buffer (31);
/// word 7: output buffer; word 9: output read offset (0..5).
///
/// With FFmpeg loaded, [`super::sound::decode`] does the round. Without it
/// each round consumes the current input buffer at once and fills the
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

fn start_decoder(rt: std::sync::Arc<Runtime>) {
    std::thread::Builder::new()
        .name("audio-decoder".into())
        .spawn(move || loop {
            let ready = XMA
                .lock()
                .unwrap()
                .as_ref()
                .map_or(vec![], Contexts::all_runnable);
            for c in ready {
                let _apu = APU.lock().unwrap();
                // The callback just waited for may have locked it.
                if XMA.lock().unwrap().as_ref().is_some_and(|x| x.runnable(c)) {
                    drain(&rt, c);
                    if let Some(x) = XMA.lock().unwrap().as_mut() {
                        x.passed(c);
                    }
                }
            }
            let (kicked, wake) = &DECODE_NOW;
            let k = kicked.lock().unwrap();
            let (mut k, _) = wake.wait_timeout_while(k, DECODE_POLL, |k| !*k).unwrap();
            *k = false;
        })
        .expect("cannot start a host thread");
}

/// (context out): a free context, zeroed.
pub fn xma_create_context(rt: &Runtime, c: &mut Context) {
    let out = arg(rt, c, 0);
    let mut x = XMA.lock().unwrap();
    let x = x.get_or_insert_with(|| Contexts::new(rt));
    if !x.decoding {
        x.decoding = true;
        start_decoder(crate::runtime());
    }
    let Some(i) = x.used.iter().position(|u| !u) else {
        return ret(c, STATUS_NO_MEMORY);
    };
    (x.used[i], x.locked[i], x.kicked[i]) = (true, false, false);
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
            (x.used[i], x.locked[i], x.kicked[i]) = (false, false, false);
            super::sound::forget(a);
        }
    }
    ret(c, STATUS_SUCCESS);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contexts() -> Contexts {
        Contexts {
            base: 0xA010_0000,
            used: vec![true; CONTEXTS as usize],
            locked: vec![false; CONTEXTS as usize],
            kicked: vec![true; CONTEXTS as usize],
            decoding: false,
        }
    }

    #[test]
    fn lock_keeps_the_decoder_off_until_a_kick() {
        let mut x = contexts();
        let base = x.base;
        let ctx = |i: u32| base + CONTEXT_BYTES * i;
        let (c33, c34) = (ctx(33), ctx(34));
        // Word 1 holds contexts 32..63; contexts 33 and 34 are locked.
        assert!(x.write(LOCK + 4, 1 << 1 | 1 << 2).is_empty());
        assert!(!x.runnable(c33) && !x.runnable(c34) && x.runnable(ctx(32)));
        assert_eq!(x.all_runnable().len(), CONTEXTS as usize - 2);
        x.write(KICK + 4, 1 << 1);
        assert!(x.runnable(c33) && !x.runnable(c34));
        // One pass per kick.
        x.passed(c33);
        assert!(!x.runnable(c33));
        x.write(KICK + 4, 1 << 1);
        assert!(x.runnable(c33));
        // Clear names the contexts to reset.
        assert_eq!(
            x.write(CLEAR + 4 * 9, 1 << 31 | 1 << 2),
            [ctx(290), ctx(319)]
        );
        // Past the last word, and other registers, do nothing.
        assert!(x.write(CLEAR + 4 * MASK_WORDS, 1).is_empty());
        assert!(x.write(LOCK - 4, u32::MAX).is_empty());
        assert!(x.runnable(ctx(31)));
        x.used[0] = false;
        assert!(!x.runnable(ctx(0)) && !x.runnable(ctx(CONTEXTS)));
    }
}
