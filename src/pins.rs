//! Pinned apps. On first run they are imported from the Windows taskbar's own pin folder
//! (`...\User Pinned\TaskBar\*.lnk`); after that `state/pins.txt` is the source of truth
//! (one entry per line: a .lnk path, an exe path, or a packaged app's AUMID).
//!
//! Matching a running window to a pin is the hard part. In order:
//!  1. AUMID: the shortcut's System.AppUserModel.ID vs the window's/package's AUMID;
//!  2. target path vs the window's exe;
//!  3. Squirrel installers (Discord, Slack, Teams classic...): the shortcut targets
//!     `Update.exe --processStart App.exe`, while the window runs `app-1.2.3\App.exe`.

use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{Interface, PCWSTR};

use crate::log;
use crate::util::{file_name, from_wide, state_dir, wide};
use crate::winlist::WinInfo;

#[derive(Clone, Debug)]
pub struct Pin {
    pub name: String,
    /// What ShellExecute opens: the .lnk, the exe, or `shell:AppsFolder\<AUMID>`.
    pub launch: String,
    pub entry: String,
    pub target: Option<String>,
    pub args: String,
    pub aumid: Option<String>,
}

impl Pin {
    /// Key used to group windows under this pin.
    pub fn id(&self) -> String {
        self.aumid.clone().or_else(|| self.target.clone()).unwrap_or_else(|| self.launch.clone()).to_lowercase()
    }

    pub fn matches(&self, w: &WinInfo) -> bool {
        if let (Some(a), Some(b)) = (&self.aumid, &w.aumid) {
            if a.eq_ignore_ascii_case(b) {
                return true;
            }
        }
        let Some(exe) = &w.exe else { return false };
        // The File Explorer pin is a shell link with only an AUMID, while its windows run
        // in explorer.exe and usually carry no window AUMID.
        if self.aumid.as_deref().is_some_and(|a| a.eq_ignore_ascii_case("Microsoft.Windows.Explorer"))
            && file_name(exe).eq_ignore_ascii_case("explorer.exe")
        {
            return true;
        }
        let Some(t) = &self.target else { return false };
        let (t, exe) = (normalize(t), normalize(exe));
        if t == exe {
            return true;
        }
        // Launcher stubs: the shortcut starts something in the install folder that then runs
        // the real exe from a versioned subfolder.
        //   Squirrel:        Slack\Update.exe --processStart slack.exe -> Slack\app-4.41.0\slack.exe
        //   Discord (2025+): Discord\Discord.exe --processStart Discord.exe -> Discord\phoenix-2.0.1\discord.exe
        let dir = &t[..t.len() - file_name(&t).len()];
        let started = self
            .args
            .to_lowercase()
            .split("--processstart")
            .nth(1)
            .map(|r| r.trim().trim_matches('"').split(['"', ' ']).next().unwrap_or("").to_string());
        let exe_name = file_name(&exe);
        let same_name = exe_name == file_name(&t) || started.as_deref() == Some(exe_name);
        same_name && exe.starts_with(dir) && !dir.is_empty()
    }
}

/// Lower-cases a path and drops the version folder of Scoop installs
/// (`scoop\apps\vscode\1.148.0\Code.exe` and `...\vscode\current\Code.exe` are one app).
fn normalize(p: &str) -> String {
    let p = p.to_lowercase();
    if let Some(i) = p.find("\\scoop\\apps\\") {
        let rest = &p[i + "\\scoop\\apps\\".len()..];
        let mut parts = rest.splitn(3, '\\');
        if let (Some(app), Some(_version), Some(tail)) = (parts.next(), parts.next(), parts.next()) {
            return format!("{}\\scoop\\apps\\{app}\\{tail}", &p[..i]);
        }
    }
    p
}

fn pins_file() -> std::path::PathBuf {
    state_dir().join("pins.txt")
}

fn taskbar_pin_dir() -> Option<std::path::PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    Some(std::path::PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar"))
}

/// The taskbar's pins as of the last sync, to tell what changed on the taskbar since.
fn snapshot_file() -> std::path::PathBuf {
    state_dir().join("pins-taskbar.txt")
}

fn read_list(path: &std::path::Path) -> Option<Vec<String>> {
    let s = std::fs::read_to_string(path).ok()?;
    Some(s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !l.starts_with('#')).collect())
}

