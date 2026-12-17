//! The dock's visual tree. dock.rs describes what should be on screen as a list of
//! `ItemSpec`s; `Scene::sync` diffs that against the live visuals and animates the
//! differences. Every animation runs in the system compositor, so it stays smooth even
//! while our thread is busy talking to explorer.
//!
//! Hover feedback is deliberately crisp: the hovered icon grows quickly (its direct
//! neighbours only a touch), and highlights and labels snap to the hovered item. A
//! continuous cursor-following fisheye was tried first and felt imprecise, like lag.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::core::{Result, h};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::{Gfx, Rgba, Surface, rect, ts};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Indicator {
    None,
    Running,
    Active,
    Attention,
    Elsewhere,
    Hung,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Content {
    /// `unit`: the scale the logo is drawn at (DPI times the dock size).
    Start { unit: f32 },
    App { sources: Vec<String>, hicon: Option<isize>, letter: String },
    Tray { hicon: Option<isize> },
    Glyph { glyph: String, alpha: f32 },
    Text { text: String },
    /// `unread`: unread notifications, shown as an accent circle right of the text (0: none).
    Clock { time: String, date: String, unread: u32 },
    /// Start's search field: a magnifier and what's typed (a hint while empty), all of it
    /// highlighted when `selected` (Ctrl+A).
    Search { text: String, selected: bool },
    Sep,
}

/// Where the search field's text starts, and its size (logical pixels); dock.rs puts the caret
/// after the text with the same numbers.
pub const SEARCH_TEXT_X: f32 = 42.0;
pub const SEARCH_TEXT_SIZE: f32 = 14.0;

/// How long the bar takes to become Start's search bar, or the dock again.
const SWIFT_MS: f32 = 200.0;

pub struct ItemSpec {
    /// Stable identity across layouts (the same app keeps its visual and glides).
    pub id: String,
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
    pub content: Content,
    /// Changes whenever the pixels must be redrawn (icon changed, new time, new size).
    pub key: String,
    pub magnify: bool,
    pub indicator: Indicator,
    pub badge: Option<Badge>,
    /// An app's taskbar progress (ITaskbarList3): its TBPFLAG state (1 indeterminate,
    /// 2 normal, 4 error, 8 paused) and how far along, 0 to 1.
    pub progress: Option<(u32, f32)>,
}

/// A badge on an item: an app's overlay icon (ITaskbarList3::SetOverlayIcon, an HICON the
/// taskband owns), top right of the icon; or a count (the clock's unread notifications), an
/// accent circle right of the content. It pops in, bumps when it changes, and shrinks away.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Badge {
    Icon(isize),
    Count(u32),
    /// A small accent dot, top right (Start: an update is ready).
    Dot,
}

struct ItemVis {
    slot: ContainerVisual,
    sprite: SpriteVisual,
    badge: SpriteVisual,
    badge_key: Option<Badge>,
    progress: ContainerVisual,
    progress_geom: CompositionRoundedRectangleGeometry,
    progress_fill: SpriteVisual,
    /// What the progress bar shows: (state, value in thousandths).
    progress_key: Option<(u32, u16)>,
    dot: SpriteVisual,
    dot_geom: CompositionRoundedRectangleGeometry,
    key: String,
    size: (f32, f32),
    magnify: bool,
    scale_target: f32,
    indicator: Indicator,
    /// Where sprite and indicator normally sit inside the slot (a drag offsets them).
    sprite_base: Vector3,
    dot_base: Vector3,
}

pub struct Scene {
    pub g: Gfx,
    scale: f32,
    _target: DesktopWindowTarget,
    backdrop: SpriteVisual,
    tint: ShapeVisual,
    ambient: AmbientLight,
    light: PointLight,
    light_on: bool,
    items_root: ContainerVisual,
    slide: ContainerVisual,
    hidden: bool,
    /// Layout changes apply at once instead of gliding (while the dock is being resized).
    pub instant: bool,
    /// The next sync is the dock turning into Start's search bar or back: quicker, with the
    /// bar and the items moving in step.
    pub swift: bool,
    bar_geom: CompositionRoundedRectangleGeometry,
    border_geom: CompositionRoundedRectangleGeometry,
    edge: CompositionLinearGradientBrush,
    bar_known: bool,
    highlight: SpriteVisual,
    highlight_on: bool,
    /// The dragged icon's x (dock coordinates), read by its follow expression.
    drag_props: CompositionPropertySet,
    implicit: ImplicitAnimationCollection,
    items: HashMap<String, ItemVis>,
    surfaces: HashMap<String, Option<Surface>>,
    /// The graphics device (Gfx::generation) the surfaces were drawn with.
    drawn_with: u32,
    dying: Vec<(ContainerVisual, Instant)>,
    _ov_target: DesktopWindowTarget,
    /// The hover label: a small card like the pop-ups (blurred backdrop, tint, hairline
    /// edge) with the text on it, so a preview can grow out of it seamlessly.
    label: ContainerVisual,
    label_geom: CompositionRoundedRectangleGeometry,
    label_edge_geom: CompositionRoundedRectangleGeometry,
    label_edge: CompositionLinearGradientBrush,
    label_backdrop: SpriteVisual,
    label_tint: ShapeVisual,
    label_text_sprite: SpriteVisual,
    label_text: String,
    pub label_shown: bool,
    band_h: f32,
    /// The search field's text caret, blinking, above the items.
    caret: SpriteVisual,
    caret_at: Option<(f32, f32, f32)>,
}

/// A hover label's card size for text `tw`×`th` (the preview's label row uses the same).
pub fn label_size(tw: f32, th: f32, scale: f32) -> (f32, f32) {
    ((tw + 2.0 * (12.0 * scale).round()).round(), (th + 12.0 * scale).round())
}

fn enable_backdrop(hwnd: HWND) {
    unsafe {
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, &on as *const _ as _, 4);
        let corner = DWMWCP_DONOTROUND.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);
        // Stay on screen while a window is peeked at from a preview.
        let _ = DwmSetWindowAttribute(hwnd, windows::Win32::Graphics::Dwm::DWMWA_EXCLUDED_FROM_PEEK, &on as *const _ as _, 4);
    }
}

