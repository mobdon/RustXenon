//! Sound out of the host. Decoder contexts are decoded through an LGPL
//! FFmpeg loaded at run time (silence when none is found), and the frames
//! render clients submit are mixed to stereo, written to `--audio-wav` and
//! played on the default output device (with `--window` or `--sound`).
//! Pure parts live in `xenon-audio`.

use super::*;
use std::io::BufWriter;
use xenon_audio::ffmpeg::{Decoder, Ffmpeg};
use xenon_audio::speaker::Speaker;
use xenon_audio::wav::WavWriter;
use xenon_audio::xma;
use xenon_audio::{Mixer, Sink, GUEST_FRAME_BYTES, SAMPLE_RATE};

fn ffmpeg() -> Option<&'static Ffmpeg> {
    static FF: OnceLock<Option<Ffmpeg>> = OnceLock::new();
    FF.get_or_init(|| match Ffmpeg::load() {
        Ok(f) => {
            let v = f.version();
            // Contexts decode through its WMA Pro decoder, which a build
            // with only the XMA decoders lacks.
            if let Err(e) = Decoder::xma_frames(&f, SAMPLE_RATE, 1) {
                crate::log(&format!(
                    "audio: FFmpeg avcodec {}.{}.{}: {e} (build one with \
                     tools/ffmpeg-lgpl/build.sh); decoder contexts play silence",
                    v.0, v.1, v.2
                ));
                return None;
            }
            crate::log(&format!(
                "audio: FFmpeg avcodec {}.{}.{} ({}) decodes XMA",
                v.0,
                v.1,
                v.2,
                f.license()
            ));
            Some(f)
        }
        Err(e) => {
            crate::log(&format!("audio: {e}; decoder contexts play silence"));
            None
        }
    })
    .as_ref()
}

/// Most frames one round decodes for a context, so a loop that keeps no
/// samples cannot hold the round for ever.
const ROUND_FRAMES: usize = 64;

/// One context's decoder, where it reads, and what it decoded but could not
/// write yet.
#[derive(Default)]
struct Ctx {
    dec: Option<Decoder<'static>>,
    format: (u32, u16),
    stream: xma::Stream,
    cursor: xma::Cursor,
    /// Sequence number of the next packet fed to `dec`.
    seq: u8,
    /// The current buffer, read offset and output write offset this module
    /// last wrote; other values mean the title moved them (a new sound, a
    /// seek, or a reset output ring).
    expect: Option<(u32, u32, u32)>,
}

impl Ctx {
    /// Decodes one frame into 512 samples per channel, interleaved. A new
    /// decoder is first fed a silent frame: FFmpeg drops the output of the
    /// first frame it decodes, and after a clear the console's decoder
    /// overlaps the first frame with silence. Trim counts in the frame are
    /// cleared ([`xma::clear_trims`]); a frame FFmpeg still cuts short or
    /// cannot decode is padded with silence at its start, so later frames
    /// keep their place.
    fn frame(&mut self, ff: &'static Ffmpeg, a: u32, mut frame: xma::Bits) -> Vec<f32> {
        let (rate, channels) = self.format;
        if xma::clear_trims(&mut frame, channels) && TRIMMED.fetch_add(1, Ordering::Relaxed) == 0 {
            crate::log("audio: XMA frames carry trim counts; they are ignored, as on the console");
        }
        if self.dec.is_none() {
            self.dec = Decoder::xma_frames(ff, rate, channels)
                .map_err(|e| error(a, &e))
                .ok();
            self.feed(a, &xma::silent_frame(channels));
        }
        let o = self.feed(a, &frame);
        let want = xma::FRAME_SAMPLES * channels as usize;
        let mut padded = vec![0.0; want.saturating_sub(o.len())];
        padded.extend_from_slice(&o[..o.len().min(want)]);
        padded
    }

    fn feed(&mut self, a: u32, frame: &xma::Bits) -> Vec<f32> {
        let mut o = Vec::new();
        let Some(d) = self.dec.as_mut() else {
            return o;
        };
        let Some(p) = xma::frame_packet(frame, self.seq) else {
            error(
                a,
                &format!("a frame of {} bits does not fit a packet", frame.len()),
            );
            return o;
        };
        self.seq = self.seq.wrapping_add(1);
        if let Err(e) = d.decode(&p, &mut o) {
            // FFmpeg can keep a frame it rejected and hand it out with the
            // next one; a new decoder keeps frames and output in step.
            error(a, &e);
            self.dec = None;
        }
        DECODED.fetch_add(o.len() as u64, Ordering::Relaxed);
        o
    }
}

