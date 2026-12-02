//! System-call replacements, checked with synthetic guest state: no game
//! bytes. One kernel per process, shared by every test here (tests that
//! need their own guest scratch memory use separate addresses).

use std::sync::{Arc, OnceLock};
use xenon_host::kernel::{self, files, gpu::Gpu, http, memory, net, objects, rtl, threads, Setup};
use xenon_recomp::xex::{Image, Import};
use xenon_rt::{Context, GuestMemory, Runtime};

const STATUS_TIMEOUT: u64 = 0x102;
/// STATUS_NOT_FOUND, sign-extended as the kernel answers it.
const NOT_FOUND: u64 = 0xFFFF_FFFF_C000_0225;
/// The test executable's title id: made up, no real title's.
const TITLE_ID: u32 = 0x1234_5678;

/// Where the test image imports XboxHardwareInfo (342) and
/// VdGlobalXamDevice (447): slots in the tests' scratch memory.
const HARDWARE_INFO_SLOT: u32 = 0x5_0F00;
const XAM_DEVICE_SLOT: u32 = 0x5_0F04;
/// A variable of a library other than the kernel, which the host leaves
/// as the loader wrote it.
const OTHER_LIBRARY: &str = "other.xex";
const OTHER_VARIABLE_SLOT: u32 = 0x5_0F08;
/// A kernel function thunk the host has no function for. No test calls
/// it: it would stop the process.
const MISSING_THUNK: u32 = 0x8200_0400;
const MISSING_ORDINAL: u16 = u16::MAX;

/// A kernel variable import of the test image.
fn variable(ordinal: u16, address: u32) -> Import {
    Import {
        library: "xboxkrnl.exe".into(),
        ordinal,
        address,
        thunk: false,
    }
}

/// A minimal executable header: magic, sizes, one optional header (the
/// default stack size).
fn header() -> Vec<u8> {
    let mut h = vec![0u8; 0x200];
    h[..4].copy_from_slice(b"XEX2");
    h[8..12].copy_from_slice(&0x200u32.to_be_bytes());
    h[0x10..0x14].copy_from_slice(&0x100u32.to_be_bytes());
    h[0x14..0x18].copy_from_slice(&1u32.to_be_bytes());
    h[0x18..0x1C].copy_from_slice(&0x0002_0200u32.to_be_bytes());
    h[0x1C..0x20].copy_from_slice(&0x4_0000u32.to_be_bytes());
    h
}

/// Guest entry point used by the thread test: sets the event whose handle
/// is in r3, uses a TLS slot, and exits with 7.
const THREAD_ENTRY: u32 = 0x8200_0000;
fn thread_entry(rt: &Runtime, c: &mut Context) {
    let event = c.r[3];
    threads::ke_tls_alloc(rt, c);
    let slot = c.r[3];
    c.r[4] = 0x1234;
    threads::ke_tls_set_value(rt, c);
    c.r[3] = slot;
    threads::ke_tls_get_value(rt, c);
    rt.mem.write_u32(0x5000, c.r[3] as u32);
    c.r[3] = event;
    c.r[4] = 0;
    objects::nt_set_event(rt, c);
    c.r[3] = 7;
}

struct Env {
    rt: Arc<Runtime>,
    game: std::path::PathBuf,
    /// The lines [`kernel::install`] gave for the start-up log.
    stand_ins: Vec<String>,
}

/// The shared kernel, held by one test at a time: tests count and free
/// blocks of one heap and threads of one kernel, and in parallel one saw
/// another's allocations (failures in CI that did not reproduce alone).
struct Held(
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
    &'static Env,
);

impl std::ops::Deref for Held {
    type Target = Env;
    fn deref(&self) -> &Env {
        self.1
    }
}

fn env() -> Held {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test that panicked while holding it leaves nothing half done here.
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    Held(turn, shared_env())
}

fn shared_env() -> &'static Env {
    static E: OnceLock<Env> = OnceLock::new();
    E.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("xenon-kernel-{}", std::process::id()));
        let game = root.join("game");
        std::fs::create_dir_all(game.join("dir")).unwrap();
        std::fs::write(game.join("a.txt"), b"hello").unwrap();
        std::fs::write(game.join("dir").join("b.bin"), [0u8; 10]).unwrap();
        let file = header();
        let image = Image {
            base: 0x8200_0000,
            entry: THREAD_ENTRY,
            title_id: Some(TITLE_ID),
            version: None,
            data: vec![0; 0x1000],
            sections: vec![],
            imports: vec![
                variable(342, HARDWARE_INFO_SLOT),
                variable(447, XAM_DEVICE_SLOT),
                Import {
                    library: OTHER_LIBRARY.into(),
                    ordinal: 1,
                    address: OTHER_VARIABLE_SLOT,
                    thunk: false,
                },
                Import {
                    library: "xboxkrnl.exe".into(),
                    ordinal: MISSING_ORDINAL,
                    address: MISSING_THUNK,
                    thunk: true,
                },
            ],
            exception_table: vec![],
        };
        // Guarded, as --guard-memory runs: any address the kernel does not
        // hand out faults. The tests' own scratch: below the pool and at the start of physical memory.
        let mut rt = Runtime::new(GuestMemory::new_guarded(xenon_host::GUEST_MEMORY));
        xenon_rt::guard::commit(0, 0x10_0000);
        xenon_rt::guard::commit(0xA000_0000, 0x10_0000);
        xenon_rt::guard::on_wild_access(|a| {
            // Not eprintln: the test harness captures that and loses it at exit.
            use std::io::Write;
            let t = std::thread::current();
            let _ = writeln!(
                std::io::stderr(),
                "wild guest access at {a:#010x} in {}",
                t.name().unwrap_or("?")
            );
            std::process::exit(101)
        });
        rt.set_override(THREAD_ENTRY, thread_entry);
        rt.set_override(QUICK_ENTRY, quick_entry);
        rt.set_override(DPC_ENTRY, dpc_entry);
        rt.set_override(NAMING_ENTRY, naming_entry);
        let stand_ins = kernel::install(
            &mut rt,
            &Setup {
                file: &file,
                image: &image,
                game_dir: game.clone(),
                data_dir: root.join("data"),
                update_dir: None,
                net: kernel::net::NetMode::Offline,
            },
        );
        let rt = rt.share();
        xenon_host::set_runtime(rt.clone());
        Env {
            rt,
            game,
            stand_ins,
        }
    })
}

/// A context with a guest stack of its own at `stack`.
fn ctx(stack: u32) -> Context {
    let mut c = Context::new();
    c.r[1] = stack as u64;
    c
}

fn call(rt: &Runtime, c: &mut Context, f: fn(&Runtime, &mut Context), args: &[u64]) -> u64 {
    for (i, a) in args.iter().enumerate() {
        c.r[3 + i] = *a;
    }
    f(rt, c);
    c.r[3]
}

#[test]
fn failure_statuses_are_negative_in_the_full_register() {
    let e = env();
    let mut c = ctx(0x1_8000);
    // NtClose of a handle that does not exist: STATUS_INVALID_HANDLE.
    let r = call(&e.rt, &mut c, objects::nt_close, &[0xDEAD]);
    assert_eq!(r, 0xFFFF_FFFF_C000_0008);
    assert!((r as i64) < 0);
}

#[test]
fn virtual_and_physical_memory_with_headroom() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_9000);
    let (base, size) = (0x1_0000, 0x1_0004);
    rt.mem.write_u32(base, 0);
    rt.mem.write_u32(size, 0x2_0000);
    assert_eq!(
        call(
            rt,
            &mut c,
            memory::nt_allocate_virtual_memory,
            &[base as u64, size as u64, 0x3000, 4]
        ),
        0
    );
    let a = rt.mem.read_u32(base);
    assert!((0x4000_0000..0x7F00_0000).contains(&a));
    assert_eq!(
        call(rt, &mut c, memory::mm_query_allocation_size, &[a as u64]),
        0x2_0000
    );
    // Freed memory comes back zeroed.
    rt.mem.write_u32(a, 0xFFFF_FFFF);
    assert_eq!(
        call(
            rt,
            &mut c,
            memory::nt_free_virtual_memory,
            &[base as u64, size as u64, 0x8000]
        ),
        0
    );
    rt.mem.write_u32(base, 0);
    rt.mem.write_u32(size, 0x2_0000);
    call(
        rt,
        &mut c,
        memory::nt_allocate_virtual_memory,
        &[base as u64, size as u64, 0x3000, 4],
    );
    assert_eq!(rt.mem.read_u32(rt.mem.read_u32(base)), 0);
    // Headroom: asking for more than the region holds fails cleanly.
    rt.mem.write_u32(base, 0);
    rt.mem.write_u32(size, 0x7FFF_0000);
    let r = call(
        rt,
        &mut c,
        memory::nt_allocate_virtual_memory,
        &[base as u64, size as u64, 0x3000, 4],
    );
    assert_eq!(r as u32, 0xC000_0017);
    // Physical memory honours alignment and sits in the 0xA0000000 view.
    let p = call(
        rt,
        &mut c,
        memory::mm_allocate_physical_memory_ex,
        &[0, 0x3000, 4, 0, u32::MAX as u64, 0x1_0000],
    ) as u32;
    assert_eq!(p & 0xFFFF, 0);
    assert_eq!(p >> 29, 5);
    assert_eq!(
        call(rt, &mut c, memory::mm_get_physical_address, &[p as u64]) as u32,
        p & 0x1FFF_FFFF
    );
}

#[test]
fn threads_events_and_tls() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_A000);
    // Synchronization event, not signalled.
    call(rt, &mut c, objects::nt_create_event, &[0x6000, 0, 1, 0]);
    let ev = rt.mem.read_u32(0x6000) as u64;
    // A 1 ms relative timeout runs out.
    rt.mem.write_u64(0x6010, (-10_000i64) as u64);
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_wait_for_single_object_ex,
            &[ev, 1, 0, 0x6010]
        ),
        STATUS_TIMEOUT
    );
    // ExCreateThread(handle out, stack, id out, startup, start, context, flags)
    let r = call(
        rt,
        &mut c,
        threads::ex_create_thread,
        &[0x6020, 0, 0x6024, 0, THREAD_ENTRY as u64, ev, 0],
    );
    assert_eq!(r, 0);
    let th = rt.mem.read_u32(0x6020) as u64;
    rt.mem.write_u64(0x6010, (-50_000_000i64) as u64); // 5 s
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_wait_for_single_object_ex,
            &[ev, 1, 0, 0x6010]
        ),
        0
    );
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_wait_for_single_object_ex,
            &[th, 1, 0, 0x6010]
        ),
        0
    );
    assert_eq!(
        rt.mem.read_u32(0x5000),
        0x1234,
        "TLS value read back in the thread"
    );
}

/// A context that runs a callback (audio, interrupts) is no thread of the
/// thread table, yet its dynamic TLS slots keep what it stores.
#[test]
fn callback_contexts_keep_their_tls() {
    let e = env();
    let rt = &e.rt;
    let mut c = thread_ctx(rt);
    let slot = call(rt, &mut c, threads::ke_tls_alloc, &[]);
    assert_ne!(slot, u64::from(u32::MAX), "a free slot");
    assert_eq!(
        call(rt, &mut c, threads::ke_tls_set_value, &[slot, 0x5678]),
        1
    );
    assert_eq!(call(rt, &mut c, threads::ke_tls_get_value, &[slot]), 0x5678);
    // Another context's slot is its own.
    let mut other = thread_ctx(rt);
    assert_eq!(call(rt, &mut other, threads::ke_tls_get_value, &[slot]), 0);
    call(rt, &mut c, threads::ke_tls_free, &[slot]);
}

#[test]
fn semaphores_respect_their_limit_and_wait_any() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_B000);
    call(rt, &mut c, objects::nt_create_semaphore, &[0x7000, 0, 0, 1]);
    call(rt, &mut c, objects::nt_create_semaphore, &[0x7004, 0, 1, 1]);
    let (a, b) = (
        rt.mem.read_u32(0x7000) as u64,
        rt.mem.read_u32(0x7004) as u64,
    );
    assert_eq!(
        call(rt, &mut c, objects::nt_release_semaphore, &[b, 1, 0]) as u32,
        0xC000_0047
    );
    // Wait for any of (a, b): b is signalled, so index 1.
    rt.mem.write_u32(0x7010, a as u32);
    rt.mem.write_u32(0x7014, b as u32);
    rt.mem.write_u64(0x7020, (-10_000_000i64) as u64);
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_wait_for_multiple_objects_ex,
            &[2, 0x7010, 1, 1, 0, 0x7020]
        ),
        1
    );
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_wait_for_multiple_objects_ex,
            &[2, 0x7010, 1, 1, 0, 0x7020]
        ),
        STATUS_TIMEOUT
    );
}

#[test]
fn critical_sections_are_recursive_and_record_the_owner() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_C000);
    let (_, kthread) = threads::new_context(rt, 64 << 10);
    // The owner is the thread object the control region (r13) names.
    c.r[13] = 0x8000;
    rt.mem.write_u32(0x8000 + 0x100, kthread);
    let cs = 0x8400;
    call(rt, &mut c, objects::rtl_initialize_critical_section, &[cs]);
    call(rt, &mut c, objects::rtl_enter_critical_section, &[cs]);
    assert_eq!(
        call(rt, &mut c, objects::rtl_try_enter_critical_section, &[cs]),
        1
    );
    assert_eq!(rt.mem.read_u32(cs as u32 + 0x14), 2);
    assert_eq!(rt.mem.read_u32(cs as u32 + 0x18), kthread);
    call(rt, &mut c, objects::rtl_leave_critical_section, &[cs]);
    call(rt, &mut c, objects::rtl_leave_critical_section, &[cs]);
    assert_eq!(rt.mem.read_u32(cs as u32 + 0x18), 0);
}

