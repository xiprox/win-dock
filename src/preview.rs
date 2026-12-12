//! Window previews: live DWM thumbnails of an app's windows in a card above its dock icon,
//! like the taskbar's. Click a tile to switch to that window, the × (or a middle-click) to
//! close it. Not modal: the dock keeps tracking the cursor and switches or hides the
//! preview as it moves.
//!
//! The card is drawn with a compositor target *below* the window's content, because DWM
//! draws thumbnails as part of that content: a normal (topmost) target would cover them.
//!
//! Shown instantly: one window is created on first use and kept, so showing (or switching
//! to another app) only moves it and rebuilds the card, and nothing fades in. The shadow
//! margin around the card is transparent to the mouse, so it never covers the dock.

use std::cell::RefCell;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{ContainerVisual, SpriteVisual};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, rect};
use crate::popup;
use crate::util::{get_x_lparam, get_y_lparam};

/// Posted to the dock when the cursor leaves the preview (the dock decides whether to hide).
pub const WM_APP_PREVIEW_LEFT: u32 = WM_APP + 5;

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

/// One window's thumbnail, measured: registered with DWM, the part of the window to show
/// (its visible frame, cropped to between 1:1 and 2:1) and the image width that gives.
struct Plan {
    thumb: Option<isize>,
    live: bool,
    source: RECT,
    img_w: f32,
}

fn plan(dest: HWND, win: HWND, img_h: f32) -> Plan {
    let thumb = unsafe { DwmRegisterThumbnail(dest, win).ok() };
    let size = thumb.and_then(|t| unsafe { DwmQueryThumbnailSourceSize(t).ok() }).filter(|sz| sz.cx > 4 && sz.cy > 4);
    let Some(sz) = size else {
        return Plan { thumb, live: false, source: RECT::default(), img_w: (img_h * 1.6).round() };
    };
    // Just the visible frame: windows have invisible resize borders, which would show as
    // an uneven see-through margin round the image.
    let mut vis = RECT { left: 0, top: 0, right: sz.cx, bottom: sz.cy };
    unsafe {
        let (mut wr, mut fr) = (RECT::default(), RECT::default());
        if !IsIconic(win).as_bool()
            && GetWindowRect(win, &mut wr).is_ok()
            && DwmGetWindowAttribute(win, DWMWA_EXTENDED_FRAME_BOUNDS, &mut fr as *mut _ as _, size_of::<RECT>() as u32).is_ok()
            && wr.right - wr.left == sz.cx
            && wr.bottom - wr.top == sz.cy
        {
            let v = RECT { left: fr.left - wr.left, top: fr.top - wr.top, right: fr.right - wr.left, bottom: fr.bottom - wr.top };
            if v.left >= 0 && v.top >= 0 && v.right <= sz.cx && v.bottom <= sz.cy && v.right - v.left > 4 && v.bottom - v.top > 4 {
                vis = v;
            }
        }
    }
    let (vw, vh) = ((vis.right - vis.left) as f32, (vis.bottom - vis.top) as f32);
    let a = vw / vh;
    let ac = a.clamp(1.0, 2.0);
    let mut source = vis;
    if a > ac {
        // Very wide: keep the middle.
        let cw = (vh * ac).round() as i32;
        source.left = vis.left + (vw as i32 - cw) / 2;
        source.right = source.left + cw;
    } else if a < ac {
        // Very tall: keep the top.
        source.bottom = vis.top + (vw / ac).round() as i32;
    }
    Plan { thumb, live: true, source, img_w: (img_h * ac).round() }
}

struct State {
    hwnd: HWND,
    notify: HWND,
    app_id: String,
    signature: String,
    tiles: Vec<Tile>,
    hover: Option<usize>,
    hover_close: bool,
    highlight: SpriteVisual,
    close_glyph: SpriteVisual,
    tracking: bool,
    /// The card in window coordinates (everything else is shadow margin).
    card: (f32, f32, f32, f32),
    /// The window being peeked at (the rest of the desktop faded away), if any.
    peek: Option<HWND>,
    /// The card, which fades out as a whole, and how far the fade-out has come.
    card_visual: ContainerVisual,
    fade_step: Option<u32>,
    /// How far the thumbnails' fade-in has come (None once they're fully shown).
    fade_in_step: Option<u32>,
}

