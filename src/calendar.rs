//! The calendar pop-up above the clock, in the mixer's style, as two cards: a Notifications
//! tile on top (it opens Windows' notification center, and shows how many notifications are
//! unread), and the month below: its name (click it to come back to today) with up/down
//! arrows, and a grid that always has six rows, so the card never changes height. Weekday
//! names and the first day of the week come from the user's Windows locale; today is an
//! accent-filled circle. Today's date itself is on the dock's clock, right below.
//!
//! The wheel, the arrows, PageUp/PageDown and the arrow keys move between months, with a
//! short slide; Home comes back to today.

use std::cell::RefCell;

use windows::UI::Composition::{ContainerVisual, SpriteVisual};
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::{ENUM_DATE_FORMATS_FLAGS, GetDateFormatEx, GetLocaleInfoEx, LOCALE_IFIRSTDAYOFWEEK, LOCALE_SSHORTESTDAYNAME1};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, h, w};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, rect, ts};
use crate::popup::{self, Card};
use crate::util::{from_wide, get_x_lparam, get_y_lparam};

const CELL: f32 = 40.0;
const PAD: f32 = 12.0;
/// The Notifications tile, and the gap between it and the month card.
const NOTIF_H: f32 = 48.0;
const STACK_GAP: f32 = 8.0;
const MONTH_H: f32 = 48.0;
const WEEKDAYS_H: f32 = 28.0;

#[derive(Clone, Copy, PartialEq)]
enum Spot {
    Notifications,
    Month,
    Up,
    Down,
    Day(usize),
}

/// Unread notifications, as the shell publishes them in the WNF state WNF_SHEL_NOTIFICATIONS
/// (0x0D83063EA3BC1035): a 32-bit count. Undocumented: it read 0 with no unread notifications
/// (measured on Windows 11, 2026-12-12); that it counts up is unverified, so the count shows
/// only when it's above zero, and each value read is logged.
fn unread_notifications() -> Option<u32> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type QueryFn = unsafe extern "system" fn(*const u64, *const core::ffi::c_void, *const core::ffi::c_void, *mut u32, *mut core::ffi::c_void, *mut u32) -> i32;
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let f: QueryFn = std::mem::transmute(GetProcAddress(ntdll, windows::core::s!("NtQueryWnfStateData"))?);
        let name: u64 = 0x0D83_063E_A3BC_1035;
        let (mut stamp, mut value, mut size) = (0u32, 0u32, 4u32);
        let status = f(&name, std::ptr::null(), std::ptr::null(), &mut stamp, &mut value as *mut u32 as *mut _, &mut size);
        crate::log!("calendar: unread notifications {value} (status {status:#x}, stamp {stamp})");
        (status == 0 && size == 4).then_some(value)
    }
}

struct State {
    card: Card,
    g: Gfx,
    scale: f32,
    accent: Rgba,
    /// The month shown, and today.
    year: i32,
    month: u32,
    today: (i32, u32, u32),
    first_dow: u32,
    // Layout, in card coordinates.
    notif: (f32, f32, f32, f32),
    month_rect: (f32, f32, f32, f32),
    up: (f32, f32, f32, f32),
    down: (f32, f32, f32, f32),
    grid_top: f32,
    /// The Notifications tile was clicked: open Windows' center once the pop-up is gone.
    open_notifications: bool,
    // Visuals.
    highlight: SpriteVisual,
    day_hover: SpriteVisual,
    label: SpriteVisual,
    grid: SpriteVisual,
    /// The grid that's sliding out, removed on the next change.
    old_grid: Option<SpriteVisual>,
    hover: Option<Spot>,
    done: bool,
}

thread_local! {
    static CALENDAR: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn is_open() -> bool {
    CALENDAR.with(|c| c.try_borrow().map(|c| c.is_some()).unwrap_or(true))
}

pub fn close() {
    CALENDAR.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            if let Some(s) = c.as_mut() {
                s.done = true;
            }
        }
    });
}

// ---- Dates ---------------------------------------------------------------------------------

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// Day of the week, 0 = Monday ... 6 = Sunday (the numbering LOCALE_IFIRSTDAYOFWEEK uses).
fn weekday(y: i32, m: u32, d: u32) -> u32 {
    // Days since 1970-01-01 (a Thursday), by the days-from-civil algorithm.
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    ((days + 3).rem_euclid(7)) as u32
}

