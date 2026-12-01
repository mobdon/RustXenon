//! Guest threads: creation (stack, processor control region, thread object,
//! thread-local storage), termination, priorities, dynamic TLS slots and
//! deferred procedure calls.
//!
//! r13 holds the thread's processor control region (PCR): +0 its
//! thread-local data, +0x30 itself, +0x70/+0x74 the stack bounds, +0x100 the
//! thread object, +0x10C the processor number. The thread object starts
//! with a dispatcher header of type 6 and holds the stack at +0x5C/+0x60,
//! TLS at +0x68, the thread id at +0x14C, the start address at +0x150 and
//! the last error at +0x160.

use super::objects::{self, KObj};
use super::*;
use std::sync::Arc;
use xenon_rt::Event;

pub struct ThreadInfo {
    /// Runtime thread id (for suspend and resume).
    pub id: u32,
    /// Processor control region (r13).
    pub pcr: u32,
    /// The name the title gave the thread, if it named it (see
    /// [`name_thread`]).
    pub name: Option<String>,
}

/// Thread object fields: the dispatcher header's signal state (1 once the
/// thread ended), the thread id (the runtime's) and the start address.
const SIGNAL_STATE: u32 = 4;
const THREAD_ID: u32 = 0x14C;
const START_ADDRESS: u32 = 0x150;
/// Thread object field: the thread's TLS block, the executable's TLS data
/// followed by one word per dynamic slot.
const TLS_BLOCK: u32 = 0x68;

/// A guest thread as the host's thread report names it.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    /// Runtime thread id.
    pub id: u32,
    /// Where it started.
    pub entry: u32,
    /// The name the title gave it.
    pub name: Option<String>,
    /// Whether it has ended.
    pub ended: bool,
}

/// Every guest thread started so far, or `None` while the thread table
/// stays locked (see [`lock_briefly`]).
pub fn summaries(rt: &Runtime) -> Option<Vec<Summary>> {
    let threads = lock_briefly(&k().threads)?;
    let mut v: Vec<Summary> = threads
        .iter()
        .map(|(&kthread, t)| Summary {
            id: t.id,
            entry: rt.mem.read_u32(kthread + START_ADDRESS),
            name: t.name.clone(),
            ended: rt.mem.read_u32(kthread + SIGNAL_STATE) == 1,
        })
        .collect();
    v.sort_by_key(|s| s.id);
    Some(v)
}

/// Records the name a title gives guest thread `id` (`u32::MAX`: the
/// calling thread, as the debugger convention has it).
pub fn name_thread(rt: &Runtime, c: &Context, id: u32, name: String) {
    let id = if id == u32::MAX {
        rt.mem.read_u32(current(rt, c) + THREAD_ID)
    } else {
        id
    };
    // Id 0 is no guest thread: a callback context's thread object has it
    // (see new_context), and so does a thread create() is still setting
    // up, which would take the callback's name.
    if id == 0 {
        return;
    }
    let mut threads = k().threads.lock().unwrap();
    if let Some(t) = threads.values_mut().find(|t| t.id == id) {
        t.name = Some(name);
    }
}

/// Hardware thread (0..5) for a processor mask: its highest bit, as the
/// console's kernel picks it; 0 for an empty mask.
pub fn cpu_for_mask(mask: u32) -> u8 {
    match mask & 0x3F {
        0 => 0,
        m => (31 - m.leading_zeros()) as u8,
    }
}

/// Records which hardware thread a thread runs on, in its thread object
/// (+0xBF) and control region (+0x10C), where titles read it.
pub fn set_cpu(rt: &Runtime, kthread: u32, pcr: u32, cpu: u8) {
    rt.mem.write_u8(kthread + 0xBF, cpu);
    rt.mem.write_u8(pcr + 0x10C, cpu);
}

/// Size of the guest stack frame padding left above the first frame;
/// some code writes a little past its caller's frame.
const STACK_PAD: u32 = 0x100;

