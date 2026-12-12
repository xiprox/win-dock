//! A small icon that follows the cursor while a tray icon is dragged between the dock and
//! the overflow pop-up (the drag crosses windows, so it needs a window of its own). The
//! window under the drag keeps the mouse capture, so the ghost never takes clicks.

use std::cell::RefCell;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;
use windows_numerics::{Vector2, Vector3};

use crate::gfx::Gfx;

struct Ghost {
    hwnd: HWND,
    size: i32,
    _target: DesktopWindowTarget,
}

thread_local! {
    static GHOST: RefCell<Option<Ghost>> = const { RefCell::new(None) };
    static REGISTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn show(g: &mut Gfx, icon: HICON, pt: POINT, scale: f32) {
    hide();
    let px = (24.0 * scale).round();
    let size = (px + 8.0) as i32;
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let hinst: HINSTANCE = hinst.into();
        if !REGISTERED.get() {
            let wc = WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("RustDockGhost"), ..Default::default() };
            RegisterClassExW(&wc);
            REGISTERED.set(true);
        }
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            w!("RustDockGhost"),
            None,
            WS_POPUP,
            pt.x - size / 2,
            pt.y - size / 2,
            size,
            size,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            return;
        };
        let Ok((target, root)) = g.target(hwnd) else {
            let _ = DestroyWindow(hwnd);
            return;
        };
        if let Some(surf) = g.hicon(icon, px) {
            if let Ok(v) = g.c.CreateSpriteVisual() {
                let _ = v.SetBrush(&surf.brush);
                let _ = v.SetSize(Vector2 { X: surf.w, Y: surf.h });
                let _ = v.SetOffset(Vector3 { X: 4.0, Y: 4.0, Z: 0.0 });
                let _ = v.SetOpacity(0.9);
                if let Ok(kids) = root.Children() {
                    let _ = kids.InsertAtTop(&v);
                }
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        GHOST.with(|gh| *gh.borrow_mut() = Some(Ghost { hwnd, size, _target: target }));
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

pub fn move_to(pt: POINT) {
    GHOST.with(|gh| {
        if let Some(g) = gh.borrow().as_ref() {
            unsafe {
                let _ = SetWindowPos(g.hwnd, Some(HWND_TOPMOST), pt.x - g.size / 2, pt.y - g.size / 2, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    });
}

pub fn hide() {
    if let Some(g) = GHOST.with(|gh| gh.borrow_mut().take()) {
        unsafe {
            let _ = DestroyWindow(g.hwnd);
        }
    }
}
