//! Start: the dock's own app launcher, in place of Windows' Start menu. Clicking Start (or
//! tapping the Windows key) turns the dock into a search bar (dock.rs draws the field) and
//! opens this box above it. With nothing typed it shows your Start pins (a list of its own,
//! apart from the dock's) and every app; typing shows the matching apps, best first, and Enter
//! opens the top one. search.rs learns from each pick, so "ch" + Enter opens Chrome once
//! you've opened it that way.
//!
//! The box is the active window while it's open, so it gets the keyboard. It closes when
//! another window takes over, on Esc with nothing typed, or on a second press of Start.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use windows::UI::Composition::{ContainerVisual, SpriteVisual};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

use crate::apps::AppEntry;
use crate::gfx::{Gfx, Rgba, Surface};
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
const HEADER_H: f32 = 30.0;
const COLS: usize = 6;
const PIN_ROWS: usize = 2;
const CELL_H: f32 = 88.0;
const LIST_ROW_H: f32 = 36.0;
const LIST_ROWS: usize = 7;
const RESULT_ROW_H: f32 = 42.0;
const RESULTS_MAX: usize = 60;

/// Something in the box that can be picked: a Start pin, or a row of the list shown (every
/// app with nothing typed, the matches otherwise).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Spot {
    Pin(usize),
    Row(usize),
}

