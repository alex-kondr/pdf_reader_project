//! Вікно друку: принтер, папір, двосторонній друк і сторінки на одному екрані.

use super::{Capabilities, Catalog, Duplex, Options, Paper, Sheet, format_range, parse_range};
use crate::{
    branding,
    config::Settings,
    look,
    pdf_engine::{DocId, PageSize, page_model::Pages},
};
use eframe::egui::{self, Key, Modifiers, RichText, Ui};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
enum Which {
    All,
    Current,
    Range,
}

pub struct Dialog {
    pub doc: DocId,
    title: String,
    pages: Pages,
    sizes: Arc<[PageSize]>,
    current: usize,
    which: Which,
    range: String,
    printer: String,
    tray: Option<i16>,
    fit: bool,
    a6: bool,
    duplex: bool,
    short_edge: bool,
    copies: u16,
}

pub enum Answer {
    Print { sheets: Vec<Sheet>, options: Options },
    Cancel,
}

/// Список принтерів. `true` - вибрано інший.
pub fn printer_box(ui: &mut Ui, id: &str, catalog: &Catalog, printer: &mut String, width: f32) -> bool {
    let before = printer.clone();
    let text = if printer.is_empty() { "Оберіть принтер" } else { printer.as_str() };
    egui::ComboBox::from_id_salt(id).width(width).selected_text(text).show_ui(ui, |ui| match catalog.printers() {
        None => drop(ui.label("Пошук принтерів...")),
        Some(found) if found.names.is_empty() => drop(ui.label("У Windows немає жодного принтера.")),
        Some(found) => found.names.iter().for_each(|name| drop(ui.selectable_value(printer, name.clone(), name))),
    });
    *printer != before
}

/// Лоток для конвертів, якщо в принтера їх кілька.
pub fn tray_box(ui: &mut Ui, known: Option<&Capabilities>, tray: &mut Option<i16>) {
    let Some(known) = known.filter(|k| k.trays.len() > 1) else { return };
    let name = |code: i16| known.trays.iter().find(|t| t.0 == code).map_or("Автоматично", |t| t.1.as_str());
    ui.horizontal(|ui| {
        ui.label("Лоток:");
        egui::ComboBox::from_id_salt("tray").width(220.0).selected_text(tray.map_or("Автоматично", name)).show_ui(ui, |ui| {
            ui.selectable_value(tray, None, "Автоматично");
            known.trays.iter().for_each(|(code, name)| drop(ui.selectable_value(tray, Some(*code), name)));
        });
    });
}

impl Dialog {
    /// `selected` - сторінки, виділені на панелі мініатюр.
    pub fn new(
        doc: DocId,
        title: String,
        (pages, sizes): (Pages, Arc<[PageSize]>),
        current: usize,
        selected: impl ExactSizeIterator<Item = usize>,
        settings: &Settings,
    ) -> Self {
        let a6 = sizes.first().copied().is_some_and(crate::documents::is_a6);
        let which = if selected.len() > 0 { Which::Range } else { Which::All };
        let mut dialog = Self {
            doc,
            title,
            pages,
            sizes,
            current,
            which,
            range: format_range(selected),
            printer: String::new(),
            tray: None,
            fit: settings.fit_a4,
            a6: false,
            duplex: settings.duplex,
            short_edge: settings.duplex_short_edge,
            copies: 1,
        };
        dialog.printer = settings.printer.clone();
        if a6 {
            dialog.set_a6(true, settings);
        }
        dialog
    }

    /// У кінець документа додано сторінки, наприклад протокол підпису.
    pub fn set_pages(&mut self, pages: Pages, sizes: Arc<[PageSize]>) {
        (self.pages, self.sizes) = (pages, sizes);
    }

    /// Конверти друкуються на своєму принтері й без підгонки до А4.
    fn set_a6(&mut self, on: bool, settings: &Settings) {
        self.a6 = on;
        if on {
            self.fit = false;
            (self.printer, self.tray) = (settings.a6_printer.clone(), settings.a6_tray);
        } else {
            self.fit = settings.fit_a4;
            (self.printer, self.tray) = (settings.printer.clone(), None);
        }
    }

    fn indices(&self) -> Option<Vec<usize>> {
        match self.which {
            Which::All => Some((0..self.pages.len()).collect()),
            Which::Current => Some(vec![self.current]),
            Which::Range => parse_range(&self.range, self.pages.len()),
        }
    }

    /// Запам'ятовує вибір до наступного друку.
    pub fn remember(&self, settings: &mut Settings) {
        if self.a6 {
            (settings.a6_printer, settings.a6_tray) = (self.printer.clone(), self.tray);
        } else {
            settings.printer = self.printer.clone();
            settings.fit_a4 = self.fit;
        }
        (settings.duplex, settings.duplex_short_edge) = (self.duplex, self.short_edge);
    }

