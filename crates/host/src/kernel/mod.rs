//! Replacements for the console's system calls.
//!
//! A title reaches the kernel (`xboxkrnl.exe`) and the system library
//! (`xam.xex`) only through imports by number. Each imported function has a
//! thunk in the image; [`install`] puts a host function on every thunk
//! address and writes the imported variables. Arguments arrive in r3..r10
//! (more on the guest stack), the result goes back in r3.
//!
//! Guest address layout used here:
//!
//! | Range | Use |
//! |---|---|
//! | `0x00100000..0x3F000000` | kernel pool: kernel structures, pool and system-library allocations |
//! | `0x40000000..0x7F000000` | virtual memory and thread stacks, 64 KB granularity |
//! | `0x7FC80000` | GPU registers (plain memory, polled by [`video`]) |
//! | `0x7FEA0000..0x7FEB0000` | audio decoder registers (plain memory; kick, lock and clear stores reach [`audio`]) |
//! | `0x82000000..` | the executable image |
//! | `0xA0000000..0xC0000000` | physical memory, 4 KB granularity |
//!
//! Every physical allocation is handed out in the `0xA0000000` view. Guest
//! memory folds the console's other views of it, `0xC0000000` and
//! `0xE0000000` (offset by 4 KB), onto that one, so an address a title
//! translates to another view reaches the same bytes.

pub mod audio;
pub mod files;
pub mod gpu;
pub mod http;
pub mod input;
pub mod memory;
pub mod net;
pub mod objects;
pub mod profile;
pub mod rtl;
pub mod sound;
pub mod table;
pub mod threads;
pub mod video;
pub mod xam;

use crate::heap::Heap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use xenon_rt::{Context, GuestFn, Runtime};

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_TIMEOUT: u32 = 0x102;
pub const STATUS_PENDING: u32 = 0x103;
pub const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;
pub const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;
pub const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;
pub const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_NO_SUCH_FILE: u32 = 0xC000_000F;
pub const STATUS_END_OF_FILE: u32 = 0xC000_0011;
pub const STATUS_NO_MEMORY: u32 = 0xC000_0017;
pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
pub const STATUS_OBJECT_NAME_COLLISION: u32 = 0xC000_0035;
pub const STATUS_OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
pub const STATUS_MUTANT_NOT_OWNED: u32 = 0xC000_0046;
pub const STATUS_SEMAPHORE_LIMIT_EXCEEDED: u32 = 0xC000_0047;
pub const STATUS_NOT_FOUND: u32 = 0xC000_0225;

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INVALID_HANDLE: u32 = 6;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
pub const ERROR_NO_MORE_FILES: u32 = 18;
pub const ERROR_IO_PENDING: u32 = 997;
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
pub const ERROR_NOT_FOUND: u32 = 1168;
pub const ERROR_NOT_LOGGED_ON: u32 = 1245;
pub const ERROR_NO_SUCH_USER: u32 = 1317;
pub const ERROR_FUNCTION_FAILED: u32 = 1627;

/// A system error code as an HRESULT (failure bit, Win32 facility), the
/// form calls that answer HRESULTs give it in. Success stays 0.
pub const fn hresult_from_win32(code: u32) -> u32 {
    if code == 0 {
        0
    } else {
        0x8007_0000 | (code & 0xFFFF)
    }
}

/// The invalid-argument result of the calls that answer a system result
/// code (HRESULT) rather than a plain error code.
pub const E_INVALIDARG: u32 = hresult_from_win32(ERROR_INVALID_PARAMETER);

/// Handles: a guest object (by the guest address of its dispatcher header),
/// an open file, a list being enumerated (records left, records per call),
/// or something only the host tracks.
#[derive(Clone)]
pub enum Handle {
    Object(u32),
    File(std::sync::Arc<Mutex<files::File>>),
    Items(std::sync::Arc<Mutex<(std::collections::VecDeque<Vec<u8>>, u32)>>),
    Other(u32),
}

/// The pseudo handle for the calling thread.
pub const CURRENT_THREAD: u32 = 0xFFFF_FFFE;

