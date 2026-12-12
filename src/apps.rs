//! The apps Start lists under "All apps": every entry of the shell's AppsFolder, packaged apps
//! and Start menu shortcuts alike, by name and by the id that launches it
//! (`shell:AppsFolder\<id>`). Read on a background thread, since a few hundred entries take a
//! moment; the dock keeps the last list and reads it again whenever Start opens.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::UI::Shell::{BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::w;

#[derive(Clone, Debug, PartialEq)]
pub struct AppEntry {
    pub name: String,
    /// The AppsFolder id: a packaged app's AUMID, or a desktop app's own id or path.
    pub id: String,
}

static APPS: Mutex<Vec<AppEntry>> = Mutex::new(Vec::new());
static READING: AtomicBool = AtomicBool::new(false);

/// The list as last read: empty until the first read finishes.
pub fn list() -> Vec<AppEntry> {
    APPS.lock().map(|a| a.clone()).unwrap_or_default()
}

/// Reads the list again on a background thread, and posts `msg` to `notify` once it has
/// (unless a read is already under way).
pub fn refresh(notify: HWND, msg: u32) {
    if READING.swap(true, Ordering::SeqCst) {
        return;
    }
    let notify = notify.0 as isize;
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let found = read();
        crate::log!("apps: {} apps in {} ms", found.len(), started.elapsed().as_millis());
        if !found.is_empty() {
            if let Ok(mut a) = APPS.lock() {
                *a = found;
            }
        }
        READING.store(false, Ordering::SeqCst);
        unsafe {
            let _ = PostMessageW(Some(HWND(notify as _)), msg, WPARAM(0), LPARAM(0));
        }
    });
}

fn display_name(item: &IShellItem, kind: windows::Win32::UI::Shell::SIGDN) -> Option<String> {
    unsafe {
        let p = item.GetDisplayName(kind).ok()?;
        let s = crate::util::from_pwstr(p);
        CoTaskMemFree(Some(p.0 as _));
        Some(s)
    }
}

/// An AppsFolder entry that opens a document rather than a program (its id is the file's path).
fn is_document(id: &str) -> bool {
    let lower = id.to_lowercase();
    [".chm", ".txt", ".pdf", ".htm", ".html", ".url", ".rtf", ".md", ".log", ".ini", ".hlp", ".doc", ".docx"].iter().any(|ext| lower.ends_with(ext))
        || lower.starts_with("http://")
        || lower.starts_with("https://")
}

fn read() -> Vec<AppEntry> {
    let mut out: Vec<AppEntry> = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(w!("shell:AppsFolder"), None) else { return out };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else { return out };
        loop {
            let mut batch: [Option<IShellItem>; 32] = Default::default();
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            for item in batch.iter().take(fetched as usize).flatten() {
                let (Some(name), Some(id)) = (display_name(item, SIGDN_NORMALDISPLAY), display_name(item, SIGDN_PARENTRELATIVEPARSING)) else {
                    continue;
                };
                // Uninstallers, and shortcuts to documents (help files, readmes, web links):
                // not apps.
                let lower = name.to_lowercase();
                if name.trim().is_empty() || id.is_empty() || lower.starts_with("uninstall") || is_document(&id) {
                    continue;
                }
                // The same name twice (an app's shortcut in two Start folders) shows once.
                let name = name.trim().to_string();
                if !out.iter().any(|a| a.id.eq_ignore_ascii_case(&id) || a.name.eq_ignore_ascii_case(&name)) {
                    out.push(AppEntry { name, id });
                }
            }
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}