/// Writes an ANSI_STRING and OBJECT_ATTRIBUTES for `name` at `at`.
fn attrs(rt: &Runtime, at: u32, name: &str) -> u64 {
    rt.mem.write_bytes(at + 0x40, name.as_bytes());
    rt.mem.write_u16(at, name.len() as u16);
    rt.mem.write_u16(at + 2, name.len() as u16);
    rt.mem.write_u32(at + 4, at + 0x40);
    rt.mem.write_u32(at + 0x10, 0);
    rt.mem.write_u32(at + 0x14, at);
    rt.mem.write_u32(at + 0x18, 0);
    (at + 0x10) as u64
}

#[test]
fn files_on_the_game_folder() {
    let e = env();
    let rt = &e.rt;
    assert!(e.game.join("a.txt").exists());
    let mut c = ctx(0x2_0000);
    rt.mem.write_u32(0x2_0054, 0); // create options (ninth argument, on the stack)
    let a = attrs(rt, 0x9000, "game:\\a.txt");
    // NtCreateFile(out, access, attrs, iosb, allocation, attributes, share, disposition = open)
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_create_file,
            &[0x9100, 0x8000_0000, a, 0x9110, 0, 0, 1, 1]
        ),
        0
    );
    let h = rt.mem.read_u32(0x9100) as u64;
    // NtReadFile(handle, event, apc, apc context, iosb, buffer, length, offset)
    rt.mem.write_u64(0x9120, 1);
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_read_file,
            &[h, 0, 0, 0, 0x9110, 0x9200, 16, 0x9120]
        ),
        0
    );
    assert_eq!(rt.mem.read_u32(0x9114), 4);
    let mut b = [0u8; 4];
    rt.mem.read_bytes(0x9200, &mut b);
    assert_eq!(&b, b"ello");
    // Past the end.
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_read_file,
            &[h, 0, 0, 0, 0x9110, 0x9200, 16, 0]
        ) as u32,
        0xC000_0011
    );
    // Standard information: end of file at +8.
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_query_information_file,
            &[h, 0x9110, 0x9300, 24, 5]
        ),
        0
    );
    assert_eq!(rt.mem.read_u64(0x9308), 5);
    // The game folder is read only; a missing file is "not found".
    let w = attrs(rt, 0x9400, "game:\\new.txt");
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_create_file,
            &[0x9100, 0x4000_0000, w, 0x9110, 0, 0, 0, 2]
        ) as u32,
        0xC000_0022
    );
    let m = attrs(rt, 0x9500, "d:\\missing.txt");
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_create_file,
            &[0x9100, 0x8000_0000, m, 0x9110, 0, 0, 1, 1]
        ) as u32,
        0xC000_0034
    );
    // Directory listing with a pattern.
    let d = attrs(rt, 0x9600, "game:\\dir");
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_open_file,
            &[0x9100, 0x8000_0000, d, 0x9110, 1]
        ),
        0
    );
    let dh = rt.mem.read_u32(0x9100) as u64;
    let pat = attrs(rt, 0x9700, "*.bin") - 0x10;
    rt.mem.write_u32(0x2_0054, 1); // restart scan (ninth argument)
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_query_directory_file,
            &[dh, 0, 0, 0, 0x9110, 0x9800, 0x100, pat]
        ),
        0
    );
    assert_eq!(rt.mem.read_u32(0x9800 + 60), 5);
    assert_eq!(rt.mem.read_u64(0x9800 + 40), 10);
}

#[test]
fn printf_formatting() {
    let e = env();
    let rt = &e.rt;
    let c = ctx(0x2_1000);
    rt.mem.write_bytes(0xA000, b"str\0");
    for (i, v) in [42u64, (-3i64) as u64, 0xBEEF, 0xA000, 1.5f64.to_bits()]
        .into_iter()
        .enumerate()
    {
        rt.mem.write_u64(0xA100 + 8 * i as u32, v);
    }
    let s = rtl::format(rt, &c, "%d|%5d|%08X|%s|%.2f|%%", rtl::Args::List(0xA100));
    assert_eq!(s, "42|   -3|0000BEEF|str|1.50|%");
}

#[test]
fn command_processor_applies_writes_waits_and_interrupts() {
    let e = env();
    let rt = &e.rt;
    // A 64-word ring at physical 0x1000.
    let ring = 0x1000;
    let type3 = |op: u32, n: u32| 0xC000_0000 | (n - 1) << 16 | op << 8;
    let words = [
        // MEM_WRITE two words at 0x100, guest byte order (endian 2).
        type3(0x3D, 3),
        0x100 | 2,
        0x1111,
        0x2222,
        // EVENT_WRITE_SHD of 9 at 0x200.
        type3(0x58, 3),
        3,
        0x200 | 2,
        9,
        // WAIT_REG_MEM until the word at 0x300 equals 1.
        type3(0x3C, 5),
        0x13,
        0x300 | 2,
        1,
        0xFFFF_FFFF,
        0x100,
        // INTERRUPT for processor 2.
        type3(0x54, 1),
        4,
    ];
    for (i, w) in words.iter().enumerate() {
        rt.mem.write_u32(0xA000_0000 + ring + 4 * i as u32, *w);
    }
    let mut gpu = Gpu::default();
    // The wait releases once the test writes the word it polls.
    let mut waited = 0;
    let mut idle = |_: &mut Gpu| {
        waited += 1;
        if waited == 3 {
            rt.mem.write_u32(0xA000_0300, 1);
        }
    };
    let r = gpu.run_ring(rt, ring, 64, 0, words.len() as u32, &mut idle);
    assert_eq!(r, words.len() as u32);
    assert_eq!(
        (rt.mem.read_u32(0xA000_0100), rt.mem.read_u32(0xA000_0104)),
        (0x1111, 0x2222)
    );
    assert_eq!(rt.mem.read_u32(0xA000_0200), 9);
    assert!(waited >= 3, "the wait blocked until its word was written");
    assert_eq!(gpu.interrupts, vec![4]);
}

/// A span without waits leaves its interrupts to the caller, raised after
/// `run_ring` returns (the span drawn or queued, the read pointer moved).
#[test]
fn command_processor_leaves_interrupts_to_the_caller() {
    let e = env();
    let rt = &e.rt;
    let ring = 0x1000;
    let type3 = |op: u32, n: u32| 0xC000_0000 | (n - 1) << 16 | op << 8;
    let words = [
        // INTERRUPT for processor 2, then a fence of 7 at 0x400 after it.
        type3(0x54, 1),
        4,
        type3(0x3D, 2),
        0x400 | 2,
        7,
    ];
    for (i, w) in words.iter().enumerate() {
        rt.mem.write_u32(0xA000_0000 + ring + 4 * i as u32, *w);
    }
    let mut gpu = Gpu::default();
    let mut seen = Vec::new();
    let mut idle = |g: &mut Gpu| {
        seen.push((
            std::mem::take(&mut g.interrupts),
            rt.mem.read_u32(0xA000_0400),
        ));
    };
    let r = gpu.run_ring(rt, ring, 64, 0, words.len() as u32, &mut idle);
    assert_eq!(r, words.len() as u32);
    assert!(seen.is_empty(), "no idle inside run_ring: {seen:?}");
    assert_eq!(gpu.interrupts, vec![4]);
    assert_eq!(rt.mem.read_u32(0xA000_0400), 7);
}

#[test]
fn signed_in_profile_and_settings() {
    use xenon_host::kernel::profile;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_2000);
    assert_eq!(
        call(rt, &mut c, profile::xam_user_get_signin_state, &[0]),
        1
    );
    assert_eq!(
        call(rt, &mut c, profile::xam_user_get_signin_state, &[1]),
        0
    );
    assert_eq!(
        call(rt, &mut c, profile::xam_user_get_xuid, &[0, 7, 0xB000]),
        0
    );
    assert_eq!(rt.mem.read_u64(0xB000), profile::XUID);
    // Two settings: an integer with a non-zero default, and 1000 bytes of
    // title data that was never written.
    rt.mem.write_u32(0xB010, 0x1004_0003);
    rt.mem.write_u32(0xB014, 0x63E8_3FFF);
    rt.mem.write_u32(0xB020, 0);
    rt.mem.write_u32(0x2_2054, 0); // no request block (ninth argument)
    let args = [0, 0, 0, 0, 2, 0xB010, 0xB020, 0xB100];
    assert_eq!(
        call(rt, &mut c, profile::xam_user_read_profile_settings, &args),
        122
    );
    let need = rt.mem.read_u32(0xB020);
    assert_eq!(need, 8 + 2 * 40 + 0x3E8);
    assert_eq!(
        call(rt, &mut c, profile::xam_user_read_profile_settings, &args),
        0
    );
    assert_eq!(rt.mem.read_u32(0xB100), 2);
    let rec = rt.mem.read_u32(0xB104);
    assert_eq!(
        (
            rt.mem.read_u32(rec),
            rt.mem.read_u32(rec + 0x10),
            rt.mem.read_u32(rec + 0x20)
        ),
        (1, 0x1004_0003, 3)
    );
    assert_eq!(
        rt.mem.read_u32(rec + 40),
        0,
        "unwritten title data is unset"
    );
}

#[test]
fn startup_notifications_then_none() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_3000);
    let h = call(rt, &mut c, xam::xam_notify_create_listener, &[1, 1]);
    // The listener is waitable: set while anything is queued.
    rt.mem.write_u64(0xC010, 0); // a zero timeout
    let poll = |c: &mut Context, h| {
        call(
            rt,
            c,
            objects::nt_wait_for_single_object_ex,
            &[h, 1, 0, 0xC010],
        )
    };
    assert_eq!(poll(&mut c, h), 0);
    // Sign-in changed is waiting; asking for it by id takes it out of turn.
    assert_eq!(
        call(
            rt,
            &mut c,
            xam::x_notify_get_next,
            &[h, 0xA, 0xC000, 0xC004]
        ),
        1
    );
    assert_eq!((rt.mem.read_u32(0xC000), rt.mem.read_u32(0xC004)), (0xA, 1));
    let mut n = 0;
    while call(rt, &mut c, xam::x_notify_get_next, &[h, 0, 0xC000, 0xC004]) == 1 {
        n += 1;
    }
    assert_eq!(n, 7);
    assert_eq!(poll(&mut c, h), STATUS_TIMEOUT, "drained: reset");
    // Another area's listener starts empty, unset but still waitable.
    let other = call(rt, &mut c, xam::xam_notify_create_listener, &[0x20, 1]);
    assert_eq!(poll(&mut c, other), STATUS_TIMEOUT);
}

#[test]
fn affinity_moves_a_thread_to_its_processor() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_4000);
    call(rt, &mut c, objects::nt_create_event, &[0xD000, 0, 0, 0]);
    let ev = rt.mem.read_u32(0xD000) as u64;
    // Created suspended on processor 4 (mask 0x10 in the top byte).
    let flags = 1 | 0x10 << 24;
    call(
        rt,
        &mut c,
        threads::ex_create_thread,
        &[0xD010, 0, 0, 0, THREAD_ENTRY as u64, ev, flags],
    );
    let h = rt.mem.read_u32(0xD010) as u64;
    call(
        rt,
        &mut c,
        objects::ob_reference_object_by_handle,
        &[h, 0, 0xD020],
    );
    let t = rt.mem.read_u32(0xD020);
    assert_eq!(rt.mem.read_u8(t + 0xBF), 4);
    assert_eq!(
        call(
            rt,
            &mut c,
            threads::ke_set_affinity_thread,
            &[t as u64, 0x4, 0xD030]
        ),
        0x10
    );
    assert_eq!(rt.mem.read_u8(t + 0xBF), 2);
    call(rt, &mut c, threads::nt_resume_thread, &[h, 0]);
    rt.mem.write_u64(0xD040, (-50_000_000i64) as u64);
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_wait_for_single_object_ex,
            &[h, 1, 0, 0xD040]
        ),
        0
    );
}

#[test]
fn empty_enumerations_and_request_completion() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_5000);
    // Synchronous: no more files, zero items.
    assert_eq!(
        call(
            rt,
            &mut c,
            xam::xam_enumerate,
            &[0x1234, 0, 0xE100, 0x134, 0xE000, 0]
        ),
        18
    );
    assert_eq!(rt.mem.read_u32(0xE000), 0);
    // With a request block: pending, completed with success and no items.
    rt.mem.write_u32(0xE200, 997);
    assert_eq!(
        call(
            rt,
            &mut c,
            xam::xam_enumerate,
            &[0x1234, 0, 0xE100, 0x134, 0, 0xE200]
        ),
        997
    );
    assert_eq!(
        (
            rt.mem.read_u32(0xE200),
            rt.mem.read_u32(0xE204),
            rt.mem.read_u32(0xE218)
        ),
        (0, 0, 0)
    );
    // A failure's extended error is the system error code form.
    xam::complete(rt, &c, 0xE300, 18, 0);
    assert_eq!(rt.mem.read_u32(0xE318), 0x8007_0012);
}

