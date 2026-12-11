//! Getting rid of the Windows taskbar while explorer.exe keeps running (we still want its
//! Start menu, Quick Settings, notification center, toasts and File Explorer).
//!
//! 1. Switch the taskbar to auto-hide (ABM_SETSTATE) so it stops reserving the work area.
//!    This is a persisted user setting, so the original value is written to
//!    `state/taskbar-state.txt` first and put back on exit, on Ctrl+C, on a panic, or by
//!    running `rust-dock --restore` after a hard kill.
//! 2. SW_HIDE every Shell_TrayWnd / Shell_SecondaryTrayWnd (one per monitor).
//! 3. Clip them to an empty window region, so even a frame where explorer re-shows the bar
//!    (Win key, flashing button, edge hover) draws nothing and takes no clicks.
//! 4. A WinEvent hook (in dock.rs) catches EVENT_OBJECT_SHOW on those windows and hides them
//!    again, and the "TaskbarCreated" broadcast re-runs all of this when explorer restarts.

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{CreateRectRgn, SetWindowRgn};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABM_SETSTATE, ABS_ALWAYSONTOP, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, w};

use std::sync::Mutex;

use crate::log;
use crate::util::{class_name, state_dir, window_pid};

/// Present only while the dock is hiding the taskbar (so `--restore` knows to act).
fn state_file() -> std::path::PathBuf {
    state_dir().join("taskbar-state.txt")
}

/// The user's own auto-hide setting, recorded once on the very first run and never
/// overwritten: reading it again later can pick up our own change (explorer applies and
/// reports ABM_SETSTATE lazily), which once made a run "remember" auto-hide as original.
fn original_file() -> std::path::PathBuf {
    state_dir().join("taskbar-original.txt")
}

fn original_state() -> u32 {
    if let Some(s) = std::fs::read_to_string(original_file()).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
        return s;
    }
    let s = get_state();
    let _ = std::fs::write(original_file(), s.to_string());
    log!("taskbar: recorded the original auto-hide state ({s}) for good");
    s
}

pub fn is_taskbar_class(class: &str) -> bool {
    class == "Shell_TrayWnd" || class == "Shell_SecondaryTrayWnd"
}

/// Every taskbar window we have hidden, so restore never depends on finding them again.
static HIDDEN: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Explorer's taskbar windows (ours, the fake Shell_TrayWnd, is excluded by process id).
/// Looked up by class with FindWindowEx, plus EnumWindows as a cross-check.
pub fn explorer_taskbars() -> Vec<HWND> {
    let mut v: Vec<HWND> = Vec::new();
    let own = std::process::id();
    for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        let mut after: Option<HWND> = None;
        while let Ok(h) = unsafe { FindWindowExW(None, after, class, None) } {
            if h.is_invalid() {
                break;
            }
            if window_pid(h) != own && !v.contains(&h) {
                v.push(h);
            }
            after = Some(h);
        }
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let v = unsafe { &mut *(lp.0 as *mut Vec<HWND>) };
        if is_taskbar_class(&class_name(hwnd)) && window_pid(hwnd) != std::process::id() && !v.contains(&hwnd) {
            v.push(hwnd);
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

pub fn explorer_primary_taskbar() -> Option<HWND> {
    explorer_taskbars().into_iter().find(|h| class_name(*h) == "Shell_TrayWnd")
}

fn get_state() -> u32 {
    let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, ..Default::default() };
    if let Some(h) = explorer_primary_taskbar() {
        abd.hWnd = h;
    }
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) as u32 }
}

fn set_state(state: u32) {
    let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, ..Default::default() };
    if let Some(h) = explorer_primary_taskbar() {
        abd.hWnd = h;
    }
    abd.lParam = LPARAM(state as isize);
    unsafe { SHAppBarMessage(ABM_SETSTATE, &mut abd) };
}

/// Hides one explorer taskbar window. Called for every taskbar at startup and from the
/// WinEvent hook whenever explorer shows one again.
pub fn hide_window(hwnd: HWND) {
    if let Ok(mut v) = HIDDEN.lock() {
        if !v.contains(&(hwnd.0 as isize)) {
            v.push(hwnd.0 as isize);
        }
    }
    unsafe {
        let rgn = CreateRectRgn(0, 0, 0, 0);
        // The system owns the region after this call; no DeleteObject.
        SetWindowRgn(hwnd, Some(rgn), false);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

pub struct TaskbarHider {
    pub active: bool,
}

impl TaskbarHider {
    pub fn hide() -> Self {
        let orig = original_state();
        let _ = std::fs::write(state_file(), orig.to_string());
        set_state(ABS_AUTOHIDE | (orig & ABS_ALWAYSONTOP));
        let bars = explorer_taskbars();
        for &h in &bars {
            hide_window(h);
        }
        log!("taskbar: hid {} taskbar window(s), original state={orig}", bars.len());
        TaskbarHider { active: true }
    }

    /// After an explorer restart the new taskbar is visible and the setting is already
    /// auto-hide; only the windows need hiding.
    pub fn rehide(&self) {
        if self.active {
            set_state(ABS_AUTOHIDE | (get_state() & ABS_ALWAYSONTOP));
            for h in explorer_taskbars() {
                hide_window(h);
            }
        }
    }

    pub fn restore(&mut self) {
        if self.active {
            restore_from_state_file();
            self.active = false;
        }
    }
}

/// Puts the taskbar back: removes the empty region, shows the windows and restores the
/// auto-hide setting saved at startup. Also what `rust-dock --restore` runs.
pub fn restore_from_state_file() {
    let mut bars = explorer_taskbars();
    let remembered: Vec<isize> = HIDDEN.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
    let found = bars.len();
    for h in remembered {
        let h = HWND(h as _);
        if unsafe { IsWindow(Some(h)).as_bool() } && !bars.contains(&h) {
            bars.push(h);
        }
    }
    log!("taskbar: restoring {} window(s) ({found} found by class, rest remembered)", bars.len());
    for &h in &bars {
        unsafe {
            SetWindowRgn(h, None, true);
            let _ = ShowWindow(h, SW_SHOWNA);
        }
    }
    let orig = original_state();
    // Explorer applies ABM_SETSTATE asynchronously; read it back and insist.
    let mut now = u32::MAX;
    for attempt in 0..5 {
        set_state(orig);
        std::thread::sleep(std::time::Duration::from_millis(150 * (attempt + 1)));
        now = get_state();
        if now & ABS_AUTOHIDE == orig & ABS_AUTOHIDE {
            break;
        }
        log!("taskbar: auto-hide state is {now} after restore attempt {}, retrying", attempt + 1);
    }
    let _ = std::fs::remove_file(state_file());
    log!("taskbar: restored {} window(s); auto-hide state {now} (original {orig})", bars.len());
    // Let explorer recompute its layout (the region removal alone does not always repaint).
    for &h in &bars {
        unsafe {
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
    }
}
