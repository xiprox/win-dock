//! The dock window: layout, input, menus, and the glue between the subsystems. Drawing and
//! animation live in scene.rs (Windows.UI.Composition).
//!
//! Two windows, both see-through (WS_EX_NOREDIRECTIONBITMAP, so anything without a visual
//! is transparent):
//!  * the dock window covers exactly the band the dock reserves as an appbar, so it never
//!    sits on top of other apps' content;
//!  * a thin overlay window just above it carries the hover labels, and is only shown
//!    while the cursor is on the dock.
//!
//! Live updates come from WinEvent hooks, the shell hook (HSHELL_FLASH for attention) and a
//! 2-second safety timer, funnelled into one debounced re-enumeration.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{CreateRectRgn, GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, SetWindowRgn};
use windows::Win32::Storage::EnhancedStorage::PKEY_FileDescription;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, ReleaseCapture, SendInput, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VIRTUAL_KEY, VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RWIN,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::log;
use crate::menu::{self, MenuItem};
use crate::pins::{self, Pin};
use crate::scene::{Badge, Content, Indicator, ItemSpec, Scene};
use crate::settings::{self, Settings};
use crate::status::{self, Net};
use crate::taskbar::{self, TaskbarHider};
use crate::tray::{self, IconKey, TrayMouse};
use crate::util::{class_name, from_pwstr, get_x_lparam, get_y_lparam, hiword, loword, wide};
use crate::winlist::{self, WinInfo};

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
const TIMER_LABEL_HIDE: usize = 15;
const TIMER_PREVIEW_SHOW: usize = 16;
const TIMER_PREVIEW_HIDE: usize = 17;
/// Previews open on hover intent: once the cursor settles on an app (stays within a few
/// pixels for PREVIEW_SETTLE_MS), so a deliberate stop opens one almost at once while passing
/// over never does; after PREVIEW_DELAY_MS on the same app in any case. In the strip below the
/// icons, where the cursor sits pinned after a fling to the screen edge (to reveal an
/// auto-hidden dock), only the longer delay counts.
const PREVIEW_DELAY_MS: u32 = 350;
const PREVIEW_SETTLE_MS: u32 = 80;
const TIMER_PREVIEW_SETTLE: usize = 23;
/// Auto-hide: checks every 100 ms whether the revealed dock can slide away.
const TIMER_AUTOHIDE: usize = 18;
/// Auto-hide: the slide-out is over, shrink the mouse area to the screen-edge strip.
const TIMER_CONCEALED: usize = 19;
/// Logs the work area a moment after the appbar changed (it can update late).
const TIMER_WORKAREA_LOG: usize = 20;
/// The bar finished gliding narrower: shrink the mouse area to match.
const TIMER_REGION: usize = 21;
/// Once, after start: "TaskbarButtonCreated" to the windows in the dock, so apps send their
/// badges and progress again (they went to explorer before our taskband existed). It's what
/// they get when explorer restarts.
const TIMER_BUTTONS_CREATED: usize = 22;
/// Opens Start a moment after a tap of the Windows key.
const TIMER_START_KEY: usize = 24;
/// Lets held keys out if Start never took the keyboard.
const TIMER_KEY_CAPTURE: usize = 25;
/// Start closed from the dock over a fullscreen app: the dock stays up over it (a peek, to see
/// the time and the tray), checked every 50 ms. It ends at a key or a click in the app, or
/// after PEEK_IDLE_TICKS with the cursor away from the dock and nothing of it open.
const TIMER_PEEK: usize = 26;
const PEEK_IDLE_TICKS: u32 = 100;
/// The peek is over and the dock has slid away: it hides for the fullscreen app now.
const TIMER_PEEK_GONE: usize = 27;
/// From the keyboard hook: a key went down during a peek.
const WM_APP_PEEK_END: u32 = WM_APP + 11;
/// From the WinEvent hook: another window came to the front (wParam: it).
const WM_APP_FOREGROUND: u32 = WM_APP + 12;
/// While Task View is open: every 100 ms, the dock checks it's still above it.
const TIMER_TASK_VIEW: usize = 28;
/// The z-order bands of ordinary windows and of Task View (taskband::set_band).
const BAND_DESKTOP: u32 = 1;
const BAND_TASK_VIEW: u32 = 5;
const HSHELL_RUDEAPPACTIVATED: usize = 0x8004;
const HSHELL_FLASH: usize = 0x8006;
const HSHELL_REDRAW: usize = 6;

// Logical sizes (multiplied by the DPI scale). The app icon size is a setting
// (settings.icon, 40 by default), changed by dragging the dock's top edge.
const PAD_TOP: f32 = 12.0;
const PAD_BOTTOM: f32 = 10.0; // room for the running indicator
/// Height of the status items (network, volume, clock): fixed, whatever the icon size.
const STATUS_H: f32 = 40.0;
/// The strip along the bar's top edge that resizes the dock.
const RESIZE_GRIP: f32 = 5.0;
const SIDE: f32 = 14.0;
const GAP: f32 = 14.0;
const MARGIN: f32 = 8.0;
const LABEL_BAND: f32 = 46.0;
const TRAY_CELL: f32 = 26.0;
const STATUS_CELL: f32 = 34.0;
/// Growth of the hovered app icon. Off (1.0): the icon light is the hover feedback.
/// Above 1.0 brings growth back (1.06 was "just a touch"); a candidate for settings.
const HOVER_SCALE: f32 = 1.0;

/// Exact pixel size of the Start logo: two squares and a gap, so it never lands on a
/// half pixel.
pub fn start_logo_px(scale: f32) -> f32 {
    let (sq, gap) = start_logo_parts(scale);
    sq * 2.0 + gap
}

pub fn start_logo_parts(scale: f32) -> (f32, f32) {
    ((9.0 * scale).round().max(4.0), (2.0 * scale).round().max(1.0))
}

static DOCK_HWND: AtomicIsize = AtomicIsize::new(0);
/// The window of the hover labels, above the bar.
static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);
static DIRTY_POSTED: AtomicBool = AtomicBool::new(false);
static HIDING_TASKBAR: AtomicBool = AtomicBool::new(false);
/// A peek is on (Dock::peek), for the keyboard hook.
static PEEKING: AtomicBool = AtomicBool::new(false);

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
    Overflow,
    Volume,
    Network,
    Battery,
    Clock,
    /// Start's search field and power button, while the dock is a search bar.
    Search,
    Power,
}

/// An app icon being dragged to a new place, or a tray icon being dragged to the overflow.
struct Drag {
    id: String,
    app: usize,
    start_x: i32,
    start_y: i32,
    active: bool,
    tray: Option<IconKey>,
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
    /// Launch elevated (UAC prompt), like "Terminal (Admin)".
    Elevate(String),
    Mute,
    ToggleAutohide,
    ToggleLock,
    ToggleAutostart,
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
    /// Ctrl+right-click on a tray icon: move it between the dock and the overflow.
    TrayPlacement(IconKey, bool, POINT),
    Overflow(POINT),
    Mixer(POINT),
    Calendar(POINT),
    Run(fn()),
    /// Opens Start (the dock becomes a search bar), or closes it; true when the Windows key
    /// did it.
    Start(bool),
    /// Start's power button: its menu.
    Power(POINT),
}

struct Dock {
    hwnd: HWND,
    overlay: HWND,
    overlay_visible: bool,
    scene: Scene,
    scale: f32,
    mon: RECT,
    /// Bottom edge of the reserved band (normally the monitor bottom).
    bar_bottom: i32,
    win: RECT,
    pins: Vec<Pin>,
    apps: Vec<App>,
    running_order: Vec<String>,
    items: Vec<Item>,
    bar_l: f32,
    bar_r: f32,
    hover: Option<usize>,
    tracking: bool,
    /// Scene id of the item under a held mouse button (for the press effect).
    pressed: Option<String>,
    drag: Option<Drag>,
    /// Windows' per-icon "show on taskbar" flags (dock vs overflow).
    traycfg: crate::traycfg::Settings,
    /// Placement chosen in the dock for icons Windows has no entry for yet.
    placement_override: HashMap<IconKey, bool>,
    slow_ticks: u32,
    poke_msg: u32,
    /// Missing-icon recovery: attempts per process, and a pid -> exe cache.
    recover_attempts: HashMap<u32, (u32, Option<std::time::Instant>)>,
    pid_exe: HashMap<u32, Option<String>>,
    /// The app (index) the preview logic last saw hovered, to act on transitions only.
    preview_hover: Option<usize>,
    /// Where the cursor last moved noticeably, for hover intent (PREVIEW_SETTLE_MS).
    settle_pt: (i32, i32),
    /// A click on the hovered app: no preview for it until the cursor moves to another item.
    preview_blocked: bool,
    /// An overflow icon being dragged over the dock: shown dimmed where it would land, at
    /// this place among the dock's tray icons (the one nearest the cursor).
    tray_drop: Option<IconKey>,
    tray_drop_at: Option<usize>,
    /// The order of the tray icons, as arranged by dragging them.
    tray_order: crate::trayorder::TrayOrder,
    /// A dock tray icon being dragged to where a drop would send it to the overflow.
    tray_out: bool,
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
    settings: Settings,
    /// Auto-hide: whether the dock is up (always true with auto-hide off).
    revealed: bool,
    /// Auto-hide: consecutive 100 ms checks with the cursor away from the dock.
    away_ticks: u32,
    /// The window's current mouse area (window coordinates): the bar, or the edge strip.
    region: Option<(i32, i32, i32, i32)>,
    /// Auto-hide: conceal() started the slide-out and it hasn't finished yet.
    sliding_out: bool,
    /// A top-edge resize in progress: the cursor's screen y and the icon size at the start.
    resize: Option<(i32, f32)>,
    /// Something pinnable is being dragged over the dock: the pin index where it would
    /// land (a gap opens there).
    pin_drop: Option<usize>,
    /// Registered as an appbar (reserving its band): yes, unless auto-hide is on.
    appbar: bool,
    /// Start is open: the bar is a search field (start.rs has the box above it).
    searching: bool,
    /// The bar's extent before it narrowed into the search bar: that whole width still takes
    /// clicks while Start is open, and a click there (where Start was, say) closes Start.
    search_span: Option<(f32, f32)>,
    /// The dock is staying up over a fullscreen app (TIMER_PEEK).
    peek: Option<Peek>,
    /// The peek is over and the dock is sliding away (TIMER_PEEK_GONE).
    peek_leaving: bool,
    /// Task View is open, and the dock shows above it.
    over_task_view: bool,
    /// Times it had to go back above Task View since it opened (TIMER_TASK_VIEW).
    task_view_lifts: u32,
    /// Start is being closed from the dock (the Windows key again, a click on the bar): over a
    /// fullscreen app, a peek follows.
    peek_asked: bool,
    /// The last fullscreen change that came while the dock stayed up, applied when it can go.
    held_full: Option<bool>,
}

#[derive(Clone, Copy, Default)]
struct Peek {
    ticks: u32,
    /// Checks in a row with the cursor away and nothing of the dock open.
    idle: u32,
}

fn register_class(name: PCWSTR, proc: WNDPROC, hinst: HINSTANCE) {
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: proc,
        hInstance: hinst,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: name,
        ..Default::default()
    };
    unsafe { RegisterClassExW(&wc) };
}

fn create_surface_window(class: PCWSTR, hinst: HINSTANCE, r: RECT) -> HWND {
    unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class,
            w!("win-dock"),
            WS_POPUP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("create dock window")
    }
}

pub fn run(opts: Options) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        register_class(w!("WinDock"), Some(wndproc), hinst);
        register_class(w!("WinDockOverlay"), Some(overlay_proc), hinst);
        let mon = primary_monitor();
        let first = RECT { left: mon.left, top: mon.bottom - 80, right: mon.right, bottom: mon.bottom };
        let hwnd = create_surface_window(w!("WinDock"), hinst, first);
        let overlay = create_surface_window(w!("WinDockOverlay"), hinst, first);
        DOCK_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        OVERLAY_HWND.store(overlay.0 as isize, Ordering::SeqCst);
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;

        let taskbar_hider = if opts.hide_taskbar {
            HIDING_TASKBAR.store(true, Ordering::SeqCst);
            Some(TaskbarHider::hide())
        } else {
            None
        };

        let scene = Scene::new(hwnd, overlay, scale, (LABEL_BAND * scale).round()).expect("composition");
        let status = status::spawn(hwnd);
        let dock = Dock {
            hwnd,
            overlay,
            overlay_visible: false,
            scene,
            scale,
            mon,
            bar_bottom: mon.bottom,
            win: RECT::default(),
            pins: pins::load(),
            apps: Vec::new(),
            running_order: Vec::new(),
            items: Vec::new(),
            bar_l: 0.0,
            bar_r: 0.0,
            hover: None,
            tracking: false,
            pressed: None,
            drag: None,
            traycfg: crate::traycfg::Settings::load(),
            placement_override: HashMap::new(),
            slow_ticks: 0,
            poke_msg: RegisterWindowMessageW(w!("WinDockPoke")),
            recover_attempts: HashMap::new(),
            pid_exe: HashMap::new(),
            preview_hover: None,
            settle_pt: (i32::MIN, i32::MIN),
            preview_blocked: false,
            tray_drop: None,
            tray_drop_at: None,
            tray_order: crate::trayorder::TrayOrder::load(),
            tray_out: false,
            flashing: HashSet::new(),
            foreground: GetForegroundWindow(),
            status,
            taskbar: taskbar_hider,
            tray_on: opts.tray,
            vdm: Some(winlist::DesktopOracle::spawn()),
            explorer_tray: taskbar::explorer_primary_taskbar().unwrap_or_default(),
            fullscreen: false,
            shellhook_msg: RegisterWindowMessageW(w!("SHELLHOOK")),
            taskbar_created_msg: tray::taskbar_created_msg(),
            names: HashMap::new(),
            signature: String::new(),
            settings: Settings::load(),
            revealed: true,
            away_ticks: 0,
            region: None,
            sliding_out: false,
            resize: None,
            pin_drop: None,
            appbar: false,
            searching: false,
            search_span: None,
            peek: None,
            peek_leaving: false,
            over_task_view: false,
            task_view_lifts: 0,
            peek_asked: false,
            held_full: None,
        };
        let _ = ChangeWindowMessageFilterEx(hwnd, dock.taskbar_created_msg, MSGFLT_ALLOW, None);
        DOCK.with(|d| *d.borrow_mut() = Some(dock));

        with_dock(|d| {
            d.register_appbar();
            d.refresh_windows(true);
            if d.settings.autohide {
                // Up at start, then away once the cursor isn't on it.
                SetTimer(Some(hwnd), TIMER_AUTOHIDE, 50, None);
            }
        });
        if opts.tray {
            let host = with_dock(|d| d.bar_screen_rect()).unwrap_or_default();
            tray::start(hwnd, host, true);
            // ITaskbarList calls (badges, progress) come to us too, and go on to explorer.
            if let Some(band) = crate::taskband::start(hwnd) {
                tray::set_taskband(band);
                // And from apps that found explorer's taskband before we were here.
                crate::taskband::hook_explorer();
                SetTimer(Some(hwnd), TIMER_BUTTONS_CREATED, 2500, None);
            }
        }
        let _ = RegisterShellHookWindow(hwnd);
        crate::droptarget::register(hwnd);
        // Start's app list, read ahead so the first opening has it; and the Windows key
        // opens our Start, in place of the taskbar's.
        crate::apps::refresh(hwnd, crate::start::WM_APP_APPS);
        if opts.hide_taskbar {
            install_win_key_hook();
        }
        // Updates, for an installed copy (install.rs); and "Start with Windows" looked up (a
        // Run entry from an earlier version moves to a logon task).
        crate::install::start_checks(hwnd);
        std::thread::spawn(crate::autostart::refresh);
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
        // Visuals first, then the compositor's dispatcher queue, before the process exits.
        let dock = DOCK.with(|d| d.borrow_mut().take());
        if let Some(d) = dock {
            let Dock { scene, .. } = d;
            let Scene { g, .. } = scene;
            g.shutdown();
        }
    }
}

