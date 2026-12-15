//! win-dock's hook into explorer's taskband thread.
//!
//! An app's ITaskbarList object finds the taskband window once, at HrInit, and sends to that
//! window for as long as it exists. An app that started before the dock found explorer's
//! taskband, which stays alive (hidden) while the dock runs, so its badges and progress go
//! there and never reach the dock. The dock loads this DLL into the thread of explorer's
//! taskband with SetWindowsHookEx: it sees those messages before explorer handles them and
//! passes them on to the window named by the "WinDockSink" property the dock puts on
//! explorer's taskband. Without the property (the dock quit or crashed) it does nothing.
//!
//! Explorer's Shell_TrayWnd lives on the same thread. While a shell flyout is open, explorer
//! lifts it above the dock's own Shell_TrayWnd, so apps' Shell_NotifyIcon calls reach explorer
//! instead of the dock: those are passed on to the window named by the "WinDockTraySink"
//! property, except the ones the dock forwards to explorer itself (it names their hash in
//! "WinDockFwd" while it sends).
//!
//! Task View covers the screen from a layer (z-order band) above ordinary windows, and only
//! the shell may move a window into another band. While Task View is open the dock asks, with
//! the registered message "WinDockSetBand" sent to explorer's taskband, to be lifted into
//! Task View's band; it's done from here, in explorer. Only the windows named by the taskband's
//! "WinDockBar" and "WinDockLabels" properties (the dock's bar and its hover labels) are moved.
//!
//! build.rs compiles this file into win_dock_hook.dll, which win-dock.exe embeds. No crates:
//! the few user32 calls it needs are declared here.

#![allow(non_snake_case, clippy::missing_safety_doc)]

type Hwnd = isize;
type Wparam = usize;
type Lparam = isize;
type Lresult = isize;

#[repr(C)]
struct CwpStruct {
    lParam: Lparam,
    wParam: Wparam,
    message: u32,
    hwnd: Hwnd,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wParam: Wparam,
    lParam: Lparam,
    time: u32,
    pt: [i32; 2],
}

#[link(name = "user32")]
unsafe extern "system" {
    fn CallNextHookEx(hhk: isize, code: i32, wp: Wparam, lp: Lparam) -> Lresult;
    fn GetPropW(hwnd: Hwnd, name: *const u16) -> isize;
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn SendMessageTimeoutW(hwnd: Hwnd, msg: u32, wp: Wparam, lp: Lparam, flags: u32, timeout: u32, result: *mut usize) -> isize;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
}

const HWND_TOPMOST: Hwnd = -1;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;

// Not in user32.lib (undocumented): imported from the DLL by name.
#[link(name = "user32", kind = "raw-dylib")]
unsafe extern "system" {
    /// Moves a window into a z-order band. Only the shell may.
    fn SetWindowBand(hwnd: Hwnd, after: Hwnd, band: u32) -> i32;
}

const WM_USER: u32 = 0x0400;
const WM_APP: u32 = 0x8000;
/// The dock's taskband takes WM_USER + n relayed from here as RELAY_BASE + n (taskband.rs).
const RELAY_BASE: u32 = WM_APP + 0x1000;
const PM_REMOVE: usize = 1;
const SMTO_ABORTIFHUNG: u32 = 2;
/// How long explorer's taskbar thread waits for the dock, at most.
const TIMEOUT_MS: u32 = 250;

/// The ITaskbarList messages the dock shows: progress value (64), progress state (65) and
/// overlay icon (79). Their wParam is the app's window.
fn relayed(n: u32) -> bool {
    matches!(n, 64 | 65 | 79)
}

/// An ASCII string as NUL-terminated UTF-16 (`s` includes the NUL).
const fn wide<const N: usize>(s: &[u8; N]) -> [u16; N] {
    let mut out = [0u16; N];
    let mut i = 0;
    while i < N {
        out[i] = s[i] as u16;
        i += 1;
    }
    out
}

static SINK: [u16; 12] = wide(b"WinDockSink\0");
static TRAY_SINK: [u16; 16] = wide(b"WinDockTraySink\0");
static FWD: [u16; 11] = wide(b"WinDockFwd\0");
static BAR: [u16; 11] = wide(b"WinDockBar\0");
static LABELS: [u16; 14] = wide(b"WinDockLabels\0");
static SET_BAND: [u16; 15] = wide(b"WinDockSetBand\0");
static SET_BAND_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The bands the dock may be moved to: the desktop's (1, every ordinary window's) and Task
/// View's (5).
fn allowed_band(band: u32) -> bool {
    matches!(band, 1 | 5)
}

