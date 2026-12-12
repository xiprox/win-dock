//! "Start with Windows": a value under HKCU\Software\Microsoft\Windows\CurrentVersion\Run that
//! starts this exe when you sign in. Per user, so no admin rights; the installer turns it on
//! (install.rs) and the dock's menu turns it off and on.

use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};
use windows::core::{PCWSTR, w};

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// Where Task Manager's Startup apps page records an entry it was told to leave out.
const APPROVED: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");

/// The value's name: a development build has its own, so it never takes the installed
/// dock's place.
fn name() -> PCWSTR {
    if cfg!(debug_assertions) { w!("win-dock (development build)") } else { w!("win-dock") }
}

pub fn is_enabled() -> bool {
    let mut size = 0u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, name(), RRF_RT_REG_SZ, None, None, Some(&mut size)) }.is_ok()
}

/// Starts this exe at sign-in from now on, or no longer.
pub fn set(on: bool) {
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let command: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain([0]).collect();
            let r = RegSetKeyValueW(HKEY_CURRENT_USER, RUN, name(), REG_SZ.0, Some(command.as_ptr() as _), (command.len() * 2) as u32);
            // Turned off in Task Manager's Startup apps before: the checkbox means it now.
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, APPROVED, name());
            crate::log!("autostart: on ({})", if r.is_ok() { "set" } else { "couldn't set the Run value" });
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, name());
            crate::log!("autostart: off");
        }
    }
}
