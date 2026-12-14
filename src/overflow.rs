//! The tray overflow pop-up: tray icons that aren't shown in the dock, in a grid on the
//! shared pop-up card. Hovering an icon shows its tooltip above it after a short delay
//! (then instantly while moving between icons). Clicking forwards the click to the app;
//! dragging an icon moves it among the others, and dropping it on the dock keeps it in the
//! dock, where it was dropped.

use std::cell::RefCell;

use windows::UI::Composition::SpriteVisual;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, rect};
use crate::popup::{self, Card};
use crate::tray::{TrayIcon, TrayMouse};
use crate::util::{get_x_lparam, get_y_lparam};

const TIMER_TIP: usize = 7;

pub struct Choice {
    pub key: crate::tray::IconKey,
    pub mouse: TrayMouse,
    pub ctrl: bool,
    /// Dragged out and dropped on the dock: show it in the dock from now on.
    pub to_dock: bool,
}

struct State {
    card: Card,
    g: Gfx,
    scale: f32,
    cells: Vec<(f32, f32, f32, f32)>,
    tips: Vec<String>,
    icons: Vec<Option<HICON>>,
    keys: Vec<crate::tray::IconKey>,
    pids: Vec<u32>,
    /// Each cell's icon, and whether its app has removed it since the pop-up opened.
    sprites: Vec<Option<SpriteVisual>>,
    gone: Vec<bool>,
    /// The app whose icon was right-clicked: clicks in its (menu) windows keep us open.
    menu_pid: Option<u32>,
    /// Whether the dock is currently showing the dragged icon's drop preview.
    over_dock: bool,
    tip: SpriteVisual,
    tip_shown: bool,
    hover: Option<usize>,
    press: Option<(usize, i32, i32)>,
    dragging: bool,
    /// Icons were moved among the others by dragging: the dock keeps the new order.
    arranged: bool,
    drop_zone: RECT,
    result: Option<Choice>,
    done: bool,
    tracking: bool,
    highlight: SpriteVisual,
    /// After a right-click is forwarded, the app's menu takes focus: losing it then
    /// doesn't close the pop-up (it stays open behind the menu, as Windows' overflow does).
    keep_on_deactivate: bool,
}

