//! The dock's own context menus, drawn with the same compositor stack as the dock: a
//! blurred translucent card with a soft shadow that fades and rises into place, an
//! instant hover highlight, keyboard navigation, and dismissal on any outside click.
//!
//! `show` runs a modal loop and returns the chosen index, like TrackPopupMenu. The menu
//! window takes activation (so it gets the keyboard and learns about outside clicks by
//! losing activation); clicks on the dock itself, which never activates, close it through
//! `close`.

use std::cell::RefCell;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, h, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, rect, ts};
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
    hwnd: HWND,
    rows: Vec<Row>,
    card: (f32, f32, f32, f32),
    hover: Option<usize>,
    result: Option<usize>,
    done: bool,
    tracking: bool,
    highlight: SpriteVisual,
    inset: f32,
    _target: DesktopWindowTarget,
}

thread_local! {
    static MENU: RefCell<Option<State>> = const { RefCell::new(None) };
    static REGISTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn is_open() -> bool {
    MENU.with(|m| m.try_borrow().map(|m| m.is_some()).unwrap_or(true))
}

/// Closes an open menu without a selection (e.g. the dock was clicked).
pub fn close() {
    MENU.with(|m| {
        if let Ok(mut m) = m.try_borrow_mut() {
            if let Some(s) = m.as_mut() {
                s.done = true;
            }
        }
    });
}

/// Shows a menu whose card sits centred above `anchor` (screen coordinates; the card's
/// bottom edge goes there). Returns the index of the chosen item.
pub fn show(g: &mut Gfx, items: &[MenuItem], anchor: POINT, scale: f32, mon: RECT) -> Option<usize> {
    if items.is_empty() || is_open() {
        return None;
    }
    let s = scale;
    let px = |v: f32| (v * s).round();
    let pad = px(5.0);
    let row_h = px(32.0);
    let sep_h = px(9.0);
    let font = 13.0 * s;
    let any_check = items.iter().any(|i| i.checked);
    let left = if any_check { px(36.0) } else { px(14.0) };
    let right = px(18.0);

    // Measure.
    let layouts: Vec<_> = items
        .iter()
        .map(|i| if i.separator { None } else { g.layout(&i.text, font, false, 0, px(380.0)) })
        .collect();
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

    // Place: centred over the anchor, kept on the monitor, with room for the shadow.
    let margin = px(28.0);
    let cx = (anchor.x as f32 - card_w / 2.0).clamp(mon.left as f32 + px(8.0), mon.right as f32 - card_w - px(8.0)).round();
    let cy = (anchor.y as f32 - card_h).max(mon.top as f32 + px(8.0)).round();
    let (wx, wy) = (cx - margin, cy - margin);
    let (ww, wh) = (card_w + margin * 2.0, card_h + margin * 2.0);

    let hwnd = unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        if !REGISTERED.get() {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("RustDockMenu"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            REGISTERED.set(true);
        }
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            w!("RustDockMenu"),
            w!("rust-dock menu"),
            WS_POPUP,
            wx as i32,
            wy as i32,
            ww as i32,
            wh as i32,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?
    };
    unsafe {
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, &on as *const _ as _, 4);
        let corner = DWMWCP_DONOTROUND.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);
    }

    let built = build(g, hwnd, items, &layouts, &rows, (margin, margin, card_w, card_h), left, s);
    let (target, highlight) = match built {
        Ok(v) => v,
        Err(e) => {
            crate::log!("menu: build failed: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return None;
        }
    };
    MENU.with(|m| {
        *m.borrow_mut() = Some(State {
            hwnd,
            rows,
            card: (margin, margin, margin + card_w, margin + card_h),
            hover: None,
            result: None,
            done: false,
            tracking: false,
            highlight,
            inset: px(4.0),
            _target: target,
        })
    });

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        // Modal loop, like TrackPopupMenu: everything else keeps running underneath.
        let mut msg = MSG::default();
        loop {
            if MENU.with(|m| m.borrow().as_ref().map(|s| s.done).unwrap_or(true)) {
                break;
            }
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 == 0 {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if r.0 == -1 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let state = MENU.with(|m| m.borrow_mut().take());
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    state.and_then(|s| s.result)
}

#[allow(clippy::too_many_arguments)]
fn build(
    g: &mut Gfx,
    hwnd: HWND,
    items: &[MenuItem],
    layouts: &[Option<crate::gfx::TextLayout>],
    rows: &[Row],
    card: (f32, f32, f32, f32),
    left: f32,
    s: f32,
) -> Result<(DesktopWindowTarget, SpriteVisual)> {
    let c = g.c.clone();
    let (target, root) = g.target(hwnd)?;
    let (mx, my, cw, ch) = card;
    let radius = (8.0 * s).round();

    let card_v = c.CreateContainerVisual()?;
    card_v.SetSize(Vector2 { X: cw, Y: ch })?;
    let geom = c.CreateRoundedRectangleGeometry()?;
    geom.SetSize(Vector2 { X: cw, Y: ch })?;
    geom.SetCornerRadius(Vector2 { X: radius, Y: radius })?;

    // Soft shadow shaped by a rounded-rect mask.
    if let Some(mask) = g.surface(cw, ch, |dc| Gfx::fill_round(dc, rect(0.0, 0.0, cw, ch), radius, Rgba(0.0, 0.0, 0.0, 1.0))) {
        let shadow = c.CreateDropShadow()?;
        shadow.SetBlurRadius(26.0 * s)?;
        shadow.SetOpacity(0.5)?;
        shadow.SetOffset(Vector3 { X: 0.0, Y: 8.0 * s, Z: 0.0 })?;
        shadow.SetMask(&mask.brush)?;
        let host = c.CreateSpriteVisual()?;
        host.SetSize(Vector2 { X: cw, Y: ch })?;
        host.SetShadow(&shadow)?;
        card_v.Children()?.InsertAtTop(&host)?;
    }
    let backdrop = c.CreateSpriteVisual()?;
    backdrop.SetSize(Vector2 { X: cw, Y: ch })?;
    backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
    backdrop.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
    card_v.Children()?.InsertAtTop(&backdrop)?;
    let tint = c.CreateShapeVisual()?;
    tint.SetSize(Vector2 { X: cw, Y: ch })?;
    let shape = c.CreateSpriteShapeWithGeometry(&geom)?;
    shape.SetFillBrush(&c.CreateColorBrushWithColor(Rgba(0.12, 0.12, 0.14, 0.82).ui())?)?;
    shape.SetStrokeBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.13).ui())?)?;
    shape.SetStrokeThickness(1.0)?;
    tint.Shapes()?.Append(&shape)?;
    card_v.Children()?.InsertAtTop(&tint)?;

    let highlight = c.CreateSpriteVisual()?;
    highlight.SetBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.09).ui())?)?;
    highlight.SetOpacity(0.0)?;
    let hl_geom = c.CreateRoundedRectangleGeometry()?;
    hl_geom.SetCornerRadius(Vector2 { X: 5.0 * s, Y: 5.0 * s })?;
    let follow = c.CreateExpressionAnimationWithExpression(h!("v.Size"))?;
    follow.SetReferenceParameter(h!("v"), &highlight)?;
    hl_geom.StartAnimation(h!("Size"), &follow)?;
    highlight.SetClip(&c.CreateGeometricClipWithGeometry(&hl_geom)?)?;
    root.Children()?.InsertAtTop(&card_v)?;
    // The highlight lives in window coordinates (outside the animated card container).
    let hl_host = c.CreateContainerVisual()?;
    hl_host.Children()?.InsertAtTop(&highlight)?;
    card_v.Children()?.InsertAtTop(&hl_host)?;
    hl_host.SetOffset(Vector3 { X: -mx, Y: -my, Z: 0.0 })?;

    let check = if items.iter().any(|i| i.checked) { g.text("\u{E73E}", 12.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.95)) } else { None };
    for (i, item) in items.iter().enumerate() {
        let row = &rows[i];
        if item.separator {
            let line = c.CreateSpriteVisual()?;
            line.SetBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.1).ui())?)?;
            let inset = (10.0 * s).round();
            line.SetSize(Vector2 { X: cw - inset * 2.0, Y: 1.0 })?;
            line.SetOffset(Vector3 { X: inset, Y: ((row.top + row.bottom) / 2.0).round(), Z: 0.0 })?;
            card_v.Children()?.InsertAtTop(&line)?;
            continue;
        }
        if let Some(l) = &layouts[i] {
            let color = if item.enabled { Rgba(1.0, 1.0, 1.0, 0.96) } else { Rgba(1.0, 1.0, 1.0, 0.38) };
            if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, l, 1.0, 0.0, color)) {
                let t = c.CreateSpriteVisual()?;
                t.SetBrush(&surf.brush)?;
                t.SetSize(Vector2 { X: surf.w, Y: surf.h })?;
                t.SetOffset(Vector3 { X: left - 1.0, Y: (row.top + (row.bottom - row.top - surf.h) / 2.0).round(), Z: 0.0 })?;
                card_v.Children()?.InsertAtTop(&t)?;
            }
        }
        if item.checked {
            if let Some(ck) = &check {
                let v = c.CreateSpriteVisual()?;
                v.SetBrush(&ck.brush)?;
                v.SetSize(Vector2 { X: ck.w, Y: ck.h })?;
                v.SetOffset(Vector3 { X: ((left - ck.w) / 2.0).round(), Y: (row.top + (row.bottom - row.top - ck.h) / 2.0).round(), Z: 0.0 })?;
                card_v.Children()?.InsertAtTop(&v)?;
            }
        }
    }

    // Open: fade in while rising a few pixels into place.
    card_v.SetOffset(Vector3 { X: mx, Y: my + 8.0 * s, Z: 0.0 })?;
    card_v.SetOpacity(0.0)?;
    let rise = c.CreateVector3KeyFrameAnimation()?;
    rise.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: mx, Y: my, Z: 0.0 }, &g.ease)?;
    rise.SetDuration(ts(180.0))?;
    card_v.StartAnimation(h!("Offset"), &rise)?;
    let fade = c.CreateScalarKeyFrameAnimation()?;
    fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &g.ease)?;
    fade.SetDuration(ts(110.0))?;
    card_v.StartAnimation(h!("Opacity"), &fade)?;
    Ok((target, highlight))
}

