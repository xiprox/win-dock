//! Windows.UI.Composition plumbing: a compositor on the UI thread, Direct2D drawing into
//! composition surfaces (text through DirectWrite, icons through the shell and WIC).
//!
//! Content (icons, text) is drawn once into a surface; everything that moves is a visual
//! property animated by the system compositor, off our thread.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use windows::Foundation::{Size, TimeSpan};
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::System::DispatcherQueueController;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    CompositionGraphicsDevice, CompositionLinearGradientBrush, CompositionMappingMode, CompositionSurfaceBrush, Compositor, ContainerVisual,
    CubicBezierEasingFunction,
};
use windows::Win32::Foundation::{E_FAIL, HMODULE, HWND, POINT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop, ICompositorInterop};
use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions};
use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY};
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::core::{Interface, PCWSTR, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::util::wide;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rgba(pub f32, pub f32, pub f32, pub f32);

impl Rgba {
    pub fn d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F { r: self.0, g: self.1, b: self.2, a: self.3 }
    }
    pub fn ui(self) -> windows::UI::Color {
        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        windows::UI::Color { A: c(self.3), R: c(self.0), G: c(self.1), B: c(self.2) }
    }
}

#[derive(Clone)]
pub struct Surface {
    pub brush: CompositionSurfaceBrush,
    pub w: f32,
    pub h: f32,
}

pub struct TextLayout {
    layout: IDWriteTextLayout,
    pub w: f32,
    pub h: f32,
}

/// Hairline edges on the dock and every card: white at these alphas, top to bottom.
pub const EDGE_TOP: f32 = 0.08;
pub const EDGE_BOTTOM: f32 = 0.03;
/// Small labels and tooltips, drawn into one surface: a flat edge.
pub const EDGE_FLAT: f32 = 0.065;

pub fn ts(ms: f32) -> TimeSpan {
    TimeSpan { Duration: (ms * 10_000.0) as i64 }
}

pub fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

/// Cheap to clone (COM references): menus borrow a copy while the dock state is free.
#[derive(Clone)]
pub struct Gfx {
    pub c: Compositor,
    queue: DispatcherQueueController,
    gdev: CompositionGraphicsDevice,
    dwrite: IDWriteFactory,
    wic: IWICImagingFactory,
    formats: HashMap<(u32, bool, u8), IDWriteTextFormat>,
    /// Fast start, soft landing: the curve for every "move/resize/fade" in the dock.
    pub ease: CubicBezierEasingFunction,
}

fn create_d3d(kind: D3D_DRIVER_TYPE) -> Result<ID3D11Device> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            kind,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    device.ok_or_else(|| windows::core::Error::from(E_FAIL))
}

