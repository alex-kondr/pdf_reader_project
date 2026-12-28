//! Права панель штампів, менеджер шаблонів і живий макет.

use super::{Date, Grid, Placed, Rect, Slot, Stamping, ink_finder::Ink, ink_finder::{MAX_EMPTY, TOLERANCE}, moved};
use crate::{
    config::StampSettings,
    look,
    pdf_engine::{
        DocId,
        page_model::Page,
        stamping::{Look, Picture, StampReply, StampRequest},
    },
    viewer::Overlay,
};
use eframe::egui::{self, Color32, ColorImage, Key, Modifiers, RichText, TextureHandle, TextureOptions, Ui, vec2};
use std::{collections::HashMap, sync::Arc};

/// Місце одного штампа на сторінці.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Spot {
    /// Де штамп стояв би без пошуку місця.
    home: Rect,
    /// Поточне місце.
    rect: Rect,
    /// Прозора смуга знизу.
    empty: f32,
    /// Користувач поставив штамп сам: більше не рухаємо.
    manual: bool,
}

/// Стан штампування одного документа.
#[derive(Default)]
pub struct Draft {
    pub number: String,
    /// Верхній і нижній штампи.
    spots: [Option<Spot>; 2],
    /// Сторінка, яку просили перевірити, і що там знайдено.
    asked: Option<Page>,
    ink: Option<Arc<Ink>>,
    stamped: bool,
    /// Документ має перевірений підпис: верхній штамп - «КЕП».
    pub kep: bool,
}

impl Draft {
    pub fn is_stamped(&self) -> bool {
        self.stamped
    }

    /// Документ збережено: першу сторінку треба перевірити наново.
    pub fn file_changed(&mut self, stamped: bool) {
        self.asked = None;
        if stamped {
            self.number.clear();
        }
    }

    /// `stamps` - місце на А4 і прозора смуга знизу.
    fn place(&mut self, grid: &Grid, stamps: [Option<(Rect, f32)>; 2]) {
        let homes = stamps.map(|s| s.map(|s| grid.home(s.0)));
        // Нічого не змінилося: шукати місце наново не треба.
        if std::array::from_fn(|i| self.spots[i].map(|s| s.home)) == homes {
            return;
        }
        for (i, home) in homes.into_iter().enumerate() {
            let old = self.spots[i].filter(|s| s.manual);
            let empty = stamps[i].map_or(0.0, |s| s.1);
            self.spots[i] = home.map(|home| match old {
                // Інший штамп лишається там, куди перетягнули попередній.
                Some(old) => {
                    let shift = [old.rect[0] - old.home[0], old.rect[1] - old.home[1]];
                    Spot { home, rect: grid.clamp(moved(home, shift)), empty, manual: true }
                }
                None => Spot { home, rect: home, empty, manual: false },
            });
        }
        self.find_places(grid);
    }

    fn find_places(&mut self, grid: &Grid) {
        let Some(ink) = &self.ink else { return };
        let mut ink = ink.clone();
        for (i, spot) in self.spots.iter_mut().enumerate() {
            let Some(spot) = spot else { continue };
            if !spot.manual {
                spot.rect = grid.clamp(ink.place(spot.home, spot.empty, i == 0));
            }
            ink = Arc::new(ink.with_taken(spot.rect));
        }
    }

    /// Чи закриває якийсь штамп текст.
    fn covers_text(&self) -> bool {
        let Some(ink) = &self.ink else { return false };
        self.spots.iter().flatten().any(|s| ink.score(s.rect, s.empty) > TOLERANCE)
    }
}

struct Shown {
    look: Look,
    texture: TextureHandle,
    rect: Rect,
    empty: f32,
    bare: bool,
}

enum Status {
    Empty,
    Broken(String),
    Ready(TextureHandle),
}

/// Зразок для менеджера шаблонів: пікселів на пункт.
const SAMPLE: f32 = 2.0;