thread_local! {
    static OVERFLOW: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn is_open() -> bool {
    OVERFLOW.with(|m| m.try_borrow().map(|m| m.is_some()).unwrap_or(true))
}

pub fn close() {
    OVERFLOW.with(|m| {
        if let Ok(mut m) = m.try_borrow_mut() {
            if let Some(s) = m.as_mut() {
                s.done = true;
            }
        }
    });
}

/// The tray changed while the pop-up is open: icons their apps removed (an app quit from
/// its own menu, opened from here) fade out of it, and their cells stop responding. The grid
/// closes up the next time it opens.
pub fn icons_changed() {
    OVERFLOW.with(|m| {
        let Ok(mut guard) = m.try_borrow_mut() else { return };
        let Some(s) = guard.as_mut() else { return };
        let now: Vec<crate::tray::IconKey> = crate::tray::icons().iter().filter(|i| !i.hidden).map(|i| i.key).collect();
        for i in 0..s.keys.len() {
            if s.gone[i] || now.contains(&s.keys[i]) {
                continue;
            }
            s.gone[i] = true;
            crate::log!("overflow: \"{}\" was removed while open, fading it out", s.tips[i]);
            if let Some(v) = &s.sprites[i] {
                let _ = (|| -> windows::core::Result<()> {
                    let c = v.Compositor()?;
                    let a = c.CreateScalarKeyFrameAnimation()?;
                    a.InsertKeyFrameWithEasingFunction(1.0, 0.0, &s.g.ease)?;
                    a.SetDuration(crate::gfx::ts(140.0))?;
                    v.StartAnimation(windows::core::h!("Opacity"), &a)
                })();
            }
            if s.hover == Some(i) {
                s.hover = None;
                popup::place(&s.highlight, None);
                show_tip(s, None);
            }
        }
    });
}

/// `drop_zone`: the dock's rectangle on screen, where a dragged icon can be dropped.
pub fn show(g: &mut Gfx, icons: &[TrayIcon], anchor: POINT, scale: f32, mon: RECT, drop_zone: RECT) -> Option<Choice> {
    if icons.is_empty() {
        return None;
    }
    let s = scale;
    let px = |v: f32| (v * s).round();
    let pad = px(8.0);
    let cell = px(36.0);
    let cols = icons.len().min(6);
    let rows = icons.len().div_ceil(cols);
    let card_w = cols as f32 * cell + pad * 2.0;
    let card_h = rows as f32 * cell + pad * 2.0;
    let card = popup::open(g, w!("WinDockOverflow"), Some(wndproc), card_w, card_h, anchor, s, mon)?;

    let highlight = popup::highlight(g, &card.content, s).ok()?;
    let icon_px = px(20.0);
    let mut cells = Vec::new();
    let mut sprites = Vec::new();
    for (i, icon) in icons.iter().enumerate() {
        let (c, r) = (i % cols, i / cols);
        let l = pad + c as f32 * cell;
        let t = pad + r as f32 * cell;
        cells.push((l, t, l + cell, t + cell));
        sprites.push(icon.hicon.and_then(|h| g.hicon(h, icon_px)).and_then(|surf| popup::sprite(g, &card.content, &surf, l + (cell - surf.w) / 2.0, t + (cell - surf.h) / 2.0).ok()));
    }
    // The tooltip sits above the hovered icon (it may reach into the shadow margin).
    let tip = g.c.CreateSpriteVisual().ok()?;
    tip.SetOpacity(0.0).ok()?;
    card.content.Children().ok()?.InsertAtTop(&tip).ok()?;
    let state = State {
        card,
        g: g.clone(),
        scale: s,
        cells,
        tips: icons.iter().map(|i| i.tip.lines().next().unwrap_or("").trim().to_string()).collect(),
        icons: icons.iter().map(|i| i.hicon).collect(),
        keys: icons.iter().map(|i| i.key).collect(),
        pids: icons.iter().map(|i| i.pid).collect(),
        gone: vec![false; icons.len()],
        sprites,
        menu_pid: None,
        over_dock: false,
        tip,
        tip_shown: false,
        hover: None,
        press: None,
        dragging: false,
        arranged: false,
        drop_zone,
        result: None,
        done: false,
        tracking: false,
        highlight,
        keep_on_deactivate: false,
    };
    publish_rects(&state);
    OVERFLOW.with(|m| *m.borrow_mut() = Some(state));
    // While open, watch for clicks elsewhere (the pop-up may not be the active window
    // while an icon's menu is up, so losing focus can't be the only way to notice).
    let hook = unsafe {
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).ok().map(HINSTANCE::from);
        SetWindowsHookExW(WH_MOUSE_LL, Some(outside_click), hinst, 0).ok()
    };
    popup::modal_loop(|| OVERFLOW.with(|m| m.borrow().as_ref().map(|s| s.done).unwrap_or(true)));
    if let Some(h) = hook {
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
    }
    let state = OVERFLOW.with(|m| m.borrow_mut().take());
    crate::tray::set_overflow_rects(Vec::new());
    crate::ghost::hide();
    if let Some(s) = state.as_ref().filter(|s| s.arranged) {
        // Before a drop on the dock is applied, which places the icon among the dock's.
        let keys: Vec<_> = s.keys.iter().zip(&s.gone).filter(|(_, g)| !**g).map(|(k, _)| *k).collect();
        crate::dock::overflow_arranged(&keys);
    }
    let result = state.and_then(|s| {
        let r = s.result;
        popup::dismiss(s.card);
        r
    });
    if !result.as_ref().is_some_and(|c| c.to_dock) {
        // Cancelled (or closed mid-drag): take the drop preview off the dock.
        crate::dock::drop_hover(None, POINT::default());
    }
    result
}