/// Guest entry for the leak test: returns at once.
const QUICK_ENTRY: u32 = 0x8200_0100;
fn quick_entry(_: &Runtime, c: &mut Context) {
    c.r[3] = 0;
}

#[test]
fn ended_threads_give_back_their_stacks() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_B000);
    let used = || kernel::k().virt.lock().unwrap().usage().0;
    let before = used();
    // Each thread takes the header's 256 KB default stack; 16 of them would
    // hold 4 MB if their stacks were never freed.
    for i in 0..16u32 {
        call(
            rt,
            &mut c,
            threads::ex_create_thread,
            &[0x7000, 0, 0, 0, QUICK_ENTRY as u64, 0, 0],
        );
        let th = rt.mem.read_u32(0x7000) as u64;
        rt.mem.write_u64(0x7010, (-50_000_000i64) as u64);
        assert_eq!(
            call(
                rt,
                &mut c,
                objects::nt_wait_for_single_object_ex,
                &[th, 1, 0, 0x7010]
            ),
            0,
            "thread {i} ended"
        );
        // The watcher frees the stack just after signalling the object.
        std::thread::sleep(std::time::Duration::from_millis(20));
        call(rt, &mut c, objects::nt_close, &[th]);
    }
    let after = used();
    assert!(
        after < before + (1 << 20),
        "virtual memory grew from {before:#x} to {after:#x}"
    );
}

#[test]
fn closing_a_periodic_timer_stops_it() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_C000);
    // Notification timer, so it stays signalled once it fires.
    call(rt, &mut c, objects::nt_create_timer, &[0x7100, 0, 0]);
    let h = rt.mem.read_u32(0x7100) as u64;
    call(
        rt,
        &mut c,
        objects::ob_reference_object_by_handle,
        &[h, 0, 0x7104],
    );
    let a = rt.mem.read_u32(0x7104);
    rt.mem.write_u64(0x7110, (-10_000i64) as u64); // 1 ms, then every 2 ms
    assert_eq!(
        call(
            rt,
            &mut c,
            objects::nt_set_timer_ex,
            &[h, 0x7110, 0, 0, 0, 0, 2]
        ),
        0
    );
    let objects::KObj::Timer(ev, _) = &*objects::get(rt, a) else {
        panic!("not a timer")
    };
    let ev = ev.clone();
    assert!(
        ev.wait(Some(std::time::Duration::from_secs(5))),
        "timer fired"
    );
    assert_eq!(call(rt, &mut c, objects::nt_close, &[h]), 0);
    std::thread::sleep(std::time::Duration::from_millis(10));
    ev.reset();
    assert!(
        !ev.wait(Some(std::time::Duration::from_millis(50))),
        "a closed timer kept firing"
    );
}

#[test]
fn free_of_unknown_block_is_counted_and_heap_stays_whole() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_A000);
    let before = memory::UNKNOWN_FREES.load(std::sync::atomic::Ordering::Relaxed);
    let a = call(
        rt,
        &mut c,
        memory::ex_allocate_pool_type_with_tag,
        &[0x40, 0, 0],
    ) as u32;
    assert_ne!(a, 0);
    call(rt, &mut c, memory::ex_free_pool, &[a as u64]);
    // The second free of the same block and a free of a never-allocated one.
    call(rt, &mut c, memory::ex_free_pool, &[a as u64]);
    call(
        rt,
        &mut c,
        memory::mm_free_physical_memory,
        &[0, 0x1234_5000],
    );
    let after = memory::UNKNOWN_FREES.load(std::sync::atomic::Ordering::Relaxed);
    assert!(after - before >= 2, "{before} -> {after}");
    // The pool still hands out the freed block's space.
    let b = call(
        rt,
        &mut c,
        memory::ex_allocate_pool_type_with_tag,
        &[0x40, 0, 0],
    ) as u32;
    assert_ne!(b, 0);
    call(rt, &mut c, memory::ex_free_pool, &[b as u64]);
}

#[test]
fn render_callback_is_passed_the_address_of_its_argument() {
    let e = env();
    let cell = kernel::audio::callback_arg_cell(&e.rt, 0x4012_4780);
    assert_ne!(cell, 0x4012_4780);
    assert_eq!(e.rt.mem.read_u32(cell), 0x4012_4780);
}

#[test]
fn submitted_frames_reach_the_wav_as_stereo() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_B000);
    let path = std::env::temp_dir().join(format!("xenon-wav-{}.wav", std::process::id()));
    kernel::audio::start_wav(&path).unwrap();
    // Front left 0.5, front right -0.25, the other four channels silent.
    let frame = 0x3_0000u32;
    for i in 0..256u32 {
        rt.mem.write_u32(frame + 4 * i, 0.5f32.to_bits());
        rt.mem.write_u32(frame + 1024 + 4 * i, (-0.25f32).to_bits());
        for ch in 2..6 {
            rt.mem.write_u32(frame + ch * 1024 + 4 * i, 0);
        }
    }
    for _ in 0..2 {
        call(
            rt,
            &mut c,
            kernel::audio::x_audio_submit_render_driver_frame,
            &[0x4155_0000, frame as u64],
        );
    }
    // A second client is mixed in: its one frame lands on the first.
    call(
        rt,
        &mut c,
        kernel::audio::x_audio_submit_render_driver_frame,
        &[0x4155_0001, frame as u64],
    );
    kernel::audio::finish_wav();
    let w = xenon_audio::wav::read(&std::fs::read(&path).unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!((w.rate, w.channels, w.samples.len()), (48_000, 2, 1024));
    let (both, one) = w.samples.split_at(512);
    assert!(both
        .chunks(2)
        .all(|s| (s[0] - 1.0).abs() < 1e-3 && (s[1] + 0.5).abs() < 1e-3));
    assert!(one
        .chunks(2)
        .all(|s| (s[0] - 0.5).abs() < 1e-3 && (s[1] + 0.25).abs() < 1e-3));
}

/// Runs 20 decoder passes over a context whose buffer 0 holds 8 packets of
/// one silent frame each (frame i at bit i * 16384 + 32), with an 8-block
/// output ring the title reads in full after each pass. `words` sets the
/// loop fields. With `kick` the context comes from XMACreateContext and
/// each pass is a kick store, as the title makes it; otherwise each pass
/// calls the decoder directly. Returns the blocks written and the context,
/// or None without FFmpeg.
fn play_context(rt: &Runtime, kick: bool, words: impl Fn(&mut [u32; 10])) -> Option<(u32, u32)> {
    if let Err(e) = xenon_audio::ffmpeg::Ffmpeg::load() {
        assert!(
            std::env::var_os("XENON_REQUIRE_FFMPEG").is_none(),
            "no FFmpeg: {e}"
        );
        eprintln!("skipping: {e}");
        return None;
    }
    let (input, ring) = (
        memory::physical(rt, 8 * 2048, 2048),
        memory::physical(rt, 8 * 256, 256),
    );
    let ctx = if kick {
        let out = memory::physical(rt, 4, 4);
        let mut c = crate::ctx(0x1_E000);
        call(rt, &mut c, kernel::audio::xma_create_context, &[out as u64]);
        rt.mem.read_u32(out)
    } else {
        memory::physical(rt, 64, 256)
    };
    // The title's number for the context and the kick store that names it:
    // the decoder registers' kick words, a bit a context.
    let id = ((ctx & 0x1FFF_FFFF) - rt.mem.read_u32(0x7FEA_1800).swap_bytes()) >> 6;
    let kick_word = 0x7FEA_1940 + 4 * (id >> 5);
    let view = kernel::gpu::gpu_to_cpu;
    for i in 0..8 {
        rt.mem
            .write_bytes(view(input) + 2048 * i, &xenon_audio::xma::silent_packet());
    }
    rt.mem.write_bytes(view(ring), &[0xAA; 8 * 256]);
    // 8 packets in buffer 0 (valid), 8 output blocks; 8 subframes a pass,
    // 48 kHz mono, output valid; read offset at the first frame.
    let mut w = [
        8 | 1 << 20 | 8 << 22,
        8 << 20 | 3 << 27 | 1 << 31,
        32,
        0,
        0,
        input,
        0,
        ring,
        0,
        0,
    ];
    words(&mut w);
    for (i, w) in w.iter().enumerate() {
        rt.mem.write_u32(ctx + 4 * i as u32, *w);
    }
    let mut blocks = 0;
    for _ in 0..20 {
        let before = rt.mem.read_u32(ctx) >> 27 & 31;
        if kick {
            rt.write_u32_rev(kick_word, 1 << (id & 31));
        } else {
            assert!(kernel::sound::decode(rt, ctx));
        }
        let after = rt.mem.read_u32(ctx) >> 27 & 31;
        blocks += (after + 8 - before) % 8;
        // The title reads everything written.
        rt.mem.write_u32(ctx + 36, after);
    }
    let mut out = [0u8; 8 * 256];
    rt.mem.read_bytes(view(ring), &mut out);
    assert!(
        out.iter().all(|&b| b == 0),
        "ring holds something but silence"
    );
    if kick {
        let mut c = crate::ctx(0x1_E000);
        call(
            rt,
            &mut c,
            kernel::audio::xma_release_context,
            &[ctx as u64],
        );
    } else {
        kernel::sound::forget(ctx);
    }
    Some((blocks, ctx))
}

#[test]
fn decoder_context_plays_its_input_into_the_output_ring() {
    let e = env();
    let rt = &e.rt;
    let Some((blocks, ctx)) = play_context(rt, false, |_| ()) else {
        return;
    };
    let w0 = rt.mem.read_u32(ctx);
    assert_eq!(w0 >> 20 & 1, 0, "buffer 0 still valid: {w0:#x}");
    assert_eq!(
        rt.mem.read_u32(ctx + 16) >> 31,
        1,
        "current buffer not moved on"
    );
    // Every frame plays, the first one too: 8 frames of 512, 2 bytes each.
    assert_eq!(blocks, 32);
}

#[test]
fn decoder_context_decodes_a_pass_at_each_kick() {
    let e = env();
    let rt = &e.rt;
    // Through the title's own path: XMACreateContext, then kick stores.
    let Some((blocks, ctx)) = play_context(rt, true, |_| ()) else {
        return;
    };
    assert_eq!(blocks, 32);
    assert_eq!(rt.mem.read_u32(ctx) >> 20 & 1, 0, "buffer 0 still valid");
}

#[test]
fn decoder_context_writes_one_pass_a_round() {
    let e = env();
    let rt = &e.rt;
    // One subframe a pass: 20 rounds write 20 of the 32 blocks.
    let Some((blocks, _)) = play_context(rt, false, |w| w[1] = w[1] & !(0xf << 20) | 1 << 20)
    else {
        return;
    };
    assert_eq!(blocks, 20);
}

#[test]
fn decoder_context_takes_its_loop() {
    let e = env();
    let rt = &e.rt;
    // Loop twice from frame 0 to frame 1, ending after frame 1's subframe
    // 1 and skipping frame 0's first subframe on each return.
    let Some((blocks, ctx)) = play_context(rt, false, |w| {
        w[0] |= 2 << 12;
        w[1] |= 1 << 12 | 1 << 17;
        w[3] = 32;
        w[4] = 16384 + 32;
    }) else {
        return;
    };
    // 512 + 256, (384 + 256) twice, 512, then 6 frames of 512: 5376
    // samples, 2 bytes each.
    assert_eq!(blocks, 42);
    assert_eq!(
        rt.mem.read_u32(ctx) >> 12 & 0xff,
        0,
        "loop count not used up"
    );
}

