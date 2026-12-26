//! Початковий екран: великі кнопки для частих справ і останні документи.

use crate::{
    kep_crypto::now,
    look::{self, icons},
    recent::{List, Recent, when},
};
use eframe::egui::{self, Align, FontId, Frame, Key, Layout, Margin, RichText, ScrollArea, Sense, Stroke, TextStyle, Ui, pos2, vec2};
use std::path::PathBuf;

pub enum Answer {
    Open,
    Scan,
    /// Вибрати підписаний файл.
    Check,
    /// Вибрати документ і одразу відкрити вікно друку.
    Print,
    Recent(PathBuf),
}

#[derive(Default)]
pub struct Start {
    search: String,
}

const CARD_HEIGHT: f32 = 150.0;
const ROW: f32 = 58.0;

impl Start {
    /// `scanner` - назва сканера, якщо його вже вибрано.
    pub fn show(&mut self, ui: &mut Ui, recent: &mut List, remember: bool, scanner: Option<&str>) -> Option<Answer> {
        let mut answer = None;
        let side = (ui.available_width() * 0.04).clamp(16.0, 56.0) as i8;
        Frame::new().inner_margin(Margin { left: side, right: 0, top: 24, bottom: 0 }).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                // Стрічка гортання лишається біля краю вікна, а вміст - із полем.
                let width = (ui.available_width() - f32::from(side)).min(1240.0);
                ui.set_max_width(width);
                self.header(ui, !recent.0.is_empty());
                ui.add_space(16.0);
                answer = cards(ui, width, scanner);
                ui.add_space(22.0);
                let chosen = self.documents(ui, recent, remember);
                answer = answer.take().or(chosen);
                ui.add_space(24.0);
            });
        });
        answer
    }

    fn header(&mut self, ui: &mut Ui, searchable: bool) {
        let weak = look::colors(ui).weak;
        let title = |ui: &mut Ui| {
            ui.vertical(|ui| {
                ui.label(look::bold("З чого почнемо?", 28.0));
                ui.label(RichText::new("Перетягніть файл у будь-яке місце вікна").color(weak));
            });
        };
        if !searchable {
            return title(ui);
        }
        let field = |ui: &mut Ui, text: &mut String, width: f32| {
            let c = look::colors(ui);
            Frame::new().fill(c.field).stroke(Stroke::new(1.0, c.line)).corner_radius(10).inner_margin(Margin::symmetric(10, 4)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    look::picture(ui, 18.0, icons::SEARCH, c.weak);
                    let edit = egui::TextEdit::singleline(text).hint_text("Знайти серед останніх").frame(Frame::NONE).min_size(vec2(0.0, 28.0)).align(egui::Align2::LEFT_CENTER).desired_width(width);
                    let edit = ui.add(edit);
                    if edit.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                        text.clear();
                    }
                });
            });
        };
        if ui.available_width() > 640.0 {
            ui.horizontal(|ui| {
                title(ui);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.allocate_ui_with_layout(vec2(290.0, 40.0), Layout::left_to_right(Align::Center), |ui| field(ui, &mut self.search, 230.0));
                });
            });
        } else {
            title(ui);
            ui.add_space(6.0);
            field(ui, &mut self.search, f32::INFINITY);
        }
    }

    fn documents(&mut self, ui: &mut Ui, recent: &mut List, remember: bool) -> Option<Answer> {
        let c = look::colors(ui);
        if recent.0.is_empty() {
            if remember {
                ui.label(RichText::new("Тут з'являться останні документи.").color(c.weak));
            }
            return None;
        }
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.heading("Останні документи");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let hint = "Прибрати всі записи з цього списку. Самі файли залишаться.";
                clear = look::tool(ui, icons::CLOSE, Some("Очистити список"), hint).clicked();
            });
        });
        ui.add_space(4.0);
        let words = self.search.to_lowercase();
        let found = |r: &&Recent| words.split_whitespace().all(|w| r.path.to_string_lossy().to_lowercase().contains(w));
        let (mut open, mut remove, now) = (None, None, now());
        let mut any = false;
        ui.spacing_mut().item_spacing.y = 2.0;
        for r in recent.0.iter().filter(found) {
            any = true;
            let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, r.name()));
            response.context_menu(|ui| {
                if ui.button("Прибрати зі списку").clicked() {
                    remove = Some(r.path.clone());
                    ui.close();
                }
            });
            if !ui.is_rect_visible(rect) {
                continue;
            }
            if response.hovered() || response.has_focus() {
                ui.painter().rect_filled(rect, 12, c.accent_soft);
            }
            let extension = r.path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            let (icon, color) = match (&*extension, r.signed) {
                (_, Some(true)) => (icons::SHIELD, c.good.text),
                (_, Some(false)) => (icons::WARN, c.warn.text),
                ("jpg" | "jpeg" | "png" | "bmp" | "webp" | "tif" | "tiff", _) => (icons::IMAGE, c.accent_text),
                _ => (icons::FILE, c.accent_text),
            };
            look::icon(ui.painter(), pos2(rect.min.x + 30.0, rect.center().y), 26.0, icon, color);
            let folder = r.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let status = match r.signed {
                Some(true) => "підпис дійсний, ",
                Some(false) => "підпис не підтверджено, ",
                None => "",
            };
            let about = format!("Сторінок: {}, {status}{folder}", r.pages);
            let line = |text: String, font: FontId, color| {
                let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
                job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - 170.0).max(40.0));
                ui.painter().layout_job(job)
            };
            let bold = FontId::new(15.0, TextStyle::Heading.resolve(ui.style()).family);
            let (name, about) = (line(r.name(), bold, c.text), line(about, FontId::proportional(13.0), c.weak));
            ui.painter().galley(pos2(rect.min.x + 60.0, rect.min.y + 8.0), name, c.text);
            ui.painter().galley(pos2(rect.min.x + 60.0, rect.min.y + 31.0), about, c.weak);
            look::note(ui.painter(), pos2(rect.max.x - 16.0, rect.center().y), &when(r.opened, now), c.weak);
            if response.on_hover_text(r.path.to_string_lossy()).clicked() {
                open = Some(Answer::Recent(r.path.clone()));
            }
        }
        if !any {
            ui.label(RichText::new("Серед останніх документів такого немає.").color(c.weak));
        }
        if clear {
            recent.clear();
            self.search.clear();
        } else if let Some(path) = remove {
            recent.remove(&path);
        }
        open
    }
}

