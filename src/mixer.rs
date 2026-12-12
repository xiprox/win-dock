//! The volume pop-up, drawn like Windows 11's own volume controls: per app an icon and a
//! standard Fluent slider (thin rounded track, filled in the user's accent colour; a dark
//! knob with an accent dot that grows on hover and shrinks while dragging), and "All
//! sound" at the bottom, closest to the dock's volume icon. The level appears in a small
//! tooltip above the knob while dragging or scrolling, as Windows' sliders do.
//!
//! Drag a slider or scroll over a row to set a level; click the icon to mute. The dot
//! growing on the hovered row is the cue that scrolling acts on it. (Sound settings lives
//! in the volume icon's right-click menu.)

use std::cell::RefCell;

use windows::UI::Composition::{ContainerVisual, SpriteVisual};
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, Surface, rect};
use crate::popup::{self, Card};
use crate::util::{get_x_lparam, get_y_lparam};

const TIMER_TIP: usize = 2;
const KNOB: f32 = 20.0;
const DOT: f32 = 12.0;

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
    span: (f32, f32),
    icon_rect: (f32, f32, f32, f32),
    track: (f32, f32, f32),
    icon: SpriteVisual,
    fill: SpriteVisual,
    knob: ContainerVisual,
    dot: SpriteVisual,
    value: f32,
    muted: bool,
}

struct State {
    card: Card,
    g: Gfx,
    scale: f32,
    rows: Vec<Row>,
    hover_row: Option<usize>,
    dragging: Option<usize>,
    icon_press: Option<usize>,
    tip: SpriteVisual,
    done: bool,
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

/// The slider accent: Windows' AccentLight2 (what dark-theme Fluent controls use).
fn accent() -> Rgba {
    let c = UISettings::new().and_then(|u| u.GetColorValue(UIColorType::AccentLight2));
    match c {
        Ok(c) => Rgba(c.R as f32 / 255.0, c.G as f32 / 255.0, c.B as f32 / 255.0, 1.0),
        Err(_) => Rgba(0.30, 0.76, 1.0, 1.0),
    }
}

struct SessionInfo {
    system: bool,
    exe: Option<String>,
    volume: ISimpleAudioVolume,
}

fn device() -> Option<IMMDevice> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        en.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()
    }
}

/// Audio sessions on the default output, one per process (system sounds last).
fn sessions(dev: &IMMDevice) -> Vec<SessionInfo> {
    let mut out: Vec<(bool, String, SessionInfo)> = Vec::new();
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
            let exe = if system { None } else { crate::util::process_path(pid) };
            let sort = exe.as_deref().map(crate::util::file_name).unwrap_or("").to_lowercase();
            out.push((system, sort, SessionInfo { system, exe, volume }));
        }
    }
    out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    out.into_iter().map(|(_, _, s)| s).collect()
}