fn shift_month(y: i32, m: u32, by: i32) -> (i32, u32) {
    let i = y * 12 + (m as i32 - 1) + by;
    (i.div_euclid(12), (i.rem_euclid(12) + 1) as u32)
}

fn locale_string(lctype: u32) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetLocaleInfoEx(PCWSTR::null(), lctype, Some(&mut buf)) };
    if n > 0 { from_wide(&buf) } else { String::new() }
}

fn format_date(y: i32, m: u32, d: u32, format: PCWSTR, flags: ENUM_DATE_FORMATS_FLAGS) -> String {
    let st = SYSTEMTIME { wYear: y as u16, wMonth: m as u16, wDay: d as u16, wDayOfWeek: ((weekday(y, m, d) + 1) % 7) as u16, ..Default::default() };
    let mut buf = [0u16; 128];
    let n = unsafe { GetDateFormatEx(PCWSTR::null(), flags, Some(&st), format, Some(&mut buf), PCWSTR::null()) };
    if n > 0 { from_wide(&buf) } else { String::new() }
}

// ---- Pop-up --------------------------------------------------------------------------------

/// Opens the calendar above `anchor` (the clock), on the current month.
pub fn show(g: &mut Gfx, anchor: POINT, scale: f32, mon: RECT) {
    let s = scale;
    let px = |v: f32| (v * s).round();
    let now = unsafe { GetLocalTime() };
    let today = (now.wYear as i32, now.wMonth as u32, now.wDay as u32);
    let first_dow = locale_string(LOCALE_IFIRSTDAYOFWEEK).trim().parse::<u32>().unwrap_or(0).min(6);
    let accent = crate::mixer::accent();

    let (pad, cell) = (px(PAD), px(CELL));
    let card_w = pad * 2.0 + cell * 7.0;
    let notif_h = px(NOTIF_H);
    let inset = px(4.0);
    let notif = (inset, inset, card_w - inset, notif_h - inset);
    // The month card, below the tile.
    let month_top = notif_h + px(STACK_GAP);
    let btn = px(32.0);
    let btn_t = month_top + (px(MONTH_H) - btn) / 2.0;
    let down = (card_w - pad - btn + px(6.0), btn_t, card_w - pad + px(6.0), btn_t + btn);
    let up = (down.0 - btn - px(2.0), btn_t, down.0 - px(2.0), btn_t + btn);
    let weekdays_top = month_top + px(MONTH_H) - px(6.0);
    let grid_top = weekdays_top + px(WEEKDAYS_H);
    let month_h = grid_top - month_top + cell * 6.0 + px(10.0);
    let unread = unread_notifications().unwrap_or(0);

    let Some(card) = popup::open_stack(g, w!("WinDockCalendar"), Some(wndproc), card_w, &[notif_h, month_h], px(STACK_GAP), anchor, s, mon) else { return };
    let built = (|| -> windows::core::Result<(SpriteVisual, SpriteVisual, SpriteVisual, SpriteVisual)> {
        let content = card.content.clone();
        let highlight = popup::highlight(g, &content, s)?;
        // The Notifications tile: a bell, the word, and the unread count (or an arrow).
        let mid = notif_h / 2.0;
        if let Some(t) = g.text("\u{EA8F}", 16.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.9)) {
            popup::sprite(g, &content, &t, pad, mid - t.h / 2.0)?;
        }
        if let Some(t) = g.text("Notifications", 13.0 * s, false, 0, Rgba(1.0, 1.0, 1.0, 0.94)) {
            popup::sprite(g, &content, &t, pad + px(30.0), mid - t.h / 2.0)?;
        }
        if unread > 0 {
            let n = if unread > 99 { "99+".to_string() } else { unread.to_string() };
            if let Some(l) = g.layout(&n, 12.0 * s, true, 0, px(60.0)) {
                let (bw, bh) = ((l.w + px(14.0)).max(px(22.0)), px(22.0));
                let accent2 = accent;
                if let Some(b) = g.surface(bw, bh, |dc| {
                    Gfx::fill_round(dc, rect(0.0, 0.0, bw, bh), bh / 2.0, accent2);
                    Gfx::draw_layout(dc, &l, ((bw - l.w) / 2.0).round(), ((bh - l.h) / 2.0).round(), Rgba(0.0, 0.0, 0.0, 0.9));
                }) {
                    popup::sprite(g, &content, &b, card_w - pad - bw, mid - bh / 2.0)?;
                }
            }
        } else if let Some(t) = g.text("\u{E76C}", 10.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.55)) {
            popup::sprite(g, &content, &t, card_w - pad - t.w, mid - t.h / 2.0)?;
        }
        // The arrows.
        for (glyph, r) in [("\u{E70E}", up), ("\u{E70D}", down)] {
            if let Some(t) = g.text(glyph, 12.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.85)) {
                popup::sprite(g, &content, &t, r.0 + (r.2 - r.0 - t.w) / 2.0, r.1 + (r.3 - r.1 - t.h) / 2.0)?;
            }
        }
        // Weekday names, in the locale's order.
        for col in 0..7u32 {
            let dow = (first_dow + col) % 7;
            let name = locale_string(LOCALE_SSHORTESTDAYNAME1 + dow);
            if let Some(t) = g.text(&name, 12.0 * s, false, 0, Rgba(1.0, 1.0, 1.0, 0.6)) {
                let x = pad + col as f32 * cell + (cell - t.w) / 2.0;
                popup::sprite(g, &content, &t, x, weekdays_top + (px(WEEKDAYS_H) - t.h) / 2.0)?;
            }
        }
        // The hover circle behind a day, then the month's label and grid (filled in below).
        let day_hover = popup::solid(g, &content, Rgba(1.0, 1.0, 1.0, 0.08), 0.0, 0.0, cell - px(4.0), cell - px(4.0), (cell - px(4.0)) / 2.0)?;
        day_hover.SetOpacity(0.0)?;
        let label = g.c.CreateSpriteVisual()?;
        content.Children()?.InsertAtTop(&label)?;
        let grid = g.c.CreateSpriteVisual()?;
        content.Children()?.InsertAtTop(&grid)?;
        Ok((highlight, day_hover, label, grid))
    })();
    let Ok((highlight, day_hover, label, grid)) = built else {
        crate::log!("calendar: build failed");
        unsafe {
            let _ = DestroyWindow(card.hwnd);
        }
        return;
    };
    let hwnd = card.hwnd;
    let mut state = State {
        card,
        g: g.clone(),
        scale: s,
        accent,
        year: today.0,
        month: today.1,
        today,
        first_dow,
        notif,
        month_rect: (pad - px(6.0), btn_t, up.0 - px(4.0), btn_t + btn),
        up,
        down,
        grid_top,
        open_notifications: false,
        highlight,
        day_hover,
        label,
        grid,
        old_grid: None,
        hover: None,
        done: false,
    };
    draw_month(&mut state, 0);
    CALENDAR.with(|c| *c.borrow_mut() = Some(state));
    popup::modal_loop(|| CALENDAR.with(|c| c.borrow().as_ref().map(|s| s.done).unwrap_or(true)));
    let state = CALENDAR.with(|c| c.borrow_mut().take());
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    if state.is_some_and(|s| s.open_notifications) {
        crate::status::open_notification_center();
    }
}