pub struct Kernel {
    pub game_dir: PathBuf,
    pub data_dir: PathBuf,
    pub pool: Mutex<Heap>,
    pub virt: Mutex<Heap>,
    pub phys: Mutex<Heap>,
    handles: Mutex<HashMap<u32, Handle>>,
    next_handle: AtomicU32,
    /// Guest copy of the executable's header, for header-field queries.
    pub xex_header: u32,
    /// Guest module record (`XexExecutableModuleHandle` points at it).
    pub module: u32,
    /// The title's id from the executable header (0 if it has none).
    pub title_id: u32,
    /// Thread-local storage layout from the executable header.
    pub tls_slots: u32,
    pub tls_data: (u32, u32, u32),
    pub default_stack: u32,
    pub threads: Mutex<HashMap<u32, threads::ThreadInfo>>,
    pub tls_used: Mutex<Vec<bool>>,
    pub links: Mutex<Vec<(String, PathBuf, bool)>>,
    /// Import calls by thunk address: (name, count). Fixed at install, so
    /// the per-import-call count needs no lock.
    pub calls: HashMap<u32, (String, AtomicU64)>,
    pub swaps: AtomicU64,
    pub video: Mutex<video::Video>,
    pub time_stamp_bundle: u32,
    /// How network, sign-in and privilege calls answer, from [`Setup::net`].
    pub net: net::NetMode,
    /// `XENON_NET_TRACE=1` (exactly `1`): [`net::traced`] logs.
    pub net_trace: bool,
}

static K: OnceLock<Kernel> = OnceLock::new();

pub fn k() -> &'static Kernel {
    K.get().expect("kernel not installed")
}

/// Argument `i` (0 = r3). Arguments past the eighth are on the guest
/// stack, one 8-byte slot each with a 32-bit value in its low word.
pub fn arg(rt: &Runtime, c: &Context, i: usize) -> u32 {
    if i < 8 {
        c.r[3 + i] as u32
    } else {
        rt.mem
            .read_u32((c.r[1] as u32).wrapping_add(0x54 + 8 * (i as u32 - 8)))
    }
}

/// Sets the 32-bit result. Like the console's kernel it is sign-extended
/// to the full register: titles test results with 64-bit record compares
/// (`or. rX, r3, r3`), so a failure status must read as negative.
pub fn ret(c: &mut Context, v: u32) {
    c.r[3] = v as i32 as i64 as u64;
}

impl Kernel {
    pub fn add_handle(&self, h: Handle) -> u32 {
        let id = self.next_handle.fetch_add(4, Ordering::Relaxed);
        self.handles.lock().unwrap().insert(id, h);
        id
    }

    pub fn handle(&self, id: u32) -> Option<Handle> {
        self.handles.lock().unwrap().get(&id).cloned()
    }

    /// Removes handle `id`; gives what it held.
    pub fn close(&self, id: u32) -> Option<Handle> {
        self.handles.lock().unwrap().remove(&id)
    }

    /// Whether any open handle refers to the object at `a`.
    pub fn referenced(&self, a: u32) -> bool {
        self.handles
            .lock()
            .unwrap()
            .values()
            .any(|h| matches!(h, Handle::Object(x) if *x == a))
    }

    /// Open handles, for the memory line of the run log.
    pub fn handle_count(&self) -> usize {
        self.handles.lock().unwrap().len()
    }

    /// Kernel pool allocation, zeroed.
    pub fn pool_alloc(&self, rt: &Runtime, size: u32) -> u32 {
        let r = self.pool.lock().unwrap().alloc(size, 16);
        let (a, reused) = r.unwrap_or_else(|| panic!("kernel pool exhausted ({size} bytes asked)"));
        if reused {
            fill(rt, a, size, 0);
        }
        a
    }

    /// Use of the three heaps, for the run log. A heap whose lock stays
    /// taken reads "busy" (see [`lock_briefly`]).
    pub fn usage_line(&self) -> String {
        // Named here, not from the heap, so a busy one is named too.
        let used = |name: &str, h: &Mutex<Heap>, shift: u32, unit: &str| match lock_briefly(h) {
            Some(h) => {
                let (u, p, t) = h.usage();
                format!(
                    "{name} {}/{} {unit} (peak {})",
                    u >> shift,
                    t >> shift,
                    p >> shift
                )
            }
            None => format!("{name} busy"),
        };
        // The pool is small and leaks there are small, so it is in KB.
        format!(
            "{}, {}, {}",
            used(VIRT_NAME, &self.virt, 20, "MB"),
            used(PHYS_NAME, &self.phys, 20, "MB"),
            used(POOL_NAME, &self.pool, 10, "KB")
        )
    }
}

