//! Shared plumbing for the dock's pop-ups (menus, tray overflow, volume mixer): a window
//! hosting a blurred translucent card with a soft shadow that fades and rises into place,
//! and a modal loop that keeps the rest of the dock running underneath.
//!
//! A pop-up normally takes activation, so it gets the keyboard and learns about outside
//! clicks by losing it. `--poke` opens pop-ups without activation (for screenshots that
//! don't steal the user's focus); those close on a timer instead.

use std::collections::HashSet;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, h, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, rect, ts};

thread_local! {
    static REGISTERED: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Set by `--poke`: the next pop-up opens without activation and closes by itself.
    pub static PASSIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct Card {
    pub hwnd: HWND,
    pub _target: DesktopWindowTarget,
    /// The card itself (backgrounds and content), which opens and closes as one.
    pub root: ContainerVisual,
    /// Container for the card's content, in card coordinates (0,0 = card's top-left).
    pub content: ContainerVisual,
    /// Card rectangle in window coordinates (for hit-testing mouse messages).
    pub rect: (f32, f32, f32, f32),
    pub passive: bool,
}

/// Opens a card of `w`×`h` with its bottom edge centred on `anchor` (screen coordinates),
/// kept on the monitor.
#[allow(clippy::too_many_arguments)]
pub fn open(g: &mut Gfx, class: PCWSTR, proc: WNDPROC, w: f32, h: f32, anchor: POINT, scale: f32, mon: RECT) -> Option<Card> {
    open_stack(g, class, proc, w, &[h], 0.0, anchor, scale, mon)
}

/// Like `open`, with several cards of width `w` stacked top to bottom, `gap` apart (the
/// calendar's notifications tile above its month). They open, rise and close together; the
/// content layer spans the whole stack, 0,0 being the top card's top-left corner.
#[allow(clippy::too_many_arguments)]
pub fn open_stack(g: &mut Gfx, class: PCWSTR, proc: WNDPROC, w: f32, heights: &[f32], gap: f32, anchor: POINT, scale: f32, mon: RECT) -> Option<Card> {
    let h = heights.iter().sum::<f32>() + gap * (heights.len().max(1) - 1) as f32;
    let px = |v: f32| (v * scale).round();
    let margin = px(28.0);
    let cx = (anchor.x as f32 - w / 2.0).clamp(mon.left as f32 + px(8.0), mon.right as f32 - w - px(8.0)).round();
    let cy = (anchor.y as f32 - h).max(mon.top as f32 + px(8.0)).round();
    let passive = PASSIVE.with(|p| p.replace(false));
    let hwnd = unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let name = class.to_string().unwrap_or_default();
        if REGISTERED.with(|r| r.borrow_mut().insert(name)) {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: proc,
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        let mut ex = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if passive {
            ex |= WS_EX_NOACTIVATE;
        }
        CreateWindowExW(
            ex,
            class,
            w!("win-dock pop-up"),
            WS_POPUP,
            (cx - margin) as i32,
            (cy - margin) as i32,
            (w + margin * 2.0) as i32,
            (h + margin * 2.0) as i32,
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
    let mut segments = Vec::new();
    let mut y = 0.0;
    for &sh in heights {
        segments.push((y, sh));
        y += sh + gap;
    }
    match build(g, hwnd, w, h, &segments, margin, scale) {
        Ok((target, root, content)) => {
            unsafe {
                if passive {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    SetTimer(Some(hwnd), 0xC105E, 3500, None);
                } else {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd));
                }
            }
            Some(Card { hwnd, _target: target, root, content, rect: (margin, margin, margin + w, margin + h), passive })
        }
        Err(e) => {
            crate::log!("popup: build failed: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            None
        }
    }
}

/// Timer id a passive pop-up uses to close itself (pop-up wndprocs treat it as "done").
pub const PASSIVE_TIMER: usize = 0xC105E;

/// WM_NCHITTEST for a pop-up: the card is the window, the shadow margin round it lets
/// the mouse through to the dock underneath (same thread, which is all HTTRANSPARENT
/// reaches). The margin overlaps the top of the dock: without this, a click on the upper
/// half of the volume icon landed on the mixer's margin instead.
pub fn hit_test(card: &Card, hwnd: HWND, lp: LPARAM) -> LRESULT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    let x = (lp.0 & 0xffff) as i16 as i32 - r.left;
    let y = ((lp.0 >> 16) & 0xffff) as i16 as i32 - r.top;
    let (l, t, rr, b) = card.rect;
    let on_card = (x as f32) >= l && (x as f32) < rr && (y as f32) >= t && (y as f32) < b;
    LRESULT(if on_card { HTCLIENT as isize } else { HTTRANSPARENT as isize })
}

/// The pop-up's visuals: per segment (its top and height, in a stack `cw` wide and `ch`
/// tall) a card background, then one content layer over all of them.
#[allow(clippy::too_many_arguments)]
fn build(g: &mut Gfx, hwnd: HWND, cw: f32, ch: f32, segments: &[(f32, f32)], margin: f32, s: f32) -> Result<(DesktopWindowTarget, ContainerVisual, ContainerVisual)> {
    let c = g.c.clone();
    let (target, root) = g.target(hwnd)?;
    let radius = (8.0 * s).round();
    let card = c.CreateContainerVisual()?;
    card.SetSize(Vector2 { X: cw, Y: ch })?;
    for &(top, sh) in segments {
        let seg = c.CreateContainerVisual()?;
        seg.SetSize(Vector2 { X: cw, Y: sh })?;
        seg.SetOffset(Vector3 { X: 0.0, Y: top, Z: 0.0 })?;
        let geom = c.CreateRoundedRectangleGeometry()?;
        geom.SetSize(Vector2 { X: cw, Y: sh })?;
        geom.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
        if let Some(mask) = g.surface(cw, sh, |dc| Gfx::fill_round(dc, rect(0.0, 0.0, cw, sh), radius, Rgba(0.0, 0.0, 0.0, 1.0))) {
            let shadow = c.CreateDropShadow()?;
            shadow.SetBlurRadius(26.0 * s)?;
            shadow.SetOpacity(0.5)?;
            shadow.SetOffset(Vector3 { X: 0.0, Y: 8.0 * s, Z: 0.0 })?;
            shadow.SetMask(&mask.brush)?;
            let host = c.CreateSpriteVisual()?;
            host.SetSize(Vector2 { X: cw, Y: sh })?;
            host.SetShadow(&shadow)?;
            seg.Children()?.InsertAtTop(&host)?;
        }
        let backdrop = c.CreateSpriteVisual()?;
        backdrop.SetSize(Vector2 { X: cw, Y: sh })?;
        backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
        backdrop.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
        seg.Children()?.InsertAtTop(&backdrop)?;
        let tint = c.CreateShapeVisual()?;
        tint.SetSize(Vector2 { X: cw, Y: sh })?;
        let shape = c.CreateSpriteShapeWithGeometry(&geom)?;
        shape.SetFillBrush(&c.CreateColorBrushWithColor(Rgba(0.12, 0.12, 0.14, 0.82).ui())?)?;
        tint.Shapes()?.Append(&shape)?;
        // Border on its own outline, inset half a pixel, so the 1 px stroke is one crisp row
        // all the way round (centred on the edge, the corners came out brighter than the sides).
        let border_geom = c.CreateRoundedRectangleGeometry()?;
        border_geom.SetOffset(Vector2 { X: 0.5, Y: 0.5 })?;
        border_geom.SetSize(Vector2 { X: cw - 1.0, Y: sh - 1.0 })?;
        border_geom.SetCornerRadius(Vector2 { X: radius - 0.5, Y: radius - 0.5 })?;
        let border = c.CreateSpriteShapeWithGeometry(&border_geom)?;
        border.SetStrokeBrush(&g.edge_brush(crate::gfx::EDGE_TOP, crate::gfx::EDGE_BOTTOM, sh)?)?;
        border.SetStrokeThickness(1.0)?;
        tint.Shapes()?.Append(&border)?;
        seg.Children()?.InsertAtTop(&tint)?;
        card.Children()?.InsertAtTop(&seg)?;
    }
    let content = c.CreateContainerVisual()?;
    card.Children()?.InsertAtTop(&content)?;
    root.Children()?.InsertAtTop(&card)?;

    // Open: fade in while rising a few pixels into place.
    card.SetOffset(Vector3 { X: margin, Y: margin + 8.0 * s, Z: 0.0 })?;
    card.SetOpacity(0.0)?;
    let rise = c.CreateVector3KeyFrameAnimation()?;
    rise.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: margin, Y: margin, Z: 0.0 }, &g.ease)?;
    rise.SetDuration(ts(180.0))?;
    card.StartAnimation(h!("Offset"), &rise)?;
    let fade = c.CreateScalarKeyFrameAnimation()?;
    fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &g.ease)?;
    fade.SetDuration(ts(110.0))?;
    card.StartAnimation(h!("Opacity"), &fade)?;
    Ok((target, card, content))
}

