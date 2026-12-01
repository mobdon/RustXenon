//! Virtual memory, physical memory and pool allocations.

use super::*;

const MEM_RELEASE: u32 = 0x8000;
const MEM_LARGE_PAGES: u32 = 0x2000_0000;

/// Frees of addresses no heap handed out (a double free or a stale
/// pointer), for the run report.
pub static UNKNOWN_FREES: AtomicU32 = AtomicU32::new(0);

/// `XENON_TRACE_ALLOC`: one line per allocate or free import with heap, size,
/// address and caller. Failed allocations and frees of unknown blocks are
/// always logged (the first 20), since both look like something else later.
pub(super) fn note(c: &Context, what: &str, heap: &str, addr: u32, size: u32, ok: bool) {
    static ON: OnceLock<bool> = OnceLock::new();
    static ODD: AtomicU32 = AtomicU32::new(0);
    let on = *ON.get_or_init(|| std::env::var_os("XENON_TRACE_ALLOC").is_some());
    if !ok && what == "free" {
        UNKNOWN_FREES.fetch_add(1, Ordering::Relaxed);
    }
    if on || (!ok && ODD.fetch_add(1, Ordering::Relaxed) < 20) {
        crate::log(&format!(
            "[alloc] {} {what} {heap} {size:#x} at {addr:#010x} from {:#010x}{}",
            std::thread::current().name().unwrap_or("?"),
            c.lr as u32,
            match (ok, what) {
                (true, _) => String::new(),
                (false, "free") => match live_block(addr) {
                    Some((h, s, n)) => format!(
                        ": not a live block here, but inside live {h} block {s:#010x} (size {n:#x}): freed through the wrong call"
                    ),
                    None => ": not a live block in any heap (double free or stale pointer)".into(),
                },
                _ => ": FAILED".into(),
            }
        ));
    }
}

/// The heap and live block holding `a`, if any.
fn live_block(a: u32) -> Option<(&'static str, u32, u32)> {
    [&k().virt, &k().phys, &k().pool].iter().find_map(|h| {
        let h = h.lock().unwrap();
        h.find(a).map(|(s, n)| (h.name, s, n))
    })
}

fn take(rt: &Runtime, h: &Mutex<crate::heap::Heap>, size: u32, align: u32) -> Option<u32> {
    let r = h.lock().unwrap().alloc(size, align);
    let (a, reused) = r?;
    if reused {
        fill(rt, a, size, 0);
    }
    Some(a)
}

pub fn nt_allocate_virtual_memory(rt: &Runtime, c: &mut Context) {
    let (base_p, size_p, ty) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2));
    let (want, size) = (rt.mem.read_u32(base_p), rt.mem.read_u32(size_p));
    let kx = k();
    let page = if ty & MEM_LARGE_PAGES != 0 {
        0x1_0000
    } else {
        0x1000
    };
    let size = (size + page - 1) & !(page - 1);
    let got = if want != 0 {
        let mut v = kx.virt.lock().unwrap();
        match v.find(want) {
            // Committing inside an earlier reservation.
            Some((s, n)) if want + size <= s + n => Some(want),
            Some(_) => None,
            None => v.alloc_at(want, size).map(|reused| {
                drop(v);
                if reused {
                    fill(rt, want & !0xFFFF, size, 0);
                }
                want & !0xFFFF
            }),
        }
    } else {
        take(rt, &kx.virt, size, page)
    };
    note(
        c,
        "allocate",
        "virtual",
        got.unwrap_or(want),
        size,
        got.is_some(),
    );
    match got {
        Some(a) => {
            rt.mem.write_u32(base_p, a);
            rt.mem.write_u32(size_p, size);
            ret(c, STATUS_SUCCESS)
        }
        None => ret(c, STATUS_NO_MEMORY),
    }
}

pub fn nt_free_virtual_memory(rt: &Runtime, c: &mut Context) {
    let (base_p, size_p, ty) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2));
    let a = rt.mem.read_u32(base_p);
    // Decommitting keeps the range reserved: nothing to do.
    if ty & MEM_RELEASE == 0 {
        return ret(c, STATUS_SUCCESS);
    }
    let freed = k().virt.lock().unwrap().free(a);
    note(c, "free", "virtual", a, freed.unwrap_or(0), freed.is_some());
    match freed {
        Some(n) => {
            if size_p != 0 {
                rt.mem.write_u32(size_p, n);
            }
            ret(c, STATUS_SUCCESS)
        }
        None => ret(c, STATUS_INVALID_PARAMETER),
    }
}