/// How long a report line waits for a lock before it calls it busy. The
/// kernel and the mixer hold their locks for well under a millisecond, but
/// the audio decoder holds its contexts for a whole decode round, FFmpeg
/// included, so those can read busy in a healthy run.
const REPORT_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(20);

/// How often [`lock_briefly`] tries the lock again within
/// [`REPORT_LOCK_WAIT`].
const REPORT_LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(1);

/// `m` locked, or `None` when it stays taken for [`REPORT_LOCK_WAIT`]. For
/// report lines: a thread that stops runs the stop report from the panic
/// hook, before unwinding frees its locks, so a plain `lock` of one it holds
/// would never return. A poisoned lock is still read.
pub fn lock_briefly<T>(m: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    use std::sync::TryLockError;
    let until = std::time::Instant::now() + REPORT_LOCK_WAIT;
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) if std::time::Instant::now() >= until => return None,
            Err(TryLockError::WouldBlock) => std::thread::sleep(REPORT_LOCK_RETRY),
        }
    }
}

/// Fills guest memory.
pub fn fill(rt: &Runtime, addr: u32, len: u32, byte: u8) {
    let w = u64::from_ne_bytes([byte; 8]);
    let mut a = addr;
    let end = addr + len;
    while a < end && a % 8 != 0 {
        rt.mem.write_u8(a, byte);
        a += 1;
    }
    while a + 8 <= end {
        rt.mem.write_u64(a, w);
        a += 8;
    }
    while a < end {
        rt.mem.write_u8(a, byte);
        a += 1;
    }
}

/// Most bytes [`cbytes`] and [`cstr`] read of a string with no end in sight.
pub const CSTR_MAX: usize = 4096;

/// Reads a zero-terminated byte string, without the terminator.
pub fn cbytes(rt: &Runtime, mut a: u32) -> Vec<u8> {
    let mut s = Vec::new();
    while a != 0 && s.len() < CSTR_MAX {
        let b = rt.mem.read_u8(a);
        if b == 0 {
            break;
        }
        s.push(b);
        a += 1;
    }
    s
}

/// Reads a zero-terminated byte string.
pub fn cstr(rt: &Runtime, a: u32) -> String {
    String::from_utf8_lossy(&cbytes(rt, a)).into_owned()
}

/// Reads a counted string (`ANSI_STRING`: length, maximum, buffer).
pub fn ansi(rt: &Runtime, p: u32) -> String {
    if p == 0 {
        return String::new();
    }
    let len = rt.mem.read_u16(p) as usize;
    let buf = rt.mem.read_u32(p + 4);
    let mut b = vec![0; len];
    rt.mem.read_bytes(buf, &mut b);
    String::from_utf8_lossy(&b).into_owned()
}

pub fn write_cstr(rt: &Runtime, a: u32, s: &str) {
    rt.mem.write_bytes(a, s.as_bytes());
    rt.mem.write_u8(a + s.len() as u32, 0);
}

/// The command line the title reads: its own name, then `extra` if given.
pub fn command_line(extra: Option<&str>) -> String {
    match extra.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => format!("\"default.xex\" {e}"),
        None => "\"default.xex\"".to_string(),
    }
}

/// What the host was given to run.
pub struct Setup<'a> {
    pub file: &'a [u8],
    pub image: &'a xenon_recomp::xex::Image,
    pub game_dir: PathBuf,
    pub data_dir: PathBuf,
    /// Unpacked title update, read as `update:`.
    pub update_dir: Option<PathBuf>,
    /// How the title's network calls answer.
    pub net: net::NetMode,
}

/// The console's small page, the unit of physical memory.
const PAGE: u32 = 0x1000;
const POOL: (u32, u32) = (0x0010_0000, 0x3F00_0000);
const VIRT: (u32, u32) = (0x4000_0000, 0x7F00_0000);
const PHYS: (u32, u32) = (0xA000_0000, 0xC000_0000);
/// The heaps' names, for the run log.
const POOL_NAME: &str = "pool";
const VIRT_NAME: &str = "virtual";
const PHYS_NAME: &str = "physical";

