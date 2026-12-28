//! Вікно друку: принтер, папір, двосторонній друк і сторінки на одному екрані.

use super::{
    Capabilities, Catalog, Duplex, Options, Paper, Sheet, format_range, grid, parse_range,
    preview::{Layout, Preview},
};
use crate::{
    branding,
    config::Settings,
    look,
    pdf_engine::{DocId, PageSize, page_model::Pages},
};
use eframe::egui::{self, Key, Modifiers, RichText, Ui};
use std::sync::Arc;

/// Так позначено запити тексту сторінок для прев'ю друку.
pub const TOKEN: u64 = 1 << 62;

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
    /// Сторінок на боці аркуша. Не запам'ятовується, щоб наступний документ не вийшов несподівано дрібним.
    per_side: usize,
    skip_blank: bool,
    pub preview: Preview,
}

pub enum Answer {
    Print { sheets: Vec<Sheet>, options: Options },
    Cancel,
}

/// Список принтерів. `true` - вибрано інший.
pub fn printer_box(ui: &mut Ui, id: &str, catalog: &Catalog, printer: &mut String, width: f32) -> bool {
    let before = printer.clone();
    let text = if printer.is_empty() { tr!("Оберіть принтер", "Choose a printer") } else { printer.as_str() };
    egui::ComboBox::from_id_salt(id).width(width).selected_text(text).show_ui(ui, |ui| match catalog.printers() {
        None => drop(ui.label(tr!("Пошук принтерів...", "Looking for printers..."))),
        Some(found) if found.names.is_empty() => drop(ui.label(tr!("У Windows немає жодного принтера.", "There are no printers in Windows."))),
        Some(found) => found.names.iter().for_each(|name| drop(ui.selectable_value(printer, name.clone(), name))),
    });
    *printer != before
}