const TIMER_PEEK: usize = 1;
/// Steps the thumbnails' fade-out, every 16 ms for 7 steps.
const TIMER_FADE_OUT: usize = 2;
const FADE_STEPS: u32 = 7;
/// Steps the thumbnails' fade-in alongside the card's (16 ms each).
const TIMER_FADE_IN: usize = 3;
const FADE_IN_STEPS: u32 = 6;
/// How long the cursor rests on a tile before its window is peeked at; from then on the
/// peek follows the cursor from tile to tile at once.
const PEEK_DELAY_MS: u32 = 300;

/// Peek, as the taskbar does on hovering a thumbnail: DWM shows that one window in place
/// and fades the others to glass. dwmapi's DwmpActivateLivePreview (ordinal 113, not
/// exported by name); taskbar replacements use it the same way.
type LivePreviewFn = unsafe extern "system" fn(u32, HWND, HWND, u32, usize) -> i32;

fn live_preview() -> Option<LivePreviewFn> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    static F: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let p = *F.get_or_init(|| unsafe {
        LoadLibraryW(w!("dwmapi.dll"))
            .ok()
            .and_then(|m| GetProcAddress(m, windows::core::PCSTR(113usize as *const u8)))
            .map(|f| f as usize)
            .unwrap_or(0)
    });
    (p != 0).then(|| unsafe { std::mem::transmute::<usize, LivePreviewFn>(p) })
}

/// Peeks at `target` (keeping the preview card above it), or ends the peek.
fn set_peek(s: &mut State, target: Option<HWND>) {
    if s.peek == target {
        return;
    }
    let Some(f) = live_preview() else { return };
    unsafe {
        match target {
            Some(w) => {
                f(1, w, s.hwnd, 1, 0);
            }
            None => {
                f(0, HWND::default(), HWND::default(), 1, 0);
            }
        }
    }
    s.peek = target;
}

/// `--poke peek`: peeks at the first window of the open preview.
pub fn peek_first() {
    PREVIEW.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            if let Some(s) = p.as_mut() {
                if let Some(h) = s.tiles.first().map(|t| t.hwnd) {
                    set_peek(s, Some(h));
                }
            }
        }
    });
}

/// The window and its compositor target, kept for the dock's lifetime.
struct Host {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
}

