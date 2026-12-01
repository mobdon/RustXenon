//! System library calls: content packages on the local data folder,
//! notifications, tasks, system interface screens (closed at once) and
//! voice (no headset). The controller is in [`super::input`], the profile
//! in [`super::profile`].

use super::*;
use std::path::PathBuf;

/// Completes an asynchronous request: result, length, extended error, and
/// its event.
pub fn complete(rt: &Runtime, c: &Context, ov: u32, result: u32, length: u32) {
    if ov == 0 {
        return;
    }
    if std::env::var_os("XENON_TRACE_PROFILE").is_some() {
        crate::log(&format!(
            "[xam] complete {ov:#x}: result {result:#x}, event {:#x}, routine {:#x}, context {:#x}",
            rt.mem.read_u32(ov + 0xC),
            rt.mem.read_u32(ov + 0x10),
            rt.mem.read_u32(ov + 0x14)
        ));
    }
    rt.mem.write_u32(ov, result);
    rt.mem.write_u32(ov + 4, length);
    // The extended error is the result as a system error code (HRESULT):
    // titles check it for "no more files" to end an enumeration.
    rt.mem.write_u32(ov + 0x18, hresult_from_win32(result));
    let ev = rt.mem.read_u32(ov + 0xC);
    if ev != 0 {
        if let Some(a) = super::objects::object_of(rt, c, ev) {
            if let super::objects::KObj::Event(e) = &*super::objects::get(rt, a) {
                e.set();
            }
        }
    }
}

/// With a request block the call completes it and answers "pending";
/// without one it answers the result directly.
fn finish(rt: &Runtime, c: &mut Context, ov: u32, result: u32) {
    if ov != 0 {
        complete(rt, c, ov, result, 0);
        ret(c, ERROR_IO_PENDING);
    } else {
        ret(c, result);
    }
}

pub fn xam_enable_inactivity_processing(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
pub fn xam_reset_inactivity(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

// ---- users -----------------------------------------------------------------

pub fn xam_user_are_users_friends(rt: &Runtime, c: &mut Context) {
    let ov = arg(rt, c, 4);
    finish(rt, c, ov, ERROR_NOT_LOGGED_ON);
}
pub fn xam_user_get_membership_tier_from_xuid(rt: &Runtime, c: &mut Context) {
    let ov = arg(rt, c, 2);
    finish(rt, c, ov, ERROR_NO_SUCH_USER);
}
pub fn xam_user_get_online_country_from_xuid(rt: &Runtime, c: &mut Context) {
    let ov = arg(rt, c, 2);
    finish(rt, c, ov, ERROR_NO_SUCH_USER);
}
/// (title, user, id, flags, offset, count, buffer size out, handle out):
/// an empty list of achievements for the signed-in profile.
pub fn xam_user_create_achievement_enumerator(rt: &Runtime, c: &mut Context) {
    let (user, count, size, out) = (arg(rt, c, 1), arg(rt, c, 5), arg(rt, c, 6), arg(rt, c, 7));
    if user != 0 {
        return ret(c, ERROR_NO_SUCH_USER);
    }
    if size != 0 {
        rt.mem.write_u32(size, count.max(1) * 0x24);
    }
    let h = k().add_handle(Handle::Other(3));
    if out != 0 {
        rt.mem.write_u32(out, h);
    }
    ret(c, ERROR_SUCCESS);
}
pub fn xam_user_create_stats_enumerator(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_NO_SUCH_USER);
}

// ---- enumerators -------------------------------------------------------------

pub fn xam_create_enumerator_handle(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_FUNCTION_FAILED);
}
pub fn xam_get_private_enum_structure_from_handle(_: &Runtime, c: &mut Context) {
    ret(c, STATUS_INVALID_HANDLE);
}
/// (handle, flags, buffer, size, items out, request block). Gives the next
/// records of a content list; every other list is empty. Asked
/// synchronously, an empty answer is "no more files"; with a request block
/// it completes with success and the record count (zero at the end), which
/// is what a title that scans saves waits for (with "no more files" there
/// it never ends the scan).
pub fn xam_enumerate(rt: &Runtime, c: &mut Context) {
    let (h, buf, size, items, ov) = (
        arg(rt, c, 0),
        arg(rt, c, 2),
        arg(rt, c, 3),
        arg(rt, c, 4),
        arg(rt, c, 5),
    );
    let mut n = 0;
    if let Some(Handle::Items(l)) = k().handle(h) {
        let mut l = l.lock().unwrap();
        let room = l.1.min(size / CONTENT_DATA);
        while n < room {
            let Some(r) = l.0.pop_front() else { break };
            rt.mem.write_bytes(buf + n * CONTENT_DATA, &r);
            n += 1;
        }
    }
    if items != 0 {
        rt.mem.write_u32(items, n);
    }
    if ov != 0 {
        complete(rt, c, ov, ERROR_SUCCESS, n);
        ret(c, ERROR_IO_PENDING);
    } else {
        ret(
            c,
            if n > 0 {
                ERROR_SUCCESS
            } else {
                ERROR_NO_MORE_FILES
            },
        );
    }
}