/// Лоток для конвертів, якщо в принтера їх кілька.
pub fn tray_box(ui: &mut Ui, known: Option<&Capabilities>, tray: &mut Option<i16>) {
    let Some(known) = known.filter(|k| k.trays.len() > 1) else { return };
    let name = |code: i16| known.trays.iter().find(|t| t.0 == code).map_or(tr!("Автоматично", "Automatic"), |t| t.1.as_str());
    ui.horizontal(|ui| {
        ui.label(tr!("Лоток:", "Tray:"));
        egui::ComboBox::from_id_salt("tray").width(220.0).selected_text(tray.map_or(tr!("Автоматично", "Automatic"), name)).show_ui(ui, |ui| {
            ui.selectable_value(tray, None, tr!("Автоматично", "Automatic"));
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
            preview: Preview::new(doc.clone()),
            skip_blank: settings.print_skip_blank,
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
            per_side: 1,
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
        settings.print_skip_blank = self.skip_blank;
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
        let sheet = |i: usize| Sheet { page: self.pages[i], size: self.sizes[i], number: i };
        let sheets: Vec<Sheet> = indices.iter().flatten().map(|i| sheet(*i)).collect();
        // Єдину сторінку, вибрану навмисно, друкуємо в будь-якому разі.
        self.preview.set_pages(sheets.clone(), self.skip_blank && self.which != Which::Current);
        let (checking, chosen) = (self.preview.progress(), sheets.len());
        let (sheets, skipped): (Vec<Sheet>, Vec<Sheet>) = sheets.into_iter().partition(|s| !self.preview.is_blank(s.page));
        let ready = !sheets.is_empty() && checking.is_none() && !self.printer.is_empty() && known.is_some();

        // Поки відкрито список принтерів, Enter і Esc належать йому.
        let popup = egui::Popup::is_any_open(ctx);
        let (mut print, mut cancel) = (false, false);
        egui::Modal::new(egui::Id::unique("print")).frame(look::modal(ctx)).show(ctx, |ui| {
            let window = ctx.content_rect().size();
            // У вузькому вікні прев'ю тіснішає, але лишається на місці.
            let side = (window.x - 520.0).clamp(150.0, 330.0);
            let height = (window.y - 110.0).clamp(300.0, 560.0);
            ui.set_width(430.0 + 24.0 + side);
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(430.0);
                    ui.heading(tr!("Друк", "Print"));
                    ui.label(RichText::new(&self.title).weak());
                    ui.add_space(8.0);
                    ui.label(RichText::new(if self.a6 { tr!("Принтер для конвертів А6", "Printer for A6 envelopes") } else { tr!("Принтер", "Printer") }).strong());
                    if printer_box(ui, "printer", catalog, &mut self.printer, 410.0) {
                        self.tray = None;
                    }
                    if self.a6 {
                        tray_box(ui, known.as_deref(), &mut self.tray);
                        if known.as_ref().is_some_and(|k| !k.a6) {
                            let text = tr!("Драйвер цього принтера не оголошує формат А6. Перевірте розмір на пробному аркуші.", "The driver of this printer does not list the A6 format. Check the size on a test sheet.");
                            ui.colored_label(ui.visuals().warn_fg_color, text);
                        }
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.add_enabled(can_duplex, egui::Checkbox::new(&mut self.duplex, tr!("Двосторонній друк", "Two-sided printing")))
                            .on_disabled_hover_text(tr!("Цей принтер не друкує з двох боків.", "This printer does not print on both sides."));
                        if can_duplex && self.duplex {
                            ui.selectable_value(&mut self.short_edge, false, tr!("довгий край", "long edge"));
                            ui.selectable_value(&mut self.short_edge, true, tr!("короткий край", "short edge"));
                        }
                    });
                    let hint = tr!("Сторінка будь-якого розміру займає аркуш А4 цілком, краї не обрізаються. Кілька сторінок на аркуші повертаються так, щоб бути якнайбільшими.", "A page of any size fills the whole A4 sheet, the edges are not cut off. Several pages on a sheet are turned to be as large as possible.");
                    if ui.checkbox(&mut self.fit, tr!("Автопідгонка до А4", "Fit to A4")).on_hover_text(hint).changed() && self.fit && self.a6 {
                        self.set_a6(false, settings);
                        self.fit = true;
                    }
                    ui.add_enabled_ui(!self.a6, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(tr!("Сторінок на аркуші:", "Pages per sheet:"));
                            let shown = if self.a6 { 1 } else { self.per_side };
                            let list = egui::ComboBox::from_id_salt("per side").width(70.0).selected_text(shown.to_string()).show_ui(ui, |ui| {
                                grid::CHOICES.iter().for_each(|n| drop(ui.selectable_value(&mut self.per_side, *n, n.to_string())));
                            });
                            list.response.on_hover_text(tr!("Скільки сторінок документа розмістити на одному боці аркуша А4.", "How many pages of the document to place on one side of an A4 sheet."));
                        });
                    });
                    let mut a6 = self.a6;
                    if ui.checkbox(&mut a6, tr!("Формат А6 (конверт)", "A6 format (envelope)")).on_hover_text(tr!("Друкує на окремому принтері для конвертів.", "Prints on a separate printer for envelopes.")).changed() {
                        self.set_a6(a6, settings);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut self.which, Which::All, trf!("Усі ({})", "All ({})", self.pages.len()));
                        ui.radio_value(&mut self.which, Which::Current, trf!("Поточна ({})", "Current ({})", self.current + 1));
                        ui.radio_value(&mut self.which, Which::Range, tr!("Сторінки:", "Pages:"));
                        let edit = ui.add(egui::TextEdit::singleline(&mut self.range).hint_text("1-3, 7").desired_width(110.0));
                        if edit.gained_focus() || edit.changed() {
                            self.which = Which::Range;
                        }
                    });
                    if self.which == Which::Range && indices.is_none() && !self.range.trim().is_empty() {
                        let text = trf!("Вкажіть сторінки від 1 до {}, наприклад: 1-3, 7", "Enter pages from 1 to {}, for example: 1-3, 7", self.pages.len());
                        ui.colored_label(ui.visuals().error_fg_color, text);
                    }
                    let hint = tr!("Пусті сторінки не друкуються, а в двосторонньому друці не займають зворотів. Що саме піде на друк, видно праворуч.", "Blank pages are not printed and do not take up the backs in two-sided printing. The preview on the right shows what will be printed.");
                    ui.checkbox(&mut self.skip_blank, tr!("Пропускати пусті сторінки", "Skip blank pages")).on_hover_text(hint);
                    if let Some(done) = checking {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new(trf!("Пошук пустих сторінок: {done} з {chosen}", "Looking for blank pages: {done} of {chosen}")).weak());
                        });
                    } else if sheets.is_empty() && !skipped.is_empty() {
                        ui.colored_label(ui.visuals().warn_fg_color, tr!("Усі вибрані сторінки пусті. Щоб надрукувати їх, зніміть галочку.", "All the chosen pages are blank. Clear the check box to print them."));
                    } else if !skipped.is_empty() {
                        let list = format_range(skipped.iter().map(|s| s.number));
                        ui.label(RichText::new(trf!("Пусті, не друкуються: {list}", "Blank, will not be printed: {list}")).weak());
                    }
                    ui.horizontal(|ui| {
                        ui.label(tr!("Копій:", "Copies:"));
                        ui.add(egui::DragValue::new(&mut self.copies).range(1..=999));
                    });
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let main = look::primary(ui, tr!("Друкувати", "Print"));
                        print = ui.add_enabled(ready, main).clicked();
                        cancel = ui.button(tr!("Скасувати", "Cancel")).clicked();
                        if !self.printer.is_empty() && known.is_none() {
                            ui.spinner();
                            ui.label(RichText::new(tr!("Принтер відповідає...", "Waiting for the printer...")).weak());
                        }
                    });
                });
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.set_width(side);
                    let layout = Layout { duplex: can_duplex && self.duplex, fit: self.fit && !self.a6, a6: self.a6, copies: self.copies, per_side: if self.a6 { 1 } else { self.per_side } };
                    self.preview.show(ui, layout, height);
                });
            });
        });
        let key = |k| !popup && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
        if key(Key::Escape) || cancel {
            return Some(Answer::Cancel);
        }
        if !(ready && (print || key(Key::Enter))) {
            return None;
        }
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
        let options = Options { printer: self.printer.clone(), paper, duplex, tray: self.tray, copies: self.copies, per_side: if self.a6 { 1 } else { self.per_side }, output };
        Some(Answer::Print { sheets, options })
    }
}