/// Fills MEMORY_BASIC_INFORMATION: base, allocation base, allocation
/// protection, region size, state, protection, type.
pub fn nt_query_virtual_memory(rt: &Runtime, c: &mut Context) {
    let (a, out) = (arg(rt, c, 0), arg(rt, c, 1));
    let found = [&k().virt, &k().phys, &k().pool]
        .iter()
        .find_map(|h| h.lock().unwrap().find(a));
    let (base, size, state, prot) = match found {
        Some((s, n)) => (s, n, 0x1000, 4),
        None => (a & !0xFFF, 0x1000, 0x1_0000, 1),
    };
    for (i, v) in [base, base, prot, size, state, prot, 0x2_0000]
        .into_iter()
        .enumerate()
    {
        rt.mem.write_u32(out + 4 * i as u32, v);
    }
    ret(c, STATUS_SUCCESS);
}

pub fn mm_allocate_physical_memory_ex(rt: &Runtime, c: &mut Context) {
    let (size, align) = (arg(rt, c, 1), arg(rt, c, 5));
    let a = take(rt, &k().phys, size, align.max(0x1000)).unwrap_or(0);
    note(c, "allocate", "physical", a, size, a != 0);
    ret(c, a);
}

pub fn mm_free_physical_memory(rt: &Runtime, c: &mut Context) {
    let a = arg(rt, c, 1);
    let n = k().phys.lock().unwrap().free(a);
    note(c, "free", "physical", a, n.unwrap_or(0), n.is_some());
}

pub fn mm_get_physical_address(rt: &Runtime, c: &mut Context) {
    ret(c, physical_address(arg(rt, c, 0)));
}

/// The physical address behind a guest address of physical memory.
pub fn physical_address(a: u32) -> u32 {
    a & 0x1FFF_FFFF
}

fn find_any(a: u32) -> Option<(u32, u32)> {
    [&k().virt, &k().phys, &k().pool]
        .iter()
        .find_map(|h| h.lock().unwrap().find(a))
}

pub fn mm_query_address_protect(rt: &Runtime, c: &mut Context) {
    let a = arg(rt, c, 0);
    let p = if find_any(a).is_some() || (0x8200_0000..0x9000_0000).contains(&a) {
        4
    } else {
        0
    };
    ret(c, p);
}

pub fn mm_query_allocation_size(rt: &Runtime, c: &mut Context) {
    ret(c, find_any(arg(rt, c, 0)).map_or(0, |x| x.1));
}

/// (address, size, protection): ignored, because the host keeps no
/// protection per page: committed guest memory is always read-write and
/// `MmQueryAddressProtect` answers read-write, so a page the title makes
/// read-only stays writable and a later query still agrees with it.
pub fn mm_set_address_protect(_: &Runtime, _: &mut Context) {}

/// (type, physical address, size, flags): the guest address that shows a
/// physical range. All physical memory is always visible in the
/// `0xA0000000` view (an address already in a physical view shows it
/// as it is), so that is the mapping; a range that runs past physical
/// memory, or past the end of the view it starts in, cannot be mapped
/// (device registers sit at fixed addresses), so that gets 0.
pub fn mm_map_io_space(rt: &Runtime, c: &mut Context) {
    let (a, size) = (arg(rt, c, 1), arg(rt, c, 2));
    let physical_bytes = PHYS.1 - PHYS.0;
    // Each physical view (0xA, 0xC, 0xE) is as long as physical memory.
    let in_view = a >= PHYS.0;
    let offset = if in_view {
        (a - PHYS.0) % physical_bytes
    } else {
        a
    };
    if !offset
        .checked_add(size)
        .is_some_and(|end| end <= physical_bytes)
    {
        crate::log(&format!(
            "[kernel] mapping of {size:#x} bytes at physical {a:#010x} refused: not physical memory"
        ));
        return ret(c, 0);
    }
    ret(c, if in_view { a } else { PHYS.0 | a });
}

