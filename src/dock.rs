//! The dock window: layout, drawing, input, menus, and the glue between the subsystems.
//!
//! Live updates come from three sources, all funnelled into one debounced re-enumeration:
//!  * WinEvent hooks (show/hide/destroy/name/cloak/minimize/foreground), which also catch
//!    explorer re-showing its taskbar;
//!  * the shell hook (RegisterShellHookWindow): HSHELL_FLASH for "needs attention" badges;
//!  * a 2-second safety timer.
//!
//! The dock registers as an appbar, so maximized windows stop above it, and it gets
//! ABN_FULLSCREENAPP to get out of the way of games and videos.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint};
use windows::Win32::Storage::EnhancedStorage::PKEY_FileDescription;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::pins::{self, Pin};
use crate::render::{Color, Renderer, rf};
use crate::status::{self, Net};
use crate::taskbar::{self, TaskbarHider};
use crate::tray::{self, IconKey, TrayMouse};
use crate::util::{class_name, from_pwstr, get_x_lparam, get_y_lparam, hiword, loword, wide};
use crate::winlist::{self, WinInfo};
use crate::log;

pub struct Options {
    pub hide_taskbar: bool,
    pub tray: bool,
}

const WM_APP_DIRTY: u32 = WM_APP + 1;
const WM_APP_APPBAR: u32 = WM_APP + 4;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_REFRESH: usize = 10;
const TIMER_SLOW: usize = 11;
const TIMER_REBROADCAST: usize = 12;
const TIMER_INPUT_RETRY: usize = 13;
const TIMER_RELAYOUT: usize = 14;
const HSHELL_RUDEAPPACTIVATED: usize = 0x8004;
const HSHELL_FLASH: usize = 0x8006;
const HSHELL_REDRAW: usize = 6;

// Logical sizes (multiplied by the DPI scale).
const ICON: f32 = 48.0;
const PAD: f32 = 10.0;
const GAP: f32 = 6.0;
const DOCK_H: f32 = ICON + 2.0 * PAD + 4.0;
const HEADROOM: f32 = 46.0;
const MARGIN: f32 = 6.0;
const TRAY_CELL: f32 = 28.0;
const TRAY_ICON: f32 = 18.0;
const STATUS_CELL: f32 = 32.0;

static DOCK_HWND: AtomicIsize = AtomicIsize::new(0);
static DIRTY_POSTED: AtomicBool = AtomicBool::new(false);
static HIDING_TASKBAR: AtomicBool = AtomicBool::new(false);

thread_local! {
    static DOCK: RefCell<Option<Dock>> = const { RefCell::new(None) };
    /// Windows currently in the dock, readable by the WinEvent hook without touching DOCK.
    static KNOWN: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    static HOOKS: RefCell<Vec<HWINEVENTHOOK>> = const { RefCell::new(Vec::new()) };
    static REFRESH_PENDING: Cell<bool> = const { Cell::new(false) };
    static DEFERRED: RefCell<Vec<(u32, WPARAM, LPARAM)>> = const { RefCell::new(Vec::new()) };
}

