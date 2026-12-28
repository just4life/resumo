//! On-device videos. Only the visible rows request previews. A single worker
//! reads MediaStore and handles one thumbnail at a time, with no scroll backlog.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use egui::{pos2, vec2, Align2, Color32, FontId, Rect, RichText, Sense, TextureHandle, Ui};

use crate::platform::{self, VideoAccess, VideoSource};
use crate::theme::{self, Icon};
use crate::video_catalog::{Catalog, Video};

enum Reply {
    Loaded(Catalog),
    Preview(i64, Option<Vec<u8>>),
}

struct Worker {
    requests: Sender<i64>,
    replies: Receiver<Reply>,
}

impl Worker {
    fn start(ctx: egui::Context) -> Self {
        let (requests, jobs) = mpsc::channel();
        let (send, replies) = mpsc::channel();
        let _ = std::thread::Builder::new().name("device-videos".into()).spawn(move || {
            // Dropping the tab disconnects jobs. Don't keep iterating an
            // obsolete cursor or upload a late result to a new browser.
            let Some(source) = VideoSource::open() else { return };
            let mut list = Catalog::default();
            while matches!(jobs.try_recv(), Err(TryRecvError::Empty)) {
                match source.page() {
                    Ok(Some(json)) => if list.append(&json).is_err() { return; },
                    Ok(None) => break,
                    Err(()) => return,
                }
            }
            list.finish();
            if send.send(Reply::Loaded(list)).is_err() { return; }
            ctx.request_repaint();
            for id in jobs {
                if send.send(Reply::Preview(id, source.preview(id))).is_err() { break; }
                ctx.request_repaint();
            }
        });
        Self { requests, replies }
    }
}

#[derive(Default)]
pub struct VideoTab {
    access: Option<VideoAccess>,
    checked: Option<Instant>,
    focused: bool,
    worker: Option<Worker>,
    catalog: Option<Catalog>,
    previews: VecDeque<(i64, Option<TextureHandle>)>,
    pending: bool,
    query: String,
    selecting: bool,
    reset_scroll: bool,
}

impl VideoTab {
    pub fn back(&mut self) -> bool {
        if self.selecting {
            self.selecting = false;
            if let Some(c) = &mut self.catalog { c.selected.clear(); }
            return true;
        }
        if self.query.is_empty() { return false; }
        self.query.clear();
        if let Some(c) = &mut self.catalog { c.filter(""); }
        self.reset_scroll = true;
        true
    }

    fn reload(&mut self, ctx: &egui::Context, access: VideoAccess) {
        self.worker = None;
        self.access = Some(access);
        self.catalog = None;
        self.previews.clear();
        self.pending = false;
        self.selecting = false;
        self.reset_scroll = true;
        if access != VideoAccess::Denied {
            self.worker = Some(Worker::start(ctx.clone()));
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.focused);
        let resumed = focused && !self.focused;
        self.focused = focused;
        let interval = Duration::from_millis(800);
        if resumed || self.checked.is_none_or(|t| t.elapsed() >= interval) {
            self.checked = Some(Instant::now());
            let access = platform::video_access();
            if resumed || self.access != Some(access) { self.reload(ctx, access); }
        }
        if self.access != Some(VideoAccess::Full) { ctx.request_repaint_after(interval); }
        let Some(worker) = &self.worker else { return };
        match worker.replies.try_recv() {
            Ok(Reply::Loaded(mut c)) => {
                if !self.query.is_empty() { c.filter(&self.query); }
                self.catalog = Some(c);
            }
            Ok(Reply::Preview(id, bytes)) => {
                self.pending = false;
                let image = bytes.map(|b| ctx.load_texture("video-preview",
                    egui::ColorImage::from_rgb([160, 96], &b), egui::TextureOptions::LINEAR));
                self.previews.push_back((id, image));
                if self.previews.len() > 48 { self.previews.pop_front(); }
            }
            Err(TryRecvError::Empty) => {
                if self.catalog.is_none() { ctx.request_repaint_after(Duration::from_millis(100)); }
            }
            Err(TryRecvError::Disconnected) => self.worker = None,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, play: bool) -> Option<Vec<PathBuf>> {
        self.poll(ui.ctx());
        let access = self.access?;
        if access == VideoAccess::Denied {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(12.0);
                ui.label(RichText::new("Видео на устройстве").strong().size(17.0));
                ui.label(RichText::new("Разрешите доступ к видео, чтобы видеть здесь записи камеры, загрузки и другие ролики.")
                    .color(theme::TEXT_DIM));
                if theme::pill(ui, Some(Icon::Play), "Разрешить доступ").clicked() {
                    platform::request_video_access();
                }
                if ui.link("Настройки приложения").clicked() { platform::video_settings(); }
            });
            return None;
        }
        if access == VideoAccess::Selected {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Доступ к части видео").color(theme::TEXT_DIM));
                if ui.button("Изменить выбор").clicked() { platform::request_video_access(); }
            });
        }
        let Some(c) = self.catalog.as_mut() else {
            if self.worker.is_some() {
                ui.horizontal(|ui| { ui.spinner(); ui.label("Ищу видео…"); });
            } else {
                ui.label("Не удалось загрузить список видео");
                if ui.button("Повторить").clicked() { self.reload(ui.ctx(), access); }
            }
            return None;
        };

        let mut refresh = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 98.0).max(64.0);
            let edit = egui::TextEdit::singleline(&mut self.query)
                .hint_text("Название или папка").margin(egui::Margin::symmetric(9, 10));
            if ui.add_sized([w, 38.0], edit).changed() {
                c.filter(&self.query);
                self.reset_scroll = true;
            }
            refresh = ui.add_sized([88.0, 38.0], egui::Button::new("Обновить")).clicked();
        });
        if refresh { self.reload(ui.ctx(), access); return None; }
        if c.visible.is_empty() {
            ui.label(RichText::new(if c.items.is_empty() {
                "Видео не найдены. Проверьте вкладку «Папки» или обновите список."
            } else { "Совпадений нет" }).color(theme::TEXT_DIM));
        }

        let mut chosen = None;
        let mut scroll = egui::ScrollArea::vertical().id_salt("device_videos")
            .max_height((ui.available_height() - 54.0).max(38.0)).auto_shrink([false, false]);
        if std::mem::take(&mut self.reset_scroll) { scroll = scroll.vertical_scroll_offset(0.0); }
        if !c.visible.is_empty() {
            scroll.show_rows(ui, 64.0, c.visible.len(), |ui, range| {
                for &i in &c.visible[range] {
                    let v = &c.items[i];
                    let image = self.previews.iter().find(|(id, _)| *id == v.id);
                    if image.is_none() && !self.pending && platform::sdk_int() >= 29 {
                        self.pending = self.worker.as_ref().is_some_and(|w| w.requests.send(v.id).is_ok());
                    }
                    let mark = self.selecting.then(|| c.selected.contains(&i));
                    let row = video_row(ui, v, image.and_then(|(_, tex)| tex.as_ref()), mark);
                    if row.long_touched() || row.clicked() {
                        self.selecting |= row.long_touched();
                        chosen = Some(i);
                    }
                }
            });
        }
        if let Some(i) = chosen {
            if !self.selecting { return Some(vec![c.items[i].path.clone()]); }
            c.toggle(i);
        }
        let mut result = None;
        ui.horizontal(|ui| {
            let n = c.selected.len();
            let label = match (self.selecting, n, play) {
                (false, _, _) => "Выделить".into(),
                (true, 0, _) => "Отмена".into(),
                (true, _, true) => format!("Открыть ({n})"),
                (true, _, false) => format!("Добавить ({n})"),
            };
            let button = egui::Button::new(label).min_size(vec2(136.0, 42.0));
            if ui.add_enabled(self.selecting || !c.visible.is_empty(), button).clicked() {
                if n > 0 { result = Some(c.selection()); } else { self.selecting = !self.selecting; }
            }
            if self.selecting && n > 0 {
                if ui.button("Отмена").clicked() { self.selecting = false; c.selected.clear(); }
            } else {
                ui.label(RichText::new(format!("Видео · {}", c.visible.len())).color(theme::TEXT_DIM));
            }
        });
        result
    }
}