/// Allocates a thread's stack, control region, thread object and TLS, and
/// returns a context ready to run on it.
pub fn new_context(rt: &Runtime, stack_size: u32) -> (Context, u32) {
    let kx = k();
    let size = (stack_size.max(64 << 10) + 0xFFFF) & !0xFFFF;
    let (stack, reused) = kx
        .virt
        .lock()
        .unwrap()
        .alloc(size, 0x1_0000)
        .expect("no memory for a guest stack");
    if reused {
        fill(rt, stack, size, 0);
    }
    let pcr = kx.pool_alloc(rt, 0x2D8);
    let kthread = kx.pool_alloc(rt, 0xAB0);
    let (raw, data_size, raw_size) = kx.tls_data;
    let tls = kx.pool_alloc(rt, data_size + kx.tls_slots * 4);
    if raw_size > 0 {
        let mut b = vec![0; raw_size as usize];
        rt.mem.read_bytes(raw, &mut b);
        rt.mem.write_bytes(tls, &b);
    }
    let top = stack + size;
    if std::env::var_os("XENON_TRACE_STACKS").is_some() {
        crate::log(&format!(
            "[thread] stack {stack:#x}..{top:#x} reused {reused}"
        ));
    }
    rt.mem.write_u32(pcr, tls);
    rt.mem.write_u32(pcr + 0x30, pcr);
    rt.mem.write_u32(pcr + 0x70, top);
    rt.mem.write_u32(pcr + 0x74, stack);
    rt.mem.write_u32(pcr + 0x100, kthread);
    rt.mem.write_u8(kthread, 6);
    rt.mem.write_u32(kthread + 0x5C, top);
    rt.mem.write_u32(kthread + 0x60, stack);
    rt.mem.write_u32(kthread + TLS_BLOCK, tls);
    let mut c = Context::new();
    c.r[1] = (top - STACK_PAD) as u64;
    c.r[13] = pcr as u64;
    rt.object(kthread, || KObj::Thread(Event::new(true, false)));
    (c, kthread)
}

/// The thread object of the calling guest thread.
pub fn current(rt: &Runtime, c: &Context) -> u32 {
    rt.mem.read_u32(c.r[13] as u32 + 0x100)
}

/// Where the thread object keeps the thread's last error: the console's
/// place, which titles' own GetLastError reads directly.
const LAST_ERROR: u32 = 0x160;

/// The calling thread's last error (GetLastError, WSAGetLastError).
pub fn last_error(rt: &Runtime, c: &Context) -> u32 {
    rt.mem.read_u32(current(rt, c) + LAST_ERROR)
}

/// Sets the calling thread's last error. The console keeps one per thread
/// for system and socket errors alike, so WSASetLastError sets this too.
pub fn set_last_error(rt: &Runtime, c: &Context, code: u32) {
    rt.mem.write_u32(current(rt, c) + LAST_ERROR, code);
}

/// Starts a guest thread at `entry`; returns (handle, thread object).
pub fn create(
    rt: &Runtime,
    stack: u32,
    entry: u32,
    r3: u32,
    r4: u32,
    suspended: bool,
    cpu: u8,
) -> (u32, u32) {
    let kx = k();
    let (mut c, kthread) = new_context(rt, if stack == 0 { kx.default_stack } else { stack });
    set_cpu(rt, kthread, c.r[13] as u32, cpu);
    c.r[3] = r3 as u64;
    c.r[4] = r4 as u64;
    rt.mem.write_u32(kthread + START_ADDRESS, entry);
    kx.threads.lock().unwrap().insert(
        kthread,
        ThreadInfo {
            id: 0,
            pcr: c.r[13] as u32,
            name: None,
        },
    );
    // Started suspended so the id is recorded before the first instruction.
    let id = rt.spawn(entry, c, true);
    rt.mem.write_u32(kthread + THREAD_ID, id);
    kx.threads.lock().unwrap().get_mut(&kthread).unwrap().id = id;
    if !suspended {
        rt.resume(id);
    }
    let handle = kx.add_handle(Handle::Object(kthread));
    // The thread object is signalled when the thread ends.
    let rt2 = crate::runtime();
    std::thread::Builder::new()
        .name(format!("watch-{id}"))
        .spawn(move || {
            let code = rt2.join(id);
            finished(&rt2, kthread, code as u32);
        })
        .expect("cannot start a host thread");
    (handle, kthread)
}