pub struct Panel {
    pub open: bool,
    focus_number: bool,
    pub manager: bool,
    /// Верхній і нижній штампи; `None` - не ставити.
    chosen: [Option<Slot>; 2],
    /// Для якого документа й результату перевірки КЕП вибрано верхній штамп.
    chosen_for: Option<(DocId, bool)>,
    date: String,
    /// Намальовані штампи поточного документа.
    shown: HashMap<Slot, Shown>,
    asked: HashMap<Slot, Look>,
    errors: HashMap<Slot, String>,
    slots: HashMap<Slot, Status>,
    /// Помилка останнього завантаження шаблону.
    install_error: Option<String>,
    /// Накласти, щойно буде готовий макет; `true` - в окремий файл.
    queued: Option<bool>,
}

pub enum Answer {
    /// Накласти й зберегти; `copy` - в окремий файл.
    Apply { stamping: Stamping, copy: bool },
    PickTemplate(Slot),
    DeleteTemplate(Slot),
    /// Змінено калібрування або вибір штампів.
    Settings(StampSettings),
}

/// Документ, для якого показано панель.
pub struct Subject<'a> {
    pub doc: &'a DocId,
    pub page: Page,
    /// Розмір першої сторінки, як її видно.
    pub size: [f32; 2],
    /// Пікселів екрана на пункт сторінки.
    pub zoom: f32,
    pub draft: &'a mut Draft,
}

fn slot_label(slot: Option<Slot>) -> &'static str {
    slot.map_or(tr!("Не ставити", "None"), Slot::name)
}

impl Panel {
    pub fn new(settings: &StampSettings) -> Self {
        Self {
            open: false,
            focus_number: false,
            manager: false,
            chosen: [settings.top, settings.bottom],
            chosen_for: None,
            date: Date::today().to_string(),
            shown: HashMap::new(),
            asked: HashMap::new(),
            errors: HashMap::new(),
            slots: HashMap::new(),
            install_error: None,
            queued: None,
        }
    }

    /// Відкриває панель і ставить курсор у поле номера.
    pub fn show_up(&mut self, send: &mut impl FnMut(StampRequest)) {
        if !self.open {
            // Програма могла працювати з учорашнього дня.
            self.date = Date::today().to_string();
            self.refresh(send);
        }
        self.chosen_for = None;
        (self.open, self.focus_number, self.queued) = (true, true, None);
    }

    /// Перечитує шаблони: їх могли змінити в іншому вікні.
    pub fn refresh(&mut self, send: &mut impl FnMut(StampRequest)) {
        self.asked.clear();
        self.shown.clear();
        for slot in Slot::ALL {
            send(StampRequest::Look(Look { slot, text: None, shift: [0.0; 2], scale: [SAMPLE; 2] }));
        }
    }

    fn is_sample(look: &Look) -> bool {
        look.text.is_none() && look.shift == [0.0; 2] && look.scale == [SAMPLE; 2]
    }

    /// Відповідь рушія про шаблони; решта належить документу.
    pub fn receive(&mut self, ctx: &egui::Context, reply: StampReply, send: &mut impl FnMut(StampRequest)) {
        match reply {
            StampReply::Look { look, picture } => {
                let slot = look.slot;
                let picture = picture.map(|p| p.map(|p| (load(ctx, &p), p.rect, p.empty, p.bare)));
                if Self::is_sample(&look) {
                    self.slots.insert(slot, match &picture {
                        Ok(Some((texture, ..))) => Status::Ready(texture.clone()),
                        Ok(None) => Status::Empty,
                        Err(e) => Status::Broken(e.clone()),
                    });
                }
                if self.asked.get(&slot) != Some(&look) {
                    return;
                }
                self.errors.remove(&slot);
                match picture {
                    Ok(Some((texture, rect, empty, bare))) => {
                        self.shown.insert(slot, Shown { look, texture, rect, empty: empty.min(MAX_EMPTY), bare });
                    }
                    Ok(None) => {
                        self.shown.remove(&slot);
                    }
                    Err(e) => {
                        self.shown.remove(&slot);
                        self.errors.insert(slot, e);
                    }
                }
            }
            StampReply::Installed { result, slot, .. } => {
                self.install_error = result.err().map(|e| format!("«{}»: {e}", slot.name()));
                self.refresh(send);
            }
            StampReply::Page { .. } | StampReply::Standing { .. } | StampReply::Badge(_) => {}
        }
    }