/// XboxHardwareInfo: 32-bit flags at +0, the processor count (a byte) at
/// +4, then reserved and boot loader fields.
const HARDWARE_INFO_SIZE: u32 = 0x10;
const HARDWARE_INFO_PROCESSORS: u32 = 4;
/// Hardware threads: three cores of two threads each.
const HARDWARE_THREADS: u8 = 6;

/// Bytes of the zeroed block an imported kernel variable the host does not
/// know points at.
const UNKNOWN_VARIABLE_SIZE: u32 = 0x100;

/// The function every unknown import gets: stops with its name.
fn missing(_: &Runtime, _: &mut Context) {
    let at = crate::last_call();
    let name = k().calls.get(&at).map(|x| x.0.clone()).unwrap_or_default();
    panic!("unimplemented import {name} (thunk {at:#010x})");
}

/// The name of import `ordinal` of `library`, and the host function a
/// thunk for it gets (`None`: the host has none). An import the tables do
/// not name is `library#ordinal`, with the library's own name when it is
/// neither the kernel nor the system library.
fn import_entry(library: &str, ordinal: u16) -> (String, Option<GuestFn>) {
    let (tab, short) = match library {
        "xboxkrnl.exe" => (table::XBOXKRNL, "xboxkrnl"),
        "xam.xex" => (table::XAM, "xam"),
        _ => (&[][..], library),
    };
    match tab.iter().find(|e| e.0 == ordinal) {
        Some(e) => (e.1.to_string(), Some(e.2)),
        None => (format!("{short}#{ordinal}"), None),
    }
}

/// Imports the host only stands in for, for the start-up log: a run that
/// trips over one then names its cause in the first log.
#[derive(Default)]
struct StandIns {
    /// Functions with no host function: they stop when called.
    missing: Vec<String>,
    /// Kernel variables the host does not know: a zeroed block.
    zeroed: Vec<String>,
    /// Variables of other libraries: their slots keep what the loader
    /// left there.
    unwritten: Vec<String>,
}

impl StandIns {
    /// One line per kind of stand-in that any import got, names sorted.
    fn lines(self) -> Vec<String> {
        [
            (
                "imports with no host function (each stops the run when called)",
                self.missing,
            ),
            ("kernel variables given a zeroed block", self.zeroed),
            (
                "variables of other libraries left unwritten",
                self.unwritten,
            ),
        ]
        .into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(what, mut names)| {
            names.sort();
            format!("[kernel] {what}: {}", names.join(", "))
        })
        .collect()
    }
}