/// Timer id of a closing pop-up's last moment.
const DISMISS_TIMER: usize = 0xD15;

thread_local! {
    /// Pop-ups fading out: kept (their compositor target with them) until their timer ends.
    static CLOSING: std::cell::RefCell<Vec<Card>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Closes a pop-up the way it opened, in reverse and quicker: it fades and sinks a few
/// pixels, then the window goes. Whatever was chosen in it runs meanwhile.
pub fn dismiss(card: Card) {
    let _ = (|| -> Result<()> {
        let c = card.root.Compositor()?;
        let ease = c.CreateCubicBezierEasingFunction(Vector2 { X: 0.4, Y: 0.0 }, Vector2 { X: 1.0, Y: 1.0 })?;
        let fade = c.CreateScalarKeyFrameAnimation()?;
        fade.InsertKeyFrameWithEasingFunction(1.0, 0.0, &ease)?;
        fade.SetDuration(ts(110.0))?;
        card.root.StartAnimation(h!("Opacity"), &fade)?;
        // From where the card rests (its opening rise may still be under way).
        let (x, y) = (card.rect.0, card.rect.1);
        let sink = c.CreateVector3KeyFrameAnimation()?;
        sink.InsertKeyFrameWithEasingFunction(0.0, Vector3 { X: x, Y: y, Z: 0.0 }, &ease)?;
        sink.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: x, Y: y + 6.0, Z: 0.0 }, &ease)?;
        sink.SetDuration(ts(120.0))?;
        card.root.StartAnimation(h!("Offset"), &sink)
    })();
    unsafe {
        SetTimer(Some(card.hwnd), DISMISS_TIMER, 130, Some(dismissed));
    }
    CLOSING.with(|c| c.borrow_mut().push(card));
}

