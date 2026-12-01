//! setjmp and longjmp end to end: a setjmp caller built by
//! `emit::block_function`, whole and split into parts, with the longjmp
//! `emit::longjmp` builds. The caller computes its buffer at r1 + 96, calls
//! setjmp, and calls the thrower when setjmp gave 0; otherwise it returns
//! what the longjmp passed.

include!(concat!(env!("OUT_DIR"), "/setjmp.rs"));

use xenon_rt::{jump, GuestFn, GuestMemory};

const CALLERS: [GuestFn; 2] = [sj_caller, sj_caller_split];
/// The caller's stack pointer, and the nested call's one frame deeper.
const SP: u64 = 0x8000;
const INNER_SP: u64 = 0x7000;
/// The caller's buffer, from `addi r3,r1,96`.
const BUF_OFFSET: u64 = 96;
const OUTER_BUF: u64 = SP + BUF_OFFSET;
const INNER_BUF: u64 = INNER_SP + BUF_OFFSET;
/// The C library's jmp_buf size: the word after it is the caller's own.
const JMP_BUF_BYTES: u64 = xenon_rt::jump::JMP_BUF_BYTES as u64;
/// Guest words the throwers read and write.
const DEPTH: u32 = 0x100;
const TARGET: u32 = 0x104;
const VAL: u32 = 0x108;
const INNER_RESULT: u32 = 0x10C;
const UNSET: u32 = 0xFFFF_FFFF;

fn runtime(caller: GuestFn, thrower: GuestFn) -> Runtime {
    let mut rt = Runtime::new(GuestMemory::new(0x10000));
    rt.register(START, caller);
    rt.register(SETJMP, jump::save);
    rt.register(LONGJMP, sj_longjmp);
    rt.register(THROWER, thrower);
    rt
}

fn throw(rt: &Runtime, c: &mut Context, buf: u64, val: u64) {
    c.r[3] = buf;
    c.r[4] = val;
    c.lr = THROWER as u64 + 4;
    rt.call(c, LONGJMP);
    unreachable!("longjmp returned");
}

/// A thrower one frame deeper that changes every register first.
fn clobber_and_throw(rt: &Runtime, c: &mut Context) {
    // Field by field: a whole context assigned over this one would drop
    // the setjmp records of the frames running on it.
    clobber(c);
    throw(rt, c, OUTER_BUF, rt.mem.read_u32(VAL) as u64);
}

fn clobber(c: &mut Context) {
    for i in 0..32 {
        c.r[i] = 0xDEAD_0000 + i as u64;
        c.f[i] = -(i as f64) - 0.25;
    }
    for (i, v) in (0..).zip(&mut c.v) {
        *v = [0xBAD0_0000 + i; 4];
    }
    (c.cr, c.ctr, c.ca, c.fpscr) = (0x1234_5678, 0xC7C7, true, 0x55);
}

/// The caller resumes after its setjmp with r3 = val (1 for 0) and the
/// registers the buffer holds; every other register keeps the thrower's
/// value, and the word after the buffer is never written.
#[test]
fn longjmp_resumes_the_caller_with_its_registers() {
    for caller in CALLERS {
        for (val, want) in [(0, 1), (7, 7)] {
            let rt = runtime(caller, clobber_and_throw);
            rt.mem.write_u32(VAL, val);
            rt.mem.write_u32((OUTER_BUF + JMP_BUF_BYTES) as u32, UNSET);
            let mut c = Context::new();
            for i in 0..32 {
                c.r[i] = 0x1000 + i as u64;
                c.f[i] = i as f64 + 0.5;
            }
            for (i, v) in (0..).zip(&mut c.v) {
                *v = [i; 4];
            }
            c.r[1] = SP;
            c.cr = 0x8765_4321;
            let start = c.clone();
            caller(&rt, &mut c);

            let mut thrower = Context::new();
            clobber(&mut thrower);
            assert_eq!(c.r[3], want);
            assert_eq!(c.r[1], SP);
            assert_eq!(c.r[13..], start.r[13..]);
            assert_eq!(c.f[14..], start.f[14..]);
            assert_eq!(c.v[64..], start.v[64..]);
            // cmpwi cr6 after the resume sets field 6.
            assert_eq!(c.cr & !0xF0, start.cr & !0xF0);
            assert_eq!(c.lr, START as u64 + 8);
            assert_eq!(c.r[0], thrower.r[0]);
            assert_eq!(c.r[2], thrower.r[2]);
            // r4 still holds longjmp's argument.
            assert_eq!(c.r[4], val as u64);
            assert_eq!(c.r[5..13], thrower.r[5..13]);
            assert_eq!(c.f[..14], thrower.f[..14]);
            assert_eq!(c.v[..64], thrower.v[..64]);
            let rest = |c: &Context| (c.ctr, c.ca, c.fpscr);
            assert_eq!(rest(&c), rest(&thrower));
            let after = rt.mem.read_u32((OUTER_BUF + JMP_BUF_BYTES) as u32);
            assert_eq!(after, UNSET);
        }
    }
}

/// The first throw calls the caller again one frame deeper (a protected
/// call inside a protected call), whose throw goes to TARGET with 2. Back
/// in the first, it notes what the nested call returned and throws to the
/// outer buffer with 3.
fn nest_then_throw(rt: &Runtime, c: &mut Context) {
    let depth = rt.mem.read_u32(DEPTH);
    rt.mem.write_u32(DEPTH, depth + 1);
    if depth == 0 {
        c.r[1] = INNER_SP;
        rt.call(c, START);
        rt.mem.write_u32(INNER_RESULT, c.r[3] as u32);
        throw(rt, c, OUTER_BUF, 3);
    }
    throw(rt, c, rt.mem.read_u32(TARGET) as u64, 2);
}

/// Nested frames each catch their own buffer, innermost first, and a throw
/// to the outer buffer passes the inner frame.
#[test]
fn nested_frames_catch_their_own_buffer_innermost_first() {
    for caller in CALLERS {
        for (target, inner, outer) in [(INNER_BUF, 2, 3), (OUTER_BUF, UNSET, 2)] {
            let rt = runtime(caller, nest_then_throw);
            rt.mem.write_u32(TARGET, target as u32);
            rt.mem.write_u32(INNER_RESULT, UNSET);
            let mut c = Context::new();
            c.r[1] = SP;
            caller(&rt, &mut c);
            assert_eq!(c.r[3], outer, "outer result, throw to {target:#x}");
            assert_eq!(c.r[1], SP);
            let got = rt.mem.read_u32(INNER_RESULT);
            assert_eq!(got, inner, "inner result, throw to {target:#x}");
        }
    }
}

/// The split caller resumes in a part that keeps registers in locals, so
/// the tests above cover a promoted part entered after a longjmp.
const _: () = assert!(SJ_PROMOTED_PARTS > 0);