fn cards(ui: &mut Ui, width: f32, scanner: Option<&str>) -> Option<Answer> {
    const GAP: f32 = 14.0;
    let tints = &look::colors(ui).cards;
    let columns = if width >= 780.0 { 4 } else if width >= 330.0 { 2 } else { 1 };
    let size = vec2((width - GAP * (columns - 1) as f32) / columns as f32, CARD_HEIGHT);
    let scanner = scanner.unwrap_or("Спершу виберіть сканер");
    let all = [
        (icons::OPEN, "Відкрити", "PDF, Word, зображення, .p7s, .asice"),
        (icons::SCAN, "Сканувати", scanner),
        (icons::SHIELD, "Перевірити підпис", "Файл із КЕП і протокол перевірки"),
        (icons::PRINT, "Надрукувати", "Документ або конверт А6"),
    ];
    let mut clicked = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(GAP, GAP);
        for (row, items) in all.chunks(columns).enumerate() {
            ui.horizontal(|ui| {
                for (i, (icon, title, about)) in items.iter().enumerate() {
                    let at = row * columns + i;
                    if look::card(ui, size, tints[at], icon, title, about).clicked() {
                        clicked = Some(at);
                    }
                }
            });
        }
    });
    [Answer::Open, Answer::Scan, Answer::Check, Answer::Print].into_iter().nth(clicked?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn frame(ctx: &egui::Context, start: &mut Start, list: &mut List, width: f32, events: Vec<egui::Event>) -> Option<Answer> {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 900.0));
        let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let mut answer = None;
        let mut output = ctx.run_ui(input, |ui| answer = start.show(ui, list, true, None));
        output.textures_delta.clear();
        answer
    }

    fn click(ctx: &egui::Context, start: &mut Start, list: &mut List, width: f32, pos: egui::Pos2) -> Option<Answer> {
        let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        frame(ctx, start, list, width, vec![egui::Event::PointerMoved(pos)]);
        frame(ctx, start, list, width, vec![button(true)]);
        frame(ctx, start, list, width, vec![button(false)])
    }

    #[test]
    fn cards_and_documents_answer_to_clicks() {
        let (ctx, mut start) = (egui::Context::default(), Start::default());
        let mut list = List(vec![Recent::new(Path::new(r"C:\Документи\Лист.pdf"), 4)]);
        for width in [1200.0, 420.0] {
            for _ in 0..3 {
                frame(&ctx, &mut start, &mut list, width, vec![]);
            }
            // Картки займають усю ширину: перша завжди ліворуч, остання - праворуч.
            let y = if width > 780.0 { 190.0 } else { 220.0 };
            assert!(matches!(click(&ctx, &mut start, &mut list, width, pos2(80.0, y)), Some(Answer::Open)), "{width}");
            let right = click(&ctx, &mut start, &mut list, width, pos2(width - 90.0, y));
            assert!(matches!(right, Some(Answer::Print | Answer::Scan)), "{width}");
        }
        let found = (300..700).step_by(20).find_map(|y| click(&ctx, &mut start, &mut list, 1200.0, pos2(300.0, y as f32)));
        assert!(matches!(found, Some(Answer::Recent(p)) if p.ends_with("Лист.pdf")));
        // Пошук ховає зайве.
        start.search = "наказ".into();
        assert!((300..700).step_by(20).all(|y| click(&ctx, &mut start, &mut list, 1200.0, pos2(300.0, y as f32)).is_none()));
    }
}
