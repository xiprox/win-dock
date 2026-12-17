//! Start: the dock's own app launcher, in place of Windows' Start menu. Clicking Start (or
//! tapping the Windows key) turns the dock into a search bar (dock.rs draws the field, an All
//! apps button and the power button) and opens this box above it.
//!
//! The box shows your Start pins (a list of its own, apart from the dock's), or a short
//! invitation to pin some while there are none. Typing replaces them with the matching apps,
//! best first, and Enter opens the top one; search.rs learns from each pick, so "ch" + Enter
//! opens Chrome once you've opened it that way. The All apps button lists every app instead,
//! for clicking around. The box is only as tall as what it shows, and grows or shrinks
//! upwards from the bar as that changes.
//!
//! The box is the active window while it's open, so it gets the keyboard (with Ctrl+A, C, X
//! and V on the search text). It closes when another window takes over, on Esc with nothing
//! typed, or on a second press of Start.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{CompositionLinearGradientBrush, CompositionRoundedRectangleGeometry, ContainerVisual, SpriteVisual};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{ClientToScreen, CreateRectRgn, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, h, w};
use windows_numerics::{Vector2, Vector3};

use crate::apps::AppEntry;
use crate::gfx::{Gfx, Rgba, Surface, ts};
use crate::menu::MenuItem;
use crate::popup::{self, Card};
use crate::search::{self, Learned};
use crate::util::{get_x_lparam, get_y_lparam, wide};

/// The search text changed: the dock redraws its search field.
pub const WM_APP_START_QUERY: u32 = WM_APP + 7;
/// apps::refresh finished reading the app list.
pub const WM_APP_APPS: u32 = WM_APP + 8;
/// The Windows key was tapped on its own (dock.rs's keyboard hook).
pub const WM_APP_START_KEY: u32 = WM_APP + 9;

/// The bar's width while it's a search bar, and the box's (logical pixels).
pub const WIDTH: f32 = 640.0;
const PAD: f32 = 12.0;
/// The title row ("Pinned", "All apps") and the row at the bottom (All apps, Back).
const HEADER_H: f32 = 32.0;
const FOOTER_H: f32 = 44.0;
const COLS: usize = 6;
const PIN_ROWS_MAX: usize = 4;
const CELL_H: f32 = 88.0;
const ROW_H: f32 = 40.0;
/// Icon sizes: in list rows, and in the pins' grid.
const ROW_ICON: f32 = 26.0;
const PIN_ICON: f32 = 36.0;
/// List rows shown at most (results, All apps); more scroll.
const ROWS_MAX: usize = 10;
const RESULTS_MAX: usize = 60;
/// The empty state's height: an icon, two lines, the All apps button.
const EMPTY_H: f32 = 228.0;
/// How long the box takes to grow or shrink to new content.
const RESIZE_MS: f32 = 170.0;

/// Takes the keyboard back from explorer just after a Windows-key opening.
const TIMER_REFOCUS: usize = 0x57A1;
/// Shrinks the window's region once the box has finished shrinking.
const TIMER_REGION: usize = 0x57A2;
/// How long after opening a loss of the keyboard to the taskbar counts as explorer's doing.
const REFOCUS_GRACE_MS: u128 = 700;

/// What the box shows with nothing typed.
#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Pins,
    AllApps,
}

/// Something in the box that can be picked: a Start pin, a row of the list shown (the
/// matches, or every app), or the empty state's All apps button.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Spot {
    Pin(usize),
    Row(usize),
    AllApps,
}

/// The parts of the card that follow its height.
struct Frame {
    /// The card's outline (backdrop, tint, edge and shadow follow it).
    geom: CompositionRoundedRectangleGeometry,
    edge: CompositionLinearGradientBrush,
    /// Holds the content, at the card's top-left; clipped to the card.
    content: ContainerVisual,
    clip: CompositionRoundedRectangleGeometry,
}

struct State {
    card: Card,
    frame: Frame,
    g: Gfx,
    s: f32,
    mon: RECT,
    notify: HWND,
    w: f32,
    /// The tallest the box gets (the window's size), and its height now.
    max_h: f32,
    cur_h: f32,
    margin: f32,
    apps: Vec<AppEntry>,
    /// Start pins: AppsFolder ids, in order.
    pins: Vec<String>,
    /// What the dock has pinned (launch strings and targets), lowercased.
    docked: Vec<String>,
    query: String,
    /// Ctrl+A: the whole query is selected (typing replaces it).
    selected: bool,
    view: View,
    /// The matches for `query`: indices into `apps`, best first.
    results: Vec<usize>,
    /// The keyboard's pick (Enter opens it); the first match while searching.
    sel: Option<Spot>,
    /// What the mouse is on, and where it is (window coordinates: the card moves as it
    /// resizes, the window doesn't). The highlight shows this, else `sel`; typing hides it
    /// until the mouse moves again.
    hover: Option<Spot>,
    mouse: Option<(f32, f32)>,
    mouse_quiet: bool,
    tracking: bool,
    /// The first list row shown.
    scroll: usize,
    layer: Option<ContainerVisual>,
    highlight: SpriteVisual,
    /// Where each pickable thing was drawn, in card coordinates.
    spots: Vec<(Spot, (f32, f32, f32, f32))>,
    /// Opened once the box is gone: the target, and whether elevated.
    launch: Option<(String, bool)>,
    /// "Pin to dock" picks, for the dock to add when the box closes.
    dock_pins: Vec<String>,
    /// A menu over the box has the activation: losing it doesn't close the box.
    menu_open: bool,
    /// Opened by the Windows key, and when: explorer may take the keyboard right after (it
    /// handles the key too), which mustn't close Start.
    by_key: bool,
    opened: std::time::Instant,
    done: bool,
}

thread_local! {
    static START: RefCell<Option<State>> = const { RefCell::new(None) };
    /// Loaded once and kept: a correction ("not that one") spans two openings of Start.
    static LEARNED: RefCell<Option<Learned>> = const { RefCell::new(None) };
    static REGISTERED: Cell<bool> = const { Cell::new(false) };
    /// Drawn icons and text, kept between openings: drawing them is most of what opening
    /// costs.
    static ICONS: RefCell<HashMap<(String, u32), Option<Surface>>> = RefCell::new(HashMap::new());
    static TEXTS: RefCell<HashMap<(String, u32, u32, u32), Option<Surface>>> = RefCell::new(HashMap::new());
    /// The graphics device (Gfx::generation) they were drawn with.
    static DRAWN_WITH: Cell<u32> = const { Cell::new(0) };
}

/// Drops the kept icons and text if the graphics device was replaced since: they're blank.
fn drop_stale(g: &Gfx) {
    if DRAWN_WITH.replace(g.generation()) != g.generation() {
        ICONS.with(|c| c.borrow_mut().clear());
        TEXTS.with(|c| c.borrow_mut().clear());
    }
}

