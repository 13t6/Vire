//! "Tải 1 chạm": search free stock videos (Pexels / Pixabay, their official free APIs) right inside
//! Vire; one click downloads the video in the background into Vire's library and makes it the
//! wallpaper. Only the search words and the user's own API key are sent to those services.

use super::*;
use crate::online::{self, Hit, Source};
use std::sync::atomic::{AtomicBool, AtomicU64};

enum Msg {
    Results(u64, Result<Vec<Hit>, String>),
    Thumb(String, Vec<u8>),
    Progress,
    Failed(String),
    Finished,
}

pub(super) struct OnlineUi {
    pub open: bool,
    query: String,
    source: Source,
    results: Vec<Hit>,
    thumbs: HashMap<String, Option<TextureHandle>>,
    searching: Option<u64>,
    search_no: u64,
    error: Option<String>,
    /// Video being downloaded: (hit id, done bytes, total bytes, cancel flag).
    dl: Option<(String, Arc<AtomicU64>, Arc<AtomicU64>, Arc<AtomicBool>)>,
    key_edit: String,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl Default for OnlineUi {
    fn default() -> Self {
        let (tx, rx) = channel();
        OnlineUi { open: false, query: String::new(), source: Source::Pixabay, results: Vec::new(), thumbs: HashMap::new(), searching: None, search_no: 0, error: None, dl: None, key_edit: String::new(), tx, rx }
    }
}

fn key_of<'a>(s: &'a crate::model::Settings, src: &Source) -> &'a str {
    match src { Source::Pexels => &s.pexels_key, Source::Pixabay => &s.pixabay_key }
}

impl App {
    /// Draws the "Tải 1 chạm" window when open. Returns true when the settings changed (API key).
    pub(super) fn online_window(&mut self, ctx: &egui::Context, settings: &mut crate::model::Settings) -> bool {
        let mut changed = false;
        // Background results.
        while let Ok(m) = self.online.rx.try_recv() {
            match m {
                Msg::Results(n, r) if Some(n) == self.online.searching => {
                    self.online.searching = None;
                    match r {
                        Ok(v) => {
                            self.online.error = if v.is_empty() { Some("Không tìm thấy video nào — thử từ khoá tiếng Anh (vd: rain, city night, anime)".into()) } else { None };
                            self.online.results = v;
                            self.online.thumbs.clear();
                            self.fetch_thumbs(ctx);
                        }
                        Err(e) => self.online.error = Some(e),
                    }
                }
                Msg::Results(..) => {}
                Msg::Thumb(id, bytes) => {
                    let tex = load_png_texture(ctx, &format!("online-{id}"), &bytes);
                    self.online.thumbs.insert(id, tex);
                }
                Msg::Progress => {}
                Msg::Failed(e) => { self.online.dl = None; self.online.error = Some(e); }
                Msg::Finished => { self.online.dl = None; }
            }
        }
        if !self.online.open { return false; }
        if self.online.searching.is_some() || self.online.dl.is_some() { ctx.request_repaint_after(std::time::Duration::from_millis(150)); }

        let mut open = true;
        egui::Window::new(RichText::new("Tải 1 chạm").font(semi(16.0)))
            .open(&mut open)
            .collapsible(false)
            .default_size(vec2(760.0, 560.0))
            .min_width(520.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // Pixabay only: Pexels no longer hands out API keys to new apps.
                    ui.label(RichText::new("Pixabay").font(semi(13.0)));
                    ui.add_space(8.0);
                    let r = ui.add(egui::TextEdit::singleline(&mut self.online.query).hint_text("Từ khoá: rain, ocean, city night, forest…").desired_width(ui.available_width() - 110.0));
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (pill_button(ui, None, "Tìm", true).clicked() || enter) && !self.online.query.trim().is_empty() {
                        self.start_search(ctx, key_of(settings, &self.online.source).to_string());
                    }
                });

