//! setjmp and longjmp for recompiled titles.
//!
//! A guest `longjmp` returns into the frame of an earlier `setjmp` call,
//! past every frame in between. Generated code cannot do that, because a
//! guest `blr` is a Rust return. So the title's longjmp becomes a Rust
//! unwind ([`longjmp`]). Every generated function that calls the title's
//! setjmp runs inside [`frame`], which catches the unwind meant for it,
//! restores the registers the C library's `jmp_buf` holds and runs the
//! function again from the instruction after its setjmp call.
//!
//! Each setjmp call made from such a function is recorded on the context
//! ([`setjmp`]), and `longjmp` checks for a live record before it unwinds.
//! A longjmp that no frame can catch stops the thread with the buffer and
//! the caller instead of unwinding to the thread's root.

use std::any::Any;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

use crate::{Context, GuestMemory, Runtime};

#[cfg(panic = "abort")]
compile_error!("xenon_rt::jump needs panic = \"unwind\": a guest longjmp is a Rust unwind");

// Where the platform C library's `jmp_buf` keeps each register it saves.
/// f14..=f31, the exact bits.
const SAVED_F: u32 = 0x00;
/// r1, 64 bits.
const SAVED_R1: u32 = 0x90;
/// r13..=r31, 64 bits each.
const SAVED_R: u32 = 0x98;
/// The condition register, all eight fields.
const SAVED_CR: u32 = 0x130;
/// LR: the address after the setjmp call.
const SAVED_LR: u32 = 0x134;
/// Nonzero asks longjmp to unwind the guest's exception frames first
/// (`RtlUnwind`).
const UNWIND_TYPE: u32 = 0x138;
/// v64..=v127.
const SAVED_V: u32 = 0x140;
/// Bytes of one saved integer or float register.
const SCALAR_BYTES: u32 = 8;
/// Bytes of one saved vector register.
const VECTOR_BYTES: u32 = 16;
/// Bytes of the platform C library's `jmp_buf`: the last saved register
/// (v127) ends here.
pub const JMP_BUF_BYTES: u32 = 0x540;
/// Bytes of the call instruction before a setjmp's resume address.
const CALL_BYTES: u32 = 4;

/// Where vector register `i` (from v64) is saved. The title's setjmp
/// stores them with `stvx`, which aligns the address down to 16 bytes,
/// so this does too: then any buffer, aligned or not, reads back as the
/// title's own longjmp (`lvx`) would read it.
fn saved_v(buf: u32, i: u32) -> u32 {
    (buf + SAVED_V + VECTOR_BYTES * i) & !(VECTOR_BYTES - 1)
}
/// The first register of each kind the buffer holds. The ones below are the
/// callee's to change, so a longjmp leaves them as they are.
const FIRST_R: usize = 13;
const FIRST_F: usize = 14;
const FIRST_V: usize = 64;

/// One setjmp call of a live [`frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SetJmp {
    buf: u32,
    /// r1 at the call, which the buffer must still hold.
    sp: u64,
    /// The address after the call, which the buffer must still hold as LR.
    resume: u32,
}

/// The setjmp calls of the frames running on one context, innermost last.
/// A clone starts empty, because a copied context runs none of those
/// frames. So assigning a clone over a live context drops the records of
/// its frames, and a longjmp to them then stops the thread.
#[derive(Debug, Default)]
pub(crate) struct Jumps {
    records: Vec<SetJmp>,
    /// Where the innermost live frame's own records begin.
    start: usize,
}

impl Clone for Jumps {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Jumps {
    /// A frame leaves: its records go, and the frame around it is the
    /// innermost again.
    fn leave(&mut self, mark: usize, outer: usize) {
        self.records.truncate(mark);
        self.start = outer;
    }

