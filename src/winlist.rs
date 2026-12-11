//! Which top-level windows deserve a dock entry, and which app each belongs to.
//!
//! The rules approximate what the Windows taskbar does, including the cases that make
//! naive EnumWindows-based docks wrong:
//!  * tool windows, owned windows and WS_EX_NOACTIVATE windows are skipped unless they opt in
//!    with WS_EX_APPWINDOW;
//!  * windows whose button was removed with ITaskbarList::DeleteTab are skipped;
//!  * cloaked windows: UWP placeholders and prelaunched apps are skipped, windows on another
//!    virtual desktop are kept and flagged;
//!  * UWP apps live in ApplicationFrameHost.exe, so their identity comes from the frame's
//!    AppUserModelID (or the hosted CoreWindow's package), not from the process;
//!  * packaged Win32 apps are grouped by their package AUMID;
//!  * apps that set a per-window AUMID (browser PWAs, Explorer) are grouped by it;
//!  * hung windows are replaced by DWM "Ghost" windows, which are mapped back to the hung app;
//!  * nothing here sends a message that a hung window could block on.

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::IVirtualDesktopManager;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PWSTR, s, w};

use crate::util::{class_name, process_path, window_pid, window_text};

#[derive(Clone, Debug)]
pub struct WinInfo {
    pub hwnd: HWND,
    pub title: String,
    pub class: String,
    pub pid: u32,
    /// Executable of the process that owns the app (the hosted app for UWP frames).
    pub exe: Option<String>,
    pub aumid: Option<String>,
    /// Lower-cased grouping key: the AUMID if there is one, else the exe path.
    pub app_id: String,
    pub minimized: bool,
    pub other_desktop: bool,
    pub hung: bool,
}

const DWM_CLOAKED_SHELL: u32 = 0x2;

/// IVirtualDesktopManager calls are cross-process COM calls into explorer. Made from the
/// UI thread (an STA), COM runs a modal loop while waiting that can re-enter our window
/// procedure and even discard mouse input. So they run on their own MTA thread and the UI
/// thread just waits on a channel, which pumps nothing.
pub struct DesktopOracle {
    tx: std::sync::mpsc::Sender<(isize, std::sync::mpsc::Sender<Option<bool>>)>,
}

impl DesktopOracle {
    pub fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<(isize, std::sync::mpsc::Sender<Option<bool>>)>();
        std::thread::spawn(move || unsafe {
            use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let vdm: Option<IVirtualDesktopManager> =
                CoCreateInstance(&windows::Win32::UI::Shell::VirtualDesktopManager, None, CLSCTX_ALL).ok();
            for (h, reply) in rx {
                let hwnd = HWND(h as _);
                let answer = vdm.as_ref().map(|vdm| {
                    let on_current = vdm.IsWindowOnCurrentVirtualDesktop(hwnd).map(|b| b.as_bool()).unwrap_or(true);
                    let desktop = vdm.GetWindowDesktopId(hwnd).unwrap_or_default();
                    !on_current && desktop != windows::core::GUID::zeroed()
                });
                let _ = reply.send(answer);
            }
        });
        DesktopOracle { tx }
    }

    /// Some(true) if the window lives on another virtual desktop.
    pub fn on_other_desktop(&self, hwnd: HWND) -> Option<bool> {
        let (rtx, rrx) = std::sync::mpsc::channel();
        self.tx.send((hwnd.0 as isize, rtx)).ok()?;
        rrx.recv_timeout(std::time::Duration::from_millis(250)).ok().flatten()
    }
}

/// Decides whether a top-level window gets a dock entry. `Err` carries the reason it doesn't,
/// which `--list` prints so every rule can be checked against real windows.
pub fn classify(hwnd: HWND, vdm: Option<&DesktopOracle>, own_pid: u32) -> Result<bool, &'static str> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return Err("invisible");
        }
        if window_pid(hwnd) == own_pid {
            return Err("our own window");
        }
        let class = class_name(hwnd);
        match class.as_str() {
            "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW" => return Err("shell window"),
            "Windows.UI.Core.CoreWindow" => return Err("bare CoreWindow (shell UI / hosted UWP content)"),
            _ => {}
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let app_window = ex & WS_EX_APPWINDOW.0 != 0;
        if ex & WS_EX_TOOLWINDOW.0 != 0 && !app_window {
            return Err("tool window");
        }
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
            if !owner.is_invalid() && !app_window {
                return Err("owned window");
            }
        }
        if ex & WS_EX_NOACTIVATE.0 != 0 && !app_window {
            return Err("no-activate window");
        }
        // Set by explorer when an app calls ITaskbarList::DeleteTab on the window.
        if !GetPropW(hwnd, w!("ITaskList_Deleted")).is_invalid() {
            return Err("ITaskbarList::DeleteTab");
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4);
        if cloaked != 0 {
            if cloaked & DWM_CLOAKED_SHELL != 0 {
                if vdm.and_then(|v| v.on_other_desktop(hwnd)) == Some(true) {
                    return Ok(true);
                }
                return Err("cloaked by shell (prelaunched/suspended UWP)");
            }
            return Err("cloaked by app");
        }
        Ok(false)
    }
}

pub fn window_aumid(hwnd: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let v = store.GetValue(&PKEY_AppUserModel_ID).ok()?;
        let p = PropVariantToStringAlloc(&v).ok()?;
        let s = crate::util::from_pwstr(p);
        CoTaskMemFree(Some(p.0 as _));
        if s.is_empty() { None } else { Some(s) }
    }
}

