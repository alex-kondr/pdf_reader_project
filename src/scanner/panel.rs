//! Вікно налаштування сканерів: профілі кнопок, пошук пристроїв, завантаження модуля.

use super::{Device, Driver, Place, Profile, ScanSettings, Shades, Source, naps2, titles};
use eframe::egui::{self, Key, Modifiers, RichText, Ui};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub enum Answer {
    /// Опитати ці драйвери.
    Search(Vec<Driver>),
    Install(Arc<AtomicBool>),
    Settings(ScanSettings),
    Scan(Profile),
}

struct Installing {
    done: u64,
    total: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    selected: usize,
    devices: Vec<Device>,
    /// Драйвери, відповіді яких ще чекаємо.
    searching: Vec<Driver>,
    network_asked: bool,
    installing: Option<Installing>,
    module: bool,
    error: Option<String>,
    /// Натиснуто «Оновити список».
    again: bool,
}

const LOCAL: [Driver; 2] = [Driver::Twain, Driver::Wia];

impl Panel {
    /// Відкриває вікно на профілі `index` і одразу шукає під'єднані сканери.
    pub fn show_up(&mut self, index: usize) -> Vec<Answer> {
        (self.open, self.selected, self.error) = (true, index, None);
        self.module = naps2::find().is_some();
        self.search(LOCAL.to_vec())
    }

    fn search(&mut self, drivers: Vec<Driver>) -> Vec<Answer> {
        let new: Vec<Driver> = drivers.into_iter().filter(|d| !self.searching.contains(d)).collect();
        self.searching.extend(&new);
        if new.is_empty() { Vec::new() } else { vec![Answer::Search(new)] }
    }

    pub fn found(&mut self, driver: Driver, result: Result<Vec<Device>, String>) {
        self.searching.retain(|d| *d != driver);
        self.devices.retain(|d| d.driver != driver);
        match result {
            Ok(devices) => self.devices.extend(devices),
            Err(e) => self.error = Some(e),
        }
        self.devices.sort_by(|a, b| (&a.name, a.driver.label()).cmp(&(&b.name, b.driver.label())));
    }

    pub fn progress(&mut self, done: u64, total: u64) {
        if let Some(i) = &mut self.installing {
            (i.done, i.total) = (done, total);
        }
    }

    /// Модуль встановлено: тепер видно й сканери TWAIN.
    pub fn installed(&mut self, result: Result<(), String>) -> Vec<Answer> {
        self.installing = None;
        self.module = naps2::find().is_some();
        match result {
            Ok(()) => self.search(LOCAL.to_vec()),
            Err(e) => {
                self.error = Some(e);
                Vec::new()
            }
        }
    }

