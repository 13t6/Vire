//! Painting the glass slab and the icons layer, show / hide, AppBar reservation, animation.

use super::*;

impl Dock {
    /// The blur slab is a plain (non-layered) window: DWM clips its blur to the window region,
    /// so the rounded corners are real — no square halo. Its client is black = transparent glass.
    pub(super) unsafe fn draw_body(&mut self) {
        // Reflection style has no plate at all: the blur window stays hidden.
        if self.cfg.style == 1 {
            if IsWindowVisible(self.body).as_bool() { let _ = ShowWindow(self.body, SW_HIDE); }
            self.body_drawn = None;
            return;
        }
        if self.shown && !IsWindowVisible(self.body).as_bool() { let _ = ShowWindow(self.body, SW_SHOWNOACTIVATE); }
        let (x, y, w, h) = self.body_rect(self.reveal);
        let key = (w, h, self.cfg.material);
        // Always slot the slab directly *below* the icon layer (never "to the top", which would
        // cover the icons while it slides in).
        if self.body_drawn != Some(key) {
            // While the icons magnify the slab changes size on every frame, and each resize makes DWM
            // rebuild the blur region (expensive: this was the stutter when moving the mouse fast).
            // The plate is painted on the icon layer at full precision, so the blur slab may follow
            // a little late: at most every 45 ms, and the final size is always applied.
            if let Some((pw, ph, pm)) = self.body_drawn {
                static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let off = *OFF.get_or_init(|| std::env::var_os("VIRE_NO_SLAB_THROTTLE").is_some()); // A/B test switch
                if !off && self.moving && pm == key.2 && self.body_t.elapsed() < Duration::from_millis(45) && (w - pw).abs() < 48 && (h - ph).abs() < 48 { return; }
            }
            self.body_t = Instant::now();
            let _ = SetWindowPos(self.body, self.content, x, y, w, h, SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            // Blur-behind with an explicit rounded region (documented DWM API): the blur follows
            // our own, softer corner radius. The tint comes from the content layer.
            {
                use windows::Win32::Graphics::Dwm::{DwmEnableBlurBehindWindow, DWM_BLURBEHIND};
                use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject};
                let d = (CORNER * self.geo.s * 2.0).round() as i32;
                let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
                let bb = DWM_BLURBEHIND { dwFlags: 3, fEnable: BOOL(1), hRgnBlur: rgn, fTransitionOnMaximized: BOOL(0) };
                let _ = DwmEnableBlurBehindWindow(self.body, &bb);
                let _ = DeleteObject(rgn);
            }
            self.body_drawn = Some(key);
        } else {
            let _ = SetWindowPos(self.body, self.content, x, y, 0, 0, SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSIZE);
        }
    }

    /// Tint, sheen and liquid rim of the glass slab, drawn (anti-aliased) on the content layer.
    /// Radius matches Windows 11's rounded window corners (8 px × DPI) that clip the blur.
    pub(super) fn paint_glass<P: Painter>(&self, c: &mut P, r: R) {
        let s = self.geo.s;
        let rad = CORNER * s;
        let (tint, rim_top, rim_bot, sheen) = match self.cfg.material {
            Material::Glass => (rgba(255, 255, 255, 0.08), 0.60, 0.24, 0.13),
            Material::Acrylic => (rgba(16, 18, 26, 0.18), 0.40, 0.14, 0.06),
            Material::Mica => (rgba(22, 24, 34, 0.30), 0.26, 0.10, 0.03),
        };
        let tint = if self.light { rgba(255, 255, 255, 0.42) } else { tint };
        c.fill_rrect(r, rad, |_| tint);
        if !self.vertical() {
            c.fill_rrect(r, rad, |fy| rgba(255, 255, 255, if fy < 0.45 { sheen * (1.0 - fy / 0.45) } else { 0.0 }));
        }
        let outer = R { x: r.x - 0.6, y: r.y - 0.6, w: r.w + 1.2, h: r.h + 1.2 };
        c.stroke_rrect(outer, rad + 0.6, 1.6 * s, |fy| rgba(255, 255, 255, rim_top + (rim_bot - rim_top) * fy));
        c.stroke_rrect(R { x: r.x + 1.8 * s, y: r.y + 1.8 * s, w: r.w - 3.6 * s, h: r.h - 3.6 * s }, rad - 1.8 * s, 1.0, |_| rgba(255, 255, 255, 0.05));
    }

