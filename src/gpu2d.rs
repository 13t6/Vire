//! GPU presentation for Vire's overlay windows (today: the Dock's icons layer).
//!
//! Direct2D draws straight into a DXGI flip-model swap chain (premultiplied alpha) that
//! DirectComposition attaches to the window (`WS_EX_NOREDIRECTIONBITMAP`): icons are cached GPU
//! bitmaps scaled by the GPU, shapes and text are drawn by Direct2D / DirectWrite, and DWM takes
//! the frame without copying a bitmap. Only drawn areas receive the mouse: the window region is
//! set to the union of what was painted (the layered window used per-pixel alpha for that).
//!
//! The GPU path is not used on remote desktop sessions, when no Direct3D device can be made, or
//! when the environment variable `VIRE_CPU_DOCK` is set: callers then keep the CPU rasteriser
//! and `UpdateLayeredWindow`. A lost device (driver update, GPU reset) is recreated on the next
//! frame (at most once a second while it keeps failing).

use crate::raster::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::core::{w, Interface, Result};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Device-level objects, shared by every GPU window of the thread.
struct Dev {
    d3d: ID3D11Device,
    factory: IDXGIFactory2,
    ctx: ID2D1DeviceContext,
    dcomp: IDCompositionDevice,
    dwrite: IDWriteFactory,
    brush: ID2D1SolidColorBrush,
    formats: RefCell<HashMap<(i32, i32), IDWriteTextFormat>>,
    layouts: RefCell<HashMap<(String, i32, i32), IDWriteTextLayout>>,
    /// Uploaded images keyed by their pixel buffer (address, length) + a content sample.
    bitmaps: RefCell<HashMap<(usize, usize), (ID2D1Bitmap1, u64, u32)>>,
    frame: Cell<u32>,
}

thread_local! {
    static DEV: RefCell<Option<Rc<Dev>>> = const { RefCell::new(None) };
    static LAST_TRY: Cell<Option<Instant>> = const { Cell::new(None) };
    static USABLE: Cell<Option<bool>> = const { Cell::new(None) };
    static PROF: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
    pub static OPS: Cell<[u64; 4]> = const { Cell::new([0; 4]) };
}

const CLEAR: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
const IDENT: Matrix3x2 = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 };

fn translate(x: f32, y: f32) -> Matrix3x2 { Matrix3x2 { M31: x, M32: y, ..IDENT } }
fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F { D2D_RECT_F { left: l, top: t, right: r, bottom: b } }
fn col(c: Rgba) -> D2D1_COLOR_F { D2D1_COLOR_F { r: c.r, g: c.g, b: c.b, a: c.a.clamp(0.0, 1.0) } }

fn bitmap_props(options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        colorContext: ManuallyDrop::new(None),
    }
}

