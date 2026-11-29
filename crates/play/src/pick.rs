//! The system's folder picker (Windows).

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::UI::Shell::{
    SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
};

/// Characters the picker's paths can hold (Windows' `MAX_PATH`).
const PATH_MAX: usize = 260;

/// Asks for a folder, with `title` above the folder tree, over the window
/// `owner` (its HWND, or null). `None` when the player cancels. It blocks
/// until the picker closes, so call it on a thread of its own.
pub fn folder(owner: *mut core::ffi::c_void, title: &str) -> Result<Option<PathBuf>, String> {
    // The picker's newer look needs COM on this thread.
    // SAFETY: no reserved pointer; undone below only if it succeeded.
    let com = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) } >= 0;
    let r = ask(owner, title);
    if com {
        // SAFETY: pairs the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
    r
}

fn ask(owner: *mut core::ffi::c_void, title: &str) -> Result<Option<PathBuf>, String> {
    let title: Vec<u16> = title.encode_utf16().chain([0]).collect();
    let mut name = [0u16; PATH_MAX];
    let info = BROWSEINFOW {
        hwndOwner: owner,
        pidlRoot: std::ptr::null_mut(),
        pszDisplayName: name.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        lpfn: None,
        lParam: 0,
        iImage: 0,
    };
    // SAFETY: `info` and the buffers it points at live through the call.
    let list = unsafe { SHBrowseForFolderW(&info) };
    if list.is_null() {
        return Ok(None);
    }
    let mut path = [0u16; PATH_MAX];
    // SAFETY: `list` is the item list the picker returned; `path` holds
    // `MAX_PATH` characters, the most this call writes.
    let ok = unsafe { SHGetPathFromIDListW(list, path.as_mut_ptr()) };
    // SAFETY: the picker's item list is the caller's to free, once.
    unsafe { CoTaskMemFree(list.cast()) };
    if ok == 0 {
        return Err("its path is too long, or it is not on a disk".into());
    }
    let n = path.iter().position(|&c| c == 0).unwrap_or(PATH_MAX);
    Ok(Some(OsString::from_wide(&path[..n]).into()))
}
