//! Початковий екран: великі кнопки для частих справ і останні документи.

use crate::{
    app::size_text,
    kep_crypto::now,
    lang::{self, Language},
    look::{self, icons},
    recent::{List, Recent, when},
};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Galley, Key, Layout, Margin, Painter, Pos2, Rect, RichText, ScrollArea, Sense, Stroke,
    TextStyle, Ui, pos2, vec2,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

pub enum Answer {
    Open,
    Scan,
    /// Вибрати підписаний файл.
    Check,
    /// Вибрати документ і одразу відкрити вікно друку.
    Print,
    Recent(PathBuf),
    Speak(Language),
    /// Показати список змін.
    Changes,
}

#[derive(Default)]
pub struct Start {
    search: String,
    sizes: Sizes,
}

/// Розміри файлів. Диск у мережі може довго не відповідати, тому питаємо його не в потоці вікна.
#[derive(Default)]
struct Sizes {
    known: Arc<Mutex<HashMap<PathBuf, u64>>>,
    asked: HashSet<PathBuf>,
}

impl Sizes {
    fn ask(&mut self, ctx: &egui::Context, list: &List) {
        // Окремий потік на кожен диск чи сервер: недоступний не затримує решти.
        let mut places = HashMap::<_, Vec<PathBuf>>::new();
        for r in list.0.iter().filter(|r| !self.asked.contains(&r.path)) {
            let place = r.path.components().next().filter(|c| matches!(c, Component::Prefix(_)));
            places.entry(place.map(|p| p.as_os_str().to_owned())).or_default().push(r.path.clone());
        }
        for paths in places.into_values() {
            self.asked.extend(paths.iter().cloned());
            let (known, ctx) = (self.known.clone(), ctx.clone());
            std::thread::spawn(move || {
                for path in paths {
                    let size = std::fs::metadata(&path).map(|m| m.len());
                    let mut known = known.lock().unwrap();
                    match size {
                        Ok(size) => known.insert(path, size),
                        Err(_) => known.remove(&path),
                    };
                    ctx.request_repaint();
                }
            });
        }
    }

    fn text(&self, path: &Path) -> Option<String> {
        self.known.lock().unwrap().get(path).copied().map(size_text)
    }
}

const CARD_HEIGHT: f32 = 150.0;
const ROW: f32 = 58.0;
/// Кнопка «⋯».
const MORE: f32 = 32.0;

impl Start {
    /// Файл щойно відкрито або збережено: його розмір міг змінитися.
    pub fn changed(&mut self, path: &Path) {
        self.sizes.asked.remove(path);
    }