fn with_dock<R>(f: impl FnOnce(&mut Dock) -> R) -> Option<R> {
    DOCK.with(|d| d.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

#[derive(Clone, PartialEq, Debug)]
enum Kind {
    Start,
    App(usize),
    Sep,
    Tray(IconKey),
    Volume,
    Network,
    Battery,
    Clock,
}

struct Item {
    kind: Kind,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}

struct App {
    id: String,
    name: String,
    pin: Option<Pin>,
    windows: Vec<WinInfo>,
    icon_source: Vec<String>,
}

impl App {
    fn launch_target(&self) -> Option<String> {
        if let Some(p) = &self.pin {
            return Some(p.launch.clone());
        }
        let w = self.windows.first()?;
        if let Some(a) = &w.aumid {
            return Some(format!("shell:AppsFolder\\{a}"));
        }
        w.exe.clone()
    }

    fn pin_entry(&self) -> Option<String> {
        let w = self.windows.first()?;
        match (&w.aumid, &w.exe) {
            (Some(a), _) if a.contains('!') => Some(a.clone()),
            (_, Some(e)) => Some(e.clone()),
            (Some(a), None) => Some(a.clone()),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Cmd {
    Activate(HWND),
    Launch(String),
    Close(HWND),
    CloseAll(Vec<HWND>),
    Pin(String),
    Unpin(String),
    Run(fn()),
    Mute,
    Quit,
}

struct Entry {
    text: String,
    cmd: Option<Cmd>,
    checked: bool,
}

fn entry(text: impl Into<String>, cmd: Cmd) -> Entry {
    Entry { text: text.into(), cmd: Some(cmd), checked: false }
}

fn sep() -> Entry {
    Entry { text: String::new(), cmd: None, checked: false }
}

enum Action {
    None,
    Redraw,
    Activate(HWND),
    Minimize(HWND),
    Launch(String),
    Menu(Vec<Entry>, POINT),
    Tray(IconKey, TrayMouse, POINT),
    Run(fn()),
}

struct Dock {
    hwnd: HWND,
    r: Renderer,
    scale: f32,
    mon: RECT,
    /// Bottom edge of the reserved band (normally the monitor bottom).
    bar_bottom: i32,
    win: RECT,
    pins: Vec<Pin>,
    apps: Vec<App>,
    running_order: Vec<String>,
    items: Vec<Item>,
    dock_l: f32,
    dock_r: f32,
    hover: Option<usize>,
    tracking: bool,
    flashing: HashSet<isize>,
    foreground: HWND,
    status: status::Shared,
    taskbar: Option<TaskbarHider>,
    tray_on: bool,
    vdm: Option<winlist::DesktopOracle>,
    explorer_tray: HWND,
    fullscreen: bool,
    shellhook_msg: u32,
    taskbar_created_msg: u32,
    names: HashMap<String, String>,
    signature: String,
}

pub fn run(opts: Options) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("RustDock"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mon = primary_monitor();
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("RustDock"),
            w!("rust-dock"),
            WS_POPUP,
            mon.left,
            mon.bottom - 200,
            mon.right - mon.left,
            200,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("create dock window");
        DOCK_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;

        let taskbar_hider = if opts.hide_taskbar {
            HIDING_TASKBAR.store(true, Ordering::SeqCst);
            Some(TaskbarHider::hide())
        } else {
            None
        };

        let vdm = Some(winlist::DesktopOracle::spawn());
        let status = status::spawn(hwnd);
        let dock = Dock {
            hwnd,
            r: Renderer::new().expect("Direct2D"),
            scale,
            mon,
            bar_bottom: mon.bottom,
            win: RECT::default(),
            pins: pins::load(),
            apps: Vec::new(),
            running_order: Vec::new(),
            items: Vec::new(),
            dock_l: 0.0,
            dock_r: 0.0,
            hover: None,
            tracking: false,
            flashing: HashSet::new(),
            foreground: GetForegroundWindow(),
            status,
            taskbar: taskbar_hider,
            tray_on: opts.tray,
            vdm,
            explorer_tray: taskbar::explorer_primary_taskbar().unwrap_or_default(),
            fullscreen: false,
            shellhook_msg: RegisterWindowMessageW(w!("SHELLHOOK")),
            taskbar_created_msg: tray::taskbar_created_msg(),
            names: HashMap::new(),
            signature: String::new(),
        };
        let _ = ChangeWindowMessageFilterEx(hwnd, dock.taskbar_created_msg, MSGFLT_ALLOW, None);
        DOCK.with(|d| *d.borrow_mut() = Some(dock));

        with_dock(|d| {
            d.register_appbar();
            d.refresh_windows(true);
        });
        if opts.tray {
            let host = with_dock(|d| d.bar_rect()).unwrap_or_default();
            tray::start(hwnd, host);
        }
        let _ = RegisterShellHookWindow(hwnd);
        install_hooks();
        SetTimer(Some(hwnd), TIMER_SLOW, 2000, None);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        log!("dock: running (scale {scale}, hide_taskbar={}, tray={})", opts.hide_taskbar, opts.tray);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        log!("dock: message loop ended");
    }
}

/// Puts everything back. Runs on WM_DESTROY (menu Quit, Ctrl+C, logoff) and from the
/// panic hook.
fn shutdown() {
    HOOKS.with(|h| {
        for hook in h.borrow_mut().drain(..) {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    });
    let tray_on = with_dock(|d| d.tray_on).unwrap_or(false);
    tray::stop();
    let taskbar = with_dock(|d| {
        d.unregister_appbar();
        d.taskbar.take()
    })
    .flatten();
    HIDING_TASKBAR.store(false, Ordering::SeqCst);
    if let Some(mut t) = taskbar {
        t.restore();
    }
    if tray_on {
        // Explorer's tray is first in line again: have apps re-add anything it missed.
        tray::broadcast_taskbar_created();
    }
    log!("dock: shut down cleanly");
}

pub fn emergency_restore() {
    if HIDING_TASKBAR.swap(false, Ordering::SeqCst) {
        taskbar::restore_from_state_file();
    }
}

pub fn post_close() {
    let h = DOCK_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn primary_monitor() -> RECT {
    unsafe {
        let m = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(m, &mut mi);
        mi.rcMonitor
    }
}

fn install_hooks() {
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];
    for (a, b) in ranges {
        let h = unsafe { SetWinEventHook(a, b, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
        if !h.is_invalid() {
            HOOKS.with(|v| v.borrow_mut().push(h));
        }
    }
}

/// A click that arrives while the dock state is busy (re-entered from a modal loop) is
/// replayed a moment later instead of being lost.
fn defer_input(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DEFERRED.with(|d| d.borrow_mut().push((msg, wp, lp)));
    unsafe { SetTimer(Some(hwnd), TIMER_INPUT_RETRY, 15, None) };
    log!("dock: busy, deferring input message {msg:#x}");
    LRESULT(0)
}

fn mark_dirty() {
    if !DIRTY_POSTED.swap(true, Ordering::SeqCst) {
        let h = DOCK_HWND.load(Ordering::SeqCst);
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_APP_DIRTY, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn win_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, idobj: i32, idchild: i32, _: u32, _: u32) {
    if idobj != OBJID_WINDOW.0 || idchild != CHILDID_SELF as i32 || hwnd.is_invalid() {
        return;
    }
    if event == EVENT_OBJECT_SHOW && taskbar::is_taskbar_class(&class_name(hwnd)) {
        if HIDING_TASKBAR.load(Ordering::SeqCst) {
            taskbar::hide_window(hwnd);
            log!("taskbar: explorer showed {} again, re-hidden", class_name(hwnd));
        }
        // Showing the bar also lifts it to the top of the z-order, ahead of our tray window.
        tray::reassert_topmost();
        return;
    }
    if event == EVENT_SYSTEM_FOREGROUND {
        // Explorer re-raises its (hidden) taskbar on activation changes; take the top back
        // so the next Shell_NotifyIcon call still finds us first.
        tray::reassert_topmost();
    }
    let relevant = if event == EVENT_OBJECT_DESTROY {
        KNOWN.with(|k| k.try_borrow().map(|k| k.contains(&(hwnd.0 as isize))).unwrap_or(true))
    } else {
        unsafe { GetAncestor(hwnd, GA_ROOT) == hwnd }
    };
    if relevant {
        mark_dirty();
    }
}

fn show_menu(hwnd: HWND, entries: &[Entry], pt: POINT) -> Option<Cmd> {
    unsafe {
        let m = CreatePopupMenu().ok()?;
        let texts: Vec<Vec<u16>> = entries.iter().map(|e| wide(&e.text.replace('&', "&&"))).collect();
        for (i, e) in entries.iter().enumerate() {
            if e.cmd.is_none() && e.text.is_empty() {
                let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
            } else {
                let mut f = MF_STRING;
                if e.checked {
                    f |= MF_CHECKED;
                }
                if e.cmd.is_none() {
                    f |= MF_GRAYED;
                }
                let _ = AppendMenuW(m, f, i + 1, PCWSTR(texts[i].as_ptr()));
            }
        }
        // A menu only closes on outside clicks if its owner is the foreground window.
        let _ = SetForegroundWindow(hwnd);
        let r = TrackPopupMenuEx(m, (TPM_RETURNCMD | TPM_BOTTOMALIGN | TPM_CENTERALIGN | TPM_NONOTIFY).0, pt.x, pt.y, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
        let id = r.0 as usize;
        if id == 0 { None } else { entries.get(id - 1).and_then(|e| e.cmd.clone()) }
    }
}

fn shell_open(target: &str) {
    let t = wide(target);
    log!("dock: launching {target}");
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

/// Runs an action outside the DOCK borrow: menus and ShellExecute pump messages.
fn perform(hwnd: HWND, action: Action) {
    match action {
        Action::None => {}
        Action::Redraw => {
            with_dock(|d| d.redraw());
        }
        Action::Activate(h) => winlist::activate(h),
        Action::Minimize(h) => winlist::minimize(h),
        Action::Launch(t) => shell_open(&t),
        Action::Tray(k, m, p) => tray::send_mouse(k, m, p),
        Action::Run(f) => f(),
        Action::Menu(entries, pt) => {
            if let Some(cmd) = show_menu(hwnd, &entries, pt) {
                run_cmd(hwnd, cmd);
            }
            with_dock(|d| {
                d.hover = None;
                d.redraw();
            });
        }
    }
}

fn run_cmd(hwnd: HWND, cmd: Cmd) {
    match cmd {
        Cmd::Activate(h) => winlist::activate(h),
        Cmd::Launch(t) => shell_open(&t),
        Cmd::Close(h) => winlist::close(h),
        Cmd::CloseAll(v) => v.into_iter().for_each(winlist::close),
        Cmd::Run(f) => f(),
        Cmd::Mute => {
            with_dock(|d| status::toggle_mute(&d.status));
        }
        Cmd::Pin(entry) => {
            with_dock(|d| {
                d.pins.push(pins::resolve(&entry));
                pins::save(&d.pins);
                d.refresh_windows(true);
            });
        }
        Cmd::Unpin(entry) => {
            with_dock(|d| {
                d.pins.retain(|p| p.entry != entry);
                pins::save(&d.pins);
                d.refresh_windows(true);
            });
        }
        Cmd::Quit => unsafe {
            let _ = DestroyWindow(hwnd);
        },
    }
}

fn app_name(aumid: Option<&str>, exe: Option<&str>) -> Option<String> {
    unsafe {
        if let Some(a) = aumid {
            let p = wide(&format!("shell:AppsFolder\\{a}"));
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(p.as_ptr()), None) {
                if let Ok(n) = item.GetDisplayName(SIGDN_NORMALDISPLAY) {
                    let s = from_pwstr(n);
                    CoTaskMemFree(Some(n.0 as _));
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
        if let Some(e) = exe {
            let p = wide(e);
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem2>(PCWSTR(p.as_ptr()), None) {
                if let Ok(n) = item.GetString(&PKEY_FileDescription) {
                    let s = from_pwstr(n);
                    CoTaskMemFree(Some(n.0 as _));
                    if !s.trim().is_empty() {
                        return Some(s.trim().to_string());
                    }
                }
            }
            return std::path::Path::new(e).file_stem().map(|s| s.to_string_lossy().to_string());
        }
        None
    }
}

fn window_icon(hwnd: HWND) -> Option<HICON> {
    unsafe {
        let mut r = 0usize;
        SendMessageTimeoutW(hwnd, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0), SMTO_ABORTIFHUNG, 100, Some(&mut r));
        if r == 0 {
            r = GetClassLongPtrW(hwnd, GCLP_HICON);
        }
        if r == 0 { None } else { Some(HICON(r as _)) }
    }
}

impl Dock {
    fn s(&self, v: f32) -> f32 {
        (v * self.scale).round()
    }

    fn win_h(&self) -> i32 {
        self.s(HEADROOM + DOCK_H + MARGIN) as i32
    }

    fn reserve_h(&self) -> i32 {
        self.s(DOCK_H + MARGIN) as i32
    }

    /// The dock band in screen coordinates (where the fake taskbar window sits too).
    fn bar_rect(&self) -> RECT {
        RECT { left: self.mon.left, top: self.bar_bottom - self.reserve_h(), right: self.mon.right, bottom: self.bar_bottom }
    }

    fn register_appbar(&mut self) {
        let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, uCallbackMessage: WM_APP_APPBAR, ..Default::default() };
        unsafe { SHAppBarMessage(ABM_NEW, &mut abd) };
        self.set_appbar_pos();
    }

    fn unregister_appbar(&mut self) {
        let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, ..Default::default() };
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
    }

    fn set_appbar_pos(&mut self) {
        self.mon = primary_monitor();
        let h = self.reserve_h();
        let mut abd = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uEdge: ABE_BOTTOM,
            rc: RECT { left: self.mon.left, top: self.mon.bottom - h, right: self.mon.right, bottom: self.mon.bottom },
            ..Default::default()
        };
        unsafe {
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            abd.rc.top = abd.rc.bottom - h;
            SHAppBarMessage(ABM_SETPOS, &mut abd);
        }
        self.bar_bottom = abd.rc.bottom;
        self.place_window();
        tray::set_host_rect(self.bar_rect());
    }

    fn place_window(&mut self) {
        let h = self.win_h();
        self.win = RECT { left: self.mon.left, top: self.bar_bottom - h, right: self.mon.right, bottom: self.bar_bottom };
        self.r.resize(self.win.right - self.win.left, h);
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), self.win.left, self.win.top, self.win.right - self.win.left, h, SWP_NOACTIVATE);
        }
    }

    /// Re-enumerates windows and regroups them into apps. Redraws only if something the
    /// dock shows actually changed.
    fn refresh_windows(&mut self, force: bool) {
        let wins = winlist::enumerate(self.vdm.as_ref());
        KNOWN.with(|k| {
            if let Ok(mut k) = k.try_borrow_mut() {
                *k = wins.iter().map(|w| w.hwnd.0 as isize).collect();
            }
        });
        self.flashing.retain(|h| wins.iter().any(|w| w.hwnd.0 as isize == *h));
        self.foreground = unsafe { GetForegroundWindow() };
        if let Some(h) = self.flashing.iter().copied().find(|h| *h == self.foreground.0 as isize) {
            self.flashing.remove(&h);
        }

        let mut apps: Vec<App> = self
            .pins
            .iter()
            .map(|p| App { id: p.id(), name: p.name.clone(), pin: Some(p.clone()), windows: Vec::new(), icon_source: vec![p.launch.clone()] })
            .collect();
        let mut unpinned: Vec<App> = Vec::new();
        for w in wins {
            if let Some(a) = apps.iter_mut().find(|a| a.pin.as_ref().is_some_and(|p| p.matches(&w))) {
                a.windows.push(w);
            } else if let Some(a) = unpinned.iter_mut().find(|a| a.id == w.app_id) {
                a.windows.push(w);
            } else {
                let name = self
                    .names
                    .entry(w.app_id.clone())
                    .or_insert_with(|| app_name(w.aumid.as_deref(), w.exe.as_deref()).unwrap_or_else(|| w.title.clone()))
                    .clone();
                let mut src = Vec::new();
                if let Some(a) = &w.aumid {
                    src.push(format!("shell:AppsFolder\\{a}"));
                }
                if let Some(e) = &w.exe {
                    src.push(e.clone());
                }
                unpinned.push(App { id: w.app_id.clone(), name, pin: None, windows: vec![w], icon_source: src });
            }
        }
        // Unpinned apps keep their first-seen order, like macOS.
        self.running_order.retain(|id| unpinned.iter().any(|a| &a.id == id));
        for a in &unpinned {
            if !self.running_order.contains(&a.id) {
                self.running_order.push(a.id.clone());
            }
        }
        unpinned.sort_by_key(|a| self.running_order.iter().position(|id| id == &a.id).unwrap_or(usize::MAX));
        apps.extend(unpinned);
        self.apps = apps;

        let sig = self.signature();
        if force || sig != self.signature {
            self.signature = sig;
            self.layout();
            self.redraw();
        }
    }

    fn signature(&self) -> String {
        let mut s = format!("fg={:?};fl={:?};", self.foreground.0, self.flashing.len());
        for a in &self.apps {
            s.push_str(&a.id);
            for w in &a.windows {
                s.push_str(&format!("|{:?}{}{}{}{}", w.hwnd.0, w.minimized, w.other_desktop, w.hung, w.title));
            }
            s.push(';');
        }
        s
    }

    fn layout(&mut self) {
        let s = self.scale;
        let win_w = (self.win.right - self.win.left) as f32;
        let win_h = self.win_h() as f32;
        let bottom = win_h - self.s(MARGIN);
        let top = bottom - self.s(DOCK_H);
        let icon_t = top + self.s(PAD);
        let icon_b = icon_t + self.s(ICON);
        let mut items: Vec<Item> = Vec::new();
        let mut x = 0.0f32;
        let mut push = |kind: Kind, w: f32, t: f32, b: f32, x: &mut f32| {
            items.push(Item { kind, l: *x, t, r: *x + w, b });
            *x += w;
        };
        push(Kind::Start, self.s(ICON), icon_t, icon_b, &mut x);
        x += self.s(GAP);
        for i in 0..self.apps.len() {
            push(Kind::App(i), self.s(ICON), icon_t, icon_b, &mut x);
            x += self.s(GAP);
        }
        x += self.s(4.0);
        push(Kind::Sep, self.s(1.0), icon_t + self.s(6.0), icon_b - self.s(6.0), &mut x);
        x += self.s(10.0);

        let icons: Vec<_> = tray::icons().into_iter().filter(|i| !i.hidden).collect();
        let rows = if icons.len() > 6 { 2 } else { 1 };
        let cols = icons.len().div_ceil(rows);
        let cell = self.s(TRAY_CELL);
        let tray_top = top + (self.s(DOCK_H) - cell * rows as f32) / 2.0;
        let tray_x0 = x;
        let mut rects = Vec::new();
        for (i, icon) in icons.iter().enumerate() {
            let (c, r) = (i % cols.max(1), i / cols.max(1));
            let l = tray_x0 + c as f32 * cell;
            let t = tray_top + r as f32 * cell;
            items.push(Item { kind: Kind::Tray(icon.key), l, t, r: l + cell, b: t + cell });
            rects.push((
                icon.key,
                RECT {
                    left: self.win.left + l as i32,
                    top: self.win.top + t as i32,
                    right: self.win.left + (l + cell) as i32,
                    bottom: self.win.top + (t + cell) as i32,
                },
            ));
        }
        x = tray_x0 + cols as f32 * cell;
        if !icons.is_empty() {
            x += self.s(6.0);
        }
        let mut push = |kind: Kind, w: f32, x: &mut f32| {
            items.push(Item { kind, l: *x, t: icon_t, r: *x + w, b: icon_b });
            *x += w;
        };
        let snap = self.status.lock().map(|g| g.clone()).unwrap_or_default();
        push(Kind::Network, self.s(STATUS_CELL), &mut x);
        if snap.volume.is_some() {
            push(Kind::Volume, self.s(STATUS_CELL), &mut x);
        }
        if snap.battery.is_some() {
            push(Kind::Battery, self.s(STATUS_CELL + 12.0), &mut x);
        }
        x += self.s(4.0);
        let clock_w = self.r.measure(&snap.date, 12.0 * s, false).max(self.r.measure(&snap.time, 14.0 * s, true)) + self.s(16.0);
        push(Kind::Clock, clock_w.max(self.s(64.0)), &mut x);

        let total = x;
        let x0 = ((win_w - total) / 2.0).round();
        for it in items.iter_mut() {
            it.l += x0;
            it.r += x0;
        }
        for (_, r) in rects.iter_mut() {
            r.left += x0 as i32;
            r.right += x0 as i32;
        }
        self.dock_l = x0 - self.s(PAD);
        self.dock_r = x0 + total + self.s(PAD);
        self.items = items;
        tray::set_rects(rects);
    }

    fn ensure_icon(&mut self, i: usize) -> String {
        let a = &self.apps[i];
        let key = format!("app:{}", a.id);
        if !self.r.has_bitmap(&key) {
            let px = self.s(ICON) as i32;
            let mut ok = false;
            for src in a.icon_source.clone() {
                if self.r.load_shell_icon(&key, &src, px) {
                    ok = true;
                    break;
                }
            }
            if !ok {
                let icon = a.windows.first().and_then(|w| window_icon(w.hwnd));
                if let Some(ic) = icon {
                    ok = self.r.load_hicon(&key, ic);
                }
            }
            if !ok {
                self.r.mark_missing(&key);
            }
        }
        key
    }

    fn redraw(&mut self) {
        if self.fullscreen {
            return;
        }
        let s = self.scale;
        let win_h = self.win_h() as f32;
        let bottom = win_h - self.s(MARGIN);
        let top = bottom - self.s(DOCK_H);
        let snap = self.status.lock().map(|g| g.clone()).unwrap_or_default();
        let fg_app = self.apps.iter().position(|a| a.windows.iter().any(|w| w.hwnd == self.foreground));
        let tray_icons = tray::icons();

        // Pre-load bitmaps (needs &mut self) before drawing.
        for i in 0..self.apps.len() {
            self.ensure_icon(i);
        }
        for ic in &tray_icons {
            let key = format!("tray:{:?}:{}", ic.key, ic.serial);
            if !self.r.has_bitmap(&key) {
                self.r.forget_bitmaps_with_prefix(&format!("tray:{:?}:", ic.key));
                match ic.hicon {
                    Some(h) => {
                        self.r.load_hicon(&key, h);
                    }
                    None => self.r.mark_missing(&key),
                }
            }
        }

        self.r.begin();
        let r = &mut self.r;
        r.fill_round(rf(self.dock_l, top, self.dock_r, bottom), 16.0 * s, Color(0.11, 0.11, 0.13, 0.78));
        r.stroke_round(rf(self.dock_l + 0.5, top + 0.5, self.dock_r - 0.5, bottom - 0.5), 16.0 * s, Color(1.0, 1.0, 1.0, 0.14), 1.0);

        for (idx, it) in self.items.iter().enumerate() {
            let hovered = self.hover == Some(idx);
            let (l, t, rr, b) = (it.l, it.t, it.r, it.b);
            let cx = (l + rr) / 2.0;
            match &it.kind {
                Kind::Start => {
                    if hovered {
                        r.fill_round(rf(l, t, rr, b), 10.0 * s, Color(1.0, 1.0, 1.0, 0.12));
                    }
                    let q = 10.0 * s;
                    let g = 1.5 * s;
                    let cy = (t + b) / 2.0;
                    let c = Color(0.38, 0.69, 1.0, 1.0);
                    r.fill_rect(rf(cx - q - g / 2.0, cy - q - g / 2.0, cx - g / 2.0, cy - g / 2.0), c);
                    r.fill_rect(rf(cx + g / 2.0, cy - q - g / 2.0, cx + q + g / 2.0, cy - g / 2.0), c);
                    r.fill_rect(rf(cx - q - g / 2.0, cy + g / 2.0, cx - g / 2.0, cy + q + g / 2.0), c);
                    r.fill_rect(rf(cx + g / 2.0, cy + g / 2.0, cx + q + g / 2.0, cy + q + g / 2.0), c);
                }
                Kind::App(i) => {
                    let a = &self.apps[*i];
                    let grow = if hovered { 6.0 * s } else { 0.0 };
                    let dest = rf(l - grow / 2.0, t - grow, rr + grow / 2.0, b);
                    let key = format!("app:{}", a.id);
                    match r.bitmap(&key) {
                        Some(bmp) => r.draw_bitmap(&bmp, dest, 1.0),
                        None => {
                            r.fill_round(dest, 10.0 * s, Color(0.3, 0.33, 0.4, 1.0));
                            let letter: String = a.name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
                            r.text(&letter, dest, 22.0 * s, true, 0, Color(1.0, 1.0, 1.0, 1.0));
                        }
                    }
                    if !a.windows.is_empty() {
                        let attention = a.windows.iter().any(|w| self.flashing.contains(&(w.hwnd.0 as isize)));
                        let only_other_desktop = a.windows.iter().all(|w| w.other_desktop);
                        let active = fg_app == Some(*i);
                        let dy = bottom - 5.0 * s;
                        let c = if attention {
                            Color(1.0, 0.6, 0.1, 1.0)
                        } else if only_other_desktop {
                            Color(1.0, 1.0, 1.0, 0.35)
                        } else {
                            Color(1.0, 1.0, 1.0, if active { 1.0 } else { 0.7 })
                        };
                        if active {
                            r.fill_round(rf(cx - 7.0 * s, dy - 1.5 * s, cx + 7.0 * s, dy + 1.5 * s), 1.5 * s, c);
                        } else {
                            r.fill_circle(cx, dy, 2.0 * s, c);
                        }
                        if a.windows.iter().any(|w| w.hung) {
                            r.fill_circle(rr - 4.0 * s, t + 4.0 * s, 4.0 * s, Color(0.9, 0.2, 0.2, 1.0));
                        }
                    }
                }
                Kind::Sep => r.fill_rect(rf(l, t, rr, b), Color(1.0, 1.0, 1.0, 0.22)),
                Kind::Tray(k) => {
                    if hovered {
                        r.fill_round(rf(l + 1.0, t + 1.0, rr - 1.0, b - 1.0), 6.0 * s, Color(1.0, 1.0, 1.0, 0.14));
                    }
                    if let Some(ic) = tray_icons.iter().find(|i| i.key == *k) {
                        let key = format!("tray:{:?}:{}", ic.key, ic.serial);
                        let sz = TRAY_ICON * s;
                        let (cx, cy) = ((l + rr) / 2.0, (t + b) / 2.0);
                        if let Some(bmp) = r.bitmap(&key) {
                            r.draw_bitmap(&bmp, rf(cx - sz / 2.0, cy - sz / 2.0, cx + sz / 2.0, cy + sz / 2.0), 1.0);
                        }
                    }
                }
                Kind::Volume | Kind::Network | Kind::Battery => {
                    if hovered {
                        r.fill_round(rf(l, t + 8.0 * s, rr, b - 8.0 * s), 6.0 * s, Color(1.0, 1.0, 1.0, 0.12));
                    }
                    let (glyph, alpha) = match it.kind {
                        Kind::Volume => match snap.volume {
                            Some((_, true)) => ("\u{E74F}", 1.0),
                            Some((v, _)) if v == 0 => ("\u{E992}", 1.0),
                            Some((v, _)) if v < 34 => ("\u{E993}", 1.0),
                            Some((v, _)) if v < 67 => ("\u{E994}", 1.0),
                            _ => ("\u{E995}", 1.0),
                        },
                        Kind::Network => match snap.net {
                            Net::Wifi => ("\u{E701}", 1.0),
                            Net::Ethernet => ("\u{E839}", 1.0),
                            Net::NoInternet => ("\u{E839}", 0.45),
                            Net::Offline => ("\u{E839}", 0.25),
                        },
                        _ => ("\u{E83F}", 1.0),
                    };
                    if let (Kind::Battery, Some((pct, _))) = (&it.kind, snap.battery) {
                        r.text(&format!("{pct}%"), rf(l, t, rr, b), 12.0 * s, false, 0, Color(1.0, 1.0, 1.0, 0.95));
                    } else {
                        r.text(glyph, rf(l, t, rr, b), 16.0 * s, false, 1, Color(1.0, 1.0, 1.0, 0.95 * alpha));
                    }
                }
                Kind::Clock => {
                    if hovered {
                        r.fill_round(rf(l, t + 4.0 * s, rr, b - 4.0 * s), 6.0 * s, Color(1.0, 1.0, 1.0, 0.12));
                    }
                    let mid = (t + b) / 2.0;
                    r.text(&snap.time, rf(l, mid - 20.0 * s, rr, mid), 14.0 * s, true, 0, Color(1.0, 1.0, 1.0, 1.0));
                    r.text(&snap.date, rf(l, mid, rr, mid + 18.0 * s), 12.0 * s, false, 0, Color(1.0, 1.0, 1.0, 0.75));
                }
            }
        }

        // Hover label, macOS style, above the item.
        if let Some(idx) = self.hover {
            if let Some(it) = self.items.get(idx) {
                let label = match &it.kind {
                    Kind::Start => "Start".to_string(),
                    Kind::App(i) => {
                        let a = &self.apps[*i];
                        match a.windows.len() {
                            0 | 1 => a.name.clone(),
                            n => format!("{} ({n} windows)", a.name),
                        }
                    }
                    Kind::Tray(k) => tray_icons.iter().find(|i| i.key == *k).map(|i| i.tip.replace(['\r', '\n'], " ")).unwrap_or_default(),
                    Kind::Volume => match snap.volume {
                        Some((v, m)) => format!("Volume {v}%{}  (scroll to change)", if m { ", muted" } else { "" }),
                        None => String::new(),
                    },
                    Kind::Network => match snap.net {
                        Net::Wifi => "Wi-Fi: connected".into(),
                        Net::Ethernet => "Ethernet: connected".into(),
                        Net::NoInternet => "Connected, no internet".into(),
                        Net::Offline => "Not connected".into(),
                    },
                    Kind::Battery => snap.battery.map(|(p, c)| format!("Battery {p}%{}", if c { ", plugged in" } else { "" })).unwrap_or_default(),
                    Kind::Clock => snap.long_date.clone(),
                    Kind::Sep => String::new(),
                };
                if !label.is_empty() {
                    let fs = 12.5 * s;
                    let tw = r.measure(&label, fs, false).min(520.0 * s);
                    let cx = (it.l + it.r) / 2.0;
                    let w = tw + 20.0 * s;
                    let h = 26.0 * s;
                    let win_w = (self.win.right - self.win.left) as f32;
                    let l = (cx - w / 2.0).clamp(4.0, win_w - w - 4.0);
                    let b = top - 8.0 * s;
                    r.fill_round(rf(l, b - h, l + w, b), 7.0 * s, Color(0.12, 0.12, 0.14, 0.94));
                    r.stroke_round(rf(l + 0.5, b - h + 0.5, l + w - 0.5, b - 0.5), 7.0 * s, Color(1.0, 1.0, 1.0, 0.12), 1.0);
                    r.text(&label, rf(l + 10.0 * s, b - h, l + w - 10.0 * s, b), fs, false, 0, Color(1.0, 1.0, 1.0, 1.0));
                }
            }
        }
        self.r.present(self.hwnd, POINT { x: self.win.left, y: self.win.top });
    }

    fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = (x as f32, y as f32);
        let win_h = self.win_h() as f32;
        let bottom = win_h - self.s(MARGIN);
        let top = bottom - self.s(DOCK_H);
        if y < top || y > bottom || x < self.dock_l || x > self.dock_r {
            return None;
        }
        self.items.iter().position(|it| {
            let tall = !matches!(it.kind, Kind::Tray(_));
            let (t, b) = if tall { (top, bottom) } else { (it.t, it.b) };
            x >= it.l && x < it.r && y >= t && y < b && it.kind != Kind::Sep
        })
    }

    fn screen_anchor(&self, idx: usize) -> POINT {
        let it = &self.items[idx];
        let top = self.win_h() as f32 - self.s(MARGIN) - self.s(DOCK_H);
        POINT { x: self.win.left + ((it.l + it.r) / 2.0) as i32, y: self.win.top + top as i32 - 4 }
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) -> Action {
        if !self.tracking {
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking = true;
        }
        let h = self.hit(x, y);
        if h == self.hover {
            return Action::None;
        }
        self.hover = h;
        self.redraw();
        if let Some(Kind::Tray(k)) = h.map(|i| self.items[i].kind.clone()) {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            return Action::Tray(k, TrayMouse::Move, pt);
        }
        Action::None
    }

    fn on_click(&mut self, x: i32, y: i32, button: u32, wheel: i32) -> Action {
        let Some(idx) = self.hit(x, y) else {
            if button == WM_RBUTTONUP {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                return Action::Menu(self.dock_menu(), pt);
            }
            return Action::None;
        };
        let kind = self.items[idx].kind.clone();
        if let Kind::Tray(k) = &kind {
            let it = &self.items[idx];
            log!("dock: tray click at {x},{y} hit item {idx} {k:?} l={} t={} r={} b={}", it.l, it.t, it.r, it.b);
        }
        let anchor = self.screen_anchor(idx);
        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        match (kind, button) {
            (Kind::Start, WM_LBUTTONUP) => Action::Run(status::open_start_menu),
            (Kind::Start, WM_RBUTTONUP) => Action::Menu(self.dock_menu(), anchor),
            (Kind::App(i), WM_LBUTTONUP) => self.click_app(i, anchor),
            (Kind::App(i), WM_MBUTTONUP) => self.apps[i].launch_target().map(Action::Launch).unwrap_or(Action::None),
            (Kind::App(i), WM_RBUTTONUP) => Action::Menu(self.app_menu(i), anchor),
            (Kind::Tray(k), WM_LBUTTONUP) => Action::Tray(k, TrayMouse::Left, cursor),
            (Kind::Tray(k), WM_LBUTTONDBLCLK) => Action::Tray(k, TrayMouse::Double, cursor),
            (Kind::Tray(k), WM_RBUTTONUP) => Action::Tray(k, TrayMouse::Right, cursor),
            (Kind::Tray(k), WM_MBUTTONUP) => Action::Tray(k, TrayMouse::Middle, cursor),
            (Kind::Volume, WM_MOUSEWHEEL) => {
                status::adjust_volume(&self.status, 0.02 * (wheel as f32 / 120.0));
                Action::Redraw
            }
            (Kind::Volume, WM_MBUTTONUP) => {
                status::toggle_mute(&self.status);
                Action::Redraw
            }
            (Kind::Volume | Kind::Network | Kind::Battery, WM_LBUTTONUP) => Action::Run(status::open_quick_settings),
            (Kind::Volume, WM_RBUTTONUP) => Action::Menu(
                vec![
                    entry("Mute / unmute", Cmd::Mute),
                    entry("Sound settings", Cmd::Run(status::open_sound_settings)),
                    entry("Volume mixer", Cmd::Launch("ms-settings:apps-volume".into())),
                    sep(),
                    entry("Quick Settings", Cmd::Run(status::open_quick_settings)),
                ],
                anchor,
            ),
            (Kind::Network, WM_RBUTTONUP) => Action::Menu(
                vec![
                    entry("Network settings", Cmd::Run(status::open_network_settings)),
                    entry("Quick Settings", Cmd::Run(status::open_quick_settings)),
                ],
                anchor,
            ),
            (Kind::Clock, WM_LBUTTONUP) => Action::Run(status::open_notification_center),
            (Kind::Clock, WM_RBUTTONUP) => Action::Menu(
                vec![
                    entry("Notifications and calendar", Cmd::Run(status::open_notification_center)),
                    entry("Date and time settings", Cmd::Launch("ms-settings:dateandtime".into())),
                ],
                anchor,
            ),
            _ => Action::None,
        }
    }

    fn click_app(&mut self, i: usize, anchor: POINT) -> Action {
        let a = &self.apps[i];
        let here: Vec<&WinInfo> = a.windows.iter().filter(|w| !w.other_desktop).collect();
        if a.windows.is_empty() {
            return a.launch_target().map(Action::Launch).unwrap_or(Action::None);
        }
        if here.is_empty() {
            // Only on other virtual desktops: activating switches desktop.
            return Action::Activate(a.windows[0].hwnd);
        }
        let fg_here = here.iter().any(|w| w.hwnd == self.foreground);
        if here.len() == 1 {
            let w = here[0];
            if fg_here && !w.minimized {
                return Action::Minimize(w.hwnd);
            }
            return Action::Activate(w.hwnd);
        }
        if fg_here {
            // Already in front: let the user pick a window.
            return Action::Menu(self.window_entries(i), anchor);
        }
        Action::Activate(here[0].hwnd)
    }

    fn window_entries(&self, i: usize) -> Vec<Entry> {
        self.apps[i]
            .windows
            .iter()
            .map(|w| {
                let mut t = if w.title.is_empty() { self.apps[i].name.clone() } else { w.title.clone() };
                if t.chars().count() > 70 {
                    t = t.chars().take(69).collect::<String>() + "…";
                }
                if w.minimized {
                    t.push_str("  (minimized)");
                }
                if w.other_desktop {
                    t.push_str("  (other desktop)");
                }
                if w.hung {
                    t.push_str("  (not responding)");
                }
                Entry { text: t, cmd: Some(Cmd::Activate(w.hwnd)), checked: w.hwnd == self.foreground }
            })
            .collect()
    }

    fn app_menu(&self, i: usize) -> Vec<Entry> {
        let a = &self.apps[i];
        let mut v = self.window_entries(i);
        if !v.is_empty() {
            v.push(sep());
        }
        if let Some(t) = a.launch_target() {
            v.push(entry(if a.windows.is_empty() { "Open" } else { "New window" }, Cmd::Launch(t)));
        }
        match &a.pin {
            Some(p) => v.push(entry("Unpin from dock", Cmd::Unpin(p.entry.clone()))),
            None => {
                if let Some(e) = a.pin_entry() {
                    v.push(entry("Pin to dock", Cmd::Pin(e)));
                }
            }
        }
        match a.windows.len() {
            0 => {}
            1 => v.push(entry("Close window", Cmd::Close(a.windows[0].hwnd))),
            n => v.push(entry(format!("Close all {n} windows"), Cmd::CloseAll(a.windows.iter().map(|w| w.hwnd).collect()))),
        }
        v
    }

    fn dock_menu(&self) -> Vec<Entry> {
        vec![
            entry("Start menu", Cmd::Run(status::open_start_menu)),
            entry("Quick Settings  (Win+A)", Cmd::Run(status::open_quick_settings)),
            entry("Notifications and calendar  (Win+N)", Cmd::Run(status::open_notification_center)),
            entry("Quick Settings via ms-actioncenter: URI", Cmd::Run(|| {
                status::open_quick_settings_uri();
            })),
            entry("Notification center via ms-actioncenter: URI", Cmd::Run(|| {
                status::open_notification_center_uri();
            })),
            entry("Task Manager", Cmd::Launch("taskmgr.exe".into())),
            sep(),
            entry(
                if self.taskbar.is_some() { "Quit dock and restore the taskbar" } else { "Quit dock" },
                Cmd::Quit,
            ),
        ]
    }

    fn on_explorer_restart_check(&mut self) {
        let now = taskbar::explorer_primary_taskbar().unwrap_or_default();
        if now != self.explorer_tray && !now.is_invalid() {
            log!("dock: explorer restarted (taskbar {:x} -> {:x})", self.explorer_tray.0 as usize, now.0 as usize);
            self.explorer_tray = now;
            if let Some(t) = &self.taskbar {
                t.rehide();
            }
            // Explorer forgot our appbar; and apps re-added their icons to whichever
            // Shell_TrayWnd was first, so take the top spot back and ask them again.
            self.register_appbar();
            if self.tray_on {
                tray::reassert_topmost();
                unsafe { SetTimer(Some(self.hwnd), TIMER_REBROADCAST, 1500, None) };
            }
        }
    }

    fn on_shell_hook(&mut self, code: usize, h: HWND) {
        match code {
            HSHELL_FLASH => {
                if h != unsafe { GetForegroundWindow() } {
                    self.flashing.insert(h.0 as isize);
                    log!("dock: {:x} wants attention", h.0 as usize);
                    self.redraw();
                }
            }
            c if c == HSHELL_WINDOWACTIVATED as usize || c == HSHELL_RUDEAPPACTIVATED => {
                self.flashing.remove(&(h.0 as isize));
                mark_dirty();
            }
            HSHELL_REDRAW => mark_dirty(),
            _ => mark_dirty(),
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let action = match msg {
        WM_APP_DIRTY => {
            DIRTY_POSTED.store(false, Ordering::SeqCst);
            if !REFRESH_PENDING.get() {
                REFRESH_PENDING.set(true);
                unsafe { SetTimer(Some(hwnd), TIMER_REFRESH, 40, None) };
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_REFRESH => {
                    if with_dock(|d| d.refresh_windows(false)).is_some() {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_REFRESH);
                        }
                        REFRESH_PENDING.set(false);
                    }
                }
                TIMER_SLOW => {
                    let pruned = tray::prune_dead();
                    with_dock(|d| {
                        if HIDING_TASKBAR.load(Ordering::SeqCst) {
                            for h in taskbar::explorer_taskbars() {
                                if unsafe { IsWindowVisible(h).as_bool() } {
                                    log!("taskbar: found {} visible on the safety check, hiding", class_name(h));
                                    taskbar::hide_window(h);
                                }
                            }
                        }
                        d.on_explorer_restart_check();
                        if pruned {
                            d.layout();
                        }
                        d.refresh_windows(pruned);
                    });
                }
                TIMER_RELAYOUT => {
                    if with_dock(|d| {
                        d.layout();
                        d.redraw();
                    })
                    .is_some()
                    {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_RELAYOUT);
                        }
                    }
                }
                TIMER_INPUT_RETRY => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_INPUT_RETRY);
                    }
                    let queued = DEFERRED.with(|d| std::mem::take(&mut *d.borrow_mut()));
                    for (m, w, l) in queued {
                        unsafe { wndproc(hwnd, m, w, l) };
                    }
                }
                TIMER_REBROADCAST => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_REBROADCAST);
                    }
                    tray::reassert_topmost();
                    tray::broadcast_taskbar_created();
                }
                _ => {}
            }
            return LRESULT(0);
        }
        tray::WM_APP_TRAY_CHANGED | status::WM_APP_STATUS => {
            if with_dock(|d| {
                d.layout();
                d.redraw();
            })
            .is_none()
            {
                // Busy (re-entered): relayout shortly instead of keeping a stale layout.
                unsafe { SetTimer(Some(hwnd), TIMER_RELAYOUT, 30, None) };
            }
            return LRESULT(0);
        }
        WM_APP_APPBAR => {
            match wp.0 as u32 {
                ABN_POSCHANGED => {
                    with_dock(|d| {
                        d.set_appbar_pos();
                        d.layout();
                        d.redraw();
                    });
                }
                ABN_FULLSCREENAPP => {
                    let full = lp.0 != 0;
                    with_dock(|d| {
                        if d.fullscreen != full {
                            d.fullscreen = full;
                            log!("dock: fullscreen app {}", if full { "opened, hiding" } else { "closed, showing" });
                            unsafe {
                                let _ = ShowWindow(hwnd, if full { SW_HIDE } else { SW_SHOWNOACTIVATE });
                            }
                            if !full {
                                d.place_window();
                                d.redraw();
                            }
                        }
                    });
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => with_dock(|d| d.on_mouse_move(get_x_lparam(lp.0), get_y_lparam(lp.0))).unwrap_or(Action::None),
        WM_MOUSELEAVE => {
            with_dock(|d| {
                d.tracking = false;
                if d.hover.is_some() {
                    d.hover = None;
                    d.redraw();
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
            match with_dock(|d| d.on_click(get_x_lparam(lp.0), get_y_lparam(lp.0), msg, 0)) {
                Some(a) => a,
                None => return defer_input(hwnd, msg, wp, lp),
            }
        }
        WM_MOUSEWHEEL => {
            // Wheel coordinates are screen-relative.
            let delta = hiword(wp.0) as i16 as i32;
            let a = with_dock(|d| {
                let x = get_x_lparam(lp.0) - d.win.left;
                let y = get_y_lparam(lp.0) - d.win.top;
                d.on_click(x, y, WM_MOUSEWHEEL, delta)
            });
            match a {
                Some(a) => a,
                None => return defer_input(hwnd, msg, wp, lp),
            }
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_DPICHANGED => {
            let dpi = loword(wp.0) as f32;
            with_dock(|d| {
                d.scale = dpi / 96.0;
                d.r.forget_bitmaps_with_prefix("app:");
                d.set_appbar_pos();
                d.layout();
                d.redraw();
            });
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            with_dock(|d| {
                d.set_appbar_pos();
                d.layout();
                d.redraw();
                if let Some(t) = &d.taskbar {
                    t.rehide();
                }
            });
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        WM_QUERYENDSESSION => return LRESULT(1),
        WM_ENDSESSION => {
            if wp.0 != 0 {
                shutdown();
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            shutdown();
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        m => {
            let (shellhook, created) = with_dock(|d| (d.shellhook_msg, d.taskbar_created_msg)).unwrap_or((0, 0));
            if m != 0 && m == shellhook {
                let h = HWND(lp.0 as _);
                with_dock(|d| d.on_shell_hook(wp.0 & 0xffff, h));
                return LRESULT(0);
            }
            if m != 0 && m == created {
                with_dock(|d| d.on_explorer_restart_check());
                return LRESULT(0);
            }
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
    };
    perform(hwnd, action);
    LRESULT(0)
}