/// Icons read on the icon thread: pixels per (app id, size).
type Pixels = Option<(Vec<u8>, u32, u32)>;
static PIXELS: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, u32), Pixels>>> = std::sync::LazyLock::new(Default::default);
static PREFETCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads every app's icon (and the pins', at their size) on a thread of its own, after the
/// app list is read: the shell takes a few milliseconds per icon, which made scrolling All
/// apps stutter when each new row read its icon on the spot.
pub fn prefetch_icons(scale: f32) {
    use std::sync::atomic::Ordering;
    if PREFETCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let (row, pin) = ((ROW_ICON * scale).round(), (PIN_ICON * scale).round());
    let mut jobs: Vec<(String, f32)> = load_pins().into_iter().map(|id| (id, pin)).collect();
    jobs.extend(crate::apps::list().into_iter().map(|a| (a.id, row)));
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        if let Some(wic) = crate::gfx::wic_factory() {
            let started = std::time::Instant::now();
            let mut read = 0;
            for (id, px) in jobs {
                let key = (id, px as u32);
                if PIXELS.lock().map(|m| m.contains_key(&key)).unwrap_or(true) {
                    continue;
                }
                let got = crate::gfx::shell_icon_pixels(&wic, &format!("shell:AppsFolder\\{}", key.0), px);
                if let Ok(mut m) = PIXELS.lock() {
                    m.insert(key, got);
                }
                read += 1;
            }
            crate::log!("start: read {read} icons ahead in {} ms", started.elapsed().as_millis());
        }
        PREFETCHING.store(false, Ordering::SeqCst);
    });
}

fn pins_file() -> PathBuf {
    crate::util::state_dir().join("start-pins.txt")
}

fn learned_file() -> PathBuf {
    crate::util::state_dir().join("launcher.tsv")
}

fn load_pins() -> Vec<String> {
    std::fs::read_to_string(pins_file())
        .map(|t| t.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect())
        .unwrap_or_default()
}

fn save_pins(pins: &[String]) {
    let mut out = String::from("# win-dock Start pins, in order: AppsFolder ids\n");
    for p in pins {
        out.push_str(p);
        out.push('\n');
    }
    let _ = std::fs::write(pins_file(), out);
}

fn with_learned<R>(f: impl FnOnce(&mut Learned) -> R) -> R {
    LEARNED.with(|l| {
        let mut l = l.borrow_mut();
        f(l.get_or_insert_with(|| Learned::load(&learned_file())))
    })
}

pub fn is_open() -> bool {
    START.with(|c| c.try_borrow().map(|c| c.is_some()).unwrap_or(true))
}

pub fn close() {
    START.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            if let Some(s) = c.as_mut() {
                s.done = true;
            }
        }
    });
}

/// What's typed, and whether it's all selected (empty while closed).
pub fn field() -> (String, bool) {
    START.with(|c| c.try_borrow().ok().and_then(|c| c.as_ref().map(|s| (s.query.clone(), s.selected)))).unwrap_or_default()
}

/// The app list was read again.
pub fn apps_changed() {
    START.with(|c| {
        let Ok(mut c) = c.try_borrow_mut() else { return };
        let Some(s) = c.as_mut() else { return };
        let fresh = crate::apps::list();
        if fresh != s.apps {
            s.apps = fresh;
            refilter(s);
            draw(s);
        }
    });
}

/// Runs `f` (a menu over Start, say) without the loss of activation closing Start, and gives
/// the box the keyboard back afterwards.
pub fn hold<R>(f: impl FnOnce() -> R) -> R {
    let hwnd = START.with(|c| {
        let mut c = c.try_borrow_mut().ok()?;
        let s = c.as_mut()?;
        s.menu_open = true;
        Some(s.card.hwnd)
    });
    let r = f();
    if let Some(h) = hwnd {
        take_back(h);
    }
    r
}

/// After a menu: the box is active again, unless the menu closed because another app was
/// clicked, which closes Start too.
fn take_back(hwnd: HWND) {
    let fg = unsafe { GetForegroundWindow() };
    let ours = fg.is_invalid() || crate::util::window_pid(fg) == unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    if ours {
        unsafe {
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }
    START.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            if let Some(s) = c.as_mut() {
                s.menu_open = false;
                if !ours {
                    s.done = true;
                }
            }
        }
    });
}

// ---- The card ------------------------------------------------------------------------------

