//! The volume pop-up: master volume plus a per-app mixer with live level meters, on the
//! shared pop-up card. Drag a slider (or scroll over a row) to set a level, click a row's
//! icon to mute it. Core Audio throughout: the default output endpoint for the master
//! row, one row per audio session (grouped by process) for the apps.

use std::cell::RefCell;

use windows::UI::Composition::SpriteVisual;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, Surface};
use crate::popup::{self, Card};
use crate::util::{get_x_lparam, get_y_lparam};

const ACCENT: Rgba = Rgba(0.36, 0.68, 1.0, 1.0);
const TIMER_METERS: usize = 1;

enum Target {
    Master(IAudioEndpointVolume),
    App(ISimpleAudioVolume),
}

impl Target {
    fn read(&self) -> (f32, bool) {
        unsafe {
            match self {
                Target::Master(e) => (e.GetMasterVolumeLevelScalar().unwrap_or(0.0), e.GetMute().map(|b| b.as_bool()).unwrap_or(false)),
                Target::App(v) => (v.GetMasterVolume().unwrap_or(0.0), v.GetMute().map(|b| b.as_bool()).unwrap_or(false)),
            }
        }
    }
    fn set(&self, v: f32) {
        unsafe {
            let _ = match self {
                Target::Master(e) => e.SetMasterVolumeLevelScalar(v, std::ptr::null()),
                Target::App(s) => s.SetMasterVolume(v, std::ptr::null()),
            };
        }
    }
    fn set_mute(&self, m: bool) {
        unsafe {
            let _ = match self {
                Target::Master(e) => e.SetMute(m, std::ptr::null()),
                Target::App(s) => s.SetMute(m, std::ptr::null()),
            };
        }
    }
}

struct Row {
    target: Target,
    meter: Option<IAudioMeterInformation>,
    icon_rect: (f32, f32, f32, f32),
    track: (f32, f32, f32),
    row_rect: (f32, f32),
    icon: SpriteVisual,
    fill: SpriteVisual,
    thumb: SpriteVisual,
    level: SpriteVisual,
    pct: SpriteVisual,
    value: f32,
    muted: bool,
}

struct State {
    card: Card,
    g: Gfx,
    scale: f32,
    rows: Vec<Row>,
    dragging: Option<usize>,
    footer: (f32, f32),
    footer_hl: SpriteVisual,
    open_settings: bool,
    done: bool,
    ticks: u32,
}

thread_local! {
    static MIXER: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn is_open() -> bool {
    MIXER.with(|m| m.try_borrow().map(|m| m.is_some()).unwrap_or(true))
}

pub fn close() {
    MIXER.with(|m| {
        if let Ok(mut m) = m.try_borrow_mut() {
            if let Some(s) = m.as_mut() {
                s.done = true;
            }
        }
    });
}

struct SessionInfo {
    name: String,
    exe: Option<String>,
    volume: ISimpleAudioVolume,
    meter: Option<IAudioMeterInformation>,
}

fn device() -> Option<IMMDevice> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        en.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()
    }
}

fn device_name(dev: &IMMDevice) -> Option<String> {
    unsafe {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let v = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let p = PropVariantToStringAlloc(&v).ok()?;
        let s = crate::util::from_pwstr(p);
        CoTaskMemFree(Some(p.0 as _));
        Some(s)
    }
}

/// Audio sessions on the default output, one per process (system sounds last).
fn sessions(dev: &IMMDevice) -> Vec<SessionInfo> {
    let mut out: Vec<(bool, SessionInfo)> = Vec::new();
    let mut seen = Vec::new();
    unsafe {
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return Vec::new() };
        let Ok(en) = mgr.GetSessionEnumerator() else { return Vec::new() };
        let n = en.GetCount().unwrap_or(0);
        for i in 0..n {
            let Ok(ctl) = en.GetSession(i) else { continue };
            if ctl.GetState().map(|s| s == AudioSessionStateExpired).unwrap_or(true) {
                continue;
            }
            let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
            let system = ctl2.IsSystemSoundsSession() == S_OK;
            let pid = ctl2.GetProcessId().unwrap_or(0);
            if !system && (pid == 0 || seen.contains(&pid)) {
                continue;
            }
            seen.push(pid);
            let Ok(volume) = ctl.cast::<ISimpleAudioVolume>() else { continue };
            let meter = ctl.cast::<IAudioMeterInformation>().ok();
            let exe = if system { None } else { crate::util::process_path(pid) };
            let name = if system {
                "System sounds".to_string()
            } else {
                crate::dock::app_name(None, exe.as_deref()).unwrap_or_else(|| format!("Process {pid}"))
            };
            out.push((system, SessionInfo { name, exe, volume, meter }));
        }
    }
    out.sort_by_key(|(system, s)| (*system, s.name.to_lowercase()));
    out.into_iter().map(|(_, s)| s).collect()
}