/// The six weeks shown for the month: (year, month, day, in this month) for each of 42 cells.
fn cells(s: &State) -> Vec<(i32, u32, u32, bool)> {
    let lead = (weekday(s.year, s.month, 1) + 7 - s.first_dow) % 7;
    let (py, pm) = shift_month(s.year, s.month, -1);
    let (ny, nm) = shift_month(s.year, s.month, 1);
    let prev_days = days_in_month(py, pm);
    let days = days_in_month(s.year, s.month);
    (0..42u32)
        .map(|i| {
            if i < lead {
                (py, pm, prev_days - lead + 1 + i, false)
            } else if i - lead < days {
                (s.year, s.month, i - lead + 1, true)
            } else {
                (ny, nm, i - lead - days + 1, false)
            }
        })
        .collect()
}

/// Draws the shown month's label and grid. `dir` is where the new month comes from: -1 from
/// above (an earlier month), 1 from below, 0 at once.
fn draw_month(s: &mut State, dir: i32) {
    let sc = s.scale;
    let px = |v: f32| (v * sc).round();
    let (pad, cell) = (px(PAD), px(CELL));
    let c = s.g.c.clone();
    let _ = (|| -> windows::core::Result<()> {
        // The month and year.
        let text = format_date(s.year, s.month, 1, w!("MMMM yyyy"), ENUM_DATE_FORMATS_FLAGS(0));
        if let Some(t) = s.g.text(&text, 14.0 * sc, true, 0, Rgba(1.0, 1.0, 1.0, 0.96)) {
            s.label.SetBrush(&t.brush)?;
            s.label.SetSize(Vector2 { X: t.w, Y: t.h })?;
            let mid = (s.month_rect.1 + s.month_rect.3) / 2.0;
            s.label.SetOffset(Vector3 { X: pad, Y: (mid - t.h / 2.0).round(), Z: 0.0 })?;
        }
        // The grid, as one surface: day numbers, today in an accent circle.
        let gw = cell * 7.0;
        let gh = cell * 6.0;
        let today = s.today;
        let accent = s.accent;
        let list = cells(s);
        let layouts: Vec<_> = list.iter().map(|&(y, m, d, _)| (s.g.layout(&d.to_string(), 13.0 * sc, (y, m, d) == today, 0, cell), (y, m, d))).collect();
        let surf = s.g.surface(gw, gh, |dc| {
            for (i, (l, ymd)) in layouts.iter().enumerate() {
                let (col, row) = ((i % 7) as f32, (i / 7) as f32);
                let (x, y) = (col * cell, row * cell);
                let in_month = list[i].3;
                let is_today = *ymd == today;
                if is_today {
                    let r = (cell - px(4.0)) / 2.0;
                    Gfx::fill_round(dc, rect(x + px(2.0), y + px(2.0), x + cell - px(2.0), y + cell - px(2.0)), r, accent);
                }
                if let Some(l) = l {
                    let color = if is_today {
                        Rgba(0.0, 0.0, 0.0, 0.92)
                    } else if in_month {
                        Rgba(1.0, 1.0, 1.0, 0.92)
                    } else {
                        Rgba(1.0, 1.0, 1.0, 0.36)
                    };
                    Gfx::draw_layout(dc, l, (x + (cell - l.w) / 2.0).round(), (y + (cell - l.h) / 2.0).round(), color);
                }
            }
        });
        let Some(surf) = surf else { return Ok(()) };
        let content: ContainerVisual = s.card.content.clone();
        if let Some(old) = s.old_grid.take() {
            let _ = content.Children()?.Remove(&old);
        }
        let new = c.CreateSpriteVisual()?;
        new.SetBrush(&surf.brush)?;
        new.SetSize(Vector2 { X: surf.w, Y: surf.h })?;
        let home = Vector3 { X: pad, Y: s.grid_top, Z: 0.0 };
        content.Children()?.InsertAtTop(&new)?;
        if dir == 0 {
            new.SetOffset(home)?;
            let _ = content.Children()?.Remove(&s.grid);
        } else {
            // The old month slides out the other way and fades; the new one slides in.
            let shift = px(14.0) * dir as f32;
            let old = s.grid.clone();
            let out = c.CreateVector3KeyFrameAnimation()?;
            out.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: pad, Y: s.grid_top - shift, Z: 0.0 }, &s.g.ease)?;
            out.SetDuration(ts(140.0))?;
            old.StartAnimation(h!("Offset"), &out)?;
            let fade = c.CreateScalarKeyFrameAnimation()?;
            fade.InsertKeyFrameWithEasingFunction(1.0, 0.0, &s.g.ease)?;
            fade.SetDuration(ts(110.0))?;
            old.StartAnimation(h!("Opacity"), &fade)?;
            s.old_grid = Some(old);
            new.SetOffset(Vector3 { X: pad, Y: s.grid_top + shift, Z: 0.0 })?;
            new.SetOpacity(0.0)?;
            let slide = c.CreateVector3KeyFrameAnimation()?;
            slide.InsertKeyFrameWithEasingFunction(1.0, home, &s.g.ease)?;
            slide.SetDuration(ts(170.0))?;
            new.StartAnimation(h!("Offset"), &slide)?;
            let show = c.CreateScalarKeyFrameAnimation()?;
            show.InsertKeyFrameWithEasingFunction(1.0, 1.0, &s.g.ease)?;
            show.SetDuration(ts(150.0))?;
            new.StartAnimation(h!("Opacity"), &show)?;
        }
        s.grid = new;
        Ok(())
    })();
}

