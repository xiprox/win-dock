//! Dropping onto the dock: shortcuts, programs and apps (from Explorer, the desktop, or
//! Start's All apps list) are pinned where they're dropped. While the drag moves along the
//! dock the pinned icons make room for it (dock.rs), and the drag image says "Pin to Dock".
//!
//! Shell drags carry shell items (CFSTR_SHELLIDLIST), so the shell turns any of them into
//! items for us, AppsFolder entries included.

use std::cell::RefCell;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{HWND, POINT, POINTL};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{
    CFSTR_DROPDESCRIPTION, CLSID_DragDropHelper, DROPDESCRIPTION, DROPIMAGE_INVALID, DROPIMAGE_LINK, DROPIMAGETYPE, IDropTargetHelper,
    IShellItemArray, SHCreateShellItemArrayFromDataObject,
};
use windows_core::{Ref, Result, implement};

use crate::log;

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    /// Draws the source's drag image over our window (and the "Pin to Dock" caption).
    helper: Option<IDropTargetHelper>,
    /// What the current drag would pin, and its data object (for the caption).
    entries: RefCell<Vec<String>>,
    data: RefCell<Option<IDataObject>>,
}

/// Pinnable: AppsFolder apps, shortcuts (.lnk, .url) and programs.
fn pinnable(entry: &str) -> bool {
    let l = entry.to_lowercase();
    l.starts_with("app:") || l.ends_with(".lnk") || l.ends_with(".exe") || l.ends_with(".url")
}

fn entries_of(data: &IDataObject) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(items) = SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(data) else { return out };
        let n = items.GetCount().unwrap_or(0);
        for i in 0..n {
            if let Ok(item) = items.GetItemAt(i) {
                if let Some(e) = crate::pins::entry_from_item(&item) {
                    if pinnable(&e) && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&e)) {
                        out.push(e);
                    }
                }
            }
        }
    }
    out
}

/// The effect we ask for: a link, as the taskbar does (or a copy, if that's all the source
/// offers); nothing if the drag carries nothing pinnable.
fn effect_for(allowed: DROPEFFECT, ok: bool) -> DROPEFFECT {
    if !ok {
        DROPEFFECT_NONE
    } else if allowed.0 & DROPEFFECT_LINK.0 != 0 {
        DROPEFFECT_LINK
    } else if allowed.0 & DROPEFFECT_COPY.0 != 0 {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}

/// Sets the caption under the drag image ("Pin to Dock"), or clears it.
fn set_description(data: &IDataObject, kind: DROPIMAGETYPE, message: &str, insert: &str) {
    unsafe {
        let cf = RegisterClipboardFormatW(CFSTR_DROPDESCRIPTION);
        if cf == 0 {
            return;
        }
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size_of::<DROPDESCRIPTION>()) else { return };
        let p = GlobalLock(mem) as *mut DROPDESCRIPTION;
        if p.is_null() {
            return;
        }
        // (A packed struct: build it here, then copy it over in one unaligned write.)
        let fill = |s: &str| {
            let mut buf = [0u16; 260];
            for (i, c) in s.encode_utf16().take(259).enumerate() {
                buf[i] = c;
            }
            buf
        };
        let desc = DROPDESCRIPTION { r#type: kind, szMessage: fill(message), szInsert: fill(insert) };
        std::ptr::write_unaligned(p, desc);
        let _ = GlobalUnlock(mem);
        let fmt = FORMATETC { cfFormat: cf as u16, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
        let medium = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: mem }, pUnkForRelease: ManuallyDrop::new(None) };
        // With fRelease the data object owns the memory from here on.
        let _ = data.SetData(&fmt, &medium, true);
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<'_, IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let data = data.cloned();
        let entries = data.as_ref().map(entries_of).unwrap_or_default();
        let ok = !entries.is_empty() && crate::dock::pin_drag_over(pt.x, pt.y);
        log!("drop: drag entered with {} pinnable item(s)", entries.len());
        unsafe {
            let e = effect_for(*effect, ok);
            *effect = e;
            if let Some(d) = &data {
                if ok {
                    set_description(d, DROPIMAGE_LINK, "Pin to %1", "Dock");
                }
                if let Some(h) = &self.helper {
                    let _ = h.DragEnter(self.hwnd, d, &POINT { x: pt.x, y: pt.y }, e);
                }
            }
        }
        *self.entries.borrow_mut() = entries;
        *self.data.borrow_mut() = data;
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let ok = !self.entries.borrow().is_empty() && crate::dock::pin_drag_over(pt.x, pt.y);
        unsafe {
            let e = effect_for(*effect, ok);
            *effect = e;
            if let Some(h) = &self.helper {
                let _ = h.DragOver(&POINT { x: pt.x, y: pt.y }, e);
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        crate::dock::pin_drag_leave();
        if let Some(d) = self.data.borrow_mut().take() {
            set_description(&d, DROPIMAGE_INVALID, "", "");
        }
        self.entries.borrow_mut().clear();
        if let Some(h) = &self.helper {
            unsafe {
                let _ = h.DragLeave();
            }
        }
        Ok(())
    }

    fn Drop(&self, data: Ref<'_, IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let data = data.cloned();
        let mut entries = std::mem::take(&mut *self.entries.borrow_mut());
        if entries.is_empty() {
            entries = data.as_ref().map(entries_of).unwrap_or_default();
        }
        self.data.borrow_mut().take();
        unsafe {
            let e = effect_for(*effect, !entries.is_empty());
            *effect = e;
            if let (Some(h), Some(d)) = (&self.helper, &data) {
                let _ = h.Drop(d, &POINT { x: pt.x, y: pt.y }, e);
            }
        }
        if entries.is_empty() {
            crate::dock::pin_drag_leave();
        } else {
            log!("drop: pinning {entries:?}");
            crate::dock::pin_dropped(entries);
        }
        Ok(())
    }
}

/// Makes the dock window a drop target. The UI thread is STA already; OLE needs its own
/// initialisation on top for drag and drop.
pub fn register(hwnd: HWND) {
    unsafe {
        let _ = OleInitialize(None);
        let helper: Option<IDropTargetHelper> = CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok();
        let target: IDropTarget = Target { hwnd, helper, entries: RefCell::new(Vec::new()), data: RefCell::new(None) }.into();
        match RegisterDragDrop(hwnd, &target) {
            Ok(()) => log!("drop: the dock accepts drops"),
            Err(e) => log!("drop: RegisterDragDrop failed: {e}"),
        }
    }
}

pub fn revoke(hwnd: HWND) {
    unsafe {
        let _ = RevokeDragDrop(hwnd);
    }
}