fn video_row(ui: &mut Ui, v: &Video, image: Option<&TextureHandle>, mark: Option<bool>) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 64.0), Sense::click());
    let p = ui.painter_at(rect);
    let bg = if mark == Some(true) { theme::ACCENT.gamma_multiply(0.24) }
        else if r.is_pointer_button_down_on() { theme::SURFACE_HI } else { theme::SURFACE };
    p.rect_filled(rect, 9.0, bg);
    let thumb = Rect::from_min_size(rect.min + vec2(5.0, 5.0), vec2(90.0, 54.0));
    if let Some(t) = image {
        p.image(t.id(), thumb, Rect::from_min_max(pos2(0.,0.), pos2(1.,1.)), Color32::WHITE);
    } else {
        p.rect_filled(thumb, 6.0, theme::SURFACE_HI);
        theme::paint_icon(&p, Rect::from_center_size(thumb.center(), vec2(24.,24.)), Icon::Play, theme::TEXT_DIM);
    }
    if v.duration > 0 {
        let text = crate::app::format_time(v.duration);
        let end = thumb.right_bottom() - vec2(2.,2.);
        let width = text.len() as f32 * 7.0 + 8.0;
        p.rect_filled(Rect::from_min_max(end-vec2(width,16.),end), 4., Color32::from_black_alpha(200));
        p.text(end-vec2(4.,2.), Align2::RIGHT_BOTTOM, text, FontId::monospace(11.0), Color32::WHITE);
    }
    let start = rect.min + vec2(105., 10.);
    let width = (rect.right()-start.x-if mark.is_some() { 36. } else { 8. }).max(8.);
    let name = v.path.file_name().unwrap_or_default().to_string_lossy();
    let folder = v.path.parent().and_then(|d| d.file_name()).unwrap_or_default().to_string_lossy();
    let size = if v.bytes >= 1 << 30 { format!("{:.1} ГБ", v.bytes as f64 / 1073741824.) }
        else if v.bytes >= 1 << 20 { format!("{:.1} МБ", v.bytes as f64 / 1048576.) }
        else { format!("{} КБ", v.bytes.div_euclid(1024).max(1)) };
    for (offset, text, font, color) in [(0., name.into_owned(), 15., theme::TEXT),
        (24., format!("{folder}  ·  {size}"), 12.5, theme::TEXT_DIM)] {
        let mut job = egui::text::LayoutJob::simple_singleline(text, FontId::proportional(font), color);
        job.wrap.max_width = width;
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        p.galley(start + vec2(0., offset), p.layout_job(job), color);
    }
    if let Some(selected) = mark {
        let center = rect.right_center()-vec2(18.,0.);
        if selected {
            p.circle_filled(center, 10., theme::ACCENT);
            p.line_segment([center+vec2(-5.,0.),center+vec2(-1.,4.)], (2.,Color32::WHITE));
            p.line_segment([center+vec2(-1.,4.),center+vec2(5.,-4.)], (2.,Color32::WHITE));
        } else {
            p.circle_stroke(center, 9., (1.5,theme::TEXT_DIM));
        }
    }
    r
}