thread_local! {
    static PREVIEW: RefCell<Option<State>> = const { RefCell::new(None) };
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

/// Whether a preview is up (one fading out doesn't count).
pub fn is_visible() -> bool {
    PREVIEW.with(|p| p.try_borrow().map(|p| p.as_ref().is_some_and(|s| s.fade_step.is_none())).unwrap_or(true))
}

pub fn current_app() -> Option<String> {
    PREVIEW.with(|p| p.try_borrow().ok().and_then(|p| p.as_ref().filter(|s| s.fade_step.is_none()).map(|s| s.app_id.clone())))
}

/// Whether the cursor is on the card (or just around it).
pub fn cursor_inside() -> bool {
    PREVIEW.with(|p| {
        let Ok(p) = p.try_borrow() else { return true };
        let Some(s) = p.as_ref() else { return false };
        unsafe {
            let mut pt = POINT::default();
            let mut r = RECT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = GetWindowRect(s.hwnd, &mut r);
            let slack = 6.0;
            let (x, y) = ((pt.x - r.left) as f32, (pt.y - r.top) as f32);
            x >= s.card.0 - slack && x < s.card.2 + slack && y >= s.card.1 - slack && y < s.card.3 + slack
        }
    })
}

/// Drops the current card and its thumbnails; the window stays (hidden unless `keep`).
fn clear(keep: bool) {
    let state = PREVIEW.with(|p| p.try_borrow_mut().ok().and_then(|mut p| p.take()));
    if let Some(mut s) = state {
        set_peek(&mut s, None);
        unsafe {
            let _ = KillTimer(Some(s.hwnd), TIMER_PEEK);
            let _ = KillTimer(Some(s.hwnd), TIMER_FADE_OUT);
            let _ = KillTimer(Some(s.hwnd), TIMER_FADE_IN);
            for t in &s.tiles {
                if let Some(th) = t.thumb {
                    let _ = DwmUnregisterThumbnail(th);
                }
            }
        }
    }
    HOST.with(|h| {
        if let Some(h) = h.borrow().as_ref() {
            if let Ok(kids) = h.root.Children() {
                let _ = kids.RemoveAll();
            }
            if !keep {
                unsafe {
                    let _ = ShowWindow(h.hwnd, SW_HIDE);
                }
            }
        }
    });
}

/// Fades the preview out (the card in 110 ms; DWM's thumbnails, which our compositor can't
/// animate, in steps on a timer), then drops it. Showing it again meanwhile cancels the fade.
pub fn hide() {
    let fading = PREVIEW.with(|p| {
        let Ok(mut p) = p.try_borrow_mut() else { return false };
        let Some(s) = p.as_mut() else { return false };
        if s.fade_step.is_none() {
            set_peek(s, None);
            s.fade_step = Some(0);
            let _ = (|| -> windows::core::Result<()> {
                let c = s.card_visual.Compositor()?;
                let a = c.CreateScalarKeyFrameAnimation()?;
                a.InsertKeyFrame(1.0, 0.0)?;
                a.SetDuration(crate::gfx::ts(110.0))?;
                s.card_visual.StartAnimation(windows::core::h!("Opacity"), &a)
            })();
            unsafe {
                SetTimer(Some(s.hwnd), TIMER_FADE_OUT, 16, None);
            }
        }
        true
    });
    if !fading {
        clear(false);
    }
}

/// Whether the preview is fading out (it no longer counts as shown).
fn fading() -> bool {
    PREVIEW.with(|p| p.try_borrow().map(|p| p.as_ref().is_some_and(|s| s.fade_step.is_some())).unwrap_or(false))
}

/// The preview window, created on first use.
fn host(g: &Gfx) -> Option<(HWND, ContainerVisual)> {
    if let Some(v) = HOST.with(|h| h.borrow().as_ref().map(|h| (h.hwnd, h.root.clone()))) {
        return Some(v);
    }
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("WinDockPreview"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("WinDockPreview"),
            w!("win-dock preview"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            crate::log!("preview: could not create the window");
            return None;
        };
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, &on as *const _ as _, 4);
        let corner = DWMWCP_DONOTROUND.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);
        // The card stays while it peeks at a window (and the dock does too).
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_EXCLUDED_FROM_PEEK, &on as *const _ as _, 4);
        match g.target_below(hwnd) {
            Ok((target, root)) => {
                HOST.with(|h| *h.borrow_mut() = Some(Host { hwnd, _target: target, root: root.clone() }));
                Some((hwnd, root))
            }
            Err(e) => {
                crate::log!("preview: no compositor target: {e}");
                let _ = DestroyWindow(hwnd);
                None
            }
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
    if !fading() && PREVIEW.with(|p| p.borrow().as_ref().map(|s| s.signature == signature).unwrap_or(false)) {
        return;
    }
    // Rebuild in place: the window stays up while switching from one app to the next.
    // A fresh preview fades and rises in; going from one app's preview to the next is instant.
    let fresh = !is_visible();
    clear(true);
    let Some((hwnd, root)) = host(g) else { return };
    let s = scale;
    let px = |v: f32| (v * s).round();
    // Every image has the same height and the same padding round it; its width follows
    // the window's shape (from square to 2:1; beyond that the image is cropped: wide
    // windows keep their middle, tall ones their top). The title sits centred below.
    let img_h = px(124.0);
    let ipad = px(6.0);
    let title_h = px(28.0);
    let gap = px(4.0);
    let pad = px(6.0);
    let margin = px(28.0);
    let plans: Vec<Plan> = wins.iter().map(|w| plan(hwnd, w.hwnd, img_h)).collect();
    let tile_h = ipad + img_h + title_h;
    let tile_w = |p: &Plan| p.img_w + ipad * 2.0;
    let rows: Vec<Vec<usize>> = (0..wins.len()).collect::<Vec<_>>().chunks(5).map(|c| c.to_vec()).collect();
    let row_w = |r: &[usize]| r.iter().map(|&i| tile_w(&plans[i])).sum::<f32>() + gap * (r.len() as f32 - 1.0);
    let inner_w = rows.iter().map(|r| row_w(r)).fold(0.0f32, f32::max);
    let card_w = pad * 2.0 + inner_w;
    let card_h = pad * 2.0 + rows.len() as f32 * tile_h + (rows.len() as f32 - 1.0) * gap;
    let cx = (anchor.x as f32 - card_w / 2.0).clamp(mon.left as f32 + px(8.0), mon.right as f32 - card_w - px(8.0)).round();
    let cy = (anchor.y as f32 - px(6.0) - card_h).round();

    let built = (|| -> windows::core::Result<(Vec<Tile>, SpriteVisual, SpriteVisual, ContainerVisual)> {
        let c = g.c.clone();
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
        border.SetStrokeBrush(&g.edge_brush(crate::gfx::EDGE_TOP, crate::gfx::EDGE_BOTTOM, card_h)?)?;
        border.SetStrokeThickness(1.0)?;
        tint.Shapes()?.Append(&border)?;
        card.Children()?.InsertAtTop(&tint)?;
        let highlight = popup::highlight(g, &card, s)?;
        root.Children()?.InsertAtTop(&card)?;

        let mut tiles = Vec::new();
        let close_sz = px(22.0);
        for (r, row) in rows.iter().enumerate() {
            let mut tl = pad + ((inner_w - row_w(row)) / 2.0).round();
            let tt = pad + r as f32 * (tile_h + gap);
            for &i in row {
                let (win, p) = (&wins[i], &plans[i]);
                let tw = tile_w(p);
                let (ix, iy) = (tl + ipad, tt + ipad);
                // Title, centred under the image (clear of the × on the right).
                let title = if win.title.is_empty() { app_name.to_string() } else { win.title.clone() };
                let title_y = iy + img_h;
                if let Some(l) = g.layout(&title, 12.0 * s, false, 0, (tw - close_sz * 2.0 - px(4.0)).max(px(24.0))) {
                    if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.92))) {
                        let _ = popup::sprite(g, &card, &surf, tl + (tw - surf.w) / 2.0, title_y + (title_h - surf.h) / 2.0);
                    }
                }
                match p.thumb.filter(|_| p.live) {
                    Some(t) => {
                        // DWM draws the live image itself, over the card.
                        let (l, t0) = (margin + ix, margin + iy);
                        let dest = RECT { left: l as i32, top: t0 as i32, right: (l + p.img_w) as i32, bottom: (t0 + img_h) as i32 };
                        let props = DWM_THUMBNAIL_PROPERTIES {
                            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
                            rcDestination: dest,
                            rcSource: p.source,
                            opacity: if fresh { 0 } else { 255 },
                            fVisible: BOOL(1),
                            fSourceClientAreaOnly: BOOL(0),
                        };
                        unsafe {
                            let _ = DwmUpdateThumbnailProperties(t, &props);
                        }
                    }
                    None => {
                        // No live image (minimized without a cached frame, another desktop...):
                        // a faint panel of the same size, saying why.
                        let _ = popup::solid(g, &card, Rgba(1.0, 1.0, 1.0, 0.05), ix, iy, p.img_w, img_h, px(4.0));
                        let note = if win.elsewhere {
                            "On another desktop"
                        } else if win.minimized {
                            "Minimized"
                        } else {
                            "No preview"
                        };
                        if let Some(l) = g.layout(note, 12.0 * s, false, 0, p.img_w) {
                            if let Some(surf) = g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, 0.45))) {
                                let _ = popup::sprite(g, &card, &surf, ix + (p.img_w - surf.w) / 2.0, iy + (img_h - surf.h) / 2.0);
                            }
                        }
                    }
                }
                let close = (tl + tw - close_sz - px(3.0), title_y + (title_h - close_sz) / 2.0, tl + tw - px(3.0), title_y + (title_h + close_sz) / 2.0);
                tiles.push(Tile { hwnd: win.hwnd, thumb: p.thumb, rect: (tl, tt, tl + tw, tt + tile_h), close });
                tl += tw + gap;
            }
        }
        let close_glyph = match g.text("\u{E711}", 10.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.9)) {
            Some(surf) => popup::sprite(g, &card, &surf, 0.0, 0.0)?,
            None => c.CreateSpriteVisual()?,
        };
        close_glyph.SetOpacity(0.0)?;
        if fresh {
            card.SetOpacity(0.0)?;
            card.SetOffset(Vector3 { X: margin, Y: margin + px(6.0), Z: 0.0 })?;
            let fade = c.CreateScalarKeyFrameAnimation()?;
            fade.InsertKeyFrameWithEasingFunction(1.0, 1.0, &g.ease)?;
            fade.SetDuration(crate::gfx::ts(110.0))?;
            card.StartAnimation(windows::core::h!("Opacity"), &fade)?;
            let rise = c.CreateVector3KeyFrameAnimation()?;
            rise.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: margin, Y: margin, Z: 0.0 }, &g.ease)?;
            rise.SetDuration(crate::gfx::ts(160.0))?;
            card.StartAnimation(windows::core::h!("Offset"), &rise)?;
        }
        Ok((tiles, highlight, close_glyph, card))
    })();

    let (tiles, highlight, close_glyph, card_visual) = match built {
        Ok(v) => v,
        Err(e) => {
            crate::log!("preview: build failed: {e}");
            clear(false);
            return;
        }
    };
    crate::log!(
        "preview: {} window(s) of {app_id}, {} live thumbnail(s)",
        tiles.len(),
        tiles.iter().filter(|t| t.thumb.is_some()).count()
    );
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            (cx - margin) as i32,
            (cy - margin) as i32,
            (card_w + margin * 2.0) as i32,
            (card_h + margin * 2.0) as i32,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if fresh {
            SetTimer(Some(hwnd), TIMER_FADE_IN, 16, None);
        }
    }
    PREVIEW.with(|p| {
        *p.borrow_mut() = Some(State {
            hwnd,
            notify,
            app_id: app_id.to_string(),
            signature,
            tiles,
            hover: None,
            hover_close: false,
            highlight,
            close_glyph,
            tracking: false,
            card: (margin, margin, margin + card_w, margin + card_h),
            peek: None,
            card_visual,
            fade_step: None,
            fade_in_step: fresh.then_some(0),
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
    if hit != s.hover {
        // Peek: after a short rest on a tile, then straight from tile to tile; off the
        // tiles, the desktop comes back.
        unsafe {
            let _ = KillTimer(Some(s.hwnd), TIMER_PEEK);
        }
        match hit {
            Some(i) if s.peek.is_some() => {
                let h = s.tiles[i].hwnd;
                set_peek(s, Some(h));
            }
            Some(_) => unsafe {
                SetTimer(Some(s.hwnd), TIMER_PEEK, PEEK_DELAY_MS, None);
            },
            None => set_peek(s, None),
        }
    }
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
    /// The fade-out is over.
    Gone,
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
            WM_TIMER if wp.0 == TIMER_FADE_IN => {
                let step = s.fade_in_step.map(|n| n + 1).unwrap_or(FADE_IN_STEPS).min(FADE_IN_STEPS);
                let opacity = (255 * step / FADE_IN_STEPS) as u8;
                for t in &s.tiles {
                    if let Some(th) = t.thumb {
                        let props = DWM_THUMBNAIL_PROPERTIES { dwFlags: DWM_TNP_OPACITY, opacity, ..Default::default() };
                        unsafe {
                            let _ = DwmUpdateThumbnailProperties(th, &props);
                        }
                    }
                }
                if step >= FADE_IN_STEPS {
                    s.fade_in_step = None;
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_FADE_IN);
                    }
                } else {
                    s.fade_in_step = Some(step);
                }
                true
            }
            WM_TIMER if wp.0 == TIMER_FADE_OUT => {
                let step = s.fade_step.map(|n| n + 1).unwrap_or(FADE_STEPS);
                s.fade_step = Some(step);
                let opacity = (255 * FADE_STEPS.saturating_sub(step) / FADE_STEPS) as u8;
                for t in &s.tiles {
                    if let Some(th) = t.thumb {
                        let props = DWM_THUMBNAIL_PROPERTIES { dwFlags: DWM_TNP_OPACITY, opacity, ..Default::default() };
                        unsafe {
                            let _ = DwmUpdateThumbnailProperties(th, &props);
                        }
                    }
                }
                if step >= FADE_STEPS {
                    after = After::Gone;
                }
                true
            }
            WM_TIMER if wp.0 == TIMER_PEEK => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_PEEK);
                }
                if let Some(i) = s.hover {
                    let h = s.tiles[i].hwnd;
                    set_peek(s, Some(h));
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
        After::Gone => clear(false),
        After::Close(h) => {
            PREVIEW.with(|p| {
                if let Some(s) = p.borrow_mut().as_mut() {
                    set_peek(s, None);
                }
            });
            crate::winlist::close(h);
        }
        After::None => {}
    }
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if msg == WM_NCHITTEST {
        // The shadow margin lets the mouse through to the dock underneath (same thread,
        // which is all HTTRANSPARENT reaches): the card's margin overlaps the dock's top.
        let on_card = PREVIEW.with(|p| {
            let Ok(p) = p.try_borrow() else { return true };
            let Some(s) = p.as_ref() else { return false };
            let mut r = RECT::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut r);
            }
            let (x, y) = ((get_x_lparam(lp.0) - r.left) as f32, (get_y_lparam(lp.0) - r.top) as f32);
            x >= s.card.0 && x < s.card.2 && y >= s.card.1 && y < s.card.3
        });
        return LRESULT(if on_card { HTCLIENT as isize } else { HTTRANSPARENT as isize });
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