/// Apps ask the tray where their icon is (to place their menu); while we're open, it's here.
fn publish_rects(s: &State) {
    unsafe {
        let mut wr = RECT::default();
        let _ = GetWindowRect(s.card.hwnd, &mut wr);
        let (ox, oy) = (wr.left as f32 + s.card.rect.0, wr.top as f32 + s.card.rect.1);
        let rects = s
            .cells
            .iter()
            .zip(&s.keys)
            .map(|(c, k)| (*k, RECT { left: (ox + c.0) as i32, top: (oy + c.1) as i32, right: (ox + c.2) as i32, bottom: (oy + c.3) as i32 }))
            .collect();
        crate::tray::set_overflow_rects(rects);
    }
}

/// Moves the icon in cell `from` to cell `to`; the ones between shift over by a cell.
fn move_icon(s: &mut State, from: usize, to: usize) {
    fn shift<T>(v: &mut Vec<T>, from: usize, to: usize) {
        let x = v.remove(from);
        v.insert(to, x);
    }
    shift(&mut s.tips, from, to);
    shift(&mut s.icons, from, to);
    shift(&mut s.keys, from, to);
    shift(&mut s.pids, from, to);
    shift(&mut s.sprites, from, to);
    shift(&mut s.gone, from, to);
    for i in from.min(to)..=from.max(to) {
        let Some(v) = &s.sprites[i] else { continue };
        let (l, t, r, b) = s.cells[i];
        let size = v.Size().unwrap_or_default();
        let to = Vector3 { X: l + (r - l - size.X) / 2.0, Y: t + (b - t - size.Y) / 2.0, Z: 0.0 };
        let glided = (|| -> windows::core::Result<()> {
            let a = v.Compositor()?.CreateVector3KeyFrameAnimation()?;
            a.InsertKeyFrameWithEasingFunction(1.0, to, &s.g.ease)?;
            a.SetDuration(crate::gfx::ts(140.0))?;
            v.StartAnimation(windows::core::h!("Offset"), &a)
        })();
        if glided.is_err() {
            let _ = v.SetOffset(to);
        }
    }
    s.arranged = true;
    publish_rects(s);
}

/// The cell under a point (window coordinates), any icon's or none's.
fn slot_at(s: &State, x: f32, y: f32) -> Option<usize> {
    let (l, t, _, _) = s.card.rect;
    let (cx, cy) = (x - l, y - t);
    s.cells.iter().position(|&(a, b, c, d)| cx >= a && cx < c && cy >= b && cy < d)
}

fn set_dimmed(s: &State, i: usize, dim: bool) {
    if let Some(v) = &s.sprites[i] {
        let _ = v.SetOpacity(if dim { 0.3 } else { 1.0 });
    }
}


fn show_tip(s: &mut State, idx: Option<usize>) {
    let text = idx.map(|i| s.tips[i].clone()).filter(|t| !t.is_empty());
    let Some(text) = text else {
        let _ = s.tip.SetOpacity(0.0);
        s.tip_shown = false;
        return;
    };
    let i = idx.unwrap();
    let sc = s.scale;
    let Some(l) = s.g.layout(&text, 12.0 * sc, false, 0, 360.0 * sc) else { return };
    let pad = (8.0 * sc).round();
    let w = l.w + pad * 2.0;
    let h = (l.h + 8.0 * sc).round();
    if let Some(surf) = s.g.surface(w, h, |dc| {
        Gfx::fill_round(dc, rect(0.0, 0.0, w, h), 6.0 * sc, Rgba(0.08, 0.08, 0.10, 0.96));
        Gfx::stroke_round(dc, rect(0.5, 0.5, w - 0.5, h - 0.5), 6.0 * sc - 0.5, Rgba(1.0, 1.0, 1.0, crate::gfx::EDGE_FLAT), 1.0);
        Gfx::draw_layout(dc, &l, pad, ((h - l.h) / 2.0).round(), Rgba(1.0, 1.0, 1.0, 0.95));
    }) {
        let (cl, ct, cr, _) = s.cells[i];
        let (l0, _, r0, _) = s.card.rect;
        let card_w = r0 - l0;
        let x = ((cl + cr) / 2.0 - surf.w / 2.0).clamp(-(20.0 * sc), card_w - surf.w + 20.0 * sc).round();
        let y = (ct - surf.h - 4.0 * sc).round();
        let _ = s.tip.SetBrush(&surf.brush);
        let _ = s.tip.SetSize(Vector2 { X: surf.w, Y: surf.h });
        let _ = s.tip.SetOffset(Vector3 { X: x, Y: y, Z: 0.0 });
        let _ = s.tip.SetOpacity(1.0);
        s.tip_shown = true;
    }
}

