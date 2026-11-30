//! Calling a title's script natives from the host, the way its script
//! machine does.
//!
//! The script machine calls each native with one argument, a call record:
//! the result pointer at +0, the argument count at +4, the argument array
//! at +8 and a count of vector results at +0xc, which the machine copies
//! out of the record's tail after the call. Each argument is a 4-byte slot:
//! whole numbers and handles as they are, floats as their `f32` bits,
//! out-parameters as guest pointers. The machine points the result at
//! argument slot 0, so a wrapper reads its arguments before it calls the
//! original.
//!
//! [`Caller::call`] builds such a record in a small guest block the host
//! owns and calls the native by address. Call it only on a script thread
//! from inside a wrapped native, so the native finds the script state it
//! expects. A native with a vector result leaves it in the record's tail,
//! and the machine's own step after each native copies it to where the
//! script asked: [`Caller::call_vectors`] runs that step too. Handles are
//! not checked by the game: pass only ones it just gave.

use xenon_rt::{Context, Runtime};

/// Offsets in the caller's guest block.
const RECORD: u32 = 0x00;
/// The record's count of vector results, zeroed for every call.
const VECTORS: u32 = 0x0c;
/// The record with the tail a native may fill with vector results.
const RECORD_BYTES: u32 = 0x60;
const RESULT: u32 = RECORD_BYTES;
const ARGS: u32 = RESULT + 0x10;
const SLOTS: u32 = ARGS + 4 * MAX_ARGS as u32;
/// The most arguments one call takes; more does not compile. Every one
/// may be a [`Arg::Slot`], so there are as many slot words.
const MAX_ARGS: usize = 16;
/// Slot words an [`Arg::Vector`] takes: x, y and z.
const VECTOR_WORDS: usize = 3;
/// Bytes of guest memory a [`Caller`] needs.
pub const CALL_BYTES: u32 = SLOTS + 4 * MAX_ARGS as u32;

/// One argument slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Arg {
    Int(u32),
    Float(f32),
    /// A guest pointer the caller owns, such as a string.
    Ptr(u32),
    /// A pointer to a word in the caller's block, holding this value before
    /// the call and read back after it: out-parameters, and handles passed
    /// by pointer.
    Slot(u32),
    /// A pointer to three words in the caller's block for a vector result,
    /// read back as three slots (x, y, z). Only [`Caller::call_vectors`]
    /// fills them.
    Vector,
}

/// What one call left: the native's result word and the `Slot` arguments'
/// words afterwards, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub result: u32,
    slots: [u32; MAX_ARGS],
}

impl Reply {
    /// The `i`th `Slot` argument after the call.
    pub fn slot(&self, i: usize) -> u32 {
        self.slots[i]
    }

    /// The `i`th `Slot` argument after the call, as a float.
    pub fn slot_f32(&self, i: usize) -> f32 {
        f32::from_bits(self.slots[i])
    }

    /// The [`Arg::Vector`] whose first slot is `i`, after the call.
    pub fn vector(&self, i: usize) -> [f32; VECTOR_WORDS] {
        std::array::from_fn(|k| self.slot_f32(i + k))
    }
}

/// Builds call records in its guest block, [`CALL_BYTES`] long. One block
/// serves one thread at a time.
pub struct Caller {
    block: u32,
}

impl Caller {
    pub fn new(block: u32) -> Self {
        Caller { block }
    }

    /// Calls the native at `native` with `args` on the script thread whose
    /// context is `c`. The context's r3 and link register are kept, so the
    /// wrapped native that called this can still read its own record.
    pub fn call<const K: usize>(
        &self,
        rt: &Runtime,
        c: &mut Context,
        native: u32,
        args: [Arg; K],
    ) -> Reply {
        self.run(rt, c, native, None, args)
    }

    /// [`Caller::call`] for a native with [`Arg::Vector`] arguments: after
    /// the native it calls `copy_out`, the script machine's own step after
    /// every native, which moves each vector result from the record's tail
    /// to where the native was told to put it.
    pub fn call_vectors<const K: usize>(
        &self,
        rt: &Runtime,
        c: &mut Context,
        native: u32,
        copy_out: u32,
        args: [Arg; K],
    ) -> Reply {
        self.run(rt, c, native, Some(copy_out), args)
    }

