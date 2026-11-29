"""threadcpu.py <image name> <out.csv>: waits for a process with that image
name, then once a second logs every thread's CPU time (user + kernel) by
thread description: lines "seconds since process start,thread,cpu ms"."""
import ctypes
import ctypes.wintypes as W
import sys
import time

k32 = ctypes.WinDLL("kernel32", use_last_error=True)
TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD = 0x2, 0x4
THREAD_QUERY_LIMITED_INFORMATION = 0x0800
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [("dwSize", W.DWORD), ("cntUsage", W.DWORD), ("th32ProcessID", W.DWORD),
                ("th32DefaultHeapID", ctypes.c_size_t), ("th32ModuleID", W.DWORD),
                ("cntThreads", W.DWORD), ("th32ParentProcessID", W.DWORD),
                ("pcPriClassBase", ctypes.c_long), ("dwFlags", W.DWORD),
                ("szExeFile", ctypes.c_wchar * 260)]


class THREADENTRY32(ctypes.Structure):
    _fields_ = [("dwSize", W.DWORD), ("cntUsage", W.DWORD), ("th32ThreadID", W.DWORD),
                ("th32OwnerProcessID", W.DWORD), ("tpBasePri", ctypes.c_long),
                ("tpDeltaPri", ctypes.c_long), ("dwFlags", W.DWORD)]


k32.CreateToolhelp32Snapshot.restype = W.HANDLE
k32.OpenThread.restype = W.HANDLE
k32.OpenProcess.restype = W.HANDLE
k32.GetThreadDescription.argtypes = [W.HANDLE, ctypes.POINTER(ctypes.c_wchar_p)]
k32.LocalFree.argtypes = [ctypes.c_void_p]


def ft(f):
    return (f.dwHighDateTime << 32) | f.dwLowDateTime


def find(image):
    snap = k32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    e = PROCESSENTRY32W()
    e.dwSize = ctypes.sizeof(e)
    ok = k32.Process32FirstW(snap, ctypes.byref(e))
    pid = None
    while ok:
        if e.szExeFile.lower() == image.lower():
            pid = e.th32ProcessID
        ok = k32.Process32NextW(snap, ctypes.byref(e))
    k32.CloseHandle(snap)
    return pid


def threads(pid):
    snap = k32.CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)
    e = THREADENTRY32()
    e.dwSize = ctypes.sizeof(e)
    ok = k32.Thread32First(snap, ctypes.byref(e))
    out = {}
    while ok:
        if e.th32OwnerProcessID == pid:
            h = k32.OpenThread(THREAD_QUERY_LIMITED_INFORMATION, False, e.th32ThreadID)
            if h:
                d = ctypes.c_wchar_p()
                name = str(e.th32ThreadID)
                if k32.GetThreadDescription(h, ctypes.byref(d)) >= 0 and d.value:
                    name = d.value
                    k32.LocalFree(d)
                a, b, u, kk = W.FILETIME(), W.FILETIME(), W.FILETIME(), W.FILETIME()
                if k32.GetThreadTimes(h, ctypes.byref(a), ctypes.byref(b), ctypes.byref(kk), ctypes.byref(u)):
                    out[name] = out.get(name, 0) + (ft(u) + ft(kk)) / 1e4
                k32.CloseHandle(h)
        ok = k32.Thread32Next(snap, ctypes.byref(e))
    k32.CloseHandle(snap)
    return out


def main():
    image, path = sys.argv[1], sys.argv[2]
    while (pid := find(image)) is None:
        time.sleep(0.2)
    p = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    c, x, kk, u = W.FILETIME(), W.FILETIME(), W.FILETIME(), W.FILETIME()
    k32.GetProcessTimes(p, ctypes.byref(c), ctypes.byref(x), ctypes.byref(kk), ctypes.byref(u))
    start = ft(c)
    with open(path, "w") as f:
        while find(image) == pid:
            now = W.FILETIME()
            k32.GetSystemTimeAsFileTime(ctypes.byref(now))
            t = (ft(now) - start) / 1e7
            for name, ms in threads(pid).items():
                f.write(f"{t:.2f},{name},{ms:.1f}\n")
            f.flush()
            time.sleep(1)


main()
