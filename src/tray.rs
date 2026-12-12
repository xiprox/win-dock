//! Our own notification area.
//!
//! `Shell_NotifyIcon` in every app does `FindWindow("Shell_TrayWnd")` and sends it a
//! WM_COPYDATA. So we register a window of that class in our process and keep it at the top
//! of the z-order (FindWindow walks top-down), and the icons come to us. Everything we
//! receive is also forwarded to explorer's real tray, which keeps explorer in sync: balloon
//! notifications still turn into toasts, and nothing is lost if the dock exits.
//!
//! At startup we broadcast "TaskbarCreated", the message explorer sends after a restart,
//! and apps re-add their icons, this time to us.
//!
//! The same window receives other traffic aimed at the taskbar:
//!  * dwData 0: SHAppBarMessage (appbars, auto-hide state, taskbar position) -> forwarded;
//!  * dwData 3: Shell_NotifyIconGetRect (apps placing their flyout next to their icon) ->
//!    answered with the icon's rectangle in the dock;
//!  * WM_COMMAND / WM_USER messages that scripts send to the taskbar -> forwarded.
//!
//! Win11's volume/network/battery "icons" are not notify icons at all (explorer draws
//! them itself), so status.rs provides those.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, w};

use crate::log;
use crate::util::{from_wide, hwnd_from_u32, makelong, process_path, window_pid};

pub const WM_APP_TRAY_CHANGED: u32 = WM_APP + 2;
const TIMER_TOPMOST: usize = 1;
const TIMER_FIRST_BROADCAST: usize = 2;
const SHELLTRAYDATA_SIGNATURE: u32 = 0x3475_3423;