/// Opens the mixer above `anchor`.
pub fn show(g: &mut Gfx, anchor: POINT, scale: f32, mon: RECT) {
    let Some(dev) = device() else {
        crate::log!("mixer: no default audio output");
        return;
    };
    let s = scale;
    let px = |v: f32| (v * s).round();
    let master: Option<IAudioEndpointVolume> = unsafe { dev.Activate(CLSCTX_ALL, None).ok() };
    let Some(master) = master else {
        crate::log!("mixer: no endpoint volume");
        return;
    };
    let apps = sessions(&dev);
    let accent = accent();

    let card_w = px(320.0);
    let pad = px(8.0);
    let row_h = px(44.0);
    let sep = px(9.0);
    let apps_h = if apps.is_empty() { 0.0 } else { apps.len() as f32 * row_h + sep };
    let card_h = pad + apps_h + row_h + pad;
    let Some(card) = popup::open(g, w!("RustDockMixer"), Some(wndproc), card_w, card_h, anchor, s, mon) else { return };
    let content = card.content.clone();
    // The knob: a dark disc with a hairline edge, drawn once.
    let knob_px = px(KNOB);
    let knob_surf = g.surface(knob_px, knob_px, |dc| {
        Gfx::fill_round(dc, rect(0.0, 0.0, knob_px, knob_px), knob_px / 2.0, Rgba(0.27, 0.27, 0.27, 1.0));
        Gfx::stroke_round(dc, rect(0.5, 0.5, knob_px - 0.5, knob_px - 0.5), knob_px / 2.0 - 0.5, Rgba(1.0, 1.0, 1.0, 0.09), 1.0);
    });

    let mut rows = Vec::new();
    let mut y = pad;
    for a in apps {
        let glyph = if a.system { "\u{EA8F}" } else { "\u{E767}" };
        if let Some(r) = make_row(g, &content, Target::App(a.volume), a.exe.as_deref(), glyph, y, card_w, accent, knob_surf.as_ref(), s) {
            rows.push(r);
        }
        y += row_h;
    }
    if !rows.is_empty() {
        let _ = popup::solid(g, &content, Rgba(1.0, 1.0, 1.0, 0.08), pad + px(8.0), y + (sep / 2.0).round(), card_w - pad * 2.0 - px(16.0), 1.0, 0.0);
        y += sep;
    }
    // "All sound" last: right above the dock's volume icon.
    if let Some(r) = make_row(g, &content, Target::Master(master), None, "\u{E767}", y, card_w, accent, knob_surf.as_ref(), s) {
        rows.push(r);
    }
    let Ok(tip) = g.c.CreateSpriteVisual() else { return };
    let _ = tip.SetOpacity(0.0);
    let _ = content.Children().and_then(|k| k.InsertAtTop(&tip));
    let hwnd = card.hwnd;
    let mut state = State { card, g: g.clone(), scale: s, rows, hover_row: None, dragging: None, icon_press: None, tip, done: false };
    for i in 0..state.rows.len() {
        let (v, m) = state.rows[i].target.read();
        apply(&mut state, i, v, m);
    }
    MIXER.with(|m| *m.borrow_mut() = Some(state));
    popup::modal_loop(|| MIXER.with(|m| m.borrow().as_ref().map(|s| s.done).unwrap_or(true)));
    MIXER.with(|m| m.borrow_mut().take());
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

#[allow(clippy::too_many_arguments)]
fn make_row(
    g: &mut Gfx,
    parent: &ContainerVisual,
    target: Target,
    exe: Option<&str>,
    glyph: &str,
    top: f32,
    card_w: f32,
    accent: Rgba,
    knob_surf: Option<&Surface>,
    s: f32,
) -> Option<Row> {
    let px = |v: f32| (v * s).round();
    let row_h = px(44.0);
    let icon_sz = px(20.0);
    let icon_x = px(18.0);
    let cy = top + row_h / 2.0;
    let surf: Option<Surface> = exe.and_then(|e| g.shell_icon(e, icon_sz)).or_else(|| g.text(glyph, 16.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 1.0)));
    let icon = match &surf {
        Some(sf) => popup::sprite(g, parent, sf, icon_x + (icon_sz - sf.w) / 2.0, cy - sf.h / 2.0).ok()?,
        None => g.c.CreateSpriteVisual().ok()?,
    };
    let x0 = px(56.0);
    let x1 = card_w - px(20.0);
    let th = px(4.0);
    // Fluent dark slider: unfilled track at ~54% white, filled part in the accent.
    let _ = popup::solid(g, parent, Rgba(1.0, 1.0, 1.0, 0.54), x0, (cy - th / 2.0).round(), x1 - x0, th, th / 2.0).ok()?;
    let fill = popup::solid(g, parent, accent, x0, (cy - th / 2.0).round(), 0.0, th, th / 2.0).ok()?;
    let knob = g.c.CreateContainerVisual().ok()?;
    let k = px(KNOB);
    knob.SetSize(Vector2 { X: k, Y: k }).ok()?;
    if let Some(ks) = knob_surf {
        let _ = popup::sprite(g, &knob, ks, 0.0, 0.0);
    }
    let d = px(DOT);
    let dot = popup::solid(g, &knob, accent, (k - d) / 2.0, (k - d) / 2.0, d, d, d / 2.0).ok()?;
    dot.SetCenterPoint(Vector3 { X: d / 2.0, Y: d / 2.0, Z: 0.0 }).ok()?;
    parent.Children().ok()?.InsertAtTop(&knob).ok()?;
    Some(Row {
        target,
        span: (top, top + row_h),
        icon_rect: (icon_x - px(6.0), cy - icon_sz / 2.0 - px(6.0), icon_x + icon_sz + px(6.0), cy + icon_sz / 2.0 + px(6.0)),
        track: (x0, x1, cy),
        icon,
        fill,
        knob,
        dot,
        value: -1.0,
        muted: false,
    })
}

/// Fluent's knob states: the dot grows on hover, shrinks while pressed.
fn set_dot(r: &Row, hover: bool, pressed: bool) {
    let k = if pressed { 10.0 / DOT } else if hover { 14.0 / DOT } else { 1.0 };
    let _ = r.dot.SetScale(Vector3 { X: k, Y: k, Z: 1.0 });
}

fn set_hover_row(s: &mut State, idx: Option<usize>) {
    if idx == s.hover_row {
        return;
    }
    s.hover_row = idx;
    for (i, r) in s.rows.iter().enumerate() {
        set_dot(r, Some(i) == idx, s.dragging == Some(i));
    }
}

fn apply(s: &mut State, i: usize, v: f32, m: bool) {
    let sc = s.scale;
    let r = &mut s.rows[i];
    r.value = v;
    r.muted = m;
    let (x0, x1, cy) = r.track;
    let w = ((x1 - x0) * v.clamp(0.0, 1.0)).round();
    let k = (KNOB * sc).round();
    let _ = r.fill.SetSize(Vector2 { X: w, Y: (4.0 * sc).round() });
    let _ = r.fill.SetOpacity(if m { 0.0 } else { 1.0 });
    let _ = r.dot.SetOpacity(if m { 0.35 } else { 1.0 });
    let _ = r.knob.SetOffset(Vector3 { X: (x0 + w - k / 2.0).round(), Y: (cy - k / 2.0).round(), Z: 0.0 });
    let _ = r.icon.SetOpacity(if m { 0.4 } else { 1.0 });
}