                // API key: free, made once by the user on the service's site; kept only in Vire's Data folder.
                let key = key_of(settings, &self.online.source).to_string();
                if key.trim().is_empty() {
                    ui.add_space(6.0);
                    let (site, url) = match self.online.source { Source::Pexels => ("Pexels", "https://www.pexels.com/api/"), Source::Pixabay => ("Pixabay", "https://pixabay.com/api/docs/") };
                    ui.label(RichText::new(format!("Cần một khoá API miễn phí của {site} (tạo 1 lần, khoảng 1 phút):")).color(muted()));
                    ui.horizontal(|ui| {
                        if ui.link(format!("Lấy khoá tại {url}")).clicked() { open_url(url); }
                    });
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.online.key_edit).password(true).hint_text("Dán khoá API vào đây").desired_width(360.0));
                        if pill_button(ui, None, "Lưu khoá", true).clicked() && !self.online.key_edit.trim().is_empty() {
                            let k = self.online.key_edit.trim().to_string();
                            match self.online.source { Source::Pexels => settings.pexels_key = k, Source::Pixabay => settings.pixabay_key = k }
                            self.online.key_edit.clear();
                            changed = true;
                        }
                    });
                    return;
                }

                if let Some(e) = &self.online.error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(e).color(Color32::from_rgb(255, 140, 120)));
                    if e.contains("401") || e.contains("403") {
                        if ui.small_button("Nhập lại khoá API").clicked() {
                            match self.online.source { Source::Pexels => settings.pexels_key.clear(), Source::Pixabay => settings.pixabay_key.clear() }
                            self.online.error = None;
                            changed = true;
                        }
                    }
                }
                if self.online.searching.is_some() { ui.horizontal(|ui| { ui.spinner(); ui.label("Đang tìm…"); }); }

                // Download in progress.
                if let Some((id, done, total, cancel)) = &self.online.dl {
                    let (d, t) = (done.load(Ordering::Relaxed), total.load(Ordering::Relaxed));
                    ui.horizontal(|ui| {
                        let f = if t > 0 { d as f32 / t as f32 } else { 0.0 };
                        let label = if t > 0 { format!("Đang tải {:.1} / {:.1} MB", d as f32 / 1048576.0, t as f32 / 1048576.0) } else { format!("Đang tải {:.1} MB…", d as f32 / 1048576.0) };
                        ui.add(egui::ProgressBar::new(f).text(label).desired_width(ui.available_width() - 70.0));
                        if ui.small_button("Huỷ").clicked() { cancel.store(true, Ordering::Relaxed); }
                    });
                    let _ = id;
                }

                ui.add_space(6.0);
                let busy = self.online.dl.is_some();
                let mut pick: Option<Hit> = None;
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let tile = vec2(228.0, 128.0);
                    let cols = ((ui.available_width() + 10.0) / (tile.x + 10.0)).floor().max(1.0) as usize;
                    for row in self.online.results.chunks(cols) {
                        ui.horizontal(|ui| {
                            for h in row {
                                ui.vertical(|ui| {
                                    let (rect, resp) = ui.allocate_exact_size(tile, egui::Sense::click());
                                    match self.online.thumbs.get(&h.id).and_then(|t| t.as_ref()) {
                                        Some(t) => { egui::Image::new((t.id(), tile)).rounding(8.0).paint_at(ui, rect); }
                                        None => { ui.painter().rect_filled(rect, 8.0, Color32::from_gray(40)); }
                                    }
                                    if resp.hovered() { ui.painter().rect_stroke(rect, 8.0, egui::Stroke::new(2.0, Color32::from_rgb(170, 255, 120))); }
                                    let info = format!("{}×{} · {}s", h.w, h.h, h.secs);
                                    ui.painter().text(rect.left_bottom() + vec2(8.0, -8.0), Align2::LEFT_BOTTOM, info, FontId::proportional(12.0), Color32::WHITE);
                                    let resp = resp.on_hover_text(format!("Bấm để tải và đặt làm hình nền\nTác giả: {} ({:?})", h.author, h.source));
                                    if resp.clicked() && !busy { pick = Some(h.clone()); }
                                    ui.horizontal(|ui| {
                                        ui.set_width(tile.x);
                                        ui.label(RichText::new(format!("© {}", h.author)).size(11.5).color(muted()));
                                        if ui.small_button("Nguồn").on_hover_text(&h.page).clicked() { open_url(&h.page); }
                                    });
                                });
                            }
                        });
                        ui.add_space(6.0);
                    }
                    if !self.online.results.is_empty() {
                        ui.label(RichText::new("Video miễn phí theo giấy phép Pixabay. Hãy ghi nguồn tác giả khi đăng lại.").size(11.5).color(muted()));
                    }
                });
                if let Some(h) = pick { self.start_download(ctx, h); }
            });
        if !open { self.online.open = false; }
        changed
    }

    fn start_search(&mut self, ctx: &egui::Context, key: String) {
        self.online.search_no += 1;
        let n = self.online.search_no;
        self.online.searching = Some(n);
        self.online.error = None;
        let (tx, q, src, c) = (self.online.tx.clone(), self.online.query.trim().to_string(), self.online.source.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = online::search(&src, &key, &q, 1);
            let _ = tx.send(Msg::Results(n, r));
            c.request_repaint();
        });
    }

    fn fetch_thumbs(&mut self, ctx: &egui::Context) {
        let jobs: Vec<(String, String)> = self.online.results.iter().map(|h| (h.id.clone(), h.thumb.clone())).collect();
        let (tx, c) = (self.online.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            for (id, url) in jobs {
                if let Ok(b) = online::get_bytes(&url) { if tx.send(Msg::Thumb(id, b)).is_err() { return; } c.request_repaint(); }
            }
        });
    }

    /// Downloads `h` in the background, then imports it exactly like a dropped file (copy into the
    /// library, thumbnail) — the import result selects it as the wallpaper.
    fn start_download(&mut self, ctx: &egui::Context, h: Hit) {
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        self.online.dl = Some((h.id.clone(), done.clone(), total.clone(), cancel.clone()));
        self.online.error = None;
        self.importing += 1;
        let existing: Vec<(String, PathBuf)> = self.state.lock().unwrap().library.items.iter().map(|i| (i.id.clone(), i.path.clone())).collect();
        let (tx, bg, c) = (self.online.tx.clone(), self.bg_tx.clone(), ctx.clone());
        let query = self.online.query.trim().to_string();
        std::thread::spawn(move || {
            media::background_priority(); // a big download must not make the wallpaper stutter
            let dir = crate::model::data_dir().join("Downloads");
            let _ = std::fs::create_dir_all(&dir);
            let safe: String = format!("{} - {}", query, h.author).chars().map(|ch| if ch.is_alphanumeric() || ch == ' ' || ch == '-' { ch } else { '_' }).collect();
            let tmp = dir.join(format!("{}.mp4", safe.trim()));
            let prog = |d: u64, t: u64| { done.store(d, Ordering::Relaxed); total.store(t, Ordering::Relaxed); };
            match online::download(&h.video, &tmp, &prog, &cancel) {
                Ok(()) => {
                    let r = media::import_video(&tmp, &existing);
                    let _ = std::fs::remove_file(&tmp); // the library keeps its own copy
                    let _ = bg.send(BgResult::Imported(r));
                    let _ = tx.send(Msg::Finished);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    let _ = bg.send(BgResult::Imported(Err(if cancel.load(Ordering::Relaxed) { "Đã huỷ tải".into() } else { format!("Tải video thất bại: {e}") })));
                    let _ = tx.send(Msg::Failed(if cancel.load(Ordering::Relaxed) { "Đã huỷ tải".into() } else { e }));
                }
            }
            c.request_repaint();
        });
    }
}
