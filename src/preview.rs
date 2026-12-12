//! Window previews: live DWM thumbnails of an app's windows in a card above its dock icon,
//! like the taskbar's. Click a tile to switch to that window, the × (or a middle-click) to
//! close it. Not modal: the dock keeps tracking the cursor and switches or hides the
//! preview as it moves.
//!
//! The card is drawn with a compositor target *below* the window's content, because DWM
//! draws thumbnails as part of that content: a normal (topmost) target would cover them.

use std::cell::RefCell;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::SpriteVisual;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, h, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, rect, ts};
use crate::popup;
use crate::util::{get_x_lparam, get_y_lparam};

/// Posted to the dock when the cursor leaves the preview (the dock decides whether to hide).
pub const WM_APP_PREVIEW_LEFT: u32 = WM_APP + 5;
const TIMER_FADE: usize = 1;

pub struct WinTile {
    pub hwnd: HWND,
    pub title: String,
    pub minimized: bool,
    pub elsewhere: bool,
}

struct Tile {
    hwnd: HWND,
    thumb: Option<isize>,
    rect: (f32, f32, f32, f32),
    close: (f32, f32, f32, f32),
}

struct State {
    hwnd: HWND,
    notify: HWND,
    app_id: String,
    signature: String,
    _target: DesktopWindowTarget,
    tiles: Vec<Tile>,
    hover: Option<usize>,
    hover_close: bool,
    highlight: SpriteVisual,
    close_glyph: SpriteVisual,
    tracking: bool,
    fade: u8,
}