    fn run<const K: usize>(
        &self,
        rt: &Runtime,
        c: &mut Context,
        native: u32,
        copy_out: Option<u32>,
        args: [Arg; K],
    ) -> Reply {
        // Checked when compiled: the record's argument and slot areas hold
        // this many words.
        const { assert!(K <= MAX_ARGS, "too many arguments for a native call") };
        let m = &rt.mem;
        let b = self.block;
        m.write_u32(b + RECORD, b + RESULT);
        m.write_u32(b + RECORD + 4, args.len() as u32);
        m.write_u32(b + RECORD + 8, b + ARGS);
        m.write_u32(b + RECORD + VECTORS, 0);
        m.zero_block(b + RESULT, ARGS - RESULT);
        let mut slots = 0;
        // Puts `words` in the next slot words; returns where.
        let mut put = |words: &[u32]| {
            let at = b + SLOTS + 4 * slots as u32;
            slots += words.len();
            // Only vectors can overrun: one slot each always fits.
            assert!(slots <= MAX_ARGS, "too many vectors for a native call");
            for (k, w) in words.iter().enumerate() {
                m.write_u32(at + 4 * k as u32, *w);
            }
            at
        };
        for (i, a) in args.into_iter().enumerate() {
            let word = match a {
                Arg::Int(v) | Arg::Ptr(v) => v,
                Arg::Float(f) => f.to_bits(),
                Arg::Slot(v) => put(&[v]),
                Arg::Vector => put(&[0; VECTOR_WORDS]),
            };
            m.write_u32(b + ARGS + 4 * i as u32, word);
        }
        let (r3, lr) = (c.r[3], c.lr);
        c.r[3] = (b + RECORD) as u64;
        rt.call(c, native);
        if let Some(copy_out) = copy_out {
            c.r[3] = (b + RECORD) as u64;
            rt.call(c, copy_out);
        }
        (c.r[3], c.lr) = (r3, lr);
        let mut reply = Reply {
            result: m.read_u32(b + RESULT),
            slots: [0; MAX_ARGS],
        };
        for (i, s) in reply.slots.iter_mut().take(slots).enumerate() {
            *s = m.read_u32(b + SLOTS + 4 * i as u32);
        }
        reply
    }
}

/// Argument `i` of the call record at `record`, for a wrapper reading a
/// script's own call.
pub fn arg(rt: &Runtime, record: u32, i: u32) -> u32 {
    rt.mem.read_u32(rt.mem.read_u32(record + 8) + 4 * i)
}