/// AUMID of a packaged process (UWP, MSIX-packaged Win32). None for classic desktop apps.
pub fn process_aumid(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut len = 0u32;
        let _ = GetApplicationUserModelId(h, &mut len, None);
        let mut result = None;
        if len > 0 && len < 1024 {
            let mut buf = vec![0u16; len as usize];
            if GetApplicationUserModelId(h, &mut len, Some(PWSTR(buf.as_mut_ptr()))).is_ok() {
                result = Some(crate::util::from_wide(&buf));
            }
        }
        let _ = CloseHandle(h);
        result
    }
}

/// `HungWindowFromGhostWindow` is exported by user32 but not in the SDK headers.
fn hung_window_from_ghost(ghost: HWND) -> Option<HWND> {
    type F = unsafe extern "system" fn(HWND) -> HWND;
    unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
        let p = GetProcAddress(user32, s!("HungWindowFromGhostWindow"))?;
        let f: F = std::mem::transmute(p);
        let h = f(ghost);
        if h.is_invalid() { None } else { Some(h) }
    }
}

/// Works out which app a (dock-eligible) window belongs to.
pub fn describe(hwnd: HWND, other_desktop: bool) -> WinInfo {
    let class = class_name(hwnd);
    let title = window_text(hwnd);
    let mut hung = unsafe { IsHungAppWindow(hwnd).as_bool() };
    // A ghost window stands in for a hung one: take the identity from the hung window.
    let identity_hwnd = if class == "Ghost" {
        hung = true;
        hung_window_from_ghost(hwnd).unwrap_or(hwnd)
    } else {
        hwnd
    };
    let mut pid = window_pid(identity_hwnd);
    let mut aumid = window_aumid(identity_hwnd);

    if class_name(identity_hwnd) == "ApplicationFrameWindow" {
        // UWP: the frame belongs to ApplicationFrameHost.exe; the real app is the CoreWindow
        // inside it (absent while the app is minimized/suspended, hence the AUMID first).
        if let Ok(core) = unsafe { FindWindowExW(Some(identity_hwnd), None, w!("Windows.UI.Core.CoreWindow"), None) } {
            let core_pid = window_pid(core);
            if core_pid != 0 && core_pid != pid {
                pid = core_pid;
                if aumid.is_none() {
                    aumid = process_aumid(core_pid);
                }
            }
        }
    }
    let exe = process_path(pid);
    if aumid.is_none() {
        aumid = process_aumid(pid);
    }
    let app_id = match (&aumid, &exe) {
        (Some(a), _) => a.to_lowercase(),
        (None, Some(e)) => e.to_lowercase(),
        (None, None) => format!("pid:{pid}"),
    };
    WinInfo {
        hwnd,
        title,
        class,
        pid,
        exe,
        aumid,
        app_id,
        minimized: unsafe { IsIconic(hwnd).as_bool() },
        other_desktop,
        hung,
    }
}

fn all_top_level() -> Vec<HWND> {
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let v = unsafe { &mut *(lp.0 as *mut Vec<HWND>) };
        v.push(hwnd);
        BOOL(1)
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Dock-eligible windows in z-order (most recently active first).
pub fn enumerate(vdm: Option<&DesktopOracle>) -> Vec<WinInfo> {
    let own = std::process::id();
    all_top_level()
        .into_iter()
        .filter_map(|h| classify(h, vdm, own).ok().map(|other| describe(h, other)))
        .collect()
}

/// `--list`: prints every visible top-level window with the verdict and the reason, so the
/// rules above can be checked against whatever is running.
pub fn dump(vdm: Option<&DesktopOracle>) {
    let own = std::process::id();
    let all = all_top_level();
    let mut invisible = 0;
    println!("{:<10} {:>6}  {:<44} {:<32} {}", "HWND", "PID", "VERDICT", "CLASS", "APP-ID | TITLE");
    for h in all {
        match classify(h, vdm, own) {
            Err("invisible") => invisible += 1,
            Err(reason) => {
                let title = window_text(h);
                println!(
                    "{:<10} {:>6}  {:<44} {:<32} {}",
                    format!("{:x}", h.0 as usize),
                    window_pid(h),
                    format!("skip: {reason}"),
                    trunc(&class_name(h), 32),
                    trunc(&title, 60)
                );
            }
            Ok(other) => {
                let info = describe(h, other);
                let mut verdict = "SHOW".to_string();
                if info.other_desktop {
                    verdict.push_str(" (other desktop)");
                }
                if info.minimized {
                    verdict.push_str(" (minimized)");
                }
                if info.hung {
                    verdict.push_str(" (hung)");
                }
                println!(
                    "{:<10} {:>6}  {:<44} {:<32} {} | {}",
                    format!("{:x}", h.0 as usize),
                    info.pid,
                    verdict,
                    trunc(&info.class, 32),
                    info.app_id,
                    trunc(&info.title, 60)
                );
            }
        }
    }
    println!("({invisible} invisible top-level windows not shown)");
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n - 1).collect::<String>() + "…" }
}

/// Activates a window the way a taskbar does: restore if minimized, then bring to front.
/// Our process just received the click, so it is allowed to set the foreground window.
pub fn activate(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        if !SetForegroundWindow(hwnd).as_bool() {
            // Foreground lock fallback: a synthetic Alt press makes us the last input sender.
            use windows::Win32::UI::Input::KeyboardAndMouse::*;
            let mut inputs = [INPUT::default(), INPUT::default()];
            inputs[0].r#type = INPUT_KEYBOARD;
            inputs[0].Anonymous.ki.wVk = VK_MENU;
            inputs[1].r#type = INPUT_KEYBOARD;
            inputs[1].Anonymous.ki.wVk = VK_MENU;
            inputs[1].Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

pub fn minimize(hwnd: HWND) {
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
    }
}

/// Same as the taskbar's "Close window": a polite SC_CLOSE, never a kill.
pub fn close(hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
    }
}
