//! The dock's own context menus, on the shared pop-up card (popup.rs): an instant hover
//! highlight, ticks, greyed-out items, keyboard navigation, dismissal on outside clicks.
//!
//! `show` runs a modal loop and returns the chosen index, like TrackPopupMenu. Clicks on
//! the dock itself, which never activates, close an open menu through `close`.

use std::cell::RefCell;

use windows::UI::Composition::SpriteVisual;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::gfx::{Gfx, Rgba};
use crate::popup::{self, Card};
use crate::util::{get_x_lparam, get_y_lparam};

pub struct MenuItem {
    pub text: String,
    pub enabled: bool,
    pub checked: bool,
    pub separator: bool,
}

struct Row {
    top: f32,
    bottom: f32,
    selectable: bool,
}

struct State {
    card: Card,
    rows: Vec<Row>,
    hover: Option<usize>,
    result: Option<usize>,
    done: bool,
    tracking: bool,
    highlight: SpriteVisual,
    inset: f32,
}

thread_local! {
    static MENU: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn is_open() -> bool {
    MENU.with(|m| m.try_borrow().map(|m| m.is_some()).unwrap_or(true)) || crate::overflow::is_open() || crate::mixer::is_open() || crate::calendar::is_open()
}

/// Closes whatever pop-up is open, without a selection (e.g. the dock was clicked).
pub fn close() {
    MENU.with(|m| {
        if let Ok(mut m) = m.try_borrow_mut() {
            if let Some(s) = m.as_mut() {
                s.done = true;
            }
        }
    });
    crate::overflow::close();
    crate::mixer::close();
    crate::calendar::close();
}

/// Shows a menu whose bottom edge sits centred on `anchor` (screen coordinates).
pub fn show(g: &mut Gfx, items: &[MenuItem], anchor: POINT, scale: f32, mon: RECT) -> Option<usize> {
    if items.is_empty() || is_open() {
        return None;
    }
    let s = scale;
    let px = |v: f32| (v * s).round();
    let pad = px(5.0);
    let row_h = px(32.0);
    let sep_h = px(9.0);
    let any_check = items.iter().any(|i| i.checked);
    let left = if any_check { px(36.0) } else { px(14.0) };
    let right = px(18.0);
    let layouts: Vec<_> = items.iter().map(|i| if i.separator { None } else { g.layout(&i.text, 13.0 * s, false, 0, px(380.0)) }).collect();
    let text_w = layouts.iter().flatten().map(|l| l.w).fold(0.0f32, f32::max);
    let card_w = (text_w + left + right + pad * 2.0).max(px(190.0)).round();
    let mut rows = Vec::new();
    let mut y = pad;
    for i in items {
        let hgt = if i.separator { sep_h } else { row_h };
        rows.push(Row { top: y, bottom: y + hgt, selectable: !i.separator && i.enabled });
        y += hgt;
    }
    let card_h = (y + pad).round();

    let card = popup::open(g, w!("WinDockMenu"), Some(wndproc), card_w, card_h, anchor, s, mon)?;
    let highlight = popup::highlight(g, &card.content, s).ok()?;
    let check = if any_check { g.text("\u{E73E}", 12.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.95)) } else { None };
    for (i, item) in items.iter().enumerate() {
        let row = &rows[i];
        if item.separator {
            let inset = px(10.0);
            let _ = popup::solid(g, &card.content, Rgba(1.0, 1.0, 1.0, 0.1), inset, ((row.top + row.bottom) / 2.0).round(), card_w - inset * 2.0, 1.0, 0.0);
            continue;
        }
        if let Some(l) = &layouts[i] {
            let color = if item.enabled { Rgba(1.0, 1.0, 1.0, 0.96) } else { Rgba(1.0, 1.0, 1.0, 0.38) };
            if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, l, 1.0, 0.0, color)) {
                let _ = popup::sprite(g, &card.content, &surf, left - 1.0, row.top + (row.bottom - row.top - surf.h) / 2.0);
            }
        }
        if let (true, Some(ck)) = (item.checked, &check) {
            let _ = popup::sprite(g, &card.content, ck, (left - ck.w) / 2.0, row.top + (row.bottom - row.top - ck.h) / 2.0);
        }
    }
    let hwnd = card.hwnd;
    MENU.with(|m| *m.borrow_mut() = Some(State { card, rows, hover: None, result: None, done: false, tracking: false, highlight, inset: px(4.0) }));
    popup::modal_loop(|| MENU.with(|m| m.borrow().as_ref().map(|s| s.done).unwrap_or(true)));
    let state = MENU.with(|m| m.borrow_mut().take());
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    state.and_then(|s| s.result)
}

fn set_hover(s: &mut State, idx: Option<usize>) {
    s.hover = idx;
    let (l, _, r, _) = s.card.rect;
    let w = r - l;
    popup::place(&s.highlight, idx.map(|i| (s.inset, s.rows[i].top, w - s.inset, s.rows[i].bottom)));
}

fn row_at(s: &State, x: f32, y: f32) -> Option<usize> {
    let (l, t, r, b) = s.card.rect;
    if x < l || x >= r || y < t || y >= b {
        return None;
    }
    s.rows.iter().position(|row| y - t >= row.top && y - t < row.bottom && row.selectable)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        if let Some(r) = MENU.with(|m| m.try_borrow().ok().and_then(|m| m.as_ref().filter(|s| s.card.hwnd == hwnd).map(|s| popup::hit_test(&s.card, hwnd, lp)))) {
            return r;
        }
    }
    let handled = MENU.with(|m| {
        let Ok(mut guard) = m.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.card.hwnd != hwnd {
            return false;
        }
        let (x, y) = (get_x_lparam(lp.0) as f32, get_y_lparam(lp.0) as f32);
        match msg {
            WM_MOUSEMOVE => {
                if !s.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    s.tracking = true;
                }
                let r = row_at(s, x, y);
                if r != s.hover {
                    set_hover(s, r);
                }
                true
            }
            0x02A3 => {
                // WM_MOUSELEAVE
                s.tracking = false;
                set_hover(s, None);
                true
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let (l, t, r, b) = s.card.rect;
                match row_at(s, x, y) {
                    Some(i) => {
                        s.result = Some(i);
                        s.done = true;
                    }
                    // The shadow margin around the card counts as outside.
                    None if !(x >= l && x < r && y >= t && y < b) => s.done = true,
                    None => {}
                }
                true
            }
            WM_KEYDOWN => {
                let selectable: Vec<usize> = s.rows.iter().enumerate().filter(|(_, r)| r.selectable).map(|(i, _)| i).collect();
                let pos = s.hover.and_then(|h| selectable.iter().position(|&i| i == h));
                let n = selectable.len().max(1);
                match VIRTUAL_KEY(wp.0 as u16) {
                    VK_ESCAPE => s.done = true,
                    VK_DOWN => set_hover(s, pos.map(|p| selectable[(p + 1) % n]).or(selectable.first().copied())),
                    VK_UP => set_hover(s, pos.map(|p| selectable[(p + n - 1) % n]).or(selectable.last().copied())),
                    VK_RETURN | VK_SPACE => {
                        if s.hover.is_some() {
                            s.result = s.hover;
                            s.done = true;
                        }
                    }
                    _ => {}
                }
                true
            }
            WM_TIMER if wp.0 == popup::PASSIVE_TIMER => {
                s.done = true;
                true
            }
            WM_ACTIVATE => {
                // Losing activation = the user clicked or switched somewhere else.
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