impl Dev {
    unsafe fn new() -> Result<Dev> {
        let mut d3d = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED;
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut d3d), None, None)?;
        let d3d = d3d.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let dxgi: IDXGIDevice = d3d.cast()?;
        let adapter = dxgi.GetAdapter()?;
        if let Ok(d) = adapter.GetDesc() {
            let name = String::from_utf16_lossy(&d.Description);
            crate::vdock::dbg(&format!("gpu2d: adapter {} ({} MB VRAM)", name.trim_end_matches('\0'), d.DedicatedVideoMemory >> 20));
        }
        let factory: IDXGIFactory2 = adapter.GetParent()?;
        let d2f: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let d2dev = d2f.CreateDevice(&dxgi)?;
        let ctx = d2dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        ctx.SetDpi(96.0, 96.0);
        ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let brush = ctx.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None)?;
        Ok(Dev { d3d, factory, ctx, dcomp, dwrite, brush, formats: Default::default(), layouts: Default::default(), bitmaps: Default::default(), frame: Cell::new(0) })
    }

    unsafe fn format(&self, px: i32, weight: i32) -> Option<IDWriteTextFormat> {
        if let Some(f) = self.formats.borrow().get(&(px, weight)) { return Some(f.clone()); }
        let f = self.dwrite.CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px.max(1) as f32, w!("")).ok()?;
        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        self.formats.borrow_mut().insert((px, weight), f.clone());
        Some(f)
    }

    unsafe fn bitmap(&self, img: &Img) -> Option<ID2D1Bitmap1> {
        if img.w < 1 || img.h < 1 || img.px.len() < (img.w * img.h) as usize { return None; }
        let key = (img.px.as_ptr() as usize, img.px.len());
        // A freed icon's buffer can be reused by a new one of the same size: compare a sample too.
        let n = img.px.len();
        let mut sig = img.w as u64;
        for k in 0..32 { sig = (sig ^ img.px[k * n / 32] as u64).wrapping_mul(0x100_0000_01B3); }
        let frame = self.frame.get();
        if let Some(e) = self.bitmaps.borrow_mut().get_mut(&key) {
            if e.1 == sig { e.2 = frame; return Some(e.0.clone()); }
        }
        // Shell icons can come at 256 px; halve them (box filter) so the GPU's linear filter never
        // shrinks by much more than 2x (no shimmering edges).
        let mut small: Option<Img> = None;
        while let Some(src) = Some(small.as_ref().unwrap_or(img)).filter(|s| s.w > 128 && s.h > 128) { small = Some(halve(src)); }
        let src = small.as_ref().unwrap_or(img);
        let b = self.ctx.CreateBitmap(D2D_SIZE_U { width: src.w as u32, height: src.h as u32 }, Some(src.px.as_ptr() as *const _), (src.w * 4) as u32, &bitmap_props(D2D1_BITMAP_OPTIONS_NONE)).ok()?;
        self.bitmaps.borrow_mut().insert(key, (b.clone(), sig, frame));
        Some(b)
    }
}

/// The shared device, created on first use (and again after a loss, at most once a second).
fn dev() -> Option<Rc<Dev>> {
    if let Some(d) = DEV.with(|d| d.borrow().clone()) { return Some(d); }
    if LAST_TRY.with(|t| t.get().is_some_and(|t| t.elapsed() < Duration::from_secs(1))) { return None; }
    LAST_TRY.with(|t| t.set(Some(Instant::now())));
    match unsafe { Dev::new() } {
        Ok(d) => { let d = Rc::new(d); DEV.with(|x| *x.borrow_mut() = Some(d.clone())); Some(d) }
        Err(e) => { crate::vdock::dbg(&format!("gpu2d: device creation failed: {e}")); None }
    }
}

/// Drops the device after an error; the next frame makes a new one.
pub fn lost() {
    crate::vdock::dbg("gpu2d: device lost -> recreating");
    DEV.with(|d| *d.borrow_mut() = None);
}

/// Whether new windows should be made for the GPU path (decided once per thread).
pub fn usable() -> bool {
    if let Some(u) = USABLE.with(|u| u.get()) { return u; }
    // Opt-in only (VIRE_GPU_DOCK=1): the GPU dock path is experimental and made the dock stutter for the user.
    let u = std::env::var_os("VIRE_GPU_DOCK").is_some() && std::env::var_os("VIRE_CPU_DOCK").is_none() && unsafe { GetSystemMetrics(SM_REMOTESESSION) } == 0 && dev().is_some();
    crate::vdock::dbg(&format!("gpu2d: GPU dock rendering = {u}"));
    USABLE.with(|x| x.set(Some(u)));
    u
}

/// One window's swap chain and composition visual.
pub struct Gpu2d {
    hwnd: HWND,
    dev: Rc<Dev>,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    swap: Option<IDXGISwapChain1>,
    back: Option<ID2D1Bitmap1>,
    scene: Option<ID2D1Bitmap1>,
    size: (u32, u32),
    rgn: Vec<RECT>,
}