#[test]
fn stall_report_names_the_lock_holder() {
    let e = env();
    let rt = &e.rt;
    let cs = 0x3_2000u64;
    let mut c = ctx(0x1_C000);
    call(rt, &mut c, objects::rtl_initialize_critical_section, &[cs]);
    assert_eq!(
        objects::describe(rt, cs as u32),
        "critical section, free, header type 0x01"
    );
    let rt2 = rt.clone();
    std::thread::Builder::new()
        .name("holder".into())
        .spawn(move || {
            let mut c = ctx(0x1_D000);
            // Register this thread's name with the activity list first.
            xenon_host::last_call();
            call(&rt2, &mut c, objects::rtl_enter_critical_section, &[cs]);
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(
        objects::describe(rt, cs as u32),
        "critical section, held by holder, header type 0x01"
    );
    assert_eq!(objects::describe(rt, 0x3_2100), "no host object");
    // A wait on a pointer to something else (here a code address, as the
    // first word of a vtable holds) makes an event of it; the report shows
    // the type byte no dispatcher object has.
    let not_an_object = 0x3_2200;
    rt.mem.write_u32(not_an_object, 0x8200_1234);
    // The signal word, which the report reads as the event's state.
    rt.mem.write_u32(not_an_object + 4, 0);
    objects::get(rt, not_an_object);
    assert_eq!(
        objects::describe(rt, not_an_object),
        "event, not set, header type 0x82 (no dispatcher object has it)"
    );
}

#[test]
fn guarded_memory_commits_what_the_kernel_hands_out() {
    use xenon_rt::guard::readable;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_E000);
    let (base, size) = (0x1_1000u32, 0x1_1004u32);
    rt.mem.write_u32(base, 0);
    rt.mem.write_u32(size, 0x3_0000);
    let r = call(
        rt,
        &mut c,
        memory::nt_allocate_virtual_memory,
        &[base as u64, size as u64, 0x3000, 4],
    );
    assert_eq!(r, 0);
    let a = rt.mem.read_u32(base);
    assert!(readable(a, 0x3_0000), "allocated range is committed");
    // The virtual range far above anything handed out stays reserved, as do
    // the gaps between the kernel's regions.
    assert!(!readable(0x7E00_0000, 4));
    assert!(!readable(0x3F80_0000, 4));
    assert!(!readable(0x9421_FFF8, 4));
    let p = call(
        rt,
        &mut c,
        memory::mm_allocate_physical_memory_ex,
        &[0, 0x2000, 4, 0, 0, 0x1000],
    ) as u32;
    assert!(readable(p, 0x2000));
    // The physical page is the same memory in every view.
    rt.mem.write_u32(p, 0x5A5A_5A5A);
    assert_eq!(
        rt.mem.read_u32((p & 0x1FFF_FFFF) | 0xC000_0000),
        0x5A5A_5A5A
    );
    call(rt, &mut c, memory::mm_free_physical_memory, &[0, p as u64]);
}

#[test]
fn pool_block_freed_as_physical_stays_live() {
    use std::sync::atomic::Ordering::Relaxed;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_F000);
    let a = call(
        rt,
        &mut c,
        memory::ex_allocate_pool_type_with_tag,
        &[0x30, 0, 0],
    );
    let before = memory::UNKNOWN_FREES.load(Relaxed);
    // The wrong call: counted (and logged with the pool block it hit), ignored.
    call(rt, &mut c, memory::mm_free_physical_memory, &[0, a]);
    assert!(memory::UNKNOWN_FREES.load(Relaxed) > before);
    assert_eq!(
        call(rt, &mut c, memory::mm_query_allocation_size, &[a]),
        0x30,
        "still live"
    );
    call(rt, &mut c, memory::ex_free_pool, &[a]);
    assert!(
        call(rt, &mut c, memory::mm_query_allocation_size, &[a]) == 0,
        "pool block freed by the right call"
    );
}

#[test]
fn persist_display_block_is_freed_as_physical() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_F800);
    let out = 0x1_2000u64;
    call(rt, &mut c, kernel::video::vd_persist_display, &[0, out]);
    let a = rt.mem.read_u32(out as u32);
    assert!((0xA000_0000..0xC000_0000).contains(&a), "{a:#x}");
    assert_ne!(
        call(rt, &mut c, memory::mm_query_allocation_size, &[a as u64]),
        0
    );
    // What the title does with it: the block must really go.
    call(rt, &mut c, memory::mm_free_physical_memory, &[1, a as u64]);
    assert_eq!(
        call(rt, &mut c, memory::mm_query_allocation_size, &[a as u64]),
        0
    );
}

/// Writes content data (type, display name, file name) at `p`.
fn content_data(rt: &Runtime, p: u32, ty: u32, display: &str, file: &str) {
    for (i, b) in xenon_host::kernel::xam::content_record(ty, display, file)
        .into_iter()
        .enumerate()
    {
        rt.mem.write_u8(p + i as u32, b);
    }
}

#[test]
fn saves_are_created_listed_and_reopened() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_7000);
    rt.mem.write_bytes(0xF000, b"save\0");
    content_data(rt, 0xF100, 1, "Slot 1", "SLOT1");
    // No request block (ninth argument, on the stack).
    rt.mem.write_u32(0x2_7054, 0);
    let create = |c: &mut Context, flags: u64| {
        call(
            rt,
            c,
            xam::xam_content_create_ex,
            &[0, 0xF000, 0xF100, flags, 0xF400, 0, 0, 0],
        )
    };
    // Open existing of a save that is not there fails; open always makes it.
    assert_eq!(create(&mut c, 3), 3);
    assert_eq!(create(&mut c, 4), 0);
    assert_eq!(rt.mem.read_u32(0xF400), 1, "created");
    // A file written through the root lands in the save folder.
    // Disposition 5: overwrite if it exists, else create.
    let r = call(
        rt,
        &mut c,
        files::nt_create_file,
        &[
            0xF500,
            0x4000_0000,
            attrs(rt, 0xF600, "save:\\data.bin"),
            0xF700,
            0,
            0,
            0,
            5,
        ],
    );
    assert_eq!(r, 0);
    let h = rt.mem.read_u32(0xF500);
    assert_ne!(h, 0, "file in the save opened");
    rt.mem.write_bytes(0xF800, b"progress");
    call(
        rt,
        &mut c,
        files::nt_write_file,
        &[h as u64, 0, 0, 0, 0xF700, 0xF800, 8, 0],
    );
    // A flush of the written save reaches the disk and succeeds.
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_flush_buffers_file,
            &[h as u64, 0xF700]
        ),
        0
    );
    call(rt, &mut c, objects::nt_close, &[h as u64]);
    call(rt, &mut c, xam::xam_content_close, &[0xF000, 0]);
    // Create new of an existing save fails; open existing finds it.
    assert_eq!(create(&mut c, 1), 183);
    assert_eq!(create(&mut c, 3), 0);
    assert_eq!(rt.mem.read_u32(0xF400), 2, "opened");
    call(rt, &mut c, xam::xam_content_close, &[0xF000, 0]);
    let data = e.game.parent().unwrap().join("data/content/SLOT1/data.bin");
    assert_eq!(std::fs::read(data).unwrap(), b"progress");
    // A handle only read from has nothing to flush (Windows cannot sync a
    // read-only handle); a handle that is not a file is refused.
    let r = call(
        rt,
        &mut c,
        files::nt_create_file,
        &[
            0xF500,
            0x8000_0000,
            attrs(rt, 0xF600, "game:\\a.txt"),
            0xF700,
            0,
            0,
            0,
            1,
        ],
    );
    assert_eq!(r, 0);
    let h = rt.mem.read_u32(0xF500);
    assert_eq!(
        call(
            rt,
            &mut c,
            files::nt_flush_buffers_file,
            &[h as u64, 0xF700]
        ),
        0
    );
    call(rt, &mut c, objects::nt_close, &[h as u64]);
    assert_eq!(
        call(rt, &mut c, files::nt_flush_buffers_file, &[0xDEAD, 0xF700]) as u32,
        0xC000_0008
    );
    // Listed by type with its display name, one per call, then the end.
    rt.mem.write_u32(0x2_7054, 0);
    call(
        rt,
        &mut c,
        xam::xam_content_create_enumerator,
        &[0, 1, 1, 0, 1, 0xF900, 0xF904],
    );
    assert_eq!(rt.mem.read_u32(0xF900), 0x134);
    let en = rt.mem.read_u32(0xF904) as u64;
    let r = call(
        rt,
        &mut c,
        xam::xam_enumerate,
        &[en, 0, 0xFA00, 0x134, 0xF908, 0],
    );
    assert_eq!((r, rt.mem.read_u32(0xF908)), (0, 1));
    let mut got = vec![0; 0x134];
    rt.mem.read_bytes(0xFA00, &mut got);
    assert_eq!(got, xam::content_record(1, "Slot 1", "SLOT1"));
    let r = call(
        rt,
        &mut c,
        xam::xam_enumerate,
        &[en, 0, 0xFA00, 0x134, 0xF908, 0],
    );
    assert_eq!((r, rt.mem.read_u32(0xF908)), (18, 0));
    // With a request block, as titles scan: the record and its count, then
    // success with zero at the end.
    let r = call(
        rt,
        &mut c,
        xam::xam_content_create_enumerator,
        &[0, 0, 1, 0, 4, 0xF900, 0xF904],
    );
    assert_eq!(r, 0);
    let en = rt.mem.read_u32(0xF904) as u64;
    for want in [1, 0] {
        rt.mem.write_u32(0xFF00, 997);
        rt.mem.write_u32(0xFF04, 0xFFFF);
        fill_bytes(rt, 0xFA00, 0x134);
        let r = call(
            rt,
            &mut c,
            xam::xam_enumerate,
            &[en, 0, 0xFA00, 0x134, 0, 0xFF00],
        );
        assert_eq!(r, 997);
        assert_eq!(
            (rt.mem.read_u32(0xFF00), rt.mem.read_u32(0xFF04)),
            (0, want)
        );
        if want == 1 {
            rt.mem.read_bytes(0xFA00, &mut got);
            assert_eq!(got, xam::content_record(1, "Slot 1", "SLOT1"));
        }
    }
    // Another type lists nothing.
    call(
        rt,
        &mut c,
        xam::xam_content_create_enumerator,
        &[0, 1, 2, 0, 1, 0xF900, 0xF904],
    );
    let en = rt.mem.read_u32(0xF904) as u64;
    let r = call(
        rt,
        &mut c,
        xam::xam_enumerate,
        &[en, 0, 0xFA00, 0x134, 0xF908, 0],
    );
    assert_eq!(r, 18);
    // Create always empties the save, keeping the old one aside until the
    // next create always.
    let data = e.game.parent().unwrap().join("data");
    assert_eq!(create(&mut c, 2), 0);
    assert_eq!(rt.mem.read_u32(0xF400), 1);
    assert!(!data.join("content/SLOT1/data.bin").exists());
    let bak = data.join("content.bak/SLOT1");
    assert_eq!(std::fs::read(bak.join("data.bin")).unwrap(), b"progress");
    // The kept copy is not a save: the listing still has the one record.
    let r = call(
        rt,
        &mut c,
        xam::xam_content_create_enumerator,
        &[0, 1, 1, 0, 4, 0xF900, 0xF904],
    );
    assert_eq!(r, 0);
    let en = rt.mem.read_u32(0xF904) as u64;
    call(
        rt,
        &mut c,
        xam::xam_enumerate,
        &[en, 0, 0xFA00, 4 * 0x134, 0xF908, 0],
    );
    assert_eq!(rt.mem.read_u32(0xF908), 1);
    rt.mem.read_bytes(0xFA00, &mut got);
    assert_eq!(got, xam::content_record(1, "Slot 1", "SLOT1"));
    // A newer save written and replaced again takes the old copy's place.
    std::fs::write(data.join("content/SLOT1/new.bin"), b"newer").unwrap();
    call(rt, &mut c, xam::xam_content_close, &[0xF000, 0]);
    assert_eq!(create(&mut c, 2), 0);
    call(rt, &mut c, xam::xam_content_close, &[0xF000, 0]);
    assert_eq!(std::fs::read(bak.join("new.bin")).unwrap(), b"newer");
    assert!(!bak.join("data.bin").exists());
    assert!(!data.join("content/SLOT1/new.bin").exists());
    // When the old save cannot be moved aside it is left, not deleted.
    std::fs::write(data.join("content/SLOT1/kept.bin"), b"kept").unwrap();
    std::fs::remove_dir_all(data.join("content.bak")).unwrap();
    std::fs::write(data.join("content.bak"), b"in the way").unwrap();
    assert_eq!(create(&mut c, 2), 0);
    call(rt, &mut c, xam::xam_content_close, &[0xF000, 0]);
    assert_eq!(
        std::fs::read(data.join("content/SLOT1/kept.bin")).unwrap(),
        b"kept"
    );
}

#[test]
fn message_box_reads_its_result_and_request_from_the_stack() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_B000);
    // Arguments 8 and 9 (result out, request block) at sp+0x54 and sp+0x5c.
    rt.mem.write_u32(0x2_B054, 0xFD00);
    rt.mem.write_u32(0x2_B05C, 0xFD10);
    rt.mem.write_u32(0xFD00, 7);
    rt.mem.write_bytes(0xFD10, &[0xCC; 0x1C]);
    rt.mem.write_u32(0xFD1C, 0); // no event
    let r = call(
        rt,
        &mut c,
        xam::xam_show_message_box_ui_ex,
        &[0, 0, 0, 1, 0, 0, 0, 0xFE00],
    );
    assert_eq!(r, 997, "pending, completed through the request block");
    assert_eq!(rt.mem.read_u32(0xFD00), 0, "first button");
    assert_eq!(
        (
            rt.mem.read_u32(0xFD10),
            rt.mem.read_u32(0xFD14),
            rt.mem.read_u32(0xFD28)
        ),
        (0, 0, 0)
    );
}

#[test]
fn media_player_says_the_title_controls_playback() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x2_9000);
    rt.mem.write_u32(0xFC00, 0x2003);
    rt.mem.write_u32(0xFC04, 0xFC10);
    rt.mem.write_u32(0xFC08, 0xFC14);
    rt.mem.write_u32(0xFC10, 7);
    rt.mem.write_u32(0xFC14, 7);
    let r = call(
        rt,
        &mut c,
        xam::x_msg_in_process_call,
        &[0xFA, 0x7_001B, 0xFC00, 12],
    );
    assert_eq!(r, 0);
    assert_eq!((rt.mem.read_u32(0xFC10), rt.mem.read_u32(0xFC14)), (0, 0));
    // Anything else is still refused.
    let r = call(
        rt,
        &mut c,
        xam::x_msg_in_process_call,
        &[0xFA, 0x7_0001, 0xFC00, 12],
    );
    assert_eq!(r as u32, 0x8007_0490);
}

/// Fills `n` bytes at `p` with 0xCC, so a test sees what a call wrote.
fn fill_bytes(rt: &Runtime, p: u32, n: u32) {
    rt.mem.write_bytes(p, &vec![0xCC; n as usize]);
}

// ---- network, offline --------------------------------------------------------