/// The window and its card: as wide as the bar and as tall as the box can get, with the card
/// at the bottom, `h0` tall to start with. Opens like the other pop-ups (fades in, rises a
/// few pixels), taking the keyboard unless `--poke` asked for a passive one.
#[allow(clippy::too_many_arguments)]
fn open_card(g: &mut Gfx, w: f32, max_h: f32, h0: f32, anchor: POINT, s: f32, mon: RECT) -> Option<(Card, Frame, f32)> {
    let px = |v: f32| (v * s).round();
    let margin = px(28.0);
    let x = (anchor.x as f32 - w / 2.0).clamp(mon.left as f32 + px(8.0), mon.right as f32 - w - px(8.0)).round();
    let y = (anchor.y as f32 - max_h).round();
    let passive = popup::PASSIVE.with(|p| p.replace(false));
    let hwnd = unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        if !REGISTERED.replace(true) {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("WinDockStart"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        let mut ex = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if passive {
            ex |= WS_EX_NOACTIVATE;
        }
        let hwnd = CreateWindowExW(
            ex,
            w!("WinDockStart"),
            w!("win-dock Start"),
            WS_POPUP,
            (x - margin) as i32,
            (y - margin) as i32,
            (w + margin * 2.0) as i32,
            (max_h + margin * 2.0) as i32,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, &on as *const _ as _, 4);
        let corner = DWMWCP_DONOTROUND.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);
        hwnd
    };
    let built = (|| -> Result<(DesktopWindowTarget, ContainerVisual, Frame)> {
        let c = g.c.clone();
        let (target, top) = g.target(hwnd)?;
        let radius = px(8.0);
        let card = c.CreateContainerVisual()?;
        let geom = c.CreateRoundedRectangleGeometry()?;
        geom.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
        geom.SetOffset(Vector2 { X: 0.0, Y: max_h - h0 })?;
        geom.SetSize(Vector2 { X: w, Y: h0 })?;
        // The shadow, on a plain sprite that follows the outline.
        let shadow = c.CreateDropShadow()?;
        shadow.SetBlurRadius(26.0 * s)?;
        shadow.SetOpacity(0.5)?;
        shadow.SetOffset(Vector3 { X: 0.0, Y: 8.0 * s, Z: 0.0 })?;
        let host = c.CreateSpriteVisual()?;
        host.SetShadow(&shadow)?;
        let follow_off = c.CreateExpressionAnimationWithExpression(h!("Vector3(g.Offset.X, g.Offset.Y, 0)"))?;
        follow_off.SetReferenceParameter(h!("g"), &geom)?;
        host.StartAnimation(h!("Offset"), &follow_off)?;
        let follow_size = c.CreateExpressionAnimationWithExpression(h!("g.Size"))?;
        follow_size.SetReferenceParameter(h!("g"), &geom)?;
        host.StartAnimation(h!("Size"), &follow_size)?;
        card.Children()?.InsertAtTop(&host)?;
        let backdrop = c.CreateSpriteVisual()?;
        backdrop.SetSize(Vector2 { X: w, Y: max_h })?;
        backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
        backdrop.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
        card.Children()?.InsertAtTop(&backdrop)?;
        let tint = c.CreateShapeVisual()?;
        tint.SetSize(Vector2 { X: w, Y: max_h })?;
        let fill = c.CreateSpriteShapeWithGeometry(&geom)?;
        fill.SetFillBrush(&c.CreateColorBrushWithColor(Rgba(0.12, 0.12, 0.14, 0.82).ui())?)?;
        tint.Shapes()?.Append(&fill)?;
        // The hairline edge, half a pixel inside the outline.
        let bgeom = c.CreateRoundedRectangleGeometry()?;
        bgeom.SetCornerRadius(Vector2 { X: radius - 0.5, Y: radius - 0.5 })?;
        let edge_off = c.CreateExpressionAnimationWithExpression(h!("Vector2(g.Offset.X + 0.5, g.Offset.Y + 0.5)"))?;
        edge_off.SetReferenceParameter(h!("g"), &geom)?;
        bgeom.StartAnimation(h!("Offset"), &edge_off)?;
        let edge_size = c.CreateExpressionAnimationWithExpression(h!("Vector2(g.Size.X - 1, g.Size.Y - 1)"))?;
        edge_size.SetReferenceParameter(h!("g"), &geom)?;
        bgeom.StartAnimation(h!("Size"), &edge_size)?;
        let border = c.CreateSpriteShapeWithGeometry(&bgeom)?;
        let edge = g.edge_brush(crate::gfx::EDGE_TOP, crate::gfx::EDGE_BOTTOM, max_h)?;
        edge.SetStartPoint(Vector2 { X: 0.0, Y: max_h - h0 })?;
        edge.SetEndPoint(Vector2 { X: 0.0, Y: max_h })?;
        border.SetStrokeBrush(&edge)?;
        border.SetStrokeThickness(1.0)?;
        tint.Shapes()?.Append(&border)?;
        card.Children()?.InsertAtTop(&tint)?;
        // The content, at the card's top-left, cut off at its edges while it resizes.
        let content = c.CreateContainerVisual()?;
        content.SetOffset(Vector3 { X: 0.0, Y: max_h - h0, Z: 0.0 })?;
        let clip = c.CreateRoundedRectangleGeometry()?;
        clip.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
        clip.SetSize(Vector2 { X: w, Y: h0 })?;
        content.SetClip(&c.CreateGeometricClipWithGeometry(&clip)?)?;
        card.Children()?.InsertAtTop(&content)?;
        top.Children()?.InsertAtTop(&card)?;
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
        Ok((target, card, Frame { geom, edge, content, clip }))
    })();
    let (target, root, frame) = match built {
        Ok(v) => v,
        Err(e) => {
            crate::log!("start: build failed: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return None;
        }
    };
    set_region(hwnd, w, max_h, h0, margin);
    unsafe {
        if passive {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetTimer(Some(hwnd), popup::PASSIVE_TIMER, 3500, None);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }
    // `rect` is where the card rests (popup::dismiss sinks it from there).
    let card = Card { hwnd, _target: target, root, content: frame.content.clone(), rect: (margin, margin, margin + w, margin + max_h), passive };
    Some((card, frame, margin))
}

/// The window takes the mouse only over the card (and the shadow round it): above a short
/// box, clicks reach whatever is there.
fn set_region(hwnd: HWND, w: f32, max_h: f32, h: f32, margin: f32) {
    unsafe {
        let rgn = CreateRectRgn(0, (max_h - h) as i32, (w + margin * 2.0) as i32, (max_h + margin * 2.0) as i32);
        let _ = SetWindowRgn(hwnd, Some(rgn), true);
    }
}

/// Grows or shrinks the card to fit its content, keeping its bottom where it is.
fn fit_height(s: &mut State) {
    let h = target_h(s).min(s.max_h);
    if (h - s.cur_h).abs() < 0.5 {
        return;
    }
    let grow = h > s.cur_h;
    s.cur_h = h;
    let top = s.max_h - h;
    let _ = (|| -> Result<()> {
        let c = s.g.c.clone();
        let v2 = |to: Vector2| -> Result<windows::UI::Composition::Vector2KeyFrameAnimation> {
            let a = c.CreateVector2KeyFrameAnimation()?;
            a.InsertKeyFrameWithEasingFunction(1.0, to, &s.g.ease)?;
            a.SetDuration(ts(RESIZE_MS))?;
            Ok(a)
        };
        s.frame.geom.StartAnimation(h!("Offset"), &v2(Vector2 { X: 0.0, Y: top })?)?;
        s.frame.geom.StartAnimation(h!("Size"), &v2(Vector2 { X: s.w, Y: h })?)?;
        s.frame.clip.StartAnimation(h!("Size"), &v2(Vector2 { X: s.w, Y: h })?)?;
        let a = c.CreateVector3KeyFrameAnimation()?;
        a.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 0.0, Y: top, Z: 0.0 }, &s.g.ease)?;
        a.SetDuration(ts(RESIZE_MS))?;
        s.frame.content.StartAnimation(h!("Offset"), &a)?;
        s.frame.edge.SetStartPoint(Vector2 { X: 0.0, Y: top })?;
        Ok(())
    })();
    if grow {
        set_region(s.card.hwnd, s.w, s.max_h, h, s.margin);
    } else {
        unsafe {
            SetTimer(Some(s.card.hwnd), TIMER_REGION, RESIZE_MS as u32 + 20, None);
        }
    }
}

/// The box's height for `pins` Start pins (with nothing typed): the empty state, or the
/// title, the grid and the All apps row.
fn pins_h(pins: usize, s: f32) -> f32 {
    let px = |v: f32| (v * s).round();
    if pins == 0 { px(EMPTY_H) } else { px(PAD) + px(HEADER_H) + pins.div_ceil(COLS).min(PIN_ROWS_MAX) as f32 * px(CELL_H) + px(FOOTER_H) }
}