/// The result word of the call record at `record`.
pub fn result(rt: &Runtime, record: u32) -> u32 {
    rt.mem.read_u32(rt.mem.read_u32(record))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenon_rt::GuestMemory;

    const NATIVE: u32 = 0x8200_0100;
    const BLOCK: u32 = 0x1000;

    /// A stand-in native: result = arg0 + float arg1 (as a whole number),
    /// writes arg0 * 2 through the pointer in arg2, and doubles the word
    /// behind arg3.
    fn native(rt: &Runtime, c: &mut Context) {
        let rec = c.r[3] as u32;
        assert_eq!(rt.mem.read_u32(rec + 4), 4, "argument count");
        assert_eq!(
            rt.mem.read_u32(rec + VECTORS),
            0,
            "no vector results pending"
        );
        rt.mem.write_u32(rec + VECTORS, 1); // the next call must clear it
        let a = arg(rt, rec, 0);
        let f = f32::from_bits(arg(rt, rec, 1));
        rt.mem.write_u32(rt.mem.read_u32(rec), a + f as u32);
        rt.mem.write_u32(arg(rt, rec, 2), a * 2);
        let p = arg(rt, rec, 3);
        rt.mem.write_u32(p, rt.mem.read_u32(p) * 2);
        c.r[3] = 0xdead;
        c.lr = 0xbeef;
    }

    #[test]
    fn builds_the_record_and_reads_results_and_slots() {
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(NATIVE, native);
        let caller = Caller::new(BLOCK);
        let mut c = Context::new();
        c.r[3] = 0x4444;
        c.lr = 0x5555;
        let r = caller.call(
            &rt,
            &mut c,
            NATIVE,
            [Arg::Int(20), Arg::Float(2.5), Arg::Slot(0), Arg::Slot(21)],
        );
        assert_eq!(r.result, 22);
        assert_eq!((r.slot(0), r.slot(1)), (40, 42));
        assert_eq!((c.r[3], c.lr), (0x4444, 0x5555), "caller's registers kept");
        // A second call starts from a clean result, not the last one's.
        fn silent(rt: &Runtime, c: &mut Context) {
            assert_eq!(rt.mem.read_u32(c.r[3] as u32 + VECTORS), 0);
        }
        rt.register(NATIVE + 4, silent);
        assert_eq!(caller.call(&rt, &mut c, NATIVE + 4, []).result, 0);
    }

    /// Where a native with a vector result keeps the script's out pointer
    /// and the vector itself in the record, for result number 0.
    const VECTOR_OUT: u32 = 0x10;
    const VECTOR_TEMP: u32 = 0x20;

    /// A stand-in native with a vector result (handle, out vector), as the
    /// machine's natives do it: the out pointer and the vector go in the
    /// record's tail, and the count of vectors goes up.
    fn position(rt: &Runtime, c: &mut Context) {
        let rec = c.r[3] as u32;
        let n = rt.mem.read_u32(rec + VECTORS);
        rt.mem.write_u32(rec + VECTOR_OUT + 4 * n, arg(rt, rec, 1));
        let handle = arg(rt, rec, 0) as f32;
        // x, y, z, and a fourth word that must not be copied out.
        for (k, v) in [handle, 2.5, -3.0, 99.0].into_iter().enumerate() {
            let at = rec + VECTOR_TEMP + 16 * n + 4 * k as u32;
            rt.mem.write_u32(at, v.to_bits());
        }
        rt.mem.write_u32(rec + VECTORS, n + 1);
        c.r[3] = 0xdead;
    }

    /// A stand-in for the machine's step after a native: each vector in the
    /// record's tail goes through its saved pointer, last first.
    fn copy_out(rt: &Runtime, c: &mut Context) {
        let rec = c.r[3] as u32;
        let mut n = rt.mem.read_u32(rec + VECTORS);
        while n > 0 {
            n -= 1;
            let out = rt.mem.read_u32(rec + VECTOR_OUT + 4 * n);
            for k in 0..VECTOR_WORDS as u32 {
                let word = rt.mem.read_u32(rec + VECTOR_TEMP + 16 * n + 4 * k);
                rt.mem.write_u32(out + 4 * k, word);
            }
        }
        rt.mem.write_u32(rec + VECTORS, n);
        c.lr = 0xbeef;
    }

    #[test]
    fn a_vector_result_is_copied_out_by_the_machines_step() {
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(NATIVE, position);
        rt.register(NATIVE + 4, copy_out);
        let caller = Caller::new(BLOCK);
        let mut c = Context::new();
        (c.r[3], c.lr) = (0x4444, 0x5555);
        // A slot after the vector: it must keep its own word.
        let args = [Arg::Int(7), Arg::Vector, Arg::Slot(11)];
        let r = caller.call_vectors(&rt, &mut c, NATIVE, NATIVE + 4, args);
        assert_eq!(r.vector(0), [7.0, 2.5, -3.0]);
        assert_eq!(r.slot(VECTOR_WORDS), 11, "the fourth word stayed behind");
        assert_eq!((c.r[3], c.lr), (0x4444, 0x5555), "caller's registers kept");
        assert_eq!(rt.mem.read_u32(BLOCK + VECTORS), 0, "none left pending");
        // Without the machine's step the vector never arrives.
        let r = caller.call(&rt, &mut c, NATIVE, [Arg::Int(7), Arg::Vector]);
        assert_eq!(r.vector(0), [0.0; 3]);
    }

    #[test]
    fn floats_go_as_their_bits() {
        fn heading(rt: &Runtime, c: &mut Context) {
            let rec = c.r[3] as u32;
            rt.mem.write_u32(arg(rt, rec, 0), 90.5f32.to_bits());
        }
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(NATIVE, heading);
        let r = Caller::new(BLOCK).call(&rt, &mut Context::new(), NATIVE, [Arg::Slot(0)]);
        assert_eq!(r.slot_f32(0), 90.5);
    }

    #[test]
    fn a_call_of_all_slots_fits_the_block() {
        fn fill(rt: &Runtime, c: &mut Context) {
            let rec = c.r[3] as u32;
            for i in 0..MAX_ARGS as u32 {
                let p = arg(rt, rec, i);
                assert!(p + 4 <= BLOCK + CALL_BYTES, "slot {i} inside the block");
                rt.mem.write_u32(p, rt.mem.read_u32(p) + 100);
            }
        }
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(NATIVE, fill);
        // A sentinel right after the block: the largest call must not touch it.
        rt.mem.write_u32(BLOCK + CALL_BYTES, 0x5a5a_5a5a);
        let args: [Arg; MAX_ARGS] = std::array::from_fn(|i| Arg::Slot(i as u32));
        let r = Caller::new(BLOCK).call(&rt, &mut Context::new(), NATIVE, args);
        for i in 0..MAX_ARGS {
            assert_eq!(r.slot(i), i as u32 + 100);
        }
        assert_eq!(rt.mem.read_u32(BLOCK + CALL_BYTES), 0x5a5a_5a5a);
    }
}