    fn date(&self) -> Option<Date> {
        Date::parse(&self.date)
    }

    fn is_ready(&self, slot: Slot) -> bool {
        matches!(self.slots.get(&slot), Some(Status::Ready(_)))
    }

    /// Вибрані штампи, для яких є шаблони.
    fn active(&self) -> [Option<Slot>; 2] {
        self.chosen.map(|s| s.filter(|s| self.is_ready(*s)))
    }

    /// Просить потрібні картинки й розставляє штампи. Повертає макет для першої сторінки.
    pub fn layout(&mut self, subject: Subject, settings: &StampSettings, mut send: impl FnMut(StampRequest)) -> Vec<Overlay> {
        let Subject { doc, page, size, zoom, draft } = subject;
        if !self.open {
            return Vec::new();
        }
        if draft.asked != Some(page) {
            draft.reset_page(page);
            send(StampRequest::Page { doc: doc.clone(), page });
        }
        if self.chosen_for.as_ref().is_none_or(|(d, kep)| d != doc || *kep != draft.kep) {
            self.chosen[0] = if draft.kep { Some(Slot::Kep) } else { settings.top };
            self.chosen_for = Some((doc.clone(), draft.kep));
        }
        let grid = Grid::of(size);
        let active = self.active();
        let date = self.date().unwrap_or_else(Date::today);
        for slot in active.into_iter().flatten() {
            let text = slot.entry_text(draft.number.trim(), date);
            let shift = if text.is_some() { settings.shift(slot) } else { [0.0; 2] };
            let look = Look { slot, text, shift, scale: grid.scale.map(|s| s * zoom) };
            if self.asked.get(&slot) != Some(&look) {
                self.asked.insert(slot, look.clone());
                send(StampRequest::Look(look));
            }
        }
        // Поки малюється новий вигляд, показуємо попередній того самого штампа.
        let shown = active.map(|s| s.and_then(|s| self.shown.get(&s)));
        let home = |s: &Shown| if s.bare { moved(s.rect, s.look.slot.beside(active[1])) } else { s.rect };
        draft.place(&grid, shown.map(|s| s.map(|s| (home(s), s.empty))));
        shown
            .into_iter()
            .zip(draft.spots)
            .enumerate()
            .filter_map(|(id, (shown, spot))| {
                let (shown, spot) = (shown?, spot?);
                let covers = draft.ink.as_ref().is_some_and(|i| i.score(spot.rect, spot.empty) > TOLERANCE);
                Some(Overlay { id, page: 0, texture: shown.texture.id(), rect: grid.to_view(spot.rect), warn: covers, standing: None })
            })
            .collect()
    }

    /// Користувач перетягнув штамп: `at` - новий лівий верхній кут у пунктах сторінки.
    pub fn drag(draft: &mut Draft, size: [f32; 2], id: usize, at: [f32; 2]) {
        let grid = Grid::of(size);
        if let Some(spot) = draft.spots.get_mut(id).and_then(Option::as_mut) {
            let height = spot.rect[3] - spot.rect[1];
            let to = [at[0] / grid.scale[0], grid.size[1] - at[1] / grid.scale[1] - height];
            let shift = [to[0] - spot.rect[0], to[1] - spot.rect[1]];
            spot.rect = grid.clamp(moved(spot.rect, shift));
            spot.manual = true;
        }
    }

