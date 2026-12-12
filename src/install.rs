//! Installing, updating and uninstalling, through Velopack (https://velopack.io).
//!
//! The release's Setup.exe installs the dock for the current user (in %LocalAppData%\win-dock,
//! no admin rights), with a Start menu shortcut and an entry in Settings' installed apps, and
//! starts it. The install turns on "Start with Windows"; uninstalling quits the dock (which
//! puts the taskbar back) and turns it off again.
//!
//! Updates come from the GitHub releases: a while after it starts, and every few hours, the
//! dock looks for a newer version and downloads it in the background. Its menus then offer
//! "Restart to update"; otherwise it's applied the next time the dock starts (at sign-in),
//! before the dock hides the taskbar. A development build isn't installed, so it never
//! checks.

use std::sync::Mutex;

use velopack::sources::GithubSource;
use velopack::{UpdateCheck, UpdateInfo, UpdateManager, VelopackApp};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsWindow, PostMessageW, WM_APP, WM_CLOSE};
use windows::core::w;

use crate::log;

const REPO: &str = "https://github.com/xiprox/win-dock";
/// Posted to the dock when an update has been downloaded.
pub const WM_APP_UPDATE_READY: u32 = WM_APP + 10;
/// The first look a while after starting (not in the way of signing in), then every few hours.
const FIRST_CHECK_S: u64 = 90;
const CHECK_EVERY_S: u64 = 4 * 3600;

static READY: Mutex<Option<UpdateInfo>> = Mutex::new(None);

/// Velopack's part of starting up; the first thing main() does. Setup and the uninstaller run
/// the exe with arguments of their own: the hooks below run, and the process ends. A
/// downloaded update is applied here, before the dock starts, unless this is one of the
/// command-line tools (`cli`).
pub fn startup(cli: bool) {
    VelopackApp::build()
        .set_auto_apply_on_startup(!cli)
        .on_after_install_fast_callback(|v| {
            log!("install: {v} installed");
            crate::autostart::set(true);
        })
        .on_before_uninstall_fast_callback(|v| {
            log!("install: {v} being uninstalled");
            quit_running_dock();
            // In case the dock was killed instead: the taskbar comes back either way.
            crate::taskbar::restore_from_state_file();
            crate::autostart::set(false);
        })
        .run();
}

/// Asks a running dock to quit (it puts the taskbar back on the way out), and waits a few
/// seconds for it to be gone.
fn quit_running_dock() {
    let Ok(h) = (unsafe { FindWindowW(w!("WinDock"), None) }) else { return };
    if h.is_invalid() {
        return;
    }
    unsafe {
        let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    for _ in 0..80 {
        if !unsafe { IsWindow(Some(h)) }.as_bool() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn manager() -> Option<UpdateManager> {
    UpdateManager::new(GithubSource::new(REPO, None, false), None, None).ok()
}

/// Looks for updates in the background from now on, and downloads them; tells `notify` when
/// one is ready.
pub fn start_checks(notify: HWND) {
    let notify = notify.0 as isize;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(FIRST_CHECK_S));
        loop {
            let Some(um) = manager() else {
                log!("updates: not an installed copy (a development build?), so no update checks");
                return;
            };
            if READY.lock().map(|r| r.is_none()).unwrap_or(false) {
                match um.check_for_updates() {
                    Ok(UpdateCheck::UpdateAvailable(info)) => {
                        let version = info.TargetFullRelease.Version.clone();
                        log!("updates: {version} is out (this is {}); downloading", um.get_current_version_as_string());
                        match um.download_updates(&info, None) {
                            Ok(()) => {
                                if let Ok(mut r) = READY.lock() {
                                    *r = Some(*info);
                                }
                                log!("updates: {version} downloaded; it's applied at the next start");
                                unsafe {
                                    let _ = PostMessageW(Some(HWND(notify as _)), WM_APP_UPDATE_READY, WPARAM(0), LPARAM(0));
                                }
                            }
                            Err(e) => log!("updates: downloading {version} failed: {e}"),
                        }
                    }
                    Ok(_) => log!("updates: up to date ({})", um.get_current_version_as_string()),
                    Err(e) => log!("updates: couldn't check: {e}"),
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(CHECK_EVERY_S));
        }
    });
}

/// The version downloaded and waiting, if any.
pub fn ready_version() -> Option<String> {
    READY.lock().ok()?.as_ref().map(|i| i.TargetFullRelease.Version.clone())
}

/// "Restart to update": the updater waits for the dock to quit (cleanly, so the taskbar is
/// put back meanwhile), applies the update and starts the new dock.
pub fn restart_to_update() {
    let Some(info) = READY.lock().ok().and_then(|r| r.clone()) else { return };
    let Some(um) = manager() else { return };
    match um.wait_exit_then_apply_updates(&info, true, true, Vec::<String>::new()) {
        Ok(()) => {
            log!("updates: restarting into {}", info.TargetFullRelease.Version);
            crate::dock::post_close();
        }
        Err(e) => log!("updates: couldn't start the updater: {e}"),
    }
}
