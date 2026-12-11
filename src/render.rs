//! Direct2D drawing into a DIB, pushed to a per-pixel-alpha layered window with
//! UpdateLayeredWindow. Transparent pixels are click-through, so the dock window can span the
//! whole monitor width and only the dock itself catches the mouse.
//!
//! Icons: apps come from the shell image factory (`shell:AppsFolder\<AUMID>` or the exe),
//! which returns the same icon the Start menu shows, packaged apps included. Tray icons are
//! HICONs converted through WIC.

use std::collections::HashMap;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY};
use windows::Win32::UI::WindowsAndMessaging::{HICON, ULW_ALPHA, UpdateLayeredWindow};
use windows::core::{Interface, PCWSTR, Result, w};
use windows_numerics::Vector2;

use crate::util::wide;

#[derive(Clone, Copy)]
pub struct Color(pub f32, pub f32, pub f32, pub f32);

impl Color {
    fn d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F { r: self.0, g: self.1, b: self.2, a: self.3 }
    }
}

pub fn rf(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

pub struct Renderer {
    factory: ID2D1Factory,
    dwrite: IDWriteFactory,
    wic: IWICImagingFactory,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    mem_dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    pub w: i32,
    pub h: i32,
    formats: HashMap<(u32, bool, u8), IDWriteTextFormat>,
    bitmaps: HashMap<String, Option<ID2D1Bitmap>>,
}

impl Renderer {
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let (rt, brush) = Self::make_target(&factory)?;
            let mem_dc = CreateCompatibleDC(None);
            Ok(Renderer {
                factory,
                dwrite,
                wic,
                rt,
                brush,
                mem_dc,
                dib: HBITMAP::default(),
                old: HGDIOBJ::default(),
                w: 0,
                h: 0,
                formats: HashMap::new(),
                bitmaps: HashMap::new(),
            })
        }
    }

    fn make_target(factory: &ID2D1Factory) -> Result<(ID2D1DCRenderTarget, ID2D1SolidColorBrush)> {
        unsafe {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let rt = factory.CreateDCRenderTarget(&props)?;
            // Grayscale AA: ClearType needs an opaque background and fringes on transparency.
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = rt.CreateSolidColorBrush(&Color(1.0, 1.0, 1.0, 1.0).d2d(), None)?;
            Ok((rt, brush))
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if w == self.w && h == self.h {
            return;
        }
        unsafe {
            if !self.dib.is_invalid() {
                SelectObject(self.mem_dc, self.old);
                let _ = DeleteObject(self.dib.into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            self.dib = CreateDIBSection(Some(self.mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
            self.old = SelectObject(self.mem_dc, self.dib.into());
        }
        self.w = w;
        self.h = h;
    }

    pub fn begin(&mut self) {
        unsafe {
            let r = RECT { left: 0, top: 0, right: self.w, bottom: self.h };
            let _ = self.rt.BindDC(self.mem_dc, &r);
            self.rt.BeginDraw();
            self.rt.Clear(Some(&Color(0.0, 0.0, 0.0, 0.0).d2d()));
        }
    }

    /// Ends the frame and pushes it to the layered window at `pos` (screen coordinates).
    pub fn present(&mut self, hwnd: HWND, pos: POINT) {
        unsafe {
            if let Err(e) = self.rt.EndDraw(None, None) {
                crate::log!("render: EndDraw failed ({e}), recreating render target");
                if let Ok((rt, brush)) = Self::make_target(&self.factory) {
                    self.rt = rt;
                    self.brush = brush;
                    self.bitmaps.clear();
                }
                return;
            }
            let size = SIZE { cx: self.w, cy: self.h };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            let _ = UpdateLayeredWindow(hwnd, None, Some(&pos), Some(&size), Some(self.mem_dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
        }
    }

    pub fn fill_round(&self, r: D2D_RECT_F, radius: f32, c: Color) {
        unsafe {
            self.brush.SetColor(&c.d2d());
            self.rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &self.brush);
        }
    }

    pub fn stroke_round(&self, r: D2D_RECT_F, radius: f32, c: Color, width: f32) {
        unsafe {
            self.brush.SetColor(&c.d2d());
            self.rt.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &self.brush, width, None);
        }
    }

    pub fn fill_rect(&self, r: D2D_RECT_F, c: Color) {
        unsafe {
            self.brush.SetColor(&c.d2d());
            self.rt.FillRectangle(&r, &self.brush);
        }
    }

    pub fn fill_circle(&self, x: f32, y: f32, radius: f32, c: Color) {
        unsafe {
            self.brush.SetColor(&c.d2d());
            self.rt.FillEllipse(&D2D1_ELLIPSE { point: Vector2 { X: x, Y: y }, radiusX: radius, radiusY: radius }, &self.brush);
        }
    }

    fn format(&mut self, size: f32, bold: bool, font: u8) -> Option<IDWriteTextFormat> {
        let key = ((size * 10.0) as u32, bold, font);
        if let Some(f) = self.formats.get(&key) {
            return Some(f.clone());
        }
        unsafe {
            let family = match font {
                1 => w!("Segoe Fluent Icons"),
                _ => w!("Segoe UI Variable Text"),
            };
            let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            let f = self
                .dwrite
                .CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!(""))
                .ok()?;
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            if let Ok(sign) = self.dwrite.CreateEllipsisTrimmingSign(&f) {
                let _ = f.SetTrimming(&trimming, &sign);
            }
            self.formats.insert(key, f.clone());
            Some(f)
        }
    }

    /// Width of a single line of text in pixels.
    pub fn measure(&mut self, text: &str, size: f32, bold: bool) -> f32 {
        let Some(f) = self.format(size, bold, 0) else { return 0.0 };
        let t: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let Ok(layout) = self.dwrite.CreateTextLayout(&t, &f, 10000.0, 1000.0) else { return 0.0 };
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut m).is_ok() { m.widthIncludingTrailingWhitespace } else { 0.0 }
        }
    }

    /// Centered single-line text (font 0 = Segoe UI Variable, 1 = Segoe Fluent Icons).
    pub fn text(&mut self, text: &str, r: D2D_RECT_F, size: f32, bold: bool, font: u8, c: Color) {
        let Some(f) = self.format(size, bold, font) else { return };
        let t: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            self.brush.SetColor(&c.d2d());
            self.rt.DrawText(&t, &f, &r, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    pub fn bitmap(&self, key: &str) -> Option<ID2D1Bitmap> {
        self.bitmaps.get(key).cloned().flatten()
    }

    pub fn has_bitmap(&self, key: &str) -> bool {
        self.bitmaps.contains_key(key)
    }

    pub fn draw_bitmap(&self, bmp: &ID2D1Bitmap, r: D2D_RECT_F, opacity: f32) {
        unsafe {
            self.rt.DrawBitmap(bmp, Some(&r), opacity, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
    }

    pub fn forget_bitmaps_with_prefix(&mut self, prefix: &str) {
        self.bitmaps.retain(|k, _| !k.starts_with(prefix));
    }

    /// Loads an app icon through the shell: `shell:AppsFolder\<AUMID>` or an exe/lnk path.
    pub fn load_shell_icon(&mut self, key: &str, parse_name: &str, px: i32) -> bool {
        let bmp = (|| unsafe {
            let p = wide(parse_name);
            let factory: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(p.as_ptr()), None).ok()?;
            let hbmp = factory.GetImage(SIZE { cx: px, cy: px }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK).ok()?;
            let wb = self.wic.CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUseAlpha).ok();
            let _ = DeleteObject(hbmp.into());
            self.wic_to_d2d(&wb?.cast().ok()?)
        })();
        let ok = bmp.is_some();
        self.bitmaps.insert(key.to_string(), bmp);
        ok
    }

    pub fn load_hicon(&mut self, key: &str, icon: HICON) -> bool {
        let bmp = (|| unsafe {
            let wb = self.wic.CreateBitmapFromHICON(icon).ok()?;
            self.wic_to_d2d(&wb.cast().ok()?)
        })();
        let ok = bmp.is_some();
        self.bitmaps.insert(key.to_string(), bmp);
        ok
    }

    pub fn mark_missing(&mut self, key: &str) {
        self.bitmaps.insert(key.to_string(), None);
    }

    /// Converts to BGRA, fixes up the alpha channel and uploads premultiplied pixels.
    /// Shell bitmaps come either straight or premultiplied, and old-style icons may have
    /// an all-zero alpha channel; both are detected from the pixels.
    unsafe fn wic_to_d2d(&self, src: &IWICBitmapSource) -> Option<ID2D1Bitmap> {
        unsafe {
            let conv = self.wic.CreateFormatConverter().ok()?;
            conv.Initialize(src, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
            let (mut w, mut h) = (0u32, 0u32);
            conv.GetSize(&mut w, &mut h).ok()?;
            if w == 0 || h == 0 {
                return None;
            }
            let stride = w * 4;
            let mut px = vec![0u8; (stride * h) as usize];
            conv.CopyPixels(std::ptr::null(), stride, &mut px).ok()?;
            let any_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
            let straight = px.chunks_exact(4).any(|p| p[0].max(p[1]).max(p[2]) > p[3]);
            for p in px.chunks_exact_mut(4) {
                if !any_alpha {
                    p[3] = 255;
                } else if straight {
                    let a = p[3] as u32;
                    p[0] = ((p[0] as u32 * a + 127) / 255) as u8;
                    p[1] = ((p[1] as u32 * a + 127) / 255) as u8;
                    p[2] = ((p[2] as u32 * a + 127) / 255) as u8;
                }
            }
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            self.rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as _), stride, &props).ok()
        }
    }
}
