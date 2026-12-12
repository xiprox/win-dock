//! The taskbar's button window. ITaskbarList / ITaskbarList3 calls (overlay badges,
//! progress, fullscreen marks, tabs, thumbnail buttons...) are sent to the window named by
//! the "TaskbandHWND" property on the first Shell_TrayWnd, as WM_USER + n messages. Our
//! Shell_TrayWnd names this window instead of explorer's (hidden) one: the dock keeps what
//! it shows (badges, progress), and every message goes on to explorer's taskband, so
//! explorer stays in the know (it tells appbars about fullscreen windows, for one).
//!
//! The message numbers come from ManagedShell (RetroBar's shell library), which handles
//! the same calls; messages we don't know yet are logged once each, to learn the rest.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::log;

/// Posted to the dock when a badge or a progress bar changed.
pub const WM_APP_TASKBAND_CHANGED: u32 = WM_APP + 6;

const MARK_FULLSCREEN: u32 = 60;
const SET_PROGRESS_VALUE: u32 = 64;
const SET_PROGRESS_STATE: u32 = 65;
const SET_OVERLAY_ICON: u32 = 79;
const SET_OVERLAY_DESCRIPTION: u32 = 85;

/// ITaskbarList3 progress: the state (TBPFLAG: 1 indeterminate, 2 normal, 4 error,
/// 8 paused) and the value, which arrives scaled to 0..=65535 (37/100 came as 24247).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Progress {
    pub state: u32,
    pub value: i64,
}

struct Band {
    hwnd: HWND,
    notify: HWND,
    /// Our own copies of the apps' overlay icons, per window.
    overlays: HashMap<isize, HICON>,
    progress: HashMap<isize, Progress>,
    logged: HashSet<u32>,
}

thread_local! {
    static BAND: RefCell<Option<Band>> = const { RefCell::new(None) };
}

pub fn start(notify: HWND) -> Option<HWND> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            // Explorer's taskband class, in case a caller checks it.
            lpszClassName: w!("MSTaskSwWClass"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("MSTaskSwWClass"), None, WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None).ok()?;
        BAND.with(|b| {
            *b.borrow_mut() = Some(Band { hwnd, notify, overlays: HashMap::new(), progress: HashMap::new(), logged: HashSet::new() })
        });
        log!("taskband: our taskband window is {:x}", hwnd.0 as usize);
        Some(hwnd)
    }
}

pub fn stop() {
    let band = BAND.with(|b| b.borrow_mut().take());
    if let Some(b) = band {
        unsafe {
            for (_, h) in b.overlays {
                let _ = DestroyIcon(h);
            }
            let _ = DestroyWindow(b.hwnd);
        }
    }
}

/// The overlay badge an app set on one of its windows.
pub fn overlay(win: HWND) -> Option<HICON> {
    BAND.with(|b| b.try_borrow().ok()?.as_ref()?.overlays.get(&(win.0 as isize)).copied())
}

#[allow(dead_code)] // the dock draws progress next; the messages are recorded already
pub fn progress(win: HWND) -> Option<Progress> {
    BAND.with(|b| b.try_borrow().ok()?.as_ref()?.progress.get(&(win.0 as isize)).copied())
}

/// Forgets windows that no longer exist.
pub fn prune_dead() {
    let alive = |k: &isize| unsafe { IsWindow(Some(HWND(*k as _))).as_bool() };
    BAND.with(|b| {
        let Ok(mut b) = b.try_borrow_mut() else { return };
        let Some(b) = b.as_mut() else { return };
        b.overlays.retain(|k, h| {
            let keep = alive(k);
            if !keep {
                unsafe {
                    let _ = DestroyIcon(*h);
                }
            }
            keep
        });
        b.progress.retain(|k, _| alive(k));
    });
}

/// Takes in one ITaskbarList message. Returns whether the dock should redraw.
fn record(b: &mut Band, n: u32, wp: WPARAM, lp: LPARAM) -> bool {
    match n {
        SET_OVERLAY_ICON => {
            let win = wp.0 as isize;
            let icon = HICON(lp.0 as _);
            // The caller may free its icon right after the call: keep a copy.
            let copy = if icon.is_invalid() { None } else { unsafe { CopyIcon(icon).ok() } };
            let old = match copy {
                Some(c) => b.overlays.insert(win, c),
                None => b.overlays.remove(&win),
            };
            if let Some(o) = old {
                unsafe {
                    let _ = DestroyIcon(o);
                }
            }
            log!("taskband: overlay {} on {win:x}", if copy.is_some() { "set" } else { "cleared" });
            true
        }
        SET_PROGRESS_STATE => {
            let win = wp.0 as isize;
            let state = lp.0 as u32;
            if state == 0 {
                b.progress.remove(&win);
            } else {
                let p = b.progress.entry(win).or_insert(Progress { state, value: 0 });
                p.state = state;
            }
            log!("taskband: progress state {state} on {win:x}");
            true
        }
        SET_PROGRESS_VALUE => {
            let win = wp.0 as isize;
            let p = b.progress.entry(win).or_insert(Progress { state: 2, value: 0 });
            p.value = lp.0 as i64;
            true
        }
        SET_OVERLAY_DESCRIPTION | MARK_FULLSCREEN => false,
        _ => {
            if b.logged.insert(n) {
                log!("taskband: WM_USER+{n} wp={:x} lp={:x} (not handled, forwarded)", wp.0, lp.0);
            }
            false
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if (WM_USER..WM_USER + 0x200).contains(&msg) {
        let notify = BAND.with(|b| {
            let Ok(mut b) = b.try_borrow_mut() else { return None };
            let b = b.as_mut()?;
            record(b, msg - WM_USER, wp, lp).then_some(b.notify)
        });
        // Explorer's taskband gets everything too. A posted overlay goes on with our copy
        // of the icon (the caller's may be gone by the time explorer reads it).
        let target = crate::tray::explorer_taskband();
        let mut result = 0usize;
        if !target.is_invalid() && target != hwnd {
            unsafe {
                if InSendMessage().as_bool() {
                    SendMessageTimeoutW(target, msg, wp, lp, SMTO_ABORTIFHUNG, 1000, Some(&mut result));
                } else {
                    let lp2 = if msg - WM_USER == SET_OVERLAY_ICON { overlay(HWND(wp.0 as _)).map(|h| LPARAM(h.0 as isize)).unwrap_or(lp) } else { lp };
                    let _ = PostMessageW(Some(target), msg, wp, lp2);
                }
            }
        }
        if let Some(n) = notify {
            if !n.is_invalid() {
                unsafe {
                    let _ = PostMessageW(Some(n), WM_APP_TASKBAND_CHANGED, WPARAM(0), LPARAM(0));
                }
            }
        }
        return LRESULT(result as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
