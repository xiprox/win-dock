//! The taskbar's button window. ITaskbarList / ITaskbarList3 calls (overlay badges,
//! progress, fullscreen marks, tabs, thumbnail buttons...) are sent to the window named by
//! the "TaskbandHWND" property on the first Shell_TrayWnd, as WM_USER + n messages. Our
//! Shell_TrayWnd names this window instead of explorer's (hidden) one: the dock keeps what
//! it shows (badges, progress), and every message goes on to explorer's taskband, so
//! explorer stays in the know (it tells appbars about fullscreen windows, for one).
//!
//! The message numbers come from ManagedShell (RetroBar's shell library), which handles
//! the same calls; messages we don't know yet are logged once each, to learn the rest.
//!
//! Apps that started before the dock found explorer's taskband instead, and keep sending
//! there while it exists. For those, a small DLL (hook/lib.rs) hooks the thread of explorer's
//! taskband and passes the same messages on to this window, as RELAY_BASE + n.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, s, w};

use crate::log;

/// Posted to the dock when a badge or a progress bar changed.
pub const WM_APP_TASKBAND_CHANGED: u32 = WM_APP + 6;

const MARK_FULLSCREEN: u32 = 60;
const SET_PROGRESS_VALUE: u32 = 64;
const SET_PROGRESS_STATE: u32 = 65;
const THUMBBAR_ADD: u32 = 76;
const THUMBBAR_UPDATE: u32 = 77;
const SET_OVERLAY_ICON: u32 = 79;
const SET_OVERLAY_DESCRIPTION: u32 = 85;

// THUMBBUTTON's dwMask bits.
const THB_ICON: u32 = 0x2;
const THB_TOOLTIP: u32 = 0x4;
const THB_FLAGS: u32 = 0x8;

/// A button an app put under its window's thumbnail (ITaskbarList3::ThumbBarAddButtons).
/// `flags` are THUMBBUTTONFLAGS: 1 disabled, 2 dismiss the preview on click, 4 no
/// background, 8 hidden, 0x10 not interactive.
pub struct ThumbButton {
    pub id: u32,
    /// Our own copy.
    pub icon: Option<HICON>,
    pub tip: String,
    pub flags: u32,
}

/// The buttons of a ThumbBarAddButtons / ThumbBarUpdateButtons call, with the mask each
/// came with. They arrive as shared memory made for our process (handle in lParam): a count,
/// then one THUMBBUTTON per button with 32-bit handles (540 bytes: mask, id, image index,
/// icon, a 260-character tip, flags). Measured 2026-12-12. Image-list pictures (THB_BITMAP)
/// aren't read: the image list itself doesn't come with them.
fn read_thumb_buttons(lp: LPARAM) -> Option<(Vec<(u32, ThumbButton)>, Vec<u8>)> {
    use windows::Win32::UI::Shell::{SHFreeShared, SHLockShared, SHUnlockShared};
    const SIZE: usize = 540;
    unsafe {
        let pid = windows::Win32::System::Threading::GetCurrentProcessId();
        let handle = HANDLE(lp.0 as _);
        let p = SHLockShared(handle, pid) as *const u8;
        if p.is_null() {
            return None;
        }
        let u32_at = |off: usize| std::ptr::read_unaligned(p.add(off) as *const u32);
        let count = (u32_at(0) as usize).min(7);
        // The raw block, for explorer's own copy.
        let raw = std::slice::from_raw_parts(p, 4 + count * SIZE).to_vec();
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let base = 4 + i * SIZE;
            let mask = u32_at(base);
            let icon = HICON(u32_at(base + 12) as i32 as isize as _);
            let tip: Vec<u16> = (0..260).map(|k| std::ptr::read_unaligned(p.add(base + 16 + k * 2) as *const u16)).take_while(|&c| c != 0).collect();
            let copy = if mask & THB_ICON != 0 && !icon.is_invalid() { CopyIcon(icon).ok() } else { None };
            out.push((mask, ThumbButton { id: u32_at(base + 4), icon: copy, tip: String::from_utf16_lossy(&tip), flags: u32_at(base + 536) }));
        }
        let _ = SHUnlockShared(p as _);
        let _ = SHFreeShared(handle, pid);
        Some((out, raw))
    }
}