    /// `tiles` - показувати документи картками, `scanner` - назва сканера, якщо його вже вибрано.
    pub fn show(&mut self, ui: &mut Ui, recent: &mut List, remember: bool, tiles: &mut bool, scanner: Option<&str>) -> Option<Answer> {
        let mut answer = None;
        let side = (ui.available_width() * 0.04).clamp(16.0, 56.0) as i8;
        Frame::new().inner_margin(Margin { left: side, right: 0, top: 24, bottom: 0 }).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                // Стрічка гортання лишається біля краю вікна, а вміст - із полем.
                let width = (ui.available_width() - f32::from(side)).min(1240.0);
                ui.set_max_width(width);
                answer = self.header(ui, !recent.0.is_empty());
                ui.add_space(16.0);
                answer = answer.take().or(cards(ui, width, scanner));
                ui.add_space(22.0);
                let chosen = self.documents(ui, recent, remember, tiles);
                answer = answer.take().or(chosen);
                ui.add_space(24.0);
            });
        });
        answer
    }

    fn header(&mut self, ui: &mut Ui, searchable: bool) -> Option<Answer> {
        let weak = look::colors(ui).weak;
        let title = |ui: &mut Ui| {
            ui.vertical(|ui| {
                ui.label(look::bold(tr!("З чого почнемо?", "Where do we start?"), 28.0));
                ui.label(RichText::new(tr!("Перетягніть файл у будь-яке місце вікна", "Drop a file anywhere in the window")).color(weak));
            });
        };
        let links = |ui: &mut Ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // Мова завжди праворуч, а рядок буває заповнений з обох боків.
            let mirrored = ui.layout().prefer_right_to_left();
            let mut answer = None;
            for language in [mirrored, !mirrored] {
                if language {
                    answer = answer.take().or(look::language(ui, lang::current()).map(Answer::Speak));
                } else {
                    let text = tr!("Що нового", "What's new");
                    if look::tool(ui, icons::NEWS, Some(text), tr!("Зміни в кожній версії програми", "Changes in every version of the program")).clicked() {
                        answer = Some(Answer::Changes);
                    }
                }
                if language == mirrored {
                    let (line, _) = ui.allocate_exact_size(vec2(1.0, 20.0), Sense::hover());
                    ui.painter().rect_filled(line, 0, look::colors(ui).line);
                }
            }
            answer
        };
        let mut answer = None;
        let field = |ui: &mut Ui, text: &mut String, width: f32| {
            let c = look::colors(ui);
            Frame::new().fill(c.field).stroke(Stroke::new(1.0, c.line)).corner_radius(10).inner_margin(Margin::symmetric(10, 4)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    look::picture(ui, 18.0, icons::SEARCH, c.weak);
                    let edit = egui::TextEdit::singleline(text).hint_text(tr!("Знайти серед останніх", "Find among recent")).frame(Frame::NONE).min_size(vec2(0.0, 28.0)).align(egui::Align2::LEFT_CENTER).desired_width(width);
                    let edit = ui.add(edit);
                    if edit.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                        text.clear();
                    }
                });
            });
        };
        let wide = ui.available_width() > 860.0;
        if ui.available_width() > 560.0 {
            ui.horizontal(|ui| {
                title(ui);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    answer = links(ui);
                    if searchable && wide {
                        ui.add_space(8.0);
                        ui.allocate_ui_with_layout(vec2(290.0, 40.0), Layout::left_to_right(Align::Center), |ui| field(ui, &mut self.search, 230.0));
                    }
                });
            });
        } else {
            title(ui);
            ui.horizontal(|ui| answer = links(ui));
        }
        if searchable && !wide {
            ui.add_space(6.0);
            field(ui, &mut self.search, f32::INFINITY);
        }
        answer
    }

    fn documents(&mut self, ui: &mut Ui, recent: &mut List, remember: bool, tiles: &mut bool) -> Option<Answer> {
        let c = look::colors(ui);
        if recent.0.is_empty() {
            if remember {
                ui.label(RichText::new(tr!("Тут з'являться останні документи.", "Recent documents will appear here.")).color(c.weak));
            }
            return None;
        }
        self.sizes.ask(ui.ctx(), recent);
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.heading(tr!("Останні документи", "Recent documents"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                look::switch(ui, tiles, [(icons::LIST, tr!("Список", "List")), (icons::GRID, tr!("Картки", "Cards"))]);
                let hint = tr!("Прибрати всі записи з цього списку. Самі файли залишаться.", "Remove all entries from this list. The files themselves stay.");
                let text = Some(tr!("Очистити історію", "Clear history")).filter(|_| ui.available_width() > 170.0);
                clear = look::tool(ui, icons::TRASH, text, hint).clicked();
            });
        });
        ui.add_space(4.0);
        let words = self.search.to_lowercase();
        let found = |r: &&Recent| words.split_whitespace().all(|w| r.path.to_string_lossy().to_lowercase().contains(w));
        let found: Vec<&Recent> = recent.0.iter().filter(found).collect();
        let mut chosen = None;
        if found.is_empty() {
            ui.label(RichText::new(tr!("Серед останніх документів такого немає.", "There is nothing like that among recent documents.")).color(c.weak));
        } else if *tiles {
            self.tiles(ui, &found, &mut chosen);
        } else {
            self.list(ui, &found, &mut chosen);
        }
        if clear {
            recent.clear();
            self.search.clear();
            return None;
        }
        match chosen? {
            Choice::Open(path) => Some(Answer::Recent(path)),
            Choice::Forget(path) => {
                recent.remove(&path);
                None
            }
        }
    }

    fn list(&self, ui: &mut Ui, found: &[&Recent], chosen: &mut Option<Choice>) {
        let (c, now) = (look::colors(ui), now());
        ui.spacing_mut().item_spacing.y = 2.0;
        // У вузькому вікні для стовпців немає місця: час і розмір переходять під назву.
        let columns = ui.available_width() > 620.0;
        let places = |rect: Rect| [rect.min.x + 60.0, rect.max.x - 290.0, rect.max.x - 120.0];
        if columns {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
            let titles = [tr!("Назва", "Name"), tr!("Відкрито", "Opened"), tr!("Розмір", "Size")];
            for (x, title) in places(rect).into_iter().zip(titles) {
                ui.painter().text(pos2(x, rect.center().y), Align2::LEFT_CENTER, title, FontId::proportional(13.0), c.weak);
            }
            ui.painter().hline(rect.x_range(), rect.max.y, Stroke::new(1.0, c.line));
        }
        for r in found {
            let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
            let more = Align2::RIGHT_CENTER.align_size_within_rect(vec2(MORE, MORE), rect.shrink(8.0));
            if !entry(ui, r, &response, more, chosen) {
                continue;
            }
            let (time, size) = (when(r.opened, now), self.sizes.text(&r.path).unwrap_or_default());
            let [name_at, time_at, size_at] = places(rect);
            sheet(ui.painter(), pos2(rect.min.x + 30.0, rect.center().y), 32.0, r, c);
            let mut about = vec![pages(r), status(r).to_owned(), folder(r)];
            if columns {
                for (x, text) in [(time_at, time), (size_at, size)] {
                    ui.painter().text(pos2(x, rect.center().y), Align2::LEFT_CENTER, text, FontId::proportional(13.5), c.weak);
                }
            } else {
                about.splice(0..1, [time, size]);
            }
            about.retain(|t| !t.is_empty());
            let width = (if columns { time_at - 16.0 } else { more.min.x - 8.0 }) - name_at;
            let (name, about) = (line(ui, r.name(), 15.0, c.text, width, 1), line(ui, about.join(", "), 13.0, c.weak, width, 1));
            ui.painter().galley(pos2(name_at, rect.min.y + 8.0), name, c.text);
            ui.painter().galley(pos2(name_at, rect.min.y + 31.0), about, c.weak);
        }
    }

    fn tiles(&self, ui: &mut Ui, found: &[&Recent], chosen: &mut Option<Choice>) {
        const GAP: f32 = 12.0;
        let (c, now) = (look::colors(ui), now());
        let width = ui.available_width();
        let columns = ((width + GAP) / (210.0 + GAP)).floor().max(1.0);
        let size = vec2((width - GAP * (columns - 1.0)) / columns, 158.0);
        ui.spacing_mut().item_spacing = vec2(GAP, GAP);
        for row in found.chunks(columns as usize) {
            ui.horizontal(|ui| {
                for r in row {
                    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                    ui.painter().rect(rect, 12, c.field, Stroke::new(1.0, c.line), egui::StrokeKind::Inside);
                    let more = Align2::RIGHT_TOP.align_size_within_rect(vec2(MORE, MORE), rect.shrink(8.0));
                    if !entry(ui, r, &response, more, chosen) {
                        continue;
                    }
                    let left = rect.min.x + 16.0;
                    sheet(ui.painter(), pos2(left + 18.0, rect.min.y + 38.0), 46.0, r, c);
                    let wide = rect.width() - 32.0;
                    let name = line(ui, r.name(), 14.5, c.text, wide, 2);
                    let mut about = vec![when(r.opened, now), self.sizes.text(&r.path).unwrap_or_default()];
                    about.retain(|t| !t.is_empty());
                    let about = line(ui, about.join(" · "), 12.5, c.weak, wide, 1);
                    let under = [pages(r), status(r).to_owned()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>();
                    let under = line(ui, under.join(", "), 12.5, c.weak, wide, 1);
                    ui.painter().galley(pos2(left, rect.min.y + 70.0), name, c.text);
                    ui.painter().galley(pos2(left, rect.max.y - 44.0), about, c.weak);
                    ui.painter().galley(pos2(left, rect.max.y - 26.0), under, c.weak);
                }
            });
        }
    }
}