impl Gpu2d {
    pub unsafe fn new(hwnd: HWND) -> Option<Gpu2d> {
        let dev = dev()?;
        let target = dev.dcomp.CreateTargetForHwnd(hwnd, BOOL(1)).ok()?;
        let visual = dev.dcomp.CreateVisual().ok()?;
        target.SetRoot(&visual).ok()?;
        Some(Gpu2d { hwnd, dev, _target: target, visual, swap: None, back: None, scene: None, size: (0, 0), rgn: Vec::new() })
    }

    unsafe fn ensure(&mut self, w: u32, h: u32) -> Result<()> {
        if self.swap.is_some() && self.back.is_some() && self.size == (w, h) { return Ok(()); }
        let ctx = &self.dev.ctx;
        ctx.SetTarget(None);
        self.back = None;
        self.scene = None;
        match &self.swap {
            Some(s) => s.ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))?,
            None => {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w, Height: h, Format: DXGI_FORMAT_B8G8R8A8_UNORM, Stereo: FALSE,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH, SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED, Flags: 0,
                };
                let s = self.dev.factory.CreateSwapChainForComposition(&self.dev.d3d, &desc, None)?;
                self.visual.SetContent(&s)?;
                self.dev.dcomp.Commit()?;
                self.swap = Some(s);
            }
        }
        let surface: IDXGISurface = self.swap.as_ref().unwrap().GetBuffer(0)?;
        self.back = Some(ctx.CreateBitmapFromDxgiSurface(&surface, Some(&bitmap_props(D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)))?);
        self.size = (w, h);
        Ok(())
    }

    /// Draws one frame of a `w`×`h` window. `off` = where the painter's (0, 0) lies in the window.
    /// `mirror` = the paint routine will call `Painter::mirror` (needs an offscreen scene first).
    /// Returns false when the device must be recreated.
    pub unsafe fn paint(&mut self, w: u32, h: u32, off: (f32, f32), mirror: bool, f: impl FnOnce(&mut D2DPainter)) -> bool {
        match self.frame(w.max(1), h.max(1), off, mirror, f) {
            Ok(()) => true,
            Err(e) => { crate::vdock::dbg(&format!("gpu2d: frame failed: {e}")); false }
        }
    }

    unsafe fn frame(&mut self, w: u32, h: u32, off: (f32, f32), mirror: bool, f: impl FnOnce(&mut D2DPainter)) -> Result<()> {
        self.ensure(w, h)?;
        if mirror && self.scene.is_none() {
            self.scene = Some(self.dev.ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &bitmap_props(D2D1_BITMAP_OPTIONS_TARGET))?);
        }
        let dev = self.dev.clone();
        let ctx = &dev.ctx;
        let back = self.back.clone().unwrap();
        let scene = if mirror { self.scene.clone() } else { None };
        ctx.SetTarget(scene.as_ref().unwrap_or(&back));
        ctx.BeginDraw();
        ctx.Clear(Some(&CLEAR));
        ctx.SetTransform(&translate(off.0, off.1));
        let mut p = D2DPainter { dev: &dev, back: &back, scene: scene.as_ref(), on_scene: scene.is_some(), off, size: (w as f32, h as f32), rects: Vec::new(), err: None };
        let t0 = Instant::now();
        f(&mut p);
        let t1 = Instant::now();
        if p.on_scene { p.to_back()?; }
        let (rects, err) = (std::mem::take(&mut p.rects), p.err.take());
        drop(p);
        ctx.SetTransform(&IDENT);
        let end = ctx.EndDraw(None, None);
        ctx.SetTarget(None);
        if let Some(e) = err { return Err(e); }
        end?;
        let t2 = Instant::now();
        self.swap.as_ref().unwrap().Present(1, DXGI_PRESENT(0)).ok()?;
        let t3 = Instant::now();
        self.set_region(rects);
        let t4 = Instant::now();
        PROF.with(|pr| { let mut v = pr.get(); v[0] += (t1 - t0).as_micros() as u64; v[1] += (t2 - t1).as_micros() as u64; v[2] += (t3 - t2).as_micros() as u64; v[3] += (t4 - t3).as_micros() as u64; v[4] += 1;
            if v[4] == 120 { let o = OPS.with(|o| o.replace([0; 4])); crate::vdock::dbg(&format!("gpu2d PROF paint={}us end={}us present={}us rgn={}us | fill={} mirror={} img={} text={}", v[0] / 120, v[1] / 120, v[2] / 120, v[3] / 120, o[0] / 120, o[1] / 120, o[2] / 120, o[3] / 120)); v = [0; 5]; } pr.set(v); });
        // Forget icons not drawn for a while (closed apps, replaced icons).
        let fr = dev.frame.get().wrapping_add(1);
        dev.frame.set(fr);
        if fr % 300 == 0 { crate::vdock::dbg(&format!("gpu2d: {fr} frames")); }
        if fr % 600 == 0 { dev.bitmaps.borrow_mut().retain(|_, e| fr.wrapping_sub(e.2) < 600); }
        Ok(())
    }

    /// Only painted areas take the mouse (and are shown): window region = union of them.
    unsafe fn set_region(&mut self, mut rects: Vec<RECT>) {
        // Overlapping parts (icons standing on the strip, magnified neighbours) become one box:
        // the region then changes only a few times while icons grow, not every frame. The strip
        // above the dock that this adds is the same zone `hit()` already treats as the dock.
        let touch = |a: &RECT, b: &RECT| a.left <= b.right && b.left <= a.right && a.top <= b.bottom && b.top <= a.bottom;
        let mut merged = true;
        while merged {
            merged = false;
            'outer: for i in 0..rects.len() {
                for j in i + 1..rects.len() {
                    if touch(&rects[i], &rects[j]) {
                        let (a, b) = (rects[i], rects[j]);
                        rects[i] = RECT { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) };
                        rects.swap_remove(j);
                        merged = true;
                        break 'outer;
                    }
                }
            }
        }
        rects.sort_by_key(|r| (r.top, r.left));
        if rects == self.rgn { return; }
        let rgn = CreateRectRgn(0, 0, 0, 0);
        for r in &rects {
            let part = CreateRectRgn(r.left, r.top, r.right, r.bottom);
            CombineRgn(rgn, rgn, part, RGN_OR);
            let _ = DeleteObject(part);
        }
        SetWindowRgn(self.hwnd, rgn, false); // the system owns the region now
        self.rgn = rects;
    }
}

