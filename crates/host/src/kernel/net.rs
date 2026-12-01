//! Networking. The host picks one [`NetMode`] for the run; the socket and
//! XNet calls here, and the sign-in and privilege calls in
//! [`super::profile`], all answer from [`answers`] for that mode, so the
//! title never sees half an online state (a link but no online sign-in,
//! which can send it into retry loops).
//!
//! Offline: the stack starts, there is no link, and every socket call fails
//! with "network down". Calls that need no network (random bytes, keys,
//! socket events, `fd_set` checks) do their real work.
//!
//! `XENON_NET_TRACE=1` logs the network, session and online user calls
//! (see [`traced`]).

use super::objects;
use super::threads::{last_error, set_last_error};
use super::*;
use std::time::Duration;

const SOCKET_ERROR: u32 = u32::MAX;
const INVALID_SOCKET: u32 = u32::MAX;
/// A bad guest pointer, as the XNet calls answer it.
const WSAEFAULT: u32 = 10014;
const WSAENETDOWN: u32 = 10050;

/// `WSAWaitForMultipleEvents` limits and answers.
const WSA_MAXIMUM_WAIT_EVENTS: u32 = 64;
const WSA_INFINITE: u32 = u32::MAX;
const WSA_WAIT_FAILED: u32 = u32::MAX;
/// Dispatcher type of a notification (manual-reset) event: what
/// `WSACreateEvent` makes.
const NOTIFICATION_EVENT: u8 = 0;
/// Sockets an `fd_set` holds: a count, then this many socket words.
const FD_SETSIZE: u32 = 64;

/// Key id (`XNKID`) and key-exchange key (`XNKEY`) sizes.
const XNKID_BYTES: u32 = 8;
const XNKEY_BYTES: u32 = 16;
/// Top bits of a key id's first byte: its kind. Zero is a system-link key,
/// the only kind a console makes itself (online keys come from the service).
const XNKID_KIND_MASK: u8 = 0xF0;

/// The allocation-trace name of lookup result blocks. They live in the
/// kernel pool, where the console's network stack keeps them, and the title
/// gives each back with a release call.
const XNET_RESULT: &str = "pool (XNet result)";

/// `XNDNS`: status, address count, eight addresses.
const XNDNS_BYTES: u32 = 0x28;
/// `XNQOS`: entry count, entries pending, one `XNQOSINFO` (flags first).
const XNQOS_BYTES: u32 = 0x20;
const XNQOS_INFO: u32 = 8;
/// `XNQOSINFO` flag: the probe of that target has finished.
const XNQOSINFO_COMPLETE: u8 = 1;

/// `XNetGetEthernetLinkStatus`: no bits set means no cable.
pub const LINK_NONE: u32 = 0;
/// `XNetGetConnectStatus` values.
pub const CONNECT_IDLE: u32 = 0;
pub const CONNECT_CONNECTED: u32 = 2;
/// `XNetGetTitleXnAddr` values: still looking, or no address at all.
pub const XNADDR_PENDING: u32 = 0;
pub const XNADDR_NONE: u32 = 1;
/// `XamUserGetSigninState` values.
pub const SIGNED_IN_LOCALLY: u32 = 1;
pub const SIGNED_IN_ONLINE: u32 = 2;

/// How the title's network calls are answered, fixed for the run.
///
/// A lobby mode (`Lobby { addr }`, a server that stands in for the online
/// service) will be a second variant here, passed the same way from the
/// host config; it is left out until something answers for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetMode {
    #[default]
    Offline,
}

/// What one mode answers to the calls a title checks before going online.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answers {
    pub link: u32,
    pub connect: u32,
    pub xnaddr: u32,
    pub signin: u32,
    /// Whether online privileges (multiplayer, voice, content) are granted.
    pub privileged: bool,
    /// The error for sockets, secure addresses and quality-of-service.
    pub error: u32,
}

/// The answers for `mode`. Offline, each one is the definite "no" that
/// sends a title down its offline path at once, rather than a "not yet"
/// it would poll.
pub const fn answers(mode: NetMode) -> Answers {
    match mode {
        NetMode::Offline => Answers {
            // No cable: titles skip online setup instead of waiting for a link.
            link: LINK_NONE,
            // Idle, not "lost": no connection was ever made, and "lost"
            // reads as a dropped game to titles that show a message for it.
            connect: CONNECT_IDLE,
            // None, not pending: pending is the answer titles poll on.
            xnaddr: XNADDR_NONE,
            // A local profile: the title has a player, but no online one.
            signin: SIGNED_IN_LOCALLY,
            // Not granted, with success: a failed check reads as an error
            // to retry, a refused privilege as "this player cannot play online".
            privileged: false,
            // Network down: a hard error, unlike "would block" or "in progress".
            error: WSAENETDOWN,
        },
    }
}