fn go(s: &mut State, by: i32) {
    let (y, m) = shift_month(s.year, s.month, by);
    s.year = y;
    s.month = m;
    draw_month(s, by.signum());
}

fn go_today(s: &mut State) {
    let by = (s.today.0 * 12 + s.today.1 as i32) - (s.year * 12 + s.month as i32);
    if by != 0 {
        go(s, by);
    }
}

fn spot_at(s: &State, x: f32, y: f32) -> Option<Spot> {
    let inside = |r: (f32, f32, f32, f32)| x >= r.0 && x < r.2 && y >= r.1 && y < r.3;
    if inside(s.up) {
        return Some(Spot::Up);
    }
    if inside(s.down) {
        return Some(Spot::Down);
    }
    if inside(s.month_rect) {
        return Some(Spot::Month);
    }
    if inside(s.notif) {
        return Some(Spot::Notifications);
    }
    let sc = s.scale;
    let (pad, cell) = ((PAD * sc).round(), (CELL * sc).round());
    let (gx, gy) = (x - pad, y - s.grid_top);
    if gx >= 0.0 && gx < cell * 7.0 && gy >= 0.0 && gy < cell * 6.0 {
        return Some(Spot::Day((gy / cell) as usize * 7 + (gx / cell) as usize));
    }
    None
}