    /// Що вшити в документ; `None` - макет ще малюється. Помилка - підказка користувачеві.
    fn stamping(&self, draft: &Draft, settings: &StampSettings) -> Result<Option<Stamping>, String> {
        let date = self.date().ok_or(tr!("Перевірте дату: потрібно ДД.ММ.РРРР.", "Check the date: DD.MM.YYYY is expected."))?;
        let chosen = || self.chosen.into_iter().flatten();
        if let Some(slot) = chosen().find(|s| matches!(self.slots.get(s), Some(Status::Empty | Status::Broken(_)))) {
            return Err(trf!("Для штампа «{}» не завантажено шаблон.", "No template is loaded for the “{}” stamp.", slot.name()));
        }
        let number = draft.number.trim().to_owned();
        let bottom = self.chosen[1];
        if bottom.is_some() && number.is_empty() {
            return Err(tr!("Введіть вхідний номер.", "Enter the incoming number.").into());
        }
        if !chosen().all(|s| self.is_ready(s)) {
            return Ok(None);
        }
        let mut stamps = Vec::new();
        for (slot, spot) in self.chosen.into_iter().zip(draft.spots) {
            let Some(slot) = slot else { continue };
            if let Some(e) = self.errors.get(&slot) {
                return Err(e.clone());
            }
            let text = slot.entry_text(&number, date);
            let shift = if text.is_some() { settings.shift(slot) } else { [0.0; 2] };
            // Макет має показувати саме те, що збережеться.
            let current = self.shown.get(&slot).is_some_and(|s| s.look.text == text && s.look.shift == shift);
            let Some(spot) = spot.filter(|_| current && draft.ink.is_some()) else { return Ok(None) };
            stamps.push(Placed { slot, text, shift, at: [spot.rect[0], spot.rect[1]] });
        }
        if stamps.is_empty() {
            return Err(tr!("Виберіть хоча б один штамп.", "Choose at least one stamp.").into());
        }
        Ok(Some(Stamping { number: if bottom.is_some() { number } else { String::new() }, stamps }))
    }