/// NOTIFYICONDATAW as Shell_NotifyIcon transmits it: handles are always 32 bits wide, so
/// 32-bit and 64-bit apps send the same layout (956 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyIconData32 {
    cb_size: u32,
    hwnd: u32,
    uid: u32,
    flags: u32,
    callback_message: u32,
    hicon: u32,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    timeout_or_version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid_item: GUID,
    balloon_icon: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ShellTrayData {
    signature: u32,
    message: u32,
    nid: NotifyIconData32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum IconKey {
    Guid(u128),
    Id(isize, u32),
}

#[derive(Clone)]
pub struct TrayIcon {
    pub key: IconKey,
    pub hwnd: HWND,
    pub uid: u32,
    pub callback: u32,
    /// Our own copy (CopyIcon); the app may destroy its handle at any time.
    pub hicon: Option<HICON>,
    /// Changes whenever the icon image changes; the renderer caches bitmaps by it.
    pub serial: u64,
    pub tip: String,
    pub show_tip: bool,
    pub version: u32,
    pub hidden: bool,
    pub pid: u32,
    pub exe: Option<String>,
    /// When the icon was first added: apps that are still starting up are never sent a
    /// resync (SPAD.neXt crashed when "TaskbarCreated" arrived mid-initialisation).
    pub added: std::time::Instant,
}

struct Tray {
    hwnd: HWND,
    notify: HWND,
    explorer_tray: HWND,
    icons: Vec<TrayIcon>,
    serial: u64,
    rects: Vec<(IconKey, RECT)>,
    /// Cells of the overflow pop-up while it's open (screen coordinates).
    overflow_rects: Vec<(IconKey, RECT)>,
    /// The overflow chevron: the answer for icons that are in neither (hidden ones).
    fallback_rect: Option<RECT>,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

static LOGGED_RECT_LAYOUT: AtomicBool = AtomicBool::new(false);
static LOST_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RESYNC_DUE: AtomicBool = AtomicBool::new(false);
static TICKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static LAST_RESYNC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// After explorer held the tray for a while, ask the apps we already know (and only those
/// past their first 30 s) to re-add their icons, by sending "TaskbarCreated" to their icon
/// windows directly. A system-wide broadcast reached every app, including ones still
/// starting up, and crashed SPAD.neXt during its initialisation.
pub fn resync_known_icons() {
    let targets = established_owners();
    send_taskbar_created_to(&targets);
    log!("tray: resync sent to {} established icon owner(s)", targets.len());
}

/// Icon windows of apps whose icon has been around for at least 30 s.
pub fn established_owners() -> Vec<HWND> {
    TRAY.with(|t| {
        let Ok(t) = t.try_borrow() else { return Vec::new() };
        let Some(t) = t.as_ref() else { return Vec::new() };
        let mut v: Vec<HWND> = Vec::new();
        for i in &t.icons {
            if i.added.elapsed().as_secs() >= 30 && !v.contains(&i.hwnd) {
                v.push(i.hwnd);
            }
        }
        v
    })
}

pub fn send_taskbar_created_to(targets: &[HWND]) {
    let msg = taskbar_created_msg();
    for h in targets {
        unsafe {
            let _ = SendNotifyMessageW(*h, msg, WPARAM(0), LPARAM(0));
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1)
}

pub fn taskbar_created_msg() -> u32 {
    unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }
}

/// Explorer's real Shell_TrayWnd (FindWindowEx walk that skips our own).
fn find_explorer_tray(ours: HWND) -> HWND {
    unsafe {
        let mut after: Option<HWND> = None;
        loop {
            match FindWindowExW(None, after, w!("Shell_TrayWnd"), None) {
                Ok(h) if !h.is_invalid() => {
                    if h != ours && window_pid(h) != std::process::id() {
                        return h;
                    }
                    after = Some(h);
                }
                _ => return HWND::default(),
            }
        }
    }
}

pub fn explorer_tray() -> HWND {
    TRAY.with(|t| {
        // try_borrow: this also runs from the panic hook's taskbar restore, possibly while
        // the tray state is borrowed.
        let Ok(mut t) = t.try_borrow_mut() else { return find_explorer_tray(HWND::default()) };
        let Some(t) = t.as_mut() else { return find_explorer_tray(HWND::default()) };
        if t.explorer_tray.is_invalid() || !unsafe { IsWindow(Some(t.explorer_tray)).as_bool() } {
            t.explorer_tray = find_explorer_tray(t.hwnd);
        }
        t.explorer_tray
    })
}

/// Window properties explorer keeps on its Shell_TrayWnd, mirrored onto ours.
/// `TaskbandHWND` is the essential one: ITaskbarList::HrInit looks the taskbar up with
/// FindWindow, finds ours, reads this property to reach the task-button window, and fails
/// with E_NOTIMPL without it. WPF turns that into a fatal startup error (SPAD.neXt crashed
/// on every launch). Pointing it at explorer's real taskband sends every taskbar-button
/// call (progress, overlay badges, thumbnail buttons) straight to explorer.
/// Our taskband window (taskband.rs), named in TaskbandHWND instead of explorer's.
static OUR_TASKBAND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Makes ITaskbarList calls (badges, progress...) come to `band` from now on.
pub fn set_taskband(band: HWND) {
    OUR_TASKBAND.store(band.0 as isize, Ordering::SeqCst);
    let ours = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| t.hwnd)));
    if let Some(h) = ours {
        mirror_props(h);
    }
}

/// Explorer's own taskband window, where everything is passed on to.
pub fn explorer_taskband() -> HWND {
    let explorer = explorer_tray();
    if explorer.is_invalid() {
        return HWND::default();
    }
    unsafe { HWND(GetPropW(explorer, w!("TaskbandHWND")).0) }
}

const MIRRORED_PROPS: [windows::core::PCWSTR; 7] = [
    w!("TaskbarMonitor"),
    w!("TaskbarDPI_AllTaskbars"),
    w!("TaskbarDPI_Deskband"),
    w!("TaskbarDPI_NotificationArea"),
    w!("AllowConsentToStealFocus"),
    w!("IsAutoHideEnabled"),
    w!("TaskbarVisible"),
];