fn set_hover(s: &mut State, spot: Option<Spot>) {
    if s.hover == spot {
        return;
    }
    s.hover = spot;
    let sc = s.scale;
    let (pad, cell) = ((PAD * sc).round(), (CELL * sc).round());
    let r = match spot {
        Some(Spot::Up) => Some(s.up),
        Some(Spot::Down) => Some(s.down),
        Some(Spot::Month) => Some(s.month_rect),
        Some(Spot::Notifications) => Some(s.notif),
        _ => None,
    };
    popup::place(&s.highlight, r);
    let _ = (|| -> windows::core::Result<()> {
        match spot {
            Some(Spot::Day(i)) => {
                let inset = (2.0 * sc).round();
                let (col, row) = ((i % 7) as f32, (i / 7) as f32);
                s.day_hover.SetOffset(Vector3 { X: pad + col * cell + inset, Y: s.grid_top + row * cell + inset, Z: 0.0 })?;
                s.day_hover.SetOpacity(1.0)?;
            }
            _ => s.day_hover.SetOpacity(0.0)?,
        }
        Ok(())
    })();
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        let hit = CALENDAR.with(|c| c.try_borrow().ok().and_then(|c| c.as_ref().filter(|s| s.card.hwnd == hwnd).map(|s| popup::hit_test(&s.card, hwnd, lp))));
        if let Some(r) = hit {
            return r;
        }
    }
    let handled = CALENDAR.with(|c| {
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
                set_hover(s, spot);
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                unsafe {
                    let _ = TrackMouseEvent(&mut tme);
                }
                true
            }
            0x02A3 => {
                // WM_MOUSELEAVE
                set_hover(s, None);
                true
            }
            WM_LBUTTONDOWN => {
                if !inside {
                    s.done = true;
                }
                true
            }
            WM_LBUTTONUP => {
                match if inside { spot_at(s, x, y) } else { None } {
                    Some(Spot::Up) => go(s, -1),
                    Some(Spot::Down) => go(s, 1),
                    Some(Spot::Month) => go_today(s),
                    Some(Spot::Notifications) => {
                        s.open_notifications = true;
                        s.done = true;
                    }
                    _ => {}
                }
                true
            }
            WM_MOUSEWHEEL => {
                let notches = ((wp.0 >> 16) & 0xffff) as i16 as i32;
                if notches != 0 {
                    go(s, if notches > 0 { -1 } else { 1 });
                }
                true
            }
            WM_KEYDOWN => {
                match VIRTUAL_KEY(wp.0 as u16) {
                    VK_ESCAPE => s.done = true,
                    VK_UP | VK_LEFT | VK_PRIOR => go(s, -1),
                    VK_DOWN | VK_RIGHT | VK_NEXT => go(s, 1),
                    VK_HOME => go_today(s),
                    _ => {}
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekdays_match_known_dates() {
        // 0 = Monday ... 6 = Sunday.
        assert_eq!(weekday(2026, 12, 1), 1); // a Tuesday
        assert_eq!(weekday(2026, 12, 12), 5); // a Saturday
        assert_eq!(weekday(2000, 1, 1), 5); // a Saturday
        assert_eq!(weekday(2024, 2, 29), 3); // a Thursday
        assert_eq!(weekday(1970, 1, 1), 3); // a Thursday
    }

    #[test]
    fn month_lengths_follow_leap_years() {
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(2026, 4), 30);
    }

    #[test]
    fn months_shift_across_years() {
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(shift_month(2026, 6, -18), (2024, 12));
    }
}