/// Puts everything back. Runs on WM_DESTROY (menu Quit, Ctrl+C, --quit, logoff).
fn shutdown() {
    let kb = WIN_KEY_HOOK.swap(0, Ordering::SeqCst);
    if kb != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(kb as _));
        }
    }
    HOOKS.with(|h| {
        for hook in h.borrow_mut().drain(..) {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    });
    let tray_on = with_dock(|d| d.tray_on).unwrap_or(false);
    if tray_on {
        // Everything we got was forwarded to explorer already; as insurance, have the
        // established icon owners re-add (they'll reach explorer once our window is gone,
        // so this is sent after stop() below). Collect them now, while we still know them.
        tray::reassert_topmost();
    }
    let owners = tray::established_owners();
    tray::stop();
    crate::taskband::stop();
    let taskbar = with_dock(|d| {
        crate::droptarget::revoke(d.hwnd);
        d.unregister_appbar();
        unsafe {
            let _ = DestroyWindow(d.overlay);
        }
        d.taskbar.take()
    })
    .flatten();
    HIDING_TASKBAR.store(false, Ordering::SeqCst);
    if let Some(mut t) = taskbar {
        t.restore();
    }
    if tray_on {
        // Explorer's tray is first in line again: have established apps re-add anything
        // it missed (not a system-wide broadcast: that can crash apps mid-startup).
        tray::send_taskbar_created_to(&owners);
    }
    log!("dock: shut down cleanly");
}

/// Called by the overflow pop-up while an icon is dragged: over the dock or not.
pub fn drop_hover(key: Option<IconKey>, pt: POINT) {
    with_dock(|d| d.set_tray_drop(key, pt));
}

/// The overflow pop-up's icons were rearranged by dragging: keep their new order.
pub fn overflow_arranged(keys: &[IconKey]) {
    with_dock(|d| {
        d.tray_order.arrange(keys);
        d.tray_order.save();
    });
}

/// The drop target: something pinnable is being dragged at screen point (x, y). Opens a
/// gap among the pinned apps where it would land. False if the dock can't take it now.
pub fn pin_drag_over(x: i32, y: i32) -> bool {
    with_dock(|d| {
        if d.settings.autohide && !d.revealed {
            d.reveal();
        }
        let _ = y;
        let at = d.pin_insert_index((x - d.win.left) as f32);
        if d.pin_drop != Some(at) {
            if d.pin_drop.is_none() {
                crate::preview::hide();
                d.hover = None;
                d.update_hover(None);
            }
            d.pin_drop = Some(at);
            d.layout();
            d.redraw();
        }
        true
    })
    .unwrap_or(false)
}

pub fn pin_drag_leave() {
    with_dock(|d| {
        if d.pin_drop.take().is_some() {
            d.layout();
            d.redraw();
        }
    });
}

/// Pins what was dropped, in order, where the gap was. Something already pinned moves.
pub fn pin_dropped(entries: Vec<String>) {
    with_dock(|d| {
        let mut at = d.pin_drop.take().unwrap_or(d.pins.len()).min(d.pins.len());
        for e in entries {
            let pin = pins::resolve(&e);
            let existing = d.pins.iter().position(|p| p.entry.eq_ignore_ascii_case(&e) || p.id() == pin.id());
            let pin = match existing {
                Some(i) => {
                    if i < at {
                        at -= 1;
                    }
                    d.pins.remove(i)
                }
                None => pin,
            };
            log!("dock: pinned {} at {at}", pin.name);
            d.pins.insert(at, pin);
            at += 1;
        }
        pins::save(&d.pins);
        d.refresh_windows(true);
    });
}

pub fn emergency_restore() {
    if HIDING_TASKBAR.swap(false, Ordering::SeqCst) {
        taskbar::restore_from_state_file();
    }
}

/// The dock's windows: the bar's, and its hover labels'.
pub fn windows() -> (HWND, HWND) {
    (HWND(DOCK_HWND.load(Ordering::SeqCst) as _), HWND(OVERLAY_HWND.load(Ordering::SeqCst) as _))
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

// ---- The Windows key ----------------------------------------------------------------------
//
// A tap of the Windows key on its own opens our Start; combinations (Win+E, Win+Shift+S...)
// work as usual. Windows opens its own Start when the key comes up with nothing pressed in
// between, so on a lone tap the hook holds the release back and replays it after an
// unassigned key (vkE8), the mask AutoHotkey uses: Windows sees a combination and stays out.

static WIN_KEY_HOOK: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// The Windows key is down, and whether another key went down meanwhile.
    static WIN_HELD: Cell<Option<bool>> = const { Cell::new(None) };
    /// Start is opening: keys typed meanwhile are held here (they'd go to the window that had
    /// the keyboard), and replayed once Start has it.
    static CAPTURE: RefCell<Option<Vec<KBDLLHOOKSTRUCT>>> = const { RefCell::new(None) };
}

/// Holds the keys typed from now until Start has the keyboard (`end_key_capture`), so typing
/// right after the Windows key or a click on Start isn't lost. Gives up after a second.
pub fn begin_key_capture() {
    if WIN_KEY_HOOK.load(Ordering::SeqCst) == 0 {
        return;
    }
    CAPTURE.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            *c = Some(Vec::new());
        }
    });
    let h = DOCK_HWND.load(Ordering::SeqCst);
    unsafe { SetTimer(Some(HWND(h as _)), TIMER_KEY_CAPTURE, 1000, None) };
}

/// Replays the held keys, in order, to whatever has the keyboard now (Start).
pub fn end_key_capture() {
    let Some(keys) = CAPTURE.with(|c| c.borrow_mut().take()) else { return };
    let h = DOCK_HWND.load(Ordering::SeqCst);
    unsafe {
        let _ = KillTimer(Some(HWND(h as _)), TIMER_KEY_CAPTURE);
    }
    if keys.is_empty() {
        return;
    }
    log!("dock: replaying {} key event(s) typed while Start opened", keys.len());
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|k| {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if k.flags.0 & LLKHF_UP.0 != 0 {
                flags |= KEYEVENTF_KEYUP;
            }
            if k.flags.0 & LLKHF_EXTENDED.0 != 0 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(k.vkCode as u16), wScan: k.scanCode as u16, dwFlags: flags, time: 0, dwExtraInfo: OUR_KEYS } },
            }
        })
        .collect();
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// dwExtraInfo of the key events the hook sends itself.
const OUR_KEYS: usize = 0x5D0C_4B45;
const VK_MASK: u16 = 0xE8;

fn install_win_key_hook() {
    unsafe {
        let hinst = GetModuleHandleW(None).ok().map(|h| HINSTANCE(h.0));
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(win_key_proc), hinst, 0) {
            Ok(h) => WIN_KEY_HOOK.store(h.0 as isize, Ordering::SeqCst),
            Err(e) => log!("dock: no Windows-key hook: {e}"),
        }
    }
}

fn send_keys(keys: &[(VIRTUAL_KEY, bool)]) {
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|&(vk, up)| {
            let mut flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
            if vk == VK_LWIN || vk == VK_RWIN {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: OUR_KEYS } } }
        })
        .collect();
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

unsafe extern "system" fn win_key_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lp.0 != 0 {
        let k = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        let vk = VIRTUAL_KEY(k.vkCode as u16);
        let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let is_win = vk == VK_LWIN || vk == VK_RWIN;
        if k.dwExtraInfo != OUR_KEYS && k.flags.0 & LLKHF_INJECTED.0 == 0 {
            if down && !is_win && PEEKING.load(Ordering::SeqCst) {
                // Back to the game: the dock can go.
                let h = DOCK_HWND.load(Ordering::SeqCst);
                unsafe {
                    let _ = PostMessageW(Some(HWND(h as _)), WM_APP_PEEK_END, WPARAM(0), LPARAM(0));
                }
            }
            // Start is opening: hold the key for it (the Windows key itself goes on, and
            // lets out what was held: a second tap closes Start).
            if !is_win {
                let held = CAPTURE.with(|c| {
                    let mut c = c.borrow_mut();
                    c.as_mut().map(|keys| keys.push(*k)).is_some()
                });
                if held {
                    return LRESULT(1);
                }
            } else {
                end_key_capture();
            }
        }
        if k.dwExtraInfo != OUR_KEYS {
            if is_win && down {
                if WIN_HELD.get().is_none() {
                    WIN_HELD.set(Some(false));
                }
            } else if is_win {
                let lone = WIN_HELD.take() == Some(false);
                let mouse = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|b| unsafe { GetAsyncKeyState(b.0 as i32) } < 0);
                if lone && !mouse {
                    send_keys(&[(VIRTUAL_KEY(VK_MASK), false), (VIRTUAL_KEY(VK_MASK), true), (vk, true)]);
                    // Opening Start (unless it's open, and this closes it): hold what's
                    // typed until it has the keyboard.
                    if !crate::start::is_open() {
                        begin_key_capture();
                    }
                    let h = DOCK_HWND.load(Ordering::SeqCst);
                    unsafe {
                        let _ = PostMessageW(Some(HWND(h as _)), crate::start::WM_APP_START_KEY, WPARAM(0), LPARAM(0));
                    }
                    return LRESULT(1);
                }
            } else if down && WIN_HELD.get().is_some() {
                WIN_HELD.set(Some(true));
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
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
        let h = DOCK_HWND.load(Ordering::SeqCst);
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_APP_FOREGROUND, WPARAM(hwnd.0 as usize), LPARAM(0));
        }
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

/// The graphics device can go away under the dock (the driver restarted or was updated, the
/// display setup changed): makes a new one, draws the dock again, and closes the pop-ups,
/// whose contents went blank.
fn check_graphics() {
    if with_dock(|d| d.renew_graphics()) == Some(true) {
        crate::start::close();
        menu::close();
        crate::preview::hide();
    }
}

/// Our own menu (menu.rs), drawn with the dock's compositor; runs modally like
/// TrackPopupMenu. `pt` is where the menu's bottom edge goes.
fn show_menu(_hwnd: HWND, entries: &[Entry], pt: POINT) -> Option<Cmd> {
    let (mut g, scale, mon) = with_dock(|d| (d.scene.g.clone(), d.scale, d.mon))?;
    let items: Vec<MenuItem> = entries
        .iter()
        .map(|e| MenuItem {
            text: e.text.clone(),
            enabled: e.cmd.is_some(),
            checked: e.checked,
            separator: e.cmd.is_none() && e.text.is_empty(),
        })
        .collect();
    let gap = (6.0 * scale).round() as i32;
    let idx = menu::show(&mut g, &items, POINT { x: pt.x, y: pt.y - gap }, scale, mon)?;
    entries.get(idx).and_then(|e| e.cmd.clone())
}