fn mirror_props(ours: HWND) {
    let explorer = find_explorer_tray(ours);
    if explorer.is_invalid() {
        return;
    }
    for name in MIRRORED_PROPS {
        unsafe {
            let v = GetPropW(explorer, name);
            if v.is_invalid() {
                let _ = RemovePropW(ours, name);
            } else if GetPropW(ours, name) != v {
                let _ = SetPropW(ours, name, Some(v));
            }
        }
    }
    // The taskband: ours if the dock runs one, else explorer's (ITaskbarList::HrInit fails
    // without one: SPAD.neXt crashed on that).
    let band = match OUR_TASKBAND.load(Ordering::SeqCst) {
        0 => unsafe { GetPropW(explorer, w!("TaskbandHWND")) },
        h => HANDLE(h as _),
    };
    unsafe {
        if band.is_invalid() {
            let _ = RemovePropW(ours, w!("TaskbandHWND"));
        } else if GetPropW(ours, w!("TaskbandHWND")) != band {
            let _ = SetPropW(ours, w!("TaskbandHWND"), Some(band));
        }
    }
}

fn remove_props(ours: HWND) {
    for name in MIRRORED_PROPS.iter().chain(std::iter::once(&w!("TaskbandHWND"))) {
        unsafe {
            let _ = RemovePropW(ours, *name);
        }
    }
}

/// ITaskbarList::HrInit as any app would call it, with our window first in line.
pub fn taskbarlist_check() -> windows::core::Result<()> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    unsafe {
        let list: ITaskbarList = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        list.HrInit()
    }
}

/// `--selftest-tray`: our Shell_TrayWnd and its mirrored properties, no dock window and
/// no broadcast; reports whether apps can still initialise ITaskbarList.
pub fn selftest() {
    println!("ITaskbarList::HrInit before: {:?}", taskbarlist_check());
    let Some(hwnd) = start(HWND::default(), RECT::default(), false) else {
        println!("could not create the tray window");
        return;
    };
    let first = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }.unwrap_or_default();
    println!("FindWindow(Shell_TrayWnd) finds ours: {}", first == hwnd);
    println!("ITaskbarList::HrInit with ours first: {:?}", taskbarlist_check());
    stop();
    println!("ITaskbarList::HrInit after: {:?}", taskbarlist_check());
}

pub fn start(notify: HWND, host_rect: RECT, broadcast: bool) -> Option<HWND> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: w!("Shell_TrayWnd"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("Shell_TrayWnd"),
            None,
            WS_POPUP,
            host_rect.left,
            host_rect.top,
            host_rect.right - host_rect.left,
            host_rect.bottom - host_rect.top,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        // Lower-integrity apps must be able to reach us, as they can reach explorer.
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
        TRAY.with(|t| {
            *t.borrow_mut() = Some(Tray {
                hwnd,
                notify,
                explorer_tray: find_explorer_tray(hwnd),
                icons: Vec::new(),
                serial: 0,
                rects: Vec::new(),
                overflow_rects: Vec::new(),
                fallback_rect: None,
            })
        });
        mirror_props(hwnd);
        reassert_topmost();
        SetTimer(Some(hwnd), TIMER_TOPMOST, 100, None);
        let found = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or_default();
        log!("tray: fake Shell_TrayWnd={:x}, FindWindow now returns {:x} ({})", hwnd.0 as usize, found.0 as usize, if found == hwnd { "ours" } else { "NOT ours" });
        if broadcast {
            log!("tray: ITaskbarList::HrInit check with ours first: {:?}", taskbarlist_check());
            // Not right away: explorer re-shows its taskbar once or twice just after we hide
            // it, which puts its tray first in line again, and apps answering then
            // register with explorer instead (that lost half the icons once).
            SetTimer(Some(hwnd), TIMER_FIRST_BROADCAST, 1500, None);
        }
        Some(hwnd)
    }
}

pub fn stop() {
    let state = TRAY.with(|t| t.borrow_mut().take());
    if let Some(t) = state {
        unsafe {
            let _ = KillTimer(Some(t.hwnd), TIMER_TOPMOST);
            remove_props(t.hwnd);
            let _ = DestroyWindow(t.hwnd);
            for i in t.icons {
                if let Some(h) = i.hicon {
                    let _ = DestroyIcon(h);
                }
            }
        }
    }
}

