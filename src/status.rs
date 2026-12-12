//! Clock, volume, network and battery: the parts of the Win11 tray that explorer draws
//! itself rather than through Shell_NotifyIcon. Polled on a background MTA thread, so the
//! out-of-process COM calls (network list, audio) never pump messages on the UI thread.
//!
//! Clicking them opens Windows' own flyouts (Quick Settings, notification center with the
//! calendar), which keep working with the taskbar hidden.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, DATE_LONGDATE, TIME_NOSECONDS};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_IEEE80211, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NLM_CONNECTIVITY_IPV4_INTERNET, NLM_CONNECTIVITY_IPV6_INTERNET, NetworkListManager,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_HIDE, SW_SHOWNORMAL, WM_APP};
use windows::core::{PCWSTR, w};

use crate::util::{from_wide, wide};

pub const WM_APP_STATUS: u32 = WM_APP + 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Net {
    #[default]
    Offline,
    Ethernet,
    Wifi,
    NoInternet,
}

#[derive(Clone, PartialEq, Default, Debug)]
pub struct Snapshot {
    pub time: String,
    pub date: String,
    pub long_date: String,
    pub volume: Option<(u32, bool)>,
    pub net: Net,
    pub battery: Option<(u32, bool)>,
    /// Unread notifications (0 when unknown).
    pub unread: u32,
}

/// Unread notifications, as the shell publishes them in the WNF state WNF_SHEL_NOTIFICATIONS
/// (0x0D83063EA3BC1035): a 32-bit count. Undocumented, so each new value is logged: it went
/// from 0 to 1 when a test toast arrived and back to 0 when it was removed (measured on
/// Windows 11, 2026-12-12).
pub fn unread_notifications() -> Option<u32> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type QueryFn = unsafe extern "system" fn(*const u64, *const core::ffi::c_void, *const core::ffi::c_void, *mut u32, *mut core::ffi::c_void, *mut u32) -> i32;
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let f: QueryFn = std::mem::transmute(GetProcAddress(ntdll, windows::core::s!("NtQueryWnfStateData"))?);
        let name: u64 = 0x0D83_063E_A3BC_1035;
        let (mut stamp, mut value, mut size) = (0u32, 0u32, 4u32);
        let status = f(&name, std::ptr::null(), std::ptr::null(), &mut stamp, &mut value as *mut u32 as *mut _, &mut size);
        (status == 0 && size == 4).then_some(value)
    }
}

pub type Shared = Arc<Mutex<Snapshot>>;

pub fn spawn(notify: HWND) -> Shared {
    let shared: Shared = Arc::new(Mutex::new(Snapshot::default()));
    let s2 = shared.clone();
    let notify = notify.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let nlm: Option<INetworkListManager> = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL).ok();
        let mut tick = 0u64;
        let mut net = Net::Offline;
        loop {
            // Network is the expensive one; every 5 s is plenty.
            if tick % 5 == 0 {
                net = network(nlm.as_ref());
            }
            let unread = unread_notifications().unwrap_or(0);
            let snap = Snapshot {
                time: time_string(),
                date: date_string(w!("ddd d MMM"), 0),
                long_date: date_string(PCWSTR::null(), DATE_LONGDATE.0),
                volume: volume(),
                net,
                battery: battery(),
                unread,
            };
            if s2.lock().map(|g| g.unread != unread).unwrap_or(false) {
                crate::log!("status: unread notifications {unread}");
            }
            let changed = {
                let mut g = s2.lock().unwrap();
                if *g != snap {
                    *g = snap;
                    true
                } else {
                    false
                }
            };
            if changed {
                let _ = PostMessageW(Some(HWND(notify as _)), WM_APP_STATUS, WPARAM(0), LPARAM(0));
            }
            tick += 1;
            std::thread::sleep(Duration::from_millis(1000));
        }
    });
    shared
}

fn time_string() -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, None, PCWSTR::null(), Some(&mut buf)) };
    if n > 0 { from_wide(&buf) } else { String::new() }
}

fn date_string(format: PCWSTR, flags: u32) -> String {
    use windows::Win32::Globalization::ENUM_DATE_FORMATS_FLAGS;
    let mut buf = [0u16; 128];
    let n = unsafe {
        GetDateFormatEx(PCWSTR::null(), ENUM_DATE_FORMATS_FLAGS(flags), None, format, Some(&mut buf), PCWSTR::null())
    };
    if n > 0 { from_wide(&buf) } else { String::new() }
}

fn endpoint() -> Option<IAudioEndpointVolume> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
        dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
    }
}

fn volume() -> Option<(u32, bool)> {
    unsafe {
        let ep = endpoint()?;
        let level = ep.GetMasterVolumeLevelScalar().ok()?;
        let mute = ep.GetMute().ok()?.as_bool();
        Some(((level * 100.0).round() as u32, mute))
    }
}

