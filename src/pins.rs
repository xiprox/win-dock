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

pub fn load() -> Vec<Pin> {
    let entries: Vec<String> = match std::fs::read_to_string(pins_file()) {
        Ok(s) => s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !l.starts_with('#')).collect(),
        Err(_) => {
            // First run: import the Windows taskbar's pins.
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
            save_entries(&v);
            log!("pins: imported {} pins from the Windows taskbar", v.len());
            v
        }
    };
    let pins: Vec<Pin> = entries.iter().map(|e| resolve(e)).collect();
    for p in &pins {
        log!("pins: {} target={:?} args={:?} aumid={:?}", p.name, p.target, p.args, p.aumid);
    }
    pins
}

fn save_entries(entries: &[String]) {
    let mut s = String::from("# rust-dock pins: a .lnk path, an exe path, or a packaged app AUMID per line\n");
    for e in entries {
        s.push_str(e);
        s.push('\n');
    }
    let _ = std::fs::write(pins_file(), s);
}

pub fn save(pins: &[Pin]) {
    save_entries(&pins.iter().map(|p| p.entry.clone()).collect::<Vec<_>>());
}

pub fn resolve(entry: &str) -> Pin {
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
    // Packaged app AUMID (e.g. Microsoft.WindowsCalculator_8wekyb3d8bbwe!App).
    Pin {
        name: entry.split('!').next().unwrap_or(entry).split('_').next().unwrap_or(entry).rsplit('.').next().unwrap_or(entry).to_string(),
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