/// The answers for this run's network mode.
pub(super) fn now() -> Answers {
    answers(k().net)
}

/// Calls of one import logged before sampling, then one in this many.
const TRACE_FIRST: u64 = 20;
const TRACE_EVERY: u64 = 500;
/// Most bytes of a request buffer shown in a trace line.
const TRACE_BYTES: u32 = 32;

/// Whether the `n`th call (from 1) of an import is logged: the first
/// `first`, then every `every`th after them (none when `every` is 0).
pub fn sampled(n: u64, first: u64, every: u64) -> bool {
    n <= first || (every != 0 && (n - first) % every == 0)
}

/// Runs `body` and, with `XENON_NET_TRACE`, logs the call: its first four
/// arguments and its result, sampled per import by [`sampled`].
pub fn traced(rt: &Runtime, c: &mut Context, body: GuestFn) {
    traced_buffer(rt, c, body, None)
}

/// As [`traced`], also showing the start of the guest buffer whose
/// address and size are arguments `buf.0` and `buf.1`.
pub fn traced_buffer(rt: &Runtime, c: &mut Context, body: GuestFn, buf: Option<(usize, usize)>) {
    if !k().net_trace {
        return body(rt, c);
    }
    let args = [0, 1, 2, 3].map(|i| arg(rt, c, i));
    let bytes = buf.map(|(p, n)| peek(rt, arg(rt, c, p), arg(rt, c, n)));
    body(rt, c);
    let at = crate::last_call();
    let Some((name, count)) = k().calls.get(&at) else {
        return;
    };
    let n = count.load(Ordering::Relaxed);
    if !sampled(n, TRACE_FIRST, TRACE_EVERY) {
        return;
    }
    let r = c.r[3] as u32;
    crate::log(&format!(
        "[net] #{n} {name}({:#x}, {:#x}, {:#x}, {:#x}) = {r:#x}{}{} from {:#010x}",
        args[0],
        args[1],
        args[2],
        args[3],
        result_name(r).map_or(String::new(), |s| format!(" ({s})")),
        bytes.map_or(String::new(), |b| format!(" buffer [{b}]")),
        c.lr as u32
    ));
}

