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

/// "WinDockSink", NUL-terminated.
static SINK: [u16; 12] = {
    let s = b"WinDockSink\0";
    let mut out = [0u16; 12];
    let mut i = 0;
    while i < s.len() {
        out[i] = s[i] as u16;
        i += 1;
    }
    out
};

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
            relay(c.hwnd, c.message, c.wParam, c.lParam);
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