static CTXS: Mutex<Option<HashMap<u32, Ctx>>> = Mutex::new(None);
static ERRORS: AtomicU32 = AtomicU32::new(0);
static DECODED: AtomicU64 = AtomicU64::new(0);
/// Frames whose trim counts were cleared.
static TRIMMED: AtomicU64 = AtomicU64::new(0);
/// Times the title moved a context's read position (or reset it).
static RESTARTS: AtomicU64 = AtomicU64::new(0);

/// Forgets a context's decoder (created or released).
pub fn forget(ctx: u32) {
    if let Some(m) = CTXS.lock().unwrap().as_mut() {
        m.remove(&ctx);
    }
}

/// Logs the first few decoder errors.
fn error(ctx: u32, e: &dyn std::fmt::Display) {
    if ERRORS.fetch_add(1, Ordering::Relaxed) < 5 {
        crate::log(&format!("audio: context {ctx:#x}: {e}"));
    }
}

/// One decoder round for the context at `a`: decodes its input frame by
/// frame, as the hardware plays it (loops, start and loop skips), and fills
/// its output ring as far as the title has read it. Returns false when no
/// FFmpeg is loaded (the caller writes silence instead).
pub fn decode(rt: &Runtime, a: u32) -> bool {
    let Some(ff) = ffmpeg() else {
        return false;
    };
    let c = xma::Context(std::array::from_fn(|i| rt.mem.read_u32(a + 4 * i as u32)));
    let mut all = CTXS.lock().unwrap();
    let s = all.get_or_insert_with(HashMap::new).entry(a).or_default();
    let format = (c.rate(), c.channels());
    if s.format != format {
        *s = Ctx {
            format,
            ..Ctx::default()
        };
    }
    let mut skip_used = false;
    if s.expect != Some((c.current(), c.read_offset(), c.write_offset())) {
        RESTARTS.fetch_add(1, Ordering::Relaxed);
        // The console's decoder keeps its state across a new start; what it
        // decoded for the old position is not written.
        s.cursor = xma::Cursor::new(c.current(), c.read_offset(), c.start_skip());
        s.stream = xma::Stream::default();
        skip_used = c.start_skip() != 0;
    }
    let blocks = c.blocks();
    // One pass writes a few subframes, a block each per channel; the rest
    // waits for the next kick, so decoding keeps just ahead of the title.
    let pass = c.subframes_per_pass().max(1) * c.channels() as u32;
    let (mut space, mut wr) = (c.out_space().min(pass), c.write_offset());
    let out = super::gpu::gpu_to_cpu(c.output_ptr());
    let mut loops = c.loop_count();
    let packet = |buf: u32, i: u32| {
        let mut p = [0u8; xma::PACKET_BYTES];
        let at = super::gpu::gpu_to_cpu(c.input_ptr(buf)) + i * xma::PACKET_BYTES as u32;
        rt.mem.read_bytes(at, &mut p);
        p
    };
    let ch = format.1 as usize;
    for frames in 0..=ROUND_FRAMES {
        while space > 0 {
            let Some(b) = s.stream.block() else {
                break;
            };
            rt.mem.write_bytes(out + xma::BLOCK_BYTES as u32 * wr, &b);
            wr = (wr + 1) % blocks;
            space -= 1;
        }
        if space == 0 || frames == ROUND_FRAMES {
            break;
        }
        let next = s.cursor.next(&c, &mut loops, packet);
        s.stream.mark(s.cursor.ended);
        let Some(n) = next else {
            break;
        };
        let pcm = s.frame(ff, a, n.frame);
        s.stream.push(&pcm[n.keep.start * ch..n.keep.end * ch]);
    }
    // A buffer's valid bit clears once all its output is in the ring.
    let done = s.stream.taken_buffers();
    s.cursor.release(done);
    // Write back only the fields this round changed: the title sets the
    // other buffer's valid bit and pointer while the decoder runs.
    let (cur, off) = (s.cursor.buf, s.cursor.off);
    s.expect = Some((cur, off, wr));
    if off != c.read_offset() {
        let w2 = rt.mem.read_u32(a + 8);
        rt.mem.write_u32(a + 8, w2 & !xma::OFFSET_MASK | off);
    }
    if cur != c.current() {
        let w4 = rt.mem.read_u32(a + 16);
        rt.mem.write_u32(a + 16, w4 & !(1 << 31) | cur << 31);
    }
    if skip_used {
        let w1 = rt.mem.read_u32(a + 4);
        rt.mem.write_u32(a + 4, w1 & !xma::START_SKIP_MASK);
    }
    if done != 0 || wr != c.write_offset() || loops != c.loop_count() {
        let w0 = rt.mem.read_u32(a);
        let kept = w0 & !(done << 20) & !(31 << 27) & !xma::LOOP_COUNT_MASK;
        rt.mem
            .write_u32(a, kept | wr << 27 | loops << xma::LOOP_COUNT_SHIFT);
    }
    true
}