/// The same block as shared memory for explorer's process, so explorer's taskband can read
/// what we pass on (the caller's block was made for us).
fn share_with_explorer(raw: &[u8], explorer_band: HWND) -> Option<LPARAM> {
    let pid = crate::util::window_pid(explorer_band);
    if pid == 0 {
        return None;
    }
    let h = unsafe { windows::Win32::UI::Shell::SHAllocShared(Some(raw.as_ptr() as _), raw.len() as u32, pid) };
    (!h.is_invalid()).then(|| LPARAM(h.0 as isize))
}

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
    /// The last lParam of each message we show, per (message, window): what we pass on to
    /// explorer comes back through the hook, and is dropped here.
    sources: HashMap<(u32, isize), isize>,
    /// Thumbnail toolbar buttons, per window.
    thumbs: HashMap<isize, Vec<ThumbButton>>,
    /// The thumbnail-button block just read, to pass on to explorer in a copy of its own.
    pending_share: Option<Vec<u8>>,
    logged: HashSet<u32>,
}

thread_local! {
    static BAND: RefCell<Option<Band>> = const { RefCell::new(None) };
    static HOOK: RefCell<Option<ExplorerHook>> = const { RefCell::new(None) };
    static HOOK_MODULE: RefCell<Option<HMODULE>> = const { RefCell::new(None) };
}

// ---- Apps that found explorer's taskband -------------------------------------------------
//
// ITaskbarList::HrInit looks the taskband up once and keeps it while that window lives, and
// explorer's (hidden) taskband lives as long as explorer. So an app started before the dock
// (Discord at sign-in, say) sends its badges there for good, and so does anything started
// while the dock wasn't running. hook/lib.rs, built into win_dock_hook.dll by build.rs, runs
// in that thread of explorer and sends those messages on to the window named by explorer's
// taskband's "WinDockSink" property: ours.

static HOOK_DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/win_dock_hook.dll"));

/// WM_USER + n relayed from explorer's taskband arrives as RELAY_BASE + n (hook/lib.rs).
const RELAY_BASE: u32 = WM_APP + 0x1000;

struct ExplorerHook {
    /// Explorer's taskband, carrying our "WinDockSink" property.
    band: HWND,
    /// Explorer's Shell_TrayWnd (same thread), carrying "WinDockTraySink": notify calls that
    /// reach it while explorer holds the tray come to ours too.
    tray: HWND,
    hooks: Vec<HHOOK>,
}

/// The hook DLL, written next to the dock's other state and loaded. The file name carries a
/// hash of its bytes: explorer keeps a DLL it loaded until it next runs a hook, so a rebuilt
/// one can't overwrite it.
fn hook_module() -> Option<HMODULE> {
    use std::os::windows::ffi::OsStrExt;
    HOOK_MODULE.with(|m| {
        if let Some(h) = *m.borrow() {
            return Some(h);
        }
        let hash = HOOK_DLL.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
        let dir = crate::util::state_dir().join("hook");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("win-dock-hook-{hash:016x}.dll"));
        if std::fs::metadata(&path).map(|md| md.len()).ok() != Some(HOOK_DLL.len() as u64) {
            let tmp = path.with_extension("tmp");
            if let Err(e) = std::fs::write(&tmp, HOOK_DLL).and_then(|_| std::fs::rename(&tmp, &path)) {
                log!("taskband: couldn't write the explorer hook: {e}");
                return None;
            }
        }
        // Older builds' copies, unless explorer still has one loaded.
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.path() != path {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        match unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) } {
            Ok(h) => {
                *m.borrow_mut() = Some(h);
                Some(h)
            }
            Err(e) => {
                log!("taskband: couldn't load the explorer hook: {e}");
                None
            }
        }
    })
}