    /// The innermost record for `buf` from index `from` on. A list shorter
    /// than `from` has none.
    fn innermost(&self, from: usize, buf: u32) -> Option<SetJmp> {
        let live = self.records.get(from..).unwrap_or_default();
        live.iter().rev().find(|r| r.buf == buf).copied()
    }
}

/// The unwind payload of a guest longjmp.
struct LongJmp {
    buf: u32,
    val: u64,
}

/// r1 and LR as the buffer at `buf` holds them.
fn saved(mem: &GuestMemory, buf: u32) -> (u64, u32) {
    (mem.read_u64(buf + SAVED_R1), mem.read_u32(buf + SAVED_LR))
}

/// A generated function's direct call of the title's setjmp at `target`:
/// calls it, then records the call so that a later [`longjmp`] to its
/// buffer finds the calling [`frame`]. The caller sets LR to the address
/// after the call first, as for any call.
pub fn setjmp(rt: &Runtime, c: &mut Context, target: u32) {
    let me = SetJmp {
        buf: c.r[3] as u32,
        sp: c.r[1],
        resume: c.lr as u32,
    };
    rt.call(c, target);
    // A C library with another layout stops here, not at a later longjmp.
    let got = saved(&rt.mem, me.buf);
    assert!(
        got == (me.sp, me.resume),
        "setjmp at {:#010x} into {:#010x}: r1 and LR are not at +{SAVED_R1:#x} and +{SAVED_LR:#x} \
         (found {got:x?}, want {:x?})",
        me.resume.wrapping_sub(CALL_BYTES),
        me.buf,
        (me.sp, me.resume)
    );
    // One record per buffer and r1 in this frame: the buffer holds only
    // the latest call into it, from this site again (a loop) or another
    // one. Only this frame's own records are searched: a frame reached by
    // a tail call can sit at the same r1 as the outer frame whose stack
    // frame it replaced, and must not take over that frame's record.
    // Replacing in place keeps the indexes the frames' marks count.
    let j = &mut c.jumps;
    let own = j.start.min(j.records.len());
    match j.records[own..]
        .iter()
        .rposition(|r| (r.buf, r.sp) == (me.buf, me.sp))
    {
        Some(i) => j.records[own + i] = me,
        None => j.records.push(me),
    }
}

/// Runs `body`, a generated function that calls setjmp, from its first
/// instruction at `start`. Each time a longjmp to one of the buffers its
/// own setjmp calls saved into unwinds to here, it restores the saved
/// registers and runs `body` again from that call's resume address. Every
/// other unwind passes on. The function's records go when it returns or
/// unwinds.
pub fn frame(rt: &Runtime, c: &mut Context, start: u32, body: fn(&Runtime, &mut Context, u32)) {
    let mark = c.jumps.records.len();
    // Inner frames put this back as they leave, so it holds again each
    // time the body runs.
    let outer = std::mem::replace(&mut c.jumps.start, mark);
    let mut entry = start;
    loop {
        // Unwind safe: the only state left half done is the guest
        // registers, and the restore sets the ones a longjmp defines.
        let Err(p) = catch_unwind(AssertUnwindSafe(|| body(rt, c, entry))) else {
            c.jumps.leave(mark, outer);
            return;
        };
        let p: Box<dyn Any + Send> = match p.downcast::<LongJmp>() {
            Ok(j) if c.jumps.innermost(mark, j.buf).is_some() => {
                restore(&rt.mem, c, j.buf, j.val);
                entry = c.lr as u32;
                continue;
            }
            Ok(j) => j,
            Err(p) => p,
        };
        c.jumps.leave(mark, outer);
        resume_unwind(p);
    }
}

/// The title's longjmp, as a Rust unwind to the innermost live [`frame`]
/// whose setjmp call saved into the buffer at r3. That frame resumes with
/// r3 = r4, or 1 when r4 is 0. Stops the thread instead when no frame on
/// this context made such a call, or the buffer changed since.
pub fn longjmp(rt: &Runtime, c: &mut Context) {
    let buf = c.r[3] as u32;
    // `int val`: tested as a word; a nonzero value passes whole, as `mr r3,r4` does.
    let val = if c.r[4] as u32 == 0 { 1 } else { c.r[4] };
    let from = c.lr as u32;
    let kind = rt.mem.read_u32(buf + UNWIND_TYPE);
    assert!(
        kind == 0,
        "longjmp to {buf:#010x} from {from:#010x}: type word {kind:#x} asks for RtlUnwind, \
         which is not supported"
    );
    let Some(r) = c.jumps.innermost(0, buf) else {
        panic!(
            "longjmp to {buf:#010x} from {from:#010x}: no frame on this context called setjmp \
             with it (live: {:x?}); a setjmp not reached by a direct bl, a caller that \
             returned, or a copied context",
            c.jumps
        );
    };
    let now = saved(&rt.mem, buf);
    assert!(
        now == (r.sp, r.resume),
        "longjmp to {buf:#010x} from {from:#010x}: the buffer changed since the setjmp at \
         {:#010x} (r1 and LR now {now:x?})",
        r.resume.wrapping_sub(CALL_BYTES)
    );
    resume_unwind(Box::new(LongJmp { buf, val }));
}

/// Sets the registers the buffer at `buf` holds, and r3 = `val`. Nothing
/// else changes, and no guest memory is written.
fn restore(mem: &GuestMemory, c: &mut Context, buf: u32, val: u64) {
    c.r[1] = mem.read_u64(buf + SAVED_R1);
    for (i, r) in (0..).zip(&mut c.r[FIRST_R..]) {
        *r = mem.read_u64(buf + SAVED_R + SCALAR_BYTES * i);
    }
    for (i, f) in (0..).zip(&mut c.f[FIRST_F..]) {
        *f = f64::from_bits(mem.read_u64(buf + SAVED_F + SCALAR_BYTES * i));
    }
    for (i, v) in (0..).zip(&mut c.v[FIRST_V..]) {
        *v = mem.read_v128(saved_v(buf, i));
    }
    c.cr = mem.read_u32(buf + SAVED_CR);
    c.lr = mem.read_u32(buf + SAVED_LR) as u64;
    c.r[3] = val;
}

/// A setjmp with the platform C library's layout, for tests: a title's own
/// setjmp is recompiled. Saves into the buffer at r3 and returns 0.
pub fn save(rt: &Runtime, c: &mut Context) {
    let (mem, buf) = (&rt.mem, c.r[3] as u32);
    mem.write_u64(buf + SAVED_R1, c.r[1]);
    for (i, r) in (0..).zip(&c.r[FIRST_R..]) {
        mem.write_u64(buf + SAVED_R + SCALAR_BYTES * i, *r);
    }
    for (i, f) in (0..).zip(&c.f[FIRST_F..]) {
        mem.write_u64(buf + SAVED_F + SCALAR_BYTES * i, f.to_bits());
    }
    for (i, v) in (0..).zip(&c.v[FIRST_V..]) {
        mem.write_v128(saved_v(buf, i), *v);
    }
    mem.write_u32(buf + SAVED_CR, c.cr);
    mem.write_u32(buf + SAVED_LR, c.lr as u32);
    mem.write_u32(buf + UNWIND_TYPE, 0);
    c.r[3] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The C library's `jmp_buf` size: the word after it is the caller's.
    const BUF: u32 = 0x1000;
    const SP: u64 = 0x3000;
    /// A hand-written function in the shape the emitter gives a setjmp
    /// caller: a setjmp at START, resuming at START + 4, one more into the
    /// same buffer resuming at OTHER_RESUME, the first again (a loop), then
    /// a call of BODY, where each test does its part.
    const START: u32 = 0x8200_0000;
    const RESUME: u32 = START + 4;
    const OTHER_RESUME: u32 = START + 12;
    const SETJMP: u32 = 0x8200_1000;
    const LONGJMP: u32 = 0x8200_2000;
    const BODY: u32 = 0x8200_3000;
    /// Set by the hand function when it resumes after a longjmp.
    const RESUMED: u32 = 0x100;

    fn hand_at(rt: &Runtime, c: &mut Context, entry: u32) {
        if entry == START {
            for resume in [RESUME, OTHER_RESUME, RESUME] {
                c.r[3] = BUF as u64;
                c.lr = resume as u64;
                setjmp(rt, c, SETJMP);
            }
            c.lr = OTHER_RESUME as u64 + 4;
            rt.call(c, BODY);
            return;
        }
        assert_eq!(entry, RESUME);
        rt.mem.write_u32(RESUMED, c.r[3] as u32);
    }

    fn hand(rt: &Runtime, c: &mut Context) {
        frame(rt, c, START, hand_at);
    }

    /// The runtime with `save` as setjmp, `longjmp`, and `body` as BODY.
    fn runtime(body: crate::GuestFn) -> Runtime {
        let mut rt = Runtime::new(GuestMemory::new(0x4000));
        rt.register(SETJMP, save);
        rt.register(LONGJMP, longjmp);
        rt.register(BODY, body);
        rt
    }

    fn context() -> Context {
        let mut c = Context::new();
        c.r[1] = SP;
        c
    }

    /// Runs the hand function and gives the message it stopped with.
    fn stop_message(rt: &Runtime, c: &mut Context) -> String {
        let p = catch_unwind(AssertUnwindSafe(|| hand(rt, c))).expect_err("should stop");
        assert!(!p.is::<LongJmp>(), "a longjmp escaped its frames");
        let text = p.downcast_ref::<String>().cloned();
        text.or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
            .expect("a panic message")
    }

    fn throw(rt: &Runtime, c: &mut Context, val: u64) {
        c.r[3] = BUF as u64;
        c.r[4] = val;
        rt.call(c, LONGJMP);
    }

    /// The layout at literal offsets, so a wrong constant shows: `restore`
    /// reads each register from there, `save` writes the same bytes back,
    /// and the word after the buffer is never touched.
    #[test]
    fn restore_and_save_use_the_documented_offsets() {
        let rt = runtime(|_, _| {});
        let m = &rt.mem;
        for i in 0..JMP_BUF_BYTES / 8 {
            m.write_u64(BUF + 8 * i, 0x1111_0000_0000_0000 + i as u64);
        }
        m.write_u64(BUF + 0x138, 0);
        m.write_u32(BUF + JMP_BUF_BYTES, 0x5EB7_1E11);
        let mut c = Context::new();
        c.r[2] = 0xAA;
        restore(m, &mut c, BUF, 7);
        let word = |o: u32| 0x1111_0000_0000_0000 + o as u64 / 8;
        assert_eq!(c.f[14].to_bits(), word(0x00));
        assert_eq!(c.f[31].to_bits(), word(0x88));
        assert_eq!(c.r[1], word(0x90));
        assert_eq!(c.r[13], word(0x98));
        assert_eq!(c.r[31], word(0x128));
        assert_eq!(c.cr, (word(0x130) >> 32) as u32);
        assert_eq!(c.lr, word(0x130) & 0xFFFF_FFFF);
        let v = |o: u32| [0x1111_0000, o / 8, 0x1111_0000, o / 8 + 1];
        assert_eq!(c.v[64], v(0x140));
        assert_eq!(c.v[127], v(0x530));
        assert_eq!(
            (c.r[3], c.r[2], c.r[12], c.f[13], c.v[63]),
            (7, 0xAA, 0, 0.0, [0; 4])
        );

        let before: Vec<u64> = (0..JMP_BUF_BYTES / 8)
            .map(|i| m.read_u64(BUF + 8 * i))
            .collect();
        (0..JMP_BUF_BYTES / 8).for_each(|i| m.write_u64(BUF + 8 * i, 0));
        c.r[3] = BUF as u64;
        save(&rt, &mut c);
        let after: Vec<u64> = (0..JMP_BUF_BYTES / 8)
            .map(|i| m.read_u64(BUF + 8 * i))
            .collect();
        assert_eq!(after, before);
        assert_eq!(c.r[3], 0);
        assert_eq!(m.read_u32(BUF + JMP_BUF_BYTES), 0x5EB7_1E11);
    }

    /// A longjmp in the same frame resumes after the latest setjmp into its
    /// buffer, with r3 = 1 for a 0. Setjmp calls into one buffer from two
    /// places, the first one twice, leave one record: the latest call's.
    #[test]
    fn longjmp_resumes_after_the_latest_setjmp_and_keeps_one_record() {
        let rt = runtime(|rt, c| {
            assert_eq!(c.jumps.records.len(), 1);
            throw(rt, c, 0);
        });
        let mut c = context();
        hand(&rt, &mut c);
        assert_eq!(rt.mem.read_u32(RESUMED), 1);
        assert_eq!(c.lr, RESUME as u64);
        assert!(c.jumps.records.is_empty());
    }

    /// Each way a longjmp can have no live record stops with a message
    /// that says so, never with a longjmp nothing catches.
    #[test]
    fn no_live_setjmp_stops_with_context() {
        // Never set.
        let rt = runtime(|_, _| {});
        let mut c = context();
        let p = catch_unwind(AssertUnwindSafe(|| throw(&rt, &mut c, 1))).unwrap_err();
        assert!(p.downcast_ref::<String>().unwrap().contains("no frame"));
        // After the frame returned.
        hand(&rt, &mut c);
        let p = catch_unwind(AssertUnwindSafe(|| throw(&rt, &mut c, 1))).unwrap_err();
        assert!(p.downcast_ref::<String>().unwrap().contains("no frame"));
        // On a copy of the context, inside the live frame. The stop passes
        // through the frame, which drops its record.
        let rt = runtime(|rt, c| throw(rt, &mut c.clone(), 1));
        assert!(stop_message(&rt, &mut c).contains("no frame"));
        assert!(c.jumps.records.is_empty());
    }

    #[test]
    fn unwind_type_word_stops() {
        let rt = runtime(|rt, c| {
            rt.mem.write_u32(BUF + UNWIND_TYPE, 1);
            throw(rt, c, 1);
        });
        assert!(stop_message(&rt, &mut context()).contains("RtlUnwind"));
    }

    #[test]
    fn overwritten_buffer_stops() {
        let rt = runtime(|rt, c| {
            rt.mem.write_u64(BUF + SAVED_R1, SP - 0x100);
            throw(rt, c, 1);
        });
        assert!(stop_message(&rt, &mut context()).contains("buffer changed"));
    }

    /// stvx and lvx drop the low four address bits, so an unaligned
    /// buffer's vector slots sit where the guest's own code put them.
    #[test]
    fn vector_slots_align_down_like_stvx() {
        assert_eq!(saved_v(BUF, 0), BUF + SAVED_V);
        assert_eq!(saved_v(BUF + 8, 0), BUF + SAVED_V);
        assert_eq!(saved_v(BUF + 8, 63), BUF + SAVED_V + VECTOR_BYTES * 63);
    }

    #[test]
    fn setjmp_checks_the_layout() {
        let mut rt = runtime(|_, _| {});
        rt.register(SETJMP, |rt, c| {
            save(rt, c);
            rt.mem.write_u64(BUF + SAVED_R1, 0);
            rt.mem.write_u64(BUF + SAVED_R1 + 8, SP);
        });
        assert!(stop_message(&rt, &mut context()).contains("r1 and LR are not at"));
    }

    /// A frame reached by a tail call can sit at the outer frame's r1.
    /// Its setjmp into the same buffer gets its own record, so its
    /// longjmp resumes it, not the outer frame.
    #[test]
    fn a_frame_at_the_outer_frames_r1_keeps_its_own_record() {
        const INNER_START: u32 = 0x8200_4000;
        const INNER_RESUME: u32 = INNER_START + 4;
        const INNER_RESUMED: u32 = 0x104;
        fn inner_at(rt: &Runtime, c: &mut Context, entry: u32) {
            if entry == INNER_START {
                c.r[3] = BUF as u64;
                c.lr = INNER_RESUME as u64;
                setjmp(rt, c, SETJMP);
                assert_eq!(c.jumps.records.len(), 2, "the outer record is kept");
                throw(rt, c, 5);
                return;
            }
            assert_eq!(entry, INNER_RESUME);
            rt.mem.write_u32(INNER_RESUMED, c.r[3] as u32);
        }
        let rt = runtime(|rt, c| frame(rt, c, INNER_START, inner_at));
        let mut c = context();
        hand(&rt, &mut c);
        assert_eq!(rt.mem.read_u32(INNER_RESUMED), 5);
        assert_eq!(
            rt.mem.read_u32(RESUMED),
            0,
            "the outer frame did not resume"
        );
        assert!(c.jumps.records.is_empty());
        assert_eq!(c.jumps.start, 0);
    }

    /// Another panic passes through a frame unchanged.
    #[test]
    fn a_panic_passes_through_a_frame() {
        let rt = runtime(|_, _| panic!("not a longjmp"));
        let mut c = context();
        assert_eq!(stop_message(&rt, &mut c), "not a longjmp");
        assert!(c.jumps.records.is_empty());
    }
}
