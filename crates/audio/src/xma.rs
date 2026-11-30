//! Facts about the console's compressed audio (XMA2) that the decoder path
//! needs. Layouts follow FFmpeg's `wmaprodec.c`, Xenia's XMA notes and
//! Microsoft's published XMA context layout (format facts only, no code;
//! see CREDITS.md).
//!
//! An XMA2 stream is a run of 2048-byte packets. Each packet starts with a
//! 32-bit big-endian header, then bit-packed frames of 512 samples per
//! channel; a frame may run on into the next packet. The decoder hardware
//! reads a context's input frame by frame ([`Cursor`]): it follows loops,
//! starts at any frame and skips whole 128-sample subframes.

use std::collections::VecDeque;
use std::ops::Range;

/// Bytes in one packet.
pub const PACKET_BYTES: usize = 2048;
/// Bits in one packet.
pub const PACKET_BITS: u32 = PACKET_BYTES as u32 * 8;
/// Bits of a packet's header; its frames follow.
pub const HEADER_BITS: u32 = 32;
/// Samples per channel in one decoded frame.
pub const FRAME_SAMPLES: usize = 512;
/// Samples per channel in one subframe, the unit loops and starts skip by.
pub const SUBFRAME_SAMPLES: usize = 128;
/// Subframes in one frame.
pub const SUBFRAMES: u32 = (FRAME_SAMPLES / SUBFRAME_SAMPLES) as u32;
/// Bits in a frame's length prefix (log2 of the packet size + 4).
pub const FRAME_LEN_BITS: u32 = 15;
/// A frame length of all ones: no further frame starts in the packet.
const NO_MORE_FRAMES: u32 = (1 << FRAME_LEN_BITS) - 1;
/// Bytes in one block of a decoder context's output ring.
pub const BLOCK_BYTES: usize = 256;
/// Decoded bytes a [`Stream`] holds at most while its output ring is full.
pub const STREAM_CAP: usize = 64 << 10;
/// Sample rates a context's 2-bit rate field selects.
pub const RATES: [u32; 4] = [24_000, 32_000, 44_100, 48_000];
/// A loop count that never runs out (the hardware does not count it down).
pub const LOOP_FOREVER: u32 = 255;
/// Word 1 bits 24..26: subframes to skip at the read offset.
pub const START_SKIP_MASK: u32 = 7 << 24;
/// Word 0 bits 12..19: the loop count.
pub const LOOP_COUNT_SHIFT: u32 = 12;
pub const LOOP_COUNT_MASK: u32 = 0xff << LOOP_COUNT_SHIFT;
/// Bit offsets into an input buffer (read offset, loop start and end) fill
/// the low 26 bits of their words.
pub const OFFSET_MASK: u32 = 0x03ff_ffff;
/// Largest skip count a packet header holds.
const MAX_SKIP: u32 = 0xff;
/// Bits of each trim count in a frame header: log2 of twice the frame.
const TRIM_BITS: u32 = (FRAME_SAMPLES * 2).trailing_zeros();
/// The XMA stream's decode flags as FFmpeg's XMA decoders set them: length
/// prefixed frames, at most 4 subframes, range compression.
const DECODE_FLAGS: u16 = 0x10d6;

/// The 32-bit header at the start of every packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketHeader {
    /// Frames that start in this packet, in XMA2 data. Other data keeps
    /// a 4-bit sequence number and 2 unused bits here, so reading frames
    /// goes by their lengths and never by this count.
    pub frame_count: u8,
    /// Bits after the header that finish the previous packet's last frame;
    /// the first frame starting here begins at bit 32 + this.
    pub frame_offset_bits: u16,
    pub metadata: u8,
    /// Packets of other streams to skip before this stream's next packet.
    pub skip_count: u8,
}

impl PacketHeader {
    pub fn parse(packet: &[u8]) -> Option<Self> {
        let w = u32::from_be_bytes(packet.get(..4)?.try_into().ok()?);
        Some(Self {
            frame_count: (w >> 26) as u8,
            frame_offset_bits: ((w >> 11) & 0x7fff) as u16,
            metadata: ((w >> 8) & 7) as u8,
            skip_count: w as u8,
        })
    }

    pub fn to_bytes(self) -> [u8; 4] {
        ((self.frame_count as u32 & 0x3f) << 26
            | (self.frame_offset_bits as u32 & 0x7fff) << 11
            | (self.metadata as u32 & 7) << 8
            | self.skip_count as u32)
            .to_be_bytes()
    }
}

/// The 18-byte extradata FFmpeg's `wmapro` decoder takes for one XMA
/// stream of `channels` (1 or 2): 16 bits per sample, the speaker mask
/// (centre, or front left and right; it gives the channel count) and the
/// XMA decode flags.
pub fn wmapro_extradata(channels: u16) -> [u8; 18] {
    assert!(
        channels == 1 || channels == 2,
        "one XMA stream holds 1 or 2 channels"
    );
    let mask: u32 = if channels == 1 { 0x4 } else { 0x3 };
    let mut e = [0u8; 18];
    e[0..2].copy_from_slice(&16u16.to_le_bytes());
    e[2..6].copy_from_slice(&mask.to_le_bytes());
    e[14..16].copy_from_slice(&DECODE_FLAGS.to_le_bytes());
    e
}

/// The first ten words of a hardware decoder context, as the title writes
/// them (big-endian words; bit numbers from the low end). Word 0: input
/// buffer 0 packet count (0..12), loop count (12..20), buffer 0 valid (20)
/// and 1 valid (21), output block count (22..27), write offset (27..32);
/// word 1: buffer 1 packet count (0..12), loop end subframe (12..14), loop
/// start skip (17..20), start skip (24..27), rate (27..29), stereo (29),
/// output valid (31); word 2: input read offset in bits (0..26); word 3:
/// loop start in bits (0..26); word 4: loop end in bits (0..26), current
/// input buffer (31); words 5 and 6: input buffers, word 7: output ring
/// (physical addresses); word 9: output read offset (0..5). Bit offsets
/// count from the start of the current input buffer, packet headers
/// included, and name the frame that starts there. Layout as in Xenia's
/// XMA notes and Microsoft's SHAPE_XMA_CONTEXT (format facts only).
#[derive(Clone, Copy, Debug)]
pub struct Context(pub [u32; 10]);