impl Gfx {
    pub fn new() -> Result<Self> {
        unsafe {
            // The compositor needs a DispatcherQueue on this thread; our GetMessage loop
            // pumps it.
            let queue = CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })?;
            let c = Compositor::new()?;
            let d3d = create_d3d(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create_d3d(D3D_DRIVER_TYPE_WARP))?;
            let dxgi: IDXGIDevice = d3d.cast()?;
            let d2d = D2D1CreateDevice(&dxgi, None)?;
            let gdev = c.cast::<ICompositorInterop>()?.CreateGraphicsDevice(&d2d)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let ease = c.CreateCubicBezierEasingFunction(Vector2 { X: 0.2, Y: 0.85 }, Vector2 { X: 0.25, Y: 1.0 })?;
            Ok(Gfx { c, queue, gdev, dwrite, wic, formats: HashMap::new(), ease })
        }
    }

    /// The dispatcher queue fail-fasts the process (coremessaging.dll, 0xE0464645) if the
    /// thread exits while it is still running, so shut it down and pump until it's done.
    pub fn shutdown(&self) {
        use windows_future::AsyncStatus;
        use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};
        let Ok(op) = self.queue.ShutdownQueueAsync() else { return };
        let start = std::time::Instant::now();
        while op.Status().map(|s| s == AsyncStatus::Started).unwrap_or(false) && start.elapsed().as_millis() < 2000 {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Hooks a window up to the compositor. The window should have WS_EX_NOREDIRECTIONBITMAP:
    /// then anything without a visual is see-through.
    pub fn target(&self, hwnd: HWND) -> Result<(DesktopWindowTarget, ContainerVisual)> {
        let t = unsafe { self.c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)? };
        let root = self.c.CreateContainerVisual()?;
        t.SetRoot(&root)?;
        Ok((t, root))
    }

    /// Like `target`, but the visuals render *below* the window's own content. DWM window
    /// thumbnails count as that content, so a card drawn this way sits underneath them.
    pub fn target_below(&self, hwnd: HWND) -> Result<(DesktopWindowTarget, ContainerVisual)> {
        let t = unsafe { self.c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, false)? };
        let root = self.c.CreateContainerVisual()?;
        t.SetRoot(&root)?;
        Ok((t, root))
    }

    /// The brush for a hairline edge: white, a little stronger at the top than at the
    /// bottom (light from above), so it reads as the shape's edge rather than an outline.
    /// `height` is the shape's height in the brush's (shape visual's) coordinates.
    pub fn edge_brush(&self, top: f32, bottom: f32, height: f32) -> Result<CompositionLinearGradientBrush> {
        let b = self.c.CreateLinearGradientBrush()?;
        b.SetMappingMode(CompositionMappingMode::Absolute)?;
        b.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
        b.SetEndPoint(Vector2 { X: 0.0, Y: height.max(1.0) })?;
        let stops = b.ColorStops()?;
        stops.Append(&self.c.CreateColorGradientStopWithOffsetAndColor(0.0, Rgba(1.0, 1.0, 1.0, top).ui())?)?;
        stops.Append(&self.c.CreateColorGradientStopWithOffsetAndColor(1.0, Rgba(1.0, 1.0, 1.0, bottom).ui())?)?;
        Ok(b)
    }

    /// A w×h surface drawn once with Direct2D.
    pub fn surface(&self, w: f32, h: f32, draw: impl FnOnce(&ID2D1DeviceContext)) -> Option<Surface> {
        let (wi, hi) = (w.ceil().max(1.0), h.ceil().max(1.0));
        let surf = self
            .gdev
            .CreateDrawingSurface(Size { Width: wi, Height: hi }, DirectXPixelFormat::B8G8R8A8UIntNormalized, DirectXAlphaMode::Premultiplied)
            .ok()?;
        let interop: ICompositionDrawingSurfaceInterop = surf.cast().ok()?;
        unsafe {
            let mut off = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut off).ok()?;
            // The surface may live inside a shared atlas: stay inside our update rect.
            dc.SetTransform(&Matrix3x2::translation(off.x as f32, off.y as f32));
            dc.PushAxisAlignedClip(&rect(0.0, 0.0, wi, hi), D2D1_ANTIALIAS_MODE_ALIASED);
            dc.Clear(Some(&Rgba(0.0, 0.0, 0.0, 0.0).d2d()));
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            draw(&dc);
            dc.PopAxisAlignedClip();
            interop.EndDraw().ok()?;
        }
        let brush = self.c.CreateSurfaceBrushWithSurface(&surf).ok()?;
        Some(Surface { brush, w: wi, h: hi })
    }

    fn format(&mut self, size: f32, bold: bool, font: u8) -> Option<IDWriteTextFormat> {
        let key = ((size * 10.0) as u32, bold, font);
        if let Some(f) = self.formats.get(&key) {
            return Some(f.clone());
        }
        unsafe {
            let family = if font == 1 { w!("Segoe Fluent Icons") } else { w!("Segoe UI Variable Text") };
            let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            let f = self
                .dwrite
                .CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!(""))
                .ok()?;
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            self.formats.insert(key, f.clone());
            Some(f)
        }
    }

    /// A single line of text, measured. `max_w` truncates with an ellipsis.
    pub fn layout(&mut self, text: &str, size: f32, bold: bool, font: u8, max_w: f32) -> Option<TextLayout> {
        let f = self.format(size, bold, font)?;
        let t: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let layout = self.dwrite.CreateTextLayout(&t, &f, max_w, size * 3.0).ok()?;
            let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            if let Ok(sign) = self.dwrite.CreateEllipsisTrimmingSign(&layout) {
                let _ = layout.SetTrimming(&trimming, &sign);
            }
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m).ok()?;
            Some(TextLayout { layout, w: m.widthIncludingTrailingWhitespace.min(max_w).ceil(), h: m.height.ceil() })
        }
    }

    pub fn draw_layout(dc: &ID2D1DeviceContext, l: &TextLayout, x: f32, y: f32, color: Rgba) {
        unsafe {
            if let Ok(brush) = dc.CreateSolidColorBrush(&color.d2d(), None) {
                dc.DrawTextLayout(Vector2 { X: x, Y: y }, &l.layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
        }
    }

    pub fn text(&mut self, text: &str, size: f32, bold: bool, font: u8, color: Rgba) -> Option<Surface> {
        let l = self.layout(text, size, bold, font, 4000.0)?;
        self.surface(l.w + 2.0, l.h, |dc| Self::draw_layout(dc, &l, 1.0, 0.0, color))
    }

    pub fn fill_round(dc: &ID2D1DeviceContext, r: D2D_RECT_F, radius: f32, c: Rgba) {
        unsafe {
            if let Ok(b) = dc.CreateSolidColorBrush(&c.d2d(), None) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &b);
            }
        }
    }

    pub fn stroke_round(dc: &ID2D1DeviceContext, r: D2D_RECT_F, radius: f32, c: Rgba, width: f32) {
        unsafe {
            if let Ok(b) = dc.CreateSolidColorBrush(&c.d2d(), None) {
                dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &b, width, None);
            }
        }
    }

    pub fn fill_rect(dc: &ID2D1DeviceContext, r: D2D_RECT_F, c: Rgba) {
        unsafe {
            if let Ok(b) = dc.CreateSolidColorBrush(&c.d2d(), None) {
                dc.FillRectangle(&r, &b);
            }
        }
    }

    /// App icon through the shell (`shell:AppsFolder\<AUMID>` or an exe/lnk path): the
    /// same image Start shows, packaged apps included. Drawn at `px`×`px`.
    pub fn shell_icon(&self, parse_name: &str, px: f32) -> Option<Surface> {
        let (pixels, w, h) = shell_icon_pixels(&self.wic, parse_name, px)?;
        self.pixels_surface(&pixels, w, h, px)
    }

    /// A surface from pixels `shell_icon_pixels` read (on another thread, say).
    pub fn icon_from_pixels(&self, pixels: &[u8], w: u32, h: u32, px: f32) -> Option<Surface> {
        self.pixels_surface(pixels, w, h, px)
    }

    pub fn hicon(&self, icon: HICON, px: f32) -> Option<Surface> {
        unsafe {
            let wb = self.wic.CreateBitmapFromHICON(icon).ok()?;
            let (pixels, w, h) = wic_pixels(&self.wic, &wb.cast().ok()?)?;
            self.pixels_surface(&pixels, w, h, px)
        }
    }

    fn pixels_surface(&self, pixels: &[u8], w: u32, h: u32, px: f32) -> Option<Surface> {
        self.surface(px, px, |dc| unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: ManuallyDrop::new(None),
            };
            if let Ok(bmp) = dc.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(pixels.as_ptr() as _), w * 4, &props) {
                // Fit, keeping the aspect ratio.
                let k = (px / w as f32).min(px / h as f32);
                let (dw, dh) = (w as f32 * k, h as f32 * k);
                let (x, y) = ((px - dw) / 2.0, (px - dh) / 2.0);
                dc.DrawBitmap(&bmp, Some(&rect(x, y, x + dw, y + dh)), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            }
        })
    }

}