/// Bytes of the statistics record: its size word, total physical pages,
/// kernel pages, the title's and the system's usage (11 words each), the
/// highest physical page.
pub const STATISTICS_BYTES: u32 = 104;

fn pages(bytes: u64) -> u32 {
    bytes.div_ceil(PAGE.into()) as u32
}

/// (statistics out): memory use in the console's layout, from the host's
/// heaps. The record's size word must be set first. The title's physical
/// memory, pool and image count against the console's physical memory, so
/// a title that sizes its caches from what is left sees close to a
/// console's numbers; virtual memory does not (see below).
pub fn mm_query_statistics(rt: &Runtime, c: &mut Context) {
    let p = arg(rt, c, 0);
    if p == 0 || rt.mem.read_u32(p) != STATISTICS_BYTES {
        return ret(c, STATUS_INVALID_PARAMETER);
    }
    let kx = k();
    let used = |h: &Mutex<crate::heap::Heap>| h.lock().unwrap().usage().0;
    let (virt, phys, pool) = (used(&kx.virt), used(&kx.phys), used(&kx.pool));
    let image = pages(rt.mem.read_u32(kx.module + 0x20).into());
    let total = pages((PHYS.1 - PHYS.0).into());
    // shortcut: the host keeps no commit state (a reservation takes its
    // whole range from the virtual heap and a decommit does nothing), so
    // the virtual heap measures reserved address space, and counting it
    // here would leave a title that reserves large ranges up front with no
    // available pages. It is left out, which over-reports what is left;
    // that is harmless while the virtual heap is separate from the 512 MB
    // physical heap. Track committed pages in nt_allocate_virtual_memory
    // if a title is seen to size itself from its committed virtual memory.
    let title_pages = pages(phys) + pages(pool) + image;
    // The host's kernel runs outside guest memory; what it keeps in the
    // pool is counted with the title's pool. Stacks come from the virtual
    // heap and are left out with it; there is no title heap, page table or
    // file cache in guest memory, and no system process.
    let kernel_pages = 0;
    let title = [
        total.saturating_sub(title_pages),
        VIRT.1 - VIRT.0,
        virt as u32,
        pages(phys),
        pages(pool),
        0,
        image,
        0,
        // Reserved pages too, for want of commit state (see above).
        pages(virt),
        0,
        0,
    ];
    let words = [STATISTICS_BYTES, total, kernel_pages]
        .into_iter()
        .chain(title)
        .chain([0; 11])
        .chain([total - 1]);
    for (i, v) in words.enumerate() {
        rt.mem.write_u32(p + 4 * i as u32, v);
    }
    ret(c, STATUS_SUCCESS);
}

pub fn ex_allocate_pool_type_with_tag(rt: &Runtime, c: &mut Context) {
    let size = arg(rt, c, 0);
    let a = take(rt, &k().pool, size, 16).unwrap_or(0);
    note(c, "allocate", "pool", a, size, a != 0);
    ret(c, a);
}

pub fn ex_free_pool(rt: &Runtime, c: &mut Context) {
    pool_give(c, arg(rt, c, 0), "pool");
}

/// A zeroed pool block handed to the title, noted under `heap` so the
/// allocation trace says which call took it; panics when the pool is
/// exhausted.
pub(super) fn pool_take(rt: &Runtime, c: &Context, size: u32, heap: &str) -> u32 {
    let a = k().pool_alloc(rt, size);
    note(c, "allocate", heap, a, size, true);
    a
}

/// Gives a title's pool block back, noted under `heap`; a block the pool
/// never handed out is reported as an odd free.
pub(super) fn pool_give(c: &Context, a: u32, heap: &str) {
    let n = k().pool.lock().unwrap().free(a);
    note(c, "free", heap, a, n.unwrap_or(0), n.is_some());
}

/// A physical allocation for the host's own use (zeroed); panics when
/// physical memory is exhausted.
pub fn physical(rt: &Runtime, size: u32, align: u32) -> u32 {
    take(rt, &k().phys, size, align).expect("physical memory exhausted")
}