/// The level in a small tooltip above the knob (while dragging or scrolling).
fn show_tip(s: &mut State, i: usize) {
    let sc = s.scale;
    let text = format!("{}", (s.rows[i].value * 100.0).round() as u32);
    let Some(l) = s.g.layout(&text, 12.0 * sc, false, 0, 200.0) else { return };
    let pw = (l.w + 16.0 * sc).max(32.0 * sc).round();
    let ph = (l.h + 8.0 * sc).round();
    let Some(surf) = s.g.surface(pw, ph, |dc| {
        Gfx::fill_round(dc, rect(0.0, 0.0, pw, ph), 4.0 * sc, Rgba(0.17, 0.17, 0.17, 1.0));
        Gfx::stroke_round(dc, rect(0.5, 0.5, pw - 0.5, ph - 0.5), 4.0 * sc - 0.5, Rgba(1.0, 1.0, 1.0, 0.08), 1.0);
        Gfx::draw_layout(dc, &l, ((pw - l.w) / 2.0).round(), ((ph - l.h) / 2.0).round(), Rgba(1.0, 1.0, 1.0, 1.0));
    }) else {
        return;
    };
    let (x0, x1, cy) = s.rows[i].track;
    let kx = x0 + (x1 - x0) * s.rows[i].value.clamp(0.0, 1.0);
    let _ = s.tip.SetBrush(&surf.brush);
    let _ = s.tip.SetSize(Vector2 { X: surf.w, Y: surf.h });
    let _ = s.tip.SetOffset(Vector3 { X: (kx - surf.w / 2.0).round(), Y: (cy - (KNOB * sc) / 2.0 - surf.h - 6.0 * sc).round(), Z: 0.0 });
    let _ = s.tip.SetOpacity(1.0);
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
    show_tip(s, i);
}

fn row_at(s: &State, y: f32) -> Option<usize> {
    s.rows.iter().position(|r| y >= r.span.0 && y < r.span.1)
}

fn on_icon(s: &State, i: usize, x: f32, y: f32) -> bool {
    let (a, b, c, d) = s.rows[i].icon_rect;
    x >= a && x < c && y >= b && y < d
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
        match msg {
            WM_LBUTTONDOWN => {
                match if inside { row_at(s, y) } else { None } {
                    Some(i) if on_icon(s, i, x, y) => s.icon_press = Some(i),
                    Some(i) if x >= s.rows[i].track.0 - 12.0 * sc => {
                        s.dragging = Some(i);
                        set_dot(&s.rows[i], true, true);
                        set_from_x(s, i, x);
                    }
                    None if !inside => s.done = true,
                    _ => {}
                }
                unsafe { SetCapture(hwnd) };
                true
            }
            WM_MOUSEMOVE => {
                if let Some(i) = s.dragging {
                    set_from_x(s, i, x);
                } else {
                    let row = if inside { row_at(s, y) } else { None };
                    set_hover_row(s, row);
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                true
            }
            0x02A3 => {
                // WM_MOUSELEAVE
                if s.dragging.is_none() {
                    set_hover_row(s, None);
                }
                true
            }
            WM_LBUTTONUP => {
                if let Some(i) = s.icon_press.take() {
                    if row_at(s, y) == Some(i) && on_icon(s, i, x, y) {
                        let m = !s.rows[i].muted;
                        s.rows[i].target.set_mute(m);
                        let v = s.rows[i].value;
                        apply(s, i, v, m);
                    }
                }
                if let Some(i) = s.dragging.take() {
                    set_dot(&s.rows[i], s.hover_row == Some(i), false);
                    unsafe { SetTimer(Some(hwnd), TIMER_TIP, 500, None) };
                }
                unsafe {
                    let _ = ReleaseCapture();
                }
                true
            }
            WM_MOUSEWHEEL => {
                let mut pt = POINT { x: get_x_lparam(lp.0), y: get_y_lparam(lp.0) };
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                if let Some(i) = row_at(s, pt.y as f32 - t) {
                    let notches = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                    let v = (s.rows[i].value + 0.02 * notches).clamp(0.0, 1.0);
                    s.rows[i].target.set(v);
                    let m = s.rows[i].muted;
                    apply(s, i, v, m);
                    show_tip(s, i);
                    unsafe { SetTimer(Some(hwnd), TIMER_TIP, 900, None) };
                }
                true
            }
            WM_TIMER if wp.0 == TIMER_TIP => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_TIP);
                }
                if s.dragging.is_none() {
                    let _ = s.tip.SetOpacity(0.0);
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