/// Every app: the title, up to ROWS_MAX rows, and the Back row.
fn all_apps_h(apps: usize, s: f32) -> f32 {
    let px = |v: f32| (v * s).round();
    px(PAD) + px(HEADER_H) + apps.clamp(1, ROWS_MAX) as f32 * px(ROW_H) + px(FOOTER_H)
}

/// The height the box wants for what it shows.
fn target_h(s: &State) -> f32 {
    if s.typed() {
        // One row for "No apps match" when nothing does.
        s.px(PAD) * 2.0 + s.results.len().clamp(1, ROWS_MAX) as f32 * s.px(ROW_H)
    } else if s.view == View::AllApps {
        all_apps_h(s.apps.len(), s.s)
    } else {
        pins_h(s.pins.len(), s.s)
    }
}

/// Opens Start above `bar` (the dock's bar, in screen coordinates) and runs it until it
/// closes. `docked` lists the dock's pins (launch strings and targets), so "Pin to dock" is
/// offered only for apps not there yet. Returns the "Pin to dock" picks, as pins.txt entries.
pub fn show(g: &mut Gfx, bar: RECT, scale: f32, mon: RECT, notify: HWND, docked: Vec<String>, by_key: bool) -> Vec<String> {
    if is_open() {
        return Vec::new();
    }
    let s = scale;
    let px = |v: f32| (v * s).round();
    let w = (bar.right - bar.left) as f32;
    let max_h = all_apps_h(ROWS_MAX, s).max(pins_h(COLS * PIN_ROWS_MAX, s)).max(px(PAD) * 2.0 + px(ROW_H) * ROWS_MAX as f32);
    let anchor = POINT { x: (bar.left + bar.right) / 2, y: bar.top - px(8.0) as i32 };
    let started = std::time::Instant::now();
    // Picks up apps installed since the last look; the list read earlier shows meanwhile.
    crate::apps::refresh(notify, WM_APP_APPS);
    let pins = load_pins();
    // Opens at the height of what it shows first.
    let h0 = pins_h(pins.len(), s);
    let Some((card, frame, margin)) = open_card(g, w, max_h, h0, anchor, s, mon) else { return Vec::new() };
    let Ok(highlight) = popup::highlight(g, &frame.content, s) else {
        unsafe {
            let _ = DestroyWindow(card.hwnd);
        }
        return Vec::new();
    };
    let mut state = State {
        card,
        frame,
        g: g.clone(),
        s,
        mon,
        notify,
        w,
        max_h,
        cur_h: h0,
        margin,
        apps: crate::apps::list(),
        pins,
        docked: docked.into_iter().map(|d| d.to_lowercase()).collect(),
        query: String::new(),
        selected: false,
        view: View::Pins,
        results: Vec::new(),
        sel: None,
        hover: None,
        mouse: None,
        mouse_quiet: false,
        tracking: false,
        scroll: 0,
        layer: None,
        highlight,
        spots: Vec::new(),
        launch: None,
        dock_pins: Vec::new(),
        menu_open: false,
        by_key,
        opened: std::time::Instant::now(),
        done: false,
    };
    refilter(&mut state);
    draw(&mut state);
    START.with(|c| *c.borrow_mut() = Some(state));
    crate::log!("start: open{} in {} ms", if by_key { " (Windows key)" } else { "" }, started.elapsed().as_millis());
    popup::modal_loop(|| START.with(|c| c.try_borrow().map(|c| c.as_ref().map(|s| s.done).unwrap_or(true)).unwrap_or(false)));
    let Some(state) = START.with(|c| c.borrow_mut().take()) else { return Vec::new() };
    let State { card, launch, dock_pins, .. } = state;
    popup::dismiss(card);
    if let Some((target, elevated)) = launch {
        let t = wide(&target);
        crate::log!("start: launching {target}{}", if elevated { " (elevated)" } else { "" });
        unsafe {
            ShellExecuteW(None, if elevated { w!("runas") } else { w!("open") }, PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
        }
    }
    dock_pins
}

impl State {
    fn px(&self, v: f32) -> f32 {
        (v * self.s).round()
    }

    fn typed(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// One line of text, cut short with an ellipsis past `max_w`.
    fn text(&mut self, t: &str, size: f32, bold: bool, max_w: f32, alpha: f32) -> Option<Surface> {
        self.text_in(t, size, bold, 0, max_w, alpha)
    }

    fn text_in(&mut self, t: &str, size: f32, bold: bool, font: u8, max_w: f32, alpha: f32) -> Option<Surface> {
        let key = (t.to_string(), (size * self.s * 10.0) as u32 + if bold { 100_000 } else { 0 } + font as u32 * 1_000_000, max_w as u32, (alpha * 100.0) as u32);
        drop_stale(&self.g);
        if let Some(v) = TEXTS.with(|c| c.borrow().get(&key).cloned()) {
            return v;
        }
        let l = self.g.layout(t, size * self.s, bold, font, max_w.max(1.0));
        let surf = l.and_then(|l| self.g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, alpha))));
        TEXTS.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() > 1500 {
                c.clear();
            }
            c.insert(key, surf.clone());
        });
        surf
    }

    fn icon(&mut self, id: &str, px: f32) -> Option<Surface> {
        let key = (id.to_string(), px as u32);
        drop_stale(&self.g);
        if let Some(v) = ICONS.with(|c| c.borrow().get(&key).cloned()) {
            return v;
        }
        // Read ahead on the icon thread, most likely (prefetch_icons); else now.
        let read = PIXELS.lock().ok().and_then(|m| m.get(&key).cloned());
        let surf = match read {
            Some(Some((pixels, w, h))) => self.g.icon_from_pixels(&pixels, w, h, px),
            Some(None) => None,
            None => self.g.shell_icon(&format!("shell:AppsFolder\\{id}"), px),
        };
        ICONS.with(|c| {
            c.borrow_mut().insert(key, surf.clone());
        });
        surf
    }

    /// The list shown (matches or every app), if it's a list.
    fn list_len(&self) -> usize {
        if self.typed() {
            self.results.len()
        } else if self.view == View::AllApps {
            self.apps.len()
        } else {
            0
        }
    }

    fn list_entry(&self, i: usize) -> Option<&AppEntry> {
        if self.typed() {
            self.results.get(i).and_then(|&j| self.apps.get(j))
        } else if self.view == View::AllApps {
            self.apps.get(i)
        } else {
            None
        }
    }

    fn pins_shown(&self) -> usize {
        if self.typed() || self.view == View::AllApps { 0 } else { self.pins.len().min(COLS * PIN_ROWS_MAX) }
    }

    fn name_of(&self, id: &str) -> String {
        self.apps
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| id.rsplit(['\\', '!']).next().unwrap_or(id).trim_end_matches(".exe").to_string())
    }

    fn spot_id(&self, spot: Spot) -> Option<String> {
        match spot {
            Spot::Pin(i) => self.pins.get(i).cloned(),
            Spot::Row(i) => self.list_entry(i).map(|a| a.id.clone()),
            Spot::AllApps => None,
        }
    }

    fn is_docked(&self, id: &str) -> bool {
        let id = id.to_lowercase();
        let launch = format!("shell:appsfolder\\{id}");
        self.docked.iter().any(|d| *d == id || *d == launch)
    }

    /// The height the box is growing or shrinking to.
    fn cur_target_h(&self) -> f32 {
        target_h(self).min(self.max_h)
    }

    fn max_scroll(&self) -> usize {
        self.list_len().saturating_sub(ROWS_MAX)
    }

    /// Mouse position (window coordinates) in card coordinates.
    fn to_card(&self, x: f32, y: f32) -> (f32, f32) {
        (x - self.margin, y - self.margin - (self.max_h - self.cur_h))
    }

    fn on_card(&self, x: f32, y: f32) -> bool {
        let (cx, cy) = self.to_card(x, y);
        cx >= 0.0 && cx < self.w && cy >= 0.0 && cy < self.cur_h
    }
}