/// Low-level mouse hook while the pop-up is open: a button press outside it closes it,
/// unless it lands on a popup menu (the icon's own menu, opened from here).
unsafe extern "system" fn outside_click(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wp.0 as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
        let pt = unsafe { (*(lp.0 as *const MSLLHOOKSTRUCT)).pt };
        OVERFLOW.with(|m| {
            let Ok(mut guard) = m.try_borrow_mut() else { return };
            let Some(s) = guard.as_mut() else { return };
            unsafe {
                let mut r = RECT::default();
                let _ = GetWindowRect(s.card.hwnd, &mut r);
                let inside = pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom;
                if inside {
                    return;
                }
                let under = GetAncestor(WindowFromPoint(pt), GA_ROOT);
                // A menu (standard, or drawn by the app whose icon was right-clicked):
                // leave the overflow open behind it.
                if crate::util::class_name(under) == "#32768" || s.menu_pid.is_some_and(|p| crate::util::window_pid(under) == p) {
                    return;
                }
                s.done = true;
                // Wake the modal loop (the click itself goes to another window).
                let _ = PostMessageW(Some(s.card.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            }
        });
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

fn cell_at(s: &State, x: f32, y: f32) -> Option<usize> {
    let (l, t, _, _) = s.card.rect;
    let (cx, cy) = (x - l, y - t);
    s.cells.iter().enumerate().position(|(i, &(a, b, c, d))| !s.gone[i] && cx >= a && cx < c && cy >= b && cy < d)
}

fn cursor() -> POINT {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    pt
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        let hit = OVERFLOW.with(|m| m.try_borrow().ok().and_then(|m| m.as_ref().filter(|s| s.card.hwnd == hwnd).map(|s| popup::hit_test(&s.card, hwnd, lp))));
        if let Some(r) = hit {
            return r;
        }
    }
    let handled = OVERFLOW.with(|m| {
        let Ok(mut guard) = m.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.card.hwnd != hwnd {
            return false;
        }
        let (xi, yi) = (get_x_lparam(lp.0), get_y_lparam(lp.0));
        let (x, y) = (xi as f32, yi as f32);
        let ctrl = wp.0 & 0x0008 != 0; // MK_CONTROL
        match msg {
            WM_MOUSEMOVE => {
                if !s.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    s.tracking = true;
                }
                // Press and move: drag the icon, to another place here or to the dock.
                if let Some((i, px0, py0)) = s.press {
                    let far = (xi - px0).abs().max((yi - py0).abs()) as f32 > 6.0 * s.scale;
                    if !s.dragging && far && wp.0 & 0x0001 != 0 {
                        s.dragging = true;
                        show_tip(s, None);
                        s.hover = None;
                        popup::place(&s.highlight, None);
                        set_dimmed(s, i, true);
                        if let Some(icon) = s.icons[i] {
                            let sc = s.scale;
                            crate::ghost::show(&mut s.g, icon, cursor(), sc);
                        }
                    }
                    if s.dragging {
                        let pt = cursor();
                        crate::ghost::move_to(pt);
                        // Over the dock: it shows the icon, dimmed, where it would land.
                        let z = s.drop_zone;
                        let over = pt.x >= z.left && pt.x < z.right && pt.y >= z.top && pt.y < z.bottom;
                        if over {
                            s.over_dock = true;
                            crate::dock::drop_hover(Some(s.keys[i]), pt);
                        } else if s.over_dock {
                            s.over_dock = false;
                            crate::dock::drop_hover(None, pt);
                        }
                        // Over another cell here: it moves there, the others make room.
                        if let Some(to) = slot_at(s, x, y).filter(|&to| to != i) {
                            move_icon(s, i, to);
                            s.press = Some((to, px0, py0));
                        }
                        return true;
                    }
                }
                let c = cell_at(s, x, y);
                if c != s.hover {
                    s.hover = c;
                    popup::place(&s.highlight, c.map(|i| s.cells[i]));
                    unsafe {
                        if s.tip_shown {
                            // Already showing tooltips: follow the cursor instantly.
                            show_tip(s, c);
                        } else if c.is_some() && s.press.is_none() {
                            SetTimer(Some(hwnd), TIMER_TIP, 1000, None);
                        }
                        if c.is_none() {
                            let _ = KillTimer(Some(hwnd), TIMER_TIP);
                            show_tip(s, None);
                        }
                    }
                }
                true
            }
            0x02A3 => {
                // WM_MOUSELEAVE
                s.tracking = false;
                if !s.dragging {
                    s.hover = None;
                    popup::place(&s.highlight, None);
                    show_tip(s, None);
                }
                true
            }
            WM_TIMER if wp.0 == TIMER_TIP => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_TIP);
                }
                if s.press.is_none() && !s.dragging {
                    let h = s.hover;
                    show_tip(s, h);
                }
                true
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                // No tooltip while a button is held (it would sit on top of a drag).
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_TIP);
                }
                show_tip(s, None);
                if msg == WM_LBUTTONDOWN {
                    if let Some(i) = cell_at(s, x, y) {
                        s.press = Some((i, xi, yi));
                        unsafe { SetCapture(hwnd) };
                    }
                }
                true
            }
            WM_LBUTTONUP if s.dragging => {
                let pt = cursor();
                let z = s.drop_zone;
                let on_dock = pt.x >= z.left && pt.x < z.right && pt.y >= z.top && pt.y < z.bottom;
                if let Some((i, _, _)) = s.press {
                    set_dimmed(s, i, false);
                }
                if let (true, Some((i, _, _))) = (on_dock, s.press) {
                    s.result = Some(Choice { key: s.keys[i], mouse: TrayMouse::Left, ctrl: false, to_dock: true });
                    s.done = true;
                } else if s.over_dock {
                    s.over_dock = false;
                    crate::dock::drop_hover(None, pt);
                }
                s.dragging = false;
                s.press = None;
                crate::ghost::hide();
                unsafe {
                    let _ = ReleaseCapture();
                }
                true
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
                if msg == WM_LBUTTONUP {
                    s.press = None;
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                let mouse = match msg {
                    WM_LBUTTONUP => TrayMouse::Left,
                    WM_RBUTTONUP => TrayMouse::Right,
                    WM_MBUTTONUP => TrayMouse::Middle,
                    _ => TrayMouse::Double,
                };
                let (l, t, r, b) = s.card.rect;
                match cell_at(s, x, y) {
                    Some(i) if ctrl && mouse == TrayMouse::Right => {
                        // Ctrl+right-click: the dock offers "Show in the dock".
                        s.result = Some(Choice { key: s.keys[i], mouse, ctrl, to_dock: false });
                        s.done = true;
                    }
                    Some(i) => {
                        // Forward the click while we're still the active window (closing
                        // first made Windows re-activate the previous app just as the
                        // icon's menu opened, and menus close the moment they lose focus).
                        // A right-click keeps the overflow open behind the menu; after a
                        // left click the app's window or flyout takes over and we close.
                        show_tip(s, None);
                        s.keep_on_deactivate = mouse == TrayMouse::Right;
                        s.menu_pid = (mouse == TrayMouse::Right).then_some(s.pids[i]);
                        crate::tray::send_mouse(s.keys[i], mouse, cursor());
                    }
                    None if !(x >= l && x < r && y >= t && y < b) => s.done = true,
                    None => {}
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
                if (wp.0 & 0xffff) as u32 == WA_INACTIVE && !s.card.passive && !s.dragging {
                    if s.keep_on_deactivate {
                        // The icon's menu took focus: stay open behind it (outside clicks
                        // are caught by the mouse hook).
                        s.keep_on_deactivate = false;
                    } else {
                        s.done = true;
                    }
                }
                false
            }
            _ => false,
        }
    });
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
}