/// Up to [`TRACE_BYTES`] of guest memory as hex, or why not: the address
/// comes from the title and may point anywhere.
fn peek(rt: &Runtime, p: u32, n: u32) -> String {
    let n = n.min(TRACE_BYTES);
    // `readable` answers true for any range when guarded memory is off, so
    // the wrap check stays: it keeps the trace from reading wrapped bytes.
    if p == 0 || p.checked_add(n).is_none() || !xenon_rt::guard::readable(p, n) {
        return format!("unreadable {p:#x}");
    }
    let mut b = vec![0; n as usize];
    rt.mem.read_bytes(p, &mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Names for the results these calls give.
fn result_name(r: u32) -> Option<&'static str> {
    Some(match r {
        WSAENETDOWN => "network down",
        u32::MAX => "socket error",
        ERROR_IO_PENDING => "pending",
        ERROR_FUNCTION_FAILED => "failed",
        ERROR_NOT_LOGGED_ON => "not logged on",
        ERROR_NO_SUCH_USER => "no such user",
        _ => return None,
    })
}

/// A failed socket call: `value` back, and the mode's error for
/// `WSAGetLastError`.
fn fail_as(rt: &Runtime, c: &mut Context, value: u32) {
    set_last_error(rt, c, now().error);
    ret(c, value);
}

fn fail(rt: &Runtime, c: &mut Context) {
    fail_as(rt, c, SOCKET_ERROR)
}

pub fn net_wsa_startup(rt: &Runtime, c: &mut Context) {
    let data = arg(rt, c, 2);
    if data != 0 {
        fill(rt, data, 0x190, 0);
        rt.mem.write_u16(data, 0x0202);
        rt.mem.write_u16(data + 2, 0x0202);
    }
    // The stack itself starts in every mode: titles treat a failed start
    // as a broken console, not as "offline".
    ret(c, 0);
}
pub fn net_wsa_cleanup(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// The calling thread's last error: what the last failed socket call or
/// [`net_wsa_set_last_error`] left there.
pub fn net_wsa_get_last_error(rt: &Runtime, c: &mut Context) {
    ret(c, last_error(rt, c));
}
/// (error): no caller argument, like `WSAGetLastError`.
pub fn net_wsa_set_last_error(rt: &Runtime, c: &mut Context) {
    set_last_error(rt, c, arg(rt, c, 0));
}
/// A manual-reset event, not set, as a kernel event with a handle: the
/// socket event calls and the kernel's waits both take it.
pub fn net_wsa_create_event(rt: &Runtime, c: &mut Context) {
    let h = objects::create(rt, NOTIFICATION_EVENT, 0, 0, 0);
    ret(c, h);
}
/// (event): true, or false with the error when the handle is unknown.
pub fn net_wsa_close_event(rt: &Runtime, c: &mut Context) {
    let s = objects::close_handle(rt, arg(rt, c, 0));
    if s != STATUS_SUCCESS {
        set_last_error(rt, c, rtl::dos_error(s));
    }
    ret(c, (s == STATUS_SUCCESS) as u32);
}
/// (count, events, wait all, milliseconds, alertable): the kernel's wait.
pub fn net_wsa_wait_for_multiple_events(rt: &Runtime, c: &mut Context) {
    let (n, p, all, ms) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2), arg(rt, c, 3));
    let status = if n == 0 || n > WSA_MAXIMUM_WAIT_EVENTS || p == 0 {
        STATUS_INVALID_PARAMETER
    } else {
        let t = (ms != WSA_INFINITE).then(|| Duration::from_millis(ms.into()));
        objects::wait_for_handles(rt, c, n, p, all != 0, t)
    };
    match status {
        STATUS_INVALID_PARAMETER | STATUS_INVALID_HANDLE => {
            set_last_error(rt, c, rtl::dos_error(status));
            ret(c, WSA_WAIT_FAILED)
        }
        // The kernel's wait answers are the socket ones: the index of the
        // event that was set, or 0x102 for a timeout.
        s => ret(c, s),
    }
}
/// (socket, set): whether the socket is in the `fd_set`. The count comes
/// from the title, so no more than a full set is read.
pub fn net_wsa_fd_is_set(rt: &Runtime, c: &mut Context) {
    let (fd, set) = (arg(rt, c, 0), arg(rt, c, 1));
    if set == 0 {
        return ret(c, 0);
    }
    let count = rt.mem.read_u32(set).min(FD_SETSIZE);
    let found = (0..count).any(|i| rt.mem.read_u32(set + 4 + 4 * i) == fd);
    ret(c, found as u32);
}
pub fn net_x_net_startup(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
pub fn net_x_net_cleanup(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
pub fn net_x_net_get_ethernet_link_status(_: &Runtime, c: &mut Context) {
    ret(c, now().link);
}
pub fn net_x_net_get_title_xn_addr(rt: &Runtime, c: &mut Context) {
    let p = arg(rt, c, 1);
    if p != 0 {
        fill(rt, p, 0x24, 0);
    }
    ret(c, now().xnaddr);
}
pub fn net_x_net_get_connect_status(_: &Runtime, c: &mut Context) {
    ret(c, now().connect);
}
pub fn net_inet_addr(rt: &Runtime, c: &mut Context) {
    let s = cstr(rt, arg(rt, c, 0));
    let v = s.parse::<std::net::Ipv4Addr>().map_or(u32::MAX, u32::from);
    ret(c, v);
}
/// No socket: the error is in [`net_wsa_get_last_error`].
pub fn net_socket(rt: &Runtime, c: &mut Context) {
    fail_as(rt, c, INVALID_SOCKET)
}
pub fn net_closesocket(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
pub fn net_shutdown(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_ioctlsocket(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_setsockopt(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
/// No socket ever exists, so it fails like every socket call.
pub fn net_getsockopt(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_getsockname(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
/// No socket ever exists, so it fails like every socket call.
pub fn net_getpeername(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_bind(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_connect(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_listen(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_accept(rt: &Runtime, c: &mut Context) {
    fail_as(rt, c, INVALID_SOCKET)
}
/// Longest a `select` waits before saying nothing is ready.
const SELECT_NAP: Duration = Duration::from_millis(100);

/// (caller, count, read set, write set, error set, timeout): no socket is
/// ever ready, so wait out the timeout (at most [`SELECT_NAP`]; none means
/// forever) and report none. Failing at once made a title's network thread
/// spin on it, a whole core.
pub fn net_select(rt: &Runtime, c: &mut Context) {
    for set in [arg(rt, c, 2), arg(rt, c, 3), arg(rt, c, 4)] {
        if set != 0 && xenon_rt::guard::readable(set, 4) {
            rt.mem.write_u32(set, 0); // fd_count
        }
    }
    let t = arg(rt, c, 5);
    let wait = if t != 0 && xenon_rt::guard::readable(t, 8) {
        Duration::from_secs(rt.mem.read_u32(t).into())
            + Duration::from_micros(rt.mem.read_u32(t + 4).into())
    } else {
        SELECT_NAP
    };
    std::thread::sleep(wait.min(SELECT_NAP));
    ret(c, 0);
}
pub fn net_recv(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_recvfrom(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_send(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
pub fn net_sendto(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
}
/// The secure-address and quality-of-service calls fail at once with the
/// mode's error, never "pending", so no lookup is left to poll.
pub fn net_x_net_xn_addr_to_in_addr(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
}
pub fn net_x_net_server_to_in_addr(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
}
pub fn net_x_net_unregister_in_addr(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
pub fn net_x_net_qos_listen(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
}
pub fn net_x_net_qos_lookup(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
}
/// (caller, address): no secure address is ever made, so there is
/// nothing to connect to.
pub fn net_x_net_connect(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
}
/// (caller, flags, event, result out): see [`net_x_net_dns_lookup`].
pub fn net_x_net_qos_service_lookup(rt: &Runtime, c: &mut Context) {
    let (ev, out) = (arg(rt, c, 2), arg(rt, c, 3));
    if out == 0 {
        return ret(c, WSAEFAULT);
    }
    let a = super::memory::pool_take(rt, c, XNQOS_BYTES, XNET_RESULT);
    // One service, none pending, its probe finished without reaching it.
    rt.mem.write_u32(a, 1);
    rt.mem.write_u8(a + XNQOS_INFO, XNQOSINFO_COMPLETE);
    finish_lookup(rt, c, ev, out, a);
}
/// (caller, result): gives back a service lookup's result block; null is
/// nothing to give back.
pub fn net_x_net_qos_release(rt: &Runtime, c: &mut Context) {
    let a = arg(rt, c, 1);
    if a != 0 {
        super::memory::pool_give(c, a, XNET_RESULT);
    }
    ret(c, 0);
}
/// (caller, host name, event, result out). A lookup finishes at once and
/// fails: its result block says so, and its event is set, so a title that
/// waits on either goes on at once. A block is given even though the
/// lookup failed, since a title may read it without checking the result.
pub fn net_x_net_dns_lookup(rt: &Runtime, c: &mut Context) {
    let (ev, out) = (arg(rt, c, 2), arg(rt, c, 3));
    if out == 0 {
        return ret(c, WSAEFAULT);
    }
    let a = super::memory::pool_take(rt, c, XNDNS_BYTES, XNET_RESULT);
    // The status: the mode's error, with no addresses.
    rt.mem.write_u32(a, now().error);
    finish_lookup(rt, c, ev, out, a);
}
/// (caller, result): gives back a host-name lookup's result block, the
/// same way as a service lookup's.
pub fn net_x_net_dns_release(rt: &Runtime, c: &mut Context) {
    net_x_net_qos_release(rt, c);
}

/// Hands a finished lookup's result to the title and sets its event.
fn finish_lookup(rt: &Runtime, c: &mut Context, ev: u32, out: u32, block: u32) {
    rt.mem.write_u32(out, block);
    if ev != 0 {
        objects::set_event(rt, c, ev);
    }
    ret(c, 0);
}

/// (caller, buffer, length): random bytes.
pub fn net_x_net_random(rt: &Runtime, c: &mut Context) {
    let ok = random_fill(rt, arg(rt, c, 1), arg(rt, c, 2));
    ret(c, if ok { 0 } else { WSAEFAULT });
}
/// (caller, key id out, key out): a new random system-link key, made on
/// the console with no network.
pub fn net_x_net_create_key(rt: &Runtime, c: &mut Context) {
    let (id, key) = (arg(rt, c, 1), arg(rt, c, 2));
    if id == 0 || key == 0 {
        return ret(c, WSAEFAULT);
    }
    random_fill(rt, id, XNKID_BYTES);
    random_fill(rt, key, XNKEY_BYTES);
    rt.mem.write_u8(id, rt.mem.read_u8(id) & !XNKID_KIND_MASK);
    ret(c, 0);
}
/// The key table is the console's own: registering a key needs no network,
/// and offline nothing ever connects with it.
pub fn net_x_net_register_key(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// See [`net_x_net_register_key`].
pub fn net_x_net_unregister_key(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

/// Fills `len` guest bytes at `p` with random bytes; false for a null or
/// wrapping range (nothing written).
fn random_fill(rt: &Runtime, p: u32, len: u32) -> bool {
    let Some(end) = p.checked_add(len) else {
        return false;
    };
    if len == 0 {
        return true;
    }
    if p == 0 {
        return false;
    }
    let mut a = p;
    while a < end {
        let n = (end - a).min(8);
        rt.mem
            .write_bytes(a, &random_u64().to_ne_bytes()[..n as usize]);
        a += n;
    }
    true
}

/// 64 random bits from the standard library's hash keys, which it seeds
/// from the system's random source: fine for nonces and key ids, which
/// offline never leave the machine.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// Network configuration status. Its signature is not known; answering
/// the mode's error writes nothing a wrong guess could hit.
pub fn net_xnp_get_config_status(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
}
pub fn x_net_logon_get_machine_id(_: &Runtime, c: &mut Context) {
    ret(c, 0x8015_1000);
}
pub fn x_net_logon_get_title_id(_: &Runtime, c: &mut Context) {
    ret(c, 0x8015_1000);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_is_offline_everywhere() {
        let a = answers(NetMode::Offline);
        assert_eq!(a.link, LINK_NONE);
        assert_ne!(a.connect, CONNECT_CONNECTED);
        assert_eq!(a.xnaddr, XNADDR_NONE);
        assert_eq!(a.signin, SIGNED_IN_LOCALLY);
        assert!(!a.privileged);
        assert_eq!(a.error, WSAENETDOWN);
    }

    /// The default mode reports no link-less network with online answers
    /// elsewhere, nor "pending" answers a title would poll. It checks only
    /// the default: a lobby mode needs its own test when it is added.
    #[test]
    fn default_mode_is_not_half_online() {
        let mode = NetMode::default();
        let a = answers(mode);
        if a.link == LINK_NONE {
            assert_ne!(a.signin, SIGNED_IN_ONLINE, "{mode:?}");
            assert!(!a.privileged, "{mode:?}");
            assert_ne!(a.connect, CONNECT_CONNECTED, "{mode:?}");
        }
        assert_ne!(a.xnaddr, XNADDR_PENDING, "{mode:?}");
    }

    /// No socket is ready: the sets come back empty, after the timeout.
    #[test]
    fn select_waits_out_its_timeout_and_reports_none() {
        let rt = Runtime::new(xenon_rt::GuestMemory::new(1 << 16));
        let (read, timeout) = (0x100, 0x200);
        rt.mem.write_u32(read, 3);
        rt.mem.write_u32(timeout + 4, 5_000); // 5 ms
        let mut c = Context::new();
        (c.r[5], c.r[8]) = (read.into(), timeout.into());
        let t = std::time::Instant::now();
        net_select(&rt, &mut c);
        assert!(t.elapsed() >= Duration::from_millis(5));
        assert_eq!((c.r[3], rt.mem.read_u32(read)), (0, 0));
    }

    #[test]
    fn sampling_logs_the_first_calls_then_every_kth() {
        let logged: Vec<u64> = (1..=30).filter(|&n| sampled(n, 3, 10)).collect();
        assert_eq!(logged, [1, 2, 3, 13, 23]);
    }

    #[test]
    fn sampling_edges() {
        // Every 0th: only the first calls.
        assert!(sampled(2, 2, 0));
        assert!(!sampled(3, 2, 0));
        assert!(!sampled(u64::MAX, 2, 0));
        // No first calls: every kth only.
        assert!(!sampled(1, 0, 5));
        assert!(sampled(5, 0, 5));
        // Every call.
        assert!((1..100).all(|n| sampled(n, 0, 1)));
        // A count past the top does not overflow.
        assert!(sampled(u64::MAX, u64::MAX, 7));
    }
}