    /// `busy` - сканування вже йде.
    pub fn show(&mut self, ctx: &egui::Context, settings: &ScanSettings, busy: bool) -> Vec<Answer> {
        let mut answers = Vec::new();
        if !self.open {
            return answers;
        }
        let mut new = settings.clone();
        let popup = egui::Popup::is_any_open(ctx);
        let mut close = false;
        egui::Modal::new(egui::Id::unique("scanners")).show(ctx, |ui| {
            ui.set_width(470.0);
            let names = titles(&new.profiles);
            ui.heading("Сканери");
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                for (i, title) in names.iter().enumerate() {
                    ui.selectable_value(&mut self.selected, i, title);
                }
                let hint = "Додати на панель ще одну кнопку: для іншого сканера або з іншими налаштуваннями";
                if ui.button("+").on_hover_text(hint).clicked() {
                    new.profiles.push(Profile::default());
                    self.selected = new.profiles.len() - 1;
                }
            });
            ui.separator();
            self.selected = self.selected.min(new.profiles.len().saturating_sub(1));
            if let Some(profile) = new.profiles.get_mut(self.selected) {
                let network = self.devices_ui(ui, profile);
                if network {
                    self.network_asked = true;
                    answers.extend(self.search(vec![Driver::Escl]));
                }
                options_ui(ui, profile);
            }
            if let Some(e) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            self.module_ui(ui, &mut answers);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let ready = new.profiles.get(self.selected).filter(|p| !p.device.is_empty());
                let button = egui::Button::new(RichText::new("Сканувати").strong());
                if ui.add_enabled(ready.is_some() && !busy, button).clicked()
                    && let Some(profile) = ready
                {
                    answers.push(Answer::Scan(profile.clone()));
                    close = true;
                }
                close |= ui.button("Закрити").clicked();
                // Остання кнопка лишається: сканувати має бути чим.
                if new.profiles.len() > 1 {
                    let hint = "Кнопка зникне з панелі разом з її налаштуваннями. Сам сканер лишиться доступним.";
                    if ui.button("Прибрати сканер з панелі").on_hover_text(hint).clicked() {
                        new.profiles.remove(self.selected);
                    }
                }
            });
        });
        if close || !popup && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.open = false;
        }
        if new != *settings {
            answers.insert(0, Answer::Settings(new));
        }
        // Пошук замовляють кнопкою всередині вікна.
        if std::mem::take(&mut self.again) {
            answers.extend(self.search(LOCAL.to_vec()));
        }
        answers
    }

    /// Повертає `true`, якщо просять шукати в мережі.
    fn devices_ui(&mut self, ui: &mut Ui, profile: &mut Profile) -> bool {
        let mut network = false;
        ui.horizontal(|ui| {
            ui.label("Назва кнопки:");
            let hint = profile.device_title();
            ui.add(egui::TextEdit::singleline(&mut profile.label).hint_text(hint).desired_width(260.0).char_limit(40))
                .on_hover_text("Якщо нічого не вписати, кнопка називатиметься як сканер.");
        });
        ui.add_space(4.0);
        let shown = match profile.device.as_str() {
            "" => "Оберіть сканер".to_owned(),
            name => format!("{name} ({})", profile.driver.label()),
        };
        egui::ComboBox::from_id_salt("scanner").width(450.0).truncate().selected_text(shown).show_ui(ui, |ui| {
            for device in &self.devices {
                let current = (profile.driver, &profile.device) == (device.driver, &device.name);
                if ui.selectable_label(current, format!("{} ({})", device.name, device.driver.label())).clicked() {
                    (profile.driver, profile.device) = (device.driver, device.name.clone());
                }
            }
            if self.devices.is_empty() {
                ui.label(RichText::new("Сканерів не знайдено").weak());
            }
        });
        ui.horizontal(|ui| {
            self.again |= ui.add_enabled(self.searching.is_empty(), egui::Button::new("Оновити список")).clicked();
            let hint = "Знайти мережеві сканери без драйвера (AirScan / eSCL).\n\
                        Windows може запитати дозвіл брандмауера для модуля сканування: дозвольте приватні мережі.";
            let button = egui::Button::new("Шукати в мережі");
            network = ui.add_enabled(self.module && self.searching.is_empty(), button).on_hover_text(hint).clicked();
            if !self.searching.is_empty() {
                ui.spinner();
                ui.label(RichText::new("Пошук сканерів...").weak());
            } else if !profile.device.is_empty() {
                let searched = profile.driver != Driver::Escl || self.network_asked;
                if searched && !self.devices.iter().any(|d| (d.driver, &d.name) == (profile.driver, &profile.device)) {
                    ui.colored_label(ui.visuals().warn_fg_color, "Цього сканера зараз немає.");
                }
            }
        });
        network
    }

    fn module_ui(&mut self, ui: &mut Ui, answers: &mut Vec<Answer>) {
        if self.module {
            return;
        }
        ui.add_space(6.0);
        ui.separator();
        ui.label("Зараз працюють лише сканери з драйвером WIA. Для TWAIN, двостороннього сканування й мережевих сканерів потрібен безкоштовний модуль NAPS2.");
        ui.horizontal(|ui| match &self.installing {
            Some(i) => {
                let share = if i.total > 0 { i.done as f32 / i.total as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(share).desired_width(320.0).show_percentage());
                if ui.button("Скасувати").clicked() {
                    i.cancel.store(true, Ordering::Relaxed);
                }
            }
            None => {
                let hint = "Завантажується з офіційної сторінки NAPS2 на GitHub, контрольна сума перевіряється.";
                if ui.button(format!("Завантажити модуль ({} МБ)", naps2::SIZE_MB)).on_hover_text(hint).clicked() {
                    let cancel = Arc::new(AtomicBool::new(false));
                    self.error = None;
                    self.installing = Some(Installing { done: 0, total: 0, cancel: cancel.clone() });
                    answers.push(Answer::Install(cancel));
                }
            }
        });
    }
}