    pub fn show(&mut self, ctx: &egui::Context, settings: &Settings, catalog: &Catalog) -> Option<Answer> {
        let repaint = || {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        if let Some(found) = catalog.printers() {
            // Збережений принтер могли вилучити, а першого разу його ще не вибирали.
            if !found.names.contains(&self.printer) {
                self.printer = found.default.filter(|_| !self.a6).unwrap_or_default();
            }
        }
        let known = (!self.printer.is_empty()).then(|| catalog.capabilities(&self.printer, repaint())).flatten();
        let can_duplex = known.as_ref().is_some_and(|k| k.duplex);
        let indices = self.indices();
        let ready = indices.is_some() && !self.printer.is_empty() && known.is_some();

        // Поки відкрито список принтерів, Enter і Esc належать йому.
        let popup = egui::Popup::is_any_open(ctx);
        let (mut print, mut cancel) = (false, false);
        egui::Modal::new(egui::Id::unique("print")).frame(look::modal(ctx)).show(ctx, |ui| {
            ui.set_width(430.0);
            ui.heading("Друк");
            ui.label(RichText::new(&self.title).weak());
            ui.add_space(8.0);
            ui.label(RichText::new(if self.a6 { "Принтер для конвертів А6" } else { "Принтер" }).strong());
            if printer_box(ui, "printer", catalog, &mut self.printer, 410.0) {
                self.tray = None;
            }
            if self.a6 {
                tray_box(ui, known.as_deref(), &mut self.tray);
                if known.as_ref().is_some_and(|k| !k.a6) {
                    let text = "Драйвер цього принтера не оголошує формат А6. Перевірте розмір на пробному аркуші.";
                    ui.colored_label(ui.visuals().warn_fg_color, text);
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_enabled(can_duplex, egui::Checkbox::new(&mut self.duplex, "Двосторонній друк"))
                    .on_disabled_hover_text("Цей принтер не друкує з двох боків.");
                if can_duplex && self.duplex {
                    ui.selectable_value(&mut self.short_edge, false, "довгий край");
                    ui.selectable_value(&mut self.short_edge, true, "короткий край");
                }
            });
            let hint = "Сторінка будь-якого розміру займає аркуш А4 цілком, краї не обрізаються.";
            if ui.checkbox(&mut self.fit, "Автопідгонка до А4").on_hover_text(hint).changed() && self.fit && self.a6 {
                self.set_a6(false, settings);
                self.fit = true;
            }
            let mut a6 = self.a6;
            if ui.checkbox(&mut a6, "Формат А6 (конверт)").on_hover_text("Друкує на окремому принтері для конвертів.").changed() {
                self.set_a6(a6, settings);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.which, Which::All, format!("Усі ({})", self.pages.len()));
                ui.radio_value(&mut self.which, Which::Current, format!("Поточна ({})", self.current + 1));
                ui.radio_value(&mut self.which, Which::Range, "Сторінки:");
                let edit = ui.add(egui::TextEdit::singleline(&mut self.range).hint_text("1-3, 7").desired_width(110.0));
                if edit.gained_focus() || edit.changed() {
                    self.which = Which::Range;
                }
            });
            if self.which == Which::Range && indices.is_none() && !self.range.trim().is_empty() {
                let text = format!("Вкажіть сторінки від 1 до {}, наприклад: 1-3, 7", self.pages.len());
                ui.colored_label(ui.visuals().error_fg_color, text);
            }
            ui.horizontal(|ui| {
                ui.label("Копій:");
                ui.add(egui::DragValue::new(&mut self.copies).range(1..=999));
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let main = look::primary(ui, "Друкувати");
                print = ui.add_enabled(ready, main).clicked();
                cancel = ui.button("Скасувати").clicked();
                if !self.printer.is_empty() && known.is_none() {
                    ui.spinner();
                    ui.label(RichText::new("Принтер відповідає...").weak());
                }
            });
        });
        let key = |k| !popup && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
        if key(Key::Escape) || cancel {
            return Some(Answer::Cancel);
        }
        if !(ready && (print || key(Key::Enter))) {
            return None;
        }
        let sheets = indices?.into_iter().map(|i| Sheet { page: self.pages[i], size: self.sizes[i] }).collect();
        let paper = match (self.a6, self.fit) {
            (true, _) => Paper::A6,
            (_, true) => Paper::FitA4,
            _ => Paper::Actual,
        };
        let duplex = match (can_duplex && self.duplex, self.short_edge) {
            (false, _) => Duplex::Off,
            (_, false) => Duplex::LongEdge,
            _ => Duplex::ShortEdge,
        };
        let output = std::env::var_os(branding::PRINT_FILE_ENV).map(Into::into);
        let options = Options { printer: self.printer.clone(), paper, duplex, tray: self.tray, copies: self.copies, output };
        Some(Answer::Print { sheets, options })
    }
}