/// Hooks the thread of explorer's taskband, or again after explorer restarted. Does nothing
/// while the hook is in place.
pub fn hook_explorer() {
    let Some(sink) = BAND.with(|b| b.try_borrow().ok()?.as_ref().map(|b| b.hwnd)) else { return };
    let band = crate::tray::explorer_taskband();
    let current = HOOK.with(|h| h.borrow().as_ref().map(|h| h.band));
    if current == Some(band) && !band.is_invalid() {
        return;
    }
    unhook_explorer();
    if band.is_invalid() {
        return;
    }
    unsafe {
        let tid = GetWindowThreadProcessId(band, None);
        if tid == 0 {
            return;
        }
        let Some(module) = hook_module() else { return };
        type HookFn = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;
        let mut hooks = Vec::new();
        for (id, name) in [(WH_CALLWNDPROC, s!("call_wnd_proc")), (WH_GETMESSAGE, s!("get_msg_proc"))] {
            let Some(f) = GetProcAddress(module, name) else {
                log!("taskband: the explorer hook has no {}", name.display());
                continue;
            };
            let f: HookFn = std::mem::transmute(f);
            match SetWindowsHookExW(id, Some(f), Some(module.into()), tid) {
                Ok(h) => hooks.push(h),
                Err(e) => log!("taskband: couldn't hook explorer's taskband ({}): {e}", name.display()),
            }
        }
        if hooks.is_empty() {
            return;
        }
        let _ = SetPropW(band, w!("WinDockSink"), Some(HANDLE(sink.0)));
        // The windows explorer may lift above Task View (set_band).
        let (bar, labels) = crate::dock::windows();
        let _ = SetPropW(band, w!("WinDockBar"), Some(HANDLE(bar.0)));
        let _ = SetPropW(band, w!("WinDockLabels"), Some(HANDLE(labels.0)));
        let explorer_tray = crate::tray::explorer_tray();
        let mut tray = HWND::default();
        if let Some(ours) = crate::tray::our_hwnd() {
            if !explorer_tray.is_invalid() && GetWindowThreadProcessId(explorer_tray, None) == tid {
                let _ = SetPropW(explorer_tray, w!("WinDockTraySink"), Some(HANDLE(ours.0)));
                tray = explorer_tray;
            }
        }
        log!(
            "taskband: hooked explorer's taskband {:x} (thread {tid}) for apps that found it{}",
            band.0 as usize,
            if tray.is_invalid() { "" } else { ", and its tray" }
        );
        HOOK.with(|h| *h.borrow_mut() = Some(ExplorerHook { band, tray, hooks }));
    }
}

// Not in user32.lib (undocumented): imported from the DLL by name.
#[link(name = "user32", kind = "raw-dylib")]
unsafe extern "system" {
    /// The z-order band a window is in (1: the desktop's, every ordinary window's).
    fn GetWindowBand(hwnd: HWND, band: *mut u32) -> windows::core::BOOL;
}

/// The z-order band a window is in.
pub fn window_band(hwnd: HWND) -> Option<u32> {
    let mut band = 0u32;
    unsafe { GetWindowBand(hwnd, &mut band) }.as_bool().then_some(band)
}

/// Asks explorer, through the hook, to move one of the dock's windows into a z-order band
/// (Task View's, to show above it, or back to the desktop's). Returns the band it's in
/// afterwards.
pub fn set_band(win: HWND, band: u32) -> Option<u32> {
    let target = HOOK.with(|h| h.borrow().as_ref().map(|h| h.band))?;
    unsafe {
        let msg = RegisterWindowMessageW(w!("WinDockSetBand"));
        let mut result = 0usize;
        SendMessageTimeoutW(target, msg, WPARAM(win.0 as usize), LPARAM(band as isize), SMTO_ABORTIFHUNG, 500, Some(&mut result));
    }
    window_band(win)
}

fn unhook_explorer() {
    let Some(h) = HOOK.with(|h| h.borrow_mut().take()) else { return };
    unsafe {
        for hook in h.hooks {
            let _ = UnhookWindowsHookEx(hook);
        }
        if IsWindow(Some(h.band)).as_bool() {
            let _ = RemovePropW(h.band, w!("WinDockSink"));
            let _ = RemovePropW(h.band, w!("WinDockBar"));
            let _ = RemovePropW(h.band, w!("WinDockLabels"));
        }
        if !h.tray.is_invalid() && IsWindow(Some(h.tray)).as_bool() {
            let _ = RemovePropW(h.tray, w!("WinDockTraySink"));
        }
    }
}

// ---- Badges kept across dock restarts ----------------------------------------------------
//
// An app sets its overlay once, when its state changes, and doesn't repeat it: one set before
// the dock (re)started went to explorer, and "TaskbarButtonCreated" doesn't make Discord send it
// again (measured 2026-12-12). So the dock keeps each badge's pixels in
// <state>\overlays\<hwnd>.bin ([pid][width][height][BGRA rows], u32s little-endian) and takes
// them back on start for windows that still exist in the same process.