// ---- content -----------------------------------------------------------------

/// Content data (XCONTENT_DATA, 0x134 bytes): device id, content type,
/// display name (128 UTF-16 characters) at +8, file name (42 bytes) at
/// +0x108. Each package is a folder `content/<file name>` in the data
/// folder, with its type and display name in `content/<file name>.meta`
/// so an enumeration can list it again on a later run.
pub const CONTENT_DATA: u32 = 0x134;
/// Saved games: the content type a package without a `.meta` file (one
/// made before they were kept) is listed as.
const SAVED_GAME: u32 = 1;
/// The one storage device: the hard disk.
const HARD_DISK: u32 = 1;

/// The package folder name of content data: its file name, cut to
/// characters that are safe in one path component. A name of only dots
/// (`.` or `..`) would name the content folder or the data folder itself,
/// so it becomes the fallback name too.
fn content_name(rt: &Runtime, data: u32) -> String {
    let mut name = cstr(rt, data + 0x108);
    name.retain(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch));
    if name.chars().all(|ch| ch == '.') {
        name = "content".into();
    }
    name
}

pub(crate) fn content_root() -> PathBuf {
    k().data_dir.join("content")
}

/// Where "create always" moves the package it replaces (one copy per
/// package): outside `content`, so it is never listed or opened as a save.
fn backup_root() -> PathBuf {
    k().data_dir.join("content.bak")
}

/// One content record as the guest reads it (on the hard disk, device 1).
pub fn content_record(ty: u32, display: &str, file: &str) -> Vec<u8> {
    let mut r = vec![0; CONTENT_DATA as usize];
    r[..4].copy_from_slice(&HARD_DISK.to_be_bytes());
    r[4..8].copy_from_slice(&ty.to_be_bytes());
    for (i, ch) in display.encode_utf16().take(127).enumerate() {
        r[8 + 2 * i..10 + 2 * i].copy_from_slice(&ch.to_be_bytes());
    }
    let f = &file.as_bytes()[..file.len().min(41)];
    r[0x108..0x108 + f.len()].copy_from_slice(f);
    r
}

/// What a create flag (low four bits: 1 create new, 2 create always, 3
/// open existing, 4 open always, 5 truncate existing) does to a package
/// that does or does not exist: Ok(empty it first) or the error.
pub fn content_open(flag: u32, existed: bool) -> Result<bool, u32> {
    match (flag & 0xF, existed) {
        (1, true) => Err(ERROR_ALREADY_EXISTS),
        (3 | 5, false) => Err(ERROR_PATH_NOT_FOUND),
        (2 | 5, true) => Ok(true),
        _ => Ok(false),
    }
}

/// (type, display name) of the packages in `root`.
pub fn content_list(root: &std::path::Path) -> Vec<(String, u32, String)> {
    let mut out: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let meta = std::fs::read_to_string(root.join(format!("{file}.meta"))).ok();
            let (ty, display) = meta
                .as_deref()
                .and_then(|m| m.split_once('\n'))
                .and_then(|(t, d)| Some((u32::from_str_radix(t.trim(), 16).ok()?, d.trim_end())))
                .map_or((SAVED_GAME, file.clone()), |(t, d)| (t, d.to_string()));
            (file, ty, display)
        })
        .collect();
    out.sort();
    out
}