fn options_ui(ui: &mut Ui, profile: &mut Profile) {
    ui.add_space(6.0);
    egui::Grid::new("scan-options").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label("Джерело:");
        ui.horizontal(|ui| {
            for (value, text) in [(Source::Glass, "Скло"), (Source::Feeder, "Автоподатчик"), (Source::Duplex, "Автоподатчик, з двох боків")] {
                ui.radio_value(&mut profile.source, value, text);
            }
        });
        ui.end_row();
        ui.label("Колір:");
        ui.horizontal(|ui| {
            for (value, text) in [(Shades::Color, "Колір"), (Shades::Gray, "Відтінки сірого"), (Shades::BlackWhite, "Чорно-біле")] {
                ui.radio_value(&mut profile.shades, value, text);
            }
        });
        ui.end_row();
        ui.label("Якість:");
        ui.horizontal(|ui| {
            for dpi in [150, 200, 300, 600] {
                ui.radio_value(&mut profile.dpi, dpi, format!("{dpi} DPI"));
            }
        });
        ui.end_row();
        ui.label("Сторінки:");
        ui.horizontal(|ui| {
            for (value, text) in [(Place::End, "у кінець"), (Place::AfterCurrent, "після поточної"), (Place::NewDocument, "новий документ")] {
                ui.radio_value(&mut profile.place, value, text);
            }
        });
        ui.end_row();
    });
    ui.checkbox(&mut profile.skip_blank, "Пропускати порожні сторінки").on_hover_text("Пропущені сторінки можна повернути одразу після сканування.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_replaced_per_driver() {
        let mut panel = Panel::default();
        let device = |driver, name: &str| Device { driver, name: name.into() };
        assert_eq!(panel.search(LOCAL.to_vec()).len(), 1);
        // Другий пошук тим самим драйвером не починається, доки триває перший.
        assert!(panel.search(LOCAL.to_vec()).is_empty());
        panel.found(Driver::Wia, Ok(vec![device(Driver::Wia, "Canon")]));
        panel.found(Driver::Twain, Ok(vec![device(Driver::Twain, "Canon"), device(Driver::Twain, "Brother")]));
        assert_eq!(panel.devices.len(), 3);
        assert_eq!(panel.devices[0].name, "Brother");
        panel.found(Driver::Twain, Err("Драйвер не відповідає.".into()));
        assert_eq!(panel.devices, [device(Driver::Wia, "Canon")]);
        assert!(panel.error.is_some() && !panel.search(vec![Driver::Twain]).is_empty());
    }

    #[test]
    fn window_fits_and_adds_profiles() {
        let ctx = egui::Context::default();
        let mut panel = Panel { open: true, ..Panel::default() };
        let settings = ScanSettings::default();
        let mut used = egui::Rect::NOTHING;
        for _ in 0..3 {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
            let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| {
                let answers = panel.show(ui.ctx(), &settings, false);
                assert!(answers.is_empty());
                used = ui.ctx().memory(|m| m.area_rect(egui::Id::unique("scanners"))).unwrap_or(egui::Rect::NOTHING);
            });
            output.textures_delta.clear();
        }
        assert!(used.width() > 400.0 && used.height() < 500.0, "{used:?}");
    }
}