/// The XNet answer for a bad pointer.
const WSAEFAULT: u32 = 10014;

/// The pool's bytes in use, for tests that measure what a call keeps.
fn pool_used() -> u64 {
    kernel::k().pool.lock().unwrap().usage().0
}

/// A context on a guest thread of its own: calls that keep per-thread state
/// (the last error) need its thread object.
fn thread_ctx(rt: &Runtime) -> Context {
    threads::new_context(rt, 64 << 10).0
}

fn offline_error() -> u32 {
    net::answers(net::NetMode::Offline).error
}

fn last_error(rt: &Runtime, c: &mut Context) -> u32 {
    call(rt, c, net::net_wsa_get_last_error, &[]) as u32
}

#[test]
fn socket_errors_are_the_threads_last_error() {
    let e = env();
    let rt = &e.rt;
    let mut c = thread_ctx(rt);
    call(rt, &mut c, net::net_wsa_set_last_error, &[1234]);
    assert_eq!(last_error(rt, &mut c), 1234);
    // One place per thread object, where titles' GetLastError reads it.
    assert_eq!(rt.mem.read_u32(threads::current(rt, &c) + 0x160), 1234);
    // A failed socket call leaves the mode's error there.
    let r = call(
        rt,
        &mut c,
        net::net_getsockopt,
        &[0, 1, 0xFFFF, 0x1001, 0, 0],
    );
    assert_eq!(r as u32, u32::MAX);
    assert_eq!(last_error(rt, &mut c), offline_error());
    call(rt, &mut c, net::net_wsa_set_last_error, &[0]);
    let r = call(rt, &mut c, net::net_getpeername, &[0, 1, 0, 0]);
    assert_eq!(r as u32, u32::MAX);
    assert_eq!(last_error(rt, &mut c), offline_error());
    call(rt, &mut c, net::net_wsa_set_last_error, &[0]);
    assert_eq!(
        call(rt, &mut c, net::net_socket, &[0, 2, 1, 0]) as u32,
        u32::MAX
    );
    assert_eq!(last_error(rt, &mut c), offline_error());
    // Another thread keeps its own.
    let mut other = thread_ctx(rt);
    assert_eq!(last_error(rt, &mut other), 0);
}

#[test]
fn socket_events_wait_like_kernel_events() {
    let e = env();
    let rt = &e.rt;
    let mut c = thread_ctx(rt);
    let before = pool_used();
    let a = call(rt, &mut c, net::net_wsa_create_event, &[]);
    let b = call(rt, &mut c, net::net_wsa_create_event, &[]);
    assert!(a != 0 && b != 0 && a != b);
    // Each event is one 32-byte kernel header in the pool.
    assert_eq!(pool_used() - before, 2 * 0x20);
    let list = 0x3_8000;
    rt.mem.write_u32(list, a as u32);
    rt.mem.write_u32(list + 4, b as u32);
    rt.mem.write_u32(list + 8, 0xDEAD);
    let wait = |c: &mut Context, n: u64, all: u64, ms: u64| {
        call(
            rt,
            c,
            net::net_wsa_wait_for_multiple_events,
            &[n, list as u64, all, ms, 0],
        ) as u32
    };
    assert_eq!(wait(&mut c, 2, 0, 1), 0x102, "none set: timeout");
    call(rt, &mut c, objects::nt_set_event, &[b, 0]);
    assert_eq!(wait(&mut c, 2, 0, 1000), 1, "the index of the set one");
    assert_eq!(wait(&mut c, 2, 1, 1), 0x102, "not all set");
    call(rt, &mut c, objects::nt_set_event, &[a, 0]);
    assert_eq!(wait(&mut c, 2, 1, 1000), 0, "all set");
    // Bad counts and handles fail, with the reason as the last error.
    for (n, error) in [
        (0, kernel::ERROR_INVALID_PARAMETER),
        (65, kernel::ERROR_INVALID_PARAMETER),
        (3, kernel::ERROR_INVALID_HANDLE),
    ] {
        assert_eq!(wait(&mut c, n, 0, 0), u32::MAX, "{n} events");
        assert_eq!(last_error(rt, &mut c), error, "{n} events");
    }
    assert_eq!(call(rt, &mut c, net::net_wsa_close_event, &[a]), 1);
    assert_eq!(call(rt, &mut c, net::net_wsa_close_event, &[a]), 0);
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INVALID_HANDLE);
    assert_eq!(call(rt, &mut c, net::net_wsa_close_event, &[b]), 1);
}

#[test]
fn fd_is_set_reads_no_more_than_a_full_set() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x3_6000);
    let set = 0x3_9000;
    rt.mem.write_bytes(set, &[0; 0x200]);
    rt.mem.write_u32(set, 2);
    rt.mem.write_u32(set + 4, 5);
    rt.mem.write_u32(set + 8, 9);
    let is_set =
        |c: &mut Context, fd: u64, set: u32| call(rt, c, net::net_wsa_fd_is_set, &[fd, set as u64]);
    assert_eq!(is_set(&mut c, 9, set), 1);
    assert_eq!(is_set(&mut c, 7, set), 0);
    assert_eq!(is_set(&mut c, 9, 0), 0, "no set");
    // A count past a full set (64 sockets) from the title: the words after
    // the set are not read.
    rt.mem.write_u32(set, 1000);
    rt.mem.write_u32(set + 4 + 4 * 70, 77);
    assert_eq!(is_set(&mut c, 77, set), 0);
}

#[test]
fn xnet_random_bytes_and_system_link_keys() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x3_6000);
    let read = |p: u32, n: usize| {
        let mut b = vec![0; n];
        rt.mem.read_bytes(p, &mut b);
        b
    };
    let buf = 0x3_A000;
    rt.mem.write_bytes(buf, &[0; 96]);
    assert_eq!(
        call(rt, &mut c, net::net_x_net_random, &[0, buf as u64, 32]),
        0
    );
    assert_eq!(
        call(rt, &mut c, net::net_x_net_random, &[0, buf as u64 + 64, 32]),
        0
    );
    let (first, gap, second) = (read(buf, 32), read(buf + 32, 32), read(buf + 64, 32));
    assert!(first.iter().any(|&x| x != 0), "filled");
    assert_ne!(first, second, "a new draw each call");
    assert!(gap.iter().all(|&x| x == 0), "only the asked bytes");
    // A null buffer is refused; nothing to fill is fine.
    let r = call(rt, &mut c, net::net_x_net_random, &[0, 0, 4]);
    assert_eq!(r as u32, WSAEFAULT);
    assert_eq!(call(rt, &mut c, net::net_x_net_random, &[0, 0, 0]), 0);
    // Keys: random, and marked system link (top four bits of the id clear).
    let (id, key) = (0x3_A100u32, 0x3_A110u32);
    for _ in 0..8 {
        rt.mem.write_bytes(id, &[0xFF; 8]);
        rt.mem.write_bytes(key, &[0xFF; 16]);
        let r = call(
            rt,
            &mut c,
            net::net_x_net_create_key,
            &[0, id as u64, key as u64],
        );
        assert_eq!(r, 0);
        assert_eq!(rt.mem.read_u8(id) & 0xF0, 0, "system-link key id");
        assert_ne!(read(key, 16), [0xFF; 16], "key filled");
    }
    let r = call(rt, &mut c, net::net_x_net_create_key, &[0, 0, key as u64]);
    assert_eq!(r as u32, WSAEFAULT);
    let r = call(
        rt,
        &mut c,
        net::net_x_net_register_key,
        &[0, id as u64, key as u64],
    );
    assert_eq!(r, 0);
    let r = call(rt, &mut c, net::net_x_net_unregister_key, &[0, id as u64]);
    assert_eq!(r, 0);
}

#[test]
fn lookups_finish_at_once_offline_and_give_their_blocks_back() {
    let e = env();
    let rt = &e.rt;
    let mut c = thread_ctx(rt);
    let ev = call(rt, &mut c, net::net_wsa_create_event, &[]);
    let list = 0x3_B200;
    rt.mem.write_u32(list, ev as u32);
    let host = 0x3_B000u64;
    rt.mem.write_bytes(host as u32, b"example.com\0");
    let out = 0x3_B100;
    let wait = |c: &mut Context| {
        call(
            rt,
            c,
            net::net_wsa_wait_for_multiple_events,
            &[1, list as u64, 0, 0, 0],
        )
    };
    let before = pool_used();

    let r = call(rt, &mut c, net::net_x_net_dns_lookup, &[0, host, ev, out]);
    assert_eq!(r, 0);
    let dns = rt.mem.read_u32(out as u32);
    assert_eq!(rt.mem.read_u32(dns), offline_error(), "finished, failed");
    assert_eq!(rt.mem.read_u32(dns + 4), 0, "no addresses");
    assert!(pool_used() > before);
    assert_eq!(wait(&mut c), 0, "its event is set");
    call(rt, &mut c, net::net_x_net_dns_release, &[0, dns as u64]);
    assert_eq!(pool_used(), before, "the block is given back");

    call(rt, &mut c, objects::nt_clear_event, &[ev]);
    let r = call(
        rt,
        &mut c,
        net::net_x_net_qos_service_lookup,
        &[0, 0, ev, out],
    );
    assert_eq!(r, 0);
    let qos = rt.mem.read_u32(out as u32);
    assert_eq!(
        (rt.mem.read_u32(qos), rt.mem.read_u32(qos + 4)),
        (1, 0),
        "one service, none pending"
    );
    assert_eq!(rt.mem.read_u8(qos + 8), 1, "its probe finished, unanswered");
    assert_eq!(wait(&mut c), 0, "its event is set");
    call(rt, &mut c, net::net_x_net_qos_release, &[0, qos as u64]);
    assert_eq!(pool_used(), before, "the block is given back");

    // No place for the result: refused, nothing kept.
    let r = call(rt, &mut c, net::net_x_net_dns_lookup, &[0, host, 0, 0]);
    assert_eq!(r as u32, WSAEFAULT);
    let r = call(rt, &mut c, net::net_x_net_qos_service_lookup, &[0, 0, 0, 0]);
    assert_eq!(r as u32, WSAEFAULT);
    assert_eq!(pool_used(), before);
    // Secure connections and the configuration status: the mode's error.
    let r = call(rt, &mut c, net::net_x_net_connect, &[0, 0x0100_007F]);
    assert_eq!(r as u32, offline_error());
    let r = call(rt, &mut c, net::net_xnp_get_config_status, &[0, 0]);
    assert_eq!(r as u32, offline_error());
    call(rt, &mut c, net::net_wsa_close_event, &[ev]);
}

#[test]
fn http_sessions_open_but_requests_fail_offline() {
    let e = env();
    let rt = &e.rt;
    let mut c = thread_ctx(rt);
    let host = 0x3_C000u64;
    rt.mem.write_bytes(host as u32, b"example.com\0");
    assert_eq!(call(rt, &mut c, http::net_x_http_startup, &[0, 0, 0]), 1);
    let session = call(rt, &mut c, http::net_x_http_open, &[0, 0, 0, 0, 0, 0]);
    assert_ne!(session, 0);
    let conn = call(
        rt,
        &mut c,
        http::net_x_http_connect,
        &[0, session, host, 80, 0],
    );
    assert_ne!(conn, 0);
    let req = call(
        rt,
        &mut c,
        http::net_x_http_open_request,
        &[0, conn, 0, 0, 0, 0, 0, 0],
    );
    assert_ne!(req, 0);
    let r = call(
        rt,
        &mut c,
        http::net_x_http_set_status_callback,
        &[0, req, 0x8200_0000, 0xFFFF_FFFF, 0],
    );
    assert_eq!(r, 0, "no previous callback");
    let steps: [fn(&Runtime, &mut Context); 3] = [
        http::net_x_http_send_request,
        http::net_x_http_receive_response,
        http::net_x_http_query_headers,
    ];
    for step in steps {
        assert_eq!(call(rt, &mut c, step, &[0, req, 0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(last_error(rt, &mut c), offline_error());
    }
    let read = 0x3_C100;
    rt.mem.write_u32(read, 0xCCCC);
    let r = call(
        rt,
        &mut c,
        http::net_x_http_read_data,
        &[0, req, 0x3_C200, 16, read as u64],
    );
    assert_eq!(r, 0);
    assert_eq!(rt.mem.read_u32(read), 0, "no bytes read");
    let r = call(rt, &mut c, http::net_x_http_do_work, &[0, session, 100]);
    assert_eq!(r, 1);

    // Handles it never gave out are refused as such.
    let bad = 0xDEAD;
    let r = call(rt, &mut c, http::net_x_http_connect, &[0, bad, host, 80, 0]);
    assert_eq!(r, 0);
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INVALID_HANDLE);
    call(rt, &mut c, net::net_wsa_set_last_error, &[0]);
    assert_eq!(
        call(rt, &mut c, http::net_x_http_send_request, &[0, bad]),
        0
    );
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INVALID_HANDLE);
    let r = call(
        rt,
        &mut c,
        http::net_x_http_set_status_callback,
        &[0, bad, 0, 0, 0],
    );
    assert_eq!(r as u32, u32::MAX);
    assert_eq!(call(rt, &mut c, http::net_x_http_do_work, &[0, bad, 0]), 0);

    let close = |c: &mut Context, h: u64| call(rt, c, http::net_x_http_close_handle, &[0, h]);
    assert_eq!(close(&mut c, req), 1);
    assert_eq!(close(&mut c, req), 0);
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INVALID_HANDLE);
    assert_eq!(close(&mut c, conn), 1);
    assert_eq!(close(&mut c, session), 1);
    assert_eq!(call(rt, &mut c, http::net_x_http_shutdown, &[0]), 1);
}