/// (user, root name, content data, flags, disposition out, licence out,
/// cache size, content size, request block).
pub fn xam_content_create_ex(rt: &Runtime, c: &mut Context) {
    let (root, data, flags, disp, lic, ov) = (
        arg(rt, c, 1),
        arg(rt, c, 2),
        arg(rt, c, 3),
        arg(rt, c, 4),
        arg(rt, c, 5),
        arg(rt, c, 8),
    );
    let name = content_name(rt, data);
    let dir = content_root().join(&name);
    let existed = dir.is_dir();
    let root_name = cstr(rt, root);
    crate::log(&format!(
        "[xam] content {name:?} as {root_name}: flags {flags:#x}, type {:#x}, {}",
        rt.mem.read_u32(data + 4),
        if existed { "exists" } else { "new" }
    ));
    let empty = match content_open(flags, existed) {
        Ok(e) => e,
        Err(e) => return finish(rt, c, ov, e),
    };
    if empty {
        // The old save is moved aside, not deleted, so a crash before the
        // title writes the new one still leaves it on disk.
        let bak = backup_root().join(&name);
        let _ = std::fs::remove_dir_all(&bak);
        let _ = std::fs::create_dir_all(backup_root());
        // If it cannot be moved (a file in it still open, say), it stays:
        // the title overwrites what it writes, and nothing is half deleted.
        if let Err(e) = std::fs::rename(&dir, &bak) {
            crate::log(&format!(
                "[xam] cannot move the old content {name:?} aside ({e}); left in place"
            ));
        }
    }
    if !existed || empty {
        let meta = format!(
            "{:x}\n{}",
            rt.mem.read_u32(data + 4),
            super::rtl::wstr(rt, data + 8)
        );
        let _ = std::fs::create_dir_all(content_root());
        if let Err(e) = std::fs::write(content_root().join(format!("{name}.meta")), meta) {
            crate::log(&format!("[xam] cannot store content {name:?} details: {e}"));
        }
    }
    super::files::link_root(&root_name, dir);
    if disp != 0 {
        rt.mem
            .write_u32(disp, if existed && !empty { 2 } else { 1 });
    }
    if lic != 0 {
        rt.mem.write_u32(lic, 0);
    }
    finish(rt, c, ov, ERROR_SUCCESS);
}

pub fn xam_content_close(rt: &Runtime, c: &mut Context) {
    let (root, ov) = (arg(rt, c, 0), arg(rt, c, 1));
    super::files::unlink_root(&cstr(rt, root));
    finish(rt, c, ov, ERROR_SUCCESS);
}

/// (user, content data, request block): removes the package folder and its
/// `.meta` file. An open package (a root still linked to it) is refused,
/// so a save being written is never half deleted.
pub fn xam_content_delete(rt: &Runtime, c: &mut Context) {
    let (data, ov) = (arg(rt, c, 1), arg(rt, c, 2));
    let name = content_name(rt, data);
    let dir = content_root().join(&name);
    let open = k().links.lock().unwrap().iter().any(|l| l.1 == dir);
    let result = if open {
        ERROR_ACCESS_DENIED
    } else if !dir.is_dir() {
        ERROR_FILE_NOT_FOUND
    } else if let Err(e) = std::fs::remove_dir_all(&dir) {
        crate::log(&format!("[xam] cannot delete content {name:?}: {e}"));
        ERROR_ACCESS_DENIED
    } else {
        // Without its folder the details are never listed; a stale one is
        // only clutter, so a failure here does not fail the delete.
        let _ = std::fs::remove_file(content_root().join(format!("{name}.meta")));
        ERROR_SUCCESS
    };
    crate::log(&format!("[xam] delete content {name:?}: {result}"));
    finish(rt, c, ov, result);
}