fn write_list(path: &std::path::Path, header: &str, entries: &[String]) {
    let mut s = format!("# {header}\n");
    for e in entries {
        s.push_str(e);
        s.push('\n');
    }
    let _ = std::fs::write(path, s);
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn has(list: &[String], e: &str) -> bool {
    list.iter().any(|x| same(x, e))
}

/// Pins, kept in step with the Windows taskbar one way: on every start, pins added on
/// the taskbar since the last sync appear in the dock (next to their taskbar neighbour)
/// and pins removed there disappear; pins added or removed in the dock stay as they are.
/// The taskbar's own pins are never written.
pub fn load() -> Vec<Pin> {
    let now = taskbar_entries();
    let dock = read_list(&pins_file());
    let snapshot = read_list(&snapshot_file());
    let merged = match (dock, snapshot) {
        (None, _) => now.clone(),
        // First sync with order: the taskbar's order, then anything only the dock has.
        (Some(d), None) => {
            let mut v = now.clone();
            for e in d {
                if !has(&v, &e) {
                    v.push(e);
                }
            }
            v
        }
        (Some(mut d), Some(s)) => {
            let removed: Vec<String> = s.iter().filter(|e| !has(&now, e)).cloned().collect();
            d.retain(|e| !has(&removed, e));
            for (i, e) in now.iter().enumerate() {
                if has(&s, e) || has(&d, e) {
                    continue;
                }
                let after = now[..i].iter().rev().find_map(|p| d.iter().position(|x| same(x, p)));
                match after {
                    Some(p) => d.insert(p + 1, e.clone()),
                    None => d.insert(0, e.clone()),
                }
                log!("pins: new on the taskbar: {e}");
            }
            for e in &removed {
                log!("pins: removed from the taskbar: {e}");
            }
            d
        }
    };
    write_list(&pins_file(), "rust-dock pins, in order: a .lnk path, an exe path, or app:<AUMID>", &merged);
    write_list(&snapshot_file(), "the Windows taskbar's pins at the last sync (rust-dock reads, never writes, the taskbar)", &now);
    let pins: Vec<Pin> = merged.iter().map(|e| resolve(e)).collect();
    for p in &pins {
        log!("pins: {} entry={} target={:?} aumid={:?}", p.name, p.entry, p.target, p.aumid);
    }
    pins
}

/// The taskbar's pins in its own order, from the Taskband\Favorites blob: a list of
/// records `[u8 flag][u32 size][ITEMIDLIST]`, which the shell turns back into items
/// (shortcut files, or AppsFolder entries for packaged apps). Falls back to the shortcut
/// folder, unordered, if the blob is missing.
fn taskbar_entries() -> Vec<String> {
    let blob = favorites_blob();
    let mut out = Vec::new();
    if let Some(b) = &blob {
        let mut pos = 0usize;
        while pos + 5 <= b.len() {
            let size = u32::from_le_bytes(b[pos + 1..pos + 5].try_into().unwrap()) as usize;
            if size < 2 || pos + 5 + size > b.len() {
                break;
            }
            let mut pidl = b[pos + 5..pos + 5 + size].to_vec();
            pidl.extend_from_slice(&[0, 0, 0, 0]);
            if let Some(e) = entry_from_pidl(&pidl) {
                if !has(&out, &e) {
                    out.push(e);
                }
            }
            pos += 5 + size;
        }
    }
    if out.is_empty() {
        let mut v: Vec<String> = taskbar_pin_dir()
            .and_then(|d| std::fs::read_dir(d).ok())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
                    .map(|p| p.to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        log!("pins: no pin order from the taskbar, using the shortcut folder ({} pins)", v.len());
        return v;
    }
    log!("pins: the taskbar has {} pins", out.len());
    out
}

fn favorites_blob() -> Option<Vec<u8>> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW};
    unsafe {
        let key = windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Taskband");
        let name = windows::core::w!("Favorites");
        let mut len = 0u32;
        if RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_BINARY, None, None, Some(&mut len)).is_err() || len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as _), Some(&mut len)).ok().ok()?;
        buf.truncate(len as usize);
        Some(buf)
    }
}

const APPS_FOLDER: &str = "::{4234D49B-0245-4DF3-B780-3893943456E1}\\";

fn entry_from_pidl(pidl: &[u8]) -> Option<String> {
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromIDList};
    let item: IShellItem = unsafe { SHCreateItemFromIDList(pidl.as_ptr() as *const ITEMIDLIST).ok()? };
    entry_from_item(&item)
}