    pub(super) unsafe fn draw_content(&mut self) {
        let (x, y, w, h) = self.content_rect(self.reveal);
        if self.gpu_mode {
            // GPU path: the window spans the whole monitor edge (so magnifying never resizes the
            // swap chain); the dock is drawn at its place inside it.
            let m = self.geo.mon;
            let win = match self.cfg.edge { Edge::Bottom => (m.left, y, m.right - m.left, h), _ => (x, m.top, w, m.bottom - m.top) };
            if self.win_rect != win {
                let _ = SetWindowPos(self.content, None, win.0, win.1, win.2, win.3, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
                self.win_rect = win;
            }
            if self.gpu.is_none() { self.gpu = crate::gpu2d::Gpu2d::new(self.content); }
            let Some(mut g) = self.gpu.take() else { return };
            let off = ((x - win.0) as f32, (y - win.1) as f32);
            let mirror = self.cfg.style == 1;
            if g.paint(win.2 as u32, win.3 as u32, off, mirror, |p| self.paint_content(p, w, h)) { self.gpu = Some(g); } else { drop(g); crate::gpu2d::lost(); }
            return;
        }
        let c = self.render_content();
        self.content_surf.present(self.content, &c, x, y);
    }

    /// CPU rendering of the icons layer (layered-window fallback and the PNG preview).
    pub(super) unsafe fn render_content(&mut self) -> Canvas {
        let (_, _, w, h) = self.content_rect(self.reveal);
        let mut c = Canvas::new(w, h);
        self.paint_content(&mut c, w, h);
        c
    }

    pub(super) unsafe fn paint_content<P: Painter>(&mut self, c: &mut P, w: i32, h: i32) {
        let g_s = self.geo.s;
        // On a light backdrop everything that was white is drawn dark (and the glass is lighter).
        let light = self.light;
        let ink = |a: f32| if light { rgba(18, 20, 30, a) } else { rgba(255, 255, 255, a) };
        let ink2 = |a: f32| if light { rgba(36, 40, 56, a) } else { rgba(225, 230, 245, a) };
        let b = self.body_local();
        let reflect = self.cfg.style == 1;
        let refl_total = self.geo.refl_gap + self.geo.refl_len;
        // Reflection style: where the icons stand (the line the mirror image starts from), per edge.
        let base = match self.cfg.edge { Edge::Bottom => b.y + b.h - refl_total, Edge::Left => b.x + refl_total, Edge::Right => b.x + b.w - refl_total };
        // Cross-axis centre of the icon zone (clock text, separators).
        let zone_c = if !reflect { if self.vertical() { b.cx() } else { b.cy() } } else { match self.cfg.edge { Edge::Bottom => base - self.geo.icon / 2.0, Edge::Left => base + self.geo.icon / 2.0, Edge::Right => base - self.geo.icon / 2.0 } };
        // A nearly invisible film over the plate AND the zone the magnified icons rise into: fully
        // transparent pixels of a layered window are click-through, so without it the pointer slipping
        // between two magnified icons "left" the dock (icons shrank, then grew again: the jerky look
        // when moving the mouse fast).
        let rise = (self.geo.max_icon - self.geo.icon) + 6.0 * g_s;
        let film = match self.cfg.edge {
            Edge::Bottom => R { x: b.x, y: b.y - rise, w: b.w, h: b.h + rise },
            Edge::Left => R { x: b.x, y: b.y, w: b.w + rise, h: b.h },
            Edge::Right => R { x: b.x - rise, y: b.y, w: b.w + rise, h: b.h },
        };
        c.fill_rrect(film, 6.0 * g_s, |_| rgba(0, 0, 0, 0.012));
        if !reflect {
            // Glass skin (also makes the whole slab receive clicks/hover).
            self.paint_glass(c, b);
        }
        let items = self.items.clone();
        let mut tooltip: Option<(String, f32, f32)> = None;
        for (i, it) in items.iter().enumerate() {
            let along = self.item_center(i);
            let sc = self.scales.get(i).copied().unwrap_or(1.0);
            let size = self.geo.icon * sc;
            let pad = (self.geo.thick - self.geo.icon) / 2.0;
            // Icon rect anchored at the screen edge, growing toward the centre.
            // Launch bounce: hops away from the screen edge, each hop lower than the last.
            let hop = self.bounce.iter().find(|(k, _)| *k == it.key).map_or(0.0, |(_, t)| {
                let e = t.elapsed().as_secs_f32();
                if e > 3.0 { 0.0 } else { (e * std::f32::consts::PI * 1.9).sin().abs() * (-e * 0.9).exp() * self.geo.icon * 0.55 }
            });
            let ir = if reflect { match self.cfg.edge {
                Edge::Bottom => R { x: along - size / 2.0, y: base - size, w: size, h: size },
                Edge::Left => R { x: base, y: along - size / 2.0, w: size, h: size },
                Edge::Right => R { x: base - size, y: along - size / 2.0, w: size, h: size },
            } } else { match self.cfg.edge {
                Edge::Bottom => R { x: along - size / 2.0, y: b.y + b.h - pad - size, w: size, h: size },
                Edge::Left => R { x: b.x + pad, y: along - size / 2.0, w: size, h: size },
                Edge::Right => R { x: b.x + b.w - pad - size, y: along - size / 2.0, w: size, h: size },
            } };
            let ir = match self.cfg.edge { Edge::Bottom => R { y: ir.y - hop, ..ir }, Edge::Left => R { x: ir.x + hop, ..ir }, Edge::Right => R { x: ir.x - hop, ..ir } };
            match it.kind {
                Kind::App => {
                    if let Some(img) = self.icon_for(it) {
                        let img_ptr: *const Img = img;
                        c.image(&*img_ptr, ir, 1.0);
                    } else {
                        c.fill_rrect(ir, size * 0.22, |_| rgba(120, 130, 170, 0.6));
                    }
                    if !it.wins.is_empty() {
                        // Soft white running mark; brighter + longer for the active app.
                        let (len, a) = if it.active { (18.0 * g_s, 0.95) } else { (7.0 * g_s, 0.6) };
                        let t = if reflect { 2.4 * g_s } else { 3.0 * g_s };
                        let gp = (self.geo.refl_gap - t) / 2.0; // the mark sits in the gap under the icons
                        let mr = if reflect { match self.cfg.edge {
                            Edge::Bottom => R { x: along - len / 2.0, y: base + gp, w: len, h: t },
                            Edge::Left => R { x: base - self.geo.refl_gap + gp, y: along - len / 2.0, w: t, h: len },
                            Edge::Right => R { x: base + gp, y: along - len / 2.0, w: t, h: len },
                        } } else { match self.cfg.edge {
                            Edge::Bottom => R { x: along - len / 2.0, y: b.y + b.h - 4.5 * g_s, w: len, h: t },
                            Edge::Left => R { x: b.x + 1.5 * g_s, y: along - len / 2.0, w: t, h: len },
                            Edge::Right => R { x: b.x + b.w - 4.5 * g_s, y: along - len / 2.0, w: t, h: len },
                        } };
                        c.fill_rrect(mr, t / 2.0, |_| ink(a));
                    }
                }
                Kind::Start => {
                    // Four-pane logo in the Vire palette.
                    let q = size * 0.30;
                    let gap = size * 0.06;
                    let (cx, cy) = (ir.cx(), ir.cy());
                    for (dx, dy, col) in [(-1.0, -1.0, rgba(150, 230, 244, 1.0)), (1.0, -1.0, rgba(196, 184, 255, 1.0)), (-1.0, 1.0, rgba(196, 184, 255, 1.0)), (1.0, 1.0, rgba(150, 230, 244, 1.0))] {
                        let rr = R { x: cx + if dx < 0.0 { -q - gap / 2.0 } else { gap / 2.0 }, y: cy + if dy < 0.0 { -q - gap / 2.0 } else { gap / 2.0 }, w: q, h: q };
                        c.fill_rrect(rr, q * 0.22, |_| col);
                    }
                }
                Kind::Tray => {
                    // Chevron "^" (points toward the screen centre).
                    let (cx, cy) = (ir.cx(), ir.cy());
                    let k = size * 0.16;
                    let th = 2.6 * g_s;
                    let pts: [(f32, f32); 3] = match self.cfg.edge {
                        Edge::Bottom => [(-k, k * 0.5), (0.0, -k * 0.5), (k, k * 0.5)],
                        Edge::Left => [(-k * 0.5, -k), (k * 0.5, 0.0), (-k * 0.5, k)],
                        Edge::Right => [(k * 0.5, -k), (-k * 0.5, 0.0), (k * 0.5, k)],
                    };
                    for seg in [(pts[0], pts[1]), (pts[1], pts[2])] {
                        // Anti-aliased thick line via small round dots along the segment.
                        let steps = 24;
                        for s in 0..=steps {
                            let t = s as f32 / steps as f32;
                            let (x, y) = (cx + seg.0 .0 + (seg.1 .0 - seg.0 .0) * t, cy + seg.0 .1 + (seg.1 .1 - seg.0 .1) * t);
                            c.fill_rrect(R { x: x - th / 2.0, y: y - th / 2.0, w: th, h: th }, th / 2.0, |_| ink(0.9));
                        }
                    }
                }
                Kind::Control => {
                    // Two "sliders" glyph.
                    let (cx, cy) = (ir.cx(), ir.cy());
                    let wl = size * 0.46;
                    for (k, off) in [(0.3f32, -0.12f32), (0.7, 0.12)] {
                        let yy = cy + off * size;
                        c.fill_rrect(R { x: cx - wl / 2.0, y: yy - 1.2 * g_s, w: wl, h: 2.4 * g_s }, 1.2 * g_s, |_| ink(0.85));
                        let kx = cx - wl / 2.0 + wl * k;
                        c.fill_rrect(R { x: kx - 4.0 * g_s, y: yy - 4.0 * g_s, w: 8.0 * g_s, h: 8.0 * g_s }, 4.0 * g_s, |_| ink(1.0));
                    }
                }
                Kind::Sep => {
                    let l = if reflect { self.geo.icon * 0.75 } else { self.geo.thick * 0.5 };
                    let sr = if self.vertical() { R { x: zone_c - l / 2.0, y: along - 0.5, w: l, h: 1.0 } } else { R { x: along - 0.5, y: zone_c - l / 2.0, w: 1.0, h: l } };
                    c.fill_rrect(sr, 0.5, |_| ink(if light { 0.40 } else { 0.28 }));
                }
                Kind::Clock => {
                    let tm = measure(&self.clock.0, (15.0 * g_s) as i32, 600);
                    if self.vertical() {
                        c.text(&tm, zone_c - tm.w as f32 / 2.0, along - tm.h as f32 / 2.0, ink(1.0));
                    } else {
                        let dm = measure(&self.clock.1, (11.5 * g_s) as i32, 400);
                        let total = tm.h as f32 + dm.h as f32 - 2.0 * g_s;
                        let y0 = zone_c - total / 2.0;
                        c.text(&tm, along - tm.w as f32 / 2.0, y0, ink(1.0));
                        c.text(&dm, along - dm.w as f32 / 2.0, y0 + tm.h as f32 - 2.0 * g_s, ink2(0.8));
                    }
                }
            }
            // Tooltip for the hovered item.
            if let Some((mx, my)) = self.hover_local() {
                if self.hit(mx, my) == Some(i) && it.kind != Kind::Sep && !self.menu_open {
                    tooltip = Some((it.name.clone(), ir.cx(), match self.cfg.edge { Edge::Bottom => ir.y, Edge::Left => ir.x + ir.w, Edge::Right => ir.x }));
                }
            }
        }
        if reflect {
            let edge = match self.cfg.edge { Edge::Bottom => 0, Edge::Left => 1, Edge::Right => 2 };
            c.mirror(edge, base.round() as i32, self.geo.refl_gap.round() as i32, self.geo.refl_len.round() as i32, 0.42);
        }
        if let Some((name, cx, edge_pos)) = tooltip {
            let m = measure(&name, (13.0 * g_s) as i32, 500);
            let (pw, ph) = (m.w as f32 + 22.0 * g_s, 28.0 * g_s);
            let along = cx; // for vertical docks this is the icon centre x; use y below
            let pr = match self.cfg.edge {
                Edge::Bottom => R { x: clampf(along - pw / 2.0, 0.0, w as f32 - pw), y: edge_pos - 10.0 * g_s - ph, w: pw, h: ph },
                Edge::Left | Edge::Right => {
                    let i = self.hover_local().and_then(|(mx, my)| self.hit(mx, my)).unwrap_or(0);
                    let cy = self.item_center(i);
                    let px = if self.cfg.edge == Edge::Left { edge_pos + 10.0 * g_s } else { edge_pos - 10.0 * g_s - pw };
                    R { x: clampf(px, 0.0, w as f32 - pw), y: clampf(cy - ph / 2.0, 0.0, h as f32 - ph), w: pw, h: ph }
                }
            };
            c.fill_rrect(pr, ph / 2.0, |_| rgba(18, 20, 28, 0.88));
            c.stroke_rrect(pr, ph / 2.0, 1.0, |_| rgba(255, 255, 255, 0.14));
            c.text(&m, pr.x + 11.0 * g_s, pr.cy() - m.h as f32 / 2.0, rgba(255, 255, 255, 1.0));
        }
    }

    pub(super) unsafe fn redraw_all(&mut self) {
        if !self.shown { return; }
        self.draw_body();
        self.draw_content();
        // Content always above the glass slab.
        let _ = SetWindowPos(self.content, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }

    // -------------------------------------------------------------- behaviour

    /// Shows/hides both dock windows. Always checks the real window state (never trusts a flag).
    pub(super) unsafe fn set_visible(&mut self, v: bool) {
        dbg(&format!("dock[{:?}] set_visible({v})", self.mon_rect.map(|r| (r.left, r.top))));
        self.shown = v;
        for h in [self.body, self.content] {
            let vis = IsWindowVisible(h).as_bool();
            if v && !vis { let _ = ShowWindow(h, SW_SHOWNOACTIVATE); }
            if !v && vis { let _ = ShowWindow(h, SW_HIDE); }
        }
        if v { self.body_drawn = None; self.redraw_all(); }
    }

    pub(super) unsafe fn update_appbar(&mut self) {
        let want = self.cfg.enabled && !self.cfg.autohide;
        let mut d = appbar_data(self.content);
        if want && !self.appbar {
            d.uCallbackMessage = WM_APPBAR;
            SHAppBarMessage(ABM_NEW, &mut d);
            self.appbar = true;
        }
        if !want && self.appbar {
            SHAppBarMessage(ABM_REMOVE, &mut d);
            self.appbar = false;
            return;
        }
        if self.appbar {
            let m = self.geo.mon;
            let t = (self.geo.thick + self.geo.margin * 2.0) as i32;
            d.uEdge = match self.cfg.edge { Edge::Bottom => ABE_BOTTOM, Edge::Left => ABE_LEFT, Edge::Right => ABE_RIGHT };
            d.rc = m;
            SHAppBarMessage(ABM_QUERYPOS, &mut d);
            match self.cfg.edge {
                Edge::Bottom => d.rc.top = d.rc.bottom - t,
                Edge::Left => d.rc.right = d.rc.left + t,
                Edge::Right => d.rc.left = d.rc.right - t,
            }
            SHAppBarMessage(ABM_SETPOS, &mut d);
            dbg(&format!("appbar SETPOS dock[{:?}] -> {},{} {}x{} (changes the work area)", self.mon_rect.map(|r| (r.left, r.top)), d.rc.left, d.rc.top, d.rc.right - d.rc.left, d.rc.bottom - d.rc.top));
        }
    }

    pub(super) unsafe fn start_anim(&mut self) {
        if !self.anim {
            self.anim = true;
            hires_timer(true); // Windows' timers tick every 15.6 ms by default: a 16 ms timer then fires at 16 or 31 ms = stutter
            self.anim_t = Instant::now();
            // A pump thread posts one tick per display refresh (precise with the 1 ms timer, and a
            // posted message is handled before WM_TIMER, which starves while the mouse floods the queue).
            // The timer stays as a slow safety net.
            SetTimer(self.content, T_ANIM, 50, None);
            use std::sync::atomic::{AtomicBool, Ordering};
            let flag = Arc::new((AtomicBool::new(true), AtomicBool::new(false)));
            self.pump = Some(flag.clone());
            let (hwnd, ms) = (self.content.0 as isize, frame_ms());
            let _ = std::thread::Builder::new().name("vire-dock-pump".into()).spawn(move || {
                { use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST}; unsafe { let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST); } }
                while flag.0.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(ms));
                    if flag.1.swap(true, Ordering::AcqRel) { continue; } // the last tick has not been handled yet
                    if PostMessageW(HWND(hwnd as *mut _), WM_ANIM_TICK, WPARAM(0), LPARAM(0)).is_err() { flag.1.store(false, Ordering::Release); }
                }
            });
        }
    }

    /// Stops the animation (idempotent).
    pub(super) unsafe fn stop_anim(&mut self) {
        if self.anim {
            self.anim = false;
            let _ = KillTimer(self.content, T_ANIM);
            if let Some(p) = self.pump.take() { p.0.store(false, std::sync::atomic::Ordering::Relaxed); }
            hires_timer(false);
        }
    }

    /// One whole frame (animation step + both layers), at most once per ~14 ms: called by the timer and
    /// by mouse moves (timer messages starve while the mouse floods the queue). Returns true while moving.
    pub(super) unsafe fn frame(&mut self, force: bool) -> bool {
        if !force && self.frame_t.elapsed() < Duration::from_millis(frame_ms().saturating_sub(1).max(5)) { return true; }
        let gap = self.frame_t.elapsed();
        let t0 = Instant::now();
        self.frame_t = t0;
        let moving = self.animate();
        self.moving = moving;
        if self.shown { self.draw_body(); self.draw_content(); }
        if gap < Duration::from_millis(400) { // (a hover that just started has no previous frame to compare with)
            let cost = t0.elapsed();
            self.frames = self.frames.wrapping_add(1);
            self.cost_sum += cost.as_secs_f32() * 1e3;
            if self.frames % 60 == 0 { dbg(&format!("dock frames: {} so far, average cost {:.2} ms", self.frames, self.cost_sum / 60.0)); self.cost_sum = 0.0; }
            if cost > Duration::from_millis(frame_ms()) || gap > Duration::from_millis(frame_ms() * 3 + 6) {
                dbg(&format!("dock frame: cost {:.1} ms, gap since previous {:.1} ms", cost.as_secs_f32() * 1e3, gap.as_secs_f32() * 1e3));
            }
        }
        moving
    }

    /// One animation step; returns true while still moving. Time-based: the motion is the same
    /// whether frames come every 8 or every 30 ms.
    pub(super) unsafe fn animate(&mut self) -> bool {
        let dt = self.anim_t.elapsed().as_secs_f32().clamp(0.001, 0.06);
        self.anim_t = Instant::now();
        let k_scale = 1.0 - (-dt / 0.0415).exp(); // was a fixed 0.32 per 16 ms frame
        let k_reveal = 1.0 - (-dt / 0.0449).exp(); // was 0.30
        let mut moving = false;
        let hover_along = self.hover.map(|(x, y)| if self.vertical() { y } else { x });
        let inside = self.hover_local().map_or(false, |(x, y)| self.hit(x, y).is_some());
        for i in 0..self.items.len() {
            let target = if self.cfg.magnify && inside && self.is_icon(i) {
                let d = (self.base_center_screen(i) - hover_along.unwrap_or(-1e6)) / self.geo.slot;
                1.0 + (self.geo.max_icon / self.geo.icon - 1.0) * (-d * d * 0.9).exp()
            } else { 1.0 };
            let cur = self.scales[i];
            let next = cur + (target - cur) * k_scale;
            if (next - target).abs() > 0.003 { moving = true; self.scales[i] = next; } else { self.scales[i] = target; }
        }
        // Launch bounce ends when the app has a window or after ~3 s; it keeps the animation running.
        let items = &self.items;
        self.bounce.retain(|(k, t)| t.elapsed().as_secs_f32() < 3.0 && items.iter().any(|it| it.key == *k && it.wins.is_empty()));
        if !self.bounce.is_empty() { moving = true; }
        let r = self.reveal + (self.reveal_target - self.reveal) * k_reveal;
        if (r - self.reveal_target).abs() > 0.004 { moving = true; self.reveal = r; } else { self.reveal = self.reveal_target; }
        moving
    }
}
