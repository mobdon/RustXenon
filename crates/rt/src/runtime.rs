//! Every guest call goes through one choke point so that hooks can override
//! any function by address, calls can be traced and budgeted, and suspend
//! requests take effect.
//!
//! Guest threads: each one runs on its own host thread at the same time as
//! the others (the console has three cores with two hardware threads each).
//! They share one [`Runtime`], so everything reachable from `&Runtime` is
//! safe to use from several threads. Set up functions and overrides first,
//! then call [`Runtime::share`] before starting threads.

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::cpu::ThreadSlot;
use crate::thread::{self, GuestThread};
use crate::{Context, GuestMemory};

/// A recompiled (or hand-written override) guest function.
pub type GuestFn = fn(&Runtime, &mut Context);

/// Host stack for each guest thread, and for each host thread that runs
/// guest callbacks. Recompiled code nests host calls as deep as the guest
/// does, with larger frames; the guest's own stack lives in guest memory.
pub const THREAD_STACK: usize = 16 << 20;

/// Name of a guest thread's host thread, before its thread id: what a
/// report reads to tell guest threads from the host's own.
pub const GUEST_THREAD_PREFIX: &str = "guest-";

/// Largest flat call table, in slots (8 bytes each): 128 MB of host memory,
/// 64 MB of guest code. A larger span keeps the hash maps only.
const MAX_SLOTS: usize = 16 << 20;

pub struct Runtime {
    pub mem: GuestMemory,
    /// Game functions by guest address.
    functions: HashMap<u32, GuestFn>,
    /// Overrides installed by hooks; checked before `functions`.
    overrides: HashMap<u32, GuestFn>,
    /// Flat copy of both maps over the span of `functions`, one slot per
    /// instruction from `table_base`, built by [`Runtime::share`]. Overrides
    /// are already merged in, so a call is one index. Calls outside the span
    /// (or before `share`) use the maps.
    table: Vec<Option<GuestFn>>,
    table_base: u32,
    /// A guest thread stops with a panic once it has made more calls than
    /// this (counted in [`Context::calls`]); catches runaway loops in tests.
    pub call_budget: u64,
    /// Called before every guest call with the caller's context and target.
    /// Mutable only so the hook can fill [`Context::host`].
    pub trace: Option<fn(&mut Context, u32)>,
    /// When set, `trace` runs only for targets in this inclusive range
    /// (the import thunks) and other calls skip the checked path. Calls
    /// that take the checked path anyway (before [`Runtime::share`], or
    /// with `after` or a call budget set) still trace every target.
    pub trace_imports: Option<(u32, u32)>,
    /// Called after every guest call returns (not when it unwinds), with
    /// the callee's context and the target; for timing calls.
    pub after: Option<fn(&Context, u32)>,
    /// Device registers the host acts on: a byte-reversed word store
    /// ([`Runtime::write_u32_rev`], how titles write registers) into this
    /// inclusive range also goes to `mmio_write`.
    pub mmio_range: (u32, u32),
    /// Called after such a store with its address and the value the device
    /// reads (the register is little-endian, so the store's operand).
    pub mmio_write: Option<fn(&Runtime, u32, u32)>,
    /// Whether a call must check `trace`, `after` or `call_budget`. Set by
    /// [`Runtime::share`] (the fields cannot change after it); true before,
    /// so calls on an unshared runtime always check.
    slow: bool,
    threads: Mutex<HashMap<u32, Arc<GuestThread>>>,
    next_thread: AtomicU32,
    /// Host-side objects (locks, events, semaphores) by guest address.
    objects: Mutex<HashMap<u32, Arc<dyn Any + Send + Sync>>>,
    me: OnceLock<Weak<Runtime>>,
}

impl Runtime {
    pub fn new(mem: GuestMemory) -> Self {
        Self {
            mem,
            functions: HashMap::new(),
            overrides: HashMap::new(),
            table: Vec::new(),
            table_base: 0,
            call_budget: u64::MAX,
            trace: None,
            trace_imports: None,
            after: None,
            mmio_range: (1, 0),
            mmio_write: None,
            slow: true,
            threads: Mutex::new(HashMap::new()),
            next_thread: AtomicU32::new(1),
            objects: Mutex::new(HashMap::new()),
            me: OnceLock::new(),
        }
    }

