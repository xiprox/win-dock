//! Small helpers shared by every module: wide strings, window/process queries, logging.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowThreadProcessId, InternalGetWindowText};
use windows::core::PWSTR;

/// Everything the dock writes at runtime (log, taskbar restore state, pins, settings) lives
/// in one folder: `%LOCALAPPDATA%\rust-dock` for a release build, and `<project>\state` for
/// a debug build, so a dock under development never touches an installed one's files.
pub fn state_dir() -> PathBuf {
    #[cfg(debug_assertions)]
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("state");
    #[cfg(not(debug_assertions))]
    let dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("rust-dock");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Showcase mode (`rust-dock --showcase tixati,foo`): apps, tray icons and mixer rows whose
/// name or program path contains one of these words are left out, for screenshots.
static SHOWCASE: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn set_showcase(words: &str) {
    let list: Vec<String> = words.split([',', ';']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect();
    *SHOWCASE.lock().unwrap_or_else(|e| e.into_inner()) = list;
}

/// Whether showcase mode leaves out something described by `texts` (names, paths).
pub fn showcase_hides(texts: &[&str]) -> bool {
    let list = SHOWCASE.lock().unwrap_or_else(|e| e.into_inner());
    !list.is_empty() && texts.iter().any(|t| {
        let t = t.to_lowercase();
        list.iter().any(|w| t.contains(w.as_str()))
    })
}

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn log_line(s: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() % 100_000_000)
        .unwrap_or(0);
    let line = format!("[{now:>8}] {s}\n");
    eprint!("{line}");
    let mut guard = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = OpenOptions::new().create(true).append(true).open(state_dir().join("dock.log")).ok();
    }
    if let Some(f) = guard.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::util::log_line(&format!($($t)*)) };
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Reads a NUL-terminated UTF-16 string from a raw pointer.
pub unsafe fn from_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { p.to_string().unwrap_or_default() }
}

pub fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Window title without sending WM_GETTEXT, so a hung window can never block the dock.
pub fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { InternalGetWindowText(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// Full image path of a process. PROCESS_QUERY_LIMITED_INFORMATION works even for
/// elevated processes from a medium-integrity dock.
pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Seconds since a process started (None if it can't be opened).
pub fn process_age_secs(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows::Win32::System::Threading::GetProcessTimes;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut created, mut exited, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let r = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user);
        let _ = CloseHandle(h);
        r.ok()?;
        let now = GetSystemTimeAsFileTime();
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        Some(t(now).saturating_sub(t(created)) / 10_000_000)
    }
}

pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

pub fn hwnd_from_u32(v: u32) -> HWND {
    // Handles travel as 32-bit values in the tray protocol; USER handles sign-extend.
    HWND(v as i32 as isize as *mut core::ffi::c_void)
}

pub fn loword(v: usize) -> u16 {
    (v & 0xffff) as u16
}

pub fn hiword(v: usize) -> u16 {
    ((v >> 16) & 0xffff) as u16
}

pub fn makelong(lo: i32, hi: i32) -> isize {
    (((hi as u32 & 0xffff) << 16) | (lo as u32 & 0xffff)) as i32 as isize
}

pub fn get_x_lparam(lp: isize) -> i32 {
    (lp & 0xffff) as i16 as i32
}

pub fn get_y_lparam(lp: isize) -> i32 {
    ((lp >> 16) & 0xffff) as i16 as i32
}