fn refilter(s: &mut State) {
    if s.typed() {
        let ranked = with_learned(|l| search::rank(&s.apps, &s.query, l, search::now_ms()));
        s.results = ranked.into_iter().take(RESULTS_MAX).map(|(i, _)| i).collect();
        s.sel = (!s.results.is_empty()).then_some(Spot::Row(0));
    } else {
        s.results.clear();
        s.sel = None;
    }
    s.scroll = 0;
}

fn query_changed(s: &mut State) {
    refilter(s);
    draw(s);
    field_changed(s);
}

/// The dock redraws its search field (text or selection changed).
fn field_changed(s: &State) {
    unsafe {
        let _ = PostMessageW(Some(s.notify), WM_APP_START_QUERY, WPARAM(0), LPARAM(0));
    }
}

/// Rebuilds the box's content for the current state, and fits the box to it. The mouse's
/// highlight follows what's under it now (the list may have scrolled under a still cursor).
fn draw(s: &mut State) {
    if let Err(e) = try_draw(s) {
        crate::log!("start: draw failed: {e}");
    }
    fit_height(s);
    s.hover = if s.mouse_quiet {
        None
    } else {
        s.mouse.filter(|&(wx, wy)| s.on_card(wx, wy)).and_then(|(wx, wy)| {
            let (x, y) = s.to_card(wx, wy);
            spot_at(s, x, y)
        })
    };
    place_highlight(s);
}

fn try_draw(s: &mut State) -> Result<()> {
    let content = s.frame.content.clone();
    if let Some(old) = s.layer.take() {
        let _ = content.Children()?.Remove(&old);
    }
    let layer = s.g.c.CreateContainerVisual()?;
    content.Children()?.InsertAtTop(&layer)?;
    s.layer = Some(layer.clone());
    s.spots.clear();
    let (pad, w) = (s.px(PAD), s.w);
    if s.typed() {
        if s.results.is_empty() {
            let note = format!("No apps match \u{201C}{}\u{201D}", s.query.trim());
            if let Some(t) = s.text(&note, 13.0, false, w - pad * 4.0, 0.55) {
                popup::sprite(&s.g, &layer, &t, (w - t.w) / 2.0, pad + (s.px(ROW_H) - t.h) / 2.0)?;
            }
        } else {
            rows(s, &layer, pad)?;
        }
    } else if s.view == View::AllApps {
        title(s, &layer, "All apps")?;
        let top = pad + s.px(HEADER_H);
        if s.apps.is_empty() {
            if let Some(t) = s.text("Reading your apps\u{2026}", 13.0, false, w, 0.55) {
                popup::sprite(&s.g, &layer, &t, pad + s.px(10.0), top + (s.px(ROW_H) - t.h) / 2.0)?;
            }
        } else {
            rows(s, &layer, top)?;
        }
        footer(s, &layer, "\u{E72B}", "Back")?;
    } else if s.pins.is_empty() {
        empty_state(s, &layer)?;
    } else {
        title(s, &layer, "Pinned")?;
        pins(s, &layer)?;
        footer(s, &layer, "\u{E71D}", "All apps")?;
    }
    Ok(())
}

/// The box's title, top left.
fn title(s: &mut State, layer: &ContainerVisual, text: &str) -> Result<()> {
    let (pad, w) = (s.px(PAD), s.w);
    if let Some(t) = s.text(text, 13.5, true, w, 0.95) {
        popup::sprite(&s.g, layer, &t, pad + s.px(10.0), pad + (s.px(HEADER_H) - t.h) / 2.0)?;
    }
    Ok(())
}

/// The row at the bottom left: All apps under the pins, Back under every app. An icon and a
/// label; the highlight shows it's a button.
fn footer(s: &mut State, layer: &ContainerVisual, glyph: &str, text: &str) -> Result<()> {
    let pad = s.px(PAD);
    let icon = s.text_in(glyph, 14.0, false, 1, s.px(40.0), 0.85);
    let label = s.text(text, 13.0, false, s.w, 0.92);
    let bh = s.px(32.0);
    let y = s.cur_target_h() - s.px(FOOTER_H) + (s.px(FOOTER_H) - bh) / 2.0 - s.px(4.0);
    let x = pad;
    let mut tx = x + s.px(12.0);
    if let Some(ic) = &icon {
        popup::sprite(&s.g, layer, ic, tx, y + (bh - ic.h) / 2.0)?;
        tx += ic.w + s.px(10.0);
    }
    if let Some(l) = &label {
        popup::sprite(&s.g, layer, l, tx, y + (bh - l.h) / 2.0)?;
        tx += l.w;
    }
    s.spots.push((Spot::AllApps, (x, y, tx + s.px(14.0), y + bh)));
    Ok(())
}

/// The Start pins, under the title: icons with their names under them, in a grid from the
/// left.
fn pins(s: &mut State, layer: &ContainerVisual) -> Result<()> {
    let (pad, w) = (s.px(PAD), s.w);
    let cw = ((w - pad * 2.0) / COLS as f32).floor();
    let n = s.pins_shown();
    let top = pad + s.px(HEADER_H);
    let ip = s.px(PIN_ICON);
    for i in 0..n {
        let id = s.pins[i].clone();
        let name = s.name_of(&id);
        let (col, row) = ((i % COLS) as f32, (i / COLS) as f32);
        let (l, t) = (pad + col * cw, top + row * s.px(CELL_H));
        s.spots.push((Spot::Pin(i), (l + s.px(2.0), t + s.px(2.0), l + cw - s.px(2.0), t + s.px(CELL_H) - s.px(2.0))));
        let icon_t = t + s.px(14.0);
        if let Some(ic) = s.icon(&id, ip) {
            popup::sprite(&s.g, layer, &ic, l + (cw - ip) / 2.0, icon_t)?;
        }
        if let Some(tx) = s.text(&name, 12.0, false, cw - s.px(10.0), 0.92) {
            popup::sprite(&s.g, layer, &tx, l + (cw - tx.w) / 2.0, icon_t + ip + s.px(8.0))?;
        }
    }
    Ok(())
}