    /// A byte-reversed word store (`stwbrx`): the bytes land in memory, and
    /// a store into `mmio_range` also reaches `mmio_write`, for registers
    /// that act on a write instead of only holding a value.
    #[inline]
    pub fn write_u32_rev(&self, addr: u32, v: u32) {
        self.mem.write_u32(addr, v.swap_bytes());
        if let Some(f) = self.mmio_write {
            if (self.mmio_range.0..=self.mmio_range.1).contains(&addr) {
                f(self, addr, v);
            }
        }
    }

    /// Registers a recompiled function at its guest address.
    pub fn register(&mut self, addr: u32, f: GuestFn) {
        self.functions.insert(addr, f);
    }

    /// The game function registered at `addr`, ignoring overrides: what a
    /// hook that wraps it calls.
    pub fn function(&self, addr: u32) -> Option<GuestFn> {
        self.functions.get(&addr).copied()
    }

    /// Replaces the function at `addr` with a hook.
    pub fn set_override(&mut self, addr: u32, f: GuestFn) {
        self.overrides.insert(addr, f);
    }

    /// Ends setup: the runtime moves behind an `Arc` so guest threads can
    /// share it. [`Runtime::spawn`] works only after this.
    pub fn share(mut self) -> Arc<Self> {
        self.build_table();
        self.slow = (self.trace.is_some() && self.trace_imports.is_none())
            || self.after.is_some()
            || self.call_budget != u64::MAX;
        let rt = Arc::new(self);
        rt.me.set(Arc::downgrade(&rt)).unwrap();
        rt
    }

    fn build_table(&mut self) {
        let (Some(&lo), Some(&hi)) = (self.functions.keys().min(), self.functions.keys().max())
        else {
            return;
        };
        let lo = lo & !3;
        let slots = ((hi - lo) / 4) as usize + 1;
        if slots > MAX_SLOTS {
            return;
        }
        let mut t = vec![None; slots];
        for (&a, &f) in &self.functions {
            if a & 3 == 0 && (lo..=hi).contains(&a) {
                t[((a - lo) / 4) as usize] = Some(f);
            }
        }
        // Overrides last, so they win.
        for (&a, &f) in &self.overrides {
            if a & 3 == 0 && (lo..=hi).contains(&a) {
                t[((a - lo) / 4) as usize] = Some(f);
            }
        }
        self.table = t;
        self.table_base = lo;
    }

    /// Host memory used by the flat call table, in bytes (0 before
    /// [`Runtime::share`]). Fixed for the run.
    pub fn table_bytes(&self) -> usize {
        self.table.len() * std::mem::size_of::<Option<GuestFn>>()
    }

    #[inline]
    fn lookup(&self, addr: u32) -> Option<GuestFn> {
        let i = addr.wrapping_sub(self.table_base) as usize / 4;
        if addr & 3 == 0 && i < self.table.len() {
            return self.table[i];
        }
        self.lookup_maps(addr)
    }

    /// [`Runtime::lookup`] outside the flat table (import thunks, or before
    /// `share`): out of line so the table path stays inline in the call.
    #[inline(never)]
    fn lookup_maps(&self, addr: u32) -> Option<GuestFn> {
        self.overrides
            .get(&addr)
            .or_else(|| self.functions.get(&addr))
            .copied()
    }

    /// Calls the guest function at `addr`. Panics with the address if nothing
    /// is registered there, so an unbuilt range reports where it was reached.
    ///
    /// Inlined into every generated call site, so it holds only the branch;
    /// both bodies stay out of line to keep game crates small.
    #[inline]
    pub fn call(&self, ctx: &mut Context, addr: u32) {
        ctx.calls += 1;
        if self.slow {
            self.call_checked(ctx, addr)
        } else {
            self.call_fast(ctx, addr)
        }
    }

    /// [`Runtime::call`] without budget or `after`, and with `trace` only
    /// for imports ([`Runtime::trace_imports`]).
    #[inline(never)]
    fn call_fast(&self, ctx: &mut Context, addr: u32) {
        if let Some(trace) = self.trace {
            if self.is_traced_import(addr) {
                trace(ctx, addr);
            }
        }
        thread::checkpoint(ctx);
        let Some(f) = self.lookup(addr) else {
            self.missing(ctx, addr, self.is_traced_import(addr))
        };
        f(self, ctx);
    }

