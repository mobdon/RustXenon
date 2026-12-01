//! Web requests (XHttp, shaped like WinHTTP) and the sign-in tokens for
//! web services (XAuth).
//!
//! Offline, everything that stays on the console works: the library
//! starts, and sessions, connections and requests are handles, as on the
//! console, where none of them touches the network yet. Sending a request
//! fails at once with the network mode's error, so nothing is left to wait
//! on and no status callback ever runs. A token needs an online sign-in,
//! so asking for one fails too. URLs are split for real.

use super::net::now;
use super::threads::set_last_error;
use super::*;
use std::ops::Range;

/// The tag of the session, connection and request handles.
const HTTP_HANDLE: u32 = 4;

/// What `XHttpSetStatusCallback` answers for a handle it does not know.
const INVALID_STATUS_CALLBACK: u32 = u32::MAX;

const ERROR_WINHTTP_INVALID_URL: u32 = 12005;
const ERROR_WINHTTP_UNRECOGNIZED_SCHEME: u32 = 12006;

/// `INTERNET_SCHEME` values and their default ports.
const SCHEME_HTTP: u32 = 1;
const SCHEME_HTTPS: u32 = 2;
const HTTP_PORT: u16 = 80;
const HTTPS_PORT: u16 = 443;

/// `URL_COMPONENTS.dwStructSize` must hold the struct's size, as in
/// WinHTTP. Checking it before writing also keeps a wrong argument from
/// sending the writes below into unrelated guest memory.
const URL_COMPONENTS_BYTES: u32 = 0x3C;
/// `URL_COMPONENTS` fields: (pointer, length) pairs for the parts, then the
/// scheme number and the 16-bit port.
const URL_SCHEME: u32 = 0x04;
const URL_SCHEME_ID: u32 = 0x0C;
const URL_HOST: u32 = 0x10;
const URL_PORT: u32 = 0x18;
const URL_USER: u32 = 0x1C;
const URL_PASSWORD: u32 = 0x24;
const URL_PATH: u32 = 0x2C;
const URL_EXTRA: u32 = 0x34;

/// Fails a call that answers a boolean: false, with `error` for
/// GetLastError.
fn fail(rt: &Runtime, c: &mut Context, error: u32) {
    set_last_error(rt, c, error);
    ret(c, 0);
}

fn is_http(h: u32) -> bool {
    matches!(k().handle(h), Some(Handle::Other(HTTP_HANDLE)))
}

/// A new handle under `parent` (none for a session), or null with the
/// error when the parent is not one of these handles.
fn open_under(rt: &Runtime, c: &mut Context, parent: Option<u32>) {
    if parent.is_some_and(|p| !is_http(p)) {
        return fail(rt, c, ERROR_INVALID_HANDLE);
    }
    ret(c, k().add_handle(Handle::Other(HTTP_HANDLE)));
}

/// A step of the request path (argument 1 is the request): no request
/// reaches a server offline, so it fails with the network mode's error.
fn request_fails(rt: &Runtime, c: &mut Context) {
    let e = if is_http(arg(rt, c, 1)) {
        now().error
    } else {
        ERROR_INVALID_HANDLE
    };
    fail(rt, c, e);
}

/// Starting the library touches no network, and titles treat a failed
/// start as a broken console, so it starts in every mode.
pub fn net_x_http_startup(_: &Runtime, c: &mut Context) {
    ret(c, 1);
}
/// Nothing was started that needs stopping.
pub fn net_x_http_shutdown(_: &Runtime, c: &mut Context) {
    ret(c, 1);
}
/// (caller, agent, access type, proxy, proxy bypass, flags): a session.
/// Opening one is local, so it succeeds; the requests made in it fail.
pub fn net_x_http_open(rt: &Runtime, c: &mut Context) {
    open_under(rt, c, None);
}
/// (caller, session, server, port, flags): no name is looked up yet.
pub fn net_x_http_connect(rt: &Runtime, c: &mut Context) {
    open_under(rt, c, Some(arg(rt, c, 1)));
}
/// (caller, connection, verb, path, version, referrer, types, flags).
pub fn net_x_http_open_request(rt: &Runtime, c: &mut Context) {
    open_under(rt, c, Some(arg(rt, c, 1)));
}
/// (caller, handle).
pub fn net_x_http_close_handle(rt: &Runtime, c: &mut Context) {
    let h = arg(rt, c, 1);
    if !is_http(h) {
        return fail(rt, c, ERROR_INVALID_HANDLE);
    }
    k().close(h);
    ret(c, 1);
}
/// (caller, handle, callback, notifications, reserved): the previous
/// callback, always none. The callback is not kept, since every failure
/// is answered at once and nothing would ever call it.
pub fn net_x_http_set_status_callback(rt: &Runtime, c: &mut Context) {
    if !is_http(arg(rt, c, 1)) {
        set_last_error(rt, c, ERROR_INVALID_HANDLE);
        return ret(c, INVALID_STATUS_CALLBACK);
    }
    ret(c, 0);
}
/// (caller, request, headers, length, body, length, total, context).
pub fn net_x_http_send_request(rt: &Runtime, c: &mut Context) {
    request_fails(rt, c);
}
/// (caller, request, reserved).
pub fn net_x_http_receive_response(rt: &Runtime, c: &mut Context) {
    request_fails(rt, c);
}
/// (caller, request, level, name, buffer, length, index): no response, so
/// nothing is written.
pub fn net_x_http_query_headers(rt: &Runtime, c: &mut Context) {
    request_fails(rt, c);
}
/// (caller, request, buffer, size, bytes read out): no bytes.
pub fn net_x_http_read_data(rt: &Runtime, c: &mut Context) {
    let read = arg(rt, c, 4);
    if read != 0 {
        rt.mem.write_u32(read, 0);
    }
    request_fails(rt, c);
}
/// (caller, session, milliseconds): with no request ever in flight there
/// is no work, so it returns at once.
pub fn net_x_http_do_work(rt: &Runtime, c: &mut Context) {
    if !is_http(arg(rt, c, 1)) {
        return fail(rt, c, ERROR_INVALID_HANDLE);
    }
    ret(c, 1);
}