/// Ended threads, for the memory line of the run log.
pub static ENDED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn finished(rt: &Runtime, kthread: u32, code: u32) {
    rt.mem.write_u32(kthread + 0x140, code);
    rt.mem.write_u32(kthread + SIGNAL_STATE, 1);
    // The stack and TLS block go back to their heaps: no guest code runs on
    // them again. The thread object and control region stay, since handles
    // and affinity calls can still reach them.
    let kx = k();
    kx.virt
        .lock()
        .unwrap()
        .free(rt.mem.read_u32(kthread + 0x60));
    kx.pool
        .lock()
        .unwrap()
        .free(rt.mem.read_u32(kthread + TLS_BLOCK));
    ENDED.fetch_add(1, Ordering::Relaxed);
    if let KObj::Thread(e) = &*objects::get(rt, kthread) {
        e.set();
    }
}

fn thread_of(rt: &Runtime, c: &Context, handle: u32) -> Option<u32> {
    if handle == CURRENT_THREAD {
        return Some(current(rt, c));
    }
    match k().handle(handle)? {
        Handle::Object(a) => Some(a),
        _ => None,
    }
}

pub fn ex_create_thread(rt: &Runtime, c: &mut Context) {
    let (handle_out, stack, id_out, startup, start, ctx, flags) = (
        arg(rt, c, 0),
        arg(rt, c, 1),
        arg(rt, c, 2),
        arg(rt, c, 3),
        arg(rt, c, 4),
        arg(rt, c, 5),
        arg(rt, c, 6),
    );
    // With a startup routine the thread runs startup(start, context).
    let (entry, r3, r4) = if startup != 0 {
        (startup, start, ctx)
    } else {
        (start, ctx, 0)
    };
    // The top byte of the flags is the processor mask.
    let (h, kthread) = create(
        rt,
        stack,
        entry,
        r3,
        r4,
        flags & 1 != 0,
        cpu_for_mask(flags >> 24),
    );
    if handle_out != 0 {
        rt.mem.write_u32(handle_out, h);
    }
    if id_out != 0 {
        rt.mem
            .write_u32(id_out, rt.mem.read_u32(kthread + THREAD_ID));
    }
    ret(c, STATUS_SUCCESS);
}

pub fn ex_terminate_thread(rt: &Runtime, c: &mut Context) {
    // shortcut: the host thread parks instead of unwinding the guest stack;
    // upgrade when a title ends and recreates many threads.
    finished(rt, current(rt, c), arg(rt, c, 0));
    loop {
        std::thread::park();
    }
}

pub fn nt_resume_thread(rt: &Runtime, c: &mut Context) {
    let (h, out) = (arg(rt, c, 0), arg(rt, c, 1));
    let Some(t) = thread_of(rt, c, h) else {
        return ret(c, STATUS_INVALID_HANDLE);
    };
    let prev = resume(rt, t);
    if out != 0 {
        rt.mem.write_u32(out, prev);
    }
    ret(c, STATUS_SUCCESS);
}

fn resume(rt: &Runtime, kthread: u32) -> u32 {
    let id = k().threads.lock().unwrap().get(&kthread).map(|t| t.id);
    id.map_or(0, |id| rt.resume(id))
}

pub fn ke_resume_thread(rt: &Runtime, c: &mut Context) {
    let prev = resume(rt, arg(rt, c, 0));
    ret(c, prev);
}

/// (thread object, processor mask, previous mask out): moves the thread to
/// the mask's processor and answers the previous mask.
pub fn ke_set_affinity_thread(rt: &Runtime, c: &mut Context) {
    let (t, mask, out) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2));
    let prev = 1u32 << rt.mem.read_u8(t + 0xBF).min(5);
    if let Some(pcr) = k().threads.lock().unwrap().get(&t).map(|i| i.pcr) {
        set_cpu(rt, t, pcr, cpu_for_mask(mask));
    }
    if out != 0 {
        rt.mem.write_u32(out, prev);
    }
    ret(c, prev);
}

/// The base priority increment of a thread at normal priority.
const NORMAL_PRIORITY: u32 = 0;

/// Priorities are not kept: host threads all run at one priority, so the
/// previous priority is always normal.
pub fn ke_set_base_priority_thread(_: &Runtime, c: &mut Context) {
    ret(c, NORMAL_PRIORITY);
}