/// No pins yet: a pin in a soft circle, what pins are for and how to make one, and the way
/// to every app.
fn empty_state(s: &mut State, layer: &ContainerVisual) -> Result<()> {
    let w = s.w;
    let circle = s.px(56.0);
    let glyph = s.text_in("\u{E718}", 22.0, false, 1, s.px(60.0), 0.85);
    let title = s.text("Pin the apps you use most", 14.0, true, w - s.px(48.0), 0.95);
    let sub = s.text("Right-click an app in your search results or in All apps, then choose Pin to Start.", 12.5, false, w - s.px(48.0), 0.55);
    let label = s.text("All apps", 13.0, false, w, 0.95);
    let chevron = s.text_in("\u{E76C}", 10.0, false, 1, s.px(30.0), 0.7);
    let (title_h, sub_h) = (title.as_ref().map(|t| t.h).unwrap_or(0.0), sub.as_ref().map(|t| t.h).unwrap_or(0.0));
    let (bh, bpad) = (s.px(34.0), s.px(16.0));
    let label_w = label.as_ref().map(|t| t.w).unwrap_or(0.0);
    let chev_w = chevron.as_ref().map(|t| t.w).unwrap_or(0.0);
    let bw = (bpad * 2.0 + label_w + s.px(8.0) + chev_w).round();
    let total = circle + s.px(14.0) + title_h + s.px(4.0) + sub_h + s.px(18.0) + bh;
    let mut y = ((s.px(EMPTY_H) - total) / 2.0).round();
    let cx = (w - circle) / 2.0;
    popup::solid(&s.g, layer, Rgba(1.0, 1.0, 1.0, 0.07), cx.round(), y, circle, circle, circle / 2.0)?;
    if let Some(gl) = &glyph {
        popup::sprite(&s.g, layer, gl, cx + (circle - gl.w) / 2.0, y + (circle - gl.h) / 2.0)?;
    }
    y += circle + s.px(14.0);
    if let Some(t) = &title {
        popup::sprite(&s.g, layer, t, (w - t.w) / 2.0, y)?;
    }
    y += title_h + s.px(4.0);
    if let Some(t) = &sub {
        popup::sprite(&s.g, layer, t, (w - t.w) / 2.0, y)?;
    }
    y += sub_h + s.px(18.0);
    // The All apps button: a pill, brighter when hovered (the highlight sits on it).
    let bx = ((w - bw) / 2.0).round();
    popup::solid(&s.g, layer, Rgba(1.0, 1.0, 1.0, 0.08), bx, y, bw, bh, bh / 2.0)?;
    if let Some(t) = &label {
        popup::sprite(&s.g, layer, t, bx + bpad, y + (bh - t.h) / 2.0)?;
    }
    if let Some(t) = &chevron {
        popup::sprite(&s.g, layer, t, bx + bw - bpad - t.w, y + (bh - t.h) / 2.0)?;
    }
    s.spots.push((Spot::AllApps, (bx, y, bx + bw, y + bh)));
    Ok(())
}

/// The list's visible rows from `top` (matches or every app), and a scroll bar when it
/// doesn't all fit.
fn rows(s: &mut State, layer: &ContainerVisual, top: f32) -> Result<()> {
    let (pad, w) = (s.px(PAD), s.w);
    let (row_h, icon) = (s.px(ROW_H), s.px(ROW_ICON));
    let n = s.list_len();
    let end = (s.scroll + ROWS_MAX).min(n);
    for i in s.scroll..end {
        let Some(a) = s.list_entry(i).cloned() else { continue };
        let y = top + (i - s.scroll) as f32 * row_h;
        s.spots.push((Spot::Row(i), (pad, y + 1.0, w - pad, y + row_h - 1.0)));
        let ix = pad + s.px(10.0);
        if let Some(ic) = s.icon(&a.id, icon) {
            popup::sprite(&s.g, layer, &ic, ix, y + (row_h - icon) / 2.0)?;
        }
        let tx = ix + icon + s.px(12.0);
        if let Some(t) = s.text(&a.name, 13.5, false, w - pad - tx - s.px(12.0), 0.95) {
            popup::sprite(&s.g, layer, &t, tx, y + (row_h - t.h) / 2.0)?;
        }
    }
    if n > ROWS_MAX {
        let track_t = top + s.px(4.0);
        let track_h = row_h * ROWS_MAX as f32 - s.px(8.0);
        let thumb_h = (track_h * ROWS_MAX as f32 / n as f32).max(s.px(24.0));
        let thumb_t = track_t + (track_h - thumb_h) * (s.scroll as f32 / s.max_scroll().max(1) as f32);
        let bar_w = s.px(3.0);
        popup::solid(&s.g, layer, Rgba(1.0, 1.0, 1.0, 0.25), w - s.px(7.0), thumb_t.round(), bar_w, thumb_h.round(), bar_w / 2.0)?;
    }
    Ok(())
}

/// The highlight: on what the mouse is over, else on the keyboard's pick.
fn place_highlight(s: &State) {
    let r = s.hover.or(s.sel).and_then(|sel| s.spots.iter().find(|(sp, _)| *sp == sel).map(|(_, r)| *r));
    popup::place(&s.highlight, r);
}

fn spot_at(s: &State, x: f32, y: f32) -> Option<Spot> {
    s.spots.iter().find(|(_, r)| x >= r.0 && x < r.2 && y >= r.1 && y < r.3).map(|(sp, _)| *sp)
}