unsafe extern "system" fn dismissed(hwnd: HWND, _msg: u32, id: usize, _time: u32) {
    unsafe {
        let _ = KillTimer(Some(hwnd), id);
    }
    CLOSING.with(|c| c.borrow_mut().retain(|card| card.hwnd != hwnd));
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

/// A rounded "hover" pill that `place` moves around: it fades in quickly, glides from row
/// to row, and fades out a little slower.
pub fn highlight(g: &Gfx, parent: &ContainerVisual, s: f32) -> Result<SpriteVisual> {
    let c = &g.c;
    let hl = c.CreateSpriteVisual()?;
    hl.SetBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.09).ui())?)?;
    hl.SetOpacity(0.0)?;
    let geom = c.CreateRoundedRectangleGeometry()?;
    geom.SetCornerRadius(Vector2 { X: 5.0 * s, Y: 5.0 * s })?;
    let follow = c.CreateExpressionAnimationWithExpression(h!("v.Size"))?;
    follow.SetReferenceParameter(h!("v"), &hl)?;
    geom.StartAnimation(h!("Size"), &follow)?;
    hl.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
    parent.Children()?.InsertAtTop(&hl)?;
    Ok(hl)
}

pub fn place(hl: &SpriteVisual, r: Option<(f32, f32, f32, f32)>) {
    let _ = (|| -> Result<()> {
        let c = hl.Compositor()?;
        let ease = c.CreateCubicBezierEasingFunction(Vector2 { X: 0.2, Y: 0.85 }, Vector2 { X: 0.25, Y: 1.0 })?;
        let fade = |to: f32, ms: f32| -> Result<()> {
            let a = c.CreateScalarKeyFrameAnimation()?;
            a.InsertKeyFrameWithEasingFunction(1.0, to, &ease)?;
            a.SetDuration(ts(ms))?;
            hl.StartAnimation(h!("Opacity"), &a)
        };
        // Whether it's showing, kept on the visual itself (its Comment).
        let shown = hl.Comment()? == "on";
        match r {
            Some((l, t, rr, b)) => {
                let (off, size) = (Vector3 { X: l, Y: t, Z: 0.0 }, Vector2 { X: rr - l, Y: b - t });
                if shown {
                    let a = c.CreateVector3KeyFrameAnimation()?;
                    a.InsertKeyFrameWithEasingFunction(1.0, off, &ease)?;
                    a.SetDuration(ts(70.0))?;
                    hl.StartAnimation(h!("Offset"), &a)?;
                    let s = c.CreateVector2KeyFrameAnimation()?;
                    s.InsertKeyFrameWithEasingFunction(1.0, size, &ease)?;
                    s.SetDuration(ts(70.0))?;
                    hl.StartAnimation(h!("Size"), &s)?;
                } else {
                    hl.StopAnimation(h!("Offset"))?;
                    hl.StopAnimation(h!("Size"))?;
                    hl.SetOffset(off)?;
                    hl.SetSize(size)?;
                    fade(1.0, 60.0)?;
                    hl.SetComment(h!("on"))?;
                }
            }
            None if shown => {
                fade(0.0, 100.0)?;
                hl.SetComment(h!("off"))?;
            }
            None => {}
        }
        Ok(())
    })();
}