/// Opens the mixer above `anchor`. Returns true if "Sound settings" was chosen.
pub fn show(g: &mut Gfx, anchor: POINT, scale: f32, mon: RECT) -> bool {
    let Some(dev) = device() else {
        crate::log!("mixer: no default audio output");
        return false;
    };
    let s = scale;
    let px = |v: f32| (v * s).round();
    let master_vol: Option<IAudioEndpointVolume> = unsafe { dev.Activate(CLSCTX_ALL, None).ok() };
    let master_meter: Option<IAudioMeterInformation> = unsafe { dev.Activate(CLSCTX_ALL, None).ok() };
    let Some(master_vol) = master_vol else {
        crate::log!("mixer: no endpoint volume");
        return false;
    };
    let apps = sessions(&dev);
    crate::log!("mixer: opening with {} app session(s)", apps.len());

    let card_w = px(360.0);
    let pad = px(12.0);
    let header_h = px(34.0);
    let row_h = px(52.0);
    let footer_h = px(36.0);
    let card_h = header_h + row_h + if apps.is_empty() { 0.0 } else { px(9.0) + row_h * apps.len() as f32 } + px(9.0) + footer_h + px(4.0);
    let Some(card) = popup::open(g, w!("RustDockMixer"), Some(wndproc), card_w, card_h, anchor, s, mon) else { return false };
    let content = card.content.clone();

    // Header: "Volume" and the output device.
    if let Some(l) = g.layout("Volume", 13.0 * s, true, 0, card_w) {
        if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 1.0))) {
            let _ = popup::sprite(g, &content, &surf, pad, (header_h - surf.h) / 2.0 + px(2.0));
        }
    }
    if let Some(name) = device_name(&dev) {
        if let Some(l) = g.layout(&name, 11.5 * s, false, 0, card_w * 0.6) {
            if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.55))) {
                let _ = popup::sprite(g, &content, &surf, card_w - pad - surf.w, (header_h - surf.h) / 2.0 + px(2.0));
            }
        }
    }

    let mut rows = Vec::new();
    let mut y = header_h;
    let master_name = "All sound".to_string();
    if let Some(r) = make_row(g, &content, Target::Master(master_vol), master_meter, &master_name, None, y, card_w, s) {
        rows.push(r);
    }
    y += row_h;
    if !apps.is_empty() {
        let _ = popup::solid(g, &content, Rgba(1.0, 1.0, 1.0, 0.08), pad, y + px(4.0), card_w - pad * 2.0, 1.0, 0.0);
        y += px(9.0);
        for a in apps {
            if let Some(r) = make_row(g, &content, Target::App(a.volume), a.meter, &a.name, a.exe.as_deref(), y, card_w, s) {
                rows.push(r);
            }
            y += row_h;
        }
    }
    let _ = popup::solid(g, &content, Rgba(1.0, 1.0, 1.0, 0.08), pad, y + px(4.0), card_w - pad * 2.0, 1.0, 0.0);
    y += px(9.0);
    let footer_hl = popup::highlight(g, &content, s).ok();
    if let Some(l) = g.layout("Sound settings", 12.5 * s, false, 0, card_w) {
        if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.85))) {
            let _ = popup::sprite(g, &content, &surf, pad + px(4.0), y + (footer_h - surf.h) / 2.0);
        }
    }
    let Some(footer_hl) = footer_hl else { return false };
    let hwnd = card.hwnd;
    let mut state = State { card, g: g.clone(), scale: s, rows, dragging: None, footer: (y, y + footer_h), footer_hl, open_settings: false, done: false, ticks: 0 };
    for i in 0..state.rows.len() {
        refresh_row(&mut state, i, true);
    }
    unsafe { SetTimer(Some(hwnd), TIMER_METERS, 33, None) };
    MIXER.with(|m| *m.borrow_mut() = Some(state));
    popup::modal_loop(|| MIXER.with(|m| m.borrow().as_ref().map(|s| s.done).unwrap_or(true)));
    let state = MIXER.with(|m| m.borrow_mut().take());
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_METERS);
        let _ = DestroyWindow(hwnd);
    }
    state.map(|s| s.open_settings).unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