/// Direct2D implementation of [`Painter`] for one frame.
pub struct D2DPainter<'a> {
    dev: &'a Dev,
    back: &'a ID2D1Bitmap1,
    scene: Option<&'a ID2D1Bitmap1>,
    on_scene: bool,
    off: (f32, f32),
    size: (f32, f32),
    rects: Vec<RECT>,
    err: Option<windows::core::Error>,
}

impl D2DPainter<'_> {
    fn note(&mut self, l: f32, t: f32, r: f32, b: f32) {
        let (ox, oy) = self.off;
        // Snapped to a 16 px grid: while icons grow the region changes only now and then
        // (setting it costs more than a whole frame of drawing).
        const Q: i32 = 16;
        let rc = RECT { left: ((l + ox).floor() as i32 - 1).div_euclid(Q) * Q, top: ((t + oy).floor() as i32 - 1).div_euclid(Q) * Q, right: (((r + ox).ceil() as i32 + 1) + Q - 1).div_euclid(Q) * Q, bottom: (((b + oy).ceil() as i32 + 1) + Q - 1).div_euclid(Q) * Q };
        if rc.right <= rc.left || rc.bottom <= rc.top { return; }
        // Fold rects contained in one already noted (tray chevron dots, glyph parts...).
        if self.rects.iter().any(|o| o.left <= rc.left && o.top <= rc.top && o.right >= rc.right && o.bottom >= rc.bottom) { return; }
        self.rects.push(rc);
    }

    /// Solid brush, or a vertical gradient over `r` when `shade` varies from top to bottom.
    unsafe fn brush(&mut self, r: R, shade: &impl Fn(f32) -> Rgba) -> Option<ID2D1Brush> {
        const AT: [f32; 7] = [0.0, 0.2, 0.44, 0.46, 0.6, 0.8, 1.0];
        let s: Vec<Rgba> = AT.iter().map(|&t| shade(t)).collect();
        let same = s.iter().all(|c| (c.r - s[0].r).abs() + (c.g - s[0].g).abs() + (c.b - s[0].b).abs() + (c.a - s[0].a).abs() < 1e-4);
        if same {
            self.dev.brush.SetColor(&col(s[0]));
            return self.dev.brush.cast().ok();
        }
        let stops: Vec<D2D1_GRADIENT_STOP> = AT.iter().zip(&s).map(|(&t, &c)| D2D1_GRADIENT_STOP { position: t, color: col(c) }).collect();
        let coll = self.dev.ctx.CreateGradientStopCollection(&stops, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB, D2D1_BUFFER_PRECISION_8BPC_UNORM, D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT).ok()?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: r.x, y: r.y }, endPoint: D2D_POINT_2F { x: r.x, y: r.y + r.h } };
        self.dev.ctx.CreateLinearGradientBrush(&props, None, &coll).ok()?.cast().ok()
    }

    /// Leaves the offscreen scene and copies it to the swap chain buffer.
    unsafe fn to_back(&mut self) -> Result<()> {
        // The target may be switched while drawing (no extra EndDraw = no extra GPU submission).
        let ctx = &self.dev.ctx;
        ctx.SetTransform(&IDENT);
        ctx.SetTarget(self.back);
        ctx.Clear(Some(&CLEAR));
        if let Some(s) = self.scene { ctx.DrawBitmap(s, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None); }
        ctx.SetTransform(&translate(self.off.0, self.off.1));
        self.on_scene = false;
        Ok(())
    }
}