    /// Whether [`Runtime::call_fast`] traces a call to `addr`: one into the
    /// [`Runtime::trace_imports`] range (when `trace` is set).
    #[inline]
    fn is_traced_import(&self, addr: u32) -> bool {
        self.trace_imports
            .is_some_and(|(lo, hi)| addr.wrapping_sub(lo) <= hi.wrapping_sub(lo))
    }

    /// [`Runtime::call`] with the budget, `trace` and `after` checks.
    #[inline(never)]
    fn call_checked(&self, ctx: &mut Context, addr: u32) {
        if ctx.calls > self.call_budget {
            over_budget(self.call_budget, addr);
        }
        if let Some(trace) = self.trace {
            trace(ctx, addr);
        }
        thread::checkpoint(ctx);
        let Some(f) = self.lookup(addr) else {
            self.missing(ctx, addr, true)
        };
        f(self, ctx);
        if let Some(after) = self.after {
            after(ctx, addr);
        }
    }

    /// Starts a guest thread running the function at `entry` with `ctx`
    /// (arguments in r3.., stack in r1, set up by the caller). It runs on its
    /// own host thread; a suspended thread waits for [`Runtime::resume`]
    /// before its first instruction. Returns the thread id.
    pub fn spawn(&self, entry: u32, mut ctx: Context, suspended: bool) -> u32 {
        let rt = self
            .me
            .get()
            .and_then(Weak::upgrade)
            .expect("Runtime::share must be called before starting guest threads");
        let id = self.next_thread.fetch_add(1, Ordering::Relaxed);
        let t = Arc::new(GuestThread::new(id, suspended as u32));
        let t2 = t.clone();
        let handle = std::thread::Builder::new()
            .name(format!("{GUEST_THREAD_PREFIX}{id}"))
            .stack_size(THREAD_STACK)
            .spawn(move || {
                let _exit = thread::enter(t2.clone());
                // `t2` lives as long as `ctx`, so the slot stays valid.
                ctx.thread = ThreadSlot::new(Arc::as_ptr(&t2).cast());
                ctx.host = ThreadSlot::NULL;
                thread::checkpoint(&ctx);
                rt.call(&mut ctx, entry);
                thread::finish(ctx.r[3]);
            })
            .expect("cannot start a host thread");
        t.set_handle(handle);
        self.threads.lock().unwrap().insert(id, t);
        id
    }

    fn thread(&self, id: u32) -> Arc<GuestThread> {
        self.threads
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .unwrap_or_else(|| panic!("no guest thread {id}"))
    }

    /// Waits for guest thread `id` to return and gives its exit value (r3).
    /// A panic in that thread continues in the caller.
    pub fn join(&self, id: u32) -> u64 {
        self.thread(id).join()
    }

    /// Raises the suspend count of thread `id`; returns the previous count.
    /// The thread stops at its next guest call (or before its first
    /// instruction), not mid-function.
    pub fn suspend(&self, id: u32) -> u32 {
        self.thread(id).suspend()
    }

    /// Lowers the suspend count; the thread continues when it reaches zero.
    /// Returns the previous count.
    pub fn resume(&self, id: u32) -> u32 {
        self.thread(id).resume()
    }

    /// Id of the guest thread running on this host thread (`None` on a host
    /// thread the runtime did not start).
    pub fn current_thread() -> Option<u32> {
        thread::current_id()
    }

    /// The host-side object for the guest object at `addr`, made by `make`
    /// the first time. Panics if a different kind of object is already there.
    pub fn object<T: Any + Send + Sync>(&self, addr: u32, make: impl FnOnce() -> T) -> Arc<T> {
        let obj = self
            .objects
            .lock()
            .unwrap()
            .entry(addr)
            .or_insert_with(|| Arc::new(make()))
            .clone();
        obj.downcast()
            .unwrap_or_else(|_| panic!("guest object at {addr:#010x} has another type"))
    }

    /// The object at `addr` if one exists and has type `T`; creates nothing.
    pub fn find_object<T: Any + Send + Sync>(&self, addr: u32) -> Option<Arc<T>> {
        let obj = self.objects.lock().unwrap().get(&addr)?.clone();
        obj.downcast().ok()
    }

    /// Forgets the object at `addr` (the guest freed or reinitialised it).
    pub fn drop_object(&self, addr: u32) {
        self.objects.lock().unwrap().remove(&addr);
    }