fn overlay_dir() -> std::path::PathBuf {
    let d = crate::util::state_dir().join("overlays");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn overlay_file(win: isize) -> std::path::PathBuf {
    overlay_dir().join(format!("{win:x}.bin"))
}

/// An icon's colour bitmap as top-down 32-bit BGRA rows.
fn icon_pixels(icon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(icon, &mut info).ok()?;
        let free = |info: &ICONINFO| {
            let _ = DeleteObject(info.hbmColor.into());
            let _ = DeleteObject(info.hbmMask.into());
        };
        let mut bm = BITMAP::default();
        if info.hbmColor.is_invalid() || GetObjectW(info.hbmColor.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _)) == 0 {
            free(&info);
            return None;
        }
        let (w, h) = (bm.bmWidth.max(1) as u32, bm.bmHeight.max(1) as u32);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = GetDC(None);
        let rows = GetDIBits(dc, info.hbmColor, 0, h, Some(px.as_mut_ptr() as _), &mut bmi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        free(&info);
        (rows > 0).then_some((w, h, px))
    }
}

/// The reverse of `icon_pixels`.
fn pixels_icon(w: u32, h: u32, px: &[u8]) -> Option<HICON> {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len().min((w * h * 4) as usize));
        let mask = CreateBitmap(w as i32, h as i32, 1, 1, None);
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

fn save_overlay(win: isize, icon: HICON) {
    let Some((w, h, px)) = icon_pixels(icon) else { return };
    let pid = crate::util::window_pid(HWND(win as _));
    let mut data = Vec::with_capacity(12 + px.len());
    for v in [pid, w, h] {
        data.extend_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(&px);
    let _ = std::fs::write(overlay_file(win), data);
}

fn forget_overlay(win: isize) {
    let _ = std::fs::remove_file(overlay_file(win));
}

/// The badges saved by an earlier run, for windows still open in the same process.
fn load_overlays() -> HashMap<isize, HICON> {
    let mut out = HashMap::new();
    let Ok(dir) = std::fs::read_dir(overlay_dir()) else { return out };
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(win) = path.file_stem().and_then(|s| s.to_str()).and_then(|s| isize::from_str_radix(s, 16).ok()) else { continue };
        let restored = std::fs::read(&path).ok().and_then(|d| {
            let u = |i: usize| -> Option<u32> { Some(u32::from_le_bytes(d.get(i * 4..i * 4 + 4)?.try_into().ok()?)) };
            let (pid, w, h) = (u(0)?, u(1)?, u(2)?);
            let alive = unsafe { IsWindow(Some(HWND(win as _))).as_bool() } && crate::util::window_pid(HWND(win as _)) == pid;
            if !alive || d.len() < 12 + (w * h * 4) as usize {
                return None;
            }
            pixels_icon(w, h, &d[12..])
        });
        match restored {
            Some(icon) => {
                out.insert(win, icon);
            }
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    if !out.is_empty() {
        log!("taskband: took back {} badge(s) from the last run", out.len());
    }
    out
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
        // Relayed from explorer (an elevated dock would drop them otherwise).
        for n in [SET_PROGRESS_VALUE, SET_PROGRESS_STATE, SET_OVERLAY_ICON] {
            let _ = ChangeWindowMessageFilterEx(hwnd, RELAY_BASE + n, MSGFLT_ALLOW, None);
        }
        let overlays = load_overlays();
        BAND.with(|b| *b.borrow_mut() = Some(Band { hwnd, notify, overlays, progress: HashMap::new(), sources: HashMap::new(), thumbs: HashMap::new(), pending_share: None, logged: HashSet::new() }));
        log!("taskband: our taskband window is {:x}", hwnd.0 as usize);
        Some(hwnd)
    }
}

pub fn stop() {
    unhook_explorer();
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
                forget_overlay(*k);
                unsafe {
                    let _ = DestroyIcon(*h);
                }
            }
            keep
        });
        b.progress.retain(|k, _| alive(k));
        b.sources.retain(|(_, k), _| alive(k));
        b.thumbs.retain(|k, list| {
            let keep = alive(k);
            if !keep {
                for x in list.drain(..) {
                    if let Some(i) = x.icon {
                        unsafe {
                            let _ = DestroyIcon(i);
                        }
                    }
                }
            }
            keep
        });
    });
}