enum Choice {
    Open(PathBuf),
    Forget(PathBuf),
}

/// Клацання, меню й тло одного документа. `false` - його не видно, малювати нічого.
fn entry(ui: &mut Ui, r: &Recent, response: &egui::Response, more: Rect, chosen: &mut Option<Choice>) -> bool {
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, r.name()));
    let button = ui.interact(more, ui.scope_id().with(("more", &r.path)), Sense::click());
    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tr!("Дії з документом", "Document actions")));
    let mut menu = |ui: &mut Ui| {
        ui.set_min_width(190.0);
        if ui.button(tr!("Відкрити", "Open")).clicked() {
            *chosen = Some(Choice::Open(r.path.clone()));
            ui.close();
        }
        if ui.button(tr!("Видалити з історії", "Remove from history")).on_hover_text(tr!("Сам файл залишиться на місці.", "The file itself stays where it is.")).clicked() {
            *chosen = Some(Choice::Forget(r.path.clone()));
            ui.close();
        }
    };
    let opened = egui::Popup::menu(&button).align(egui::RectAlign::BOTTOM_END).show(&mut menu).is_some();
    response.context_menu(&mut menu);
    if response.clicked() {
        *chosen = Some(Choice::Open(r.path.clone()));
    }
    if !ui.is_rect_visible(response.rect) {
        return false;
    }
    let c = look::colors(ui);
    if response.hovered() || response.has_focus() || button.hovered() || opened {
        ui.painter().rect_filled(response.rect, 12, c.accent_soft);
    }
    if button.hovered() || button.has_focus() || opened {
        ui.painter().rect_filled(more, 8, c.hover);
    }
    look::icon(ui.painter(), more.center(), 20.0, icons::MORE, c.weak);
    if !opened {
        response.clone().on_hover_text(r.path.to_string_lossy());
    }
    true
}