/// (device, request block): the hard disk is there; no other device is.
pub fn xam_content_get_device_state(rt: &Runtime, c: &mut Context) {
    let (id, ov) = (arg(rt, c, 0), arg(rt, c, 1));
    let result = if id == HARD_DISK {
        ERROR_SUCCESS
    } else {
        ERROR_DEVICE_NOT_CONNECTED
    };
    finish(rt, c, ov, result);
}

/// (user, device, type, flags, records per call, buffer size out, handle
/// out): the packages of that type on the hard disk (device 0 is any).
pub fn xam_content_create_enumerator(rt: &Runtime, c: &mut Context) {
    let (dev, ty, per, size, out) = (
        arg(rt, c, 1),
        arg(rt, c, 2),
        arg(rt, c, 4),
        arg(rt, c, 5),
        arg(rt, c, 6),
    );
    let per = per.max(1);
    if size != 0 {
        rt.mem.write_u32(size, CONTENT_DATA * per);
    }
    let items: std::collections::VecDeque<_> = if matches!(dev, 0 | HARD_DISK) {
        content_list(&content_root())
            .into_iter()
            .filter(|x| x.1 == ty)
            .map(|(f, t, d)| content_record(t, &d, &f))
            .collect()
    } else {
        Default::default()
    };
    crate::log(&format!(
        "[xam] content list of type {ty:#x} on device {dev}: {} found",
        items.len()
    ));
    let h = k().add_handle(Handle::Items(std::sync::Arc::new(Mutex::new((items, per)))));
    rt.mem.write_u32(out, h);
    ret(c, ERROR_SUCCESS);
}

pub fn xam_content_get_device_data(rt: &Runtime, c: &mut Context) {
    let (id, p) = (arg(rt, c, 0), arg(rt, c, 1));
    if id != HARD_DISK {
        return ret(c, ERROR_DEVICE_NOT_CONNECTED);
    }
    fill(rt, p, 0x50, 0);
    rt.mem.write_u32(p, 1);
    rt.mem.write_u32(p + 4, 1);
    rt.mem.write_u64(p + 8, 20 << 30);
    rt.mem.write_u64(p + 16, 10 << 30);
    for (i, ch) in "Hard Drive".encode_utf16().enumerate() {
        rt.mem.write_u16(p + 24 + 2 * i as u32, ch);
    }
    ret(c, ERROR_SUCCESS);
}

pub fn xam_content_set_thumbnail(rt: &Runtime, c: &mut Context) {
    let ov = arg(rt, c, 4);
    finish(rt, c, ov, ERROR_SUCCESS);
}

pub fn xam_content_get_creator(rt: &Runtime, c: &mut Context) {
    let (is, xuid, ov) = (arg(rt, c, 2), arg(rt, c, 3), arg(rt, c, 4));
    if is != 0 {
        rt.mem.write_u32(is, 1);
    }
    if xuid != 0 {
        rt.mem.write_u64(xuid, super::profile::XUID);
    }
    finish(rt, c, ov, ERROR_SUCCESS);
}

// ---- system ----------------------------------------------------------------

pub fn xam_get_execution_id(rt: &Runtime, c: &mut Context) {
    let p = super::rtl::header_field(rt, k().xex_header, 0x0004_0006);
    rt.mem.write_u32(arg(rt, c, 0), p);
    ret(
        c,
        if p != 0 {
            STATUS_SUCCESS
        } else {
            STATUS_UNSUCCESSFUL
        },
    );
}

pub fn xam_get_system_version(_: &Runtime, c: &mut Context) {
    ret(c, 0x2000_4497);
}

/// The running title's id, from its executable header.
pub fn xam_get_current_title_id(_: &Runtime, c: &mut Context) {
    ret(c, k().title_id);
}

pub fn xam_alloc(rt: &Runtime, c: &mut Context) {
    let (size, out) = (arg(rt, c, 1), arg(rt, c, 2));
    let a = super::memory::pool_take(rt, c, size, "pool (XamAlloc)");
    rt.mem.write_u32(out, a);
    ret(c, ERROR_SUCCESS);
}

pub fn xam_free(rt: &Runtime, c: &mut Context) {
    super::memory::pool_give(c, arg(rt, c, 0), "pool (XamFree)");
    ret(c, ERROR_SUCCESS);
}