/// Where each part of a URL lies in it (byte ranges), with its scheme
/// number and port.
#[derive(Debug, PartialEq, Eq)]
pub struct UrlParts {
    pub scheme: Range<usize>,
    pub scheme_id: u32,
    pub user: Range<usize>,
    pub password: Range<usize>,
    pub host: Range<usize>,
    pub port: u16,
    pub path: Range<usize>,
    pub extra: Range<usize>,
}

/// Splits `scheme://[user[:password]@]host[:port][path][?extra|#extra]`,
/// or gives the error XHttpCrackUrl answers. Escapes are left as written.
pub fn crack_url(url: &str) -> Result<UrlParts, u32> {
    let scheme_end = url.find("://").ok_or(ERROR_WINHTTP_INVALID_URL)?;
    let scheme = &url[..scheme_end];
    let (scheme_id, default_port) = if scheme.eq_ignore_ascii_case("http") {
        (SCHEME_HTTP, HTTP_PORT)
    } else if scheme.eq_ignore_ascii_case("https") {
        (SCHEME_HTTPS, HTTPS_PORT)
    } else {
        return Err(ERROR_WINHTTP_UNRECOGNIZED_SCHEME);
    };
    let auth = scheme_end + 3;
    let find_from =
        |from: usize, chars: &[char]| url[from..].find(chars).map_or(url.len(), |i| from + i);
    let auth_end = find_from(auth, &['/', '?', '#']);
    let extra = find_from(auth_end, &['?', '#']);
    let (user, password, host_start) = match url[auth..auth_end].rfind('@') {
        Some(i) => {
            let at = auth + i;
            match url[auth..at].find(':') {
                Some(j) => (auth..auth + j, auth + j + 1..at, at + 1),
                None => (auth..at, at..at, at + 1),
            }
        }
        None => (auth..auth, auth..auth, auth),
    };
    let (host, port) = match url[host_start..auth_end].rfind(':') {
        Some(i) => {
            let colon = host_start + i;
            let port = url[colon + 1..auth_end]
                .parse()
                .map_err(|_| ERROR_WINHTTP_INVALID_URL)?;
            (host_start..colon, port)
        }
        None => (host_start..auth_end, default_port),
    };
    if host.is_empty() {
        return Err(ERROR_WINHTTP_INVALID_URL);
    }
    Ok(UrlParts {
        scheme: 0..scheme_end,
        scheme_id,
        user,
        password,
        host,
        port,
        path: auth_end..extra,
        extra: extra..url.len(),
    })
}

/// (caller, URL, length or 0 for zero-terminated, flags, components).
/// Each wanted part is copied into the caller's buffer, or, with no buffer
/// but a nonzero length, pointed at inside the URL, as WinHTTP does.
pub fn net_x_http_crack_url(rt: &Runtime, c: &mut Context) {
    let (url, len, comps) = (arg(rt, c, 1), arg(rt, c, 2), arg(rt, c, 4));
    if url == 0 || comps == 0 || rt.mem.read_u32(comps) != URL_COMPONENTS_BYTES {
        return fail(rt, c, ERROR_INVALID_PARAMETER);
    }
    let bytes = match len {
        0 => cbytes(rt, url),
        n if n as usize <= CSTR_MAX => {
            let mut b = vec![0; n as usize];
            rt.mem.read_bytes(url, &mut b);
            b
        }
        _ => return fail(rt, c, ERROR_WINHTTP_INVALID_URL),
    };
    let parts = std::str::from_utf8(&bytes)
        .map_err(|_| ERROR_WINHTTP_INVALID_URL)
        .and_then(crack_url);
    let parts = match parts {
        Ok(p) => p,
        Err(e) => return fail(rt, c, e),
    };
    rt.mem.write_u32(comps + URL_SCHEME_ID, parts.scheme_id);
    rt.mem.write_u16(comps + URL_PORT, parts.port);
    let mut fits = true;
    for (field, part) in [
        (URL_SCHEME, parts.scheme),
        (URL_HOST, parts.host),
        (URL_USER, parts.user),
        (URL_PASSWORD, parts.password),
        (URL_PATH, parts.path),
        (URL_EXTRA, parts.extra),
    ] {
        fits &= write_part(rt, comps + field, url, &bytes, part);
    }
    if !fits {
        return fail(rt, c, ERROR_INSUFFICIENT_BUFFER);
    }
    ret(c, 1);
}