fn line(ui: &Ui, text: String, size: f32, color: Color32, width: f32, rows: usize) -> Arc<Galley> {
    let font = if size > 14.0 { FontId::new(size, TextStyle::Heading.resolve(ui.style()).family) } else { FontId::proportional(size) };
    let mut job = egui::text::LayoutJob::simple(text, font, color, width.max(40.0));
    // Назви файлів бувають без жодного пробілу.
    (job.wrap.max_rows, job.wrap.break_anywhere) = (rows, true);
    ui.painter().layout_job(job)
}

fn pages(r: &Recent) -> String {
    trf!("Сторінок: {}", "Pages: {}", r.pages)
}

fn status(r: &Recent) -> &'static str {
    match r.signed {
        Some(true) => tr!("підпис дійсний", "valid signature"),
        Some(false) => tr!("підпис не підтверджено", "signature not confirmed"),
        None => "",
    }
}

fn folder(r: &Recent) -> String {
    r.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Аркуш із кольоровою позначкою типу файлу, а для підписаного - ще й зі щитом.
fn sheet(painter: &Painter, center: Pos2, size: f32, r: &Recent, c: &look::Colors) {
    let extension = r.path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let color = match &*extension {
        "pdf" => 0xD6_33_33,
        "doc" | "docx" | "rtf" => 0x2B_5F_C4,
        "jpg" | "jpeg" | "png" | "bmp" | "webp" | "tif" | "tiff" => 0x7A_4F_C9,
        "p7s" | "p7m" | "asice" | "asics" | "sce" => 0x1D_7A_4A,
        _ => 0x5C_69_80,
    };
    let color = Color32::from_rgb((color >> 16) as u8, (color >> 8) as u8, color as u8);
    look::icon(painter, center, size * 1.25, icons::FILE, c.weak);
    let font = FontId::new(size * 0.27, egui::FontFamily::Proportional);
    let text = painter.layout_no_wrap(extension.to_uppercase(), font, Color32::WHITE);
    let badge = Rect::from_center_size(center + vec2(-size * 0.08, size * 0.17), text.size() + vec2(size * 0.18, size * 0.04));
    painter.rect_filled(badge, 3, color);
    painter.galley(badge.center() - text.size() / 2.0, text, Color32::WHITE);
    let (icon, tint) = match r.signed {
        Some(true) => (icons::SHIELD, c.good),
        Some(false) => (icons::WARN, c.warn),
        None => return,
    };
    let at = center + vec2(size * 0.42, -size * 0.34);
    painter.circle_filled(at, size * 0.27, tint.back);
    look::icon(painter, at, size * 0.4, icon, tint.text);
}

fn cards(ui: &mut Ui, width: f32, scanner: Option<&str>) -> Option<Answer> {
    const GAP: f32 = 14.0;
    let tints = &look::colors(ui).cards;
    let columns = if width >= 780.0 { 4 } else if width >= 330.0 { 2 } else { 1 };
    let size = vec2((width - GAP * (columns - 1) as f32) / columns as f32, CARD_HEIGHT);
    let scanner = scanner.unwrap_or(tr!("Спершу виберіть сканер", "Choose a scanner first"));
    let all = [
        (icons::OPEN, tr!("Відкрити", "Open"), tr!("PDF, Word, зображення, .p7s, .asice", "PDF, Word, images, .p7s, .asice")),
        (icons::SCAN, tr!("Сканувати", "Scan"), scanner),
        (icons::SHIELD, tr!("Перевірити підпис", "Verify a signature"), tr!("Файл із КЕП і протокол перевірки", "A signed file and the verification report")),
        (icons::PRINT, tr!("Надрукувати", "Print"), tr!("Документ або конверт А6", "A document or an A6 envelope")),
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

    thread_local!(static TILES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

    fn start_tiles() -> bool {
        TILES.get()
    }

    fn frame(ctx: &egui::Context, start: &mut Start, list: &mut List, width: f32, events: Vec<egui::Event>) -> Option<Answer> {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 900.0));
        let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let mut answer = None;
        let mut output = ctx.run_ui(input, |ui| answer = start.show(ui, list, true, &mut start_tiles(), None));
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

    #[test]
    fn menu_removes_one_document_from_history() {
        let ctx = egui::Context::default();
        for tiles in [false, true] {
            TILES.set(tiles);
            let mut start = Start::default();
            let entry = |name: &str| Recent::new(Path::new(&format!(r"Z:\немає такої папки\{name}.pdf")), 4);
            let mut list = List(vec![entry("Перший"), entry("Другий")]);
            for _ in 0..3 {
                frame(&ctx, &mut start, &mut list, 1200.0, vec![]);
            }
            // Кнопка «⋯» першого документа: у списку - біля правого краю, на картці - в її куті.
            let x = |i: i32| if tiles { 180.0 + i as f32 * 4.0 } else { 1100.0 + i as f32 * 4.0 };
            let place = (300..520).step_by(12).find_map(|y| {
                (0..22).find_map(|i| {
                    let at = pos2(x(i), y as f32);
                    frame(&ctx, &mut start, &mut list, 1200.0, vec![egui::Event::PointerMoved(at)]);
                    let answer = click(&ctx, &mut start, &mut list, 1200.0, at);
                    frame(&ctx, &mut start, &mut list, 1200.0, vec![]);
                    (answer.is_none() && egui::Popup::is_any_open(&ctx)).then_some(at)
                })
            });
            let place = place.expect("меню не відкрилося");
            let mut tries = (10..90).step_by(8).flat_map(|y| [(-60, y), (30, y)]);
            let removed = tries.any(|(x, y)| {
                if !egui::Popup::is_any_open(&ctx) {
                    click(&ctx, &mut start, &mut list, 1200.0, place);
                    frame(&ctx, &mut start, &mut list, 1200.0, vec![]);
                }
                click(&ctx, &mut start, &mut list, 1200.0, place + vec2(x as f32, y as f32));
                list.0.len() == 1
            });
            assert!(removed && list.0[0].name() == "Другий.pdf", "{tiles}");
            egui::Popup::close_all(&ctx);
        }
    }
}