pub fn x_get_av_pack(_: &Runtime, c: &mut Context) {
    ret(c, 8); // HDMI
}
pub fn x_get_game_region(_: &Runtime, c: &mut Context) {
    ret(c, 0x00FF);
}
/// The system language every language query answers: English.
pub const LANGUAGE: u32 = 1;

/// `XGetLanguage` and `XamGetLanguage`: [`LANGUAGE`].
pub fn x_get_language(_: &Runtime, c: &mut Context) {
    ret(c, LANGUAGE);
}
pub fn x_get_video_mode(rt: &Runtime, c: &mut Context) {
    super::video::vd_query_video_mode(rt, c);
}

pub fn xam_loader_launch_title(rt: &Runtime, c: &mut Context) {
    panic!(
        "guest asked to launch another title ({})",
        cstr(rt, arg(rt, c, 0))
    );
}
pub fn xam_loader_terminate_title(_: &Runtime, _: &mut Context) {
    panic!("guest asked to end the title");
}

/// (data, size): launch data for the next title. Dropped: launching a title
/// stops the run ([`xam_loader_launch_title`]), so nothing could read it.
pub fn xam_loader_set_launch_data(rt: &Runtime, c: &mut Context) {
    crate::log(&format!(
        "[xam] launch data of {} bytes dropped: no title is launched after this one",
        arg(rt, c, 1)
    ));
    ret(c, ERROR_SUCCESS);
}

/// (size out): this title was not launched with data, so "not found" and
/// a size of 0, as on a console.
pub fn xam_loader_get_launch_data_size(rt: &Runtime, c: &mut Context) {
    let out = arg(rt, c, 0);
    if out == 0 {
        return ret(c, ERROR_INVALID_PARAMETER);
    }
    rt.mem.write_u32(out, 0);
    ret(c, ERROR_NOT_FOUND);
}

/// (buffer, size): no launch data, so "not found" and nothing written.
pub fn xam_loader_get_launch_data(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_NOT_FOUND);
}

/// (user out, action out, user id out): false, no custom action was
/// pressed: the system guide that offers them is never shown.
pub fn x_custom_get_last_action_press(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

/// Runs the task callback on a new thread with the message as argument.
pub fn xam_task_schedule(rt: &Runtime, c: &mut Context) {
    let (f, msg, out) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 3));
    let (h, _) = super::threads::create(rt, 0, f, msg, 0, false, 0);
    if out != 0 {
        rt.mem.write_u32(out, h);
    }
    ret(c, STATUS_SUCCESS);
}
pub fn xam_task_close_handle(rt: &Runtime, c: &mut Context) {
    k().close(arg(rt, c, 0));
    ret(c, STATUS_SUCCESS);
}
pub fn xam_task_should_exit(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

// ---- messages and notifications ----------------------------------------------

/// One notification listener. Its handle is a manual-reset event that is
/// set while notifications are queued: titles wait on it (alone or with
/// their own events) before calling `XNotifyGetNext`.
struct Listener {
    handle: u32,
    /// Areas wanted, one bit each.
    mask: u64,
    /// Queued (id, value).
    queue: std::collections::VecDeque<(u32, u32)>,
    signal: std::sync::Arc<super::objects::KObj>,
}

impl Listener {
    /// Sets the listener's event while anything is queued, else resets it.
    fn sync(&self) {
        if let super::objects::KObj::Event(e) = &*self.signal {
            if self.queue.is_empty() {
                e.reset();
            } else {
                e.set();
            }
        }
    }
}

static LISTENERS: Mutex<Vec<Listener>> = Mutex::new(Vec::new());

/// Queues a notification for every listener of its area (the id's top
/// bits name the area: 0 system, 1 live, 2 friends, 3 custom...).
pub fn broadcast(id: u32, value: u32) {
    let area = 1u64 << (id >> 25);
    for l in LISTENERS
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|l| l.mask & area != 0)
    {
        l.queue.push_back((id, value));
        l.sync();
    }
}