/// Moves the selection with the arrow keys: through the pins' grid or down the list, and on
/// to the row at the bottom (All apps, Back). The mouse's highlight steps aside meanwhile.
fn move_sel(s: &mut State, dx: i32, dy: i32) {
    s.mouse_quiet = true;
    let n = s.list_len();
    let pins = s.pins_shown();
    let empty_state = !s.typed() && s.view == View::Pins && s.pins.is_empty();
    // The bottom row is there under the pins and under every app (not under matches).
    let footer = !s.typed() && (s.view == View::AllApps || !s.pins.is_empty());
    let next = match s.sel {
        None if empty_state => Some(Spot::AllApps),
        None if dy > 0 || dx > 0 => {
            if pins > 0 {
                Some(Spot::Pin(0))
            } else if n > 0 {
                Some(Spot::Row(s.scroll.min(n - 1)))
            } else {
                None
            }
        }
        None => None,
        Some(Spot::AllApps) if dy < 0 && footer => {
            if pins > 0 {
                Some(Spot::Pin(((pins - 1) / COLS) * COLS))
            } else if n > 0 {
                Some(Spot::Row(n - 1))
            } else {
                Some(Spot::AllApps)
            }
        }
        Some(Spot::AllApps) => Some(Spot::AllApps),
        Some(Spot::Pin(i)) => {
            if dx != 0 {
                let j = i as i32 + dx;
                Some(Spot::Pin(if j >= 0 && (j as usize) < pins { j as usize } else { i }))
            } else if dy > 0 {
                if i + COLS < pins {
                    Some(Spot::Pin(i + COLS))
                } else if footer {
                    Some(Spot::AllApps)
                } else {
                    Some(Spot::Pin(i))
                }
            } else {
                Some(Spot::Pin(if i >= COLS { i - COLS } else { i }))
            }
        }
        Some(Spot::Row(i)) => {
            let last = n.saturating_sub(1);
            if dy > 0 && i == last && footer {
                Some(Spot::AllApps)
            } else if dy > 0 {
                Some(Spot::Row((i + dy as usize).min(last)))
            } else if dy < 0 {
                Some(Spot::Row(i.saturating_sub((-dy) as usize)))
            } else {
                Some(Spot::Row(i))
            }
        }
    };
    s.sel = next;
    if let Some(Spot::Row(i)) = s.sel {
        if i < s.scroll {
            s.scroll = i;
        } else if i >= s.scroll + ROWS_MAX {
            s.scroll = i + 1 - ROWS_MAX;
        }
    }
    draw(s);
}

fn activate(s: &mut State, spot: Spot, elevated: bool) {
    if spot == Spot::AllApps {
        // All apps from the pins, Back from every app.
        s.view = if s.view == View::AllApps { View::Pins } else { View::AllApps };
        query_changed(s);
        return;
    }
    let Some(id) = s.spot_id(spot) else { return };
    if s.typed() {
        let q = s.query.clone();
        with_learned(|l| {
            l.record(&q, &id, search::now_ms());
            l.save(&learned_file());
        });
    }
    s.launch = Some((format!("shell:AppsFolder\\{id}"), elevated));
    s.done = true;
}

// ---- The search text -------------------------------------------------------------------

fn clipboard_text() -> Option<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(None).ok()?;
        let text = (|| {
            let h = GetClipboardData(CF_UNICODETEXT).ok()?;
            let mem = HGLOBAL(h.0);
            let p = GlobalLock(mem) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while *p.add(n) != 0 && n < 4096 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(mem);
            Some(s)
        })();
        let _ = CloseClipboard();
        text
    }
}