/// Mouse wheel on the volume glyph. Runs on the UI thread; MMDevAPI is in-process.
pub fn adjust_volume(shared: &Shared, delta: f32) {
    unsafe {
        if let Some(ep) = endpoint() {
            let cur = ep.GetMasterVolumeLevelScalar().unwrap_or(0.0);
            let new = (cur + delta).clamp(0.0, 1.0);
            let _ = ep.SetMasterVolumeLevelScalar(new, std::ptr::null());
            if new > 0.0 {
                let _ = ep.SetMute(false, std::ptr::null());
            }
            if let Ok(mut g) = shared.lock() {
                g.volume = Some(((new * 100.0).round() as u32, false));
            }
        }
    }
}

pub fn toggle_mute(shared: &Shared) {
    unsafe {
        if let Some(ep) = endpoint() {
            let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let _ = ep.SetMute(!m, std::ptr::null());
            if let Ok(mut g) = shared.lock() {
                if let Some(v) = g.volume.as_mut() {
                    v.1 = !m;
                }
            }
        }
    }
}

fn network(nlm: Option<&INetworkListManager>) -> Net {
    let mut kind = Net::Offline;
    unsafe {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size = 32 * 1024u32;
        let mut buf: Vec<u64> = vec![0; size as usize / 8];
        let mut r = GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut _), &mut size);
        if r == 111 {
            // ERROR_BUFFER_OVERFLOW
            buf = vec![0; size as usize / 8 + 1];
            r = GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut _), &mut size);
        }
        if r == 0 {
            let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
            while !p.is_null() {
                let a = &*p;
                let up = a.OperStatus == IfOperStatusUp;
                let real = a.IfType != IF_TYPE_SOFTWARE_LOOPBACK && a.IfType != IF_TYPE_TUNNEL;
                if up && real && !a.FirstGatewayAddress.is_null() {
                    if a.IfType == IF_TYPE_IEEE80211 {
                        kind = Net::Wifi;
                    } else if kind == Net::Offline {
                        kind = Net::Ethernet;
                    }
                }
                p = a.Next;
            }
        }
        if kind != Net::Offline {
            if let Some(nlm) = nlm {
                if let Ok(c) = nlm.GetConnectivity() {
                    if c.0 & (NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0) == 0 {
                        kind = Net::NoInternet;
                    }
                }
            }
        }
    }
    kind
}

fn battery() -> Option<(u32, bool)> {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s).ok()? };
    if s.BatteryFlag & 128 != 0 || s.BatteryLifePercent == 255 {
        return None; // no system battery
    }
    Some((s.BatteryLifePercent as u32, s.ACLineStatus == 1))
}

// ---- Windows' own flyouts ---------------------------------------------------------------

fn shell_open(target: &str) -> bool {
    let t = wide(target);
    let r = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL) };
    r.0 as isize > 32
}

fn press_combo(keys: &[VIRTUAL_KEY]) {
    let mut inputs = Vec::new();
    for &k in keys {
        let mut i = INPUT { r#type: INPUT_KEYBOARD, ..Default::default() };
        i.Anonymous.ki.wVk = k;
        inputs.push(i);
    }
    for &k in keys.iter().rev() {
        let mut i = INPUT { r#type: INPUT_KEYBOARD, ..Default::default() };
        i.Anonymous.ki.wVk = k;
        i.Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
        inputs.push(i);
    }
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

/// Quick Settings (Wi-Fi, volume, brightness, battery...). Win+A is what Windows binds it to;
/// the ms-actioncenter URI is the fallback if input injection is unavailable.
pub fn open_quick_settings() {
    press_combo(&[VK_LWIN, VK_A]);
}

/// Notification center with the calendar, what clicking the taskbar clock opens.
pub fn open_notification_center() {
    press_combo(&[VK_LWIN, VK_N]);
}

pub fn open_quick_settings_uri() -> bool {
    shell_open("ms-actioncenter:controlcenter/&showFooter=true")
}

pub fn open_notification_center_uri() -> bool {
    shell_open("ms-actioncenter:")
}

pub fn open_start_menu() {
    press_combo(&[VK_LWIN]);
}

/// The Run dialog (Win+R).
pub fn open_run() {
    press_combo(&[VK_LWIN, VK_R]);
}

// ---- Power (the Win+X menu's "Shut down or sign out") ------------------------------------

fn run_hidden(exe: &str, args: &str) {
    let (e, a) = (wide(exe), wide(args));
    crate::log!("status: {exe} {args}");
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(e.as_ptr()), PCWSTR(a.as_ptr()), None, SW_HIDE);
    }
}

pub fn sleep() {
    crate::log!("status: sleep");
    unsafe {
        let _ = windows::Win32::System::Power::SetSuspendState(false, false, false);
    }
}

pub fn restart() {
    run_hidden("shutdown.exe", "/r /t 0");
}

pub fn lock() {
    unsafe {
        let _ = windows::Win32::System::Shutdown::LockWorkStation();
    }
}

/// Like Start's Shut down: a hybrid shutdown, so fast startup still works.
pub fn shut_down() {
    run_hidden("shutdown.exe", "/s /hybrid /t 0");
}

pub fn sign_out() {
    run_hidden("shutdown.exe", "/l");
}

pub fn open_sound_settings() {
    shell_open("ms-settings:sound");
}

pub fn open_network_settings() {
    shell_open("ms-settings:network");
}