/// (mask, highest version). The first system listener gets what a console
/// sends at start: system interface on and off, sign-in changed, input
/// devices changed, input configuration changed (each twice).
pub fn xam_notify_create_listener(rt: &Runtime, c: &mut Context) {
    let mask = c.r[3];
    let mut ls = LISTENERS.lock().unwrap();
    let first = ls.iter().all(|l| l.mask & 1 == 0);
    let mut queue = std::collections::VecDeque::new();
    if first && mask & 1 != 0 {
        queue.extend([
            (9, 1),
            (9, 0),
            (0xA, 1),
            (0xA, 1),
            (0x12, 0),
            (0x12, 0),
            (0x13, 0),
            (0x13, 0),
        ]);
    }
    // A notification (manual-reset) event, set below while anything is queued.
    let handle = super::objects::create(rt, 0, 0, 0, 0);
    let Some(Handle::Object(a)) = k().handle(handle) else {
        unreachable!("a new object has an object handle")
    };
    let l = Listener {
        handle,
        mask,
        queue,
        signal: super::objects::get(rt, a),
    };
    l.sync();
    ls.push(l);
    ret(c, handle);
}

/// (listener, wanted id or 0, id out, value out): 1 when one was taken.
pub fn x_notify_get_next(rt: &Runtime, c: &mut Context) {
    let (h, want, id_p, val_p) = (arg(rt, c, 0), arg(rt, c, 1), arg(rt, c, 2), arg(rt, c, 3));
    let mut ls = LISTENERS.lock().unwrap();
    let got = ls.iter_mut().find(|l| l.handle == h).and_then(|l| {
        let i = l.queue.iter().position(|x| want == 0 || x.0 == want)?;
        let got = l.queue.remove(i);
        l.sync();
        got
    });
    let (id, val) = got.unwrap_or((0, 0));
    if id_p != 0 {
        rt.mem.write_u32(id_p, id);
    }
    if val_p != 0 {
        rt.mem.write_u32(val_p, val);
    }
    ret(c, got.is_some() as u32);
}