#[test]
fn crack_url_copies_or_points_at_each_part() {
    let e = env();
    let rt = &e.rt;
    let mut c = thread_ctx(rt);
    let url = 0x3_D000u32;
    rt.mem
        .write_bytes(url, b"https://user:pw@example.com:8443/a/b?q=1\0");
    let comps = 0x3_D100u32;
    let (host, extra) = (0x3_D200u32, 0x3_D300u32);
    // What the caller asks for, set again before each call as the call
    // overwrites it: the host into a buffer; the path pointed at inside the
    // URL (no buffer, a nonzero length); the extra into a buffer of
    // `extra_size`; nothing else.
    let ask = |extra_size: u32| {
        rt.mem.write_bytes(comps, &[0; 0x3C]);
        rt.mem.write_u32(comps, 0x3C);
        rt.mem.write_u32(comps + 0x10, host);
        rt.mem.write_u32(comps + 0x14, 64);
        rt.mem.write_u32(comps + 0x30, 1);
        rt.mem.write_u32(comps + 0x34, extra);
        rt.mem.write_u32(comps + 0x38, extra_size);
    };
    let crack = |c: &mut Context, url: u32, len: u64| {
        call(
            rt,
            c,
            http::net_x_http_crack_url,
            &[0, url as u64, len, 0, comps as u64],
        )
    };
    // Too small for "?q=1" and its terminator.
    ask(4);
    assert_eq!(crack(&mut c, url, 0), 0);
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(rt.mem.read_u32(comps + 0x38), 5, "the size it needs");
    ask(5);
    assert_eq!(crack(&mut c, url, 0), 1);
    assert_eq!(rt.mem.read_u32(comps + 0x0C), 2, "https");
    assert_eq!(rt.mem.read_u16(comps + 0x18), 8443);
    assert_eq!(kernel::cstr(rt, host), "example.com");
    assert_eq!(rt.mem.read_u32(comps + 0x14), 11);
    assert_eq!(
        (rt.mem.read_u32(comps + 0x2C), rt.mem.read_u32(comps + 0x30)),
        (url + 32, 4),
        "the path, inside the URL"
    );
    assert_eq!(kernel::cstr(rt, extra), "?q=1");
    assert_eq!(
        (rt.mem.read_u32(comps + 0x1C), rt.mem.read_u32(comps + 0x20)),
        (0, 0),
        "the user, not asked for"
    );
    // A length cuts the URL before its path.
    ask(5);
    assert_eq!(crack(&mut c, url, 32), 1);
    assert_eq!(rt.mem.read_u32(comps + 0x30), 0);
    // Bad input.
    rt.mem.write_bytes(0x3_D400, b"ftp://h/\0");
    assert_eq!(crack(&mut c, 0x3_D400, 0), 0);
    assert_eq!(last_error(rt, &mut c), 12006, "unknown scheme");
    assert_eq!(crack(&mut c, 0, 0), 0);
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INVALID_PARAMETER);
    // A struct of the wrong size is refused before anything is written.
    ask(5);
    rt.mem.write_u32(comps, 0x3C - 4);
    assert_eq!(crack(&mut c, url, 0), 0);
    assert_eq!(last_error(rt, &mut c), kernel::ERROR_INVALID_PARAMETER);
    assert_eq!(rt.mem.read_u32(comps + 0x0C), 0, "no scheme written");
}

#[test]
fn xauth_starts_but_gives_no_token_offline() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x3_6000);
    assert_eq!(call(rt, &mut c, http::xamp_x_auth_startup, &[0x3_E000]), 0);
    let r = call(rt, &mut c, http::xam_get_token, &[0, 0, 0, 0, 0]);
    assert_eq!(
        r as u32,
        kernel::hresult_from_win32(kernel::ERROR_NOT_LOGGED_ON)
    );
    assert!((r as i64) < 0, "a failure to an HRESULT check too");
    assert_eq!(call(rt, &mut c, http::xamp_x_auth_get_title_buffer, &[]), 0);
    let count = 0x3_E100;
    rt.mem.write_u32(count, 7);
    call(rt, &mut c, http::xamp_x_auth_shutdown, &[count as u64]);
    assert_eq!(rt.mem.read_u32(count), 0, "no title buffer to give back");
}

/// Writes a zero-terminated big-endian UTF-16 string at `p`.
fn write_wide(rt: &Runtime, p: u32, s: &str) {
    for (i, ch) in s.encode_utf16().chain([0]).enumerate() {
        rt.mem.write_u16(p + 2 * i as u32, ch);
    }
}

#[test]
fn snprintf_reads_arguments_from_r6_then_the_stack_and_truncates() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    rt.mem.write_bytes(0x4_0000, b"%d %d %d %d %d %s\0");
    rt.mem.write_bytes(0x4_0040, b"six\0");
    // The sixth argument is the first on the stack (sp+0x50).
    rt.mem.write_u64(0x4_F050, 0x4_0040);
    let args = [0x4_0100, 64, 0x4_0000, 1, 2, 3, 4, 5];
    assert_eq!(call(rt, &mut c, rtl::snprintf, &args), 13);
    assert_eq!(kernel::cstr(rt, 0x4_0100), "1 2 3 4 5 six");
    // Too long: as many bytes as fit, no terminator, and -1.
    rt.mem.write_bytes(0x4_0080, b"hello world\0");
    fill_bytes(rt, 0x4_0200, 8);
    let r = call(rt, &mut c, rtl::snprintf, &[0x4_0200, 5, 0x4_0080]);
    assert_eq!(r, u64::MAX);
    let mut b = [0u8; 6];
    rt.mem.read_bytes(0x4_0200, &mut b);
    assert_eq!(&b, b"hello\xCC");
    // An exact fit is not an overflow: every byte, no terminator, and the
    // length.
    rt.mem.write_bytes(0x4_0080, b"hello\0");
    fill_bytes(rt, 0x4_0200, 8);
    let r = call(rt, &mut c, rtl::snprintf, &[0x4_0200, 5, 0x4_0080]);
    assert_eq!(r, 5);
    rt.mem.read_bytes(0x4_0200, &mut b);
    assert_eq!(&b, b"hello\xCC");
}

#[test]
fn vsnprintf_shares_the_size_limit() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    rt.mem.write_bytes(0x4_0000, b"hello\0");
    let mut b = [0u8; 6];
    // (size, result, bytes after the call): room for the terminator, an
    // exact fit without one, and one byte short.
    for (n, want, bytes) in [
        (6, 5, b"hello\0"),
        (5, 5, b"hello\xCC"),
        (4, u64::MAX, b"hell\xCC\xCC"),
    ] {
        fill_bytes(rt, 0x4_0200, 8);
        // No conversions, so the argument list is never read.
        let r = call(rt, &mut c, rtl::vsnprintf, &[0x4_0200, n, 0x4_0000, 0]);
        assert_eq!(r, want, "size {n}");
        rt.mem.read_bytes(0x4_0200, &mut b);
        assert_eq!(&b, bytes, "size {n}");
    }
}

#[test]
fn gathered_pages_are_written_in_order() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    rt.mem.write_u32(0x4_F054, 0); // create options (ninth argument)
    let a = attrs(rt, 0x4_0000, "cache:\\gather.bin");
    // Disposition 5: overwrite if it exists, else create.
    let r = call(
        rt,
        &mut c,
        files::nt_create_file,
        &[0x4_0100, 0x4000_0000, a, 0x4_0110, 0, 0, 0, 5],
    );
    assert_eq!(r, 0);
    let h = rt.mem.read_u32(0x4_0100) as u64;
    // A full page from one buffer, then 16 bytes from another.
    rt.mem.write_bytes(0x4_2000, &[0x11; 0x1000]);
    rt.mem.write_bytes(0x4_4000, &[0x22; 0x10]);
    rt.mem.write_u32(0x4_1000, 0x4_2000);
    rt.mem.write_u32(0x4_1008, 0x4_4000);
    rt.mem.write_u64(0x4_1100, 0);
    let len = 0x1010;
    let args = [h, 0, 0, 0, 0x4_0110, 0x4_1000, len, 0x4_1100];
    assert_eq!(call(rt, &mut c, files::nt_write_file_gather, &args), 0);
    assert_eq!(
        (rt.mem.read_u32(0x4_0110), rt.mem.read_u32(0x4_0114)),
        (0, len as u32)
    );
    call(rt, &mut c, objects::nt_close, &[h]);
    let path = e.game.parent().unwrap().join("data/cache/gather.bin");
    let mut want = vec![0x11; 0x1000];
    want.extend([0x22; 0x10]);
    assert_eq!(std::fs::read(&path).unwrap(), want);
    std::fs::remove_file(path).unwrap();
    let args = [0xDEAD, 0, 0, 0, 0x4_0110, 0x4_1000, len, 0x4_1100];
    assert_eq!(
        call(rt, &mut c, files::nt_write_file_gather, &args) as u32,
        0xC000_0008
    );
}

#[test]
fn memory_statistics_follow_the_heaps() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    let p = 0x4_0000;
    // The size word comes first: a wrong one is refused, nothing written.
    fill_bytes(rt, p, memory::STATISTICS_BYTES);
    rt.mem.write_u32(p, 0);
    let r = call(rt, &mut c, memory::mm_query_statistics, &[p as u64]);
    assert_eq!(r as u32, 0xC000_000D);
    assert_eq!(rt.mem.read_u32(p + 4), 0xCCCC_CCCC);
    let query = |c: &mut Context| {
        rt.mem.write_u32(p, memory::STATISTICS_BYTES);
        assert_eq!(call(rt, c, memory::mm_query_statistics, &[p as u64]), 0);
        // (available pages, physical pages)
        (rt.mem.read_u32(p + 12), rt.mem.read_u32(p + 24))
    };
    let before = query(&mut c);
    // 512 MB of 4 KB pages, the highest one, the virtual range, the image.
    assert_eq!(rt.mem.read_u32(p + 4), 0x2_0000);
    assert_eq!(rt.mem.read_u32(p + 100), 0x1_FFFF);
    assert_eq!(rt.mem.read_u32(p + 16), 0x3F00_0000);
    assert_eq!(rt.mem.read_u32(p + 36), 1);
    // Three more physical pages in use: three fewer available.
    let a = call(
        rt,
        &mut c,
        memory::mm_allocate_physical_memory_ex,
        &[0, 0x3000, 4, 0, 0, 0x1000],
    );
    let during = query(&mut c);
    call(rt, &mut c, memory::mm_free_physical_memory, &[0, a]);
    assert_eq!(during, (before.0 - 3, before.1 + 3));
    assert_eq!(query(&mut c), before);
    // A large reservation (MEM_RESERVE, nothing committed) uses no
    // physical memory: the available pages stay as they were.
    let (base, size) = (0x4_1000, 0x4_1004);
    rt.mem.write_u32(base, 0);
    rt.mem.write_u32(size, 0x2000_0000);
    let args = [base as u64, size as u64, 0x2000, 4];
    assert_eq!(
        call(rt, &mut c, memory::nt_allocate_virtual_memory, &args),
        0
    );
    let reserved = query(&mut c);
    let args = [base as u64, size as u64, 0x8000];
    assert_eq!(call(rt, &mut c, memory::nt_free_virtual_memory, &args), 0);
    assert_eq!(reserved, before);
}

#[test]
fn io_space_is_the_physical_view_and_protection_stays_read_write() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    let map = |c: &mut Context, a: u64, size: u64| {
        call(rt, c, memory::mm_map_io_space, &[2, a, size, 0x404]) as u32
    };
    assert_eq!(map(&mut c, 0x0012_3400, 0x40), 0xA012_3400);
    assert_eq!(map(&mut c, 0xA012_3400, 0x40), 0xA012_3400);
    // Past the end of physical memory, or not memory at all.
    assert_eq!(map(&mut c, 0x1FFF_FFF0, 0x40), 0);
    assert_eq!(map(&mut c, 0x7FEA_0000, 0x40), 0);
    // A view address must stay inside its view, and must not wrap.
    assert_eq!(map(&mut c, 0xBFFF_FFF0, 0x10), 0xBFFF_FFF0);
    assert_eq!(map(&mut c, 0xBFFF_FFF0, 0x40), 0);
    assert_eq!(map(&mut c, 0xFFFF_FFF0, 0x40), 0);
    let a = call(
        rt,
        &mut c,
        memory::ex_allocate_pool_type_with_tag,
        &[0x40, 0, 0],
    );
    // Read only (2) is not kept: the block still reads as read-write (4).
    call(rt, &mut c, memory::mm_set_address_protect, &[a, 0x40, 2]);
    assert_eq!(call(rt, &mut c, memory::mm_query_address_protect, &[a]), 4);
    call(rt, &mut c, memory::ex_free_pool, &[a]);
}

