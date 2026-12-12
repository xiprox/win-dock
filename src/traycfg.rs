//! Windows 11's per-icon "show on taskbar" setting, which the dock uses to decide which
//! tray icons sit in the dock and which go to the overflow pop-up:
//! `HKCU\Control Panel\NotifyIconSettings\<id>` with `ExecutablePath` (known-folder GUID
//! prefixes like `{6D809377-...}\App\app.exe`), `UID` or `IconGuid`, and `IsPromoted`
//! (present and 1 only on icons shown on the taskbar).
//!
//! Changing it in the dock writes `IsPromoted` back, so the Windows taskbar shows the same
//! split if you go back to it.

use std::collections::HashMap;

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{GUID, PCWSTR};

use crate::log;
use crate::util::{from_wide, wide};

const ROOT: &str = "Control Panel\\NotifyIconSettings";

#[derive(Clone, Debug)]
pub struct Entry {
    pub subkey: String,
    pub exe: String,
    pub uid: Option<u32>,
    pub guid: Option<u128>,
    pub promoted: bool,
}

#[derive(Default)]
pub struct Settings {
    entries: Vec<Entry>,
    known_folders: HashMap<String, String>,
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Settings::default();
        s.reload();
        s
    }

    pub fn reload(&mut self) {
        let mut entries = Vec::new();
        for sub in subkeys() {
            let path = format!("{ROOT}\\{sub}");
            let Some(raw) = get_string(&path, "ExecutablePath") else { continue };
            let exe = self.resolve(&raw).to_lowercase();
            let guid = get_string(&path, "IconGuid").and_then(|g| parse_guid(&g)).map(|g| g.to_u128());
            entries.push(Entry { subkey: sub, exe, uid: get_dword(&path, "UID"), guid, promoted: get_dword(&path, "IsPromoted") == Some(1) });
        }
        self.entries = entries;
    }

    /// `{6D809377-...}\App\app.exe` -> `C:\Program Files\App\app.exe`.
    fn resolve(&mut self, raw: &str) -> String {
        if raw.starts_with('{') {
            if let Some(end) = raw.find('}') {
                let id = &raw[..=end];
                let base = match self.known_folders.get(id) {
                    Some(b) => Some(b.clone()),
                    None => {
                        let b = parse_guid(id).and_then(|g| unsafe {
                            let p = SHGetKnownFolderPath(&g, KF_FLAG_DEFAULT, None).ok()?;
                            let s = crate::util::from_pwstr(p);
                            CoTaskMemFree(Some(p.0 as _));
                            Some(s)
                        });
                        if let Some(b) = &b {
                            self.known_folders.insert(id.to_string(), b.clone());
                        }
                        b
                    }
                };
                if let Some(b) = base {
                    return format!("{b}{}", &raw[end + 1..]);
                }
            }
        }
        raw.to_string()
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn find(&self, exe: Option<&str>, uid: u32, guid: Option<u128>) -> Option<&Entry> {
        if let Some(g) = guid {
            if let Some(e) = self.entries.iter().find(|e| e.guid == Some(g)) {
                return Some(e);
            }
        }
        let exe = exe?.to_lowercase();
        self.entries.iter().find(|e| e.guid.is_none() && e.exe == exe && e.uid == Some(uid))
    }

    /// Writes `IsPromoted` for an icon's entry. Returns false if Windows has no entry for
    /// it (yet): explorer creates entries when it first sees an icon.
    pub fn set_promoted(&mut self, exe: Option<&str>, uid: u32, guid: Option<u128>, promoted: bool) -> bool {
        let Some(sub) = self.find(exe, uid, guid).map(|e| e.subkey.clone()) else { return false };
        let path = wide(&format!("{ROOT}\\{sub}"));
        let value: u32 = promoted as u32;
        let r = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                windows::core::w!("IsPromoted"),
                REG_DWORD.0,
                Some(&value as *const u32 as _),
                4,
            )
        };
        if r == ERROR_SUCCESS {
            if let Some(e) = self.entries.iter_mut().find(|e| e.subkey == sub) {
                e.promoted = promoted;
            }
            log!("traycfg: {sub} IsPromoted={value}");
            true
        } else {
            log!("traycfg: writing IsPromoted for {sub} failed ({r:?})");
            false
        }
    }
}

fn parse_guid(s: &str) -> Option<GUID> {
    GUID::try_from(s.trim().trim_start_matches('{').trim_end_matches('}')).ok()
}

fn subkeys() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        let root = wide(ROOT);
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(root.as_ptr()), None, KEY_READ, &mut key) != ERROR_SUCCESS {
            return out;
        }
        let mut i = 0u32;
        loop {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let r = RegEnumKeyExW(key, i, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None);
            if r != ERROR_SUCCESS {
                break;
            }
            out.push(from_wide(&buf[..len as usize]));
            i += 1;
        }
        let _ = RegCloseKey(key);
    }
    out
}

fn get_string(path: &str, name: &str) -> Option<String> {
    let p = wide(path);
    let n = wide(name);
    unsafe {
        let mut len = 0u32;
        if RegGetValueW(HKEY_CURRENT_USER, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_SZ, None, None, Some(&mut len)) != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u16; (len as usize / 2) + 1];
        let mut len2 = (buf.len() * 2) as u32;
        if RegGetValueW(HKEY_CURRENT_USER, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut len2)) != ERROR_SUCCESS {
            return None;
        }
        Some(from_wide(&buf))
    }
}

fn get_dword(path: &str, name: &str) -> Option<u32> {
    let p = wide(path);
    let n = wide(name);
    unsafe {
        let mut v = 0u32;
        let mut len = 4u32;
        if RegGetValueW(HKEY_CURRENT_USER, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut len)) == ERROR_SUCCESS {
            Some(v)
        } else {
            None
        }
    }
}