thread_local! {
    static PREVIEW: RefCell<Option<State>> = const { RefCell::new(None) };
    static REGISTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn is_visible() -> bool {
    PREVIEW.with(|p| p.try_borrow().map(|p| p.is_some()).unwrap_or(true))
}

pub fn current_app() -> Option<String> {
    PREVIEW.with(|p| p.try_borrow().ok().and_then(|p| p.as_ref().map(|s| s.app_id.clone())))
}

pub fn cursor_inside() -> bool {
    PREVIEW.with(|p| {
        let Ok(p) = p.try_borrow() else { return true };
        let Some(s) = p.as_ref() else { return false };
        unsafe {
            let mut pt = POINT::default();
            let mut r = RECT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = GetWindowRect(s.hwnd, &mut r);
            pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
        }
    })
}

pub fn hide() {
    let state = PREVIEW.with(|p| p.try_borrow_mut().ok().and_then(|mut p| p.take()));
    if let Some(s) = state {
        unsafe {
            for t in &s.tiles {
                if let Some(th) = t.thumb {
                    let _ = DwmUnregisterThumbnail(th);
                }
            }
            let _ = DestroyWindow(s.hwnd);
        }
    }
}

/// Shows (or refreshes) the preview for an app. A no-op if it already shows exactly these
/// windows; otherwise the card is rebuilt.
#[allow(clippy::too_many_arguments)]
pub fn show(g: &mut Gfx, notify: HWND, app_id: &str, app_name: &str, wins: &[WinTile], anchor: POINT, scale: f32, mon: RECT) {
    if wins.is_empty() {
        hide();
        return;
    }
    let signature = format!(
        "{app_id}|{:?}|{}",
        anchor.x,
        wins.iter().map(|w| format!("{:?}{}{}{}", w.hwnd.0, w.title, w.minimized, w.elsewhere)).collect::<Vec<_>>().join(";")
    );
    if PREVIEW.with(|p| p.borrow().as_ref().map(|s| s.signature == signature).unwrap_or(false)) {
        return;
    }
    hide();
    let s = scale;
    let px = |v: f32| (v * s).round();
    let (box_w, box_h) = (px(220.0), px(138.0));
    let title_h = px(28.0);
    let gap = px(8.0);
    let pad = px(10.0);
    let margin = px(28.0);
    let cols = wins.len().min(5);
    let rows = wins.len().div_ceil(cols);
    let card_w = pad * 2.0 + cols as f32 * box_w + (cols as f32 - 1.0) * gap;
    let card_h = pad * 2.0 + rows as f32 * (title_h + box_h) + (rows as f32 - 1.0) * gap;
    let cx = (anchor.x as f32 - card_w / 2.0).clamp(mon.left as f32 + px(8.0), mon.right as f32 - card_w - px(8.0)).round();
    let cy = (anchor.y as f32 - px(6.0) - card_h).round();

    let hwnd = unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let hinst: HINSTANCE = hinst.into();
        if !REGISTERED.get() {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("RustDockPreview"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            REGISTERED.set(true);
        }
        let Ok(h) = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("RustDockPreview"),
            w!("rust-dock preview"),
            WS_POPUP,
            (cx - margin) as i32,
            (cy - margin) as i32,
            (card_w + margin * 2.0) as i32,
            (card_h + margin * 2.0) as i32,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            crate::log!("preview: could not create the window");
            return;
        };
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_HOSTBACKDROPBRUSH, &on as *const _ as _, 4);
        let corner = DWMWCP_DONOTROUND.0;
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);
        h
    };

    let built = (|| -> windows::core::Result<(DesktopWindowTarget, Vec<Tile>, SpriteVisual, SpriteVisual)> {
        let c = g.c.clone();
        let (target, root) = g.target_below(hwnd)?;
        let radius = px(8.0);
        let card = c.CreateContainerVisual()?;
        card.SetOffset(Vector3 { X: margin, Y: margin, Z: 0.0 })?;
        let geom = c.CreateRoundedRectangleGeometry()?;
        geom.SetSize(Vector2 { X: card_w, Y: card_h })?;
        geom.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
        if let Some(mask) = g.surface(card_w, card_h, |dc| Gfx::fill_round(dc, rect(0.0, 0.0, card_w, card_h), radius, Rgba(0.0, 0.0, 0.0, 1.0))) {
            let shadow = c.CreateDropShadow()?;
            shadow.SetBlurRadius(26.0 * s)?;
            shadow.SetOpacity(0.5)?;
            shadow.SetOffset(Vector3 { X: 0.0, Y: 8.0 * s, Z: 0.0 })?;
            shadow.SetMask(&mask.brush)?;
            let host = c.CreateSpriteVisual()?;
            host.SetSize(Vector2 { X: card_w, Y: card_h })?;
            host.SetShadow(&shadow)?;
            card.Children()?.InsertAtTop(&host)?;
        }
        let backdrop = c.CreateSpriteVisual()?;
        backdrop.SetSize(Vector2 { X: card_w, Y: card_h })?;
        backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
        backdrop.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
        card.Children()?.InsertAtTop(&backdrop)?;
        let tint = c.CreateShapeVisual()?;
        tint.SetSize(Vector2 { X: card_w, Y: card_h })?;
        let fill = c.CreateSpriteShapeWithGeometry(&geom)?;
        fill.SetFillBrush(&c.CreateColorBrushWithColor(Rgba(0.12, 0.12, 0.14, 0.84).ui())?)?;
        tint.Shapes()?.Append(&fill)?;
        let bgeom = c.CreateRoundedRectangleGeometry()?;
        bgeom.SetOffset(Vector2 { X: 0.5, Y: 0.5 })?;
        bgeom.SetSize(Vector2 { X: card_w - 1.0, Y: card_h - 1.0 })?;
        bgeom.SetCornerRadius(Vector2 { X: radius - 0.5, Y: radius - 0.5 })?;
        let border = c.CreateSpriteShapeWithGeometry(&bgeom)?;
        border.SetStrokeBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.12).ui())?)?;
        border.SetStrokeThickness(1.0)?;
        tint.Shapes()?.Append(&border)?;
        card.Children()?.InsertAtTop(&tint)?;
        let highlight = popup::highlight(g, &card, s)?;
        root.Children()?.InsertAtTop(&card)?;

        let mut tiles = Vec::new();
        for (i, win) in wins.iter().enumerate() {
            let (col, row) = (i % cols, i / cols);
            let tl = pad + col as f32 * (box_w + gap);
            let tt = pad + row as f32 * (title_h + box_h + gap);
            let title = if win.title.is_empty() { app_name.to_string() } else { win.title.clone() };
            if let Some(l) = g.layout(&title, 12.0 * s, false, 0, box_w - px(34.0)) {
                if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.92))) {
                    let _ = popup::sprite(g, &card, &surf, tl + px(6.0), tt + (title_h - surf.h) / 2.0);
                }
            }
            // The live thumbnail, fitted into the box below the title.
            let thumb = unsafe { DwmRegisterThumbnail(hwnd, win.hwnd).ok() };
            let src = thumb.and_then(|t| unsafe { DwmQueryThumbnailSourceSize(t).ok() }).filter(|sz| sz.cx > 4 && sz.cy > 4);
            let (bx, by) = (tl, tt + title_h);
            let dest = match src {
                Some(sz) => {
                    let k = ((box_w - px(8.0)) / sz.cx as f32).min((box_h - px(8.0)) / sz.cy as f32).min(1.0);
                    let (dw, dh) = (sz.cx as f32 * k, sz.cy as f32 * k);
                    let l = margin + bx + (box_w - dw) / 2.0;
                    let t = margin + by + (box_h - dh) / 2.0;
                    RECT { left: l.round() as i32, top: t.round() as i32, right: (l + dw).round() as i32, bottom: (t + dh).round() as i32 }
                }
                None => RECT::default(),
            };
            if src.is_none() {
                // No live image (minimized without a cached frame, another desktop...).
                let note = if win.elsewhere {
                    "On another desktop"
                } else if win.minimized {
                    "Minimized"
                } else {
                    "No preview"
                };
                if let Some(l) = g.layout(note, 12.0 * s, false, 0, box_w) {
                    if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.45))) {
                        let _ = popup::sprite(g, &card, &surf, bx + (box_w - surf.w) / 2.0, by + (box_h - surf.h) / 2.0);
                    }
                }
            }
            if let Some(t) = thumb {
                let props = DWM_THUMBNAIL_PROPERTIES {
                    dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
                    rcDestination: dest,
                    opacity: 0,
                    fVisible: BOOL::from(src.is_some()),
                    fSourceClientAreaOnly: BOOL(0),
                    ..Default::default()
                };
                unsafe {
                    let _ = DwmUpdateThumbnailProperties(t, &props);
                }
            }
            let close_sz = px(22.0);
            let close = (tl + box_w - close_sz - px(3.0), tt + (title_h - close_sz) / 2.0, tl + box_w - px(3.0), tt + (title_h + close_sz) / 2.0);
            tiles.push(Tile { hwnd: win.hwnd, thumb, rect: (tl, tt, tl + box_w, tt + title_h + box_h), close });
        }
        let close_glyph = match g.text("\u{E711}", 10.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.9)) {
            Some(surf) => popup::sprite(g, &card, &surf, 0.0, 0.0)?,
            None => c.CreateSpriteVisual()?,
        };
        close_glyph.SetOpacity(0.0)?;
        // Fade the card in; the thumbnails follow on a timer (DWM, not the compositor).
        card.SetOpacity(0.0)?;
        let fade = c.CreateScalarKeyFrameAnimation()?;
        fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &g.ease)?;
        fade.SetDuration(ts(110.0))?;
        card.StartAnimation(h!("Opacity"), &fade)?;
        Ok((target, tiles, highlight, close_glyph))
    })();

    let (target, tiles, highlight, close_glyph) = match built {
        Ok(v) => v,
        Err(e) => {
            crate::log!("preview: build failed: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
    };
    crate::log!(
        "preview: {} window(s) of {app_id}, {} live thumbnail(s)",
        tiles.len(),
        tiles.iter().filter(|t| t.thumb.is_some()).count()
    );
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), TIMER_FADE, 16, None);
    }
    PREVIEW.with(|p| {
        *p.borrow_mut() = Some(State {
            hwnd,
            notify,
            app_id: app_id.to_string(),
            signature,
            _target: target,
            tiles,
            hover: None,
            hover_close: false,
            highlight,
            close_glyph,
            tracking: false,
            fade: 0,
        })
    });
}