#[test]
fn ducker_settings_are_zero() {
    use kernel::audio;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    assert_eq!(call(rt, &mut c, audio::x_audio_enable_ducker, &[1]), 0);
    let getters: [fn(&Runtime, &mut Context); 5] = [
        audio::x_audio_get_ducker_level,
        audio::x_audio_get_ducker_threshold,
        audio::x_audio_get_ducker_attack_time,
        audio::x_audio_get_ducker_release_time,
        audio::x_audio_get_ducker_hold_time,
    ];
    for get in getters {
        rt.mem.write_u32(0x4_0000, 0xCCCC_CCCC);
        assert_eq!(call(rt, &mut c, get, &[0x4_0000]), 0);
        assert_eq!(rt.mem.read_u32(0x4_0000), 0);
        assert_eq!(call(rt, &mut c, get, &[0]) as u32, 0x8007_0057);
    }
}

#[test]
fn content_delete_removes_a_closed_package_only() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    let data = e.game.parent().unwrap().join("data");
    // A type no other test lists, so a left-over package changes nothing.
    let ty = 0x0009_0000;
    rt.mem.write_bytes(0x4_0000, b"del\0");
    content_data(rt, 0x4_0100, ty, "To delete", "DEL1");
    rt.mem.write_u32(0x4_F054, 0); // no request block (ninth argument)
    let r = call(
        rt,
        &mut c,
        xam::xam_content_create_ex,
        &[0, 0x4_0000, 0x4_0100, 4, 0x4_0400, 0, 0, 0],
    );
    assert_eq!(r, 0);
    let dir = data.join("content/DEL1");
    std::fs::write(dir.join("save.bin"), b"x").unwrap();
    let delete =
        |c: &mut Context, p: u64, ov: u64| call(rt, c, xam::xam_content_delete, &[0, p, ov]);
    // Open: refused, nothing removed.
    assert_eq!(delete(&mut c, 0x4_0100, 0), 5);
    assert!(dir.join("save.bin").exists());
    call(rt, &mut c, xam::xam_content_close, &[0x4_0000, 0]);
    assert_eq!(delete(&mut c, 0x4_0100, 0), 0);
    assert!(!dir.exists());
    assert!(!data.join("content/DEL1.meta").exists());
    // Gone: not found, also through a request block.
    assert_eq!(delete(&mut c, 0x4_0100, 0), 2);
    rt.mem.write_u32(0x4_0500 + 0xC, 0); // no event
    assert_eq!(delete(&mut c, 0x4_0100, 0x4_0500), 997);
    assert_eq!(rt.mem.read_u32(0x4_0500), 2);
    // A name of dots names no package: the content and data folders stay.
    for name in [".", ".."] {
        content_data(rt, 0x4_0100, ty, "Dots", name);
        assert_eq!(delete(&mut c, 0x4_0100, 0), 2, "{name}");
        assert!(data.join("content").is_dir(), "{name}");
        assert!(data.join("cache").is_dir(), "{name}");
    }
}

#[test]
fn only_the_hard_disk_is_connected() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    let state = xam::xam_content_get_device_state;
    assert_eq!(call(rt, &mut c, state, &[1, 0]), 0);
    assert_eq!(call(rt, &mut c, state, &[2, 0]), 1167);
    rt.mem.write_u32(0x4_0000 + 0xC, 0); // no event
    assert_eq!(call(rt, &mut c, state, &[2, 0x4_0000]), 997);
    assert_eq!(
        (rt.mem.read_u32(0x4_0000), rt.mem.read_u32(0x4_0018)),
        (1167, 0x8007_048F)
    );
}

#[test]
fn title_id_language_and_no_launch_data() {
    use xenon_host::kernel::{table, xam};
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    assert_eq!(
        call(rt, &mut c, xam::xam_get_current_title_id, &[]),
        TITLE_ID as u64
    );
    // Both language exports and the language setting (3.9) agree.
    let xam_fn = |ord: u16| table::XAM.iter().find(|x| x.0 == ord).unwrap().2;
    assert_eq!(call(rt, &mut c, xam_fn(973), &[]), xam::LANGUAGE as u64);
    assert_eq!(call(rt, &mut c, xam_fn(978), &[]), xam::LANGUAGE as u64);
    let r = call(
        rt,
        &mut c,
        rtl::ex_get_x_config_setting,
        &[3, 9, 0x4_0000, 4, 0],
    );
    assert_eq!((r, rt.mem.read_u32(0x4_0000)), (0, xam::LANGUAGE));
    // Launch data is dropped; there is none to read.
    rt.mem.write_bytes(0x4_0100, b"data");
    assert_eq!(
        call(rt, &mut c, xam::xam_loader_set_launch_data, &[0x4_0100, 4]),
        0
    );
    rt.mem.write_u32(0x4_0200, 7);
    assert_eq!(
        call(
            rt,
            &mut c,
            xam::xam_loader_get_launch_data_size,
            &[0x4_0200]
        ),
        1168
    );
    assert_eq!(rt.mem.read_u32(0x4_0200), 0);
    assert_eq!(
        call(rt, &mut c, xam::xam_loader_get_launch_data_size, &[0]),
        87
    );
    fill_bytes(rt, 0x4_0300, 4);
    assert_eq!(
        call(rt, &mut c, xam::xam_loader_get_launch_data, &[0x4_0300, 4]),
        1168
    );
    assert_eq!(rt.mem.read_u32(0x4_0300), 0xCCCC_CCCC);
    // No custom action was pressed: false, and nothing written.
    fill_bytes(rt, 0x4_0400, 16);
    let args = [0x4_0400, 0x4_0404, 0x4_0408];
    assert_eq!(
        call(rt, &mut c, xam::x_custom_get_last_action_press, &args),
        0
    );
    assert_eq!(rt.mem.read_u64(0x4_0408), 0xCCCC_CCCC_CCCC_CCCC);
}

#[test]
fn keyboard_answers_its_default_text() {
    use xenon_host::kernel::xam;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    write_wide(rt, 0x4_0000, "Name");
    let (buf, ov) = (0x4_0100u32, 0x4_0200u32);
    let keyboard = |c: &mut Context, default: u64, buf: u64, chars: u64, ov: u64| {
        call(
            rt,
            c,
            xam::xam_show_keyboard_ui,
            &[0, 0, default, 0, 0, buf, chars, ov],
        )
    };
    fill_bytes(rt, buf, 0x40);
    rt.mem.write_u32(ov + 0xC, 0); // no event
    assert_eq!(keyboard(&mut c, 0x4_0000, buf as u64, 16, ov as u64), 997);
    assert_eq!(rt.mem.read_u32(ov), 0);
    assert_eq!(rtl::wstr(rt, buf), "Name");
    // Cut to fit with its terminator; the rest of the buffer untouched.
    fill_bytes(rt, buf, 0x40);
    assert_eq!(keyboard(&mut c, 0x4_0000, buf as u64, 3, 0), 0);
    assert_eq!(rtl::wstr(rt, buf), "Na");
    assert_eq!(rt.mem.read_u16(buf + 6), 0xCCCC);
    // No default text: empty.
    assert_eq!(keyboard(&mut c, 0, buf as u64, 16, 0), 0);
    assert_eq!(rt.mem.read_u16(buf), 0);
    // Nowhere to answer.
    assert_eq!(keyboard(&mut c, 0x4_0000, 0, 16, 0), 87);
    fill_bytes(rt, buf, 0x40);
    assert_eq!(keyboard(&mut c, 0x4_0000, buf as u64, 0, 0), 87);
    assert_eq!(rt.mem.read_u16(buf), 0xCCCC);
}

#[test]
fn local_profile_device_context_age_and_achievements() {
    use xenon_host::kernel::{profile, xam};
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x4_F000);
    let out = 0x4_0000u32;
    let context = profile::xam_user_get_device_context;
    for user in [0, 0xFF] {
        rt.mem.write_u32(out, 0xCCCC_CCCC);
        assert_eq!(call(rt, &mut c, context, &[user, 0, out as u64]), 0);
        assert_eq!(rt.mem.read_u32(out), 0);
    }
    rt.mem.write_u32(out, 0xCCCC_CCCC);
    let r = call(rt, &mut c, context, &[1, 0, out as u64]);
    assert_eq!((r as u32, rt.mem.read_u32(out)), (0x8007_048F, 0));
    assert_eq!(call(rt, &mut c, context, &[0, 0, 0]) as u32, 0x8007_0057);
    let age = profile::xam_user_get_age_group;
    assert_eq!(call(rt, &mut c, age, &[0, out as u64, 0]), 0);
    assert_eq!(rt.mem.read_u32(out), 2, "adult");
    rt.mem.write_u32(out, 0xCCCC_CCCC);
    assert_eq!(call(rt, &mut c, age, &[1, out as u64, 0]), 1317);
    assert_eq!(rt.mem.read_u32(out), 0xCCCC_CCCC);
    assert_eq!(call(rt, &mut c, age, &[0, 0, 0]), 87);
    rt.mem.write_u32(0x4_0100 + 0xC, 0); // no event
    assert_eq!(call(rt, &mut c, age, &[0, out as u64, 0x4_0100]), 997);
    assert_eq!(rt.mem.read_u32(0x4_0100), 0);
    let achievements = xam::xam_show_achievements_ui;
    assert_eq!(call(rt, &mut c, achievements, &[0, TITLE_ID as u64]), 0);
    assert_eq!(call(rt, &mut c, achievements, &[1, TITLE_ID as u64]), 1317);
}

#[test]
fn other_modules_are_never_loaded() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x5_8000);
    let (name, out) = (0x5_0300u32, 0x5_0340u32);
    for module in ["xam.xex", "xboxkrnl.exe"] {
        rt.mem.write_bytes(name, format!("{module}\0").as_bytes());
        rt.mem.write_u32(out, 0xCCCC_CCCC);
        let r = call(
            rt,
            &mut c,
            rtl::xex_load_image,
            &[name as u64, 0, 0, out as u64],
        );
        assert_eq!(r, NOT_FOUND, "{module}");
        assert_eq!(rt.mem.read_u32(out), 0, "{module}: no handle");
        rt.mem.write_u32(out, 0xCCCC_CCCC);
        let r = call(
            rt,
            &mut c,
            rtl::xex_get_module_handle,
            &[name as u64, out as u64],
        );
        assert_eq!(r, NOT_FOUND, "{module}");
        assert_eq!(rt.mem.read_u32(out), 0, "{module}: no handle");
    }
    // No handle pointer: still a clean failure.
    assert_eq!(
        call(rt, &mut c, rtl::xex_load_image, &[name as u64, 0, 0, 0]),
        NOT_FOUND
    );
    // A lookup through the null handle fails and leaves a null result,
    // which the new title tests before using it.
    rt.mem.write_u32(out, 0xCCCC_CCCC);
    let r = call(
        rt,
        &mut c,
        rtl::xex_get_procedure_address,
        &[0, 5, out as u64],
    );
    assert_eq!(r, NOT_FOUND);
    assert_eq!(rt.mem.read_u32(out), 0);
    // Unloading takes any handle, 0 included.
    assert_eq!(call(rt, &mut c, rtl::xex_unload_image, &[0]), 0);
}

#[test]
fn process_type_and_priority_stay_fixed() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x5_8000);
    call(rt, &mut c, threads::ke_set_current_process_type, &[2]);
    assert_eq!(
        call(rt, &mut c, threads::ke_get_current_process_type, &[]),
        1,
        "still a title process"
    );
    call(
        rt,
        &mut c,
        threads::ke_set_base_priority_thread,
        &[0x5_0000, 2],
    );
    assert_eq!(
        call(
            rt,
            &mut c,
            threads::ke_query_base_priority_thread,
            &[0x5_0000]
        ),
        0,
        "normal priority"
    );
    assert_eq!(call(rt, &mut c, threads::nt_yield_execution, &[]), 0);
}

/// NtYieldExecution shares the zero-delay backoff: once a thread has yielded
/// 64 times back to back, each further yield sleeps 200 us, so a guest
/// spin-wait does not burn a whole host core.
#[test]
fn polled_yield_backs_off() {
    const YIELDS_BEFORE_SLEEP: u32 = 64;
    const SLEEP: std::time::Duration = std::time::Duration::from_micros(200);
    // Ten sleeps take 2 ms, the gap that restarts the count, so a host stall
    // that restarts it still makes the loop at least that long.
    const SLEEPS: u32 = 10;
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x5_8000);
    let start = std::time::Instant::now();
    for _ in 0..YIELDS_BEFORE_SLEEP + SLEEPS {
        assert_eq!(call(rt, &mut c, threads::nt_yield_execution, &[]), 0);
    }
    assert!(start.elapsed() >= SLEEP * SLEEPS, "{:?}", start.elapsed());
}

/// Guest routine used by the DPC test: records its four arguments, its
/// control region (r13) and the word its first system argument points at.
const DPC_ENTRY: u32 = 0x8200_0200;
const DPC_SEEN: u32 = 0x5_0100;
fn dpc_entry(rt: &Runtime, c: &mut Context) {
    for (i, r) in [3, 4, 5, 6, 13].into_iter().enumerate() {
        rt.mem.write_u32(DPC_SEEN + 4 * i as u32, c.r[r] as u32);
    }
    rt.mem
        .write_u32(DPC_SEEN + 0x14, rt.mem.read_u32(c.r[5] as u32));
}