#[derive(Default)]
struct Out {
    mixer: Mixer,
    /// Mixer source of each render client, by driver handle.
    sources: HashMap<u32, usize>,
    wav: Option<WavWriter<BufWriter<std::fs::File>>>,
    /// Never blocks the tick: it only copies into the device's ring.
    speaker: Option<Speaker>,
    frames: u64,
}

static OUT: Mutex<Option<Out>> = Mutex::new(None);

/// Starts writing the mix to `path` (`--audio-wav`).
pub fn start_wav(path: &std::path::Path) -> std::io::Result<()> {
    let wav = WavWriter::create(path, SAMPLE_RATE, 2)?;
    OUT.lock().unwrap().get_or_insert_with(Out::default).wav = Some(wav);
    Ok(())
}

/// Starts playing the mix on the default output device. Without one, or
/// once it is lost, the speaker thread keeps trying the default device and
/// [`tick`] logs each change; only a platform without live sound gives up.
pub fn start_speaker() {
    match Speaker::open() {
        Ok(s) => OUT.lock().unwrap().get_or_insert_with(Out::default).speaker = Some(s),
        Err(e) => crate::log(&format!("audio: no speaker ({e}); sound is not played")),
    }
}

/// Stops playing on the speaker (the run has stopped). try_lock: this
/// runs in the panic hook, maybe on a thread that holds the lock.
pub fn silence() {
    if let Ok(mut o) = OUT.try_lock() {
        if let Some(o) = o.as_mut() {
            o.speaker = None;
        }
    }
}

/// (driver, samples): one 5.1 frame of 256 big-endian floats per channel.
pub fn submit(rt: &Runtime, driver: u32, samples: u32) {
    let mut o = OUT.lock().unwrap();
    let Some(o) = o.as_mut() else {
        return;
    };
    if o.sources.is_empty() {
        crate::log(&format!(
            "audio: first frame from {driver:#x} at {samples:#010x}"
        ));
    }
    let mut frame = vec![0u8; GUEST_FRAME_BYTES];
    rt.mem.read_bytes(samples, &mut frame);
    let src = *o
        .sources
        .entry(driver)
        .or_insert_with(|| o.mixer.add_source());
    o.mixer.push_guest_frame(src, &frame);
}

/// One audio tick (5.33 ms): mixes a frame and writes it.
pub fn tick() {
    if let Some(o) = OUT.lock().unwrap().as_mut() {
        o.tick();
    }
}

impl Out {
    /// [`tick`] on the locked output.
    fn tick(&mut self) {
        let mix = self.mixer.mix_frame();
        if let Some(w) = self.wav.as_mut() {
            if let Err(e) = w.write(&mix) {
                crate::log(&format!("audio: wav stopped: {e}"));
                if let Some(w) = self.wav.take() {
                    let _ = w.finish();
                }
            }
        }
        if let Some(s) = self.speaker.as_mut() {
            if let Some(line) = s.poll() {
                crate::log(&format!("audio: {line}"));
            }
            // Never fails: with no device open the mix is dropped.
            let _ = s.write(&mix);
        }
        self.frames += 1;
    }
}

/// Mixes what is still queued, then finishes the .wav so its header holds
/// the right length. It runs in a stop's report, maybe while the stopped
/// thread holds the output (stopped in the mixer or in [`submit`]): then
/// it says so instead of waiting, and the wav stays unfinished.
pub fn finish() {
    let Some(mut out) = lock_briefly(&OUT) else {
        crate::log("audio: output busy, so a wav being written is left unfinished");
        return;
    };
    if let Some(o) = out.as_mut() {
        while o.wav.is_some() && o.mixer.queued_total() > 0 {
            o.tick();
        }
        if let Some(w) = o.wav.take() {
            let secs = o.frames as f64 * 256.0 / SAMPLE_RATE as f64;
            match w.finish() {
                Ok(_) => crate::log(&format!("audio: wrote {secs:.1} s of sound")),
                Err(e) => crate::log(&format!("audio: wav not finished: {e}")),
            }
        }
    }
}

