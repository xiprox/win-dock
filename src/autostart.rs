//! "Start with Windows", through a Task Scheduler task that runs this exe when you sign in.
//!
//! Not the usual Run registry entry: Windows starts those one after another after sign-in,
//! with a delay first, and the dock waited its turn behind every other startup app (measured
//! on 2026-12-13: 80 s after explorer, 12th of 13). A logon task starts the moment you sign in,
//! alongside everything else, and at normal priority (tasks default to below normal).
//!
//! Per user, so no admin rights: the task runs as you, only when you sign in. The installer
//! turns it on (install.rs), the uninstaller off, and the dock's menu either way. A Run entry
//! from an earlier version is moved over to the task; if Task Scheduler refuses, the Run
//! entry is the fallback.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};

use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};
use windows::core::{PCWSTR, w};

use crate::log;

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// Where Task Manager's Startup apps page records an entry it was told to leave out.
const APPROVED: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The task's (and the fallback Run value's) name: a development build has its own, so it
/// never takes the installed dock's place.
fn name() -> &'static str {
    if cfg!(debug_assertions) { "win-dock (development build)" } else { "win-dock" }
}

fn name_w() -> PCWSTR {
    if cfg!(debug_assertions) { w!("win-dock (development build)") } else { w!("win-dock") }
}

/// What the menu's checkbox shows: 0 not looked yet, 1 off, 2 on. Asking Task Scheduler
/// takes a moment, so it's asked once (`refresh`, at start) and kept in step by `set`.
static STATE: AtomicU8 = AtomicU8::new(0);

fn run_value_exists() -> bool {
    let mut size = 0u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, name_w(), RRF_RT_REG_SZ, None, None, Some(&mut size)) }.is_ok()
}

fn schtasks(args: &[&str]) -> bool {
    Command::new("schtasks.exe")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn task_exists() -> bool {
    schtasks(&["/Query", "/TN", name()])
}

pub fn is_enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        0 => {
            let on = task_exists() || run_value_exists();
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
        s => s == 2,
    }
}

/// Looks again (at start), and moves an earlier version's Run entry over to a logon task.
pub fn refresh() {
    let task = task_exists();
    let run = run_value_exists();
    if run && !task {
        log!("autostart: moving the Run entry to a logon task, which starts at sign-in without waiting its turn");
        set(true);
        return;
    }
    STATE.store(if task || run { 2 } else { 1 }, Ordering::Relaxed);
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The task: at your sign-in, as you, with no time limit (the default would stop the dock
/// after three days), at normal priority, on battery too.
fn task_xml(exe: &str, user: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts win-dock, which replaces the taskbar, as soon as you sign in.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
    </Exec>
  </Actions>
</Task>
"#,
        user = xml_escape(user),
        exe = xml_escape(exe)
    )
}

fn create_task(exe: &str) -> bool {
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => return false,
    };
    // schtasks reads the definition from a file, UTF-16 with a byte-order mark.
    let path = std::env::temp_dir().join(format!("win-dock-task-{}.xml", std::process::id()));
    let mut bytes = vec![0xFF, 0xFE];
    for unit in task_xml(exe, &user).encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    if std::fs::write(&path, bytes).is_err() {
        return false;
    }
    let ok = schtasks(&["/Create", "/TN", name(), "/XML", &path.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&path);
    ok
}

/// Starts this exe at sign-in from now on, or no longer.
pub fn set(on: bool) {
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let exe = exe.display().to_string();
            if create_task(&exe) {
                // The task does it now; an older Run entry would start a second copy later.
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, name_w());
                log!("autostart: on (a logon task)");
            } else {
                let command: Vec<u16> = format!("\"{exe}\"").encode_utf16().chain([0]).collect();
                let r = RegSetKeyValueW(HKEY_CURRENT_USER, RUN, name_w(), REG_SZ.0, Some(command.as_ptr() as _), (command.len() * 2) as u32);
                // Turned off in Task Manager's Startup apps before: the checkbox means it now.
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, APPROVED, name_w());
                log!("autostart: on (Task Scheduler refused; a Run entry instead: {})", if r.is_ok() { "set" } else { "couldn't set it" });
            }
            STATE.store(2, Ordering::Relaxed);
        } else {
            schtasks(&["/Delete", "/TN", name(), "/F"]);
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, name_w());
            log!("autostart: off");
            STATE.store(1, Ordering::Relaxed);
        }
    }
}