fn set_clipboard_text(owner: HWND, text: &str) {
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2) {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
                let _ = GlobalUnlock(mem);
                let _ = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// A character typed into the search: text, Backspace, and the Ctrl shortcuts (which arrive
/// as control characters): A selects everything, C copies, X cuts, V pastes, Backspace takes
/// the last word. With everything selected, what's typed or pasted replaces it.
fn type_char(s: &mut State, c: u32) {
    let had = std::mem::replace(&mut s.selected, false);
    match c {
        // Ctrl+A.
        0x01 => {
            s.selected = !s.query.is_empty();
            if s.selected != had {
                field_changed(s);
            }
            return;
        }
        // Ctrl+C: what's selected, or all of it (there's nothing finer to select).
        0x03 => {
            s.selected = had;
            if !s.query.is_empty() {
                set_clipboard_text(s.card.hwnd, &s.query);
            }
            return;
        }
        // Ctrl+X.
        0x18 => {
            if s.query.is_empty() {
                return;
            }
            set_clipboard_text(s.card.hwnd, &s.query);
            s.query.clear();
        }
        // Ctrl+V: the clipboard's first line.
        0x16 => {
            let Some(text) = clipboard_text() else {
                s.selected = had;
                return;
            };
            let line: String = text.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
            if had {
                s.query.clear();
            }
            s.query.push_str(&line);
        }
        0x08 => {
            if had {
                s.query.clear();
            } else if s.query.pop().is_none() {
                // Backspace on nothing: from All apps, back to the pins.
                if s.view == View::AllApps {
                    s.view = View::Pins;
                    query_changed(s);
                }
                return;
            }
        }
        // Ctrl+Backspace: the last word.
        0x7F => {
            if had {
                s.query.clear();
            } else {
                let kept = s.query.trim_end().len();
                s.query.truncate(kept);
                let cut = s.query.rfind(' ').map(|i| i + 1).unwrap_or(0);
                s.query.truncate(cut);
            }
        }
        c if c >= 0x20 => match char::from_u32(c) {
            Some(ch) => {
                if had {
                    s.query.clear();
                }
                s.query.push(ch);
            }
            None => {
                s.selected = had;
                return;
            }
        },
        _ => {
            s.selected = had;
            return;
        }
    }
    query_changed(s);
}

fn key(s: &mut State, vk: VIRTUAL_KEY) {
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    match vk {
        VK_ESCAPE => {
            if s.typed() || s.selected {
                s.query.clear();
                s.selected = false;
                query_changed(s);
            } else if s.view == View::AllApps {
                s.view = View::Pins;
                query_changed(s);
            } else {
                s.done = true;
            }
        }
        // Ctrl+Enter (and Ctrl+Shift+Enter, as in Windows' Start): as administrator.
        VK_RETURN => {
            if let Some(sp) = s.sel {
                activate(s, sp, ctrl);
            }
        }
        VK_DELETE if s.selected => {
            s.query.clear();
            s.selected = false;
            query_changed(s);
        }
        VK_DOWN => move_sel(s, 0, 1),
        VK_UP => move_sel(s, 0, -1),
        VK_LEFT | VK_RIGHT | VK_HOME | VK_END => {
            // The text has no caret to move: these just drop the selection, or move
            // through the pins.
            if s.selected {
                s.selected = false;
                field_changed(s);
            } else if matches!(s.sel, Some(Spot::Pin(_))) && matches!(vk, VK_LEFT | VK_RIGHT) {
                move_sel(s, if vk == VK_LEFT { -1 } else { 1 }, 0);
            }
        }
        VK_NEXT => move_sel(s, 0, ROWS_MAX as i32),
        VK_PRIOR => move_sel(s, 0, -(ROWS_MAX as i32)),
        _ => {}
    }
}

/// The right-click menu on an app. Runs outside the state's borrow: the menu has a message
/// loop of its own, during which the dock reads `field()`.
fn context_menu(hwnd: HWND, spot: Spot, pt: POINT) {
    let Some((id, pinned, docked, mut g, scale, mon)) = START.with(|c| {
        let mut c = c.try_borrow_mut().ok()?;
        let s = c.as_mut()?;
        let id = s.spot_id(spot)?;
        s.menu_open = true;
        Some((id.clone(), s.pins.contains(&id), s.is_docked(&id), s.g.clone(), s.s, s.mon))
    }) else {
        return;
    };
    let item = |text: &str| MenuItem { text: text.to_string(), enabled: true, checked: false, separator: false };
    let mut items = vec![
        item("Open"),
        item("Run as administrator"),
        MenuItem { text: String::new(), enabled: false, checked: false, separator: true },
        item(if pinned { "Unpin from Start" } else { "Pin to Start" }),
    ];
    if !docked {
        items.push(item("Pin to dock"));
    }
    let chosen = crate::menu::show(&mut g, &items, pt, scale, mon);
    take_back(hwnd);
    START.with(|c| {
        let Ok(mut c) = c.try_borrow_mut() else { return };
        let Some(s) = c.as_mut() else { return };
        match chosen {
            Some(0) => activate(s, spot, false),
            Some(1) => activate(s, spot, true),
            Some(3) if pinned => {
                s.pins.retain(|p| *p != id);
                save_pins(&s.pins);
                s.sel = None;
                draw(s);
            }
            Some(3) => {
                s.pins.push(id.clone());
                save_pins(&s.pins);
                draw(s);
            }
            Some(4) => {
                s.docked.push(format!("shell:appsfolder\\{}", id.to_lowercase()));
                s.dock_pins.push(format!("app:{id}"));
            }
            _ => {}
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        // The card is the window; the shadow round it lets the mouse through to the dock.
        let hit = START.with(|c| {
            let c = c.try_borrow().ok()?;
            let s = c.as_ref().filter(|s| s.card.hwnd == hwnd)?;
            let mut r = RECT::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut r);
            }
            let (x, y) = ((get_x_lparam(lp.0) - r.left) as f32, (get_y_lparam(lp.0) - r.top) as f32);
            Some(LRESULT(if s.on_card(x, y) { HTCLIENT as isize } else { HTTRANSPARENT as isize }))
        });
        if let Some(r) = hit {
            return r;
        }
    }
    // Start has the keyboard: what was typed while it opened goes to it now (dock.rs).
    if msg == WM_ACTIVATE && (wp.0 & 0xffff) as u32 != WA_INACTIVE {
        crate::dock::end_key_capture();
    }
    let mut menu_at = None;
    let handled = START.with(|c| {
        let Ok(mut guard) = c.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.card.hwnd != hwnd {
            return false;
        }
        let (wx, wy) = (get_x_lparam(lp.0) as f32, get_y_lparam(lp.0) as f32);
        let inside = s.on_card(wx, wy);
        let (x, y) = s.to_card(wx, wy);
        match msg {
            WM_MOUSEMOVE => {
                if !s.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    s.tracking = true;
                }
                // Windows also sends this when the content changes under a still cursor:
                // only a real move brings the mouse's highlight back after typing.
                let moved = s.mouse.is_none_or(|(mx, my)| (mx - wx).abs() >= 1.0 || (my - wy).abs() >= 1.0);
                s.mouse = Some((wx, wy));
                if moved {
                    s.mouse_quiet = false;
                }
                if !s.mouse_quiet {
                    let spot = if inside { spot_at(s, x, y) } else { None };
                    if spot != s.hover {
                        s.hover = spot;
                        // While searching, what you point at is what Enter opens.
                        if s.typed() && spot.is_some() {
                            s.sel = spot;
                        }
                        place_highlight(s);
                    }
                }
                true
            }
            0x02A3 => {
                // WM_MOUSELEAVE: the mouse's highlight goes with it.
                s.tracking = false;
                s.mouse = None;
                if s.hover.take().is_some() {
                    place_highlight(s);
                }
                true
            }
            WM_LBUTTONDOWN => {
                if !inside {
                    s.done = true;
                }
                true
            }
            WM_LBUTTONUP => {
                if let Some(sp) = if inside { spot_at(s, x, y) } else { None } {
                    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
                    activate(s, sp, ctrl && shift);
                }
                true
            }
            WM_RBUTTONUP => {
                if let Some(sp) = if inside { spot_at(s, x, y) } else { None }.filter(|sp| *sp != Spot::AllApps) {
                    s.sel = Some(sp);
                    place_highlight(s);
                    let mut pt = POINT { x: get_x_lparam(lp.0), y: get_y_lparam(lp.0) };
                    unsafe {
                        let _ = ClientToScreen(hwnd, &mut pt);
                    }
                    menu_at = Some((sp, pt));
                }
                true
            }
            WM_MOUSEWHEEL => {
                let notches = ((wp.0 >> 16) & 0xffff) as i16 as i32 / 120;
                let to = (s.scroll as i32 - notches * 3).clamp(0, s.max_scroll() as i32) as usize;
                if to != s.scroll {
                    s.scroll = to;
                    // The highlight stays under the cursor, on whatever scrolled there.
                    s.mouse_quiet = false;
                    draw(s);
                    if s.typed() && s.hover.is_some() {
                        s.sel = s.hover;
                    }
                }
                true
            }
            WM_CHAR => {
                s.mouse_quiet = true;
                type_char(s, wp.0 as u32);
                true
            }
            WM_KEYDOWN => {
                key(s, VIRTUAL_KEY(wp.0 as u16));
                true
            }
            WM_TIMER if wp.0 == popup::PASSIVE_TIMER => {
                s.done = true;
                true
            }
            WM_TIMER if wp.0 == TIMER_REGION => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_REGION);
                }
                set_region(hwnd, s.w, s.max_h, s.cur_h, s.margin);
                true
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xffff) as u32 == WA_INACTIVE && !s.card.passive && !s.menu_open {
                    let to = if lp.0 != 0 { HWND(lp.0 as _) } else { unsafe { GetForegroundWindow() } };
                    let class = if to.is_invalid() { String::new() } else { crate::util::class_name(to) };
                    let explorer_ui = matches!(class.as_str(), "" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow");
                    if s.by_key && explorer_ui && s.opened.elapsed().as_millis() < REFOCUS_GRACE_MS {
                        crate::log!("start: '{class}' took the keyboard right after the Windows key; taking it back");
                        unsafe {
                            SetTimer(Some(hwnd), TIMER_REFOCUS, 30, None);
                        }
                    } else {
                        crate::log!("start: closing, '{class}' took the keyboard");
                        s.done = true;
                    }
                }
                false
            }
            WM_TIMER if wp.0 == TIMER_REFOCUS => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_REFOCUS);
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(hwnd));
                    if GetForegroundWindow() != hwnd {
                        crate::log!("start: couldn't take the keyboard back; closing");
                        s.done = true;
                    }
                }
                true
            }
            _ => false,
        }
    });
    if let Some((sp, pt)) = menu_at {
        context_menu(hwnd, sp, pt);
    }
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
}