    /// Вміст бічної панелі. `keys` - чи належить `Enter` панелі.
    pub fn show(&mut self, ui: &mut Ui, draft: &mut Draft, size: [f32; 2], settings: &StampSettings, keys: bool) -> Vec<Answer> {
        let mut answers = Vec::new();
        let mut new = settings.clone();
        if look::panel_title(ui, tr!("Штампи", "Stamps"), tr!("Закрити (F2 або Esc)", "Close (F2 or Esc)")) {
            self.open = false;
        }
        ui.add_space(6.0);
        egui::Grid::new("stamp-fields").num_columns(2).spacing([10.0, 4.0]).show(ui, |ui| {
            ui.label(tr!("Вхідний номер", "Incoming number"));
            ui.label(tr!("Дата", "Date"));
            ui.end_row();
            let field = |text| egui::TextEdit::singleline(text).desired_width(118.0).margin(egui::Margin::symmetric(9, 6));
            let number = ui.add(field(&mut draft.number));
            if std::mem::take(&mut self.focus_number) {
                number.request_focus();
            }
            let date = ui.add(field(&mut self.date));
            ui.end_row();
            let enter = ui.input(|i| i.modifiers.is_none() && i.key_pressed(Key::Enter));
            let ours = number.lost_focus() || date.lost_focus() || ui.memory(|m| m.focused().is_none());
            if keys && enter && ours {
                self.queued = Some(false);
            } else if number.changed() || date.changed() {
                self.queued = None;
            }
            if enter || number.changed() || date.changed() {
                // Макет із новим текстом замовляється на початку наступного кадру.
                ui.ctx().request_repaint();
            }
        });
        if self.date().is_none() {
            ui.colored_label(ui.visuals().error_fg_color, tr!("Дата має бути у вигляді ДД.ММ.РРРР.", "The date must look like DD.MM.YYYY."));
        }

        for (row, (title, slots)) in [(tr!("Верхній штамп", "Top stamp"), &Slot::TOP[..]), (tr!("Нижній штамп", "Bottom stamp"), &Slot::BOTTOM[..])].into_iter().enumerate() {
            ui.add_space(8.0);
            ui.label(look::bold(title, 14.0));
            for slot in slots.iter().copied().map(Some).chain([None]) {
                let missing = slot.is_some_and(|s| matches!(self.slots.get(&s), Some(Status::Empty | Status::Broken(_))));
                let text = if missing { trf!("{} (немає шаблону)", "{} (no template)", slot_label(slot)) } else { slot_label(slot).into() };
                look::choice(ui, &mut self.chosen[row], slot, &text);
            }
        }
        // Штамп, підставлений за перевіркою підпису, не стає звичним вибором.
        new.top = if draft.kep { settings.top } else { self.chosen[0] };
        new.bottom = self.chosen[1];

        ui.add_space(6.0);
        if ui.button(tr!("Шаблони штампів...", "Stamp templates...")).clicked() {
            self.manager = true;
        }
        if let Some(slot) = self.chosen[1] {
            ui.collapsing(tr!("Положення рядка з номером", "Position of the number line"), |ui| {
                let shift = new.shift_mut(slot);
                for (axis, text) in [tr!("Праворуч, мм:", "Right, mm:"), tr!("Вниз, мм:", "Down, mm:")].into_iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(text);
                        ui.add(egui::DragValue::new(&mut shift[axis]).speed(0.1).range(-300.0..=300.0).max_decimals(1));
                    });
                }
                ui.label(RichText::new(trf!("Окремо для штампа «{}».", "Only for the “{}” stamp.", slot.name())).weak());
            });
        }

        ui.separator();
        let ready = self.stamping(draft, settings);
        let loading = self.chosen.iter().flatten().any(|s| !self.slots.contains_key(s));
        if draft.stamped {
            ui.colored_label(ui.visuals().warn_fg_color, tr!("⚠ Документ уже містить вхідний штамп.", "⚠ The document already has an incoming stamp."));
        }
        let covers = draft.covers_text();
        match self.errors.values().next() {
            Some(e) => ui.colored_label(ui.visuals().error_fg_color, e),
            None if loading => ui.label(tr!("Завантаження шаблонів...", "Loading templates...")),
            None if draft.spots.iter().all(Option::is_none) => ui.label(tr!("Штампів на сторінці немає.", "There are no stamps on the page.")),
            None if draft.ink.is_none() => ui.label(tr!("Пошук вільного місця...", "Looking for free space...")),
            None if covers => ui.colored_label(ui.visuals().warn_fg_color, tr!("⚠ Штамп закриває вміст сторінки.", "⚠ The stamp covers the page content.")),
            None => ui.label(tr!("Місце вільне.", "The place is free.")),
        };
        ui.label(RichText::new(tr!("Штампи можна перетягнути мишею.", "You can drag the stamps with the mouse.")).weak());
        if draft.spots.iter().flatten().any(|s| s.manual) && ui.button(tr!("Знайти місце автоматично", "Find a place automatically")).clicked() {
            draft.spots.iter_mut().flatten().for_each(|s| (s.manual, s.rect) = (false, s.home));
            draft.find_places(&Grid::of(size));
        }
        ui.add_space(8.0);
        let apply = look::primary(ui, tr!("Накласти штампи і зберегти", "Apply stamps and save"));
        if look::wide(ui, keys && ready.is_ok(), 38.0, apply).on_hover_text("Enter").clicked() {
            self.queued = Some(false);
        }
        let copy = egui::Button::new(tr!("Зберегти копію як...", "Save a copy as..."));
        if look::wide(ui, keys && ready.is_ok(), 32.0, copy).clicked() {
            self.queued = Some(true);
        }
        match ready {
            Err(e) => {
                self.queued = None;
                ui.label(RichText::new(e).weak());
            }
            Ok(Some(stamping)) if new == *settings => {
                answers.extend(self.queued.take().map(|copy| Answer::Apply { stamping, copy }));
            }
            Ok(_) => {}
        }
        if new != *settings {
            answers.push(Answer::Settings(new));
        }
        answers
    }

    /// Вікно з усіма шаблонами.
    pub fn show_manager(&mut self, ctx: &egui::Context, settings: &StampSettings) -> Option<Answer> {
        if !self.manager {
            return None;
        }
        let mut answer = None;
        let response = egui::Modal::new(egui::Id::unique("stamp-manager")).frame(look::modal(ctx)).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.heading(tr!("Шаблони штампів", "Stamp templates"));
            ui.label(
                RichText::new(tr!("PDF зі штампом на першій сторінці: або сам штамп, або аркуш А4 зі штампом на своєму місці. Старий файл із двома штампами теж підходить: програма візьме потрібний.", "A PDF with the stamp on its first page: either the stamp alone or an A4 sheet with the stamp in its place. An old file with two stamps works too: the program takes the one it needs."))
                    .weak(),
            );
            for slot in Slot::ALL {
                ui.separator();
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(210.0, 76.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 3.0, Color32::WHITE);
                    let status = self.slots.get(&slot);
                    if let Some(Status::Ready(texture)) = status {
                        let size = texture.resolution_vec2() / SAMPLE;
                        let fit = ((rect.width() - 8.0) / size.x).min((rect.height() - 8.0) / size.y).min(1.0);
                        let at = egui::Rect::from_center_size(rect.center(), size * fit);
                        ui.painter().image(texture.id(), at, crate::viewer::UNIT_UV, Color32::WHITE);
                    }
                    ui.vertical(|ui| {
                        let place = if slot.is_top() { tr!("верхній", "top") } else { tr!("нижній", "bottom") };
                        ui.label(RichText::new(format!("{} ({place})", slot.name())).strong());
                        let name = settings.names.get(&slot).map_or(tr!("завантажено", "loaded"), String::as_str);
                        match status {
                            None => ui.label(tr!("Перевірка...", "Checking...")),
                            Some(Status::Empty) => ui.colored_label(ui.visuals().warn_fg_color, tr!("⚠ Не завантажено", "⚠ Not loaded")),
                            Some(Status::Broken(e)) => ui.colored_label(ui.visuals().error_fg_color, e),
                            Some(Status::Ready(_)) => ui.add(egui::Label::new(format!("✔ {name}")).truncate()),
                        };
                        let empty = matches!(status, None | Some(Status::Empty));
                        ui.horizontal(|ui| {
                            if ui.button(if empty { tr!("Завантажити PDF", "Load a PDF") } else { tr!("Замінити", "Replace") }).clicked() {
                                answer = Some(Answer::PickTemplate(slot));
                            }
                            if ui.add_enabled(!empty, egui::Button::new(tr!("Видалити", "Delete"))).clicked() {
                                answer = Some(Answer::DeleteTemplate(slot));
                            }
                        });
                    });
                });
            }
            ui.separator();
            if let Some(e) = &self.install_error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.button(tr!("Закрити", "Close")).clicked()
        });
        if response.inner || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            (self.manager, self.install_error) = (false, None);
        }
        answer
    }

    /// Шаблон вилучено або замінюється.
    pub fn forget(&mut self, slot: Slot, error: Option<String>) {
        self.slots.remove(&slot);
        self.shown.remove(&slot);
        self.install_error = error;
    }
}

