//! The tray overflow pop-up: tray icons that aren't shown in the dock, in a grid on the
//! shared pop-up card, with the hovered icon's tooltip as a caption. Clicking an icon
//! closes the pop-up and forwards the click to the app (which then opens its own menu).

use std::cell::RefCell;

use windows::UI::Composition::SpriteVisual;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba};
use crate::popup::{self, Card};
use crate::tray::{TrayIcon, TrayMouse};
use crate::util::{get_x_lparam, get_y_lparam};

pub struct Choice {
    pub index: usize,
    pub mouse: TrayMouse,
    pub ctrl: bool,
}

struct State {
    card: Card,
    g: Gfx,
    scale: f32,
    cells: Vec<(f32, f32, f32, f32)>,
    tips: Vec<String>,
    caption: SpriteVisual,
    caption_area: (f32, f32, f32),
    hover: Option<usize>,
    result: Option<Choice>,
    done: bool,
    tracking: bool,
    highlight: SpriteVisual,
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

pub fn show(g: &mut Gfx, icons: &[TrayIcon], anchor: POINT, scale: f32, mon: RECT) -> Option<Choice> {
    if icons.is_empty() {
        return None;
    }
    let s = scale;
    let px = |v: f32| (v * s).round();
    let pad = px(8.0);
    let cell = px(36.0);
    let caption_h = px(30.0);
    let cols = icons.len().min(6);
    let rows = icons.len().div_ceil(cols);
    let card_w = (cols as f32 * cell + pad * 2.0).max(px(220.0));
    let card_h = caption_h + rows as f32 * cell + pad * 2.0;
    let card = popup::open(g, w!("RustDockOverflow"), Some(wndproc), card_w, card_h, anchor, s, mon)?;

    let grid_w = cols as f32 * cell;
    let x0 = ((card_w - grid_w) / 2.0).round();
    let y0 = pad + caption_h;
    let highlight = popup::highlight(g, &card.content, s).ok()?;
    let _ = popup::solid(g, &card.content, Rgba(1.0, 1.0, 1.0, 0.08), pad, caption_h, card_w - pad * 2.0, 1.0, 0.0);
    let icon_px = px(20.0);
    let mut cells = Vec::new();
    for (i, icon) in icons.iter().enumerate() {
        let (c, r) = (i % cols, i / cols);
        let l = x0 + c as f32 * cell;
        let t = y0 + r as f32 * cell;
        cells.push((l, t, l + cell, t + cell));
        if let Some(surf) = icon.hicon.and_then(|h| g.hicon(h, icon_px)) {
            let _ = popup::sprite(g, &card.content, &surf, l + (cell - surf.w) / 2.0, t + (cell - surf.h) / 2.0);
        }
    }
    let caption = g.c.CreateSpriteVisual().ok()?;
    card.content.Children().ok()?.InsertAtTop(&caption).ok()?;
    let tips: Vec<String> = icons.iter().map(|i| i.tip.lines().next().unwrap_or("").to_string()).collect();
    let mut state = State {
        card,
        g: g.clone(),
        scale: s,
        cells,
        tips,
        caption,
        caption_area: (pad, pad, card_w - pad * 2.0),
        hover: None,
        result: None,
        done: false,
        tracking: false,
        highlight,
    };
    set_caption(&mut state, None);
    let hwnd = state.card.hwnd;
    OVERFLOW.with(|m| *m.borrow_mut() = Some(state));
    popup::modal_loop(|| OVERFLOW.with(|m| m.borrow().as_ref().map(|s| s.done).unwrap_or(true)));
    let state = OVERFLOW.with(|m| m.borrow_mut().take());
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    state.and_then(|s| s.result)
}

fn set_caption(s: &mut State, idx: Option<usize>) {
    let (text, alpha) = match idx {
        Some(i) if !s.tips[i].is_empty() => (s.tips[i].clone(), 0.95),
        Some(_) => ("(no tooltip)".to_string(), 0.5),
        None => ("Hidden icons".to_string(), 0.5),
    };
    let (x, y, w) = s.caption_area;
    let sc = s.scale;
    if let Some(l) = s.g.layout(&text, 12.0 * sc, false, 0, w) {
        if let Some(surf) = s.g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, alpha))) {
            let _ = s.caption.SetBrush(&surf.brush);
            let _ = s.caption.SetSize(Vector2 { X: surf.w, Y: surf.h });
            let _ = s.caption.SetOffset(Vector3 { X: (x + (w - surf.w) / 2.0).round(), Y: (y + (22.0 * sc - surf.h) / 2.0).round(), Z: 0.0 });
        }
    }
}

fn cell_at(s: &State, x: f32, y: f32) -> Option<usize> {
    let (l, t, _, _) = s.card.rect;
    let (cx, cy) = (x - l, y - t);
    s.cells.iter().position(|&(a, b, c, d)| cx >= a && cx < c && cy >= b && cy < d)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = OVERFLOW.with(|m| {
        let Ok(mut guard) = m.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.card.hwnd != hwnd {
            return false;
        }
        let (x, y) = (get_x_lparam(lp.0) as f32, get_y_lparam(lp.0) as f32);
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
                let c = cell_at(s, x, y);
                if c != s.hover {
                    s.hover = c;
                    popup::place(&s.highlight, c.map(|i| s.cells[i]));
                    set_caption(s, c);
                }
                true
            }
            0x02A3 => {
                s.tracking = false;
                s.hover = None;
                popup::place(&s.highlight, None);
                set_caption(s, None);
                true
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
                let mouse = match msg {
                    WM_LBUTTONUP => TrayMouse::Left,
                    WM_RBUTTONUP => TrayMouse::Right,
                    WM_MBUTTONUP => TrayMouse::Middle,
                    _ => TrayMouse::Double,
                };
                let (l, t, r, b) = s.card.rect;
                match cell_at(s, x, y) {
                    Some(i) => {
                        s.result = Some(Choice { index: i, mouse, ctrl });
                        s.done = true;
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
                if (wp.0 & 0xffff) as u32 == WA_INACTIVE && !s.card.passive {
                    s.done = true;
                }
                false
            }
            _ => false,
        }
    });
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
}