struct State {
    card: Card,
    g: Gfx,
    s: f32,
    mon: RECT,
    notify: HWND,
    w: f32,
    h: f32,
    apps: Vec<AppEntry>,
    /// Start pins: AppsFolder ids, in order.
    pins: Vec<String>,
    /// What the dock has pinned (launch strings and targets), lowercased.
    docked: Vec<String>,
    query: String,
    /// The matches for `query`: indices into `apps`, best first.
    results: Vec<usize>,
    sel: Option<Spot>,
    /// The first list row shown.
    scroll: usize,
    layer: Option<ContainerVisual>,
    highlight: SpriteVisual,
    /// Where each pickable thing was drawn, in card coordinates.
    spots: Vec<(Spot, (f32, f32, f32, f32))>,
    icons: HashMap<(String, u32), Option<Surface>>,
    texts: HashMap<(String, u32, u32, u32), Option<Surface>>,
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

/// Timer that takes the keyboard back from explorer just after a Windows-key opening.
const TIMER_REFOCUS: usize = 0x57A1;
/// How long after opening a loss of the keyboard to the taskbar counts as explorer's doing.
const REFOCUS_GRACE_MS: u128 = 700;

thread_local! {
    static START: RefCell<Option<State>> = const { RefCell::new(None) };
    /// Loaded once and kept: a correction ("not that one") spans two openings of Start.
    static LEARNED: RefCell<Option<Learned>> = const { RefCell::new(None) };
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

/// What's typed (empty while closed).
pub fn query() -> String {
    START.with(|c| c.try_borrow().ok().and_then(|c| c.as_ref().map(|s| s.query.clone()))).unwrap_or_default()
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
    let h = px(PAD) * 2.0 + px(HEADER_H) * 2.0 + px(CELL_H) * PIN_ROWS as f32 + px(LIST_ROW_H) * LIST_ROWS as f32;
    let anchor = POINT { x: (bar.left + bar.right) / 2, y: bar.top - px(8.0) as i32 };
    crate::log!("start: open{}", if by_key { " (Windows key)" } else { "" });
    // Picks up apps installed since the last look; the list read earlier shows meanwhile.
    crate::apps::refresh(notify, WM_APP_APPS);
    let Some(card) = popup::open(g, w!("WinDockStart"), Some(wndproc), w, h, anchor, s, mon) else { return Vec::new() };
    let Ok(highlight) = popup::highlight(g, &card.content, s) else {
        unsafe {
            let _ = DestroyWindow(card.hwnd);
        }
        return Vec::new();
    };
    let mut state = State {
        card,
        g: g.clone(),
        s,
        mon,
        notify,
        w,
        h,
        apps: crate::apps::list(),
        pins: load_pins(),
        docked: docked.into_iter().map(|d| d.to_lowercase()).collect(),
        query: String::new(),
        results: Vec::new(),
        sel: None,
        scroll: 0,
        layer: None,
        highlight,
        spots: Vec::new(),
        icons: HashMap::new(),
        texts: HashMap::new(),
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
        let key = (t.to_string(), (size * 10.0) as u32 + if bold { 100_000 } else { 0 }, max_w as u32, (alpha * 100.0) as u32);
        if let Some(v) = self.texts.get(&key) {
            return v.clone();
        }
        let l = self.g.layout(t, size * self.s, bold, 0, max_w.max(1.0));
        let surf = l.and_then(|l| self.g.surface(l.w + 2.0, l.h, |dc| Gfx::draw_layout(dc, &l, 1.0, 0.0, Rgba(1.0, 1.0, 1.0, alpha))));
        if self.texts.len() > 800 {
            self.texts.clear();
        }
        self.texts.insert(key, surf.clone());
        surf
    }

    fn icon(&mut self, id: &str, px: f32) -> Option<Surface> {
        let key = (id.to_string(), px as u32);
        if let Some(v) = self.icons.get(&key) {
            return v.clone();
        }
        let surf = self.g.shell_icon(&format!("shell:AppsFolder\\{id}"), px);
        self.icons.insert(key, surf.clone());
        surf
    }

    fn list_len(&self) -> usize {
        if self.typed() { self.results.len() } else { self.apps.len() }
    }

    fn list_entry(&self, i: usize) -> Option<&AppEntry> {
        if self.typed() { self.results.get(i).and_then(|&j| self.apps.get(j)) } else { self.apps.get(i) }
    }

    /// How many list rows fit.
    fn rows_shown(&self) -> usize {
        if self.typed() { ((self.h - self.px(PAD) * 2.0) / self.px(RESULT_ROW_H)).floor().max(1.0) as usize } else { LIST_ROWS }
    }

    fn pins_shown(&self) -> usize {
        if self.typed() { 0 } else { self.pins.len().min(COLS * PIN_ROWS) }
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
        }
    }

    fn is_docked(&self, id: &str) -> bool {
        let id = id.to_lowercase();
        let launch = format!("shell:appsfolder\\{id}");
        self.docked.iter().any(|d| *d == id || *d == launch)
    }

    fn max_scroll(&self) -> usize {
        self.list_len().saturating_sub(self.rows_shown())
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
    unsafe {
        let _ = PostMessageW(Some(s.notify), WM_APP_START_QUERY, WPARAM(0), LPARAM(0));
    }
}

/// Rebuilds the box's content for the current state.
fn draw(s: &mut State) {
    if let Err(e) = try_draw(s) {
        crate::log!("start: draw failed: {e}");
    }
    place_highlight(s);
}

fn try_draw(s: &mut State) -> Result<()> {
    let content = s.card.content.clone();
    if let Some(old) = s.layer.take() {
        let _ = content.Children()?.Remove(&old);
    }
    let layer = s.g.c.CreateContainerVisual()?;
    content.Children()?.InsertAtTop(&layer)?;
    s.layer = Some(layer.clone());
    s.spots.clear();
    let (pad, w) = (s.px(PAD), s.w);
    if !s.typed() {
        // Start pins, then every app.
        if let Some(t) = s.text("Pinned", 13.0, true, w, 0.92) {
            popup::sprite(&s.g, &layer, &t, pad + s.px(8.0), pad + (s.px(HEADER_H) - t.h) / 2.0)?;
        }
        let grid_top = pad + s.px(HEADER_H);
        let grid_h = s.px(CELL_H) * PIN_ROWS as f32;
        if s.pins.is_empty() {
            if let Some(t) = s.text("Right-click an app below to pin it here", 12.5, false, w, 0.5) {
                popup::sprite(&s.g, &layer, &t, (w - t.w) / 2.0, grid_top + (grid_h - t.h) / 2.0)?;
            }
        } else {
            let cw = ((w - pad * 2.0) / COLS as f32).floor();
            let ip = s.px(36.0);
            for i in 0..s.pins_shown() {
                let id = s.pins[i].clone();
                let name = s.name_of(&id);
                let (col, row) = ((i % COLS) as f32, (i / COLS) as f32);
                let (l, t) = (pad + col * cw, grid_top + row * s.px(CELL_H));
                s.spots.push((Spot::Pin(i), (l + s.px(2.0), t + s.px(2.0), l + cw - s.px(2.0), t + s.px(CELL_H) - s.px(2.0))));
                let icon_t = t + s.px(14.0);
                if let Some(ic) = s.icon(&id, ip) {
                    popup::sprite(&s.g, &layer, &ic, l + (cw - ip) / 2.0, icon_t)?;
                }
                if let Some(tx) = s.text(&name, 12.0, false, cw - s.px(10.0), 0.92) {
                    popup::sprite(&s.g, &layer, &tx, l + (cw - tx.w) / 2.0, icon_t + ip + s.px(8.0))?;
                }
            }
        }
        let list_head = grid_top + grid_h;
        if let Some(t) = s.text("All apps", 13.0, true, w, 0.92) {
            popup::sprite(&s.g, &layer, &t, pad + s.px(8.0), list_head + (s.px(HEADER_H) - t.h) / 2.0)?;
        }
        if s.apps.is_empty() {
            if let Some(t) = s.text("Reading your apps…", 12.5, false, w, 0.5) {
                popup::sprite(&s.g, &layer, &t, pad + s.px(8.0), list_head + s.px(HEADER_H) + s.px(8.0))?;
            }
        }
        let (row_h, icon) = (s.px(LIST_ROW_H), s.px(24.0));
        rows(s, &layer, list_head + s.px(HEADER_H), row_h, icon, 13.0)?;
    } else if s.results.is_empty() {
        if let Some(t) = s.text("No apps match", 13.0, false, w, 0.55) {
            popup::sprite(&s.g, &layer, &t, (w - t.w) / 2.0, (s.h - t.h) / 2.0)?;
        }
    } else {
        let (row_h, icon) = (s.px(RESULT_ROW_H), s.px(28.0));
        rows(s, &layer, pad, row_h, icon, 14.0)?;
    }
    Ok(())
}

/// The list's visible rows from `top`, and a scroll bar when it doesn't all fit.
fn rows(s: &mut State, layer: &ContainerVisual, top: f32, row_h: f32, icon: f32, size: f32) -> Result<()> {
    let (pad, w) = (s.px(PAD), s.w);
    let n = s.list_len();
    let shown = s.rows_shown();
    let end = (s.scroll + shown).min(n);
    for i in s.scroll..end {
        let Some(a) = s.list_entry(i).cloned() else { continue };
        let y = top + (i - s.scroll) as f32 * row_h;
        s.spots.push((Spot::Row(i), (pad, y + 1.0, w - pad, y + row_h - 1.0)));
        let ix = pad + s.px(10.0);
        if let Some(ic) = s.icon(&a.id, icon) {
            popup::sprite(&s.g, layer, &ic, ix, y + (row_h - icon) / 2.0)?;
        }
        let tx = ix + icon + s.px(12.0);
        if let Some(t) = s.text(&a.name, size, false, w - pad - tx - s.px(12.0), 0.95) {
            popup::sprite(&s.g, layer, &t, tx, y + (row_h - t.h) / 2.0)?;
        }
    }
    if n > shown {
        let track_t = top + s.px(4.0);
        let track_h = row_h * shown as f32 - s.px(8.0);
        let thumb_h = (track_h * shown as f32 / n as f32).max(s.px(24.0));
        let thumb_t = track_t + (track_h - thumb_h) * (s.scroll as f32 / s.max_scroll().max(1) as f32);
        let bar_w = s.px(3.0);
        popup::solid(&s.g, layer, Rgba(1.0, 1.0, 1.0, 0.25), w - s.px(7.0), thumb_t.round(), bar_w, thumb_h.round(), bar_w / 2.0)?;
    }
    Ok(())
}

fn place_highlight(s: &State) {
    let r = s.sel.and_then(|sel| s.spots.iter().find(|(sp, _)| *sp == sel).map(|(_, r)| *r));
    popup::place(&s.highlight, r);
}

fn spot_at(s: &State, x: f32, y: f32) -> Option<Spot> {
    s.spots.iter().find(|(_, r)| x >= r.0 && x < r.2 && y >= r.1 && y < r.3).map(|(sp, _)| *sp)
}

/// Moves the selection with the arrow keys: through the pins' grid, then down the list.
fn move_sel(s: &mut State, dx: i32, dy: i32) {
    let n = s.list_len();
    let pins = s.pins_shown();
    let first_row = || if n > 0 { Some(Spot::Row(s.scroll.min(n - 1))) } else { None };
    let next = match s.sel {
        None if dy > 0 || dx > 0 => {
            if pins > 0 {
                Some(Spot::Pin(0))
            } else {
                first_row()
            }
        }
        None => None,
        Some(Spot::Pin(i)) => {
            if dx != 0 {
                let j = i as i32 + dx;
                Some(Spot::Pin(if j >= 0 && (j as usize) < pins { j as usize } else { i }))
            } else if dy > 0 {
                if i + COLS < pins { Some(Spot::Pin(i + COLS)) } else { first_row().or(Some(Spot::Pin(i))) }
            } else {
                Some(Spot::Pin(if i >= COLS { i - COLS } else { i }))
            }
        }
        Some(Spot::Row(i)) => {
            if dy > 0 {
                Some(Spot::Row((i + dy as usize).min(n.saturating_sub(1))))
            } else if dy < 0 {
                let up = (-dy) as usize;
                if i >= up {
                    Some(Spot::Row(i - up))
                } else if i > 0 {
                    Some(Spot::Row(0))
                } else if pins > 0 {
                    Some(Spot::Pin(((pins - 1) / COLS) * COLS))
                } else {
                    Some(Spot::Row(0))
                }
            } else {
                Some(Spot::Row(i))
            }
        }
    };
    s.sel = next;
    if let Some(Spot::Row(i)) = s.sel {
        let shown = s.rows_shown();
        if i < s.scroll {
            s.scroll = i;
        } else if i >= s.scroll + shown {
            s.scroll = i + 1 - shown;
        }
    }
    draw(s);
}

fn activate(s: &mut State, spot: Spot, elevated: bool) {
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

fn type_char(s: &mut State, c: u32) {
    match c {
        0x08 => {
            if s.query.pop().is_none() {
                return;
            }
        }
        // Ctrl+Backspace: the last word.
        0x7F => {
            let kept = s.query.trim_end().len();
            s.query.truncate(kept);
            let cut = s.query.rfind(' ').map(|i| i + 1).unwrap_or(0);
            s.query.truncate(cut);
        }
        c if c >= 0x20 => match char::from_u32(c) {
            Some(ch) => s.query.push(ch),
            None => return,
        },
        _ => return,
    }
    query_changed(s);
}

fn key(s: &mut State, vk: VIRTUAL_KEY) {
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    match vk {
        VK_ESCAPE => {
            if s.query.is_empty() {
                s.done = true;
            } else {
                s.query.clear();
                query_changed(s);
            }
        }
        // Ctrl+Enter (and Ctrl+Shift+Enter, as in Windows' Start): as administrator.
        VK_RETURN => {
            if let Some(sp) = s.sel {
                activate(s, sp, ctrl);
            }
        }
        VK_DOWN => move_sel(s, 0, 1),
        VK_UP => move_sel(s, 0, -1),
        VK_LEFT if matches!(s.sel, Some(Spot::Pin(_))) => move_sel(s, -1, 0),
        VK_RIGHT if matches!(s.sel, Some(Spot::Pin(_))) => move_sel(s, 1, 0),
        VK_NEXT => move_sel(s, 0, s.rows_shown() as i32),
        VK_PRIOR => move_sel(s, 0, -(s.rows_shown() as i32)),
        _ => {}
    }
}

/// The right-click menu on an app. Runs outside the state's borrow: the menu has a message
/// loop of its own, during which the dock reads `query()`.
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
        let hit = START.with(|c| c.try_borrow().ok().and_then(|c| c.as_ref().filter(|s| s.card.hwnd == hwnd).map(|s| popup::hit_test(&s.card, hwnd, lp))));
        if let Some(r) = hit {
            return r;
        }
    }
    let mut menu_at = None;
    let handled = START.with(|c| {
        let Ok(mut guard) = c.try_borrow_mut() else { return false };
        let Some(s) = guard.as_mut() else { return false };
        if s.card.hwnd != hwnd {
            return false;
        }
        let (l, t, r, b) = s.card.rect;
        let (x, y) = (get_x_lparam(lp.0) as f32 - l, get_y_lparam(lp.0) as f32 - t);
        let inside = x >= 0.0 && x < r - l && y >= 0.0 && y < b - t;
        match msg {
            WM_MOUSEMOVE => {
                let spot = if inside { spot_at(s, x, y) } else { None };
                if spot.is_some() && spot != s.sel {
                    s.sel = spot;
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
                if let Some(sp) = if inside { spot_at(s, x, y) } else { None } {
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
                    draw(s);
                }
                true
            }
            WM_CHAR => {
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