    /// A trap instruction (`tw`, `td`, `twi`, `tdi`) whose condition held.
    /// Games use these for assertions, so stop with the address and what
    /// kind of trap it is.
    #[cold]
    pub fn trap(&self, _ctx: &mut Context, pc: u32) -> ! {
        let word = self.mem.readable(pc, 4).then(|| self.mem.read_u32(pc));
        panic!(
            "guest trap at {pc:#010x} ({})",
            word.map_or("trap", trap_kind)
        );
    }

    /// `sc`. Titles reach the kernel through imports, not system calls.
    #[cold]
    pub fn syscall(&self, _ctx: &mut Context, pc: u32) -> ! {
        panic!("guest system call instruction at {pc:#010x}");
    }

    /// An instruction the translator does not know. Generated code still
    /// compiles; reaching it stops with the address and the word.
    #[cold]
    pub fn unknown(&self, _ctx: &mut Context, pc: u32, word: u32) -> ! {
        panic!("untranslated instruction {word:#010x} at {pc:#010x}");
    }

    /// Stops at a call or jump to `addr` where no function is registered,
    /// naming the target, where it lies and the link register. The trace
    /// hook sees the call first unless it already has (`traced`), so a stop
    /// report built from the hook's records describes this call, not the
    /// thread's last import.
    #[cold]
    #[inline(never)]
    fn missing(&self, ctx: &mut Context, addr: u32, traced: bool) -> ! {
        if let (false, Some(trace)) = (traced, self.trace) {
            trace(ctx, addr);
        }
        // A branch past a function's known blocks lands here as well as a
        // call, so the link register is the call site only for bl and bctrl.
        panic!(
            "no guest function at {addr:#010x}{}; {}; lr {:#010x} (just past the call \
             for bl or bctrl; after a tail jump, where the jumping function returns to)",
            wild_hint(addr),
            self.whereabouts(addr),
            ctx.lr as u32
        )
    }

    /// Where `addr`, a target with no function, lies against the registered
    /// function starts. The runtime keeps starts, not sizes, so an address
    /// past a start may be inside that function or in a gap after it.
    fn whereabouts(&self, addr: u32) -> String {
        if addr & 3 != 0 {
            return "not word aligned, so not code: a corrupted pointer".into();
        }
        let starts = self.functions.keys().copied();
        let (Some(lo), Some(hi)) = (starts.clone().min(), starts.clone().max()) else {
            return "no recompiled functions".into();
        };
        if !(lo..=hi).contains(&addr) {
            return format!(
                "outside the recompiled function starts {lo:#010x}..={hi:#010x}: \
                 a corrupted pointer, or code that was not recompiled"
            );
        }
        let start = starts.filter(|&a| a <= addr).max().unwrap_or(lo);
        format!(
            "{:#x} bytes past the function start {start:#010x}: if this is code, a start \
             analysis missed (add it to [functions] extra in hooks.toml), else a corrupted \
             pointer",
            addr - start
        )
    }

    /// Time base (`mftb`), ticking at the console's 49.875 MHz.
    pub fn timebase(&self) -> u64 {
        use std::time::Instant;
        static START: OnceLock<Instant> = OnceLock::new();
        let t = START.get_or_init(Instant::now).elapsed();
        (t.as_nanos() * 49_875 / 1_000_000) as u64
    }
}

#[cold]
#[inline(never)]
fn over_budget(budget: u64, addr: u32) -> ! {
    panic!("guest thread used its call budget of {budget} at {addr:#010x}")
}

/// A call target that is really a common instruction word means code bytes
/// were read as a pointer: an overwritten function pointer or a stale object.
pub fn wild_hint(addr: u32) -> String {
    let what = match addr {
        a if a >> 16 == 0x9421 => "stwu r1,-n(r1), a function's first instruction",
        0x7D88_02A6 => "mflr r12, a function's first instruction",
        0x7C08_02A6 => "mflr r0",
        0x4E80_0020 => "blr",
        0x6000_0000 => "nop",
        _ => return String::new(),
    };
    format!(
        " (that is the instruction {what}, not an address: look for an overwritten function pointer or a stale object)"
    )
}