impl Context {
    pub fn input_valid(&self, buf: u32) -> bool {
        self.0[0] >> (20 + buf) & 1 != 0
    }
    /// 2048-byte packets in input buffer `buf` (0 or 1).
    pub fn packets(&self, buf: u32) -> u32 {
        self.0[buf as usize & 1] & 0xfff
    }
    pub fn input_ptr(&self, buf: u32) -> u32 {
        self.0[5 + (buf as usize & 1)]
    }
    pub fn current(&self) -> u32 {
        self.0[4] >> 31
    }
    pub fn read_offset(&self) -> u32 {
        self.0[2] & OFFSET_MASK
    }
    /// Passes still to make over the loop: 0 plays on, [`LOOP_FOREVER`]
    /// loops for ever.
    pub fn loop_count(&self) -> u32 {
        (self.0[0] & LOOP_COUNT_MASK) >> LOOP_COUNT_SHIFT
    }
    /// Bit offset of the frame a loop goes back to.
    pub fn loop_start(&self) -> u32 {
        self.0[3] & OFFSET_MASK
    }
    /// Bit offset of the frame a loop ends in.
    pub fn loop_end(&self) -> u32 {
        self.0[4] & OFFSET_MASK
    }
    /// The last subframe (0..=3) of the loop end frame that plays.
    pub fn loop_subframe_end(&self) -> u32 {
        self.0[1] >> 12 & 3
    }
    /// Subframes (0..=4) dropped from the loop start frame after each jump.
    pub fn loop_subframe_skip(&self) -> u32 {
        self.0[1] >> 17 & 7
    }
    /// Subframes of output (128 samples per channel) the decoder writes in
    /// one pass, that is per kick: 1, 2, 4 or 8.
    pub fn subframes_per_pass(&self) -> u32 {
        self.0[1] >> 20 & 0xf
    }
    /// Subframes (0..=4) dropped from the first frame at the read offset.
    pub fn start_skip(&self) -> u32 {
        (self.0[1] & START_SKIP_MASK) >> 24
    }
    pub fn output_valid(&self) -> bool {
        self.0[1] >> 31 != 0
    }
    pub fn output_ptr(&self) -> u32 {
        self.0[7]
    }
    pub fn blocks(&self) -> u32 {
        self.0[0] >> 22 & 31
    }
    pub fn write_offset(&self) -> u32 {
        self.0[0] >> 27 & 31
    }
    pub fn output_read(&self) -> u32 {
        self.0[9] & 31
    }
    pub fn channels(&self) -> u16 {
        1 + (self.0[1] >> 29 & 1) as u16
    }
    pub fn rate(&self) -> u32 {
        RATES[(self.0[1] >> 27 & 3) as usize]
    }
    /// Blocks the decoder may write before it meets the title's read
    /// offset; one block always stays free so a full ring differs from an
    /// empty one.
    pub fn out_space(&self) -> u32 {
        let b = self.blocks();
        if b == 0 {
            return 0;
        }
        (self.output_read() % b + 2 * b - 1 - self.write_offset() % b) % b
    }
}

/// Bits stored most significant first, as XMA packs them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bits {
    bytes: Vec<u8>,
    len: u32,
}

impl Bits {
    /// Appends the low `n` (at most 32) bits of `v`.
    pub fn put(&mut self, v: u32, n: u32) {
        debug_assert!(n <= 32, "{n} bits do not fit a u32");
        for i in (0..n).rev() {
            self.push(v >> i & 1 != 0);
        }
    }

    /// Appends `n` bits of `src` from bit `at`.
    pub fn copy(&mut self, src: &[u8], at: u32, n: u32) {
        for i in 0..n {
            self.push(bit(src, at + i));
        }
    }

    /// Clears `n` bits from bit `at`.
    pub fn clear(&mut self, at: u32, n: u32) {
        for b in at..(at + n).min(self.len) {
            self.bytes[b as usize / 8] &= !(0x80 >> (b % 8));
        }
    }