impl Draft {
    fn reset_page(&mut self, page: Page) {
        let number = std::mem::take(&mut self.number);
        *self = Self { number, asked: Some(page), kep: self.kep, ..Self::default() };
    }

    /// Рушій перевірив сторінку.
    pub fn receive(&mut self, page: Page, size: [f32; 2], ink: Option<Arc<Ink>>, stamped: bool) {
        if self.asked != Some(page) {
            return;
        }
        // Сторінка, яку не вдалося намалювати, вважається порожньою.
        self.ink = Some(ink.unwrap_or_else(|| Arc::new(Ink::new([1, 1], &[255]))));
        self.stamped = stamped;
        self.find_places(&Grid::of(size));
    }
}

fn load(ctx: &egui::Context, picture: &Picture) -> TextureHandle {
    let image = ColorImage::from_rgba_unmultiplied(picture.size.map(|v| v as usize), &picture.rgba);
    ctx.load_texture("stamp", image, TextureOptions::LINEAR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stamps::A4;

    const TOP: Rect = [30.0, 720.0, 230.0, 800.0];
    const BOTTOM: Rect = [380.0, 40.0, 580.0, 100.0];

    /// Панель разом із «рушієм», який відповідає порожніми картинками.
    struct Bench {
        ctx: egui::Context,
        panel: Panel,
        draft: Draft,
        settings: StampSettings,
        sent: Vec<StampRequest>,
        overlays: Vec<Overlay>,
        /// Шаблони - самі штампи, а не цілі аркуші.
        bare: bool,
    }

    impl Bench {
        fn new() -> Self {
            let settings = StampSettings::default();
            let mut sent = Vec::new();
            let mut panel = Panel::new(&settings);
            panel.show_up(&mut |r| sent.push(r));
            let ctx = egui::Context::default();
            Self { ctx, panel, draft: Draft::default(), settings, sent, overlays: Vec::new(), bare: false }
        }

        fn answer(&mut self) {
            for request in std::mem::take(&mut self.sent) {
                match request {
                    StampRequest::Look(look) => {
                        let rect = if look.slot.is_top() { TOP } else { BOTTOM };
                        let picture = Picture { rect, empty: 0.0, bare: self.bare, size: [1, 1], rgba: vec![255; 4] };
                        let reply = StampReply::Look { look, picture: Ok(Some(picture)) };
                        self.panel.receive(&self.ctx, reply, &mut |r| self.sent.push(r));
                    }
                    StampRequest::Page { page, .. } => {
                        let ink = Ink::new([595, 842], &vec![255; 595 * 842]);
                        self.draft.receive(page, A4, Some(Arc::new(ink)), false);
                    }
                    StampRequest::Install { .. } | StampRequest::Standing { .. } | StampRequest::Badge { .. } => {}
                }
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> Vec<Answer> {
            let subject = Subject { doc: &"d".into(), page: Page::main(0), size: A4, zoom: 1.0, draft: &mut self.draft };
            self.overlays = self.panel.layout(subject, &self.settings, |r| self.sent.push(r));
            let input = egui::RawInput { events, ..Default::default() };
            let mut answers = Vec::new();
            let mut output = self.ctx.run_ui(input, |ui| {
                answers.extend(self.panel.show(ui, &mut self.draft, A4, &self.settings, true));
            });
            output.textures_delta.clear();
            answers
        }
    }

    fn enter() -> egui::Event {
        egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    #[test]
    fn enter_right_after_typing_stamps_the_new_number() {
        let mut bench = Bench::new();
        for _ in 0..3 {
            bench.frame(vec![]);
            bench.answer();
        }
        assert_eq!(bench.overlays.len(), 2);
        // Шаблони ще перечитуються, а користувач уже натискає клавіші.
        bench.panel.slots.clear();
        bench.panel.refresh(&mut |r| bench.sent.push(r));
        // Без номера Enter нічого не робить.
        assert!(bench.frame(vec![enter()]).is_empty());
        bench.panel.focus_number = true;
        bench.frame(vec![]);
        // Номер і Enter в одному кадрі, як зі сканера штрихкодів.
        assert!(bench.frame(vec![egui::Event::Text("14528".into()), enter()]).is_empty());
        let mut found = Vec::new();
        for _ in 0..4 {
            found.extend(bench.frame(vec![]));
            bench.answer();
        }
        let [Answer::Apply { stamping, copy: false }] = &found[..] else { panic!("{}", found.len()) };
        assert_eq!(stamping.number, "14528");
        assert_eq!(stamping.stamps[1].at, [BOTTOM[0], BOTTOM[1]]);
        assert!(stamping.stamps[1].text.as_ref().is_some_and(|t| t.starts_with("14528/")));
        assert_eq!(stamping.stamps[0].text, None);
    }

    #[test]
    fn replaced_template_is_shown_and_bad_file_is_reported() {
        let mut bench = Bench::new();
        for _ in 0..3 {
            bench.frame(vec![]);
            bench.answer();
        }
        // Невдала заміна: старий шаблон лишається, причину видно в менеджері.
        let installed = |result| StampReply::Installed { slot: Slot::Incoming, name: "Новий.pdf".into(), result };
        bench.panel.forget(Slot::Incoming, None);
        let ctx = bench.ctx.clone();
        bench.panel.receive(&ctx, installed(Err("немає штампа".into())), &mut |r| bench.sent.push(r));
        assert_eq!(bench.panel.install_error.as_deref(), Some("«Вх»: немає штампа"));
        for _ in 0..3 {
            bench.answer();
            bench.frame(vec![]);
        }
        assert_eq!(bench.overlays.len(), 2);
        // Вдала: штамп перемальовується з нового файлу.
        bench.panel.receive(&ctx, installed(Ok(())), &mut |r| bench.sent.push(r));
        assert!(bench.panel.install_error.is_none());
        bench.frame(vec![]);
        let again = bench.sent.iter().filter(|r| matches!(r, StampRequest::Look(l) if l.slot == Slot::Incoming)).count();
        assert_eq!(again, 2, "зразок для менеджера і макет на сторінці");
    }

    #[test]
    fn dragged_stamp_stays_and_does_not_leave_the_page() {
        let mut bench = Bench::new();
        for _ in 0..3 {
            bench.frame(vec![]);
            bench.answer();
        }
        Panel::drag(&mut bench.draft, A4, 1, [100.0, 300.0]);
        bench.draft.number = "7".into();
        for _ in 0..3 {
            bench.frame(vec![]);
            bench.answer();
        }
        bench.frame(vec![]);
        let r = bench.overlays[1].rect;
        assert!((r[0] - 100.0).abs() < 0.01 && (r[1] - 300.0).abs() < 0.01, "{r:?}");
        Panel::drag(&mut bench.draft, A4, 1, [-500.0, 5000.0]);
        bench.frame(vec![]);
        let r = bench.overlays[1].rect;
        assert!(r[0] >= 0.0 && r[3] <= A4[1] + 0.01, "{r:?}");
        // Верхній штамп лишився на місці.
        assert!((bench.overlays[0].rect[0] - TOP[0]).abs() < 0.01);
    }

    #[test]
    fn every_kind_of_stamp_can_be_dragged() {
        for top in Slot::TOP {
            for bottom in Slot::BOTTOM {
                let mut bench = Bench::new();
                bench.bare = true;
                (bench.settings.top, bench.settings.bottom) = (Some(top), Some(bottom));
                bench.panel.chosen = [Some(top), Some(bottom)];
                let run = |bench: &mut Bench| {
                    for _ in 0..3 {
                        bench.frame(vec![]);
                        bench.answer();
                    }
                    bench.frame(vec![]);
                };
                run(&mut bench);
                assert_eq!(bench.overlays.len(), 2, "{top:?} {bottom:?}");
                for (id, at) in [(0, [250.0, 200.0]), (1, [60.0, 500.0])] {
                    Panel::drag(&mut bench.draft, A4, id, at);
                    // Номер змінює вигляд нижнього штампа, але не місце, куди штампи поставив користувач.
                    bench.draft.number = format!("12{id}");
                    run(&mut bench);
                    let r = bench.overlays[id].rect;
                    assert!((r[0] - at[0]).abs() < 0.01 && (r[1] - at[1]).abs() < 0.01, "{top:?} {bottom:?} {id}: {r:?}");
                }
                let stamping = bench.panel.stamping(&bench.draft, &bench.settings).unwrap().expect("усе готове до накладання");
                let height = TOP[3] - TOP[1];
                assert!((stamping.stamps[0].at[0] - 250.0).abs() < 0.01 && (stamping.stamps[0].at[1] - (A4[1] - 200.0 - height)).abs() < 0.01);
            }
        }
    }

    #[test]
    fn verified_document_gets_the_kep_stamp_only_for_itself() {
        let mut bench = Bench::new();
        let run = |bench: &mut Bench| {
            let mut answers = Vec::new();
            for _ in 0..3 {
                answers.extend(bench.frame(vec![]));
                bench.answer();
            }
            answers
        };
        let usual = bench.settings.top;
        run(&mut bench);
        assert_eq!(bench.panel.chosen[0], usual);
        // Перевірка закінчилася, коли панель уже відкрито.
        bench.draft.kep = true;
        let answers = run(&mut bench);
        assert_eq!(bench.panel.chosen[0], Some(Slot::Kep));
        assert!(!answers.iter().any(|a| matches!(a, Answer::Settings(_))), "звичний вибір не змінюється");
        // Користувач усе одно може вибрати інший штамп.
        bench.panel.chosen[0] = Some(Slot::NoKep);
        run(&mut bench);
        assert_eq!(bench.panel.chosen[0], Some(Slot::NoKep));
        bench.draft.kep = false;
        run(&mut bench);
        assert_eq!(bench.panel.chosen[0], usual);
    }
}