/// Every thread reports normal priority (see [`ke_set_base_priority_thread`]).
pub fn ke_query_base_priority_thread(_: &Runtime, c: &mut Context) {
    ret(c, NORMAL_PRIORITY);
}

pub fn ke_set_disable_boost_thread(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

/// The process type of a title.
const TITLE_PROCESS: u32 = 1;

/// Always a title process: a title's graphics runtime picks its code paths
/// by this, and the ones for a title are those that work here.
pub fn ke_get_current_process_type(_: &Runtime, c: &mut Context) {
    ret(c, TITLE_PROCESS);
}

/// Ignored, so [`ke_get_current_process_type`] keeps answering a title.
pub fn ke_set_current_process_type(_: &Runtime, _: &mut Context) {}

/// A zero delay: yields with the same backoff as [`ke_delay_execution_thread`].
pub fn nt_yield_execution(_: &Runtime, c: &mut Context) {
    yield_thread();
    ret(c, STATUS_SUCCESS);
}

// ---- deferred procedure calls ----------------------------------------------

/// KDPC fields: the object type (16 bits), the inserted and target
/// processor numbers (a byte each), a list entry, then the routine, its
/// context and the two system arguments.
const DPC_OBJECT: u16 = 19;
const DPC_INSERTED_NUMBER: u32 = 0x2;
const DPC_TARGET_NUMBER: u32 = 0x3;
const DPC_LIST_ENTRY: u32 = 0x4;
const LIST_ENTRY_SIZE: u32 = 8;
const DPC_ROUTINE: u32 = 0xC;
const DPC_CONTEXT: u32 = 0x10;
const DPC_ARGUMENT1: u32 = 0x14;
const DPC_ARGUMENT2: u32 = 0x18;

/// (dpc, routine, context)
pub fn ke_initialize_dpc(rt: &Runtime, c: &mut Context) {
    let (dpc, routine, context) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2));
    rt.mem.write_u16(dpc, DPC_OBJECT);
    rt.mem.write_u8(dpc + DPC_INSERTED_NUMBER, 0);
    rt.mem.write_u8(dpc + DPC_TARGET_NUMBER, 0);
    fill(rt, dpc + DPC_LIST_ENTRY, LIST_ENTRY_SIZE, 0);
    rt.mem.write_u32(dpc + DPC_ROUTINE, routine);
    rt.mem.write_u32(dpc + DPC_CONTEXT, context);
    rt.mem.write_u32(dpc + DPC_ARGUMENT1, 0);
    rt.mem.write_u32(dpc + DPC_ARGUMENT2, 0);
}

/// (dpc, argument 1, argument 2) -> inserted: runs
/// routine(dpc, context, argument 1, argument 2) before returning, on the
/// calling thread's stack and control region, and answers 1.
///
/// The console runs the routine later, at dispatch level on the target
/// processor. Running it at once is as good for a routine that only
/// records its argument and sets an event, which is all the new title's
/// routine does. shortcut: a routine that takes a lock its inserter holds
/// would deadlock, and one that must run after the inserter returns would
/// run too early; queue DPCs to a host thread per processor when a title
/// needs that.
///
/// Argument 1 may be an address in the `0xC0000000` view of physical
/// memory, which a worker thread reads later. Guest memory folds that view
/// (and `0xE0000000`) onto `0xA0000000`, so it is passed on unchanged.
pub fn ke_insert_queue_dpc(rt: &Runtime, c: &mut Context) {
    let (dpc, arg1, arg2) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2));
    let routine = rt.mem.read_u32(dpc + DPC_ROUTINE);
    assert!(routine != 0, "DPC {dpc:#010x} inserted without a routine");
    rt.mem.write_u32(dpc + DPC_ARGUMENT1, arg1);
    rt.mem.write_u32(dpc + DPC_ARGUMENT2, arg2);
    let mut own = c.clone();
    own.r[3] = dpc as u64;
    own.r[4] = rt.mem.read_u32(dpc + DPC_CONTEXT) as u64;
    own.r[5] = arg1 as u64;
    own.r[6] = arg2 as u64;
    rt.call(&mut own, routine);
    ret(c, 1);
}