fn set_hover(s: &mut State, idx: Option<usize>) {
    s.hover = idx;
    let _ = (|| -> Result<()> {
        match idx {
            Some(i) => {
                let r = &s.rows[i];
                let (l, t, rr, _) = s.card;
                s.highlight.SetOffset(Vector3 { X: l + s.inset, Y: t + r.top, Z: 0.0 })?;
                s.highlight.SetSize(Vector2 { X: rr - l - s.inset * 2.0, Y: r.bottom - r.top })?;
                s.highlight.SetOpacity(1.0)?;
            }
            None => s.highlight.SetOpacity(0.0)?,
        }
        Ok(())
    })();
}

fn row_at(s: &State, x: f32, y: f32) -> Option<usize> {
    let (l, t, r, b) = s.card;
    if x < l || x >= r || y < t || y >= b {
        return None;
    }
    s.rows.iter().position(|row| y - t >= row.top && y - t < row.bottom && row.selectable)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = MENU.with(|m| {
        let Ok(mut guard) = m.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.hwnd != hwnd {
            return false;
        }
        match msg {
            WM_MOUSEMOVE => {
                if !s.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    s.tracking = true;
                }
                let r = row_at(s, get_x_lparam(lp.0) as f32, get_y_lparam(lp.0) as f32);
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
                let r = row_at(s, get_x_lparam(lp.0) as f32, get_y_lparam(lp.0) as f32);
                let (l, t, rr, b) = s.card;
                let (x, y) = (get_x_lparam(lp.0) as f32, get_y_lparam(lp.0) as f32);
                let inside = x >= l && x < rr && y >= t && y < b;
                if r.is_some() {
                    s.result = r;
                    s.done = true;
                } else if !inside {
                    s.done = true; // the shadow margin counts as outside
                }
                true
            }
            WM_KEYDOWN => {
                let selectable: Vec<usize> = s.rows.iter().enumerate().filter(|(_, r)| r.selectable).map(|(i, _)| i).collect();
                let pos = s.hover.and_then(|h| selectable.iter().position(|&i| i == h));
                match VIRTUAL_KEY(wp.0 as u16) {
                    VK_ESCAPE => s.done = true,
                    VK_DOWN => {
                        let next = match pos {
                            Some(p) => selectable.get((p + 1) % selectable.len()).copied(),
                            None => selectable.first().copied(),
                        };
                        set_hover(s, next);
                    }
                    VK_UP => {
                        let next = match pos {
                            Some(p) => selectable.get((p + selectable.len() - 1) % selectable.len()).copied(),
                            None => selectable.last().copied(),
                        };
                        set_hover(s, next);
                    }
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
            WM_ACTIVATE => {
                // Losing activation = the user clicked or switched somewhere else.
                if (wp.0 & 0xffff) as u32 == WA_INACTIVE {
                    s.done = true;
                }
                false
            }
            _ => false,
        }
    });
    if handled {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }
}