fn make_row(
    g: &mut Gfx,
    parent: &windows::UI::Composition::ContainerVisual,
    target: Target,
    meter: Option<IAudioMeterInformation>,
    name: &str,
    exe: Option<&str>,
    top: f32,
    card_w: f32,
    s: f32,
) -> Option<Row> {
    let px = |v: f32| (v * s).round();
    let pad = px(12.0);
    let icon_sz = px(22.0);
    let icon_surf: Option<Surface> = exe.and_then(|e| g.shell_icon(e, icon_sz)).or_else(|| g.text("\u{E767}", 17.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.95)));
    let icon_x = pad;
    let icon_y = top + px(15.0);
    let icon = match &icon_surf {
        Some(surf) => popup::sprite(g, parent, surf, icon_x + (icon_sz - surf.w) / 2.0, icon_y + (icon_sz - surf.h) / 2.0).ok()?,
        None => g.c.CreateSpriteVisual().ok()?,
    };
    let x0 = pad + px(36.0);
    let x1 = card_w - pad - px(46.0);
    if let Some(l) = g.layout(name, 12.0 * s, false, 0, x1 - x0) {
        if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.8))) {
            let _ = popup::sprite(g, parent, &surf, x0 - 1.0, top + px(7.0));
        }
    }
    let ty = top + px(34.0);
    let th = px(4.0);
    let _ = popup::solid(g, parent, Rgba(1.0, 1.0, 1.0, 0.18), x0, ty - th / 2.0, x1 - x0, th, th / 2.0);
    let fill = popup::solid(g, parent, ACCENT, x0, ty - th / 2.0, 0.0, th, th / 2.0).ok()?;
    let level = popup::solid(g, parent, Rgba(1.0, 1.0, 1.0, 0.35), x0, ty + px(5.0), 0.0, px(2.0), px(1.0)).ok()?;
    let knob = px(14.0);
    let thumb = popup::solid(g, parent, Rgba(1.0, 1.0, 1.0, 1.0), x0 - knob / 2.0, ty - knob / 2.0, knob, knob, knob / 2.0).ok()?;
    let pct = g.c.CreateSpriteVisual().ok()?;
    parent.Children().ok()?.InsertAtTop(&pct).ok()?;
    Some(Row {
        target,
        meter,
        icon_rect: (icon_x - px(4.0), icon_y - px(4.0), icon_x + icon_sz + px(4.0), icon_y + icon_sz + px(4.0)),
        track: (x0, x1, ty),
        row_rect: (top, top + px(52.0)),
        icon,
        fill,
        thumb,
        level,
        pct,
        value: -1.0,
        muted: false,
    })
}

/// Re-reads a row's level and mute state and updates its visuals if they changed.
fn refresh_row(s: &mut State, i: usize, force: bool) {
    let (v, m) = s.rows[i].target.read();
    let r = &s.rows[i];
    if !force && (v - r.value).abs() < 0.001 && m == r.muted {
        return;
    }
    apply(s, i, v, m);
}

fn apply(s: &mut State, i: usize, v: f32, m: bool) {
    let sc = s.scale;
    let px = |x: f32| (x * sc).round();
    let pct_text = format!("{}", (v * 100.0).round() as u32);
    let pct_surf = s.g.layout(&pct_text, 12.0 * sc, false, 0, 200.0).and_then(|l| s.g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.85))));
    let r = &mut s.rows[i];
    r.value = v;
    r.muted = m;
    let (x0, x1, ty) = r.track;
    let w = (x1 - x0) * v.clamp(0.0, 1.0);
    let knob = px(14.0);
    let _ = r.fill.SetSize(Vector2 { X: w, Y: px(4.0) });
    let _ = r.fill.SetOpacity(if m { 0.35 } else { 1.0 });
    let _ = r.thumb.SetOffset(Vector3 { X: (x0 + w - knob / 2.0).round(), Y: (ty - knob / 2.0).round(), Z: 0.0 });
    let _ = r.icon.SetOpacity(if m { 0.35 } else { 1.0 });
    if let Some(surf) = pct_surf {
        let _ = r.pct.SetBrush(&surf.brush);
        let _ = r.pct.SetSize(Vector2 { X: surf.w, Y: surf.h });
        let _ = r.pct.SetOffset(Vector3 { X: (x1 + px(34.0) - surf.w).round(), Y: (ty - surf.h / 2.0).round(), Z: 0.0 });
    }
}