    fn push(&mut self, b: bool) {
        if self.len % 8 == 0 {
            self.bytes.push(0);
        }
        if b {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    /// Bits stored.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// No bits stored.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bits, padded with zeros to whole bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

fn bit(p: &[u8], at: u32) -> bool {
    p.get(at as usize / 8)
        .is_some_and(|b| b >> (7 - at % 8) & 1 != 0)
}

/// `n` (at most 32) bits of `p` from bit `at`; bits past its end read as 0.
pub fn read_bits(p: &[u8], at: u32, n: u32) -> u32 {
    (0..n).fold(0, |v, i| v << 1 | bit(p, at + i) as u32)
}

/// A frame for 1 or 2 channels whose one subframe sends no coefficients,
/// so it decodes to silence. Bits per FFmpeg's wmaprodec.c with
/// [`DECODE_FLAGS`].
pub fn silent_frame(channels: u16) -> Bits {
    let stereo = channels == 2;
    let len = if stereo { 36 } else { 31 };
    let mut b = Bits::default();
    b.put(len, FRAME_LEN_BITS); // frame length in bits, trailer included
    b.put(1, 1); // every channel uses the same tiling
    b.put(0, 1); // one subframe of full length
    if stereo {
        b.put(0, 1); // no post-processing transform
    }
    b.put(0, 8); // range compression gain
    b.put(0, 1); // no trim
    b.put(0, 1); // no extended subframe header
    b.put(0, 1); // reserved
    if stereo {
        b.put(0b010, 3); // no multichannel transform; the pair untransformed
    }
    b.put(0, channels as u32); // no channel sends coefficients
    b.put(0, 1); // pad up to the length
    b.put(0, 1); // no more frames in this packet
    debug_assert_eq!(b.len, len);
    b
}

/// Zeroes the trim counts in a frame's header and keeps its length. FFmpeg's
/// WMA Pro decoder (from 5.1) shortens a frame's output by them; the
/// console's positions count every frame as 512 samples, and FFmpeg's XMA
/// decoders do not trim frames either. Returns whether a count was not
/// zero. A header it cannot follow is left as it is. Bits per FFmpeg's
/// wmaprodec.c (`decode_frame`, `decode_tilehdr`) with [`DECODE_FLAGS`]: at
/// most 4 subframes, so a subframe length is 1 bit (the whole frame) or 2
/// bits (a half or a quarter).
pub fn clear_trims(frame: &mut Bits, channels: u16) -> bool {
    let mut trims = vec![];
    if trim_counts(frame, channels.clamp(1, 2) as usize, &mut trims) != Some(true) {
        return false;
    }
    for t in trims {
        frame.clear(t, TRIM_BITS);
    }
    true
}

/// Finds the bit of each trim count in `frame`; Some(true) when one is not
/// zero, None when the header does not parse.
fn trim_counts(frame: &Bits, ch: usize, trims: &mut Vec<u32>) -> Option<bool> {
    let mut at = FRAME_LEN_BITS;
    let mut get = |n: u32| -> Option<(u32, u32)> {
        let v = (at + n <= frame.len()).then(|| (read_bits(frame.bytes(), at, n), at));
        at += n;
        v
    };
    let fixed = get(1)?.0 == 1;
    let full = FRAME_SAMPLES as u32;
    let last = (FRAME_SAMPLES - SUBFRAME_SAMPLES) as u32;
    let (mut done, mut min, mut sharing) = ([0u32; 2], 0u32, ch);
    // Each pass reads one subframe: which channels hold it, then its
    // length; a channel holds at most 4.
    for _ in 0..2 * SUBFRAMES {
        if min >= full {
            break;
        }
        let mut holds = [false; 2];
        for c in 0..ch {
            if done[c] == min {
                holds[c] = fixed || sharing == 1 || min == last || get(1)?.0 == 1;
            }
        }
        let len = if min == last {
            SUBFRAME_SAMPLES as u32
        } else if get(1)?.0 == 1 {
            full >> (1 + get(1)?.0)
        } else {
            full
        };
        min += len;
        for c in 0..ch {
            if holds[c] {
                done[c] += len;
            } else if done[c] <= min {
                if done[c] < min {
                    (sharing, min) = (0, done[c]);
                }
                sharing += 1;
            }
        }
        if done[..ch].iter().any(|&d| d > full) {
            return None;
        }
    }
    if min < full {
        return None;
    }
    if ch == 2 && get(1)?.0 == 1 && get(1)?.0 == 1 {
        get(4 * 4)?; // a post-processing matrix, 4 bits an entry
    }
    get(8)?; // range compression gain
    let mut found = false;
    if get(1)?.0 == 1 {
        for _ in 0..2 {
            if get(1)?.0 == 1 {
                let (count, at) = get(TRIM_BITS)?;
                trims.push(at);
                found |= count != 0;
            }
        }
    }
    Some(found)
}

/// One mono XMA2 packet holding one silent frame ([`silent_frame`]). For
/// tests: no XMA encoder exists here.
pub fn silent_packet() -> Vec<u8> {
    let mut b = Bits::default();
    let header = PacketHeader {
        frame_count: 1,
        frame_offset_bits: 0,
        metadata: 0,
        skip_count: 0,
    };
    b.copy(&header.to_bytes(), 0, HEADER_BITS);
    let f = silent_frame(1);
    b.copy(f.bytes(), 0, f.len());
    let mut p = b.bytes;
    p.resize(PACKET_BYTES, 0);
    p
}

/// Bits of a packet header in FFmpeg's plain WMA Pro layout: a 4-bit
/// sequence number, 2 unused bits and the bits that finish a frame from
/// the packet before.
const WMAPRO_HEADER_BITS: u32 = 4 + 2 + FRAME_LEN_BITS;

/// A packet in the plain WMA Pro layout that holds just `frame`, so a
/// decoder can be fed frames in the order they play rather than the order
/// they are stored. `seq` counts the packets fed to one decoder. The
/// frame's last bit ("another frame follows in this packet") is cleared.
/// None for a frame too long for one packet.
pub fn frame_packet(frame: &Bits, seq: u8) -> Option<[u8; PACKET_BYTES]> {
    if frame.is_empty() || frame.len() > PACKET_BITS - WMAPRO_HEADER_BITS {
        return None;
    }
    let mut b = Bits::default();
    b.put(seq as u32 & 15, 4);
    b.put(0, 2 + FRAME_LEN_BITS);
    b.copy(frame.bytes(), 0, frame.len() - 1);
    b.put(0, 1);
    let mut p = [0u8; PACKET_BYTES];
    p[..b.bytes.len()].copy_from_slice(&b.bytes);
    Some(p)
}

/// The packet after `p` that holds this stream's next frames: the skip
/// count passes over packets of other streams in the same buffer.
fn next_packet(p: u32, h: &PacketHeader) -> u32 {
    // shortcut: a skip count of 0xFF is read as "none"; check it against
    // a title whose streams interleave in one buffer.
    p + 1
        + if h.skip_count == 0xff {
            0
        } else {
            h.skip_count as u32
        }
}

/// Adds the bits that open `packet` (its header counts them) to a frame
/// cut at the end of the packet before; the cut may fall inside the
/// frame's length. A count of the packet's whole payload or more says no
/// frame starts in the packet: the frame then ends where its own length
/// says. False when the joined frame is not as long as its own length
/// says: the data does not go on there.
fn finish_frame(frame: &mut Bits, packet: &[u8]) -> bool {
    let Some(h) = PacketHeader::parse(packet) else {
        return false;
    };
    let (have, payload) = (frame.len(), PACKET_BITS - HEADER_BITS);
    let split = FRAME_LEN_BITS.saturating_sub(have);
    let len = read_bits(frame.bytes(), 0, FRAME_LEN_BITS - split) << split
        | read_bits(packet, HEADER_BITS, split);
    let counted = h.frame_offset_bits as u32;
    let rest = if counted >= payload {
        len.saturating_sub(have).min(payload)
    } else {
        counted
    };
    frame.copy(packet, HEADER_BITS, rest);
    len == frame.len() && len > FRAME_LEN_BITS && len != NO_MORE_FRAMES
}

/// What reading one buffer from a position gave.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    /// A whole frame starting at bit `start`; reading goes on at `next`
    /// (a frame start, or the start of a packet: its first frame).
    Frame { frame: Bits, start: u32, next: u32 },
    /// A frame that runs past the buffer's last packet; the rest opens
    /// packet `carry` of the next buffer.
    Part { frame: Bits, carry: u32 },
    /// No frame starts at or after the position; this stream goes on at
    /// packet `carry` of the next buffer.
    End { carry: u32 },
}

/// Reads the first frame that starts at or after bit `off` of a buffer of
/// `packets` packets; `packet` returns one of them by index.
fn read_frame(off: u32, packets: u32, mut packet: impl FnMut(u32) -> [u8; PACKET_BYTES]) -> Read {
    let (mut p, mut from) = (off / PACKET_BITS, off % PACKET_BITS);
    while p < packets {
        let pk = packet(p);
        let h = PacketHeader::parse(&pk).expect("a packet is longer than its header");
        let after = next_packet(p, &h);
        let mut at = HEADER_BITS + h.frame_offset_bits as u32;
        // Not all data keeps a frame count in the header
        // ([`PacketHeader::frame_count`]): frames follow each other until
        // a frame's last bit says no other starts in this packet. What
        // comes after that frame is not always padding.
        while at < PACKET_BITS {
            // A frame's length may itself run into the next packet.
            let len =
                (at + FRAME_LEN_BITS <= PACKET_BITS).then(|| read_bits(&pk, at, FRAME_LEN_BITS));
            if len.is_some_and(|l| l <= FRAME_LEN_BITS || l == NO_MORE_FRAMES) {
                break; // padding, or a broken frame
            }
            let whole = len.filter(|&l| at + l <= PACKET_BITS);
            let more = whole.is_some_and(|l| bit(&pk, at + l - 1) && at + l < PACKET_BITS);
            if at >= from {
                let start = p * PACKET_BITS + at;
                let mut frame = Bits::default();
                if let Some(len) = whole {
                    frame.copy(&pk, at, len);
                    let next = if more {
                        start + len
                    } else {
                        after * PACKET_BITS
                    };
                    return Read::Frame { frame, start, next };
                }
                frame.copy(&pk, at, PACKET_BITS - at);
                if after >= packets {
                    let carry = after - packets;
                    return Read::Part { frame, carry };
                }
                if finish_frame(&mut frame, &packet(after)) {
                    let next = after * PACKET_BITS;
                    return Read::Frame { frame, start, next };
                }
                break; // the next packet does not go on with this frame
            }
            let Some(len) = whole.filter(|_| more) else {
                break;
            };
            at += len;
        }
        (p, from) = (after, 0);
    }
    Read::End { carry: p - packets }
}

/// The next frame to decode and the samples of it to keep.
#[derive(Debug, PartialEq, Eq)]
pub struct Next {
    /// The frame, length prefix included.
    pub frame: Bits,
    /// Samples per channel of the frame's 512 that play.
    pub keep: Range<usize>,
}

/// Where a context's input is read, frame by frame, in the order the
/// hardware plays it: loops taken, start and loop skips applied, and the
/// other buffer read when one runs out.
#[derive(Clone, Debug, Default)]
pub struct Cursor {
    /// The input buffer being read (0 or 1).
    pub buf: u32,
    /// Bit offset in `buf` where reading goes on: a frame start, or a
    /// packet start (its first frame).
    pub off: u32,
    /// Subframes to drop from the next frame.
    skip: u32,
    /// A frame cut by the end of its buffer, waiting for the next one.
    part: Option<Bits>,
    /// Buffers (a bit each) read to their end and not yet released.
    read: u32,
    /// Buffers (a bit each) the last [`Cursor::next`] read to their end.
    pub ended: u32,
}

impl Cursor {
    /// Reading from the title's position: buffer, bit offset, and
    /// subframes to skip in the first frame there.
    pub fn new(buf: u32, off: u32, skip: u32) -> Self {
        Self {
            buf,
            off,
            skip,
            ..Self::default()
        }
    }

    /// Buffers (a bit each) whose valid bits were cleared after they were
    /// read to their end: once the title sets one again it holds new data.
    pub fn release(&mut self, bufs: u32) {
        self.read &= !bufs;
    }

    /// The next frame, or None when no valid input is left. `loops` is the
    /// context's loop count; taking a loop counts it down unless it is
    /// [`LOOP_FOREVER`]. `packet` returns a packet by buffer and index.
    pub fn next(
        &mut self,
        c: &Context,
        loops: &mut u32,
        mut packet: impl FnMut(u32, u32) -> [u8; PACKET_BYTES],
    ) -> Option<Next> {
        self.ended = 0;
        // Each pass reads a frame or moves on to the other buffer; two moves
        // in a row find nothing.
        for _ in 0..2 {
            let readable = |b: u32| c.input_valid(b) && self.read >> b & 1 == 0;
            if !readable(self.buf) {
                if !readable(self.buf ^ 1) {
                    return None;
                }
                // The hardware moves on when only the other buffer holds input.
                (self.buf, self.off, self.skip, self.part) = (self.buf ^ 1, 0, 0, None);
            }
            let (buf, packets) = (self.buf, c.packets(self.buf));
            let got = match self.part.take() {
                Some(mut frame) => {
                    let p = self.off / PACKET_BITS;
                    if p < packets && finish_frame(&mut frame, &packet(buf, p)) {
                        // Started in the other buffer: never a loop end here.
                        let next = p * PACKET_BITS;
                        Read::Frame {
                            frame,
                            start: u32::MAX,
                            next,
                        }
                    } else {
                        read_frame(self.off, packets, |i| packet(buf, i))
                    }
                }
                None => read_frame(self.off, packets, |i| packet(buf, i)),
            };
            match got {
                Read::Frame { frame, start, next } => {
                    let from = self.skip.min(SUBFRAMES) as usize * SUBFRAME_SAMPLES;
                    let mut to = FRAME_SAMPLES;
                    (self.off, self.skip) = (next, 0);
                    if *loops != 0 && start == c.loop_end() {
                        to = (c.loop_subframe_end() + 1) as usize * SUBFRAME_SAMPLES;
                        (self.off, self.skip) = (c.loop_start(), c.loop_subframe_skip());
                        if *loops != LOOP_FOREVER {
                            *loops -= 1;
                        }
                    }
                    return Some(Next {
                        frame,
                        keep: from..to.max(from),
                    });
                }
                Read::Part { frame, carry } => {
                    self.part = Some(frame);
                    self.end_buffer(carry);
                }
                Read::End { carry } => self.end_buffer(carry),
            }
        }
        None
    }

    /// The current buffer is read to its end: go on in the other one, at
    /// packet `carry` (where the last skip count leads).
    fn end_buffer(&mut self, carry: u32) {
        self.read |= 1 << self.buf;
        self.ended |= 1 << self.buf;
        // More than one skip count past the other buffer's start is not
        // data the title continued there.
        let p = if carry <= MAX_SKIP { carry } else { 0 };
        (self.buf, self.off, self.skip) = (self.buf ^ 1, p * PACKET_BITS, 0);
    }
}

/// Decoded output of one context waiting for room in its output ring: 16-bit
/// big-endian PCM, channels interleaved (what the console's decoder writes),
/// and which input buffers have all their output queued before a point.
#[derive(Default)]
pub struct Stream {
    pcm: VecDeque<u8>,
    /// Bytes queued and taken as blocks, since the stream began.
    pushed: u64,
    taken: u64,
    /// Input buffers (a bit each) whose output ends at a byte position.
    marks: VecDeque<(u64, u32)>,
    /// Samples thrown away because [`STREAM_CAP`] was reached.
    pub dropped: u64,
}

impl Stream {
    /// Queues decoded samples (interleaved, -1..=1).
    pub fn push(&mut self, samples: &[f32]) {
        for s in samples {
            if self.pcm.len() >= STREAM_CAP {
                self.dropped += 1;
                continue;
            }
            self.pcm
                .extend(((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_be_bytes());
            self.pushed += 2;
        }
    }

    /// Input buffers (a bit each) were read to their end: all their output
    /// is queued now.
    pub fn mark(&mut self, bufs: u32) {
        if bufs != 0 {
            self.marks.push_back((self.pushed, bufs));
        }
    }

    /// Input buffers (a bit each) whose output has all been taken since the
    /// last call: the hardware clears a buffer's valid bit only then.
    pub fn taken_buffers(&mut self) -> u32 {
        let mut bufs = 0;
        while let Some(&(at, b)) = self.marks.front() {
            if at > self.taken {
                break;
            }
            bufs |= b;
            self.marks.pop_front();
        }
        bufs
    }

    /// The next full output block, if one is decoded.
    pub fn block(&mut self) -> Option<[u8; BLOCK_BYTES]> {
        if self.pcm.len() < BLOCK_BYTES {
            return None;
        }
        let mut b = [0; BLOCK_BYTES];
        b.iter_mut()
            .zip(self.pcm.drain(..BLOCK_BYTES))
            .for_each(|(d, s)| *d = s);
        self.taken += BLOCK_BYTES as u64;
        Some(b)
    }

    /// Decoded bytes waiting.
    pub fn queued(&self) -> usize {
        self.pcm.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet holding frames of the given lengths (each a run of ones
    /// after its length), after `offset_bits` that finish a frame from the
    /// packet before; frames past the end are cut there.
    fn packet(offset_bits: u32, lens: &[u32], skip: u8) -> [u8; PACKET_BYTES] {
        let mut b = Bits::default();
        let header = PacketHeader {
            frame_count: lens.len() as u8,
            frame_offset_bits: offset_bits as u16,
            metadata: 0,
            skip_count: skip,
        };
        b.copy(&header.to_bytes(), 0, HEADER_BITS);
        b.copy(&[0; PACKET_BYTES], 0, offset_bits);
        for &len in lens {
            b.put(len, FRAME_LEN_BITS);
            b.copy(&[0xff; PACKET_BYTES], 0, len - FRAME_LEN_BITS);
        }
        let mut p = [0u8; PACKET_BYTES];
        let n = b.bytes().len().min(PACKET_BYTES);
        p[..n].copy_from_slice(&b.bytes()[..n]);
        p
    }

    /// Packets holding frames of the given lengths back to back, each a run
    /// of ones after its length, cut at packet ends as an encoder does (a
    /// cut may fall inside a frame's length).
    fn stream(lens: &[u32]) -> Vec<[u8; PACKET_BYTES]> {
        let mut all = Bits::default();
        let mut starts = vec![];
        for &len in lens {
            starts.push(all.len());
            all.put(len, FRAME_LEN_BITS);
            all.copy(&[0xff; PACKET_BYTES], 0, len - FRAME_LEN_BITS);
        }
        let payload = PACKET_BITS - HEADER_BITS;
        (0..all.len().div_ceil(payload))
            .map(|i| {
                let (lo, hi) = (i * payload, ((i + 1) * payload).min(all.len()));
                let here = starts.iter().filter(|&&s| (lo..hi).contains(&s));
                let first = here.clone().next().copied().unwrap_or(hi);
                let header = PacketHeader {
                    frame_count: here.count() as u8,
                    frame_offset_bits: (first - lo) as u16,
                    metadata: 0,
                    skip_count: 0,
                };
                let mut b = Bits::default();
                b.copy(&header.to_bytes(), 0, HEADER_BITS);
                b.copy(all.bytes(), lo, hi - lo);
                let mut p = [0u8; PACKET_BYTES];
                p[..b.bytes().len()].copy_from_slice(b.bytes());
                p
            })
            .collect()
    }

    fn frame_len(f: &Bits) -> u32 {
        read_bits(f.bytes(), 0, FRAME_LEN_BITS)
    }

    /// Context words for buffer 0 of `packets` packets, valid, mono.
    fn ctx(packets: u32) -> Context {
        let mut w = [0u32; 10];
        w[0] = packets | 1 << 20 | 8 << 22;
        w[1] = 3 << 27 | 1 << 31;
        Context(w)
    }

    #[test]
    fn cursor_reads_frames_across_packets_and_skips_other_streams() {
        // Packet 0: frames of 100 and 16320 bits; the second runs 68 bits
        // into packet 2, as packet 0 skips packet 1 (another stream's).
        let last = PACKET_BITS - HEADER_BITS - 100;
        let packets = [
            packet(0, &[100, last + 68], 1),
            packet(0, &[999], 0),
            packet(68, &[50], 0),
        ];
        let c = ctx(3);
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let mut loops = 0;
        let mut next = || cur.next(&c, &mut loops, |_, i| packets[i as usize]);
        let lens: Vec<u32> = std::iter::from_fn(|| next().map(|n| frame_len(&n.frame))).collect();
        assert_eq!(lens, [100, last + 68, 50]);
        // The call that found nothing read buffer 0 to its end.
        assert_eq!((cur.buf, cur.ended, cur.read), (1, 1, 1));
        // A frame that fills packet 0 to its last bit: the skip still holds.
        let packets = [
            packet(0, &[PACKET_BITS - HEADER_BITS], 1),
            packets[1],
            packet(0, &[50], 0),
        ];
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let mut next = || cur.next(&c, &mut loops, |_, i| packets[i as usize]);
        let lens: Vec<u32> = std::iter::from_fn(|| next().map(|n| frame_len(&n.frame))).collect();
        assert_eq!(lens, [PACKET_BITS - HEADER_BITS, 50]);
    }

    #[test]
    fn cursor_reads_every_frame_whatever_the_header_counts() {
        // Sequence numbers 0 and 1 where XMA2 counts frames: packet 0 reads
        // as 2 frames and packet 1 as 6, whatever they hold.
        let mut packets = [packet(0, &[100, 200, 300], 0), packet(0, &[400], 0)];
        (packets[0][0], packets[1][0]) = (0x08, 0x18);
        let c = ctx(2);
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let mut next = || cur.next(&c, &mut 0, |_, i| packets[i as usize]);
        let lens: Vec<u32> = std::iter::from_fn(|| next().map(|n| frame_len(&n.frame))).collect();
        assert_eq!(lens, [100, 200, 300, 400]);
        // The second frame's last bit says no other starts in its packet:
        // what follows it there is not a frame, though it reads like one.
        packets[0][(HEADER_BITS as usize + 299) / 8] &= !(0x80 >> ((HEADER_BITS + 299) % 8));
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let mut next = || cur.next(&c, &mut 0, |_, i| packets[i as usize]);
        let lens: Vec<u32> = std::iter::from_fn(|| next().map(|n| frame_len(&n.frame))).collect();
        assert_eq!(lens, [100, 200, 400]);
        // Nor is it one for a read offset past that frame.
        let mut cur = Cursor::new(0, HEADER_BITS + 300, 0);
        let n = cur.next(&c, &mut 0, |_, i| packets[i as usize]).unwrap();
        assert_eq!(frame_len(&n.frame), 400);
    }

    #[test]
    fn cursor_starts_at_a_frame_inside_a_packet_and_skips_subframes() {
        let packets = [packet(0, &[100, 200, 300], 0)];
        let c = ctx(1);
        // The title's read offset names the third frame; skip 2 subframes.
        let mut cur = Cursor::new(0, HEADER_BITS + 300, 2);
        let n = cur.next(&c, &mut 0, |_, i| packets[i as usize]).unwrap();
        assert_eq!((frame_len(&n.frame), n.keep), (300, 256..512));
        assert!(cur.next(&c, &mut 0, |_, i| packets[i as usize]).is_none());
        assert_eq!(cur.ended, 1);
    }

    #[test]
    fn cursor_takes_loops_and_counts_them_down() {
        // Frames at bits 32, 132, 332; loop from the first to the second,
        // ending after its subframe 1, skipping 1 subframe on each return.
        let packets = [packet(0, &[100, 200, 300], 0)];
        let mut w = ctx(1).0;
        w[0] |= 2 << 12;
        w[1] |= 1 << 12 | 1 << 17;
        w[3] = HEADER_BITS;
        w[4] = HEADER_BITS + 100;
        let c = Context(w);
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let mut loops = c.loop_count();
        let mut plays = vec![];
        while let Some(n) = cur.next(&c, &mut loops, |_, i| packets[i as usize]) {
            plays.push((frame_len(&n.frame), n.keep));
        }
        assert_eq!(
            plays,
            [
                (100, 0..512),
                (200, 0..256),
                (100, 128..512),
                (200, 0..256),
                (100, 128..512),
                (200, 0..512), // count used up: plays on
                (300, 0..512),
            ]
        );
        assert_eq!(loops, 0);
        // For ever stays for ever.
        let mut loops = LOOP_FOREVER;
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        for _ in 0..50 {
            assert!(cur
                .next(&c, &mut loops, |_, i| packets[i as usize])
                .is_some());
        }
        assert_eq!(loops, LOOP_FOREVER);
    }

    #[test]
    fn cursor_loops_from_a_frame_that_ends_in_a_packet_starting_none() {
        // The last frame runs 40 bits into packet 1, whose header counts
        // the whole packet: no frame starts there. The loop ends in it.
        let last = PACKET_BITS - HEADER_BITS - 100 + 40;
        let packets = [packet(0, &[100, last], 0), packet(PACKET_BITS, &[], 0)];
        let mut w = ctx(2).0;
        w[0] |= LOOP_FOREVER << LOOP_COUNT_SHIFT;
        (w[3], w[4]) = (HEADER_BITS, HEADER_BITS + 100);
        let c = Context(w);
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let mut loops = c.loop_count();
        let lens: Vec<u32> = (0..5)
            .filter_map(|_| cur.next(&c, &mut loops, |_, i| packets[i as usize]))
            .map(|n| frame_len(&n.frame))
            .collect();
        assert_eq!(lens, [100, last, 100, last, 100]);
        // A frame longer than that packet can finish is not one.
        let packets = [packet(0, &[100, 0x7ffe], 0), packets[1]];
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let lens: Vec<u32> =
            std::iter::from_fn(|| cur.next(&ctx(2), &mut 0, |_, i| packets[i as usize]))
                .map(|n| frame_len(&n.frame))
                .collect();
        assert_eq!(lens, [100]);
    }

    #[test]
    fn cursor_carries_a_cut_frame_into_the_other_buffer() {
        let last = PACKET_BITS - HEADER_BITS;
        let buf0 = [packet(0, &[last + 40], 0)];
        let buf1 = [packet(40, &[60], 0)];
        let mut w = ctx(1).0;
        w[1] |= 1; // buffer 1: one packet, not valid yet
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let read = |b: u32, i: u32| {
            if b == 0 {
                buf0[i as usize]
            } else {
                buf1[i as usize]
            }
        };
        assert!(cur.next(&Context(w), &mut 0, read).is_none());
        assert_eq!((cur.buf, cur.ended), (1, 1));
        // Buffer 0 is read but still valid: it is not read again.
        assert!(cur.next(&Context(w), &mut 0, read).is_none());
        w[0] |= 1 << 21;
        let lens: Vec<u32> = std::iter::from_fn(|| cur.next(&Context(w), &mut 0, read))
            .map(|n| frame_len(&n.frame))
            .collect();
        assert_eq!(lens, [last + 40, 60]);
        // Once both are released and set valid again, they are new input.
        cur.release(3);
        let n = cur.next(&Context(w), &mut 0, read);
        assert_eq!(n.map(|n| frame_len(&n.frame)), Some(last + 40));
    }

    #[test]
    fn cursor_joins_a_frame_whose_length_is_cut() {
        // The second frame starts 10 bits before packet 0 ends, so 5 bits of
        // its length are in packet 1.
        let lens = [PACKET_BITS - HEADER_BITS - 10, 40, 50];
        let packets = stream(&lens);
        assert_eq!(packets.len(), 2);
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let c = ctx(2);
        let got: Vec<u32> = std::iter::from_fn(|| cur.next(&c, &mut 0, |_, i| packets[i as usize]))
            .map(|n| frame_len(&n.frame))
            .collect();
        assert_eq!(got, lens);
        // The same when packet 1 starts no frame and counts all its bits.
        let mut whole = stream(&lens[..2]);
        whole[1][..4].copy_from_slice(&packet(PACKET_BITS, &[], 0)[..4]);
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let got: Vec<u32> = std::iter::from_fn(|| cur.next(&c, &mut 0, |_, i| whole[i as usize]))
            .map(|n| frame_len(&n.frame))
            .collect();
        assert_eq!(got, lens[..2]);
        // The same with the cut at the end of buffer 0, buffer 1 holding
        // packet 1.
        let mut w = ctx(1).0;
        w[0] |= 1 << 21;
        w[1] |= 1;
        let mut cur = Cursor::new(0, HEADER_BITS, 0);
        let got: Vec<u32> =
            std::iter::from_fn(|| cur.next(&Context(w), &mut 0, |b, _| packets[b as usize]))
                .map(|n| frame_len(&n.frame))
                .collect();
        assert_eq!(got, lens);
    }

    #[test]
    fn clear_trims_zeroes_the_counts_and_keeps_the_frame() {
        for ch in [1, 2] {
            let mut f = silent_frame(ch);
            let before = f.clone();
            assert!(!clear_trims(&mut f, ch));
            assert_eq!(f, before);
        }
        // Mono, one full subframe, trims of 300 at the start and 100 at the
        // end (bits 27..37 and 38..48).
        let mut f = Bits::default();
        f.put(53, FRAME_LEN_BITS);
        f.put(0b10, 2);
        f.put(0, 8);
        f.put(0b11, 2);
        f.put(300, TRIM_BITS);
        f.put(1, 1);
        f.put(100, TRIM_BITS);
        f.put(0, 5);
        assert!(clear_trims(&mut f, 1));
        assert_eq!(f.len(), 53);
        assert_eq!(read_bits(f.bytes(), 27, TRIM_BITS), 0);
        assert_eq!(read_bits(f.bytes(), 38, TRIM_BITS), 0);
        assert_eq!(read_bits(f.bytes(), 37, 1), 1);
        assert!(!clear_trims(&mut f, 1));
        // Stereo, each channel told apart, two half subframes each: the
        // start trim sits after 9 tiling bits, the post-processing bit and
        // the gain.
        let mut f = Bits::default();
        f.put(60, FRAME_LEN_BITS);
        f.put(0b0_11_10_11_10, 9);
        f.put(0, 1 + 8);
        f.put(0b11, 2); // trim counts follow; one at the start
        f.put(5, TRIM_BITS);
        f.put(0, 60 - 45);
        assert!(clear_trims(&mut f, 2));
        assert_eq!(read_bits(f.bytes(), 35, TRIM_BITS), 0);
    }

    #[test]
    fn cursor_moves_to_the_other_buffer_when_only_it_is_valid() {
        let packets = [packet(0, &[100], 0)];
        let mut w = ctx(1).0;
        w[0] = w[0] & !(1 << 20) | 1 << 21;
        w[1] |= 1;
        let mut cur = Cursor::new(0, 0, 0);
        let n = cur.next(&Context(w), &mut 0, |_, i| packets[i as usize]);
        assert_eq!((n.map(|n| frame_len(&n.frame)), cur.buf), (Some(100), 1));
    }

    #[test]
    fn frame_packet_holds_one_frame_after_a_wmapro_header() {
        let f = silent_frame(2);
        let p = frame_packet(&f, 17).unwrap();
        assert_eq!(read_bits(&p, 0, 4), 1); // the sequence number, mod 16
        assert_eq!(read_bits(&p, 4, 2 + FRAME_LEN_BITS), 0);
        assert_eq!(read_bits(&p, WMAPRO_HEADER_BITS, FRAME_LEN_BITS), 36);
        assert_eq!(read_bits(&p, WMAPRO_HEADER_BITS + 35, 1), 0);
        let end = (WMAPRO_HEADER_BITS as usize + 36).div_ceil(8);
        assert!(p[end..].iter().all(|&b| b == 0));
        let mut long = Bits::default();
        long.copy(&[0; PACKET_BYTES], 0, PACKET_BITS);
        assert!(frame_packet(&long, 0).is_none());
    }

    #[test]
    fn stream_marks_buffers_taken_once_their_output_is() {
        let mut s = Stream::default();
        s.push(&[0.5, -1.0].repeat(64)); // 128 samples = 256 bytes
        assert_eq!(s.taken_buffers(), 0);
        s.mark(1);
        s.push(&[0.0; 128]);
        s.mark(2);
        assert_eq!(s.taken_buffers(), 0);
        let b = s.block().unwrap();
        assert_eq!(&b[..4], &[0x40, 0x00, 0x80, 0x01]); // 16384, -32767
        assert_eq!(s.taken_buffers(), 1);
        s.block();
        assert_eq!((s.taken_buffers(), s.queued()), (2, 0));
        assert!(s.block().is_none());
    }

    #[test]
    fn stream_caps_its_backlog() {
        let mut s = Stream::default();
        for _ in 0..200 {
            s.push(&[0.1; 512]);
        }
        assert_eq!(s.queued(), STREAM_CAP);
        assert_eq!(s.dropped, 200 * 512 - STREAM_CAP as u64 / 2);
    }

    #[test]
    fn context_fields_and_ring_space() {
        let mut w = [0u32; 10];
        // buffer 0: 7 packets, valid; 8 blocks, write offset 6; loops 5
        w[0] = 7 | 5 << 12 | 1 << 20 | 8 << 22 | 6 << 27;
        // buffer 1: 3 packets; loop end subframe 2, loop skip 3, start
        // skip 1; 44.1 kHz stereo; output valid
        w[1] = 3 | 2 << 12 | 3 << 17 | 1 << 24 | 2 << 27 | 1 << 29 | 1 << 31;
        w[3] = 0xfc00_0123;
        w[4] = 1 << 31 | 0x0400_0456;
        w[9] = 2;
        let c = Context(w);
        assert!(c.input_valid(0) && !c.input_valid(1));
        assert_eq!((c.packets(0), c.packets(1), c.current()), (7, 3, 1));
        assert_eq!(
            (c.rate(), c.channels(), c.output_valid()),
            (44_100, 2, true)
        );
        assert_eq!(
            (c.loop_count(), c.loop_start(), c.loop_end()),
            (5, 0x123, 0x456)
        );
        assert_eq!(
            (
                c.loop_subframe_end(),
                c.loop_subframe_skip(),
                c.start_skip()
            ),
            (2, 3, 1)
        );
        // read at 2, write at 6: blocks 6, 7, 0 are free (1 stays empty)
        assert_eq!(c.out_space(), 3);
        w[9] = 7;
        assert_eq!(Context(w).out_space(), 0);
        w[0] = 8 << 22 | 6 << 27;
        w[9] = 6;
        assert_eq!(Context(w).out_space(), 7);
    }

    #[test]
    fn header_round_trip() {
        let h = PacketHeader {
            frame_count: 5,
            frame_offset_bits: 0x1234,
            metadata: 1,
            skip_count: 0xff,
        };
        let b = h.to_bytes();
        assert_eq!(PacketHeader::parse(&b), Some(h));
        // frame_count 1, 32 bits of the previous frame, rest 0
        assert_eq!(
            PacketHeader::parse(&[0x04, 0x01, 0x00, 0x00])
                .unwrap()
                .frame_offset_bits,
            32
        );
        assert_eq!(PacketHeader::parse(&[0; 3]), None);
    }

    #[test]
    fn silent_packet_is_the_mono_silent_frame() {
        let p = silent_packet();
        assert_eq!(p.len(), PACKET_BYTES);
        assert_eq!(PacketHeader::parse(&p).unwrap().frame_count, 1);
        assert_eq!(read_bits(&p, HEADER_BITS, FRAME_LEN_BITS), 31);
    }
}
