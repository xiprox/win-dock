//! win-dock: a prototype macOS-style dock that replaces the Windows 11 taskbar.
//!
//!   win-dock                 run the dock (hides the taskbar, hosts the tray)
//!   win-dock --keep-taskbar  run without touching explorer's taskbar
//!   win-dock --no-tray       run without taking over the notification area
//!   win-dock --list          print every top-level window and why it is / isn't in the dock
//!   win-dock --restore       bring the taskbar back after the dock was killed

mod apps;
mod autostart;
mod calendar;
mod dock;
mod droptarget;
mod gfx;
mod ghost;
mod install;
mod menu;
mod mixer;
mod overflow;
mod pins;
mod popup;
mod preview;
mod scene;
mod search;
mod settings;
mod start;
mod status;
mod taskband;
mod taskbar;
mod tray;
mod traycfg;
mod trayorder;
mod util;
mod winlist;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::{BOOL, w};

unsafe extern "system" fn on_console_ctrl(_ctrl: u32) -> BOOL {
    // Ctrl+C / console closed: let the UI thread run the normal shutdown, which restores
    // the taskbar, then give it a moment before the system ends the process.
    dock::post_close();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    BOOL(1)
}

/// The logon task can start the dock before explorer has made its taskbar, which the dock
/// hides and stands in for: wait for it (up to half a minute).
fn wait_for_explorer() {
    let started = std::time::Instant::now();
    while taskbar::explorer_taskbars().is_empty() && started.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let waited = started.elapsed().as_millis();
    if waited >= 100 {
        log!("dock: waited {waited} ms for explorer's taskbar");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    // Velopack first: Setup and the uninstaller run us with hooks to handle (and the process
    // ends there), and a downloaded update is applied before the dock starts. Not for the
    // command-line tools (--quit and the like).
    let cli = args.iter().any(|a| a.starts_with("--") && !a.starts_with("--veloapp"));
    install::startup(cli);
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    if has("--restore") {
        taskbar::restore_from_state_file();
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--open") {
        // Test hook: open a Windows flyout through the same code the dock's clicks use.
        match args.get(i + 1).map(String::as_str) {
            Some("quick") => status::open_quick_settings(),
            Some("notifications") => status::open_notification_center(),
            Some("start") => status::open_start_menu(),
            Some("quick-uri") => println!("ok={}", status::open_quick_settings_uri()),
            Some("notifications-uri") => println!("ok={}", status::open_notification_center_uri()),
            _ => println!("--open quick|notifications|start|quick-uri|notifications-uri"),
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--poke") {
        // Test hook: ask the running dock to open a pop-up without taking focus (it closes
        // by itself after a few seconds), so it can be screenshotted mid-session.
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, RegisterWindowMessageW};
        let code = match args.get(i + 1).map(String::as_str) {
            Some("overflow") => 1,
            Some("mixer") => 2,
            Some("menu") => 3,
            Some("preview") => 4,
            Some("autohide") => 5,
            Some("peek") => 6,
            Some("calendar") => 7,
            Some("start") => 8,
            _ => {
                println!("--poke overflow|mixer|menu|calendar|start|preview|autohide|peek");
                return;
            }
        };
        unsafe {
            match FindWindowW(w!("WinDock"), None) {
                Ok(h) if !h.is_invalid() => {
                    let _ = PostMessageW(Some(h), RegisterWindowMessageW(w!("WinDockPoke")), WPARAM(code), LPARAM(0));
                }
                _ => println!("no running dock found"),
            }
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--showcase") {
        // Showcase mode for screenshots: the running dock leaves out the apps, tray icons and
        // mixer rows matching these words (comma-separated); no words turns it off.
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::System::DataExchange::COPYDATASTRUCT;
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SendMessageW, WM_COPYDATA};
        let words: Vec<u16> = args.get(i + 1).map(String::as_str).unwrap_or("").encode_utf16().collect();
        let cds = COPYDATASTRUCT { dwData: dock::COPYDATA_SHOWCASE, cbData: (words.len() * 2) as u32, lpData: words.as_ptr() as *mut _ };
        match unsafe { FindWindowW(w!("WinDock"), None) } {
            Ok(h) if !h.is_invalid() => unsafe {
                SendMessageW(h, WM_COPYDATA, Some(WPARAM(0)), Some(LPARAM(&cds as *const _ as isize)));
            },
            _ => println!("no running dock found"),
        }
        return;
    }
    if has("--quit") {
        // Ask a running dock to shut down cleanly (it restores the taskbar on the way out).
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
        match unsafe { FindWindowW(w!("WinDock"), None) } {
            Ok(h) if !h.is_invalid() => unsafe {
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                println!("asked the running dock to quit");
            },
            _ => println!("no running dock found"),
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--autostart") {
        // "Start with Windows" from a terminal: on, off, or how it stands.
        match args.get(i + 1).map(String::as_str) {
            Some("on") => autostart::set(true),
            Some("off") => autostart::set(false),
            _ => {}
        }
        println!("Start with Windows: {}", if autostart::is_enabled() { "on" } else { "off" });
        return;
    }
    if has("--pins") {
        // Runs the same pin sync the dock does at startup and prints the result.
        for (i, p) in pins::load().iter().enumerate() {
            println!("{:>2}. {:<22} {}", i + 1, p.name, p.entry);
        }
        return;
    }
    if has("--selftest-tray") {
        tray::selftest();
        return;
    }
    if has("--list") {
        winlist::dump(Some(&winlist::DesktopOracle::spawn()));
        return;
    }

    unsafe {
        let _mutex = CreateMutexW(None, true, w!("Local\\win-dock-singleton"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            eprintln!("win-dock is already running");
            return;
        }
        let _ = SetConsoleCtrlHandler(Some(on_console_ctrl), true);
    }

    // A panic inside a window procedure aborts the process; put the taskbar back first.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log!("PANIC: {info}");
        dock::emergency_restore();
        default_hook(info);
    }));

    log!("---- win-dock starting ----");
    // The shell: kept responsive while the rest of sign-in's startup apps load.
    unsafe {
        use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
    }
    let hide_taskbar = !has("--keep-taskbar");
    if hide_taskbar {
        wait_for_explorer();
    }
    dock::run(dock::Options { hide_taskbar, tray: !has("--no-tray") });
    // Everything is restored by now. Skip thread-local teardown of the compositor objects
    // (their destruction after the dispatcher queue is gone ended the process with an
    // error code).
    std::process::exit(0);
}