/// What a trap instruction word is for. Compilers emit `twi 31` (trap
/// always) as a debug break after a failed check, and `twllei rX, 0`
/// (`twi 6, rX, 0`) before an integer divide.
pub fn trap_kind(word: u32) -> &'static str {
    const TWI: u32 = 3;
    match (word >> 26, (word >> 21) & 31) {
        (_, 31) => "debug break",
        (TWI, 6) if word & 0xFFFF == 0 => "divide by zero",
        _ => "condition trap",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trap_kinds() {
        assert_eq!(trap_kind(0x0FE0_0016), "debug break"); // twi 31, r0, 0x16
        assert_eq!(trap_kind(0x7FE0_0008), "debug break"); // tw 31, r0, r0
        assert_eq!(trap_kind(0x0CCB_0000), "divide by zero"); // twllei r11, 0
        assert_eq!(trap_kind(0x0CCB_0001), "condition trap");
        assert_eq!(trap_kind(0x0D8B_0000), "condition trap"); // twi 12, r11, 0
    }

    fn add_one(_: &Runtime, c: &mut Context) {
        c.r[3] += 1;
    }
    fn add_ten(_: &Runtime, c: &mut Context) {
        c.r[3] += 10;
    }

    #[test]
    fn override_wins() {
        let mut rt = Runtime::new(GuestMemory::new(16));
        let mut c = Context::new();
        rt.register(0x8200_0000, add_one);
        rt.call(&mut c, 0x8200_0000);
        assert_eq!(c.r[3], 1);
        rt.set_override(0x8200_0000, add_ten);
        rt.call(&mut c, 0x8200_0000);
        assert_eq!(c.r[3], 11);
        // The wrapped function stays reachable for the hook.
        (rt.function(0x8200_0000).unwrap())(&rt, &mut c);
        assert_eq!(c.r[3], 12);
        assert!(rt.function(0x8200_0004).is_none());
    }

    /// A byte-reversed store lands reversed, and inside `mmio_range` also
    /// reaches the hook with the operand.
    #[test]
    fn reversed_stores_into_the_device_range_reach_the_hook() {
        use std::sync::atomic::AtomicU64;
        static SEEN: AtomicU64 = AtomicU64::new(0);
        fn seen(_: &Runtime, addr: u32, v: u32) {
            SEEN.store((addr as u64) << 32 | v as u64, Ordering::Relaxed);
        }
        let mut rt = Runtime::new(GuestMemory::new(0x3000));
        rt.mmio_range = (0x2000, 0x2fff);
        rt.mmio_write = Some(seen);
        rt.write_u32_rev(0x1ffc, 0x1122_3344);
        assert_eq!(SEEN.load(Ordering::Relaxed), 0, "outside the range");
        assert_eq!(rt.mem.read_u32(0x1ffc), 0x4433_2211);
        rt.write_u32_rev(0x2ffc, 1 << 5);
        assert_eq!(SEEN.load(Ordering::Relaxed), 0x2ffc << 32 | 1 << 5);
        assert_eq!(rt.mem.read_u32(0x2ffc), (1u32 << 5).swap_bytes());
    }

    /// With `trace_imports` set, only calls into that range reach the hook.
    #[test]
    fn trace_imports_limits_the_hook_to_imports() {
        fn count(c: &mut Context, addr: u32) {
            c.r[30] += 1;
            c.r[31] = addr as u64;
        }
        let mut rt = Runtime::new(GuestMemory::new(16));
        rt.register(0x8200_0000, add_one);
        rt.set_override(0x9000_0010, add_ten);
        // Just outside and at both ends of the inclusive range.
        for a in [0x8FFF_FFFC, 0x9000_0000, 0x9000_0100, 0x9000_0104] {
            rt.set_override(a, add_one);
        }
        rt.trace = Some(count);
        rt.trace_imports = Some((0x9000_0000, 0x9000_0100));
        let rt = rt.share();
        let mut c = Context::new();
        rt.call(&mut c, 0x8200_0000);
        assert_eq!((c.r[3], c.r[30]), (1, 0));
        rt.call(&mut c, 0x9000_0010);
        assert_eq!((c.r[3], c.r[30], c.r[31]), (11, 1, 0x9000_0010));
        for (a, traced) in [
            (0x8FFF_FFFC, 1),
            (0x9000_0000, 2),
            (0x9000_0100, 3),
            (0x9000_0104, 3),
        ] {
            rt.call(&mut c, a);
            assert_eq!(c.r[30], traced, "{a:#010x}");
        }
    }

    #[test]
    fn shared_table_keeps_overrides_and_outside_calls() {
        let mut rt = Runtime::new(GuestMemory::new(16));
        rt.register(0x8200_0000, add_one);
        rt.register(0x8200_0010, add_one);
        rt.set_override(0x8200_0010, add_ten);
        // An override outside the recompiled span (an import thunk, say).
        rt.set_override(0x9000_0000, add_ten);
        let rt = rt.share();
        assert_eq!(rt.table_bytes(), 5 * 8);
        let mut c = Context::new();
        for a in [0x8200_0000, 0x8200_0010, 0x9000_0000] {
            rt.call(&mut c, a);
        }
        assert_eq!(c.r[3], 21);
        assert!(rt.lookup(0x8200_0004).is_none());
        assert!(rt.lookup(0x8200_0011).is_none());
    }

    #[test]
    #[should_panic(expected = "0x82001000")]
    fn missing_function_reports_address() {
        let rt = Runtime::new(GuestMemory::new(16));
        rt.call(&mut Context::new(), 0x8200_1000);
    }

    /// The text a call to `addr` stops with.
    fn stop_message(rt: &Runtime, c: &mut Context, addr: u32) -> String {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.call(c, addr)));
        *r.unwrap_err().downcast::<String>().unwrap()
    }

    /// A missing target names the link register and where it lies against
    /// the function starts: past one, outside them all, or not code at all.
    #[test]
    fn missing_function_names_the_link_register_and_where_it_lies() {
        let mut rt = Runtime::new(GuestMemory::new(16));
        rt.register(0x8200_0000, add_one);
        rt.register(0x8200_0100, add_one);
        let rt = rt.share();
        let mut c = Context::new();
        c.lr = 0x8200_0044;
        let past = stop_message(&rt, &mut c, 0x8200_0010);
        assert!(
            past.starts_with(
                "no guest function at 0x82000010; 0x10 bytes past the function start 0x82000000"
            ),
            "{past}"
        );
        assert!(past.contains("[functions] extra"), "{past}");
        assert!(past.contains("lr 0x82000044"), "{past}");
        // Below the first start and past the last one.
        for addr in [0x4000_0000, 0x8200_0104] {
            let outside = stop_message(&rt, &mut c, addr);
            assert!(
                outside.contains("outside the recompiled function starts 0x82000000..=0x82000100"),
                "{outside}"
            );
        }
        let odd = stop_message(&rt, &mut c, 0x8200_0002);
        assert!(odd.contains("not word aligned"), "{odd}");
    }

    /// The trace hook sees a missing target exactly once on either call
    /// path, so a stop report describes the failing call.
    #[test]
    fn missing_function_is_traced_once() {
        fn count(c: &mut Context, addr: u32) {
            c.r[30] += 1;
            c.r[31] = addr as u64;
        }
        let mut fast = Runtime::new(GuestMemory::new(16));
        fast.register(0x8200_0000, add_one);
        fast.trace = Some(count);
        fast.trace_imports = Some((0x9000_0000, 0x9000_0100));
        let fast = fast.share();
        // Game code (traced only by the stop) and the import range (traced
        // on the way in).
        for addr in [0x8200_0010, 0x9000_0010] {
            let mut c = Context::new();
            stop_message(&fast, &mut c, addr);
            assert_eq!((c.r[30], c.r[31]), (1, addr as u64), "{addr:#x}");
        }
        // The checked path (unshared here) traces every call on the way in.
        let mut checked = Runtime::new(GuestMemory::new(16));
        checked.register(0x8200_0000, add_one);
        checked.trace = Some(count);
        let mut c = Context::new();
        stop_message(&checked, &mut c, 0x8200_0010);
        assert_eq!((c.r[30], c.r[31]), (1, 0x8200_0010));
    }

    #[test]
    #[should_panic(expected = "no guest function at 0x9421fff8 (that is the instruction stwu")]
    fn instruction_as_address_is_named() {
        let rt = Runtime::new(GuestMemory::new(16));
        rt.call(&mut Context::new(), 0x9421_FFF8);
    }

    #[test]
    fn ordinary_address_gets_no_hint() {
        assert_eq!(wild_hint(0x8200_1000), "");
        assert!(wild_hint(0x7D88_02A6).contains("mflr r12"));
    }

    #[test]
    #[should_panic(expected = "call budget of 2 at 0x82000000")]
    fn call_budget_stops_a_runaway_thread() {
        let mut rt = Runtime::new(GuestMemory::new(16));
        rt.register(0x8200_0000, add_one);
        rt.call_budget = 2;
        let mut c = Context::new();
        for _ in 0..3 {
            rt.call(&mut c, 0x8200_0000);
        }
    }

    #[test]
    fn shared_runtime_keeps_hooks_and_budget() {
        use std::sync::atomic::AtomicU64;
        static SEEN: AtomicU64 = AtomicU64::new(0);
        fn before(_: &mut Context, _: u32) {
            SEEN.fetch_add(1, Ordering::Relaxed);
        }
        fn after(_: &Context, _: u32) {
            SEEN.fetch_add(100, Ordering::Relaxed);
        }
        let mut rt = Runtime::new(GuestMemory::new(16));
        rt.register(0x8200_0000, add_one);
        rt.trace = Some(before);
        rt.after = Some(after);
        rt.call_budget = 2;
        let rt = rt.share();
        let mut c = Context::new();
        rt.call(&mut c, 0x8200_0000);
        rt.call(&mut c, 0x8200_0000);
        assert_eq!((c.r[3], SEEN.load(Ordering::Relaxed)), (2, 202));
        let over = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.call(&mut c, 0x8200_0000)
        }));
        assert!(over.is_err());
        // Without hooks the shared runtime still counts calls.
        let mut plain = Runtime::new(GuestMemory::new(16));
        plain.register(0x8200_0000, add_one);
        let plain = plain.share();
        let mut c = Context::new();
        plain.call(&mut c, 0x8200_0000);
        assert_eq!((c.r[3], c.calls), (1, 1));
    }

    /// Speed of one guest call through `Runtime::call`, for comparing
    /// dispatch layouts: `cargo test -p xenon-rt --release -- --ignored dispatch_speed --nocapture`.
    #[test]
    #[ignore]
    fn dispatch_speed() {
        let mut rt = Runtime::new(GuestMemory::new(16));
        // A large title: 100k functions over 8 MB of code, 500 import thunks.
        for i in 0..100_000u32 {
            rt.register(0x8200_0000 + i * 80, add_one);
        }
        for i in 0..500u32 {
            rt.set_override(0x8280_0000 + i * 16, add_one);
        }
        let rt = rt.share();
        let mut c = Context::new();
        let n = 20_000_000u32;
        let t = std::time::Instant::now();
        let mut x = 1u32;
        for _ in 0..n {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            rt.call(&mut c, 0x8200_0000 + (x >> 8) % 100_000 * 80);
        }
        let ns = t.elapsed().as_nanos() as f64 / n as f64;
        assert_eq!(c.r[3], n as u64);
        eprintln!("dispatch: {ns:.2} ns per call");
    }

    #[test]
    #[should_panic(expected = "another type")]
    fn object_type_is_checked() {
        let rt = Runtime::new(GuestMemory::new(16));
        rt.object(0x40, crate::sync::CriticalSection::new);
        rt.object(0x40, || crate::sync::Semaphore::new(0, 1));
    }

    #[test]
    fn find_object_creates_nothing_and_reports_owner() {
        let rt = Runtime::new(GuestMemory::new(16));
        assert!(rt.find_object::<crate::sync::Event>(0x40).is_none());
        let cs = rt.object(0x40, crate::sync::CriticalSection::new);
        assert!(rt.find_object::<crate::sync::Event>(0x40).is_none());
        assert_eq!(cs.owner(), None);
        cs.enter(None);
        let found = rt
            .find_object::<crate::sync::CriticalSection>(0x40)
            .unwrap();
        assert_eq!(found.owner(), Some(std::thread::current().id()));
    }

    #[test]
    fn spawn_binds_the_thread_slot_and_clears_the_host_slot() {
        fn check(_: &Runtime, c: &mut Context) {
            let fresh = c.clone();
            c.r[3] = u64::from(!c.thread.get().is_null() && c.host.get().is_null())
                + 2 * u64::from(fresh.thread.get().is_null());
        }
        let mut rt = Runtime::new(GuestMemory::new(16));
        rt.register(0x8200_0000, check);
        let rt = rt.share();
        let mut c = Context::new();
        c.host = ThreadSlot::new(0x1234 as *const ());
        let id = rt.spawn(0x8200_0000, c, false);
        assert_eq!(rt.join(id), 3);
    }

    #[test]
    #[should_panic(expected = "Runtime::share")]
    fn spawn_needs_a_shared_runtime() {
        Runtime::new(GuestMemory::new(16)).spawn(0, Context::new(), false);
    }
}