fn update_hover(s: &mut State, x: f32, y: f32, margin: f32) {
    let (cx, cy) = (x - margin, y - margin);
    let hit = s.tiles.iter().position(|t| cx >= t.rect.0 && cx < t.rect.2 && cy >= t.rect.1 && cy < t.rect.3);
    let on_close = hit.map(|i| {
        let c = s.tiles[i].close;
        cx >= c.0 && cx < c.2 && cy >= c.1 && cy < c.3
    });
    if hit != s.hover || on_close.unwrap_or(false) != s.hover_close {
        s.hover = hit;
        s.hover_close = on_close.unwrap_or(false);
        popup::place(&s.highlight, hit.map(|i| s.tiles[i].rect));
        let _ = (|| -> windows::core::Result<()> {
            match hit {
                Some(i) => {
                    let c = s.tiles[i].close;
                    let size = s.close_glyph.Size()?;
                    s.close_glyph.SetOffset(Vector3 { X: (c.0 + (c.2 - c.0 - size.X) / 2.0).round(), Y: (c.1 + (c.3 - c.1 - size.Y) / 2.0).round(), Z: 0.0 })?;
                    s.close_glyph.SetOpacity(if s.hover_close { 1.0 } else { 0.55 })?;
                }
                None => s.close_glyph.SetOpacity(0.0)?,
            }
            Ok(())
        })();
    }
}