/// Adds a sprite showing `surface` at (x, y) in `parent`.
pub fn sprite(g: &Gfx, parent: &ContainerVisual, surface: &crate::gfx::Surface, x: f32, y: f32) -> Result<SpriteVisual> {
    let v = g.c.CreateSpriteVisual()?;
    v.SetBrush(&surface.brush)?;
    v.SetSize(Vector2 { X: surface.w, Y: surface.h })?;
    v.SetOffset(Vector3 { X: x.round(), Y: y.round(), Z: 0.0 })?;
    parent.Children()?.InsertAtTop(&v)?;
    Ok(v)
}

/// A solid rectangle (separators, slider tracks).
pub fn solid(g: &Gfx, parent: &ContainerVisual, color: Rgba, l: f32, t: f32, w: f32, h: f32, radius: f32) -> Result<SpriteVisual> {
    let c = &g.c;
    let v = c.CreateSpriteVisual()?;
    v.SetBrush(&c.CreateColorBrushWithColor(color.ui())?)?;
    v.SetSize(Vector2 { X: w, Y: h })?;
    v.SetOffset(Vector3 { X: l, Y: t, Z: 0.0 })?;
    if radius > 0.0 {
        let geom = c.CreateRoundedRectangleGeometry()?;
        geom.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
        let follow = c.CreateExpressionAnimationWithExpression(h!("v.Size"))?;
        follow.SetReferenceParameter(h!("v"), &v)?;
        geom.StartAnimation(h!("Size"), &follow)?;
        v.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
    }
    parent.Children()?.InsertAtTop(&v)?;
    Ok(v)
}

/// Runs messages until `done()` says so, like TrackPopupMenu's loop.
pub fn modal_loop(done: impl Fn() -> bool) {
    unsafe {
        let mut msg = MSG::default();
        while !done() {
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
}