/// (app, message, buffer, size). The media player's "who controls
/// playback" (app 0xFA, 0x7001B: client, controller out, locked out) says
/// the title does and nothing is locked; other messages are refused.
pub fn x_msg_in_process_call(rt: &Runtime, c: &mut Context) {
    let buf = arg(rt, c, 2);
    if arg(rt, c, 0) == 0xFA && arg(rt, c, 1) == 0x7_001B && buf != 0 {
        for p in [rt.mem.read_u32(buf + 4), rt.mem.read_u32(buf + 8)] {
            if p != 0 {
                rt.mem.write_u32(p, 0);
            }
        }
        return ret(c, 0);
    }
    crate::log(&format!(
        "[xam] message {:#x} to app {:#x} refused",
        arg(rt, c, 1),
        arg(rt, c, 0)
    ));
    ret(c, 0x8007_0490); // ERROR_NOT_FOUND as HRESULT
}
/// Presence context and property writes (app 0xFB, 0xB0006 and 0xB0007)
/// are accepted and dropped; other requests are refused.
pub fn x_msg_start_io_request(rt: &Runtime, c: &mut Context) {
    let ov = arg(rt, c, 2);
    if arg(rt, c, 0) == 0xFB && matches!(arg(rt, c, 1), 0xB_0006 | 0xB_0007) {
        return finish(rt, c, ov, ERROR_SUCCESS);
    }
    crate::log(&format!(
        "[xam] request {:#x} to app {:#x} refused",
        arg(rt, c, 1),
        arg(rt, c, 0)
    ));
    finish(rt, c, ov, ERROR_FUNCTION_FAILED);
}
pub fn x_msg_start_io_request_ex(rt: &Runtime, c: &mut Context) {
    x_msg_start_io_request(rt, c);
}
pub fn x_msg_cancel_io_request(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

/// No notifications.
pub fn x_notify_position_ui(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}

// ---- system screens: closed at once ------------------------------------------

/// The profile is already signed in: the screen opens and closes, and the
/// title hears that the system interface closed.
pub fn xam_show_signin_ui(_: &Runtime, c: &mut Context) {
    broadcast(9, 1);
    broadcast(9, 0);
    ret(c, ERROR_SUCCESS);
}

pub fn xam_show_player_review_ui(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_SUCCESS);
}
pub fn xam_show_marketplace_ui(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_SUCCESS);
}
pub fn xam_show_marketplace_download_items_ui(rt: &Runtime, c: &mut Context) {
    let ov = arg(rt, c, 5);
    finish(rt, c, ov, ERROR_SUCCESS);
}
pub fn xam_show_gamer_card_ui_for_xuid(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_SUCCESS);
}
pub fn xam_show_dirty_disc_error_ui(_: &Runtime, _: &mut Context) {
    panic!("guest reported a disc read error");
}
/// (user, title, text, button count, buttons, focus button, flags,
/// unused, result out, request block): picks the first button.
pub fn xam_show_message_box_ui_ex(rt: &Runtime, c: &mut Context) {
    let (result, ov) = (arg(rt, c, 8), arg(rt, c, 9));
    if result != 0 {
        rt.mem.write_u32(result, 0);
    }
    finish(rt, c, ov, ERROR_SUCCESS);
}
/// (user, flags, default text, title, description, result buffer, buffer
/// characters, request block): the player accepts the default text at
/// once, so the result is the default text (cut to fit) or empty. Without
/// a buffer with room for the terminator there is nowhere to answer.
pub fn xam_show_keyboard_ui(rt: &Runtime, c: &mut Context) {
    let (default, buf, chars, ov) = (arg(rt, c, 2), arg(rt, c, 5), arg(rt, c, 6), arg(rt, c, 7));
    if buf == 0 || chars == 0 {
        return ret(c, ERROR_INVALID_PARAMETER);
    }
    let mut n = 0;
    while default != 0 && n + 1 < chars {
        let ch = rt.mem.read_u16(default + 2 * n);
        if ch == 0 {
            break;
        }
        rt.mem.write_u16(buf + 2 * n, ch);
        n += 1;
    }
    rt.mem.write_u16(buf + 2 * n, 0);
    finish(rt, c, ov, ERROR_SUCCESS);
}
/// (user, title): the screen closes at once.
pub fn xam_show_achievements_ui(rt: &Runtime, c: &mut Context) {
    let user = arg(rt, c, 0);
    ret(
        c,
        if super::profile::signed_in(user) {
            ERROR_SUCCESS
        } else {
            ERROR_NO_SUCH_USER
        },
    );
}
/// Picks the hard disk.
pub fn xam_show_device_selector_ui(rt: &Runtime, c: &mut Context) {
    let (dev, ov) = (arg(rt, c, 4), arg(rt, c, 5));
    if dev != 0 {
        rt.mem.write_u32(dev, HARD_DISK);
    }
    finish(rt, c, ov, ERROR_SUCCESS);
}

// ---- voice and sessions -------------------------------------------------------

pub fn xam_voice_create(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_DEVICE_NOT_CONNECTED);
}
pub fn xam_voice_headset_present(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
pub fn xam_voice_submit_packet(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_DEVICE_NOT_CONNECTED);
}
pub fn xam_voice_close(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// False: no headset, so voice never runs in this process.
pub fn xam_voice_is_active_process(_: &Runtime, c: &mut Context) {
    ret(c, 0);
}
/// (port): accepted and ignored. The port is where a companion device
/// would reach the title over the network, and there is no network.
pub fn xam_lrc_set_title_port(_: &Runtime, c: &mut Context) {
    ret(c, ERROR_SUCCESS);
}
pub fn xam_session_create_handle(rt: &Runtime, c: &mut Context) {
    let h = k().add_handle(Handle::Other(2));
    rt.mem.write_u32(arg(rt, c, 0), h);
    ret(c, ERROR_SUCCESS);
}
pub fn xam_session_ref_obj_by_handle(rt: &Runtime, c: &mut Context) {
    let a = k().pool_alloc(rt, 0x40);
    rt.mem.write_u32(arg(rt, c, 1), a);
    ret(c, ERROR_SUCCESS);
}