/// Sizes for the once-a-second line: decoded bytes waiting on contexts
/// (cap 64 KB each), mixer samples queued (cap 128 KB a client), seconds
/// written and samples dropped at either cap; with a speaker, the ms of
/// silence it played (underflow) and of sound it dropped (overflow); then
/// the title's decoder kicks and locks, the times it moved a context's
/// read position, and frames FFmpeg rejected, all since the start. A lock
/// that stays taken makes it say which one is busy (see [`lock_briefly`]):
/// busy contexts (a decode round holds them) take the place of their own
/// sizes only, and the drops count the mixer's alone.
pub fn line() -> String {
    let ctxs = lock_briefly(&CTXS).map(|ctxs| {
        ctxs.as_ref().map_or((0, 0, 0), |m| {
            m.values().fold((0, 0, 0), |(n, q, d), c| {
                (n + 1, q + c.stream.queued(), d + c.stream.dropped)
            })
        })
    });
    let Some(out) = lock_briefly(&OUT) else {
        return "audio output busy".into();
    };
    let (mq, md, secs, sp) = out.as_ref().map_or((0, 0, 0, None), |o| {
        (
            o.mixer.queued_total() * 4,
            o.mixer.dropped,
            o.frames * 256 / SAMPLE_RATE as u64,
            o.speaker.as_ref().and_then(Speaker::counts_ms),
        )
    });
    drop(out);
    let sp = sp.map_or(String::new(), |(u, o)| {
        format!(", speaker underflow {u} ms overflow {o} ms")
    });
    let (ctxs, dropped) = match ctxs {
        Some((n, q, d)) => (format!("{n} ctx {} KB", q >> 10), (d + md).to_string()),
        None => ("decoder contexts busy".into(), format!("{md} in the mixer")),
    };
    let (kicks, locks) = super::audio::register_counts();
    format!(
        "audio {ctxs}, decoded {}k samples, mix {} KB, wav {secs} s, dropped {dropped}{sp}, \
         kicks {kicks} locks {locks} restarts {} rejected {}",
        DECODED.load(Ordering::Relaxed) / 1000,
        mq >> 10,
        RESTARTS.load(Ordering::Relaxed),
        ERRORS.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};
    use std::time::Duration;

    /// One test at a time: each holds a lock the others read.
    fn turn() -> MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `f`'s result, run as a stop's report runs it; fails the test if `f`
    /// waits for a held lock instead.
    fn without_waiting<T: Send + 'static>(f: fn() -> T) -> T {
        crate::run_within(Duration::from_secs(10), f)
            .unwrap()
            .expect("waited for a held lock")
    }

    /// With the output lock held (as by a thread stopped in the mixer), the
    /// line says so instead of waiting for it.
    #[test]
    fn line_names_a_held_lock_instead_of_waiting() {
        let _turn = turn();
        let held = super::OUT.lock().unwrap();
        assert_eq!(without_waiting(super::line), "audio output busy");
        drop(held);
        let line = super::line();
        assert!(
            line.starts_with("audio 0 ctx 0 KB, ") && !line.contains("busy"),
            "{line}"
        );
    }

    /// With the decoder contexts held (as through a decode round), the line
    /// says so in their place and keeps the rest.
    #[test]
    fn line_keeps_the_rest_while_the_decoder_contexts_are_busy() {
        let _turn = turn();
        let held = super::CTXS.lock().unwrap();
        let line = without_waiting(super::line);
        drop(held);
        assert!(
            line.starts_with("audio decoder contexts busy, decoded ")
                && line.contains(", dropped 0 in the mixer, kicks "),
            "{line}"
        );
    }

    /// With the output lock held (as by a thread stopped in the mixer),
    /// finishing the wav gives up instead of waiting, so the stop's report
    /// ends on its own.
    #[test]
    fn finish_gives_up_on_a_held_output() {
        let _turn = turn();
        let held = super::OUT.lock().unwrap();
        without_waiting(super::finish);
        drop(held);
        without_waiting(super::finish);
    }
}