/// Makes apps re-register their icons (they'll reach us because we're first in z-order).
pub fn broadcast_taskbar_created() {
    unsafe {
        let _ = SendNotifyMessageW(HWND_BROADCAST, taskbar_created_msg(), WPARAM(0), LPARAM(0));
    }
    log!("tray: broadcast TaskbarCreated");
}

/// Runs `f` with explorer's taskbar first in line for FindWindow("Shell_TrayWnd"), so the
/// dock's own SHAppBarMessage calls reach explorer directly. Through our window they lose
/// their rectangle: SHAppBarMessage passes QUERYPOS/SETPOS rectangles in shared memory
/// tied to the first Shell_TrayWnd's process (ours), which explorer can't open, so the
/// dock registered but never reserved its band.
pub fn explorer_first<R>(f: impl FnOnce() -> R) -> R {
    let ours = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| t.hwnd)));
    if let Some(h) = ours {
        unsafe {
            let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            let first = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or_default();
            if first == h {
                crate::log!("tray: explorer_first: still first in line, the appbar call goes through us");
            }
        }
    }
    let r = f();
    if ours.is_some() {
        reassert_topmost();
    }
    r
}

pub fn reassert_topmost() {
    let hwnd = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| t.hwnd)));
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

/// Keeps the hidden fake taskbar window where the dock is: shell components that look up
/// "the taskbar" with FindWindow + GetWindowRect then see the dock's rectangle.
pub fn set_host_rect(r: RECT) {
    let hwnd = TRAY.with(|t| t.borrow().as_ref().map(|t| t.hwnd));
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE);
        }
    }
}

pub fn icons() -> Vec<TrayIcon> {
    TRAY.with(|t| t.borrow().as_ref().map(|t| t.icons.clone()).unwrap_or_default())
}

/// Where the overflow pop-up shows its icons, while it's open (empty when it closes).
pub fn set_overflow_rects(rects: Vec<(IconKey, RECT)>) {
    TRAY.with(|t| {
        if let Ok(mut t) = t.try_borrow_mut() {
            if let Some(t) = t.as_mut() {
                t.overflow_rects = rects;
            }
        }
    });
}

/// Icons in the dock, and the chevron (the rectangle for icons in the overflow).
pub fn set_rects(rects: Vec<(IconKey, RECT)>, chevron: Option<RECT>) {
    TRAY.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            t.fallback_rect = chevron;
            t.rects = rects;
        }
    });
}