/// Converts a kernel timeout (100 ns units; negative is relative, positive
/// absolute system time; null pointer waits forever).
pub fn timeout(rt: &Runtime, p: u32) -> Option<std::time::Duration> {
    if p == 0 {
        return None;
    }
    let v = rt.mem.read_u64(p) as i64;
    let ticks = if v < 0 {
        v.unsigned_abs()
    } else {
        (v as u64).saturating_sub(rtl::system_time())
    };
    Some(std::time::Duration::from_nanos(ticks.saturating_mul(100)))
}

/// What a zero delay does after `run` back-to-back zero delays on one thread:
/// yield for the first few so short waits stay fast, then sleep briefly so a
/// guest polling loop stops burning a whole core.
fn zero_delay_sleep(run: u32) -> Option<std::time::Duration> {
    (run >= 64).then(|| std::time::Duration::from_micros(200))
}

thread_local! {
    /// This thread's back-to-back zero delays and when the last one was.
    static RUN: std::cell::Cell<(u32, Option<std::time::Instant>)> =
        const { std::cell::Cell::new((0, None)) };
}

/// A zero delay: counts it into [`RUN`] and yields or sleeps by
/// [`zero_delay_sleep`].
fn yield_thread() {
    let now = std::time::Instant::now();
    let (run, last) = RUN.get();
    // A gap means the thread did real work in between: start over.
    let run = match last {
        Some(t) if now - t < std::time::Duration::from_millis(2) => run.saturating_add(1),
        _ => 0,
    };
    RUN.set((run, Some(now)));
    match zero_delay_sleep(run) {
        Some(d) => std::thread::sleep(d),
        None => std::thread::yield_now(),
    }
}

pub fn ke_delay_execution_thread(rt: &Runtime, c: &mut Context) {
    match timeout(rt, arg(rt, c, 2)) {
        Some(d) if !d.is_zero() => {
            RUN.set((0, None));
            std::thread::sleep(d)
        }
        _ => yield_thread(),
    }
    ret(c, STATUS_SUCCESS);
}

pub fn ke_tls_alloc(_: &Runtime, c: &mut Context) {
    let mut used = k().tls_used.lock().unwrap();
    let n = k().tls_slots as usize;
    used.resize(n, false);
    match used.iter().position(|u| !u) {
        Some(i) => {
            used[i] = true;
            ret(c, i as u32)
        }
        None => ret(c, u32::MAX),
    }
}

pub fn ke_tls_free(rt: &Runtime, c: &mut Context) {
    let i = arg(rt, c, 0) as usize;
    let mut used = k().tls_used.lock().unwrap();
    let ok = used.get(i).copied().unwrap_or(false);
    if ok {
        used[i] = false;
    }
    ret(c, ok as u32);
}

/// The address of dynamic TLS slot `i` of the calling thread. Found from
/// its thread object, not the thread table, so the contexts that run
/// callbacks (see [`new_context`]), which are in no table, have slots too.
fn slot(rt: &Runtime, c: &Context, i: u32) -> Option<u32> {
    let base = rt.mem.read_u32(current(rt, c) + TLS_BLOCK) + k().tls_data.1;
    (i < k().tls_slots).then_some(base + 4 * i)
}

pub fn ke_tls_get_value(rt: &Runtime, c: &mut Context) {
    let v = slot(rt, c, arg(rt, c, 0)).map_or(0, |a| rt.mem.read_u32(a));
    ret(c, v);
}

pub fn ke_tls_set_value(rt: &Runtime, c: &mut Context) {
    let ok = slot(rt, c, arg(rt, c, 0))
        .map(|a| rt.mem.write_u32(a, arg(rt, c, 1)))
        .is_some();
    ret(c, ok as u32);
}

/// Shared by the main thread start in `lib.rs`.
pub fn register_main(rt: &Arc<Runtime>, entry: u32) -> u32 {
    create(rt, k().default_stack, entry, 0, 0, false, 0).1
}

#[cfg(test)]
mod tests {
    use super::zero_delay_sleep;

    #[test]
    fn zero_delay_yields_then_sleeps() {
        assert_eq!(zero_delay_sleep(0), None);
        assert_eq!(zero_delay_sleep(63), None);
        let d = zero_delay_sleep(64).unwrap();
        assert!(!d.is_zero() && d.as_millis() < 1);
        assert_eq!(zero_delay_sleep(u32::MAX), Some(d));
    }
}