/// Writes the kernel's guest structures and puts host functions on every
/// import. Call before [`Runtime::share`].
///
/// Returns the run-log lines that name the imports the host only stands in
/// for (none when it covers them all), for the caller to log once.
pub fn install(rt: &mut Runtime, s: &Setup) -> Vec<String> {
    let h = xenon_recomp::xex::Header::parse(s.file).expect("executable header");
    // Fixed ranges outside the heaps (no-ops without guarded memory).
    xenon_rt::guard::commit(s.image.base, s.image.data.len() as u32);
    xenon_rt::guard::commit(video::GPU_REGS, 0x8_0000);
    // Audio decoder (XMA) registers, which the title reads directly
    // (first seen in a --guard-memory run); plain memory, as unguarded.
    xenon_rt::guard::commit(audio::REGISTERS, audio::REGISTER_BYTES);
    let mut pool = Heap::new(POOL_NAME, POOL.0, POOL.1, 0x10);
    let mut alloc = |size: u32| pool.alloc(size, 16).unwrap().0;

    // The header, as the loader leaves it in memory.
    let xex_header = alloc(h.header_size);
    rt.mem
        .write_bytes(xex_header, &s.file[..h.header_size as usize]);
    let tls = h
        .data(s.file, 0x0002_0104)
        .ok()
        .flatten()
        .map(|(o, _)| {
            let r =
                |i: usize| u32::from_be_bytes(s.file[o + 4 * i..o + 4 * i + 4].try_into().unwrap());
            (r(0), (r(1), r(2), r(3)))
        })
        .unwrap_or((64, (0, 0, 0)));
    let default_stack = h.value(0x0002_0200).unwrap_or(256 << 10);

    // Module record: the image base at 0x18, entry point at 0x1C, image
    // size at 0x20, the header at 0x58.
    let module = alloc(0x100);
    rt.mem.write_u32(module + 0x18, s.image.base);
    rt.mem.write_u32(module + 0x1C, s.image.entry);
    rt.mem.write_u32(module + 0x20, s.image.data.len() as u32);
    rt.mem.write_u32(module + 0x58, xex_header);

    let mut calls = HashMap::new();
    let mut vars = HashMap::new();
    let mut tsb = 0;
    let mut stand_ins = StandIns::default();
    for i in &s.image.imports {
        let (name, host) = import_entry(&i.library, i.ordinal);
        if i.thunk {
            if host.is_none() {
                stand_ins.missing.push(name.clone());
            }
            rt.set_override(i.address, host.unwrap_or(missing));
            calls.insert(i.address, (name, AtomicU64::new(0)));
        } else if i.library == "xboxkrnl.exe" {
            vars.insert(i.ordinal, i.address);
        } else {
            stand_ins.unwritten.push(name);
        }
    }
    // Imported variables: the slot receives the variable's guest address.
    for (&ord, &slot) in &vars {
        let a = match ord {
            // XboxHardwareInfo: no flags (the new title reads only bit
            // 0x10, which must stay clear) and six processors.
            342 => {
                let a = alloc(HARDWARE_INFO_SIZE);
                rt.mem
                    .write_u8(a + HARDWARE_INFO_PROCESSORS, HARDWARE_THREADS);
                a
            }
            // XboxKrnlVersion: 2.0.17559.0
            344 => {
                let a = alloc(8);
                rt.mem.write_u64(a, 0x0002_0000_4497_0000);
                a
            }
            // XexExecutableModuleHandle: a pointer to the module record.
            403 => {
                let a = alloc(4);
                rt.mem.write_u32(a, module);
                a
            }
            // ExLoadedCommandLine; `XENON_ARGS` adds switches after the name.
            430 => {
                let a = alloc(1024);
                let line = command_line(std::env::var("XENON_ARGS").ok().as_deref());
                assert!(line.len() < 1024, "XENON_ARGS is too long");
                write_cstr(rt, a, &line);
                a
            }
            // VdGpuClockInMHz
            448 => {
                let a = alloc(4);
                rt.mem.write_u32(a, 500);
                a
            }
            // KeTimeStampBundle: interrupt time, system time, tick count.
            173 => {
                tsb = alloc(0x18);
                tsb
            }
            // Object types, monitor data, the global device pointer, the
            // calibration lock: zeroed blocks.
            _ => {
                stand_ins.zeroed.push(import_entry("xboxkrnl.exe", ord).0);
                alloc(UNKNOWN_VARIABLE_SIZE)
            }
        };
        rt.mem.write_u32(slot, a);
    }
    rtl::install_game_log(rt, s.image);
    let thunks: Vec<u32> = calls.keys().copied().collect();
    crate::set_thunk_range(
        thunks.iter().min().copied().unwrap_or(0),
        thunks.iter().max().copied().unwrap_or(0),
    );

    let ok = K.set(Kernel {
        game_dir: s.game_dir.clone(),
        data_dir: s.data_dir.clone(),
        pool: Mutex::new(pool),
        virt: Mutex::new(Heap::new(VIRT_NAME, VIRT.0, VIRT.1, 0x1_0000)),
        phys: Mutex::new(Heap::new(PHYS_NAME, PHYS.0, PHYS.1, 0x1000)),
        handles: Mutex::new(HashMap::new()),
        next_handle: AtomicU32::new(0x1000),
        xex_header,
        module,
        title_id: s.image.title_id.unwrap_or(0),
        tls_slots: tls.0.max(64),
        tls_data: tls.1,
        default_stack,
        threads: Mutex::new(HashMap::new()),
        tls_used: Mutex::new(Vec::new()),
        links: Mutex::new(files::default_links(
            &s.game_dir,
            &s.data_dir,
            s.update_dir.as_deref(),
        )),
        calls,
        swaps: AtomicU64::new(0),
        video: Mutex::new(video::Video::default()),
        time_stamp_bundle: tsb,
        net: s.net,
        net_trace: std::env::var_os("XENON_NET_TRACE").is_some_and(|v| v == "1"),
    });
    assert!(ok.is_ok(), "kernel installed twice");
    audio::install(rt);
    stand_ins.lines()
}