/// Drops icons whose owner window is gone (app crashed or exited without NIM_DELETE).
pub fn prune_dead() -> bool {
    TRAY.with(|t| {
        let mut t = t.borrow_mut();
        let Some(t) = t.as_mut() else { return false };
        let before = t.icons.len();
        t.icons.retain(|i| {
            let alive = unsafe { IsWindow(Some(i.hwnd)).as_bool() };
            if !alive {
                log!("tray: pruning icon of dead window {:x} ({})", i.hwnd.0 as usize, i.tip);
                if let Some(h) = i.hicon {
                    unsafe {
                        let _ = DestroyIcon(h);
                    }
                }
            }
            alive
        });
        before != t.icons.len()
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrayMouse {
    Move,
    Left,
    Right,
    Middle,
    Double,
}

/// Forwards a click to the icon's owner the way explorer does, so the app opens its own
/// menu or flyout. The version decides the message format: NOTIFYICON_VERSION_4 packs the
/// anchor point into wParam and the icon id into HIWORD(lParam).
pub fn send_mouse(key: IconKey, kind: TrayMouse, pt: POINT) {
    let Some(icon) = icons().into_iter().find(|i| i.key == key) else { return };
    if icon.callback == 0 {
        return;
    }
    unsafe {
        if !IsWindow(Some(icon.hwnd)).as_bool() {
            prune_dead();
            return;
        }
        if kind != TrayMouse::Move {
            // We just got the click, so we may hand foreground rights to the app: without
            // this its popup menu cannot take focus and would not close on outside clicks.
            let _ = AllowSetForegroundWindow(icon.pid);
        }
        let post = |m: u32| {
            let (wp, lp) = if icon.version >= 4 {
                (WPARAM(makelong(pt.x, pt.y) as usize), LPARAM(makelong(m as i32, icon.uid as i32)))
            } else {
                (WPARAM(icon.uid as usize), LPARAM(m as isize))
            };
            let _ = PostMessageW(Some(icon.hwnd), icon.callback, wp, lp);
        };
        match kind {
            TrayMouse::Move => post(WM_MOUSEMOVE),
            TrayMouse::Left => {
                post(WM_LBUTTONDOWN);
                post(WM_LBUTTONUP);
                if icon.version >= 3 {
                    post(NIN_SELECT);
                }
            }
            TrayMouse::Right => {
                post(WM_RBUTTONDOWN);
                post(WM_RBUTTONUP);
                if icon.version >= 3 {
                    post(WM_CONTEXTMENU);
                }
            }
            TrayMouse::Middle => {
                post(WM_MBUTTONDOWN);
                post(WM_MBUTTONUP);
            }
            TrayMouse::Double => {
                post(WM_LBUTTONDBLCLK);
                post(WM_LBUTTONUP);
            }
        }
    }
    if kind != TrayMouse::Move {
        log!("tray: {kind:?} -> {} (v{}, pid {})", icon.tip.lines().next().unwrap_or(""), icon.version, icon.pid);
    }
}

fn notify_dock() {
    let notify = TRAY.with(|t| t.borrow().as_ref().map(|t| t.notify));
    if let Some(h) = notify {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_TRAY_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

fn handle_notify(cds: &COPYDATASTRUCT) -> bool {
    let mut d: ShellTrayData = unsafe { std::mem::zeroed() };
    let n = (cds.cbData as usize).min(size_of::<ShellTrayData>());
    if n < 8 + 24 || cds.lpData.is_null() {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(cds.lpData as *const u8, &mut d as *mut _ as *mut u8, n) };
    if d.signature != SHELLTRAYDATA_SIGNATURE {
        log!("tray: bad signature {:x} (cbData {})", d.signature, cds.cbData);
        return false;
    }
    let nid = d.nid;
    let flags = nid.flags;
    let hwnd = hwnd_from_u32(nid.hwnd);
    let key = if flags & NIF_GUID.0 != 0 && nid.guid_item != GUID::zeroed() {
        IconKey::Guid(nid.guid_item.to_u128())
    } else {
        IconKey::Id(hwnd.0 as isize, nid.uid)
    };
    let msg = d.message;
    let result = TRAY.with(|t| {
        let mut t = t.borrow_mut();
        let Some(t) = t.as_mut() else { return false };
        let idx = t.icons.iter().position(|i| i.key == key);
        match (msg, idx) {
            (m, None) if m == NIM_ADD.0 => {
                let pid = window_pid(hwnd);
                let mut icon = TrayIcon {
                    key,
                    hwnd,
                    uid: nid.uid,
                    callback: 0,
                    hicon: None,
                    serial: 0,
                    tip: String::new(),
                    show_tip: false,
                    version: 0,
                    hidden: false,
                    pid,
                    exe: process_path(pid),
                    added: std::time::Instant::now(),
                };
                apply(&mut icon, &nid, &mut t.serial);
                log!(
                    "tray: NIM_ADD {:?} pid={} exe={} tip={:?} hidden={}",
                    key,
                    pid,
                    icon.exe.as_deref().map(crate::util::file_name).unwrap_or("?"),
                    icon.tip,
                    icon.hidden
                );
                t.icons.push(icon);
                true
            }
            // Explorer refuses duplicates, but our resync broadcasts make re-adds routine:
            // take the fresh state and report success so no app starts retrying.
            (m, Some(i)) if m == NIM_ADD.0 => {
                apply(&mut t.icons[i], &nid, &mut t.serial);
                true
            }
            (m, Some(i)) if m == NIM_MODIFY.0 => {
                apply(&mut t.icons[i], &nid, &mut t.serial);
                true
            }
            (m, Some(i)) if m == NIM_DELETE.0 => {
                let icon = t.icons.remove(i);
                log!("tray: NIM_DELETE {:?} tip={:?}", key, icon.tip);
                if let Some(h) = icon.hicon {
                    unsafe {
                        let _ = DestroyIcon(h);
                    }
                }
                true
            }
            (m, Some(i)) if m == NIM_SETVERSION.0 => {
                t.icons[i].version = nid.timeout_or_version;
                log!("tray: NIM_SETVERSION {:?} -> {}", key, nid.timeout_or_version);
                true
            }
            (m, Some(_)) if m == NIM_SETFOCUS.0 => true,
            _ => false,
        }
    });
    if result {
        notify_dock();
    }
    result
}

fn apply(icon: &mut TrayIcon, nid: &NotifyIconData32, serial: &mut u64) {
    let flags = nid.flags;
    if flags & NIF_MESSAGE.0 != 0 {
        icon.callback = nid.callback_message;
    }
    if flags & NIF_ICON.0 != 0 {
        if let Some(old) = icon.hicon.take() {
            unsafe {
                let _ = DestroyIcon(old);
            }
        }
        if nid.hicon != 0 {
            let src = HICON(hwnd_from_u32(nid.hicon).0);
            icon.hicon = unsafe { CopyIcon(src) }.ok();
        }
        *serial += 1;
        icon.serial = *serial;
    }
    if flags & NIF_TIP.0 != 0 {
        icon.tip = from_wide(&nid.tip);
    }
    if flags & NIF_SHOWTIP.0 != 0 {
        icon.show_tip = true;
    }
    if flags & NIF_STATE.0 != 0 && nid.state_mask & NIS_HIDDEN.0 != 0 {
        icon.hidden = nid.state & NIS_HIDDEN.0 != 0;
    }
}

/// Shell_NotifyIconGetRect. The identifier arrives with 32-bit or 64-bit handle fields
/// depending on the Windows build; tell them apart by size.
fn handle_icon_rect(cds: &COPYDATASTRUCT) -> isize {
    let len = cds.cbData as usize;
    if cds.lpData.is_null() || len < 24 {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, len) };
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    let message = u32_at(4);
    let (hwnd, uid, guid_off) = if len >= 48 {
        (HWND(u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as isize as _), u32_at(24), 28)
    } else {
        (hwnd_from_u32(u32_at(16)), u32_at(20), 24)
    };
    let guid = if len >= guid_off + 16 { u128::from_le_bytes(bytes[guid_off..guid_off + 16].try_into().unwrap()) } else { 0 };
    if !LOGGED_RECT_LAYOUT.swap(true, Ordering::Relaxed) {
        log!("tray: icon-rect query, cbData={len}, message={message}, hwnd={:x}, uid={uid}", hwnd.0 as usize);
    }
    let rect = TRAY.with(|t| {
        let t = t.borrow();
        let t = t.as_ref()?;
        // The GUID in the wire format is little-endian, as GUID::to_u128 produces from fields.
        let gkey = GUID::from_values(
            u32::from_le_bytes(bytes[guid_off..guid_off + 4].try_into().ok()?),
            u16::from_le_bytes(bytes[guid_off + 4..guid_off + 6].try_into().ok()?),
            u16::from_le_bytes(bytes[guid_off + 6..guid_off + 8].try_into().ok()?),
            bytes[guid_off + 8..guid_off + 16].try_into().ok()?,
        );
        let is_it = |k: &IconKey| match k {
            IconKey::Guid(g) => guid != 0 && *g == gkey.to_u128(),
            IconKey::Id(h, u) => *h == hwnd.0 as isize && *u == uid,
        };
        // In the open overflow, in the dock, or else (a known icon, hidden in the overflow)
        // the chevron, as Windows answers for hidden icons. Apps built on the tray-icon
        // crate ignore every click on an icon whose rectangle they can't get.
        t.overflow_rects
            .iter()
            .chain(t.rects.iter())
            .find(|(k, _)| is_it(k))
            .map(|(_, r)| *r)
            .or_else(|| t.icons.iter().any(|i| is_it(&i.key)).then_some(t.fallback_rect).flatten())
    });
    log!(
        "tray: icon-rect query message={message} hwnd={:x} uid={uid} -> {:?}",
        hwnd.0 as usize,
        rect.map(|r| (r.left, r.top, r.right, r.bottom))
    );
    match rect {
        Some(r) if message == 1 => makelong(r.left, r.top),
        Some(r) if message == 2 => makelong(r.right - r.left, r.bottom - r.top),
        _ => 0,
    }
}

static AUTOHIDE: AtomicBool = AtomicBool::new(false);

/// Whether the dock auto-hides, for apps that ask the taskbar (ABM_GETSTATE).
pub fn set_autohide(on: bool) {
    AUTOHIDE.store(on, Ordering::Relaxed);
}

/// ABM_GETSTATE: the taskbar is always on top, and hides when the dock does.
fn appbar_state() -> u32 {
    const ABS_AUTOHIDE: u32 = 1;
    const ABS_ALWAYSONTOP: u32 = 2;
    ABS_ALWAYSONTOP | if AUTOHIDE.load(Ordering::Relaxed) { ABS_AUTOHIDE } else { 0 }
}

/// ABM_GETTASKBARPOS: the dock's band, along the bottom edge. The caller's APPBARDATA comes
/// as shared memory, which we fill in as explorer would (uEdge at 12, rc at 16). The message
/// (APPBARMSGDATAV3, 64 bytes, every field padded to 8) has dwMessage at 40, the memory's
/// handle at 48 and the caller's process id at 56.
fn answer_taskbar_pos(ours: HWND, cds: &COPYDATASTRUCT) -> Option<LRESULT> {
    if cds.cbData < 60 || cds.lpData.is_null() {
        return None;
    }
    let data = cds.lpData as *const u8;
    let (shared, pid) = unsafe { (std::ptr::read_unaligned(data.add(48) as *const u32), std::ptr::read_unaligned(data.add(56) as *const u32)) };
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(ours, &mut rect).ok()?;
        let p = SHLockShared(HANDLE(shared as usize as _), pid) as *mut u8;
        if p.is_null() {
            return None;
        }
        std::ptr::write_unaligned(p.add(12) as *mut u32, ABE_BOTTOM);
        std::ptr::write_unaligned(p.add(16) as *mut RECT, rect);
        let _ = SHUnlockShared(p as _);
    }
    Some(LRESULT(1))
}

/// dwData of a Shell_NotifyIcon call that reached explorer's tray, passed on to ours by the
/// explorer hook (hook/lib.rs) while explorer held the tray.
const RELAYED_NOTIFY: usize = 0x5D0C_0001;

/// FNV-1a over a WM_COPYDATA's dwData and bytes, never 0; hook/lib.rs computes the same, to
/// leave alone what we forward to explorer ourselves.
fn payload_hash(cds: &COPYDATASTRUCT) -> isize {
    let bytes: &[u8] = if cds.lpData.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) } };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in (cds.dwData as u64).to_le_bytes().iter().chain(bytes) {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    (h | 1) as isize
}

/// Our Shell_TrayWnd.
pub fn our_hwnd() -> Option<HWND> {
    TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| t.hwnd)))
}