#[test]
fn dpc_is_laid_out_and_runs_at_once_with_its_arguments() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x5_8000);
    let (dpc, context, pcr) = (0x5_0000u32, 0x1234u32, 0x5_0400u32);
    c.r[13] = pcr as u64;
    fill_bytes(rt, dpc, 0x20);
    fill_bytes(rt, DPC_SEEN, 0x18);
    call(
        rt,
        &mut c,
        threads::ke_initialize_dpc,
        &[dpc as u64, DPC_ENTRY as u64, context as u64],
    );
    // KDPC: type 19 (16 bits), inserted and target processor bytes, an
    // empty list entry, the routine, its context, two clear arguments.
    assert_eq!(rt.mem.read_u16(dpc), 19);
    assert_eq!((rt.mem.read_u8(dpc + 2), rt.mem.read_u8(dpc + 3)), (0, 0));
    assert_eq!(rt.mem.read_u64(dpc + 4), 0);
    let words = |rt: &Runtime, at: u32, n: u32| -> Vec<u32> {
        (0..n).map(|i| rt.mem.read_u32(at + 4 * i)).collect()
    };
    assert_eq!(words(rt, dpc + 0xC, 4), [DPC_ENTRY, context, 0, 0]);
    assert_eq!(rt.mem.read_u32(dpc + 0x1C), 0xCCCC_CCCC, "past the KDPC");
    // The new title picks the target processor itself.
    rt.mem.write_u8(dpc + 3, 2);

    // Argument 1: a physical buffer through its 0xC0000000 view, which the
    // routine reads as the bytes written through the 0xA0000000 view.
    let p = call(
        rt,
        &mut c,
        memory::mm_allocate_physical_memory_ex,
        &[0, 0x1000, 4, 0, 0, 0x1000],
    ) as u32;
    rt.mem.write_u32(p, 0x5A5A_1234);
    let arg1 = (p & 0x1FFF_FFFF) | 0xC000_0000;
    let r = call(
        rt,
        &mut c,
        threads::ke_insert_queue_dpc,
        &[dpc as u64, arg1 as u64, 0x77],
    );
    assert_eq!(r, 1, "inserted");
    assert_eq!(
        words(rt, DPC_SEEN, 6),
        [dpc, context, arg1, 0x77, pcr, 0x5A5A_1234],
        "routine(dpc, context, argument 1, argument 2) on the caller's control region"
    );
    assert_eq!(words(rt, dpc + 0x14, 2), [arg1, 0x77]);
    assert_eq!(rt.mem.read_u8(dpc + 3), 2, "target processor kept");
    call(rt, &mut c, memory::mm_free_physical_memory, &[0, p as u64]);
}

#[test]
fn interlocked_lists_pop_and_flush() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x5_8000);
    let (head, a, b) = (0x5_0200u32, 0x5_0210u32, 0x5_0220u32);
    // SLIST_HEADER: first entry, depth, sequence number.
    let header = |first: u32, depth: u64| (u64::from(first) << 32) | (depth << 16) | 7;
    // a then b, depth 2.
    let two = |rt: &Runtime| {
        rt.mem.write_u32(a, b);
        rt.mem.write_u32(b, 0);
        rt.mem.write_u64(head, header(a, 2));
    };
    let pop = |c: &mut Context| call(rt, c, objects::interlocked_pop_entry_slist, &[head as u64]);
    let flush = |c: &mut Context| call(rt, c, objects::interlocked_flush_slist, &[head as u64]);
    two(rt);
    assert_eq!(pop(&mut c), a as u64);
    assert_eq!(rt.mem.read_u64(head), header(b, 1));
    assert_eq!(pop(&mut c), b as u64);
    assert_eq!(rt.mem.read_u64(head), header(0, 0));
    // An empty list gives 0 and stays as it was.
    assert_eq!(pop(&mut c), 0);
    assert_eq!(rt.mem.read_u64(head), header(0, 0));
    assert_eq!(flush(&mut c), 0);
    assert_eq!(rt.mem.read_u64(head), header(0, 0));
    // A flush gives the old first entry, still linked to the rest.
    two(rt);
    assert_eq!(flush(&mut c), a as u64);
    assert_eq!(rt.mem.read_u64(head), header(0, 0));
    assert_eq!(rt.mem.read_u32(a), b);
}

#[test]
fn critical_section_with_spin_count_is_a_plain_one() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x5_8000);
    let (plain, spun) = (0x5_0500u32, 0x5_0540u32);
    fill_bytes(rt, plain, 0x1C);
    fill_bytes(rt, spun, 0x1C);
    call(
        rt,
        &mut c,
        objects::rtl_initialize_critical_section,
        &[plain as u64],
    );
    let r = call(
        rt,
        &mut c,
        objects::rtl_initialize_critical_section_and_spin_count,
        &[spun as u64, 4000],
    );
    assert_eq!(r, 0, "STATUS_SUCCESS");
    let mut x = [0u8; 0x1C];
    let mut y = [0u8; 0x1C];
    rt.mem.read_bytes(plain, &mut x);
    rt.mem.read_bytes(spun, &mut y);
    assert_eq!(x, y);
}

#[test]
fn hardware_info_has_six_processors_and_no_flags() {
    let e = env();
    let rt = &e.rt;
    let info = rt.mem.read_u32(HARDWARE_INFO_SLOT);
    assert_ne!(info, 0);
    assert_eq!(rt.mem.read_u32(info), 0, "flags (bit 0x10 included) clear");
    assert_eq!(rt.mem.read_u8(info + 4), 6, "processors");
    let mut rest = [0xFFu8; 11];
    rt.mem.read_bytes(info + 5, &mut rest);
    assert_eq!(rest, [0; 11]);
    // The global system-library device stays a null pointer.
    let device = rt.mem.read_u32(XAM_DEVICE_SLOT);
    assert_ne!(device, 0);
    assert_eq!(rt.mem.read_u32(device), 0);
}

/// Each import the host only stands in for is named in the line of its
/// kind: a function it has none for, a kernel variable it does not know,
/// a variable of another library. Known imports are in none.
#[test]
fn install_names_each_stand_in_by_kind() {
    let e = env();
    assert_eq!(
        e.stand_ins,
        [
            format!(
                "[kernel] imports with no host function (each stops the run when called): xboxkrnl#{MISSING_ORDINAL}"
            ),
            "[kernel] kernel variables given a zeroed block: xboxkrnl#447".to_string(),
            format!("[kernel] variables of other libraries left unwritten: {OTHER_LIBRARY}#1"),
        ]
    );
}

/// With a heap's lock held (as by a thread stopped while allocating), the
/// memory line names that heap busy instead of waiting for it.
#[test]
fn usage_line_names_a_held_heap_instead_of_waiting() {
    let _e = env();
    let held = kernel::k().virt.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(kernel::k().usage_line()));
    let line = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the line waited for the held lock");
    assert!(line.starts_with("virtual busy, physical "), "{line}");
    drop(held);
    let line = kernel::k().usage_line();
    assert!(
        line.starts_with("virtual ") && !line.contains("busy"),
        "{line}"
    );
}

/// A spin lock taken again on the control region that holds it (a DPC run
/// at insert time on its inserter's) stops with a message instead of
/// spinning for ever; a try on it just fails.
#[test]
fn spin_lock_taken_again_by_its_holder_stops() {
    let e = env();
    let rt = e.rt.clone();
    let lock = 0x5_0300u32;
    let mut c = ctx(0x5_8000);
    c.r[13] = 0x5_0400;
    rt.mem.write_u32(lock, 0);
    call(&rt, &mut c, objects::kf_acquire_spin_lock, &[lock as u64]);
    let tried = call(
        &rt,
        &mut c,
        objects::ke_try_to_acquire_spin_lock_at_raised_irql,
        &[lock as u64],
    );
    assert_eq!(tried, 0, "a try on a held lock fails without stopping");
    // On a thread of its own, so the test fails instead of hanging if the
    // second acquire spins.
    let (tx, rx) = std::sync::mpsc::channel();
    let mut again = c.clone();
    let rt2 = rt.clone();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            call(
                &rt2,
                &mut again,
                objects::kf_acquire_spin_lock,
                &[lock as u64],
            )
        }));
        let _ = tx.send(r.err().and_then(|p| p.downcast::<String>().ok()));
    });
    let stopped = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the second acquire spun instead of stopping")
        .expect("the second acquire returned instead of stopping");
    assert!(
        stopped.contains("spin lock 0x00050300 taken again"),
        "{stopped}"
    );
    call(&rt, &mut c, objects::kf_release_spin_lock, &[lock as u64]);
    assert_eq!(rt.mem.read_u32(lock), 0);
}

/// Named as the generated code names a guest function, to find in a real
/// host backtrace.
#[inline(never)]
fn f_8200abcd() -> String {
    std::hint::black_box(std::backtrace::Backtrace::force_capture().to_string())
}

/// A stop's host backtrace names the generated guest functions on it. In
/// this binary, not the library's: naming a backtrace loads the symbols,
/// a large allocation that upsets the library's Rust heap test.
#[test]
fn guest_frames_are_found_in_a_real_backtrace() {
    let text = f_8200abcd();
    assert_eq!(xenon_host::guest_frames(&text), ["f_8200abcd"], "{text}");
}

/// Guest entry for the naming test: names its own thread (thread id -1)
/// with the exception record at r3, then returns.
const NAMING_ENTRY: u32 = 0x8200_0300;
fn naming_entry(rt: &Runtime, c: &mut Context) {
    rtl::rtl_raise_exception(rt, c);
    c.r[3] = 0;
}

/// Writes the debugger's "name this thread" exception record at `rec`
/// (parameters: type 0x1000, name, thread id, flags), the name at `rec + 0x40`.
fn naming_record(rt: &Runtime, rec: u32, id: u32, name: &str) {
    rt.mem.write_u32(rec, 0x406D_1388);
    rt.mem.write_u32(rec + 0x14, 0x1000);
    rt.mem.write_u32(rec + 0x18, rec + 0x40);
    rt.mem.write_u32(rec + 0x1C, id);
    rt.mem.write_u32(rec + 0x20, 0);
    rt.mem.write_bytes(rec + 0x40, name.as_bytes());
    rt.mem.write_u8(rec + 0x40 + name.len() as u32, 0);
}

/// A callback context's thread object has id 0, as has a thread object
/// that create() is still setting up: a callback that names itself names
/// neither.
#[test]
fn a_callback_naming_itself_names_no_thread() {
    let e = env();
    let rt = &e.rt;
    // The table entry of a thread still being set up (its object is never
    // read here).
    let setting_up = 0x7700;
    let info = threads::ThreadInfo {
        id: 0,
        pcr: 0,
        name: None,
    };
    kernel::k().threads.lock().unwrap().insert(setting_up, info);
    let mut callback = thread_ctx(rt);
    naming_record(rt, 0x7800, u32::MAX, "Callback");
    call(rt, &mut callback, rtl::rtl_raise_exception, &[0x7800]);
    let info = kernel::k().threads.lock().unwrap().remove(&setting_up);
    assert_eq!(info.unwrap().name, None);
}

/// The thread report's summary of each guest thread: its entry, the name
/// the title gave it (by id, or by -1 for the calling thread) and whether
/// it ended.
#[test]
fn named_threads_are_summarised_with_their_entry() {
    let e = env();
    let rt = &e.rt;
    let mut c = ctx(0x1_D000);
    let summary = |id: u32| {
        threads::summaries(rt)
            .expect("thread table free")
            .into_iter()
            .find(|s| s.id == id)
            .unwrap()
    };
    // Suspended (flags bit 0), named by another thread through its id.
    call(
        rt,
        &mut c,
        threads::ex_create_thread,
        &[0x7400, 0, 0x7404, 0, QUICK_ENTRY as u64, 0, 1],
    );
    let (waiting, id) = (rt.mem.read_u32(0x7400), rt.mem.read_u32(0x7404));
    naming_record(rt, 0x7500, id, "Loader");
    call(rt, &mut c, rtl::rtl_raise_exception, &[0x7500]);
    let want = threads::Summary {
        id,
        entry: QUICK_ENTRY,
        name: Some("Loader".into()),
        ended: false,
    };
    assert_eq!(summary(id), want);
    // A thread that names itself, then ends.
    naming_record(rt, 0x7600, u32::MAX, "Self");
    call(
        rt,
        &mut c,
        threads::ex_create_thread,
        &[0x7408, 0, 0x740C, 0, NAMING_ENTRY as u64, 0x7600, 0],
    );
    let (named_self, self_id) = (rt.mem.read_u32(0x7408), rt.mem.read_u32(0x740C));
    rt.mem.write_u64(0x7410, (-50_000_000i64) as u64);
    let waited = call(
        rt,
        &mut c,
        objects::nt_wait_for_single_object_ex,
        &[named_self as u64, 1, 0, 0x7410],
    );
    assert_eq!(waited, 0, "the naming thread ended");
    let ended = summary(self_id);
    assert_eq!(
        (ended.entry, ended.name.as_deref(), ended.ended),
        (NAMING_ENTRY, Some("Self"), true)
    );
    // Let the suspended one run to its end too, so no thread is left over.
    call(rt, &mut c, threads::nt_resume_thread, &[waiting as u64, 0]);
    let waited = call(
        rt,
        &mut c,
        objects::nt_wait_for_single_object_ex,
        &[waiting as u64, 1, 0, 0x7410],
    );
    assert_eq!(waited, 0, "the resumed thread ended");
    // The watchers free the stacks just after signalling the objects.
    std::thread::sleep(std::time::Duration::from_millis(20));
    call(rt, &mut c, objects::nt_close, &[waiting as u64]);
    call(rt, &mut c, objects::nt_close, &[named_self as u64]);
}