/// The thumbnail toolbar buttons shown for a window (hidden ones left out): (id, icon,
/// tip, flags), the icon still ours.
pub fn thumb_buttons(win: HWND) -> Vec<(u32, Option<isize>, String, u32)> {
    BAND.with(|b| {
        let Ok(b) = b.try_borrow() else { return Vec::new() };
        let Some(b) = b.as_ref() else { return Vec::new() };
        b.thumbs
            .get(&(win.0 as isize))
            .map(|l| l.iter().filter(|x| x.flags & 0x8 == 0).map(|x| (x.id, x.icon.map(|i| i.0 as isize), x.tip.clone(), x.flags)).collect())
            .unwrap_or_default()
    })
}

/// Takes in one ITaskbarList message, sent to us or (`relayed`) to explorer's taskband.
/// Returns whether the dock should redraw.
fn record(b: &mut Band, n: u32, wp: WPARAM, lp: LPARAM, relayed: bool) -> bool {
    if matches!(n, SET_OVERLAY_ICON | SET_PROGRESS_STATE | SET_PROGRESS_VALUE) {
        let key = (n, wp.0 as isize);
        if relayed {
            // What we pass on to explorer comes back through the hook: the same value, or
            // for a posted overlay our own copy of the icon.
            let our_copy = n == SET_OVERLAY_ICON && b.overlays.get(&key.1).is_some_and(|h| h.0 as isize == lp.0);
            if our_copy || b.sources.get(&key) == Some(&lp.0) {
                return false;
            }
        }
        b.sources.insert(key, lp.0);
    }
    let via = if relayed { " (via explorer)" } else { "" };
    match n {
        SET_OVERLAY_ICON => {
            let win = wp.0 as isize;
            let icon = HICON(lp.0 as _);
            // The caller may free its icon right after the call: keep a copy.
            let copy = if icon.is_invalid() { None } else { unsafe { CopyIcon(icon).ok() } };
            let old = match copy {
                Some(c) => {
                    save_overlay(win, c);
                    b.overlays.insert(win, c)
                }
                None => {
                    forget_overlay(win);
                    b.overlays.remove(&win)
                }
            };
            if let Some(o) = old {
                unsafe {
                    let _ = DestroyIcon(o);
                }
            }
            log!("taskband: overlay {} on {win:x}{via}", if copy.is_some() { "set" } else { "cleared" });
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
            log!("taskband: progress state {state} on {win:x}{via}");
            true
        }
        SET_PROGRESS_VALUE => {
            let win = wp.0 as isize;
            let p = b.progress.entry(win).or_insert(Progress { state: 2, value: 0 });
            p.value = lp.0 as i64;
            true
        }
        SET_OVERLAY_DESCRIPTION | MARK_FULLSCREEN => false,
        THUMBBAR_ADD | THUMBBAR_UPDATE if !relayed => {
            let win = wp.0 as isize;
            let Some((got, raw)) = read_thumb_buttons(lp) else { return false };
            b.pending_share = Some(raw);
            let list = b.thumbs.entry(win).or_default();
            if n == THUMBBAR_ADD {
                for old in list.drain(..) {
                    if let Some(i) = old.icon {
                        unsafe {
                            let _ = DestroyIcon(i);
                        }
                    }
                }
            }
            for (mask, mut button) in got {
                match list.iter_mut().find(|x| x.id == button.id) {
                    Some(have) if n == THUMBBAR_UPDATE => {
                        if mask & THB_ICON != 0 {
                            if let Some(i) = have.icon.take() {
                                unsafe {
                                    let _ = DestroyIcon(i);
                                }
                            }
                            have.icon = button.icon.take();
                        }
                        if mask & THB_TOOLTIP != 0 {
                            have.tip = std::mem::take(&mut button.tip);
                        }
                        if mask & THB_FLAGS != 0 {
                            have.flags = button.flags;
                        }
                    }
                    _ => list.push(button),
                }
            }
            log!("taskband: thumbnail buttons on {win:x}: {}", list.iter().map(|x| format!("{} '{}' {:x}", x.id, x.tip, x.flags)).collect::<Vec<_>>().join(", "));
            true
        }
        _ => {
            if b.logged.insert(n) {
                log!("taskband: WM_USER+{n} wp={:x} lp={:x} (not handled, forwarded)", wp.0, lp.0);
            }
            false
        }
    }
}

