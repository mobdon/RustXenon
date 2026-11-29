//! Networking. The host picks one [`NetMode`] for the run; the socket and
//! XNet calls here, and the sign-in and privilege calls in
//! [`super::profile`], all answer from [`answers`] for that mode, so the
//! title never sees half an online state (a link but no online sign-in,
//! which can send it into retry loops).
//!
//! Offline: the stack starts, there is no link, and every socket call fails
//! with "network down".
//!
//! Probe (`XENON_ONLINE=1`): as offline, but the link, address, sign-in and
//! privileges read online, so a title's online menus can be traced.
//!
//! `XENON_NET_TRACE=1` logs the network, session and online user calls
//! (see [`traced`]).

use super::*;

const SOCKET_ERROR: u32 = u32::MAX;
const INVALID_SOCKET: u32 = u32::MAX;
const WSAENETDOWN: u32 = 10050;

/// `XNetGetEthernetLinkStatus`: no bits set means no cable.
pub const LINK_NONE: u32 = 0;
/// A cable at 100 Mbit/s, full duplex (active, 100, full-duplex bits).
pub const LINK_UP: u32 = 0x01 | 0x02 | 0x08;
/// `XNetGetConnectStatus` values.
pub const CONNECT_IDLE: u32 = 0;
pub const CONNECT_CONNECTED: u32 = 2;
/// `XNetGetTitleXnAddr` values: still looking, or no address at all.
pub const XNADDR_PENDING: u32 = 0;
pub const XNADDR_NONE: u32 = 1;
/// An address from DHCP, with a gateway, DNS and the online service
/// (ethernet, DHCP, gateway, DNS and online bits).
pub const XNADDR_ONLINE: u32 = 0x02 | 0x08 | 0x20 | 0x40 | 0x80;
/// `XamUserGetSigninState` values.
pub const SIGNED_IN_LOCALLY: u32 = 1;
pub const SIGNED_IN_ONLINE: u32 = 2;

/// How the title's network calls are answered, fixed for the run.
///
/// A lobby mode (`Lobby { addr }`, a server that stands in for the online
/// service) will be a further variant here, passed the same way from the
/// host config; it is left out until something answers for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetMode {
    #[default]
    Offline,
    /// `XENON_ONLINE=1`, for tracing only: a link, an online sign-in and
    /// every privilege, so the title offers its online menus, while every
    /// socket, secure-address, QoS and session call still fails. It shows
    /// how far a title gets and what it asks for; it cannot play online.
    Probe,
}

impl NetMode {
    /// The mode `XENON_ONLINE` asks for: the probe only for exactly `1`,
    /// so an empty or `0` value keeps the run offline.
    pub fn from_env(online: Option<&std::ffi::OsStr>) -> Self {
        if online.is_some_and(|v| v == "1") {
            Self::Probe
        } else {
            Self::Offline
        }
    }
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
        NetMode::Probe => Answers {
            link: LINK_UP,
            // Idle: no peer is ever connected, as no socket opens.
            connect: CONNECT_IDLE,
            xnaddr: XNADDR_ONLINE,
            signin: SIGNED_IN_ONLINE,
            privileged: true,
            // Still network down: nothing can be sent anywhere.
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
    match guest_bytes(rt, p, n.min(TRACE_BYTES)) {
        Some(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        None => format!("unreadable {p:#x}"),
    }
}

/// `n` bytes of guest memory at `p`, or `None` for a null, wrapping or
/// unreadable range: `p` and `n` come from the title.
pub(super) fn guest_bytes(rt: &Runtime, p: u32, n: u32) -> Option<Vec<u8>> {
    // `readable` answers true for any range when guarded memory is off, so
    // the wrap check stays: it keeps the trace from reading wrapped bytes.
    if p == 0 || p.checked_add(n).is_none() || !xenon_rt::guard::readable(p, n) {
        return None;
    }
    let mut b = vec![0; n as usize];
    rt.mem.read_bytes(p, &mut b);
    Some(b)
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

fn fail(_: &Runtime, c: &mut Context) {
    ret(c, SOCKET_ERROR);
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
pub fn net_wsa_get_last_error(_: &Runtime, c: &mut Context) {
    ret(c, now().error);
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
pub fn net_socket(_: &Runtime, c: &mut Context) {
    ret(c, INVALID_SOCKET);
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
pub fn net_getsockname(rt: &Runtime, c: &mut Context) {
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
pub fn net_accept(_: &Runtime, c: &mut Context) {
    ret(c, INVALID_SOCKET)
}
pub fn net_select(rt: &Runtime, c: &mut Context) {
    fail(rt, c)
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
pub fn net_x_net_qos_release(_: &Runtime, c: &mut Context) {
    ret(c, 0);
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

    #[test]
    fn probe_is_online_but_sends_nothing() {
        let a = answers(NetMode::Probe);
        assert_ne!(a.link & 1, 0, "link active");
        assert_ne!(a.xnaddr & 0x80, 0, "online address");
        assert_eq!(a.signin, SIGNED_IN_ONLINE);
        assert!(a.privileged);
        assert_eq!(a.error, WSAENETDOWN);
    }

    /// No mode reports a link-less network with online answers elsewhere,
    /// nor "pending" answers a title would poll. A lobby mode joins the list.
    #[test]
    fn no_mode_is_half_online() {
        for mode in [NetMode::Offline, NetMode::Probe] {
            let a = answers(mode);
            if a.link == LINK_NONE {
                assert_ne!(a.signin, SIGNED_IN_ONLINE, "{mode:?}");
                assert!(!a.privileged, "{mode:?}");
                assert_ne!(a.connect, CONNECT_CONNECTED, "{mode:?}");
                assert_ne!(a.xnaddr & 0x80, 0x80, "{mode:?}");
            }
            assert_ne!(a.xnaddr, XNADDR_PENDING, "{mode:?}");
        }
        assert_eq!(NetMode::default(), NetMode::Offline);
    }

    #[test]
    fn online_switch_is_on_only_for_one() {
        use std::ffi::OsStr;
        assert_eq!(NetMode::from_env(Some(OsStr::new("1"))), NetMode::Probe);
        for v in [None, Some(""), Some("0"), Some("yes"), Some("11")] {
            assert_eq!(
                NetMode::from_env(v.map(OsStr::new)),
                NetMode::Offline,
                "{v:?}"
            );
        }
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