/// Fills one (pointer, length) pair of `URL_COMPONENTS` at `at` with the
/// `part` of the URL (guest address `url`, bytes `text`). False when the
/// caller's buffer is too small; its length then says how much it needs.
fn write_part(rt: &Runtime, at: u32, url: u32, text: &[u8], part: Range<usize>) -> bool {
    let (buf, size) = (rt.mem.read_u32(at), rt.mem.read_u32(at + 4));
    let len = part.len() as u32;
    if buf == 0 {
        if size != 0 {
            rt.mem.write_u32(at, url + part.start as u32);
            rt.mem.write_u32(at + 4, len);
        }
        return true;
    }
    // The size counts the terminator.
    if size <= len {
        rt.mem.write_u32(at + 4, len + 1);
        return false;
    }
    rt.mem.write_bytes(buf, &text[part]);
    rt.mem.write_u8(buf + len, 0);
    rt.mem.write_u32(at + 4, len);
    true
}

// ---- XAuth -----------------------------------------------------------------

/// (settings): on the console start-up only records the settings, so it
/// succeeds; the tokens are what need an online sign-in.
pub fn xamp_x_auth_startup(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// (buffer count out): no buffer was set aside for the title at start-up,
/// so there is none to give back.
pub fn xamp_x_auth_shutdown(rt: &Runtime, c: &mut Context) {
    let out = arg(rt, c, 0);
    if out != 0 {
        rt.mem.write_u32(out, 0);
    }
}
/// No buffer (see [`xamp_x_auth_shutdown`]).
pub fn xamp_x_auth_get_title_buffer(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// The profile is signed in locally only, and a token needs an online
/// sign-in. An HRESULT, so it reads as a failure to either kind of check.
pub fn xam_get_token(_: &Runtime, c: &mut Context) {
    ret(c, hresult_from_win32(ERROR_NOT_LOGGED_ON));
}
/// No token is ever handed out, so there is none to free.
pub fn xam_free_token(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// No: the title gets no plain local sockets from XAuth.
pub fn xamp_x_auth_is_local_socket_allowed(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part<'a>(url: &'a str, r: &Range<usize>) -> &'a str {
        &url[r.clone()]
    }

    #[test]
    fn a_full_url_splits_into_every_part() {
        let url = "HTTPS://user:pa:ss@example.com:8443/a/b.txt?x=1#top";
        let p = crack_url(url).unwrap();
        assert_eq!(part(url, &p.scheme), "HTTPS");
        assert_eq!(p.scheme_id, SCHEME_HTTPS);
        assert_eq!(part(url, &p.user), "user");
        assert_eq!(part(url, &p.password), "pa:ss");
        assert_eq!(part(url, &p.host), "example.com");
        assert_eq!(p.port, 8443);
        assert_eq!(part(url, &p.path), "/a/b.txt");
        assert_eq!(part(url, &p.extra), "?x=1#top");
    }

    #[test]
    fn missing_parts_are_empty_and_ports_default() {
        let url = "http://host";
        let p = crack_url(url).unwrap();
        assert_eq!((p.scheme_id, p.port), (SCHEME_HTTP, HTTP_PORT));
        assert_eq!(part(url, &p.host), "host");
        assert!(p.user.is_empty() && p.password.is_empty());
        assert_eq!(p.path, url.len()..url.len());
        assert_eq!(p.extra, url.len()..url.len());
        assert_eq!(crack_url("https://h/").unwrap().port, HTTPS_PORT);
        // A query straight after the host: no path.
        let url = "http://h?q";
        let p = crack_url(url).unwrap();
        assert!(p.path.is_empty());
        assert_eq!(part(url, &p.extra), "?q");
        // An '@' or ':' in the path is not user or port.
        let url = "http://h/a@b:c";
        let p = crack_url(url).unwrap();
        assert_eq!((part(url, &p.host), p.port), ("h", HTTP_PORT));
        assert!(p.user.is_empty());
    }

    #[test]
    fn bad_urls_give_their_errors() {
        assert_eq!(
            crack_url("ftp://h/"),
            Err(ERROR_WINHTTP_UNRECOGNIZED_SCHEME)
        );
        for bad in [
            "example.com/x",
            "http:///x",
            "http://h:/",
            "http://h:99999/",
            "http://u@/",
        ] {
            assert_eq!(crack_url(bad), Err(ERROR_WINHTTP_INVALID_URL), "{bad}");
        }
    }
}