fn shell_open(target: &str) {
    let t = wide(target);
    log!("dock: launching {target}");
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

thread_local! {
    /// The pop-up that closed last, where it was anchored, and when.
    static LAST_CLOSED: Cell<Option<(u8, i32, std::time::Instant)>> = const { Cell::new(None) };
    /// When the last mouse button went down on the dock (a double-click's second press too).
    static LAST_PRESS: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

/// Clicking a pop-up's own icon closes it. Some pop-ups close as the button goes down
/// (the overflow watches clicks outside it), so that same click's release must not open it
/// again; the next click, however quick, does.
fn reopen_blocked(tag: u8, anchor_x: i32) -> bool {
    // A --poke isn't a click: nothing to tell apart.
    if crate::popup::PASSIVE.with(|p| p.get()) {
        return false;
    }
    let pressed = LAST_PRESS.get();
    // The overflow's outside-click hook sees the press before the dock's window does, so a
    // close up to 150 ms before the press message still belongs to that press.
    let slack = std::time::Duration::from_millis(150);
    LAST_CLOSED.get().is_some_and(|(t, x, at)| t == tag && x == anchor_x && pressed.is_some_and(|p| at + slack >= p))
}

fn note_closed(tag: u8, anchor_x: i32) {
    LAST_CLOSED.set(Some((tag, anchor_x, std::time::Instant::now())));
}

/// Runs an action outside the DOCK borrow: menus and ShellExecute pump messages.
fn perform(hwnd: HWND, action: Action) {
    if matches!(action, Action::Menu(..) | Action::Overflow(_) | Action::Mixer(_) | Action::Calendar(_) | Action::TrayPlacement(..)) {
        crate::preview::hide();
    }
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
        Action::Overflow(anchor) => {
            if reopen_blocked(1, anchor.x) {
                return;
            }
            let Some((mut g, scale, mon, icons)) = with_dock(|d| {
                d.hover = None;
                d.update_hover(None);
                (d.scene.g.clone(), d.scale, d.mon, d.hidden_icons())
            }) else {
                return;
            };
            let gap = (6.0 * scale).round() as i32;
            let drop_zone = with_dock(|d| d.win).unwrap_or_default();
            let chosen = crate::overflow::show(&mut g, &icons, POINT { x: anchor.x, y: anchor.y - gap }, scale, mon, drop_zone);
            note_closed(1, anchor.x);
            if let Some((c, icon)) = chosen.and_then(|c| icons.iter().find(|i| i.key == c.key).map(|i| (c, i))) {
                let mut cursor = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cursor);
                }
                // (Plain clicks are forwarded by the pop-up itself, before it closes.)
                if c.to_dock {
                    with_dock(|d| d.set_promoted(icon.key, true));
                } else if c.ctrl && c.mouse == TrayMouse::Right {
                    perform(hwnd, Action::TrayPlacement(icon.key, false, cursor));
                }
            }
        }
        Action::Mixer(anchor) => {
            if reopen_blocked(2, anchor.x) {
                return;
            }
            let Some((mut g, scale, mon)) = with_dock(|d| {
                d.hover = None;
                d.update_hover(None);
                (d.scene.g.clone(), d.scale, d.mon)
            }) else {
                return;
            };
            let gap = (6.0 * scale).round() as i32;
            crate::mixer::show(&mut g, POINT { x: anchor.x, y: anchor.y - gap }, scale, mon);
            note_closed(2, anchor.x);
            with_dock(|d| d.redraw());
        }
        Action::Calendar(anchor) => {
            if reopen_blocked(4, anchor.x) {
                return;
            }
            let Some((mut g, scale, mon)) = with_dock(|d| {
                d.hover = None;
                d.update_hover(None);
                (d.scene.g.clone(), d.scale, d.mon)
            }) else {
                return;
            };
            let gap = (6.0 * scale).round() as i32;
            crate::calendar::show(&mut g, POINT { x: anchor.x, y: anchor.y - gap }, scale, mon);
            note_closed(4, anchor.x);
        }
        Action::Start(by_key) => {
            if crate::start::is_open() {
                with_dock(|d| d.peek_asked = true);
                crate::start::close();
                return;
            }
            // Typing straight after the click shouldn't go to the window behind Start (not
            // for --poke, which never takes the keyboard).
            if !crate::popup::PASSIVE.with(|p| p.get()) {
                begin_key_capture();
            }
            let Some((mut g, scale, mon, bar, docked, over_full)) = with_dock(|d| {
                // Over a fullscreen app (the dock hidden for it, or peeking over it).
                let over_full = d.fullscreen || d.peek.is_some() || d.fullscreen_in_front();
                d.stop_peek();
                d.peek_asked = false;
                d.held_full = None;
                d.hover = None;
                d.update_hover(None);
                d.search_span = Some((d.bar_l, d.bar_r));
                d.searching = true;
                d.reveal();
                d.layout();
                d.scene.swift = true;
                if d.fullscreen {
                    // The search bar comes with Start, without waiting for the shell to say
                    // the fullscreen app isn't in front anymore.
                    d.set_fullscreen(false);
                } else {
                    d.redraw();
                }
                let bar = RECT {
                    left: d.win.left + d.bar_l as i32,
                    top: d.win.top,
                    right: d.win.left + d.bar_r as i32,
                    bottom: d.win.top + d.s(d.bar_h()) as i32,
                };
                let docked: Vec<String> = d.pins.iter().flat_map(|p| [Some(p.launch.clone()), p.target.clone()]).flatten().collect();
                (d.scene.g.clone(), d.scale, d.mon, bar, docked, over_full)
            }) else {
                return;
            };
            let picks = crate::start::show(&mut g, bar, scale, mon, hwnd, docked, by_key);
            with_dock(|d| {
                d.searching = false;
                d.search_span = None;
                // Closed from the dock (Windows key twice) over a fullscreen app: the dock
                // stays up a moment, the way the taskbar comes up with Windows' Start.
                if std::mem::take(&mut d.peek_asked) && over_full {
                    d.start_peek();
                } else if let Some(full) = d.held_full.take() {
                    d.set_fullscreen(full);
                }
                d.scene.swift = true;
                if !picks.is_empty() {
                    for p in &picks {
                        d.pins.push(pins::resolve(p));
                    }
                    pins::save(&d.pins);
                    d.refresh_windows(true);
                }
                d.layout();
                d.scene.swift = true;
                d.redraw();
            });
        }
        Action::Power(anchor) => {
            let entries = [
                entry("Lock", Cmd::Run(status::lock)),
                entry("Sleep", Cmd::Run(status::sleep)),
                entry("Restart", Cmd::Run(status::restart)),
                entry("Shut down", Cmd::Run(status::shut_down)),
                sep(),
                entry("Sign out", Cmd::Run(status::sign_out)),
            ];
            // Over Start, which stays open behind the menu (unless something is chosen).
            if let Some(cmd) = crate::start::hold(|| show_menu(hwnd, &entries, anchor)) {
                crate::start::close();
                run_cmd(hwnd, cmd);
            }
        }
        Action::TrayPlacement(key, in_dock, pt) => {
            let text = if in_dock { "Move to the overflow" } else { "Show in the dock" };
            if show_menu(hwnd, &[entry(text, Cmd::Run(|| {}))], pt).is_some() {
                with_dock(|d| d.set_promoted(key, !in_dock));
            }
        }
        Action::Menu(entries, pt) => {
            if reopen_blocked(3, pt.x) {
                return;
            }
            with_dock(|d| {
                d.hover = None;
                d.update_hover(None);
            });
            let cmd = show_menu(hwnd, &entries, pt);
            note_closed(3, pt.x);
            if let Some(cmd) = cmd {
                run_cmd(hwnd, cmd);
            }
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
        Cmd::Elevate(t) => {
            let t = wide(&t);
            log!("dock: launching elevated");
            unsafe {
                ShellExecuteW(None, w!("runas"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
            }
        }
        Cmd::Mute => {
            with_dock(|d| status::toggle_mute(&d.status));
        }
        Cmd::ToggleAutohide => {
            with_dock(|d| d.set_autohide(!d.settings.autohide));
        }
        Cmd::ToggleLock => {
            with_dock(|d| {
                d.settings.locked = !d.settings.locked;
                d.settings.save();
            });
        }
        Cmd::ToggleAutostart => crate::autostart::set(!crate::autostart::is_enabled()),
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

pub(crate) fn app_name(aumid: Option<&str>, exe: Option<&str>) -> Option<String> {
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

impl Dock {
    fn s(&self, v: f32) -> f32 {
        (v * self.scale).round()
    }

    /// App icon size, logical pixels.
    fn icon(&self) -> f32 {
        self.settings.icon
    }

    /// Bar height, logical pixels.
    fn bar_h(&self) -> f32 {
        self.icon() + PAD_TOP + PAD_BOTTOM
    }

    /// The dock window's height: the bar plus the gap below it.
    fn reserve_h(&self) -> i32 {
        self.s(self.bar_h() + MARGIN) as i32
    }

    /// The bar in screen coordinates (where the hidden fake taskbar window sits too).
    fn bar_screen_rect(&self) -> RECT {
        RECT { left: self.mon.left, top: self.bar_bottom - self.reserve_h(), right: self.mon.right, bottom: self.bar_bottom }
    }

    /// Reserves the dock's band as an appbar, so maximized windows stop above it. Not with
    /// auto-hide: then the dock takes no space (a zero-height appbar doesn't work: Windows
    /// keeps the old reservation), and it detects fullscreen apps itself.
    fn register_appbar(&mut self) {
        if !self.settings.autohide {
            let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, uCallbackMessage: WM_APP_APPBAR, ..Default::default() };
            let r = tray::explorer_first(|| unsafe { SHAppBarMessage(ABM_NEW, &mut abd) });
            log!("dock: appbar registered ({r})");
            self.appbar = true;
        }
        self.set_appbar_pos();
    }

    fn unregister_appbar(&mut self) {
        if !self.appbar {
            return;
        }
        let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, ..Default::default() };
        let r = tray::explorer_first(|| unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) });
        log!("dock: appbar removed ({r})");
        self.appbar = false;
    }

    fn set_appbar_pos(&mut self) {
        self.mon = primary_monitor();
        if self.appbar {
            let h = self.reserve_h();
            let mut abd = APPBARDATA {
                cbSize: size_of::<APPBARDATA>() as u32,
                hWnd: self.hwnd,
                uEdge: ABE_BOTTOM,
                rc: RECT { left: self.mon.left, top: self.mon.bottom - h, right: self.mon.right, bottom: self.mon.bottom },
                ..Default::default()
            };
            tray::explorer_first(|| unsafe {
                SHAppBarMessage(ABM_QUERYPOS, &mut abd);
                abd.rc.top = abd.rc.bottom - h;
                SHAppBarMessage(ABM_SETPOS, &mut abd);
            });
            self.bar_bottom = abd.rc.bottom;
        } else {
            self.bar_bottom = self.mon.bottom;
        }
        self.place_window();
        tray::set_host_rect(self.bar_screen_rect());
        tray::set_autohide(self.settings.autohide);
        log!(
            "dock: {}, work area bottom {}",
            if self.appbar { format!("reserving {} px", self.reserve_h()) } else { "reserving nothing (auto-hide)".into() },
            work_area_bottom()
        );
        unsafe { SetTimer(Some(self.hwnd), TIMER_WORKAREA_LOG, 700, None) };
    }

    /// With auto-hide there's no appbar, so no ABN_FULLSCREENAPP: a game or video in
    /// fullscreen is spotted here instead: the foreground window covers the dock's monitor
    /// without a caption (a maximized window has one). Not the shell's "busy" state: that
    /// also means a fullscreen app on another monitor.
    fn fullscreen_in_front(&self) -> bool {
        unsafe {
            if SHQueryUserNotificationState().is_ok_and(|s| s == QUNS_PRESENTATION_MODE) {
                return true;
            }
            let fg = GetForegroundWindow();
            if fg.is_invalid() || fg == self.hwnd {
                return false;
            }
            let cls = class_name(fg);
            // The desktop, the shell's own invisible full-screen hosts (flyouts, the hidden
            // taskbar's XAML: measured taking the foreground for a moment), and our windows.
            if matches!(
                cls.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "XamlExplorerHostIslandWindow"
                    | "Windows.UI.Core.CoreWindow"
                    | "TopLevelWindowForOverflowXamlIsland"
                    | "NotifyIconOverflowWindow"
                    | "WinDock"
                    | "WinDockMenu"
                    | "WinDockOverflow"
                    | "WinDockMixer"
                    | "WinDockCalendar"
                    | "WinDockStart"
                    | "WinDockPreview"
            ) {
                return false;
            }
            let style = GetWindowLongW(fg, GWL_STYLE) as u32;
            if style & WS_CAPTION.0 == WS_CAPTION.0 {
                return false;
            }
            let mut r = RECT::default();
            let _ = GetWindowRect(fg, &mut r);
            let m = self.mon;
            r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
        }
    }

    /// A fullscreen app came to the front (or went away): the dock steps out of its way.
    fn set_fullscreen(&mut self, full: bool) {
        if self.peek.is_some() || self.peek_asked {
            // Staying up over it for now: settled when the peek ends.
            self.held_full = Some(full);
            if full {
                return;
            }
        }
        if self.fullscreen == full {
            return;
        }
        self.fullscreen = full;
        let fg = unsafe { GetForegroundWindow() };
        log!(
            "dock: fullscreen app {} ({} of {})",
            if full { "in front, hiding" } else { "not in front, showing" },
            class_name(fg),
            crate::util::process_path(crate::util::window_pid(fg)).and_then(|p| p.rsplit('\\').next().map(String::from)).unwrap_or_default()
        );
        unsafe {
            let _ = ShowWindow(self.hwnd, if full { SW_HIDE } else { SW_SHOWNOACTIVATE });
            if full {
                let _ = ShowWindow(self.overlay, SW_HIDE);
                self.overlay_visible = false;
            }
        }
        if full {
            crate::preview::hide();
        } else {
            self.place_window();
            self.redraw();
        }
    }

    /// Task View is explorer's full-screen XAML host in front, not Alt+Tab's (open while Alt
    /// is held).
    fn is_task_view(&self, fg: HWND) -> bool {
        if fg.is_invalid() || class_name(fg) != "XamlExplorerHostIslandWindow" {
            return false;
        }
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(fg, &mut r);
            if GetAsyncKeyState(VK_MENU.0 as i32) < 0 {
                return false;
            }
        }
        let m = self.mon;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }

    /// Another window came to the front. Task View: the dock comes up above it (explorer lifts
    /// it into Task View's z-order band), the way the taskbar shows in Task View; anything
    /// else after it: back down with the ordinary windows.
    fn on_foreground(&mut self, fg: HWND) {
        let tv = self.is_task_view(fg);
        if tv == self.over_task_view {
            return;
        }
        if tv {
            let band = crate::taskband::set_band(self.hwnd, BAND_TASK_VIEW);
            if band != Some(BAND_TASK_VIEW) {
                log!("dock: Task View opened; explorer couldn't lift the dock (band {band:?})");
                return;
            }
            crate::taskband::set_band(self.overlay, BAND_TASK_VIEW);
            self.over_task_view = true;
            self.task_view_lifts = 0;
            self.stop_peek();
            if self.fullscreen {
                // It hid for a fullscreen app, now behind Task View.
                self.set_fullscreen(false);
            }
            self.reveal();
            log!("dock: Task View opened; lifted the dock into its band (on top: {})", self.on_top());
            unsafe { SetTimer(Some(self.hwnd), TIMER_TASK_VIEW, 100, None) };
        } else {
            self.over_task_view = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_TASK_VIEW);
            }
            let band = crate::taskband::set_band(self.hwnd, BAND_DESKTOP);
            crate::taskband::set_band(self.overlay, BAND_DESKTOP);
            log!("dock: Task View closed; the dock is back in z-order band {band:?} (lifted again {} time(s))", self.task_view_lifts);
        }
    }

    /// Whether the dock is the window at the bottom of its bar (nothing covers it there).
    fn on_top(&self) -> bool {
        let pt = POINT { x: self.win.left + ((self.bar_l + self.bar_r) / 2.0) as i32, y: self.win.bottom - 2 };
        unsafe { GetAncestor(WindowFromPoint(pt), GA_ROOT) == self.hwnd }
    }

    /// TIMER_TASK_VIEW: Task View brings itself to the front as it finishes opening (and when
    /// its content changes): the dock goes back above it.
    fn on_task_view_tick(&mut self) {
        if !self.over_task_view {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_TASK_VIEW);
            }
            return;
        }
        if self.on_top() {
            return;
        }
        crate::taskband::set_band(self.hwnd, BAND_TASK_VIEW);
        crate::taskband::set_band(self.overlay, BAND_TASK_VIEW);
        self.raise();
        self.task_view_lifts += 1;
        if self.task_view_lifts == 1 {
            log!("dock: Task View came over the dock; lifted it again (on top: {})", self.on_top());
        }
    }

    /// Start was closed from the dock over a fullscreen app: the dock stays up over it, so
    /// the clock and the tray can be seen, until a key or a click goes to the app or the
    /// cursor has been away from the dock for a while.
    fn start_peek(&mut self) {
        if self.fullscreen {
            // The app has the foreground back already, and the dock hid for it.
            self.fullscreen = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.place_window();
        }
        self.peek = Some(Peek::default());
        PEEKING.store(true, Ordering::SeqCst);
        self.reveal();
        self.raise();
        unsafe { SetTimer(Some(self.hwnd), TIMER_PEEK, 50, None) };
        log!("dock: Start closed from the dock over a fullscreen app; staying up over it");
    }

    /// The peek is over (Start opened again: it just stops, and a dock sliding away comes
    /// back up).
    fn stop_peek(&mut self) {
        if self.peek.take().is_some() {
            PEEKING.store(false, Ordering::SeqCst);
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_PEEK);
            }
        }
        if std::mem::take(&mut self.peek_leaving) {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_PEEK_GONE);
            }
            if !self.settings.autohide {
                // (With auto-hide, it's concealed: reveal() brings it up.)
                let dist = self.reserve_h() as f32;
                self.scene.slide(false, dist);
            }
        }
    }

    /// The peek is over: if the fullscreen app is (still) in front, the dock slides away,
    /// as auto-hide does, and then hides for it.
    fn end_peek(&mut self, why: &str) {
        if self.peek.is_none() {
            return;
        }
        self.stop_peek();
        let full = self.held_full.take() == Some(true) || self.fullscreen_in_front();
        log!("dock: peek over ({why}){}", if full { ", sliding away" } else { "" });
        if !full {
            return;
        }
        if self.settings.autohide {
            self.conceal();
        } else {
            self.hover = None;
            self.update_hover(None);
            self.scene.set_light(None);
            crate::preview::hide();
            let dist = self.reserve_h() as f32;
            self.scene.slide(true, dist);
        }
        self.peek_leaving = true;
        unsafe { SetTimer(Some(self.hwnd), TIMER_PEEK_GONE, 260, None) };
    }

    /// TIMER_PEEK_GONE: the dock has slid away. It hides for the fullscreen app, or, if that
    /// went meanwhile, comes back up.
    fn on_peek_gone(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_PEEK_GONE);
        }
        if !std::mem::take(&mut self.peek_leaving) {
            return;
        }
        let full = self.held_full.take() == Some(true) || self.fullscreen_in_front();
        if full {
            self.set_fullscreen(true);
        }
        if self.settings.autohide {
            // Concealed either way, as auto-hide leaves it.
            return;
        }
        if self.fullscreen {
            // Hidden now: back in place for when it shows again.
            self.scene.unslide();
        } else {
            let dist = self.reserve_h() as f32;
            self.scene.slide(false, dist);
        }
    }

    fn on_peek_tick(&mut self) {
        let Some(mut p) = self.peek else {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_PEEK);
            }
            return;
        };
        p.ticks += 1;
        if p.ticks <= 6 {
            // The app takes the foreground back as Start closes, and may put itself on top.
            self.raise();
        }
        let open = menu::is_open()
            || crate::preview::is_visible()
            || crate::calendar::is_open()
            || crate::mixer::is_open()
            || crate::overflow::is_open()
            || self.drag.is_some()
            || self.pressed.is_some()
            || self.resize.is_some();
        if open || self.cursor_on_bar() {
            p.idle = 0;
        } else if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|b| unsafe { GetAsyncKeyState(b.0 as i32) } < 0) {
            self.end_peek("a click outside it");
            return;
        } else {
            p.idle += 1;
            if p.idle >= PEEK_IDLE_TICKS {
                self.end_peek("the cursor stayed away");
                return;
            }
        }
        self.peek = Some(p);
    }

    /// To the top of the always-on-top windows (above a fullscreen app that's one too).
    fn raise(&self) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(self.overlay, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        }
    }

    fn place_window(&mut self) {
        self.win = self.bar_screen_rect();
        let (w, h) = (self.win.right - self.win.left, self.win.bottom - self.win.top);
        let band = self.s(LABEL_BAND) as i32;
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), self.win.left, self.win.top, w, h, SWP_NOACTIVATE);
            let _ = SetWindowPos(self.overlay, Some(HWND_TOPMOST), self.win.left, self.win.top - band, w, band, SWP_NOACTIVATE);
        }
        self.scene.resize(w as f32, h as f32);
        self.apply_region();
    }

    // ---- Auto-hide ----------------------------------------------------------------------

    fn set_autohide(&mut self, on: bool) {
        self.settings.autohide = on;
        self.settings.save();
        if on {
            self.unregister_appbar();
            self.set_appbar_pos();
        } else {
            self.register_appbar();
            if self.fullscreen && !self.fullscreen_in_front() {
                self.set_fullscreen(false);
            }
        }
        self.reveal();
        unsafe {
            if on {
                // It slides away once the cursor has left it.
                SetTimer(Some(self.hwnd), TIMER_AUTOHIDE, 50, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_AUTOHIDE);
            }
        }
        self.layout();
        self.redraw();
    }

    /// Slides the dock up (and gives it its full mouse area back).
    fn reveal(&mut self) {
        self.away_ticks = 0;
        if self.revealed {
            return;
        }
        self.revealed = true;
        self.sliding_out = false;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_CONCEALED);
        }
        self.apply_region();
        let dist = self.reserve_h() as f32;
        self.scene.slide(false, dist);
        if self.settings.autohide {
            unsafe { SetTimer(Some(self.hwnd), TIMER_AUTOHIDE, 50, None) };
        }
    }

    /// Slides the dock off the bottom of the screen; once it's gone, only a strip along the
    /// screen edge (as wide as the bar) still takes the mouse, to bring it back.
    fn conceal(&mut self) {
        if !self.revealed || !self.settings.autohide || self.peek.is_some() {
            return;
        }
        self.revealed = false;
        self.hover = None;
        self.update_hover(None);
        self.scene.set_light(None);
        crate::preview::hide();
        let dist = self.reserve_h() as f32;
        self.scene.slide(true, dist);
        self.sliding_out = true;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_AUTOHIDE);
            SetTimer(Some(self.hwnd), TIMER_CONCEALED, 260, None);
        }
    }

    /// Whatever keeps a revealed auto-hide dock up: the cursor on the bar (or the strip
    /// below it), an open pop-up or preview, a drag or resize.
    fn wants_up(&self) -> bool {
        if self.searching || self.over_task_view || menu::is_open() || crate::preview::is_visible() || self.drag.is_some() || self.pressed.is_some() || self.resize.is_some() {
            return true;
        }
        self.cursor_on_bar()
    }

    /// The cursor is on the bar, or the strip below it.
    fn cursor_on_bar(&self) -> bool {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let (x, y) = ((pt.x - self.win.left) as f32, pt.y - self.win.top);
        y >= 0 && pt.y < self.win.bottom && x >= self.bar_l && x <= self.bar_r
    }

    fn on_autohide_tick(&mut self) {
        // A peek decides itself when the dock goes.
        if !self.settings.autohide || !self.revealed || self.fullscreen || self.peek.is_some() {
            return;
        }
        if self.fullscreen_in_front() {
            // E.g. a game launched from the dock went fullscreen under the cursor.
            self.conceal();
            self.set_fullscreen(true);
            return;
        }
        if self.wants_up() {
            self.away_ticks = 0;
            return;
        }
        // Just off the bar (a slip while aiming sideways, or into the label band): a grace
        // period. Clearly gone: out of the way at once.
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let (l, r) = (self.win.left as f32 + self.bar_l, self.win.left as f32 + self.bar_r);
        let (x, y) = (pt.x as f32, pt.y as f32);
        let dx = (l - x).max(x - r).max(0.0);
        let dy = (self.win.top as f32 - y).max(0.0);
        let near = dx.max(dy) <= self.s(48.0);
        self.away_ticks += 1;
        if !near || self.away_ticks >= 8 {
            self.conceal();
        }
    }

    /// The window's mouse area. The window spans the monitor's width, but only the bar
    /// (and the strip below it, down to the screen edge) takes the mouse: the rest of the
    /// row is click-through to the desktop and windows behind. Concealed, it's a 2 px strip
    /// at the screen edge under the bar (the slid-away content is outside the window anyway).
    fn apply_region(&mut self) {
        self.set_region(false);
    }

    fn set_region(&mut self, allow_shrink: bool) {
        let h = self.win.bottom - self.win.top;
        if h <= 0 || self.bar_r <= self.bar_l {
            return;
        }
        let (mut l, mut r) = (self.bar_l.floor() as i32, self.bar_r.ceil() as i32);
        if let Some((sl, sr)) = self.search_span.filter(|_| self.searching) {
            l = l.min(sl.floor() as i32);
            r = r.max(sr.ceil() as i32);
        }
        let concealed = self.settings.autohide && !self.revealed && !self.sliding_out;
        let mut want = if concealed { (l, h - (2.0 * self.scale).round().max(2.0) as i32, r, h) } else { (l, 0, r, h) };
        if let Some(cur) = self.region {
            let shrinking = want.0 > cur.0 || want.2 < cur.2;
            if !concealed && cur.1 == 0 && shrinking && !allow_shrink {
                // The bar glides narrower over 260 ms: keep the wider area until it's done.
                want = (want.0.min(cur.0), 0, want.2.max(cur.2), h);
                unsafe { SetTimer(Some(self.hwnd), TIMER_REGION, 300, None) };
            }
        }
        if Some(want) == self.region {
            return;
        }
        self.region = Some(want);
        unsafe {
            let rgn = CreateRectRgn(want.0, want.1, want.2, want.3);
            SetWindowRgn(self.hwnd, Some(rgn), true);
        }
    }

    /// TIMER_CONCEALED: the slide-out has finished.
    fn on_concealed(&mut self) {
        self.sliding_out = false;
        self.apply_region();
    }

    /// Re-enumerates windows and regroups them into apps. Updates the scene only if
    /// something the dock shows actually changed.
    fn refresh_windows(&mut self, force: bool) {
        let wins = winlist::enumerate(self.vdm.as_ref());
        KNOWN.with(|k| {
            if let Ok(mut k) = k.try_borrow_mut() {
                *k = wins.iter().map(|w| w.hwnd.0 as isize).collect();
            }
        });
        // Badges and progress of windows that no longer exist.
        crate::taskband::prune_dead();
        self.flashing.retain(|h| wins.iter().any(|w| w.hwnd.0 as isize == *h));
        self.foreground = unsafe { GetForegroundWindow() };
        self.flashing.remove(&(self.foreground.0 as isize));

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
            self.refresh_preview();
        }
    }

    fn signature(&self) -> String {
        let mut s = format!("fg={:?};fl={:?};", self.foreground.0, self.flashing);
        for a in &self.apps {
            s.push_str(&a.id);
            for w in &a.windows {
                s.push_str(&format!("|{:?}{}{}{}{}", w.hwnd.0, w.minimized, w.other_desktop, w.hung, w.title));
            }
            s.push(';');
        }
        s
    }

    /// Positions every item in dock-window coordinates (the bar spans y 0..BAR_H).
    fn layout(&mut self) {
        let win_w = (self.win.right - self.win.left) as f32;
        let icon_t = self.s(PAD_TOP);
        let icon = self.s(self.icon());
        let icon_b = icon_t + icon;
        let bar_h = self.s(self.bar_h());
        // Status items keep their size and sit on the icons' centre line.
        let st_h = self.s(STATUS_H);
        let st_t = (icon_t + icon / 2.0 - st_h / 2.0).round();
        let st_b = st_t + st_h;
        let gap = self.s(GAP);
        let mut items: Vec<Item> = Vec::new();

        // The Start logo sits with the same gap to the bar's left, top and bottom edges,
        // at its exact pixel size (two squares and a gap); it grows with the icons.
        let logo = start_logo_px(self.logo_unit());
        let m = ((bar_h - logo) / 2.0).round();

        if self.searching {
            // Start open: Start where it always is (from the bar's left edge), the search
            // field, and the power button as far from the right edge as Start is from the
            // left. Everything else fades away while the bar narrows to the box's width.
            let bar_w = self.s(crate::start::WIDTH);
            let bar_l = ((win_w - bar_w) / 2.0).round();
            let start_l = bar_l + m;
            items.push(Item { kind: Kind::Start, l: start_l, t: m, r: start_l + logo, b: m + logo });
            let power_w = self.s(STATUS_CELL);
            let power_l = (bar_l + bar_w - m - logo / 2.0 - power_w / 2.0).round();
            items.push(Item { kind: Kind::Search, l: start_l + logo + m, t: st_t, r: power_l - self.s(6.0), b: st_b });
            items.push(Item { kind: Kind::Power, l: power_l, t: st_t, r: power_l + power_w, b: st_b });
            self.bar_l = bar_l;
            self.bar_r = bar_l + bar_w;
            self.items = items;
            self.apply_region();
            return;
        }
        let start_l = m - self.s(SIDE);
        items.push(Item { kind: Kind::Start, l: start_l, t: m, r: start_l + logo, b: m + logo });
        // ...and the same space on its right before the first app.
        let mut x = start_l + logo + m;
        for i in 0..self.apps.len() {
            // Room for something being dragged in to pin.
            if self.pin_drop == Some(i) {
                x += icon + gap;
            }
            if self.showcase_hides_app(i) {
                continue;
            }
            items.push(Item { kind: Kind::App(i), l: x, t: icon_t, r: x + icon, b: icon_b });
            x += icon + gap;
        }
        if self.pin_drop == Some(self.apps.len()) {
            x += icon + gap;
        }
        x += self.s(2.0);
        let sep_w = self.s(1.0).max(1.0);
        items.push(Item { kind: Kind::Sep, l: x, t: icon_t + self.s(6.0), r: x + sep_w, b: icon_b - self.s(6.0) });
        x += sep_w + self.s(12.0);

        let mut all: Vec<_> = tray::icons().into_iter().filter(|i| !i.hidden && !showcase_hides_icon(i)).collect();
        self.tray_order.sort(&mut all);
        // An icon dragged in from the overflow takes its future slot already.
        let in_dock = |i: &tray::TrayIcon| self.is_promoted(i) || self.tray_drop == Some(i.key);
        let hidden_count = all.iter().filter(|i| !in_dock(i)).count();
        let mut icons: Vec<_> = all.into_iter().filter(|i| in_dock(i)).collect();
        if let (Some(k), Some(at)) = (self.tray_drop, self.tray_drop_at) {
            if let Some(from) = icons.iter().position(|i| i.key == k) {
                let icon = icons.remove(from);
                icons.insert(at.min(icons.len()), icon);
            }
        }
        let rows = if icons.len() > 6 { 2 } else { 1 };
        let cols = icons.len().div_ceil(rows).max(1);
        let cell = self.s(TRAY_CELL);
        let tray_top = ((bar_h - cell * rows as f32) / 2.0).round();
        let tray_x0 = x;
        for (i, icon) in icons.iter().enumerate() {
            let (c, r) = (i % cols, i / cols);
            let l = tray_x0 + c as f32 * cell;
            let t = tray_top + r as f32 * cell;
            items.push(Item { kind: Kind::Tray(icon.key), l, t, r: l + cell, b: t + cell });
        }
        if !icons.is_empty() {
            x = tray_x0 + cols as f32 * cell + self.s(4.0);
        }
        let snap = self.status.lock().map(|g| g.clone()).unwrap_or_default();
        let status_cell = self.s(STATUS_CELL);
        let mut push = |kind: Kind, w: f32, x: &mut f32| {
            items.push(Item { kind, l: *x, t: st_t, r: *x + w, b: st_b });
            *x += w;
        };
        if hidden_count > 0 {
            push(Kind::Overflow, self.s(26.0), &mut x);
        }
        x += self.s(4.0);
        push(Kind::Network, status_cell, &mut x);
        if snap.volume.is_some() {
            push(Kind::Volume, status_cell, &mut x);
        }
        if snap.battery.is_some() {
            push(Kind::Battery, status_cell + self.s(12.0), &mut x);
        }
        x += self.s(4.0);
        let s = self.scale;
        let tw = self.scene.g.layout(&snap.time, 13.5 * s, true, 0, 400.0).map(|l| l.w).unwrap_or(0.0);
        let dw = self.scene.g.layout(&snap.date, 11.5 * s, false, 0, 400.0).map(|l| l.w).unwrap_or(0.0);
        let mut clock_w = (tw.max(dw) + self.s(18.0)).max(self.s(64.0));
        if snap.unread > 0 {
            // Room for the unread count's circle (scene.rs draws it right of the text).
            let digits = if snap.unread > 99 { 3.0 } else if snap.unread > 9 { 2.0 } else { 1.0 };
            clock_w += self.s(8.0) + self.s(18.0).max(self.s(10.0 + 7.0 * digits));
        }
        push(Kind::Clock, clock_w, &mut x);

        let total = x;
        let x0 = ((win_w - total) / 2.0).round();
        let mut rects = Vec::new();
        for it in items.iter_mut() {
            it.l += x0;
            it.r += x0;
            if let Kind::Tray(k) = it.kind {
                rects.push((
                    k,
                    RECT {
                        left: self.win.left + it.l as i32,
                        top: self.win.top + it.t as i32,
                        right: self.win.left + it.r as i32,
                        bottom: self.win.top + it.b as i32,
                    },
                ));
            }
        }
        self.bar_l = x0 - self.s(SIDE);
        self.bar_r = x0 + total + self.s(SIDE);
        let chevron = items.iter().find(|it| it.kind == Kind::Overflow).map(|it| RECT {
            left: self.win.left + it.l as i32,
            top: self.win.top + it.t as i32,
            right: self.win.left + it.r as i32,
            bottom: self.win.top + it.b as i32,
        });
        self.items = items;
        tray::set_rects(rects, chevron);
        // A concealed dock's edge strip follows the bar's width.
        self.apply_region();
    }

    /// Where a drop at x (dock coordinates) lands among the pins: after every pinned icon
    /// whose middle is left of x. Read from the current layout, gap included, so the gap
    /// doesn't flip back and forth under the cursor.
    fn pin_insert_index(&self, x: f32) -> usize {
        let pinned = self.apps.iter().take_while(|a| a.pin.is_some()).count();
        self.items
            .iter()
            .filter(|it| matches!(it.kind, Kind::App(j) if j < pinned))
            .filter(|it| (it.l + it.r) / 2.0 < x)
            .count()
    }

    /// The scale the Start logo is drawn at: DPI times how far the icons are from 40 px.
    fn logo_unit(&self) -> f32 {
        self.scale * self.icon() / settings::ICON_DEFAULT
    }

    /// Whether a tray icon sits in the dock (vs the overflow): Windows' own "show on
    /// taskbar" flag, unless it was changed in the dock for an icon Windows doesn't know.
    fn is_promoted(&self, icon: &tray::TrayIcon) -> bool {
        if let Some(&p) = self.placement_override.get(&icon.key) {
            return p;
        }
        let guid = match icon.key {
            IconKey::Guid(g) => Some(g),
            _ => None,
        };
        self.traycfg.find(icon.exe.as_deref(), icon.uid, guid).map(|e| e.promoted).unwrap_or(false)
    }

    fn set_promoted(&mut self, key: IconKey, promoted: bool) {
        if self.tray_drop == Some(key) {
            // The drop preview becomes the real thing, in place.
            let shown = self.dock_tray_keys();
            self.tray_order.arrange(&shown);
            self.tray_order.save();
            self.tray_drop = None;
            self.tray_drop_at = None;
        }
        if let Some(icon) = tray::icons().into_iter().find(|i| i.key == key) {
            let guid = match key {
                IconKey::Guid(g) => Some(g),
                _ => None,
            };
            if self.traycfg.set_promoted(icon.exe.as_deref(), icon.uid, guid, promoted) {
                self.placement_override.remove(&key);
            } else {
                self.placement_override.insert(key, promoted);
            }
            self.layout();
            self.redraw();
        }
    }

    /// Icons Windows knows (NotifyIconSettings) whose app is running but never registered
    /// with us, because it answered while explorer's tray was first in line. Ask those
    /// apps, through all their windows (message-only ones included), to re-add. Only apps
    /// running for 30 s or more, at most three times each, 30 s apart.
    fn recover_missing_icons(&mut self) {
        let have: HashSet<String> = tray::icons().iter().filter_map(|i| i.exe.as_ref().map(|e| e.to_lowercase())).collect();
        let wanted: HashSet<String> = self
            .traycfg
            .entries()
            .iter()
            .map(|e| e.exe.clone())
            .filter(|e| !have.contains(e) && !e.ends_with("\\explorer.exe"))
            .collect();
        if wanted.is_empty() {
            return;
        }
        let mut by_pid: HashMap<u32, Vec<HWND>> = HashMap::new();
        unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> windows::core::BOOL {
            let v = unsafe { &mut *(lp.0 as *mut Vec<HWND>) };
            v.push(h);
            windows::core::BOOL(1)
        }
        let mut all: Vec<HWND> = Vec::new();
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut all as *mut _ as isize));
            let mut after: Option<HWND> = None;
            while let Ok(h) = FindWindowExW(Some(HWND_MESSAGE), after, PCWSTR::null(), PCWSTR::null()) {
                if h.is_invalid() {
                    break;
                }
                all.push(h);
                after = Some(h);
            }
        }
        for h in all {
            by_pid.entry(crate::util::window_pid(h)).or_default().push(h);
        }
        if self.pid_exe.len() > 4000 {
            self.pid_exe.clear();
        }
        let own = std::process::id();
        for (pid, wins) in by_pid {
            if pid == 0 || pid == own {
                continue;
            }
            let exe = self.pid_exe.entry(pid).or_insert_with(|| crate::util::process_path(pid).map(|e| e.to_lowercase())).clone();
            let Some(exe) = exe.filter(|e| wanted.contains(e)) else { continue };
            if crate::util::process_age_secs(pid).unwrap_or(0) < 30 {
                continue;
            }
            // (No "Instant::now() - 1h" sentinel: that panics when Windows has been up for
            // less than an hour.)
            let entry = self.recover_attempts.entry(pid).or_insert((0, None));
            if entry.0 >= 3 || entry.1.is_some_and(|t| t.elapsed().as_secs() < 30) {
                continue;
            }
            *entry = (entry.0 + 1, Some(std::time::Instant::now()));
            tray::send_taskbar_created_to(&wins);
            log!("tray: asked {} (pid {pid}) to re-add its icon (attempt {})", crate::util::file_name(&exe), entry.0);
        }
    }

    fn hidden_icons(&self) -> Vec<tray::TrayIcon> {
        let mut icons: Vec<_> = tray::icons().into_iter().filter(|i| !i.hidden && !self.is_promoted(i) && !showcase_hides_icon(i)).collect();
        self.tray_order.sort(&mut icons);
        icons
    }

    /// The dock's tray icons, in the order they're shown.
    fn dock_tray_keys(&self) -> Vec<IconKey> {
        self.items
            .iter()
            .filter_map(|it| match it.kind {
                Kind::Tray(k) => Some(k),
                _ => None,
            })
            .collect()
    }

    /// The place among the dock's tray icons nearest a point (dock coordinates), while it's
    /// over them (or a cell's width off either end).
    fn tray_slot_at(&self, x: f32, y: f32) -> Option<usize> {
        let cells: Vec<&Item> = self.items.iter().filter(|it| matches!(it.kind, Kind::Tray(_))).collect();
        let l = cells.iter().map(|c| c.l).fold(f32::MAX, f32::min);
        let r = cells.iter().map(|c| c.r).fold(f32::MIN, f32::max);
        let cell = self.s(TRAY_CELL);
        if cells.is_empty() || x < l - cell || x > r + cell {
            return None;
        }
        let dist = |c: &Item| {
            let (dx, dy) = ((c.l + c.r) / 2.0 - x, (c.t + c.b) / 2.0 - y);
            dx * dx + dy * dy
        };
        cells.iter().enumerate().min_by(|a, b| dist(a.1).total_cmp(&dist(b.1))).map(|(i, _)| i)
    }

    /// Showcase mode (`--showcase`) leaves this app out: matched on its name, its id, and
    /// what its pin launches or its windows run.
    fn showcase_hides_app(&self, i: usize) -> bool {
        let a = &self.apps[i];
        let mut texts: Vec<&str> = vec![&a.id, &a.name];
        if let Some(p) = &a.pin {
            texts.push(&p.launch);
            texts.extend(p.target.as_deref());
        }
        texts.extend(a.windows.iter().filter_map(|w| w.exe.as_deref()));
        crate::util::showcase_hides(&texts)
    }

    fn indicator(&self, a: &App) -> Indicator {
        if a.windows.is_empty() {
            Indicator::None
        } else if a.windows.iter().any(|w| self.flashing.contains(&(w.hwnd.0 as isize))) {
            Indicator::Attention
        } else if a.windows.iter().any(|w| w.hung) {
            Indicator::Hung
        } else if a.windows.iter().any(|w| w.hwnd == self.foreground) {
            Indicator::Active
        } else if a.windows.iter().all(|w| w.other_desktop) {
            Indicator::Elsewhere
        } else {
            Indicator::Running
        }
    }

    /// Makes a new graphics device if it's gone, and draws the dock again. Returns whether it
    /// had to be replaced.
    fn renew_graphics(&mut self) -> bool {
        let renewed = self.scene.g.renew_if_lost();
        // Stale without that: a pop-up noticed first, and has the new one already.
        if self.scene.is_stale() {
            self.redraw();
        }
        renewed
    }

    /// Describes the current model to the scene, which animates whatever changed.
    fn redraw(&mut self) {
        if self.fullscreen {
            return;
        }
        let snap = self.status.lock().map(|g| g.clone()).unwrap_or_default();
        let tray_icons = tray::icons();
        let mut specs = Vec::with_capacity(self.items.len());
        for it in &self.items {
            let w = (it.r - it.l).round();
            let (id, content, key, magnify, indicator) = match &it.kind {
                // Start never scales or moves on hover; it gets the highlight pill instead.
                Kind::Start => ("start".to_string(), Content::Start { unit: self.logo_unit() }, format!("start:{w}"), false, Indicator::None),
                Kind::App(i) => {
                    let a = &self.apps[*i];
                    let letter = a.name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
                    let hicon = if a.icon_source.is_empty() { a.windows.first().and_then(|w| window_icon(w.hwnd)) } else { None };
                    // While the dock is being resized, icons keep the image they had and
                    // just stretch; they're redrawn sharp at the new size on release.
                    let key_w = self.resize.map(|(_, icon0)| self.s(icon0)).unwrap_or(w);
                    (
                        format!("app:{}", a.id),
                        Content::App { sources: a.icon_source.clone(), hicon, letter },
                        format!("app:{}:{key_w}", a.id),
                        true,
                        self.indicator(a),
                    )
                }
                Kind::Sep => ("sep".to_string(), Content::Sep, "sep".to_string(), false, Indicator::None),
                Kind::Tray(k) => {
                    let ic = tray_icons.iter().find(|i| i.key == *k);
                    (
                        format!("tray:{k:?}"),
                        Content::Tray { hicon: ic.and_then(|i| i.hicon).map(|h| h.0 as isize) },
                        format!("tray:{k:?}:{}", ic.map(|i| i.serial).unwrap_or(0)),
                        false,
                        Indicator::None,
                    )
                }
                Kind::Overflow => ("overflow".to_string(), Content::Glyph { glyph: "\u{E70E}".into(), alpha: 0.85 }, "glyph:\u{E70E}:0.85".into(), false, Indicator::None),
                Kind::Volume => {
                    let g = match snap.volume {
                        Some((_, true)) => "\u{E74F}",
                        Some((0, _)) => "\u{E992}",
                        Some((v, _)) if v < 34 => "\u{E993}",
                        Some((v, _)) if v < 67 => "\u{E994}",
                        _ => "\u{E995}",
                    };
                    ("vol".to_string(), Content::Glyph { glyph: g.into(), alpha: 1.0 }, format!("glyph:{g}:1"), false, Indicator::None)
                }
                Kind::Network => {
                    let (g, a) = match snap.net {
                        Net::Wifi => ("\u{E701}", 1.0),
                        Net::Ethernet => ("\u{E839}", 1.0),
                        Net::NoInternet => ("\u{E839}", 0.45),
                        Net::Offline => ("\u{E839}", 0.25),
                    };
                    ("net".to_string(), Content::Glyph { glyph: g.into(), alpha: a }, format!("glyph:{g}:{a}"), false, Indicator::None)
                }
                Kind::Battery => {
                    let t = snap.battery.map(|(p, _)| format!("{p}%")).unwrap_or_default();
                    ("bat".to_string(), Content::Text { text: t.clone() }, format!("text:{t}"), false, Indicator::None)
                }
                Kind::Clock => (
                    "clock".to_string(),
                    Content::Clock { time: snap.time.clone(), date: snap.date.clone(), unread: snap.unread },
                    format!("clock:{}|{}|{}", snap.time, snap.date, snap.unread),
                    false,
                    Indicator::None,
                ),
                Kind::Search => {
                    let (text, selected) = crate::start::field();
                    let key = format!("search:{w}:{selected}:{text}");
                    ("search".to_string(), Content::Search { text, selected }, key, false, Indicator::None)
                }
                Kind::Power => ("power".to_string(), Content::Glyph { glyph: "\u{E7E8}".into(), alpha: 1.0 }, "glyph:\u{E7E8}:1".into(), false, Indicator::None),
            };
            // Badges: the overlay icon an app's window set (ITaskbarList3), and the clock's
            // unread notifications.
            let badge = match &it.kind {
                Kind::App(i) => self.apps[*i].windows.iter().find_map(|w| crate::taskband::overlay(w.hwnd)).map(|h| Badge::Icon(h.0 as isize)),
                Kind::Clock if snap.unread > 0 => Some(Badge::Count(snap.unread)),
                // An update is downloaded: right-click Start (or the dock) to restart into it.
                Kind::Start if crate::install::ready_version().is_some() => Some(Badge::Dot),
                _ => None,
            };
            // Progress (ITaskbarList3): the first of the app's windows showing any.
            let progress = match &it.kind {
                Kind::App(i) => self.apps[*i]
                    .windows
                    .iter()
                    .find_map(|w| crate::taskband::progress(w.hwnd))
                    .filter(|p| p.state != 0)
                    .map(|p| (p.state, p.value as f32 / 65535.0)),
                _ => None,
            };
            specs.push(ItemSpec { id, l: it.l, t: it.t, r: it.r, b: it.b, content, key, magnify, indicator, badge, progress });
        }
        self.scene.instant = self.resize.is_some();
        let bar_h = self.s(self.bar_h());
        self.scene.sync((self.bar_l, 0.0, self.bar_r, bar_h), &specs);
        // The search field's caret, after what's typed (scene.rs draws the text the same way).
        let caret = self.items.iter().find(|it| it.kind == Kind::Search).map(|it| {
            let s = self.scale;
            let text = crate::start::field().0;
            let x0 = (crate::scene::SEARCH_TEXT_X * s).round();
            let max = (it.r - it.l - x0 - 12.0 * s).max(1.0);
            let tw = if text.is_empty() { 0.0 } else { self.scene.g.layout(&text, crate::scene::SEARCH_TEXT_SIZE * s, false, 0, 4000.0).map(|l| l.w).unwrap_or(0.0) };
            let h = (18.0 * s).round();
            (it.l + x0 + tw.min(max), ((it.t + it.b - h) / 2.0).round(), h)
        });
        self.scene.set_caret(caret);
        // Drag feedback on tray icons: the drop preview and the icon being dragged away.
        let dragged = self.drag.as_ref().filter(|d| d.active).and_then(|d| d.tray);
        for it in &self.items {
            if let Kind::Tray(k) = it.kind {
                let o = if self.tray_drop == Some(k) {
                    0.45
                } else if dragged == Some(k) {
                    if self.tray_out { 0.12 } else { 0.3 }
                } else {
                    1.0
                };
                self.scene.set_opacity(&format!("tray:{k:?}"), o);
            }
        }
        let hover = self.hover;
        self.update_hover(hover);
    }

    /// The overflow pop-up reports a dragged icon over the dock (or not anymore).
    /// `pt`: the cursor, on screen. The preview takes the place nearest it.
    fn set_tray_drop(&mut self, key: Option<IconKey>, pt: POINT) {
        let mut changed = self.tray_drop != key;
        if changed {
            self.tray_drop = key;
            self.tray_drop_at = None;
            self.layout();
        }
        if key.is_some() {
            let (x, y) = ((pt.x - self.win.left) as f32, (pt.y - self.win.top) as f32);
            let now = self.dock_tray_keys().iter().position(|k| Some(*k) == key);
            if let Some(at) = self.tray_slot_at(x, y).filter(|&at| Some(at) != now) {
                self.tray_drop_at = Some(at);
                self.layout();
                changed = true;
            }
        }
        if changed {
            self.redraw();
        }
    }

    fn label_for(&self, idx: usize) -> String {
        let snap = self.status.lock().map(|g| g.clone()).unwrap_or_default();
        let Some(it) = self.items.get(idx) else { return String::new() };
        match &it.kind {
            Kind::Start => match crate::install::ready_version() {
                Some(v) => format!("Start  \u{00B7}  update {v} ready, right-click to restart"),
                None => "Start".to_string(),
            },
            Kind::App(i) => {
                let a = &self.apps[*i];
                match a.windows.len() {
                    0 | 1 => a.name.clone(),
                    n => format!("{}  ·  {n} windows", a.name),
                }
            }
            Kind::Tray(k) => tray::icons().iter().find(|i| i.key == *k).map(|i| i.tip.replace(['\r', '\n'], "  ")).unwrap_or_default(),
            Kind::Overflow => match self.hidden_icons().len() {
                1 => "1 more tray icon".to_string(),
                n => format!("{n} more tray icons"),
            },
            Kind::Volume => match snap.volume {
                Some((v, m)) => format!("Volume {v}%{}", if m { " (muted)" } else { "" }),
                None => String::new(),
            },
            Kind::Network => match snap.net {
                Net::Wifi => "Wi-Fi connected".into(),
                Net::Ethernet => "Ethernet connected".into(),
                Net::NoInternet => "Connected, no internet".into(),
                Net::Offline => "Not connected".into(),
            },
            Kind::Battery => snap.battery.map(|(p, c)| format!("Battery {p}%{}", if c { ", plugged in" } else { "" })).unwrap_or_default(),
            Kind::Clock => snap.long_date.clone(),
            Kind::Power => "Power".to_string(),
            Kind::Sep | Kind::Search => String::new(),
        }
    }

    /// Hover label, highlight pill and icon growth for the hovered item (or none).
    fn update_hover(&mut self, idx: Option<usize>) {
        let label = idx.map(|i| self.label_for(i));
        // Just a touch of growth on the hovered app icon, nothing on its neighbours.
        let hovered = idx.and_then(|i| self.items.get(i)).map(|it| it.kind.clone());
        let mut scales: HashMap<String, f32> = HashMap::new();
        if let Some(Kind::App(i)) = hovered {
            scales.insert(format!("app:{}", self.apps[i].id), HOVER_SCALE);
        }
        self.scene.set_scales(&scales);
        // Start never moves: it only brightens.
        self.scene.set_bright("start", hovered == Some(Kind::Start));
        // Window previews: after resting on an app with windows for a moment (passing over
        // the dock, say on the way to auto-hide it, never opens one), then instantly from app
        // to app. Gone at once on another dock item; off the dock after a short grace period,
        // so the cursor can travel up into the preview.
        let app_with_windows = match hovered {
            Some(Kind::App(i)) if !self.apps[i].windows.is_empty() && self.drag.is_none() && self.resize.is_none() && !menu::is_open() => Some(i),
            _ => None,
        };
        // Only act on changes: redraws (the clock, a title) call this with the same hover,
        // and a preview closed by a click stays closed until the cursor moves on.
        let changed = app_with_windows != self.preview_hover;
        self.preview_hover = app_with_windows;
        unsafe {
            match app_with_windows {
                Some(i) => {
                    let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_HIDE);
                    if crate::preview::is_visible() {
                        if let Some(item) = idx {
                            self.show_preview(i, item);
                        }
                    } else if changed {
                        // The longest wait; on_mouse_move starts the settle timer.
                        SetTimer(Some(self.hwnd), TIMER_PREVIEW_SHOW, PREVIEW_DELAY_MS, None);
                        self.settle_pt = (i32::MIN, i32::MIN);
                    }
                }
                None if changed => {
                    let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_SHOW);
                    let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_SETTLE);
                    if crate::preview::is_visible() {
                        if idx.is_some() {
                            crate::preview::hide();
                        } else {
                            SetTimer(Some(self.hwnd), TIMER_PREVIEW_HIDE, 220, None);
                        }
                    }
                }
                None => {}
            }
        }
        // A preview carries the label as its bottom row: no second one under it.
        let label = if app_with_windows.is_some() && crate::preview::is_visible() { None } else { label };
        let (cx, hl) = match idx.and_then(|i| self.items.get(i)) {
            Some(it) => {
                let hl = match it.kind {
                    Kind::Tray(_) => Some((it.l + 1.0, it.t + 1.0, it.r - 1.0, it.b - 1.0)),
                    Kind::Overflow | Kind::Volume | Kind::Network | Kind::Battery | Kind::Clock | Kind::Power => Some((it.l, it.t + self.s(3.0), it.r, it.b - self.s(3.0))),
                    _ => None,
                };
                ((it.l + it.r) / 2.0, hl)
            }
            None => (0.0, None),
        };
        // While a dragged tray icon would be hidden on drop, the chevron is the target.
        let hl = if self.tray_out {
            self.items.iter().find(|i| i.kind == Kind::Overflow).map(|it| (it.l, it.t + self.s(3.0), it.r, it.b - self.s(3.0)))
        } else {
            hl
        };
        self.scene.set_highlight(hl);
        let band_w = (self.win.right - self.win.left) as f32;
        let need = self.scene.set_label(label.as_deref(), cx, band_w);
        unsafe {
            if need && !self.overlay_visible {
                let _ = KillTimer(Some(self.hwnd), TIMER_LABEL_HIDE);
                let _ = ShowWindow(self.overlay, SW_SHOWNOACTIVATE);
                self.overlay_visible = true;
            } else if need {
                let _ = KillTimer(Some(self.hwnd), TIMER_LABEL_HIDE);
            } else if self.overlay_visible {
                // The label is fading out (90 ms); drop the window once it's gone.
                SetTimer(Some(self.hwnd), TIMER_LABEL_HIDE, 120, None);
            }
        }
    }

    fn show_preview(&mut self, app: usize, item: usize) {
        let a = &self.apps[app];
        let tiles: Vec<crate::preview::WinTile> = a
            .windows
            .iter()
            .map(|w| crate::preview::WinTile {
                hwnd: w.hwnd,
                title: w.title.clone(),
                minimized: w.minimized,
                elsewhere: w.other_desktop,
                buttons: crate::taskband::thumb_buttons(w.hwnd),
            })
            .collect();
        // The hover label grows into the preview: it starts as the label, in the label's
        // place (scene.rs keeps it at the bottom of the label band, above the dock), and the
        // label itself goes as the preview takes over.
        let band = self.s(LABEL_BAND) as i32;
        let mut anchor = self.screen_anchor(item);
        anchor.y = self.win.top - self.s(6.0) as i32;
        let from = self.scene.label_now().map(|((l, t, r, b), _)| RECT {
            left: self.win.left + l as i32,
            top: self.win.top - band + t as i32,
            right: self.win.left + r as i32,
            bottom: self.win.top - band + b as i32,
        });
        let label = self.label_for(item);
        let (id, name) = (a.id.clone(), a.name.clone());
        crate::preview::show(&mut self.scene.g, self.hwnd, &id, &name, &label, &tiles, anchor, from, self.scale, self.mon);
        if crate::preview::is_visible() {
            self.scene.drop_label();
        }
    }

    /// Keeps an open preview in step with the app's windows (closed, opened, retitled).
    fn refresh_preview(&mut self) {
        let Some(cur) = crate::preview::current_app() else { return };
        let found = self.apps.iter().position(|a| a.id == cur).and_then(|i| {
            let item = self.items.iter().position(|it| it.kind == Kind::App(i))?;
            (!self.apps[i].windows.is_empty()).then_some((i, item))
        });
        match found {
            Some((i, item)) => self.show_preview(i, item),
            None => crate::preview::hide(),
        }
    }

    fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = (x as f32, y as f32);
        // The whole window height counts, including the strip below the bar down to the
        // screen edge: fling the cursor to the bottom, then slide sideways to pick.
        let win_h = (self.win.bottom - self.win.top) as f32;
        if y < 0.0 || y >= win_h || x < self.bar_l || x > self.bar_r {
            return None;
        }
        let half_gap = self.s(GAP) / 2.0;
        // Tray rows extend to the bar's edges too (above the top row, below the bottom one).
        let (tray_t, tray_b) = self
            .items
            .iter()
            .filter(|i| matches!(i.kind, Kind::Tray(_)))
            .fold((f32::MAX, f32::MIN), |(t, b), i| (t.min(i.t), b.max(i.b)));
        let ty = if tray_t < tray_b { y.clamp(tray_t, tray_b - 0.5) } else { y };
        let direct = self.items.iter().position(|it| match it.kind {
            Kind::Tray(_) => x >= it.l && x < it.r && ty >= it.t && ty < it.b,
            Kind::Sep => false,
            // Start owns everything from the bar's left edge.
            Kind::Start => x >= self.bar_l && x < it.r + half_gap,
            // App icons own half the gap on each side, and the full bar height.
            Kind::App(_) => x >= it.l - half_gap && x < it.r + half_gap,
            _ => x >= it.l && x < it.r,
        });
        if direct.is_some() {
            return direct;
        }
        // Between the tray icons, the chevron, network, volume and the clock there are small
        // gaps; they belong to the nearest item, so the hover pill glides across instead of
        // blinking off and on (and the clock's right end reaches the bar's edge).
        let status = |k: &Kind| matches!(k, Kind::Tray(_) | Kind::Overflow | Kind::Volume | Kind::Network | Kind::Battery | Kind::Clock);
        let first = self.items.iter().filter(|it| status(&it.kind)).map(|it| it.l).fold(f32::MAX, f32::min);
        if x < first {
            return None;
        }
        let dist = |it: &Item| {
            let dx = (it.l - x).max(x - it.r).max(0.0);
            let dy = if matches!(it.kind, Kind::Tray(_)) { (it.t - ty).max(ty - it.b).max(0.0) } else { 0.0 };
            dx + dy
        };
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| status(&it.kind))
            .min_by(|a, b| dist(a.1).total_cmp(&dist(b.1)))
            .map(|(i, _)| i)
    }

    fn screen_anchor(&self, idx: usize) -> POINT {
        let it = &self.items[idx];
        POINT { x: self.win.left + ((it.l + it.r) / 2.0) as i32, y: self.win.top - 4 }
    }

    /// Hover intent: while the cursor is on an app with windows (and no preview is up), each
    /// noticeable move pushes the preview back by PREVIEW_SETTLE_MS, so it opens once the
    /// cursor has settled. Not in the strip below the icons (see PREVIEW_DELAY_MS).
    fn settle_check(&mut self, x: i32, y: i32) {
        if self.preview_hover.is_none() || self.preview_blocked || crate::preview::is_visible() {
            return;
        }
        let (dx, dy) = (x.saturating_sub(self.settle_pt.0), y.saturating_sub(self.settle_pt.1));
        if dx.saturating_abs().saturating_add(dy.saturating_abs()) <= self.s(4.0) as i32 {
            return;
        }
        self.settle_pt = (x, y);
        let edge_strip = y as f32 >= self.s(self.bar_h());
        unsafe {
            if edge_strip {
                let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_SETTLE);
            } else {
                SetTimer(Some(self.hwnd), TIMER_PREVIEW_SETTLE, PREVIEW_SETTLE_MS, None);
            }
        }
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
        // The icon light follows the cursor while it's on an app icon.
        let on_app = matches!(h.map(|i| &self.items[i].kind), Some(Kind::App(_)));
        let light_y = self.s(PAD_TOP + self.icon() / 2.0);
        self.scene.set_light(on_app.then(|| (x as f32, light_y)));
        let changed = h != self.hover;
        if changed {
            self.hover = h;
            self.preview_blocked = false;
            self.update_hover(h);
        }
        self.settle_check(x, y);
        if !changed {
            return Action::None;
        }
        if let Some(Kind::Tray(k)) = h.map(|i| self.items[i].kind.clone()) {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            return Action::Tray(k, TrayMouse::Move, pt);
        }
        Action::None
    }

    /// Scene id of a pressable item.
    fn item_id(&self, idx: usize) -> Option<String> {
        match &self.items.get(idx)?.kind {
            Kind::Start => Some("start".into()),
            Kind::App(i) => Some(format!("app:{}", self.apps[*i].id)),
            Kind::Tray(k) => Some(format!("tray:{k:?}")),
            _ => None,
        }
    }

    /// Whether (x, y) in dock coordinates is on the resize grip along the bar's top edge.
    fn on_resize_grip(&self, x: i32, y: i32) -> bool {
        let (x, y) = (x as f32, y as f32);
        !self.settings.locked && self.revealed && y >= 0.0 && y < self.s(RESIZE_GRIP) && x >= self.bar_l && x <= self.bar_r
    }

    fn cursor_on_resize_grip(&self) -> bool {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        self.on_resize_grip(pt.x - self.win.left, pt.y - self.win.top)
    }

    /// Dragging the top edge: the icons (and with them the bar and the Start logo) follow
    /// the cursor, one logical pixel of size per pixel moved.
    fn on_resize_move(&mut self) {
        let Some((y0, icon0)) = self.resize else { return };
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let size = (icon0 + (y0 - pt.y) as f32 / self.scale).round().clamp(settings::ICON_MIN, settings::ICON_MAX);
        if size != self.settings.icon {
            self.settings.icon = size;
            self.place_window();
            self.layout();
            self.redraw();
        }
    }

    /// Ends a resize: saves the size, reserves the new height, redraws the icons sharp.
    fn end_resize(&mut self) -> bool {
        if self.resize.take().is_none() {
            return false;
        }
        unsafe {
            let _ = ReleaseCapture();
        }
        log!("dock: resized to {} px icons", self.settings.icon);
        self.settings.save();
        self.set_appbar_pos();
        self.layout();
        self.redraw();
        true
    }

    fn on_press(&mut self, x: i32, y: i32, left: bool) {
        self.release();
        crate::preview::hide();
        // A click before the preview's moment is up: no preview after it either, until the
        // cursor moves on to another item.
        self.preview_blocked = true;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_SHOW);
            let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_SETTLE);
        }
        if left && self.on_resize_grip(x, y) {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            self.resize = Some((pt.y, self.settings.icon));
            self.hover = None;
            self.update_hover(None);
            self.scene.set_light(None);
            unsafe { SetCapture(self.hwnd) };
            return;
        }
        let hit = self.hit(x, y);
        if let Some(id) = hit.and_then(|i| self.item_id(i)) {
            self.scene.press(&id, true);
            // A left press on an app or tray icon may turn into a drag.
            match (left, hit.map(|i| self.items[i].kind.clone())) {
                (true, Some(Kind::App(app))) => self.drag = Some(Drag { id: id.clone(), app, start_x: x, start_y: y, active: false, tray: None }),
                (true, Some(Kind::Tray(k))) => {
                    self.drag = Some(Drag { id: id.clone(), app: usize::MAX, start_x: x, start_y: y, active: false, tray: Some(k) })
                }
                _ => {}
            }
            self.pressed = Some(id);
            // Keep getting mouse input until the button comes up, even off the dock.
            unsafe { SetCapture(self.hwnd) };
        }
    }

    /// Moves a dragged app icon: past a few pixels it lifts and follows the cursor, and
    /// the others make room as it crosses their slots (within its group: pinned apps
    /// among pins, running apps among running apps).
    fn on_drag_move(&mut self, x: i32, y: i32) {
        let Some(d) = self.drag.as_mut() else { return };
        // Tray icons: a ghost follows the cursor; dropping it on the chevron or above the
        // dock sends the icon to the overflow.
        if let Some(key) = d.tray {
            let threshold = (6.0 * self.scale) as i32;
            if !d.active {
                if (x - d.start_x).abs().max((y - d.start_y).abs()) < threshold {
                    return;
                }
                d.active = true;
                let id = d.id.clone();
                self.pressed = None;
                self.scene.press(&id, false);
                self.scene.set_opacity(&id, 0.3);
                self.hover = None;
                self.update_hover(None);
                if let Some(icon) = tray::icons().into_iter().find(|i| i.key == key).and_then(|i| i.hicon) {
                    let mut pt = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                    }
                    let scale = self.scale;
                    crate::ghost::show(&mut self.scene.g, icon, pt, scale);
                }
            }
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            crate::ghost::move_to(pt);
            // Over the chevron or above the dock, a drop hides the icon: say so (its slot
            // nearly empties and the chevron lights up). The layout doesn't shift, so the
            // target can't move away from under the cursor.
            let out = self.drop_hides(pt);
            if out != self.tray_out {
                self.tray_out = out;
                let id = format!("tray:{key:?}");
                self.scene.set_opacity(&id, if out { 0.12 } else { 0.3 });
                let hover = self.hover;
                self.update_hover(hover);
            }
            // Among the dock's tray icons: it moves to the place nearest the cursor, and the
            // others make room.
            if !out {
                let mut keys = self.dock_tray_keys();
                let from = keys.iter().position(|k| *k == key);
                if let (Some(from), Some(to)) = (from, self.tray_slot_at(x as f32, y as f32)) {
                    if to != from {
                        let k = keys.remove(from);
                        keys.insert(to, k);
                        self.tray_order.arrange(&keys);
                        self.layout();
                        self.redraw();
                    }
                }
            }
            return;
        }
        if !d.active {
            if (x - d.start_x).abs() < (6.0 * self.scale) as i32 {
                return;
            }
            d.active = true;
            let id = d.id.clone();
            crate::preview::hide();
            self.pressed = None;
            self.scene.press(&id, false);
            self.scene.drag_move(x as f32);
            self.scene.drag_start(&id);
            self.hover = None;
            self.update_hover(None);
            self.scene.set_light(None);
        }
        self.scene.drag_move(x as f32);
        let Some(d) = self.drag.as_ref() else { return };
        let from = d.app;
        let pinned = self.apps[from].pin.is_some();
        let target = self
            .items
            .iter()
            .filter_map(|it| match it.kind {
                Kind::App(j) if self.apps[j].pin.is_some() == pinned => Some((j, ((it.l + it.r) / 2.0 - x as f32).abs())),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(j, _)| j);
        if let Some(to) = target.filter(|&to| to != from) {
            let app = self.apps.remove(from);
            self.apps.insert(to, app);
            if pinned {
                let p = self.pins.remove(from);
                self.pins.insert(to, p);
            } else {
                self.running_order = self.apps.iter().filter(|a| a.pin.is_none()).map(|a| a.id.clone()).collect();
            }
            if let Some(d) = self.drag.as_mut() {
                d.app = to;
            }
            self.layout();
            self.redraw();
        }
    }

    /// Where dropping a dragged dock tray icon sends it to the overflow: on the chevron, or
    /// anywhere above the dock.
    fn drop_hides(&self, pt: POINT) -> bool {
        let on_chevron = self.items.iter().find(|i| i.kind == Kind::Overflow).is_some_and(|i| {
            let (l, r) = (self.win.left as f32 + i.l, self.win.left as f32 + i.r);
            (pt.x as f32) >= l - 4.0 && (pt.x as f32) < r + 4.0 && pt.y >= self.win.top
        });
        on_chevron || pt.y < self.win.top
    }

    /// Ends a drag. Returns true if it was a real drag (so the release isn't a click).
    fn end_drag(&mut self) -> bool {
        let Some(d) = self.drag.take() else { return false };
        if !d.active {
            return false;
        }
        if let Some(key) = d.tray {
            crate::ghost::hide();
            self.scene.set_opacity(&d.id, 1.0);
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = ReleaseCapture();
            }
            self.tray_out = false;
            self.tray_order.save();
            if self.drop_hides(pt) {
                self.set_promoted(key, false);
            } else {
                let hover = self.hover;
                self.update_hover(hover);
            }
            return true;
        }
        self.scene.drag_end(&d.id);
        if self.apps.get(d.app).is_some_and(|a| a.pin.is_some()) {
            pins::save(&self.pins);
        }
        unsafe {
            let _ = ReleaseCapture();
        }
        true
    }

    fn release(&mut self) {
        if let Some(id) = self.pressed.take() {
            self.scene.press(&id, false);
            unsafe {
                let _ = ReleaseCapture();
            }
        }
    }

    fn on_leave(&mut self) {
        self.tracking = false;
        self.scene.set_light(None);
        self.hover = None;
        self.update_hover(None);
        if crate::preview::is_visible() {
            unsafe { SetTimer(Some(self.hwnd), TIMER_PREVIEW_HIDE, 220, None) };
        }
    }

    fn on_click(&mut self, x: i32, y: i32, button: u32, wheel: i32) -> Action {
        let Some(idx) = self.hit(x, y) else {
            // Start is open and the click is beside the search bar (where Start was before
            // the bar narrowed, say): back to the dock, at once.
            let beside = (x as f32) < self.bar_l || (x as f32) > self.bar_r;
            if self.searching && beside && matches!(button, WM_LBUTTONUP | WM_RBUTTONUP) {
                return Action::Start(false);
            }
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
            log!("dock: tray click at {x},{y} hit {k:?}");
        }
        let anchor = self.screen_anchor(idx);
        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        match (kind, button) {
            (Kind::Start, WM_LBUTTONUP) => Action::Start(false),
            (Kind::Power, WM_LBUTTONUP) => Action::Power(anchor),
            (Kind::Start, WM_RBUTTONUP) => Action::Menu(self.start_menu(), anchor),
            (Kind::App(i), WM_LBUTTONUP) => self.click_app(i, anchor),
            (Kind::App(i), WM_MBUTTONUP) => self.apps[i].launch_target().map(Action::Launch).unwrap_or(Action::None),
            (Kind::App(i), WM_RBUTTONUP) => Action::Menu(self.app_menu(i), anchor),
            (Kind::Tray(k), WM_RBUTTONUP) if ctrl_down() => Action::TrayPlacement(k, true, anchor),
            (Kind::Tray(k), WM_LBUTTONUP) => Action::Tray(k, TrayMouse::Left, cursor),
            (Kind::Tray(k), WM_LBUTTONDBLCLK) => Action::Tray(k, TrayMouse::Double, cursor),
            (Kind::Tray(k), WM_RBUTTONUP) => Action::Tray(k, TrayMouse::Right, cursor),
            (Kind::Overflow, WM_LBUTTONUP | WM_RBUTTONUP) => Action::Overflow(anchor),
            (Kind::Volume, WM_LBUTTONUP) => Action::Mixer(anchor),
            (Kind::Tray(k), WM_MBUTTONUP) => Action::Tray(k, TrayMouse::Middle, cursor),
            (Kind::Volume, WM_MOUSEWHEEL) => {
                status::adjust_volume(&self.status, 0.02 * (wheel as f32 / 120.0));
                Action::Redraw
            }
            (Kind::Volume, WM_MBUTTONUP) => {
                status::toggle_mute(&self.status);
                Action::Redraw
            }
            (Kind::Network | Kind::Battery, WM_LBUTTONUP) => Action::Run(status::open_quick_settings),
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
            (Kind::Clock, WM_LBUTTONUP) => Action::Calendar(anchor),
            (Kind::Clock, WM_RBUTTONUP) => Action::Menu(
                vec![
                    entry("Notifications  (Win+N)", Cmd::Run(status::open_notification_center)),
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

    /// Right-click on the dock itself (an empty spot).
    fn dock_menu(&self) -> Vec<Entry> {
        let mut v = vec![entry("Task Manager", Cmd::Launch("taskmgr.exe".into())), sep()];
        v.extend(self.dock_options());
        v
    }

    fn dock_options(&self) -> Vec<Entry> {
        let mut v = Vec::new();
        // A downloaded update: offered first (it's also applied at the next start anyway).
        if let Some(version) = crate::install::ready_version() {
            v.push(entry(format!("Restart to update to {version}"), Cmd::Run(crate::install::restart_to_update)));
            v.push(sep());
        }
        v.extend([
            Entry { text: "Auto-hide the dock".into(), cmd: Some(Cmd::ToggleAutohide), checked: self.settings.autohide },
            Entry { text: "Lock the dock size".into(), cmd: Some(Cmd::ToggleLock), checked: self.settings.locked },
            Entry { text: "Start with Windows".into(), cmd: Some(Cmd::ToggleAutostart), checked: crate::autostart::is_enabled() },
            sep(),
            entry(if self.taskbar.is_some() { "Quit dock and restore the taskbar" } else { "Quit dock" }, Cmd::Quit),
        ]);
        v
    }

    /// Right-click on Start: the taskbar's Win+X menu (the parts worth keeping), then the
    /// dock's own options.
    fn start_menu(&self) -> Vec<Entry> {
        let launch = |t: &str, target: &str| entry(t, Cmd::Launch(target.into()));
        let mut v = vec![
            launch("Installed apps", "ms-settings:appsfeatures"),
            launch("System", "ms-settings:about"),
            launch("Device Manager", "devmgmt.msc"),
            launch("Disk Management", "diskmgmt.msc"),
            sep(),
            launch("Terminal", "wt.exe"),
            entry("Terminal (Admin)", Cmd::Elevate("wt.exe".into())),
            launch("Task Manager", "taskmgr.exe"),
            launch("Settings", "ms-settings:"),
            launch("File Explorer", "explorer.exe"),
            entry("Run", Cmd::Run(status::open_run)),
            sep(),
            entry("Sleep", Cmd::Run(status::sleep)),
            entry("Restart", Cmd::Run(status::restart)),
            entry("Shut down", Cmd::Run(status::shut_down)),
            entry("Sign out", Cmd::Run(status::sign_out)),
            sep(),
        ];
        v.extend(self.dock_options());
        v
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
                if h != unsafe { GetForegroundWindow() } && self.flashing.insert(h.0 as isize) {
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

/// Showcase mode leaves this tray icon out: matched on its program and its tooltip.
fn showcase_hides_icon(i: &tray::TrayIcon) -> bool {
    crate::util::showcase_hides(&[i.exe.as_deref().unwrap_or(""), &i.tip])
}

/// WM_COPYDATA tag of `win-dock --showcase <words>`: the words, as UTF-16.
pub const COPYDATA_SHOWCASE: usize = 0x5D0C_A5E0;

fn work_area_bottom() -> i32 {
    let mut work = RECT::default();
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut work as *mut _ as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    work.bottom
}

fn ctrl_down() -> bool {
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0 }
}

fn window_icon(hwnd: HWND) -> Option<isize> {
    unsafe {
        let mut r = 0usize;
        SendMessageTimeoutW(hwnd, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0), SMTO_ABORTIFHUNG, 100, Some(&mut r));
        if r == 0 {
            r = GetClassLongPtrW(hwnd, GCLP_HICON);
        }
        if r == 0 { None } else { Some(r as isize) }
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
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
                    check_graphics();
                    let pruned = tray::prune_dead();
                    // Again after explorer restarted.
                    crate::taskband::hook_explorer();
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
                        if d.over_task_view {
                            // In case Task View closed without another window coming to the
                            // front (or the news was missed): back down when it's gone.
                            d.on_foreground(unsafe { GetForegroundWindow() });
                        }
                        if d.settings.autohide {
                            // No appbar, no ABN_FULLSCREENAPP: look for fullscreen apps here.
                            let full = d.fullscreen_in_front();
                            if full {
                                d.conceal();
                            }
                            d.set_fullscreen(full);
                        }
                        // Pick up "show on taskbar" changes (and entries explorer creates
                        // for new icons) every few seconds.
                        d.slow_ticks += 1;
                        let mut relayout = pruned;
                        if d.slow_ticks % 3 == 0 {
                            let before: Vec<bool> = tray::icons().iter().map(|i| d.is_promoted(i)).collect();
                            d.traycfg.reload();
                            let after: Vec<bool> = tray::icons().iter().map(|i| d.is_promoted(i)).collect();
                            relayout |= before != after;
                            d.recover_missing_icons();
                        }
                        if relayout {
                            d.layout();
                        }
                        d.refresh_windows(relayout);
                        d.scene.gc();
                    });
                }
                TIMER_REBROADCAST => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_REBROADCAST);
                    }
                    tray::reassert_topmost();
                    tray::broadcast_taskbar_created();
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
                TIMER_PREVIEW_SHOW | TIMER_PREVIEW_SETTLE => {
                    // Settled on the app, or rested on it long enough: whichever comes first.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_PREVIEW_SHOW);
                        let _ = KillTimer(Some(hwnd), TIMER_PREVIEW_SETTLE);
                    }
                    with_dock(|d| {
                        let Some(idx) = d.hover else { return };
                        if let Some(Kind::App(i)) = d.items.get(idx).map(|it| it.kind.clone()) {
                            if !d.apps[i].windows.is_empty() && d.drag.is_none() && d.resize.is_none() && !menu::is_open() {
                                d.show_preview(i, idx);
                            }
                        }
                    });
                }
                TIMER_AUTOHIDE => {
                    with_dock(|d| d.on_autohide_tick());
                }
                TIMER_BUTTONS_CREATED => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_BUTTONS_CREATED);
                    }
                    let wins: Vec<isize> = KNOWN.with(|k| k.borrow().iter().copied().collect());
                    let msg = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
                    for h in &wins {
                        unsafe {
                            let _ = SendNotifyMessageW(HWND(*h as _), msg, WPARAM(0), LPARAM(0));
                        }
                    }
                    log!("taskband: sent TaskbarButtonCreated to {} windows", wins.len());
                }
                TIMER_REGION => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_REGION);
                    }
                    if with_dock(|d| d.set_region(true)).is_none() {
                        unsafe { SetTimer(Some(hwnd), TIMER_REGION, 100, None) };
                    }
                }
                TIMER_WORKAREA_LOG => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_WORKAREA_LOG);
                    }
                    log!("dock: work area bottom {} (a moment later)", work_area_bottom());
                }
                TIMER_CONCEALED => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_CONCEALED);
                    }
                    with_dock(|d| d.on_concealed());
                }
                TIMER_PREVIEW_HIDE => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_PREVIEW_HIDE);
                    }
                    with_dock(|d| {
                        // Keep it only over the preview itself or an app that has windows.
                        let on_app_with_windows = d.hover.and_then(|i| d.items.get(i)).is_some_and(|it| match it.kind {
                            Kind::App(a) => !d.apps[a].windows.is_empty(),
                            _ => false,
                        });
                        if !crate::preview::cursor_inside() && !on_app_with_windows {
                            crate::preview::hide();
                        }
                    });
                }
                TIMER_LABEL_HIDE => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_LABEL_HIDE);
                    }
                    with_dock(|d| {
                        if !d.scene.label_shown && d.overlay_visible {
                            unsafe {
                                let _ = ShowWindow(d.overlay, SW_HIDE);
                            }
                            d.overlay_visible = false;
                        }
                    });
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
                TIMER_START_KEY => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_START_KEY);
                    }
                    if !crate::start::is_open() {
                        perform(hwnd, Action::Start(true));
                    }
                }
                TIMER_KEY_CAPTURE => {
                    log!("dock: Start didn't take the keyboard; letting held keys out");
                    end_key_capture();
                }
                TIMER_PEEK => {
                    with_dock(|d| d.on_peek_tick());
                }
                TIMER_PEEK_GONE => {
                    with_dock(|d| d.on_peek_gone());
                }
                TIMER_TASK_VIEW => {
                    with_dock(|d| d.on_task_view_tick());
                }
                _ => {}
            }
            return LRESULT(0);
        }
        crate::preview::WM_APP_PREVIEW_LEFT => {
            unsafe { SetTimer(Some(hwnd), TIMER_PREVIEW_HIDE, 220, None) };
            return LRESULT(0);
        }
        crate::install::WM_APP_UPDATE_READY => {
            log!("dock: an update is ready; Start shows a dot and the menus offer it");
            with_dock(|d| d.redraw());
            return LRESULT(0);
        }
        crate::start::WM_APP_START_QUERY => {
            with_dock(|d| d.redraw());
            return LRESULT(0);
        }
        crate::start::WM_APP_APPS => {
            crate::start::apps_changed();
            if let Some(scale) = with_dock(|d| d.scale) {
                crate::start::prefetch_icons(scale);
            }
            return LRESULT(0);
        }
        WM_APP_PEEK_END => {
            with_dock(|d| d.end_peek("a key"));
            return LRESULT(0);
        }
        WM_APP_FOREGROUND => {
            with_dock(|d| d.on_foreground(HWND(wp.0 as _)));
            return LRESULT(0);
        }
        crate::start::WM_APP_START_KEY => {
            // A tap of the Windows key: Start, or Start closed again. Not over a busy menu.
            log!("dock: Windows key tapped (Start {})", if crate::start::is_open() { "open, closing" } else { "closed, opening" });
            if crate::start::is_open() {
                with_dock(|d| d.peek_asked = true);
                crate::start::close();
                return LRESULT(0);
            }
            if menu::is_open() {
                menu::close();
            }
            // A moment later: explorer handles the key too (it reveals its hidden taskbar),
            // and Start should get the keyboard after that, not before.
            unsafe { SetTimer(Some(hwnd), TIMER_START_KEY, 40, None) };
            return LRESULT(0);
        }
        tray::WM_APP_TRAY_CHANGED | status::WM_APP_STATUS | crate::taskband::WM_APP_TASKBAND_CHANGED => {
            if with_dock(|d| {
                d.layout();
                d.redraw();
                if msg == crate::taskband::WM_APP_TASKBAND_CHANGED {
                    // Thumbnail buttons changed, maybe (play becomes pause).
                    d.refresh_preview();
                }
                if msg == tray::WM_APP_TRAY_CHANGED {
                    // An app removed its icon while the overflow showed it.
                    crate::overflow::icons_changed();
                }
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
                    with_dock(|d| d.set_fullscreen(full));
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => with_dock(|d| {
            if d.resize.is_some() {
                d.on_resize_move();
                return Action::None;
            }
            if d.settings.autohide && !d.revealed {
                // The cursor reached the screen-edge strip: bring the dock up (not over a
                // fullscreen game or video).
                if d.fullscreen_in_front() {
                    d.set_fullscreen(true);
                    return Action::None;
                }
                d.reveal();
            }
            if d.drag.is_some() && wp.0 & 0x0001 != 0 {
                // MK_LBUTTON held: a press on an app or tray icon that may be (or is) a drag.
                d.on_drag_move(get_x_lparam(lp.0), get_y_lparam(lp.0));
                if d.drag.as_ref().is_some_and(|g| g.active) {
                    return Action::None;
                }
            }
            d.on_mouse_move(get_x_lparam(lp.0), get_y_lparam(lp.0))
        })
        .unwrap_or(Action::None),
        WM_MOUSELEAVE => {
            with_dock(|d| d.on_leave());
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
            if msg == WM_LBUTTONDBLCLK {
                // A quick second click comes as a double-click instead of a press.
                LAST_PRESS.set(Some(std::time::Instant::now()));
            }
            // The dock never takes activation, so an open menu doesn't notice clicks here.
            if menu::is_open() {
                menu::close();
                return LRESULT(0);
            }
            match with_dock(|d| {
                if d.end_resize() || d.end_drag() {
                    return Action::None;
                }
                d.release();
                d.on_click(get_x_lparam(lp.0), get_y_lparam(lp.0), msg, 0)
            }) {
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
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            LAST_PRESS.set(Some(std::time::Instant::now()));
            if !menu::is_open() {
                with_dock(|d| d.on_press(get_x_lparam(lp.0), get_y_lparam(lp.0), msg == WM_LBUTTONDOWN));
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            with_dock(|d| {
                d.end_resize();
                if let Some(id) = d.pressed.take() {
                    d.scene.press(&id, false);
                }
                if let Some(drag) = d.drag.take() {
                    if drag.active && drag.tray.is_some() {
                        crate::ghost::hide();
                        d.scene.set_opacity(&drag.id, 1.0);
                        d.tray_out = false;
                        d.tray_order.save();
                    } else if drag.active {
                        d.scene.drag_end(&drag.id);
                        if d.apps.get(drag.app).is_some_and(|a| a.pin.is_some()) {
                            pins::save(&d.pins);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_COPYDATA => {
            let cds = unsafe { &*(lp.0 as *const windows::Win32::System::DataExchange::COPYDATASTRUCT) };
            if cds.dwData != COPYDATA_SHOWCASE {
                return LRESULT(0);
            }
            let words = if cds.lpData.is_null() || cds.cbData < 2 {
                String::new()
            } else {
                let n = cds.cbData as usize / 2;
                String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(cds.lpData as *const u16, n) })
            };
            crate::util::set_showcase(&words);
            log!("dock: showcase mode {}", if words.trim().is_empty() { "off".to_string() } else { format!("leaves out: {words}") });
            unsafe { SetTimer(Some(hwnd), TIMER_RELAYOUT, 10, None) };
            return LRESULT(1);
        }
        WM_SETCURSOR => {
            // The resize cursor along the bar's top edge (unless the size is locked).
            let sizing = with_dock(|d| d.resize.is_some() || d.cursor_on_resize_grip()).unwrap_or(false);
            if sizing && loword(lp.0 as usize) as u32 == HTCLIENT {
                unsafe {
                    SetCursor(LoadCursorW(None, IDC_SIZENS).ok());
                }
                return LRESULT(1);
            }
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        WM_DPICHANGED => {
            let dpi = loword(wp.0) as f32;
            with_dock(|d| {
                d.scale = dpi / 96.0;
                let band = (LABEL_BAND * d.scale).round();
                d.scene.set_scale(d.scale, band);
                d.set_appbar_pos();
                d.layout();
                d.redraw();
            });
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            check_graphics();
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
            let (shellhook, created, poke) = with_dock(|d| (d.shellhook_msg, d.taskbar_created_msg, d.poke_msg)).unwrap_or((0, 0, 0));
            if m != 0 && m == poke && !menu::is_open() {
                // --poke: open a pop-up without taking focus, for screenshots.
                if wp.0 != 5 {
                    // An auto-hidden dock comes up first, and stays up while the pop-up is open.
                    with_dock(|d| d.reveal());
                }
                if wp.0 == 5 {
                    // Toggle auto-hide, as the menu item does.
                    with_dock(|d| d.set_autohide(!d.settings.autohide));
                    return LRESULT(0);
                }
                if wp.0 == 4 || wp.0 == 6 {
                    // Preview of the first app with several windows (or any windows);
                    // 6 also peeks at its first window.
                    with_dock(|d| {
                        let pick = (0..d.apps.len())
                            .max_by_key(|&i| d.apps[i].windows.len())
                            .filter(|&i| !d.apps[i].windows.is_empty());
                        log!("dock: poke preview -> {:?}", pick.map(|i| d.apps[i].name.clone()));
                        if let Some(i) = pick {
                            if let Some(item) = d.items.iter().position(|it| it.kind == Kind::App(i)) {
                                d.show_preview(i, item);
                                unsafe { SetTimer(Some(hwnd), TIMER_PREVIEW_HIDE, 3500, None) };
                            }
                        }
                    });
                    if wp.0 == 6 {
                        crate::preview::peek_first();
                    }
                    return LRESULT(0);
                }
                let action = with_dock(|d| {
                    let find = |k: &Kind| d.items.iter().position(|i| &i.kind == k).map(|i| d.screen_anchor(i));
                    match wp.0 {
                        1 => find(&Kind::Overflow).map(Action::Overflow),
                        2 => find(&Kind::Volume).map(Action::Mixer),
                        3 => find(&Kind::Start).map(|a| Action::Menu(d.start_menu(), a)),
                        7 => find(&Kind::Clock).map(Action::Calendar),
                        8 => Some(Action::Start(false)),
                        _ => None,
                    }
                })
                .flatten();
                log!("dock: poke {} -> {}", wp.0, if action.is_some() { "opening" } else { "nothing to open" });
                if let Some(a) = action {
                    crate::popup::PASSIVE.with(|p| p.set(true));
                    perform(hwnd, a);
                }
                return LRESULT(0);
            }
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