fn changed(notify: Option<HWND>) {
    if let Some(n) = notify {
        if !n.is_invalid() {
            unsafe {
                let _ = PostMessageW(Some(n), WM_APP_TASKBAND_CHANGED, WPARAM(0), LPARAM(0));
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if (RELAY_BASE..RELAY_BASE + 0x200).contains(&msg) {
        // From explorer's taskband, through the hook: shown, not passed on (explorer has it).
        changed(BAND.with(|b| {
            let Ok(mut b) = b.try_borrow_mut() else { return None };
            let b = b.as_mut()?;
            record(b, msg - RELAY_BASE, wp, lp, true).then_some(b.notify)
        }));
        return LRESULT(0);
    }
    if (WM_USER..WM_USER + 0x200).contains(&msg) {
        let (notify, share) = BAND.with(|b| {
            let Ok(mut b) = b.try_borrow_mut() else { return (None, None) };
            let Some(b) = b.as_mut() else { return (None, None) };
            let redraw = record(b, msg - WM_USER, wp, lp, false);
            (redraw.then_some(b.notify), b.pending_share.take())
        });
        // Explorer's taskband gets everything too. A posted overlay goes on with our copy
        // of the icon (the caller's may be gone by the time explorer reads it); thumbnail
        // buttons in a shared block of explorer's own.
        let target = crate::tray::explorer_taskband();
        let mut result = 0usize;
        if !target.is_invalid() && target != hwnd {
            let lp = match share {
                Some(raw) => match share_with_explorer(&raw, target) {
                    Some(l) => l,
                    None => return LRESULT(1),
                },
                None => lp,
            };
            unsafe {
                if InSendMessage().as_bool() {
                    SendMessageTimeoutW(target, msg, wp, lp, SMTO_ABORTIFHUNG, 1000, Some(&mut result));
                } else {
                    let lp2 = if msg - WM_USER == SET_OVERLAY_ICON { overlay(HWND(wp.0 as _)).map(|h| LPARAM(h.0 as isize)).unwrap_or(lp) } else { lp };
                    let _ = PostMessageW(Some(target), msg, wp, lp2);
                }
            }
        }
        changed(notify);
        return LRESULT(result as isize);
    }
    // ITaskbarList::AddTab and DeleteTab send the taskband "SHELLHOOK" with
    // HSHELL_WINDOWCREATED / HSHELL_WINDOWDESTROYED (measured): DeleteTab marks the window
    // "ITaskList_Deleted" itself (winlist.rs skips those) and AddTab clears it, so the dock
    // only needs to look at its windows again. Explorer's taskband hears of it too.
    static SHELLHOOK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let mut shellhook = SHELLHOOK.load(std::sync::atomic::Ordering::Relaxed);
    if shellhook == 0 {
        shellhook = unsafe { RegisterWindowMessageW(w!("SHELLHOOK")) };
        SHELLHOOK.store(shellhook, std::sync::atomic::Ordering::Relaxed);
    }
    if msg == shellhook && msg != 0 {
        let notify = BAND.with(|b| b.try_borrow().ok().and_then(|b| b.as_ref().map(|b| b.notify)));
        let target = crate::tray::explorer_taskband();
        unsafe {
            if let Some(n) = notify {
                let _ = PostMessageW(Some(n), msg, wp, lp);
            }
            if !target.is_invalid() && target != hwnd {
                let _ = PostMessageW(Some(target), msg, wp, lp);
            }
        }
        log!("taskband: {} on {:x}", match wp.0 { 1 => "AddTab", 2 => "DeleteTab", _ => "shell hook" }, lp.0);
        return LRESULT(0);
    }
    // Anything else aimed at the taskband (registered messages, say): logged once each.
    if msg >= 0xC000 {
        let new = BAND.with(|b| b.try_borrow_mut().ok().and_then(|mut b| b.as_mut().map(|b| b.logged.insert(msg))).unwrap_or(false));
        if new {
            let mut name = [0u16; 128];
            let n = unsafe { windows::Win32::System::DataExchange::GetClipboardFormatNameW(msg, &mut name) };
            log!("taskband: message {msg:#x} '{}' wp={:x} lp={:x}", String::from_utf16_lossy(&name[..n.max(0) as usize]), wp.0, lp.0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
