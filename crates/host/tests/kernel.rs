//! System-call replacements, checked with synthetic guest state: no game
//! bytes. One kernel per process, shared by every test here (tests that
//! need their own guest scratch memory use separate addresses).

use std::sync::{Arc, OnceLock};
use xenon_host::kernel::{self, files, gpu::Gpu, memory, objects, rtl, threads, Setup};
use xenon_recomp::xex::{Image, Import};
use xenon_rt::{Context, GuestMemory, Runtime};

const STATUS_TIMEOUT: u64 = 0x102;
/// STATUS_NOT_FOUND, sign-extended as the kernel answers it.
const NOT_FOUND: u64 = 0xFFFF_FFFF_C000_0225;

/// Where the test image imports XboxHardwareInfo (342) and
/// VdGlobalXamDevice (447): slots in the tests' scratch memory.
const HARDWARE_INFO_SLOT: u32 = 0x5_0F00;
const XAM_DEVICE_SLOT: u32 = 0x5_0F04;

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
            title_id: None,
            version: None,
            data: vec![0; 0x1000],
            sections: vec![],
            imports: vec![
                variable(342, HARDWARE_INFO_SLOT),
                variable(447, XAM_DEVICE_SLOT),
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
        kernel::install(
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
        Env { rt, game }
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
    assert_eq!(objects::describe(rt, cs as u32), "critical section, free");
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
        "critical section, held by holder"
    );
    assert_eq!(objects::describe(rt, 0x3_2100), "no host object");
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