/// "WinDockSetBand" (wParam: one of the dock's windows, lParam: the band), sent to the
/// taskband.
unsafe fn set_band(hwnd: Hwnd, msg: u32, wp: Wparam, lp: Lparam) {
    use std::sync::atomic::Ordering;
    let mut id = SET_BAND_MSG.load(Ordering::Relaxed);
    if id == 0 {
        id = unsafe { RegisterWindowMessageW(SET_BAND.as_ptr()) };
        SET_BAND_MSG.store(id, Ordering::Relaxed);
    }
    if msg != id || !allowed_band(lp as u32) {
        return;
    }
    unsafe {
        let win = wp as Hwnd;
        let ours = win != 0 && (GetPropW(hwnd, BAR.as_ptr()) == win || GetPropW(hwnd, LABELS.as_ptr()) == win);
        if ours && IsWindow(win) != 0 {
            SetWindowBand(win, 0, lp as u32);
            // And to the top of the band's always-on-top windows (above Task View itself).
            SetWindowPos(win, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

const WM_COPYDATA: u32 = 0x004A;
/// dwData of Shell_NotifyIcon's WM_COPYDATA, and of the same passed on to the dock.
const NOTIFY: usize = 1;
const RELAYED_NOTIFY: usize = 0x5D0C_0001;

#[repr(C)]
struct CopyData {
    dwData: usize,
    cbData: u32,
    lpData: *const u8,
}

/// FNV-1a over dwData and the bytes, never 0; tray.rs computes the same.
fn payload_hash(data: usize, bytes: &[u8]) -> isize {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in (data as u64).to_le_bytes().iter().chain(bytes) {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    (h | 1) as isize
}

/// A Shell_NotifyIcon call that reached explorer's tray: on to the dock's.
unsafe fn relay_notify(hwnd: Hwnd, wp: Wparam, lp: Lparam) {
    unsafe {
        let sink = GetPropW(hwnd, TRAY_SINK.as_ptr());
        if sink == 0 || lp == 0 || IsWindow(sink) == 0 {
            return;
        }
        let cds = &*(lp as *const CopyData);
        if cds.dwData != NOTIFY || cds.lpData.is_null() {
            return;
        }
        let bytes = std::slice::from_raw_parts(cds.lpData, cds.cbData as usize);
        if GetPropW(hwnd, FWD.as_ptr()) == payload_hash(cds.dwData, bytes) {
            return;
        }
        let relay = CopyData { dwData: RELAYED_NOTIFY, cbData: cds.cbData, lpData: cds.lpData };
        let mut result = 0usize;
        SendMessageTimeoutW(sink, WM_COPYDATA, wp, &relay as *const CopyData as Lparam, SMTO_ABORTIFHUNG, TIMEOUT_MS, &mut result);
    }
}

unsafe fn relay(hwnd: Hwnd, msg: u32, wp: Wparam, lp: Lparam) {
    if !(WM_USER..WM_USER + 0x200).contains(&msg) || !relayed(msg - WM_USER) {
        return;
    }
    unsafe {
        let sink = GetPropW(hwnd, SINK.as_ptr());
        if sink == 0 || IsWindow(sink) == 0 || IsWindow(wp as Hwnd) == 0 {
            return;
        }
        // Sent, not posted: the app may free its overlay icon as soon as explorer returns,
        // so the dock copies it while this waits.
        let mut result = 0usize;
        SendMessageTimeoutW(sink, RELAY_BASE + (msg - WM_USER), wp, lp, SMTO_ABORTIFHUNG, TIMEOUT_MS, &mut result);
    }
}

/// WH_CALLWNDPROC: messages sent to the thread's windows, before the window sees them.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn call_wnd_proc(code: i32, wp: Wparam, lp: Lparam) -> Lresult {
    unsafe {
        if code >= 0 && lp != 0 {
            let c = &*(lp as *const CwpStruct);
            if c.message == WM_COPYDATA {
                relay_notify(c.hwnd, c.wParam, c.lParam);
            } else if c.message >= 0xC000 {
                set_band(c.hwnd, c.message, c.wParam, c.lParam);
            } else {
                relay(c.hwnd, c.message, c.wParam, c.lParam);
            }
        }
        CallNextHookEx(0, code, wp, lp)
    }
}

/// WH_GETMESSAGE: messages posted to the thread, as they are taken from its queue.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn get_msg_proc(code: i32, wp: Wparam, lp: Lparam) -> Lresult {
    unsafe {
        if code >= 0 && wp == PM_REMOVE && lp != 0 {
            let m = &*(lp as *const Msg);
            relay(m.hwnd, m.message, m.wParam, m.lParam);
        }
        CallNextHookEx(0, code, wp, lp)
    }
}