impl Scene {
    pub fn new(hwnd: HWND, overlay: HWND, scale: f32, band_h: f32) -> Result<Self> {
        let g = Gfx::new()?;
        let c = g.c.clone();
        enable_backdrop(hwnd);
        enable_backdrop(overlay);
        let (target, root) = g.target(hwnd)?;

        // The bar: the blurred desktop behind the window, clipped to a rounded rectangle,
        // with a translucent tint and a hairline border on top.
        let bar_geom = c.CreateRoundedRectangleGeometry()?;
        bar_geom.SetCornerRadius(Vector2 { X: 18.0 * scale, Y: 18.0 * scale })?;
        let backdrop = c.CreateSpriteVisual()?;
        backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
        backdrop.SetClip(&c.CreateGeometricClipWithGeometry(&bar_geom)?)?;
        let tint = c.CreateShapeVisual()?;
        let shape = c.CreateSpriteShapeWithGeometry(&bar_geom)?;
        shape.SetFillBrush(&c.CreateColorBrushWithColor(Rgba(0.09, 0.09, 0.11, 0.58).ui())?)?;
        tint.Shapes()?.Append(&shape)?;
        // The hairline border has its own outline, inset by half a pixel: a 1 px stroke
        // centred on a whole-pixel edge smears over two rows on the straight sides, which
        // made the rounded ends look brighter and thicker than the top and bottom.
        let border_geom = c.CreateRoundedRectangleGeometry()?;
        border_geom.SetCornerRadius(Vector2 { X: 18.0 * scale - 0.5, Y: 18.0 * scale - 0.5 })?;
        let border = c.CreateSpriteShapeWithGeometry(&border_geom)?;
        let edge = g.edge_brush(crate::gfx::EDGE_TOP, crate::gfx::EDGE_BOTTOM, 62.0 * scale)?;
        border.SetStrokeBrush(&edge)?;
        border.SetStrokeThickness(1.0)?;
        tint.Shapes()?.Append(&border)?;

        // One pill that snaps to the hovered tray/status item.
        let highlight = c.CreateSpriteVisual()?;
        highlight.SetBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.13).ui())?)?;
        highlight.SetOpacity(0.0)?;
        let hl_geom = c.CreateRoundedRectangleGeometry()?;
        hl_geom.SetCornerRadius(Vector2 { X: 7.0 * scale, Y: 7.0 * scale })?;
        let follow = c.CreateExpressionAnimationWithExpression(h!("v.Size"))?;
        follow.SetReferenceParameter(h!("v"), &highlight)?;
        hl_geom.StartAnimation(h!("Size"), &follow)?;
        highlight.SetClip(&c.CreateGeometricClipWithGeometry(&hl_geom)?)?;

        let items_root = c.CreateContainerVisual()?;
        // Everything on the bar rides on one container, which auto-hide slides off the
        // bottom of the screen.
        let slide = c.CreateContainerVisual()?;
        root.Children()?.InsertAtTop(&slide)?;
        let kids = slide.Children()?;
        kids.InsertAtTop(&backdrop)?;
        kids.InsertAtTop(&tint)?;
        kids.InsertAtTop(&highlight)?;
        kids.InsertAtTop(&items_root)?;
        // Items show only inside the bar: when it narrows (Start opening) or widens, its
        // edges cover and uncover them instead of icons fading outside it.
        items_root.SetClip(&c.CreateGeometricClipWithGeometry(&bar_geom)?)?;
        let caret = c.CreateSpriteVisual()?;
        caret.SetBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.95).ui())?)?;
        caret.SetOpacity(0.0)?;
        kids.InsertAtTop(&caret)?;

        // Light on the app icons: an ambient light keeps them at their normal brightness
        // (a lit visual is otherwise dark wherever no light reaches), and a point light
        // hovering just above the hovered icon adds a soft, physically falling-off
        // highlight on the icon's own pixels. Icons join both lights' targets in sync().
        let ambient = c.CreateAmbientLight()?;
        ambient.SetColor(Rgba(1.0, 1.0, 1.0, 1.0).ui())?;
        ambient.SetIntensity(1.0)?;
        let light = c.CreatePointLight()?;
        light.SetColor(Rgba(1.0, 0.98, 0.95, 1.0).ui())?;
        light.SetCoordinateSpace(&items_root)?;
        let z = 30.0 * scale;
        light.SetOffset(Vector3 { X: -10000.0, Y: 0.0, Z: z })?;
        light.SetConstantAttenuation(1.0)?;
        light.SetLinearAttenuation(0.0)?;
        light.SetQuadraticAttenuation(0.0)?;
        // Full strength straight below the light, gone ~40 px to the side.
        light.SetMinAttenuationCutoff(z)?;
        light.SetMaxAttenuationCutoff(50.0 * scale)?;
        light.SetIntensity(0.0)?;

        let drag_props = c.CreatePropertySet()?;
        drag_props.InsertScalar(h!("X"), 0.0)?;

        // Any Offset change on an item slot glides instead of jumping.
        let implicit = c.CreateImplicitAnimationCollection()?;
        let glide = c.CreateVector3KeyFrameAnimation()?;
        glide.InsertExpressionKeyFrameWithEasingFunction(1.0, h!("this.FinalValue"), &g.ease)?;
        glide.SetDuration(ts(260.0))?;
        glide.SetTarget(h!("Offset"))?;
        implicit.Insert(h!("Offset"), &glide)?;

        let (ov_target, ov_root) = g.target(overlay)?;
        let label = c.CreateContainerVisual()?;
        label.SetOpacity(0.0)?;
        let label_geom = c.CreateRoundedRectangleGeometry()?;
        label_geom.SetCornerRadius(Vector2 { X: 8.0 * scale, Y: 8.0 * scale })?;
        let label_backdrop = c.CreateSpriteVisual()?;
        label_backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
        label_backdrop.SetClip(&c.CreateGeometricClipWithGeometry(&label_geom)?)?;
        label.Children()?.InsertAtTop(&label_backdrop)?;
        let label_tint = c.CreateShapeVisual()?;
        let fill = c.CreateSpriteShapeWithGeometry(&label_geom)?;
        fill.SetFillBrush(&c.CreateColorBrushWithColor(Rgba(0.12, 0.12, 0.14, 0.84).ui())?)?;
        label_tint.Shapes()?.Append(&fill)?;
        let label_edge_geom = c.CreateRoundedRectangleGeometry()?;
        label_edge_geom.SetOffset(Vector2 { X: 0.5, Y: 0.5 })?;
        label_edge_geom.SetCornerRadius(Vector2 { X: 8.0 * scale - 0.5, Y: 8.0 * scale - 0.5 })?;
        let label_edge = g.edge_brush(crate::gfx::EDGE_TOP, crate::gfx::EDGE_BOTTOM, 30.0 * scale)?;
        let stroke = c.CreateSpriteShapeWithGeometry(&label_edge_geom)?;
        stroke.SetStrokeBrush(&label_edge)?;
        stroke.SetStrokeThickness(1.0)?;
        label_tint.Shapes()?.Append(&stroke)?;
        label.Children()?.InsertAtTop(&label_tint)?;
        let label_text_sprite = c.CreateSpriteVisual()?;
        label.Children()?.InsertAtTop(&label_text_sprite)?;
        ov_root.Children()?.InsertAtTop(&label)?;

        Ok(Scene {
            g,
            scale,
            _target: target,
            backdrop,
            tint,
            ambient,
            light,
            light_on: false,
            items_root,
            slide,
            hidden: false,
            instant: false,
            swift: false,
            bar_geom,
            border_geom,
            edge,
            bar_known: false,
            highlight,
            highlight_on: false,
            drag_props,
            implicit,
            items: HashMap::new(),
            surfaces: HashMap::new(),
            drawn_with: 0,
            dying: Vec::new(),
            _ov_target: ov_target,
            label,
            label_geom,
            label_edge_geom,
            label_edge,
            label_backdrop,
            label_tint,
            label_text_sprite,
            label_text: String::new(),
            label_shown: false,
            band_h,
            caret,
            caret_at: None,
        })
    }

    /// Shows the search field's caret at (x, y), `h` tall, blinking (solid again after each
    /// move, so it's steady while typing), or hides it.
    pub fn set_caret(&mut self, at: Option<(f32, f32, f32)>) {
        if at == self.caret_at {
            return;
        }
        let was_shown = self.caret_at.is_some();
        self.caret_at = at;
        let _ = (|| -> Result<()> {
            let c = &self.g.c;
            match at {
                Some((x, y, h)) => {
                    let w = (1.5 * self.scale).round().max(1.0);
                    self.caret.SetOffset(Vector3 { X: x.round(), Y: y.round(), Z: 0.0 })?;
                    self.caret.SetSize(Vector2 { X: w, Y: h.round() })?;
                    let step = c.CreateLinearEasingFunction()?;
                    let blink = c.CreateScalarKeyFrameAnimation()?;
                    // Shown, then gone, 530 ms each (Windows' caret rate); a fade-in the
                    // first time it appears.
                    blink.InsertKeyFrameWithEasingFunction(0.0, if was_shown { 1.0 } else { 0.0 }, &step)?;
                    blink.InsertKeyFrameWithEasingFunction(0.08, 1.0, &step)?;
                    blink.InsertKeyFrameWithEasingFunction(0.5, 1.0, &step)?;
                    blink.InsertKeyFrameWithEasingFunction(0.53, 0.0, &step)?;
                    blink.InsertKeyFrameWithEasingFunction(0.97, 0.0, &step)?;
                    blink.InsertKeyFrameWithEasingFunction(1.0, 1.0, &step)?;
                    blink.SetDuration(ts(1060.0))?;
                    blink.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                    self.caret.StartAnimation(h!("Opacity"), &blink)?;
                }
                None => {
                    self.caret.StopAnimation(h!("Opacity"))?;
                    self.caret.SetOpacity(0.0)?;
                }
            }
            Ok(())
        })();
    }

    pub fn resize(&mut self, w: f32, h: f32) {
        let size = Vector2 { X: w, Y: h };
        let _ = self.backdrop.SetSize(size);
        let _ = self.tint.SetSize(size);
    }

    /// Auto-hide: slides the whole bar down by `distance` (off the screen) or back up.
    pub fn slide(&mut self, hidden: bool, distance: f32) {
        if hidden == self.hidden {
            return;
        }
        self.hidden = hidden;
        let _ = (|| -> Result<()> {
            let a = self.g.c.CreateVector3KeyFrameAnimation()?;
            let y = if hidden { distance } else { 0.0 };
            a.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 0.0, Y: y, Z: 0.0 }, &self.g.ease)?;
            a.SetDuration(ts(if hidden { 240.0 } else { 190.0 }))?;
            self.slide.StartAnimation(h!("Offset"), &a)
        })();
    }

    /// Puts the bar back up at once, without a slide (its window is hidden meanwhile).
    pub fn unslide(&mut self) {
        self.hidden = false;
        let _ = self.slide.StopAnimation(h!("Offset"));
        let _ = self.slide.SetOffset(Vector3 { X: 0.0, Y: 0.0, Z: 0.0 });
    }

    /// Moves the icon light to the cursor (None: dim it out).
    pub fn set_light(&mut self, at: Option<(f32, f32)>) {
        let _ = (|| -> Result<()> {
            match at {
                Some((x, y)) => {
                    let z = 30.0 * self.scale;
                    self.light.SetOffset(Vector3 { X: x, Y: y, Z: z })?;
                    if !self.light_on {
                        self.light_on = true;
                        self.light.StartAnimation(h!("Intensity"), &self.scalar(0.4, 120.0)?)?;
                    }
                }
                None => {
                    if self.light_on {
                        self.light_on = false;
                        self.light.StartAnimation(h!("Intensity"), &self.scalar(0.0, 200.0)?)?;
                    }
                }
            }
            Ok(())
        })();
    }

    pub fn set_scale(&mut self, scale: f32, band_h: f32) {
        self.scale = scale;
        self.band_h = band_h;
        self.surfaces.clear();
        for iv in self.items.values_mut() {
            iv.key.clear();
        }
        self.label_text.clear();
        let _ = self.bar_geom.SetCornerRadius(Vector2 { X: 18.0 * scale, Y: 18.0 * scale });
        let _ = self.border_geom.SetCornerRadius(Vector2 { X: 18.0 * scale - 0.5, Y: 18.0 * scale - 0.5 });
    }

    /// Whether the graphics device was replaced since the items were drawn, which leaves
    /// them blank until the next sync.
    pub fn is_stale(&self) -> bool {
        self.drawn_with != self.g.generation()
    }

    /// Has the next sync draw everything again.
    fn forget_drawn(&mut self) {
        self.drawn_with = self.g.generation();
        self.surfaces.clear();
        for iv in self.items.values_mut() {
            iv.key.clear();
            // The badge goes by the size.
            iv.size = (0.0, 0.0);
        }
        self.label_text.clear();
    }

    fn scalar(&self, to: f32, ms: f32) -> Result<ScalarKeyFrameAnimation> {
        let a = self.g.c.CreateScalarKeyFrameAnimation()?;
        a.InsertKeyFrameWithEasingFunction(1.0, to, &self.g.ease)?;
        a.SetDuration(ts(ms))?;
        Ok(a)
    }

    fn vec2(&self, to: Vector2, ms: f32) -> Result<Vector2KeyFrameAnimation> {
        let a = self.g.c.CreateVector2KeyFrameAnimation()?;
        a.InsertKeyFrameWithEasingFunction(1.0, to, &self.g.ease)?;
        a.SetDuration(ts(ms))?;
        Ok(a)
    }

    /// Brings the visual tree in line with `specs`. `bar` is the bar's rectangle.
    pub fn sync(&mut self, bar: (f32, f32, f32, f32), specs: &[ItemSpec]) {
        if let Err(e) = self.try_sync(bar, specs) {
            crate::log!("scene: sync failed: {e}");
        }
    }

    fn try_sync(&mut self, bar: (f32, f32, f32, f32), specs: &[ItemSpec]) -> Result<()> {
        if self.is_stale() {
            self.forget_drawn();
        }
        let c = self.g.c.clone();
        let off = Vector2 { X: bar.0, Y: bar.1 };
        let size = Vector2 { X: bar.2 - bar.0, Y: bar.3 - bar.1 };
        let b_off = Vector2 { X: off.X + 0.5, Y: off.Y + 0.5 };
        let b_size = Vector2 { X: size.X - 1.0, Y: size.Y - 1.0 };
        self.edge.SetStartPoint(Vector2 { X: 0.0, Y: bar.1 })?;
        self.edge.SetEndPoint(Vector2 { X: 0.0, Y: bar.3.max(bar.1 + 1.0) })?;
        if !self.bar_known || self.instant {
            for (g, o, s) in [(&self.bar_geom, off, size), (&self.border_geom, b_off, b_size)] {
                g.StopAnimation(h!("Offset"))?;
                g.StopAnimation(h!("Size"))?;
                g.SetOffset(o)?;
                g.SetSize(s)?;
            }
            self.bar_known = true;
        } else {
            let ms = if self.swift { SWIFT_MS } else { 260.0 };
            self.bar_geom.StartAnimation(h!("Offset"), &self.vec2(off, ms)?)?;
            self.bar_geom.StartAnimation(h!("Size"), &self.vec2(size, ms)?)?;
            self.border_geom.StartAnimation(h!("Offset"), &self.vec2(b_off, ms)?)?;
            self.border_geom.StartAnimation(h!("Size"), &self.vec2(b_size, ms)?)?;
        }
        let swift = std::mem::replace(&mut self.swift, false);

        let mut seen = HashSet::new();
        for spec in specs {
            seen.insert(spec.id.clone());
            let (w, hgt) = (spec.r - spec.l, spec.b - spec.t);
            if !self.items.contains_key(&spec.id) {
                let slot = c.CreateContainerVisual()?;
                slot.SetOffset(Vector3 { X: spec.l, Y: spec.t, Z: 0.0 })?;
                slot.SetOpacity(0.0)?;
                let sprite = c.CreateSpriteVisual()?;
                // The badge rides on the icon, so presses and drags carry it along.
                let badge = c.CreateSpriteVisual()?;
                badge.SetOpacity(0.0)?;
                sprite.Children()?.InsertAtTop(&badge)?;
                // The progress bar, across the icon's lower edge, under the badge: a dark
                // track with the fill on it, clipped to a pill.
                let progress = c.CreateContainerVisual()?;
                progress.SetOpacity(0.0)?;
                let progress_geom = c.CreateRoundedRectangleGeometry()?;
                progress.SetClip(&c.CreateGeometricClipWithGeometry(&progress_geom)?)?;
                let track = c.CreateSpriteVisual()?;
                track.SetBrush(&c.CreateColorBrushWithColor(Rgba(0.0, 0.0, 0.0, 0.6).ui())?)?;
                let size_follow = c.CreateExpressionAnimationWithExpression(h!("v.Size"))?;
                size_follow.SetReferenceParameter(h!("v"), &progress)?;
                track.StartAnimation(h!("Size"), &size_follow)?;
                progress_geom.StartAnimation(h!("Size"), &size_follow)?;
                let fill = c.CreateSpriteVisual()?;
                progress.Children()?.InsertAtTop(&track)?;
                progress.Children()?.InsertAtTop(&fill)?;
                sprite.Children()?.InsertAtBottom(&progress)?;
                let dot = c.CreateSpriteVisual()?;
                let dot_geom = c.CreateRoundedRectangleGeometry()?;
                dot.SetClip(&c.CreateGeometricClipWithGeometry(&dot_geom)?)?;
                dot.SetOpacity(0.0)?;
                slot.Children()?.InsertAtTop(&sprite)?;
                slot.Children()?.InsertAtTop(&dot)?;
                if spec.magnify {
                    // App icons are the only things the light touches.
                    self.ambient.Targets()?.Add(&sprite)?;
                    self.light.Targets()?.Add(&sprite)?;
                }
                self.items_root.Children()?.InsertAtTop(&slot)?;
                // Placed first, then made "glidey", so it doesn't fly in from the corner.
                slot.SetImplicitAnimations(&self.implicit)?;
                slot.StartAnimation(h!("Opacity"), &self.scalar(1.0, if swift { 180.0 } else { 220.0 })?)?;
                self.items.insert(
                    spec.id.clone(),
                    ItemVis {
                        slot,
                        sprite,
                        badge,
                        badge_key: None,
                        progress,
                        progress_geom,
                        progress_fill: fill,
                        progress_key: None,
                        dot,
                        dot_geom,
                        key: String::new(),
                        size: (0.0, 0.0),
                        magnify: false,
                        scale_target: 1.0,
                        indicator: Indicator::None,
                        sprite_base: Vector3 { X: 0.0, Y: 0.0, Z: 0.0 },
                        dot_base: Vector3 { X: 0.0, Y: 0.0, Z: 0.0 },
                    },
                );
            }
            {
                let slot = &self.items[&spec.id].slot;
                let to = Vector3 { X: spec.l, Y: spec.t, Z: 0.0 };
                if swift {
                    // In step with the bar: same length, same curve.
                    let a = c.CreateVector3KeyFrameAnimation()?;
                    a.InsertKeyFrameWithEasingFunction(1.0, to, &self.g.ease)?;
                    a.SetDuration(ts(SWIFT_MS))?;
                    slot.StartAnimation(h!("Offset"), &a)?;
                } else if self.instant {
                    // No glide: the slot follows the resize drag exactly.
                    slot.SetImplicitAnimations(None::<&ImplicitAnimationCollection>)?;
                    slot.StopAnimation(h!("Offset"))?;
                    slot.SetOffset(to)?;
                    slot.SetImplicitAnimations(&self.implicit)?;
                } else {
                    slot.SetOffset(to)?;
                }
            }

            let needs_content = {
                let iv = &self.items[&spec.id];
                iv.key != spec.key || iv.size != (w, hgt)
            };
            if needs_content {
                self.apply_content(spec, w, hgt)?;
            }

            self.sync_badge(spec, w, hgt)?;
            self.sync_progress(spec, w, hgt)?;

            let iv = self.items.get_mut(&spec.id).unwrap();
            let size_changed = iv.size != (w, hgt);
            iv.key = spec.key.clone();
            iv.size = (w, hgt);
            if !spec.magnify && iv.magnify {
                iv.sprite.StopAnimation(h!("Scale"))?;
                iv.sprite.SetScale(Vector3 { X: 1.0, Y: 1.0, Z: 1.0 })?;
                iv.scale_target = 1.0;
            }
            iv.magnify = spec.magnify;

            if iv.indicator != spec.indicator || size_changed {
                let s = self.scale;
                let (dw, dh, color, alpha) = match spec.indicator {
                    Indicator::None => (4.0 * s, 4.0 * s, Rgba(1.0, 1.0, 1.0, 1.0), 0.0),
                    Indicator::Running => (4.0 * s, 4.0 * s, Rgba(1.0, 1.0, 1.0, 1.0), 0.7),
                    Indicator::Active => (14.0 * s, 3.0 * s, Rgba(1.0, 1.0, 1.0, 1.0), 1.0),
                    Indicator::Attention => (6.0 * s, 6.0 * s, Rgba(1.0, 0.62, 0.12, 1.0), 1.0),
                    Indicator::Elsewhere => (4.0 * s, 4.0 * s, Rgba(1.0, 1.0, 1.0, 1.0), 0.3),
                    Indicator::Hung => (6.0 * s, 6.0 * s, Rgba(0.95, 0.25, 0.25, 1.0), 1.0),
                };
                let dsize = Vector2 { X: dw.round(), Y: dh.round() };
                iv.dot.SetBrush(&c.CreateColorBrushWithColor(color.ui())?)?;
                iv.dot.SetSize(dsize)?;
                iv.dot_geom.SetSize(dsize)?;
                iv.dot_geom.SetCornerRadius(Vector2 { X: dsize.Y / 2.0, Y: dsize.Y / 2.0 })?;
                iv.dot_base = Vector3 { X: ((w - dsize.X) / 2.0).round(), Y: hgt + (5.0 * s).round(), Z: 0.0 };
                iv.dot.SetOffset(iv.dot_base)?;
                let a = self.g.c.CreateScalarKeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(1.0, alpha, &self.g.ease)?;
                a.SetDuration(ts(200.0))?;
                iv.dot.StartAnimation(h!("Opacity"), &a)?;
                iv.indicator = spec.indicator;
            }
        }

        // Gone: fade out, then drop from the tree (see gc).
        let gone: Vec<String> = self.items.keys().filter(|k| !seen.contains(*k)).cloned().collect();
        for id in gone {
            if let Some(iv) = self.items.remove(&id) {
                if iv.magnify {
                    let _ = self.ambient.Targets()?.Remove(&iv.sprite);
                    let _ = self.light.Targets()?.Remove(&iv.sprite);
                }
                iv.slot.StartAnimation(h!("Opacity"), &self.scalar(0.0, if swift { 110.0 } else { 160.0 })?)?;
                self.dying.push((iv.slot, Instant::now()));
            }
        }
        Ok(())
    }

    fn apply_content(&mut self, spec: &ItemSpec, w: f32, hgt: f32) -> Result<()> {
        let c = self.g.c.clone();
        let sprite = self.items[&spec.id].sprite.clone();
        if spec.content == Content::Sep {
            sprite.SetBrush(&c.CreateColorBrushWithColor(Rgba(1.0, 1.0, 1.0, 0.2).ui())?)?;
            sprite.SetSize(Vector2 { X: w, Y: hgt })?;
            sprite.SetOffset(Vector3 { X: 0.0, Y: 0.0, Z: 0.0 })?;
            return Ok(());
        }
        let surface = self.content_surface(spec, w);
        if let Some(s) = surface {
            sprite.SetBrush(&s.brush)?;
            let (sw, sh) = match spec.content {
                // Icons fill their box (the surface is oversampled for magnification).
                Content::Start { .. } | Content::App { .. } => (w, hgt),
                Content::Tray { .. } => {
                    let t = (18.0 * self.scale).round();
                    (t, t)
                }
                _ => (s.w, s.h),
            };
            sprite.SetSize(Vector2 { X: sw, Y: sh })?;
            let base = Vector3 { X: ((w - sw) / 2.0).round(), Y: ((hgt - sh) / 2.0).round(), Z: 0.0 };
            sprite.SetOffset(base)?;
            if let Some(iv) = self.items.get_mut(&spec.id) {
                iv.sprite_base = base;
            }
            // Presses (and any scale) happen around the middle of the content.
            sprite.SetCenterPoint(Vector3 { X: sw / 2.0, Y: sh / 2.0, Z: 0.0 })?;
        }
        Ok(())
    }

    /// The accent circle (a pill for two or more digits) with a count, for the clock's badge.
    fn count_surface(&mut self, n: u32) -> Option<Surface> {
        let s = self.scale;
        let text = if n > 99 { "99+".to_string() } else { n.to_string() };
        let l = self.g.layout(&text, 10.5 * s, true, 0, 100.0)?;
        let bh = (18.0 * s).round();
        let bw = (l.w + 10.0 * s).round().max(bh);
        let accent = crate::mixer::accent();
        self.g.surface(bw, bh, |dc| {
            Gfx::fill_round(dc, rect(0.0, 0.0, bw, bh), bh / 2.0, accent);
            Gfx::draw_layout(dc, &l, ((bw - l.w) / 2.0).round(), ((bh - l.h) / 2.0).round(), Rgba(0.0, 0.0, 0.0, 0.9));
        })
    }

    /// Brings an item's badge in line with its spec: it pops in (a little past full size,
    /// then settles), bumps when its icon or count changes, and shrinks away when it goes.
    fn sync_badge(&mut self, spec: &ItemSpec, w: f32, hgt: f32) -> Result<()> {
        let (old, resized) = {
            let iv = &self.items[&spec.id];
            (iv.badge_key, iv.size != (w, hgt))
        };
        if old == spec.badge && !resized {
            return Ok(());
        }
        let c = self.g.c.clone();
        let ease = self.g.ease.clone();
        let placed = match spec.badge {
            Some(Badge::Icon(h)) => {
                let bs = (w * 0.45).round().max(12.0);
                self.g.hicon(HICON(h as _), bs).map(|s| (s, ((w - bs * 0.72).round(), (-bs * 0.28).round())))
            }
            Some(Badge::Dot) => {
                let d = (8.0 * self.scale).round();
                let accent = crate::mixer::accent();
                let ring = (1.5 * self.scale).round().max(1.0);
                // A dark ring keeps it apart from the logo's blue.
                self.g
                    .surface(d + ring * 2.0, d + ring * 2.0, |dc| {
                        let full = d + ring * 2.0;
                        Gfx::fill_round(dc, rect(0.0, 0.0, full, full), full / 2.0, Rgba(0.09, 0.09, 0.11, 0.9));
                        Gfx::fill_round(dc, rect(ring, ring, ring + d, ring + d), d / 2.0, accent);
                    })
                    .map(|s| {
                        let pos = ((w - s.w * 0.6).round(), (-s.h * 0.4).round());
                        (s, pos)
                    })
            }
            Some(Badge::Count(n)) => {
                // Right of the content, whose surface leaves room for it (Content::Clock).
                let sprite = self.items[&spec.id].sprite.Size()?;
                self.count_surface(n).map(|s| {
                    let pos = ((sprite.X - s.w).round(), ((sprite.Y - s.h) / 2.0).round());
                    (s, pos)
                })
            }
            None => None,
        };
        let iv = self.items.get_mut(&spec.id).unwrap();
        iv.badge_key = spec.badge;
        let badge = iv.badge.clone();
        let scale_to = |frames: &[(f32, f32)], ms: f32| -> Result<()> {
            let a = c.CreateVector3KeyFrameAnimation()?;
            for &(t, v) in frames {
                a.InsertKeyFrameWithEasingFunction(t, Vector3 { X: v, Y: v, Z: 1.0 }, &ease)?;
            }
            a.SetDuration(ts(ms))?;
            badge.StartAnimation(h!("Scale"), &a)
        };
        let fade_to = |to: f32, ms: f32| -> Result<()> {
            let a = c.CreateScalarKeyFrameAnimation()?;
            a.InsertKeyFrameWithEasingFunction(1.0, to, &ease)?;
            a.SetDuration(ts(ms))?;
            badge.StartAnimation(h!("Opacity"), &a)
        };
        match placed {
            Some((surf, (x, y))) => {
                badge.SetBrush(&surf.brush)?;
                badge.SetSize(Vector2 { X: surf.w, Y: surf.h })?;
                badge.SetOffset(Vector3 { X: x, Y: y, Z: 0.0 })?;
                badge.SetCenterPoint(Vector3 { X: surf.w / 2.0, Y: surf.h / 2.0, Z: 0.0 })?;
                if old.is_none() {
                    badge.SetScale(Vector3 { X: 0.4, Y: 0.4, Z: 1.0 })?;
                    badge.SetOpacity(0.0)?;
                    scale_to(&[(0.6, 1.15), (1.0, 1.0)], 280.0)?;
                    fade_to(1.0, 120.0)?;
                } else if old != spec.badge {
                    scale_to(&[(0.45, 1.18), (1.0, 1.0)], 230.0)?;
                    fade_to(1.0, 80.0)?;
                }
            }
            None if old.is_some() => {
                scale_to(&[(1.0, 0.5)], 160.0)?;
                fade_to(0.0, 140.0)?;
            }
            None => {}
        }
        Ok(())
    }

    /// Brings an item's progress bar in line with its spec: it fades in and out, its fill
    /// glides to each new value, and an indeterminate one runs a segment across, over and
    /// over. Colours follow the taskbar's: accent, amber when paused, red on error.
    fn sync_progress(&mut self, spec: &ItemSpec, w: f32, hgt: f32) -> Result<()> {
        let key = spec.progress.map(|(st, f)| (st, (f.clamp(0.0, 1.0) * 1000.0) as u16));
        let (old, resized) = {
            let iv = &self.items[&spec.id];
            (iv.progress_key, iv.size != (w, hgt))
        };
        if old == key && !resized {
            return Ok(());
        }
        let c = self.g.c.clone();
        let s = self.scale;
        let iv = self.items.get_mut(&spec.id).unwrap();
        iv.progress_key = key;
        let (progress, geom, fill) = (iv.progress.clone(), iv.progress_geom.clone(), iv.progress_fill.clone());
        let fade = |to: f32, ms: f32| -> Result<()> {
            let a = c.CreateScalarKeyFrameAnimation()?;
            a.InsertKeyFrameWithEasingFunction(1.0, to, &self.g.ease)?;
            a.SetDuration(ts(ms))?;
            progress.StartAnimation(h!("Opacity"), &a)
        };
        let Some((state, f)) = spec.progress else {
            if old.is_some() {
                fade(0.0, 160.0)?;
            }
            return Ok(());
        };
        let f = f.clamp(0.0, 1.0);
        let bw = (w * 0.72).round();
        let bh = (4.0 * s).round().max(3.0);
        progress.SetOffset(Vector3 { X: ((w - bw) / 2.0).round(), Y: hgt - bh - (4.0 * s).round(), Z: 0.0 })?;
        progress.SetSize(Vector2 { X: bw, Y: bh })?;
        geom.SetCornerRadius(Vector2 { X: bh / 2.0, Y: bh / 2.0 })?;
        let color = match state {
            4 => Rgba(0.95, 0.32, 0.3, 1.0),
            8 => Rgba(1.0, 0.76, 0.18, 1.0),
            _ => crate::mixer::accent(),
        };
        fill.SetBrush(&c.CreateColorBrushWithColor(color.ui())?)?;
        let old_state = old.map(|(st, _)| st);
        if state == 1 {
            // Indeterminate: a third of the bar sweeping across.
            if old_state != Some(1) || resized {
                let seg = (bw * 0.35).round();
                fill.SetSize(Vector2 { X: seg, Y: bh })?;
                let lin = c.CreateLinearEasingFunction()?;
                let sweep = c.CreateVector3KeyFrameAnimation()?;
                sweep.InsertKeyFrameWithEasingFunction(0.0, Vector3 { X: -seg, Y: 0.0, Z: 0.0 }, &lin)?;
                sweep.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: bw, Y: 0.0, Z: 0.0 }, &lin)?;
                sweep.SetDuration(ts(1300.0))?;
                sweep.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                fill.StartAnimation(h!("Offset"), &sweep)?;
            }
        } else {
            if old_state == Some(1) {
                fill.StopAnimation(h!("Offset"))?;
            }
            fill.SetOffset(Vector3 { X: 0.0, Y: 0.0, Z: 0.0 })?;
            let to = Vector2 { X: (bw * f).round(), Y: bh };
            if old.is_some() && !resized && old_state != Some(1) {
                let a = c.CreateVector2KeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(1.0, to, &self.g.ease)?;
                a.SetDuration(ts(220.0))?;
                fill.StartAnimation(h!("Size"), &a)?;
            } else {
                fill.StopAnimation(h!("Size"))?;
                fill.SetSize(to)?;
            }
        }
        if old.is_none() {
            fade(1.0, 160.0)?;
        }
        Ok(())
    }

    /// The click effect: a quick press-in while the button is down, a firm spring back
    /// on release (Start included).
    pub fn press(&mut self, id: &str, down: bool) {
        let Some(iv) = self.items.get(id) else { return };
        let sprite = iv.sprite.clone();
        let lit = iv.magnify;
        let _ = (|| -> Result<()> {
            let c = &self.g.c;
            if down {
                let a = c.CreateVector3KeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 0.9, Y: 0.9, Z: 1.0 }, &self.g.ease)?;
                a.SetDuration(ts(70.0))?;
                sprite.StartAnimation(h!("Scale"), &a)?;
            } else {
                // Firm return: past 1.0 by a hair, then settle.
                let a = c.CreateVector3KeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(0.55, Vector3 { X: 1.035, Y: 1.035, Z: 1.0 }, &self.g.ease)?;
                a.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 1.0, Y: 1.0, Z: 1.0 }, &self.g.ease)?;
                a.SetDuration(ts(210.0))?;
                sprite.StartAnimation(h!("Scale"), &a)?;
            }
            if lit && self.light_on {
                let to = if down { 0.12 } else { 0.4 };
                self.light.StartAnimation(h!("Intensity"), &self.scalar(to, if down { 60.0 } else { 160.0 })?)?;
            }
            Ok(())
        })();
    }

    fn content_surface(&mut self, spec: &ItemSpec, w: f32) -> Option<Surface> {
        if let Some(s) = self.surfaces.get(&spec.key) {
            return s.clone();
        }
        let s = self.scale;
        let white = Rgba(1.0, 1.0, 1.0, 0.95);
        let surface = match &spec.content {
            Content::Start { unit } => {
                // Four squares at exact pixel size (the item box is the logo itself), so
                // the edges are crisp and the spacing dock.rs computed holds exactly.
                let (sq, gap) = crate::dock::start_logo_parts(*unit);
                let px = sq * 2.0 + gap;
                let blue = Rgba(0.36, 0.68, 1.0, 1.0);
                self.g.surface(px, px, |dc| {
                    for (x, y) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                        let l = x * (sq + gap);
                        let t = y * (sq + gap);
                        Gfx::fill_rect(dc, rect(l, t, l + sq, t + sq), blue);
                    }
                })
            }
            Content::App { sources, hicon, letter } => {
                let px = (w * 1.25).round();
                let mut got = None;
                for src in sources {
                    got = self.g.shell_icon(src, px);
                    if got.is_some() {
                        break;
                    }
                }
                if got.is_none() {
                    if let Some(h) = hicon {
                        got = self.g.hicon(HICON(*h as _), px);
                    }
                }
                if got.is_none() {
                    let l = self.g.layout(letter, px * 0.45, true, 0, px);
                    got = self.g.surface(px, px, |dc| {
                        Gfx::fill_round(dc, rect(0.0, 0.0, px, px), px * 0.22, Rgba(0.32, 0.36, 0.45, 1.0));
                        if let Some(l) = &l {
                            Gfx::draw_layout(dc, l, (px - l.w) / 2.0, (px - l.h) / 2.0, white);
                        }
                    });
                }
                got
            }
            Content::Tray { hicon } => {
                let px = (18.0 * s).round();
                hicon.and_then(|h| self.g.hicon(HICON(h as _), px))
            }
            Content::Glyph { glyph, alpha } => self.g.text(glyph, 16.0 * s, false, 1, Rgba(1.0, 1.0, 1.0, 0.95 * alpha)),
            Content::Text { text } => self.g.text(text, 12.0 * s, false, 0, white),
            Content::Clock { time, date, unread } => {
                let tl = self.g.layout(time, 13.5 * s, true, 0, 400.0);
                let dl = self.g.layout(date, 11.5 * s, false, 0, 400.0);
                // With unread notifications, room on the right for the count's badge, which is
                // its own visual (Badge::Count) so it can pop in and out.
                let room = match *unread {
                    0 => 0.0,
                    n => {
                        let digits = if n > 99 { 3.0 } else if n > 9 { 2.0 } else { 1.0 };
                        (8.0 * s).round() + (18.0 * s).round().max((10.0 + 7.0 * digits) * s).round()
                    }
                };
                match (tl, dl) {
                    (Some(tl), Some(dl)) => {
                        let text_w = tl.w.max(dl.w) + 2.0;
                        let sw = text_w + room;
                        let sh = tl.h + dl.h;
                        self.g.surface(sw, sh, |dc| {
                            Gfx::draw_layout(dc, &tl, ((text_w - tl.w) / 2.0).round(), 0.0, Rgba(1.0, 1.0, 1.0, 1.0));
                            Gfx::draw_layout(dc, &dl, ((text_w - dl.w) / 2.0).round(), tl.h, Rgba(1.0, 1.0, 1.0, 0.72));
                        })
                    }
                    _ => None,
                }
            }
            Content::Search { text, selected } => {
                let hgt = (spec.b - spec.t).round();
                let glyph = self.g.layout("\u{E721}", 15.0 * s, false, 1, 100.0);
                let empty = text.is_empty();
                let shown = if empty { "Search apps" } else { text.as_str() };
                let x = (SEARCH_TEXT_X * s).round();
                let max = (w - x - 12.0 * s).max(1.0);
                let tl = self.g.layout(shown, SEARCH_TEXT_SIZE * s, false, 0, 4000.0);
                let selection = (*selected && !empty).then(|| crate::mixer::accent());
                self.g.surface(w, hgt, |dc| {
                    Gfx::fill_round(dc, rect(0.0, 0.0, w, hgt), hgt / 2.0, Rgba(1.0, 1.0, 1.0, 0.07));
                    if let Some(g) = &glyph {
                        Gfx::draw_layout(dc, g, (16.0 * s).round(), ((hgt - g.h) / 2.0).round(), Rgba(1.0, 1.0, 1.0, 0.7));
                    }
                    if let Some(tl) = &tl {
                        // Long text shows its end, where the caret is.
                        let tx = if tl.w > max { x + max - tl.w } else { x };
                        unsafe {
                            use windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED;
                            dc.PushAxisAlignedClip(&rect(x - 3.0 * s, 0.0, x + max, hgt), D2D1_ANTIALIAS_MODE_ALIASED);
                        }
                        let ty = ((hgt - tl.h) / 2.0).round();
                        if let Some(accent) = selection {
                            Gfx::fill_round(dc, rect(tx - 2.0 * s, ty, tx + tl.w + 2.0 * s, ty + tl.h), 3.0 * s, Rgba(accent.0, accent.1, accent.2, 0.6));
                        }
                        Gfx::draw_layout(dc, tl, tx, ty, Rgba(1.0, 1.0, 1.0, if empty { 0.45 } else { 0.96 }));
                        unsafe {
                            dc.PopAxisAlignedClip();
                        }
                    }
                })
            }
            Content::Sep => None,
        };
        self.surfaces.insert(spec.key.clone(), surface.clone());
        // Keep the cache from growing forever (clock text, tray animations).
        if self.surfaces.len() > 400 {
            let live: HashSet<String> = self.items.values().map(|i| i.key.clone()).collect();
            self.surfaces.retain(|k, _| live.contains(k) || *k == spec.key);
        }
        surface
    }

    /// Target scale per item id (missing = 1.0). Growth is quick, shrinking slightly
    /// slower, so moving along the dock reads as "this one" rather than a wave.
    pub fn set_scales(&mut self, targets: &HashMap<String, f32>) {
        let c = self.g.c.clone();
        let ease = self.g.ease.clone();
        for (id, iv) in self.items.iter_mut() {
            if !iv.magnify {
                continue;
            }
            let t = targets.get(id).copied().unwrap_or(1.0);
            if (t - iv.scale_target).abs() < 0.001 {
                continue;
            }
            let ms = if t > iv.scale_target { 100.0 } else { 130.0 };
            iv.scale_target = t;
            let _ = (|| -> Result<()> {
                let a = c.CreateVector3KeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: t, Y: t, Z: 1.0 }, &ease)?;
                a.SetDuration(ts(ms))?;
                iv.sprite.StartAnimation(h!("Scale"), &a)
            })();
        }
    }

    /// Opacity of an item's content: tray icons being dragged (0.3, or nearly gone once a
    /// drop would hide them) and drop previews (0.45); 1.0 otherwise.
    pub fn set_opacity(&mut self, id: &str, opacity: f32) {
        if let Some(iv) = self.items.get(id) {
            let _ = iv.sprite.SetOpacity(opacity);
        }
    }

    /// Slightly dimmed at rest, full brightness on hover; instant.
    pub fn set_bright(&mut self, id: &str, bright: bool) {
        if let Some(iv) = self.items.get(id) {
            let _ = iv.sprite.SetOpacity(if bright { 1.0 } else { 0.8 });
        }
    }

    /// The pill behind the hovered tray/status item: appears and disappears instantly,
    /// and glides quickly (70 ms) from one item to the next.
    pub fn set_highlight(&mut self, r: Option<(f32, f32, f32, f32)>) {
        let _ = (|| -> Result<()> {
            match r {
                Some((l, t, rr, b)) => {
                    let off = Vector3 { X: l, Y: t, Z: 0.0 };
                    let size = Vector2 { X: rr - l, Y: b - t };
                    if self.highlight_on {
                        let a = self.g.c.CreateVector3KeyFrameAnimation()?;
                        a.InsertKeyFrameWithEasingFunction(1.0, off, &self.g.ease)?;
                        a.SetDuration(ts(70.0))?;
                        self.highlight.StartAnimation(h!("Offset"), &a)?;
                        self.highlight.StartAnimation(h!("Size"), &self.vec2(size, 70.0)?)?;
                    } else {
                        self.highlight.StopAnimation(h!("Offset"))?;
                        self.highlight.StopAnimation(h!("Size"))?;
                        self.highlight.StopAnimation(h!("Opacity"))?;
                        self.highlight.SetOffset(off)?;
                        self.highlight.SetSize(size)?;
                        self.highlight.SetOpacity(1.0)?;
                        self.highlight_on = true;
                    }
                }
                None => {
                    if self.highlight_on {
                        self.highlight.StartAnimation(h!("Opacity"), &self.scalar(0.0, 100.0)?)?;
                    }
                    self.highlight_on = false;
                }
            }
            Ok(())
        })();
    }

    pub fn drag_move(&mut self, x: f32) {
        let _ = self.drag_props.InsertScalar(h!("X"), x);
    }

    /// Lifts an icon and glues it to the cursor: its sprite (and indicator) are offset
    /// inside the slot by an expression on the cursor x, so it stays exactly under the
    /// cursor even while its slot glides to a new position.
    pub fn drag_start(&mut self, id: &str) {
        let Some(iv) = self.items.get(id) else { return };
        let _ = (|| -> Result<()> {
            let c = &self.g.c;
            let half = iv.size.0 / 2.0;
            let kids = self.items_root.Children()?;
            kids.Remove(&iv.slot)?;
            kids.InsertAtTop(&iv.slot)?;
            for (v, base) in [(&iv.sprite, iv.sprite_base), (&iv.dot, iv.dot_base)] {
                let e = c.CreateExpressionAnimationWithExpression(h!("Vector3(p.X - slot.Offset.X - half + bx, by, 0)"))?;
                e.SetReferenceParameter(h!("p"), &self.drag_props)?;
                e.SetReferenceParameter(h!("slot"), &iv.slot)?;
                e.SetScalarParameter(h!("half"), half)?;
                e.SetScalarParameter(h!("bx"), base.X)?;
                e.SetScalarParameter(h!("by"), base.Y)?;
                v.StartAnimation(h!("Offset"), &e)?;
            }
            let lift = c.CreateVector3KeyFrameAnimation()?;
            lift.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 1.08, Y: 1.08, Z: 1.0 }, &self.g.ease)?;
            lift.SetDuration(ts(90.0))?;
            iv.sprite.StartAnimation(h!("Scale"), &lift)?;
            Ok(())
        })();
    }

    /// Drops a dragged icon: it settles into its slot.
    pub fn drag_end(&mut self, id: &str) {
        let Some(iv) = self.items.get(id) else { return };
        let _ = (|| -> Result<()> {
            let c = &self.g.c;
            for (v, base) in [(&iv.sprite, iv.sprite_base), (&iv.dot, iv.dot_base)] {
                v.StopAnimation(h!("Offset"))?;
                let a = c.CreateVector3KeyFrameAnimation()?;
                a.InsertKeyFrameWithEasingFunction(1.0, base, &self.g.ease)?;
                a.SetDuration(ts(160.0))?;
                v.StartAnimation(h!("Offset"), &a)?;
            }
            let settle = c.CreateVector3KeyFrameAnimation()?;
            settle.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 1.0, Y: 1.0, Z: 1.0 }, &self.g.ease)?;
            settle.SetDuration(ts(160.0))?;
            iv.sprite.StartAnimation(h!("Scale"), &settle)?;
            Ok(())
        })();
    }

    /// Shows (or moves) the hover label in the overlay band, centred over `cx`. Returns
    /// whether the overlay window needs to be visible.
    pub fn set_label(&mut self, text: Option<&str>, cx: f32, band_w: f32) -> bool {
        let r = (|| -> Result<bool> {
            let Some(text) = text.filter(|t| !t.is_empty()) else {
                if self.label_shown {
                    // A quick fade, not a blink (dock.rs hides the window after it).
                    self.label.StartAnimation(h!("Opacity"), &self.scalar(0.0, 90.0)?)?;
                    self.label_shown = false;
                }
                return Ok(false);
            };
            let s = self.scale;
            if text != self.label_text {
                if let Some(t) = self.g.text(text, 12.5 * s, false, 0, Rgba(1.0, 1.0, 1.0, 1.0)) {
                    let (w, hh) = label_size(t.w, t.h, s);
                    let size = Vector2 { X: w, Y: hh };
                    self.label.SetSize(size)?;
                    self.label_geom.SetSize(size)?;
                    self.label_edge_geom.SetSize(Vector2 { X: w - 1.0, Y: hh - 1.0 })?;
                    self.label_edge.SetEndPoint(Vector2 { X: 0.0, Y: hh })?;
                    self.label_backdrop.SetSize(size)?;
                    self.label_tint.SetSize(size)?;
                    self.label_text_sprite.SetBrush(&t.brush)?;
                    self.label_text_sprite.SetSize(Vector2 { X: t.w, Y: t.h })?;
                    self.label_text_sprite.SetOffset(Vector3 { X: ((w - t.w) / 2.0).round(), Y: ((hh - t.h) / 2.0).round(), Z: 0.0 })?;
                }
                self.label_text = text.to_string();
            }
            let size = self.label.Size()?;
            let x = (cx - size.X / 2.0).clamp(4.0, (band_w - size.X - 4.0).max(4.0)).round();
            let y = (self.band_h - size.Y - 6.0 * s).round();
            // Labels snap to the hovered item; only their first appearance fades, briefly.
            self.label.SetOffset(Vector3 { X: x, Y: y, Z: 0.0 })?;
            if !self.label_shown {
                self.label.StopAnimation(h!("Opacity"))?;
                self.label.SetOpacity(0.0)?;
                self.label.StartAnimation(h!("Opacity"), &self.scalar(1.0, 70.0)?)?;
                self.label_shown = true;
            }
            Ok(true)
        })();
        r.unwrap_or(false)
    }

    /// Where the hover label is (in the overlay band's coordinates) and what it says, while
    /// it's showing: a preview grows out of exactly that.
    pub fn label_now(&self) -> Option<((f32, f32, f32, f32), String)> {
        if !self.label_shown {
            return None;
        }
        let (o, sz) = (self.label.Offset().ok()?, self.label.Size().ok()?);
        Some(((o.X, o.Y, o.X + sz.X, o.Y + sz.Y), self.label_text.clone()))
    }

    /// Takes the label away at once: a preview just took its place, looking the same.
    pub fn drop_label(&mut self) {
        if self.label_shown {
            let _ = self.label.StopAnimation(h!("Opacity"));
            let _ = self.label.SetOpacity(0.0);
            self.label_shown = false;
        }
    }

    /// Drops faded-out items from the tree.
    pub fn gc(&mut self) {
        let Ok(kids) = self.items_root.Children() else { return };
        self.dying.retain(|(v, t)| {
            if t.elapsed().as_millis() > 250 {
                let _ = kids.Remove(v);
                false
            } else {
                true
            }
        });
    }
}