fn set_from_x(s: &mut State, i: usize, x: f32) {
    let (x0, x1, _) = s.rows[i].track;
    let v = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
    s.rows[i].target.set(v);
    let m = if v > 0.0 && s.rows[i].muted {
        s.rows[i].target.set_mute(false);
        false
    } else {
        s.rows[i].muted
    };
    apply(s, i, v, m);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = MIXER.with(|m| {
        let Ok(mut guard) = m.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.card.hwnd != hwnd {
            return false;
        }
        let (l, t, r, b) = s.card.rect;
        let (x, y) = (get_x_lparam(lp.0) as f32 - l, get_y_lparam(lp.0) as f32 - t);
        let inside = x >= 0.0 && x < r - l && y >= 0.0 && y < b - t;
        let sc = s.scale;
        let px = |v: f32| (v * sc).round();
        let on_track = |s: &State, x: f32, y: f32| {
            s.rows.iter().position(|row| {
                let (x0, x1, ty) = row.track;
                x >= x0 - px(10.0) && x <= x1 + px(10.0) && (y - ty).abs() <= px(12.0)
            })
        };
        match msg {
            WM_LBUTTONDOWN => {
                if let Some(i) = on_track(s, x, y) {
                    s.dragging = Some(i);
                    set_from_x(s, i, x);
                    unsafe { SetCapture(hwnd) };
                } else if let Some(i) = s.rows.iter().position(|row| {
                    let (a, bb, c, d) = row.icon_rect;
                    x >= a && x < c && y >= bb && y < d
                }) {
                    let m = !s.rows[i].muted;
                    s.rows[i].target.set_mute(m);
                    let v = s.rows[i].value;
                    apply(s, i, v, m);
                } else if inside && y >= s.footer.0 && y < s.footer.1 {
                    s.open_settings = true;
                    s.done = true;
                } else if !inside {
                    s.done = true;
                }
                true
            }
            WM_MOUSEMOVE => {
                if let Some(i) = s.dragging {
                    set_from_x(s, i, x);
                } else {
                    let on_footer = inside && y >= s.footer.0 && y < s.footer.1;
                    let w = r - l;
                    popup::place(&s.footer_hl, on_footer.then(|| (px(4.0), s.footer.0, w - px(4.0), s.footer.1)));
                }
                true
            }
            WM_LBUTTONUP => {
                if s.dragging.take().is_some() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                true
            }
            WM_MOUSEWHEEL => {
                let mut pt = POINT { x: get_x_lparam(lp.0), y: get_y_lparam(lp.0) };
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                let (cy, _) = (pt.y as f32 - t, ());
                if let Some(i) = s.rows.iter().position(|row| cy >= row.row_rect.0 && cy < row.row_rect.1) {
                    let notches = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                    let v = (s.rows[i].value + 0.02 * notches).clamp(0.0, 1.0);
                    s.rows[i].target.set(v);
                    let m = s.rows[i].muted;
                    apply(s, i, v, m);
                }
                true
            }
            WM_TIMER if wp.0 == TIMER_METERS => {
                s.ticks += 1;
                let sync = s.ticks % 15 == 0 && s.dragging.is_none();
                for i in 0..s.rows.len() {
                    let peak = s.rows[i].meter.as_ref().and_then(|m| unsafe { m.GetPeakValue().ok() }).unwrap_or(0.0);
                    {
                        let row = &s.rows[i];
                        let (x0, x1, _) = row.track;
                        let w = (x1 - x0) * peak.clamp(0.0, 1.0) * if row.muted { 0.0 } else { 1.0 };
                        let _ = row.level.SetSize(Vector2 { X: w.round(), Y: px(2.0) });
                    }
                    if sync {
                        refresh_row(s, i, false);
                    }
                }
                true
            }
            WM_KEYDOWN if VIRTUAL_KEY(wp.0 as u16) == VK_ESCAPE => {
                s.done = true;
                true
            }
            WM_TIMER if wp.0 == popup::PASSIVE_TIMER => {
                s.done = true;
                true
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xffff) as u32 == WA_INACTIVE && !s.card.passive && s.dragging.is_none() {
                    s.done = true;
                }
                false
            }
            _ => false,
        }
    });
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
}