pub fn import_name(addr: u32) -> Option<String> {
    k().calls.get(&addr).map(|x| x.0.clone())
}

/// Name of the import this thread called last.
pub fn current_import() -> String {
    let at = crate::last_call();
    k().calls
        .get(&at)
        .map_or_else(|| format!("{at:#x}"), |x| x.0.clone())
}

/// Counts an import call (called from the runtime's trace hook).
/// Returns the import's name when the call is traced (`XENON_TRACE_IMPORTS`).
pub fn count_call(addr: u32) -> Option<String> {
    // Unset: off. "1": every import but critical sections. Otherwise only
    // imports whose name contains one of the comma-separated words.
    static TRACE: OnceLock<Option<Vec<String>>> = OnceLock::new();
    let filter = TRACE.get_or_init(|| {
        std::env::var("XENON_TRACE_IMPORTS").ok().map(|v| {
            if v == "1" {
                vec![]
            } else {
                v.split(',').map(str::to_string).collect()
            }
        })
    });
    let e = k().calls.get(&addr)?;
    e.1.fetch_add(1, Ordering::Relaxed);
    let f = filter.as_ref()?;
    let show = if f.is_empty() {
        !e.0.contains("CriticalSection")
    } else {
        f.iter().any(|w| e.0.contains(w.as_str()))
    };
    show.then(|| e.0.clone())
}

/// Import call counts, most called first.
pub fn call_report() -> Vec<(String, u64)> {
    let mut v: Vec<_> = k()
        .calls
        .values()
        .map(|x| (x.0.clone(), x.1.load(Ordering::Relaxed)))
        .filter(|x| x.1 > 0)
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A known import gets its host function; an unknown one none, and a
    /// library other than the kernel and the system library keeps its name.
    #[test]
    fn unknown_imports_are_named_by_their_library() {
        let (name, host) = import_entry("xboxkrnl.exe", 3);
        assert_eq!((name.as_str(), host.is_some()), ("DbgPrint", true));
        let (name, host) = import_entry("xboxkrnl.exe", u16::MAX);
        assert_eq!((name.as_str(), host.is_none()), ("xboxkrnl#65535", true));
        let (name, host) = import_entry("other.xex", 3);
        assert_eq!((name.as_str(), host.is_none()), ("other.xex#3", true));
    }

    /// Each kind of stand-in is one line, names sorted; none when every
    /// import is covered.
    #[test]
    fn stand_ins_are_one_line_per_kind() {
        assert!(StandIns::default().lines().is_empty());
        let s = StandIns {
            missing: vec!["xam#9".into(), "other.xex#3".into()],
            zeroed: vec!["xboxkrnl#447".into()],
            unwritten: vec![],
        };
        assert_eq!(
            s.lines(),
            [
                "[kernel] imports with no host function (each stops the run when called): other.xex#3, xam#9",
                "[kernel] kernel variables given a zeroed block: xboxkrnl#447",
            ]
        );
    }

    /// A held lock is given up after the wait; a poisoned one is still read.
    #[test]
    fn lock_briefly_gives_up_on_a_held_lock_and_reads_a_poisoned_one() {
        let m = std::sync::Arc::new(Mutex::new(5));
        let held = m.lock().unwrap();
        let t = std::time::Instant::now();
        assert!(lock_briefly(&m).is_none());
        assert!(t.elapsed() >= REPORT_LOCK_WAIT);
        drop(held);
        assert_eq!(lock_briefly(&m).map(|g| *g), Some(5));
        let m2 = m.clone();
        // resume_unwind skips the panic hook, whose backtrace (with
        // RUST_BACKTRACE set) would upset the Rust heap test running beside.
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            std::panic::resume_unwind(Box::new("poisons the lock"));
        })
        .join();
        assert!(m.is_poisoned());
        assert_eq!(lock_briefly(&m).map(|g| *g), Some(5));
    }
}