enum After {
    None,
    Activate(HWND),
    Close(HWND),
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mut after = After::None;
    let handled = PREVIEW.with(|p| {
        let Ok(mut guard) = p.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.hwnd != hwnd {
            return false;
        }
        // Card origin inside the window (the shadow margin).
        let margin = margin_of(s);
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
                update_hover(s, x, y, margin);
                true
            }
            0x02A3 => {
                // WM_MOUSELEAVE: let the dock decide whether the cursor went back to it.
                s.tracking = false;
                update_hover(s, -1.0, -1.0, margin);
                unsafe {
                    let _ = PostMessageW(Some(s.notify), WM_APP_PREVIEW_LEFT, WPARAM(0), LPARAM(0));
                }
                true
            }
            WM_LBUTTONUP => {
                update_hover(s, x, y, margin);
                if let Some(i) = s.hover {
                    after = if s.hover_close { After::Close(s.tiles[i].hwnd) } else { After::Activate(s.tiles[i].hwnd) };
                }
                true
            }
            WM_MBUTTONUP => {
                update_hover(s, x, y, margin);
                if let Some(i) = s.hover {
                    after = After::Close(s.tiles[i].hwnd);
                }
                true
            }
            WM_TIMER if wp.0 == TIMER_FADE => {
                s.fade = s.fade.saturating_add(1);
                let opacity = ((s.fade as u32 * 255) / 7).min(255) as u8;
                for t in &s.tiles {
                    if let Some(th) = t.thumb {
                        let props = DWM_THUMBNAIL_PROPERTIES { dwFlags: DWM_TNP_OPACITY, opacity, ..Default::default() };
                        unsafe {
                            let _ = DwmUpdateThumbnailProperties(th, &props);
                        }
                    }
                }
                if opacity == 255 {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_FADE);
                    }
                }
                true
            }
            WM_MOUSEACTIVATE => false,
            _ => false,
        }
    });
    match after {
        After::Activate(h) => {
            hide();
            crate::winlist::activate(h);
        }
        After::Close(h) => {
            crate::winlist::close(h);
        }
        After::None => {}
    }
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
}

/// The card's offset inside the window: the tile rects are card-relative, the window's
/// mouse coordinates aren't.
fn margin_of(s: &State) -> f32 {
    unsafe {
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(s.hwnd) as f32 / 96.0;
        (28.0 * dpi).round()
    }
}