/// A WIC factory for a thread of its own (`shell_icon_pixels` off the UI thread).
pub fn wic_factory() -> Option<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok() }
}

/// An app's icon through the shell, as premultiplied BGRA pixels (at least `px` square).
/// The slow part of `Gfx::shell_icon`, which any thread with COM can do.
pub fn shell_icon_pixels(wic: &IWICImagingFactory, parse_name: &str, px: f32) -> Option<(Vec<u8>, u32, u32)> {
    unsafe {
        let p = wide(parse_name);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(p.as_ptr()), None).ok()?;
        let ask = px.ceil() as i32;
        let hbmp = factory.GetImage(SIZE { cx: ask, cy: ask }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK).ok()?;
        let wb = wic.CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUseAlpha).ok();
        let _ = DeleteObject(hbmp.into());
        wic_pixels(wic, &wb?.cast().ok()?)
    }
}

/// BGRA pixels, premultiplied. Shell bitmaps come either straight or premultiplied and old
/// icons can have an all-zero alpha channel; both are detected from the data.
fn wic_pixels(wic: &IWICImagingFactory, src: &IWICBitmapSource) -> Option<(Vec<u8>, u32, u32)> {
    {
        unsafe {
            let conv = wic.CreateFormatConverter().ok()?;
            conv.Initialize(src, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
            let (mut w, mut h) = (0u32, 0u32);
            conv.GetSize(&mut w, &mut h).ok()?;
            if w == 0 || h == 0 {
                return None;
            }
            let mut px = vec![0u8; (w * h * 4) as usize];
            conv.CopyPixels(std::ptr::null(), w * 4, &mut px).ok()?;
            let any_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
            let straight = px.chunks_exact(4).any(|p| p[0].max(p[1]).max(p[2]) > p[3]);
            for p in px.chunks_exact_mut(4) {
                if !any_alpha {
                    p[3] = 255;
                } else if straight {
                    let a = p[3] as u32;
                    for c in &mut p[..3] {
                        *c = ((*c as u32 * a + 127) / 255) as u8;
                    }
                }
            }
            Some((px, w, h))
        }
    }
}