/// A pins.txt entry for a shell item: an AppsFolder app (`app:<id>`) or a file path.
pub fn entry_from_item(item: &windows::Win32::UI::Shell::IShellItem) -> Option<String> {
    use windows::Win32::UI::Shell::SIGDN_DESKTOPABSOLUTEPARSING;
    unsafe {
        let p = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING).ok()?;
        let s = crate::util::from_pwstr(p);
        CoTaskMemFree(Some(p.0 as _));
        if s.len() > APPS_FOLDER.len() && s[..APPS_FOLDER.len()].eq_ignore_ascii_case(APPS_FOLDER) {
            return Some(format!("app:{}", &s[APPS_FOLDER.len()..]));
        }
        if s.is_empty() || s.starts_with("::") {
            log!("pins: skipped an item the dock can't pin: {s}");
            return None;
        }
        // A file path (C:\..., \\server\...) is a shortcut or exe; anything else is the
        // app ID of an AppsFolder entry (packaged apps resolve to their bare AUMID).
        let is_path = s.get(1..3) == Some(":\\") || s.starts_with("\\\\");
        Some(if is_path { s } else { format!("app:{s}") })
    }
}

/// Display name of an AppsFolder entry (what Start shows).
fn apps_folder_name(aumid: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};
    unsafe {
        let p = wide(&format!("shell:AppsFolder\\{aumid}"));
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(p.as_ptr()), None).ok()?;
        let n = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = crate::util::from_pwstr(n);
        CoTaskMemFree(Some(n.0 as _));
        if s.is_empty() { None } else { Some(s) }
    }
}

pub fn save(pins: &[Pin]) {
    let entries: Vec<String> = pins.iter().map(|p| p.entry.clone()).collect();
    write_list(&pins_file(), "rust-dock pins, in order: a .lnk path, an exe path, or app:<AUMID>", &entries);
}

pub fn resolve(entry: &str) -> Pin {
    // AppsFolder entries: packaged apps and Start-menu apps, launched by AUMID.
    if let Some(aumid) = entry.strip_prefix("app:") {
        let name = apps_folder_name(aumid).unwrap_or_else(|| aumid.rsplit(['!', '\\']).next().unwrap_or(aumid).to_string());
        return Pin {
            name,
            launch: format!("shell:AppsFolder\\{aumid}"),
            entry: entry.to_string(),
            target: None,
            args: String::new(),
            aumid: Some(aumid.to_string()),
        };
    }
    let lower = entry.to_lowercase();
    if lower.ends_with(".lnk") {
        let name = std::path::Path::new(entry).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let (target, args, aumid) = read_link(entry).unwrap_or_default();
        return Pin { name, launch: entry.to_string(), entry: entry.to_string(), target, args, aumid };
    }
    if lower.ends_with(".exe") || entry.contains('\\') {
        let name = std::path::Path::new(entry).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        return Pin {
            name,
            launch: entry.to_string(),
            entry: entry.to_string(),
            target: Some(entry.to_string()),
            args: String::new(),
            aumid: None,
        };
    }
    // A bare AUMID (older pins.txt lines, "Pin to dock" on a packaged app).
    Pin {
        name: apps_folder_name(entry).unwrap_or_else(|| entry.split('!').next().unwrap_or(entry).to_string()),
        launch: format!("shell:AppsFolder\\{entry}"),
        entry: entry.to_string(),
        target: None,
        args: String::new(),
        aumid: Some(entry.to_string()),
    }
}

fn read_link(path: &str) -> Option<(Option<String>, String, Option<String>)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        let wpath = wide(path);
        pf.Load(PCWSTR(wpath.as_ptr()), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        let target = link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok().map(|_| from_wide(&buf)).filter(|s| !s.is_empty());
        let mut abuf = [0u16; 2048];
        let args = link.GetArguments(&mut abuf).ok().map(|_| from_wide(&abuf)).unwrap_or_default();
        let aumid = link.cast::<IPropertyStore>().ok().and_then(|ps| {
            let v = ps.GetValue(&PKEY_AppUserModel_ID).ok()?;
            let p = PropVariantToStringAlloc(&v).ok()?;
            let s = crate::util::from_pwstr(p);
            CoTaskMemFree(Some(p.0 as _));
            if s.is_empty() { None } else { Some(s) }
        });
        Some((target, args, aumid))
    }
}