impl Painter for D2DPainter<'_> {
    fn fill_rrect(&mut self, r: R, rad: f32, shade: impl Fn(f32) -> Rgba) {
        let _t = Instant::now(); let _g = OpTimer(0, _t);
        if r.w <= 0.0 || r.h <= 0.0 { return; }
        let rad = rad.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        unsafe {
            let Some(b) = self.brush(r, &shade) else { return };
            let rr = D2D1_ROUNDED_RECT { rect: rect(r.x, r.y, r.x + r.w, r.y + r.h), radiusX: rad, radiusY: rad };
            self.dev.ctx.FillRoundedRectangle(&rr, &b);
        }
        self.note(r.x, r.y, r.x + r.w, r.y + r.h);
    }

    fn stroke_rrect(&mut self, r: R, rad: f32, width: f32, shade: impl Fn(f32) -> Rgba) {

        if r.w <= width || r.h <= width { return; }
        let rad = rad.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        unsafe {
            let Some(b) = self.brush(r, &shade) else { return };
            // The CPU stroke lies just inside the edge: centre the line half a width in.
            let k = width / 2.0;
            let rr = D2D1_ROUNDED_RECT { rect: rect(r.x + k, r.y + k, r.x + r.w - k, r.y + r.h - k), radiusX: (rad - k).max(0.0), radiusY: (rad - k).max(0.0) };
            self.dev.ctx.DrawRoundedRectangle(&rr, &b, width, None);
        }
        self.note(r.x, r.y, r.x + r.w, r.y + r.h);
    }

    fn image(&mut self, img: &Img, dst: R, opacity: f32) {
        let _t = Instant::now(); let _g = OpTimer(2, _t);
        if dst.w < 1.0 || dst.h < 1.0 { return; }
        unsafe {
            let Some(b) = self.dev.bitmap(img) else { return };
            let d = rect(dst.x, dst.y, dst.x + dst.w, dst.y + dst.h);
            self.dev.ctx.DrawBitmap(&b, Some(&d), opacity.clamp(0.0, 1.0), D2D1_INTERPOLATION_MODE_MULTI_SAMPLE_LINEAR, None, None);
        }
        self.note(dst.x, dst.y, dst.x + dst.w, dst.y + dst.h);
    }

    fn text(&mut self, t: &TextRun, x: f32, y: f32, c: Rgba) {
        let _t = Instant::now(); let _g = OpTimer(3, _t);
        if t.s.is_empty() { return; }
        unsafe {
            let key = (t.s.clone(), t.px, t.weight);
            let cached = self.dev.layouts.borrow().get(&key).cloned();
            let layout = match cached {
                Some(l) => l,
                None => {
                    let Some(f) = self.dev.format(t.px, t.weight) else { return };
                    let wide: Vec<u16> = t.s.encode_utf16().collect();
                    let Ok(l) = self.dev.dwrite.CreateTextLayout(&wide, &f, t.w as f32 + 64.0, t.h as f32 + 16.0) else { return };
                    let mut m = self.dev.layouts.borrow_mut();
                    if m.len() > 64 { m.clear(); }
                    m.insert(key, l.clone());
                    l
                }
            };
            self.dev.brush.SetColor(&col(c));
            // Same origin as the GDI mask (drawn 1 px in from its left edge).
            self.dev.ctx.DrawTextLayout(D2D_POINT_2F { x: x.round() + 1.0, y: y.round() }, &layout, &self.dev.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
        self.note(x, y, x + t.w as f32 + 2.0, y + t.h as f32);
    }

    fn mirror(&mut self, edge: u8, base: i32, gap: i32, len: i32, alpha0: f32) {
        let _t = Instant::now(); let _g = OpTimer(1, _t);
        if !self.on_scene || len <= 0 { return; }
        unsafe {
            if let Err(e) = self.to_back() { self.err = Some(e); return; }
            let Some(scene) = self.scene else { return };
            let ctx = &self.dev.ctx;
            let (ox, oy) = self.off;
            let (ww, wh) = self.size;
            // Same as the CPU version: each row (or column) on the icon side of `base` is copied,
            // flipped, to `gap` past it with a fading opacity. One-pixel strips need no flip
            // transform and no layer: plain bitmap draws that the GPU batches together.
            ctx.SetTransform(&IDENT);
            for d in 0..len {
                let k = alpha0 * (1.0 - d as f32 / len as f32).max(0.0).powf(1.7);
                if k <= 0.003 { continue; }
                let (src, dst) = match edge {
                    0 => { let b = base as f32 + oy; let (sy, dy) = (b - 1.0 - d as f32, b + (gap + d) as f32); (rect(0.0, sy, ww, sy + 1.0), rect(0.0, dy, ww, dy + 1.0)) }
                    1 => { let b = base as f32 + ox; let (sx, dx) = (b + d as f32, b - (gap + 1 + d) as f32); (rect(sx, 0.0, sx + 1.0, wh), rect(dx, 0.0, dx + 1.0, wh)) }
                    _ => { let b = base as f32 + ox; let (sx, dx) = (b - 1.0 - d as f32, b + (gap + d) as f32); (rect(sx, 0.0, sx + 1.0, wh), rect(dx, 0.0, dx + 1.0, wh)) }
                };
                ctx.DrawBitmap(scene, Some(&dst), k, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&src), None);
            }
            ctx.SetTransform(&translate(ox, oy));
        }
    }
}

struct OpTimer(usize, Instant);
impl Drop for OpTimer { fn drop(&mut self) { OPS.with(|o| { let mut v = o.get(); v[self.0] += self.1.elapsed().as_micros() as u64; o.set(v); }); } }

/// Half-size copy (2x2 box average) of a premultiplied image.
fn halve(img: &Img) -> Img {
    let (w, h) = (img.w / 2, img.h / 2);
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let at = |dx: i32, dy: i32| img.px[((y * 2 + dy) * img.w + x * 2 + dx) as usize];
            let q = [at(0, 0), at(1, 0), at(0, 1), at(1, 1)];
            let ch = |sh: u32| (q.iter().map(|p| (p >> sh) & 255).sum::<u32>() + 2) / 4;
            px.push(ch(24) << 24 | ch(16) << 16 | ch(8) << 8 | ch(0));
        }
    }
    Img { w, h, px }
}