/// Passes a message on to explorer's taskbar, synchronously if it was sent to us.
fn forward(msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let target = explorer_tray();
    if target.is_invalid() {
        return LRESULT(0);
    }
    unsafe {
        if InSendMessage().as_bool() || msg == WM_COPYDATA {
            // The explorer hook relays notify calls explorer gets; this one is ours.
            let ours = (msg == WM_COPYDATA).then(|| payload_hash(&*(lp.0 as *const COPYDATASTRUCT)));
            if let Some(h) = ours {
                let _ = SetPropW(target, w!("WinDockFwd"), Some(HANDLE(h as _)));
            }
            let mut result = 0usize;
            SendMessageTimeoutW(target, msg, wp, lp, SMTO_ABORTIFHUNG | SMTO_BLOCK, 2000, Some(&mut result));
            if ours.is_some() {
                let _ = RemovePropW(target, w!("WinDockFwd"));
            }
            LRESULT(result as isize)
        } else {
            let _ = PostMessageW(Some(target), msg, wp, lp);
            LRESULT(0)
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            let cds = unsafe { &*(lp.0 as *const COPYDATASTRUCT) };
            match cds.dwData {
                1 => {
                    let ok = handle_notify(cds);
                    forward(msg, wp, lp);
                    LRESULT(ok as isize)
                }
                3 => LRESULT(handle_icon_rect(cds)),
                RELAYED_NOTIFY => {
                    // Explorer has it already: just take it in.
                    let notify = COPYDATASTRUCT { dwData: 1, cbData: cds.cbData, lpData: cds.lpData };
                    let ok = handle_notify(&notify);
                    log!("tray: notify call relayed from explorer's tray ({})", if ok { "taken" } else { "not taken" });
                    LRESULT(ok as isize)
                }
                0 => {
                    // Other apps' appbar calls. Where the taskbar is and whether it hides are
                    // the dock's to answer (explorer would describe its own hidden 48 px bar,
                    // which it keeps on auto-hide); the rest (appbars registering, moving)
                    // is explorer's business.
                    let abm = if cds.cbData >= 44 && !cds.lpData.is_null() {
                        unsafe { std::ptr::read_unaligned((cds.lpData as *const u8).add(40) as *const u32) }
                    } else {
                        u32::MAX
                    };
                    // Which appbar calls come our way: logged once each.
                    static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if abm < 32 && SEEN.fetch_or(1 << abm, Ordering::Relaxed) & (1 << abm) == 0 {
                        log!("tray: first appbar message {abm} ({} bytes)", cds.cbData);
                    }
                    match abm {
                        ABM_GETSTATE => return LRESULT(appbar_state() as isize),
                        ABM_GETTASKBARPOS => {
                            if let Some(r) = answer_taskbar_pos(hwnd, cds) {
                                return r;
                            }
                        }
                        _ => {}
                    }
                    let r = forward(msg, wp, lp);
                    if matches!(abm, 2 | 3) {
                        crate::log!("tray: forwarded appbar message {abm} ({} bytes) -> {}", cds.cbData, r.0);
                    }
                    r
                }
                _ => forward(msg, wp, lp),
            }
        }
        WM_TIMER if wp.0 == TIMER_TOPMOST => {
            // While a shell flyout (Start, Quick Settings, notifications) is open, explorer
            // lifts its taskbar into the shell's own z-band, above every topmost window, and
            // Shell_NotifyIcon calls go to explorer. We can't outrank that band, so instead:
            // notice the gap, and once we're first again ask every app to re-add its icons.
            // Keep explorer's taskbar properties mirrored (explorer may restart and the
            // taskband window then changes).
            if TICKS.fetch_add(1, Ordering::Relaxed) % 10 == 0 {
                mirror_props(hwnd);
            }
            let first = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }.unwrap_or_default();
            let lost_since = LOST_SINCE.load(Ordering::Relaxed);
            if first != hwnd {
                if lost_since == 0 {
                    LOST_SINCE.store(now_ms(), Ordering::Relaxed);
                }
                reassert_topmost();
            } else if lost_since != 0 {
                LOST_SINCE.store(0, Ordering::Relaxed);
                let gap = now_ms() - lost_since;
                // Short gaps (a foreground change) almost never lose traffic; only resync
                // after a real one, and not more than every 20 s.
                if gap >= 400 {
                    RESYNC_DUE.store(true, Ordering::Relaxed);
                    log!("tray: explorer had the tray for {gap} ms, resync due");
                }
            }
            if RESYNC_DUE.load(Ordering::Relaxed) && now_ms() - LAST_RESYNC.load(Ordering::Relaxed) >= 20_000 && first == hwnd {
                RESYNC_DUE.store(false, Ordering::Relaxed);
                LAST_RESYNC.store(now_ms(), Ordering::Relaxed);
                resync_known_icons();
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_FIRST_BROADCAST => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_FIRST_BROADCAST);
            }
            reassert_topmost();
            broadcast_taskbar_created();
            LRESULT(0)
        }
        WM_COMMAND | WM_SYSCOMMAND => forward(msg, wp, lp),
        m if (WM_USER..0x8000).contains(&m) => forward(msg, wp, lp),
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
