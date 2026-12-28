//! Документ А6, відкритий з іншої програми: маленьке вікно «Відразу роздрукувати?» замість переглядача.
//!
//! Перевірка йде до створення головного вікна й до передачі файлу вже запущеному екземпляру.
//! До відповіді користувача жодних подій IPC немає: якщо він обере перегляд, усе піде звичайним шляхом.

use crate::{
    branding,
    config::{self, Settings},
    documents::{color_title, is_a6, printed_event},
    ipc_server::{DocInfo, Handler, Node, now_ms},
    look,
    pdf_engine::{DocId, Drawing, Engine, EngineEvent, Input, PageSize, RenderRequest, page_model::Page},
    printing::{
        self, Catalog, Failure, Options, Paper, Sheet,
        dialog_ui::{printer_box, tray_box},
    },
};
use eframe::egui::{self, Color32, Key, Modifiers, RichText, ViewportCommand};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::AtomicBool,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    /// Відкрити у переглядачі, як звичайний документ.
    Open,
    /// Надруковано або вікно просто закрили: процес може завершуватися.
    Done,
}

/// Розміри `/MediaBox` і `/CropBox`, які видно у файлі без розбору PDF.
fn plain_boxes(data: &[u8]) -> Vec<PageSize> {
    let mut found = Vec::new();
    for key in [b"/MediaBox".as_slice(), b"/CropBox"] {
        let starts = data.windows(key.len()).enumerate().filter(|(_, w)| *w == key).map(|(i, _)| i + key.len());
        for at in starts {
            let text = String::from_utf8_lossy(&data[at..data.len().min(at + 120)]).into_owned();
            let numbers = text.trim_start().strip_prefix('[').and_then(|t| t.split_once(']')).map(|(t, _)| {
                t.split_whitespace().map_while(|n| n.parse::<f32>().ok()).collect::<Vec<_>>()
            });
            if let Some([a, b, c, d]) = numbers.as_deref() {
                found.push([(c - a).abs(), (d - b).abs()]);
            }
        }
    }
    found
}

/// Швидке відсіювання: `false`, якщо видно розміри сторінок і серед них немає А6.
fn maybe_a6(path: &Path) -> bool {
    const PART: u64 = 256 * 1024;
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut data = Vec::new();
        file.by_ref().take(PART).read_to_end(&mut data)?;
        if !data[..data.len().min(1024)].windows(5).any(|w| w == b"%PDF-") {
            return Ok(None);
        }
        if len > PART {
            file.seek(SeekFrom::Start(PART.max(len.saturating_sub(PART))))?;
            file.take(PART).read_to_end(&mut data)?;
        }
        Ok(Some(data))
    };
    let Ok(Some(data)) = read() else { return false };
    let boxes = plain_boxes(&data);
    boxes.is_empty() || boxes.iter().any(|b| is_a6(*b))
}

enum Event {
    Engine(EngineEvent),
    Printed(Result<(), Failure>),
}

/// Питає про друк, якщо всі сторінки документа формату А6.
pub fn intercept(path: &Path, settings: &Settings) -> Decision {
    if !maybe_a6(path) {
        return Decision::Open;
    }
    let (tx, events) = channel();
    let window: Arc<OnceLock<egui::Context>> = Arc::default();
    let (sender, repaint) = (tx.clone(), window.clone());
    let engine = Engine::start(config::exe_dir().unwrap_or_default().join("pdfium.dll"), move |event| {
        let _ = sender.send(Event::Engine(event));
        if let Some(ctx) = repaint.get() {
            ctx.request_repaint();
        }
    });
    let doc: DocId = format!("{:08x}", now_ms() as u32 ^ std::process::id().rotate_left(16)).into();
    engine.open(doc.clone(), Input { path: path.into(), temporary: false }, None);
    let sizes = match events.recv() {
        Ok(Event::Engine(EngineEvent::Opened { info, .. })) if info.sizes.iter().all(|s| is_a6(*s)) => info.sizes,
        _ => {
            engine.stop();
            return Decision::Open;
        }
    };

    let engine = Arc::new(engine);
    let answer = Arc::new(Mutex::new((Decision::Done, None)));
    let popup = Popup {
        path: path.into(),
        doc: doc.clone(),
        sheets: sizes.iter().enumerate().map(|(i, size)| Sheet { page: Page::main(i), size: *size, number: i }).collect(),
        engine: engine.clone(),
        events,
        tx,
        preview: None,
        preview_asked: false,
        title_dark: None,
        printers: Catalog::default(),
        printer: settings.a6_printer.clone(),
        tray: settings.a6_tray,
        choosing: settings.a6_printer.is_empty(),
        printing: None,
        error: None,
        shown: Instant::now(),
        answer: answer.clone(),
    };
    let icon = eframe::icon_data::from_png_bytes(branding::ICON).unwrap_or_default();
    let viewport = egui::ViewportBuilder::default()
        .with_title(branding::app_name())
        .with_icon(icon)
        .with_inner_size([440.0, 236.0])
        .with_resizable(false)
        .with_minimize_button(false)
        .with_maximize_button(false)
        .with_always_on_top();
    let theme = settings.theme;
    let options = eframe::NativeOptions { viewport, centered: true, ..Default::default() };
    let shown = eframe::run_native(
        branding::app_name(),
        options,
        Box::new(move |cc| {
            look::setup(&cc.egui_ctx, theme);
            let _ = window.set(cc.egui_ctx.clone());
            let ctx = cc.egui_ctx.clone();
            popup.printers.refresh(move || ctx.request_repaint());
            Ok(Box::new(popup))
        }),
    );
    // Вікно вже знищено разом зі своїм посиланням на рушій.
    if let Some(engine) = Arc::into_inner(engine) {
        engine.stop();
    }
    let (decision, printed) = answer.lock().unwrap().clone();
    if let Some(options) = printed {
        report(settings, &doc, path, &options);
    }
    if shown.is_err() { Decision::Open } else { decision }
}

struct Popup {
    path: PathBuf,
    doc: DocId,
    sheets: Vec<Sheet>,
    engine: Arc<Engine>,
    events: Receiver<Event>,
    tx: Sender<Event>,
    preview: Option<egui::TextureHandle>,
    preview_asked: bool,
    title_dark: Option<bool>,
    printers: Catalog,
    printer: String,
    tray: Option<i16>,
    /// Показано список принтерів.
    choosing: bool,
    printing: Option<Options>,
    error: Option<String>,
    shown: Instant,
    answer: Arc<Mutex<(Decision, Option<Options>)>>,
}

const PREVIEW: egui::Vec2 = egui::vec2(130.0, 168.0);

impl Popup {
    fn finish(&self, ctx: &egui::Context, decision: Decision, printed: Option<Options>) {
        *self.answer.lock().unwrap() = (decision, printed);
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn start_printing(&mut self, ctx: &egui::Context) {
        let (printer, tray) = (self.printer.clone(), self.tray);
        let _ = Settings::update(|s| (s.a6_printer, s.a6_tray) = (printer, tray));
        let options = Options {
            printer: self.printer.clone(),
            paper: Paper::A6,
            duplex: printing::Duplex::Off,
            tray: self.tray,
            copies: 1,
            per_side: 1,
            output: std::env::var_os(branding::PRINT_FILE_ENV).map(Into::into),
        };
        (self.printing, self.error) = (Some(options.clone()), None);
        let (engine, doc, sheets) = (self.engine.clone(), self.doc.clone(), self.sheets.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let title = self.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        thread::spawn(move || {
            let draw = |s: printing::Spot| {
                engine.draw(Drawing { doc: doc.clone(), page: s.page, dc: s.dc, dpi: s.dpi, rect: s.rect, picture: false })
            };
            let result = printing::run(&title, &sheets, &options, &AtomicBool::new(false), draw, |_, _| {});
            // Посилання на рушій має зникнути раніше, ніж вікно закриється.
            drop(engine);
            let _ = tx.send(Event::Printed(result));
            ctx.request_repaint();
        });
    }

    fn show_preview(&mut self, ui: &mut egui::Ui) {
        let [w, h] = self.sheets[0].size;
        let scale = (PREVIEW.x / w).min(PREVIEW.y / h);
        let size = egui::vec2(w, h) * scale;
        if !std::mem::replace(&mut self.preview_asked, true) {
            let full = [size.x, size.y].map(|v| (v * ui.ctx().pixels_per_point()).round().max(1.0) as u32);
            let crop = [0, 0, full[0], full[1]];
            let page = self.sheets[0].page;
            self.engine.set_wanted(vec![RenderRequest { doc: self.doc.clone(), page, full, crop, thumb: false }]);
        }
        let (area, _) = ui.allocate_exact_size(PREVIEW, egui::Sense::hover());
        let rect = egui::Rect::from_center_size(area.center(), size);
        ui.painter().rect_filled(rect, 0.0, Color32::WHITE);
        if let Some(texture) = &self.preview {
            let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
            ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
        }
        ui.painter().rect_stroke(rect, 0.0, (1.0, Color32::GRAY), egui::StrokeKind::Outside);
    }
}

impl eframe::App for Popup {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Engine(EngineEvent::Rendered(image)) if !image.rgba.is_empty() => {
                    let size = image.request.full.map(|v| v as usize);
                    let pixels = egui::ColorImage::from_rgba_unmultiplied(size, &image.rgba);
                    self.preview = Some(ctx.load_texture("a6", pixels, egui::TextureOptions::LINEAR));
                }
                Event::Engine(_) => {}
                Event::Printed(result) => {
                    let options = self.printing.take();
                    match result {
                        Ok(()) => self.finish(ctx, Decision::Done, options),
                        Err(Failure::Cancelled) => self.error = Some(tr!("Друк скасовано.", "Printing was cancelled.").into()),
                        Err(Failure::Failed(e)) => self.error = Some(e),
                    }
                }
            }
        }
        // Поки сторінка малюється, закривати не можна: друк обірвався б на середині.
        if self.printing.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dark = ui.visuals().dark_mode;
        if self.title_dark.replace(dark) != Some(dark)
            && let Ok(handle) = frame.window_handle()
            && let RawWindowHandle::Win32(h) = handle.as_raw()
        {
            let colors = look::of(dark);
            color_title(HWND(h.hwnd.get() as _), colors.surface, colors.text);
        }
        let popup = egui::Popup::is_any_open(&ctx);
        if let Some(found) = self.printers.printers()
            && !self.printer.is_empty()
            && !found.names.contains(&self.printer)
        {
            // Збережений принтер вилучили.
            (self.printer, self.tray, self.choosing) = (String::new(), None, true);
        }
        let (mut yes, mut no) = (false, false);
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal_top(|ui| {
                self.show_preview(ui);
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(tr!("Виявлено документ формату А6", "A6 document detected")).strong().size(16.0));
                    let name = self.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let pages = if self.sheets.len() > 1 { trf!(", сторінок: {}", ", pages: {}", self.sheets.len()) } else { String::new() };
                    ui.add(egui::Label::new(RichText::new(name + &pages).weak()).truncate());
                    ui.add_space(8.0);
                    if self.printing.is_some() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(tr!("Друк...", "Printing..."));
                        });
                        return;
                    }
                    if self.choosing {
                        ui.label(tr!("Відразу роздрукувати на принтері:", "Print it right away on:"));
                        if printer_box(ui, "a6", &self.printers, &mut self.printer, 250.0) {
                            self.tray = None;
                        }
                        if !self.printer.is_empty() {
                            let repaint = ctx.clone();
                            let known = self.printers.capabilities(&self.printer, move || repaint.request_repaint());
                            tray_box(ui, known.as_deref(), &mut self.tray);
                        }
                    } else {
                        ui.label(trf!("Відразу роздрукувати на «{}»?", "Print it right away on “{}”?", self.printer));
                        if ui.link(tr!("Інший принтер...", "Another printer...")).clicked() {
                            self.choosing = true;
                        }
                    }
                    if let Some(error) = &self.error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    ui.add_space(10.0);
                    ui.set_max_width(250.0);
                    let button = look::primary(ui, tr!("Так, друкувати (Enter)", "Yes, print (Enter)"));
                    yes = look::wide(ui, !self.printer.is_empty(), 30.0, button).clicked();
                    no = look::wide(ui, true, 28.0, egui::Button::new(tr!("Ні, відкрити у переглядачі (Esc)", "No, open in the viewer (Esc)"))).clicked();
                });
            });
        });
        // Enter, яким файл щойно відкрили в Провіднику, не має запустити друк.
        let settled = self.shown.elapsed() > Duration::from_millis(500);
        let key = |k| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k)) && !popup;
        yes |= key(Key::Enter) && settled && !self.printer.is_empty();
        no |= key(Key::Escape);
        if self.printing.is_none() {
            if yes {
                self.start_printing(&ctx);
            } else if no {
                self.finish(&ctx, Decision::Open, None);
            }
        }
    }
}

/// Процес, що лише надрукував документ і зараз завершиться.
struct Leaving;

impl Handler for Leaving {
    fn documents(&self) -> Vec<DocInfo> {
        Vec::new()
    }

    fn open_file(&self, _path: &str) -> Result<Value, &'static str> {
        Err("shutting_down")
    }

    fn close_document(&self, _doc_id: &str) -> bool {
        false
    }

    fn activate(&self) -> Result<(), &'static str> {
        Ok(())
    }
}

/// Повідомляє зовнішнім програмам: документ відкрито, надруковано, закрито.
fn report(settings: &Settings, id: &DocId, path: &Path, options: &Options) {
    let node = Node::start(settings.pipe_name.clone(), Arc::new(Leaving), None);
    node.wait_for_client(Duration::from_millis(1500));
    let event = |name: &str| json!({
        "event": name, "ts": now_ms(), "pid": std::process::id(), "doc_id": &**id, "path": path.to_string_lossy(),
    });
    node.emit(event("DOCUMENT_OPENING"));
    node.emit(printed_event(id, path, options));
    let mut closed = event("DOCUMENT_CLOSED");
    (closed["final_path"], closed["file_unlocked"]) = (path.to_string_lossy().into(), true.into());
    node.emit(closed);
    node.flush(Duration::from_secs(2));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_boxes_are_found_without_parsing() {
        let data = b"<</Type/Page/MediaBox [ 0 0 297.6 419.5 ]/CropBox[10 10 287.6 409.5]>> /MediaBox 5 0 R /MediaBox[0 0 a]";
        assert_eq!(plain_boxes(data), [[297.6, 419.5], [277.6, 399.5]]);

        let path = std::env::temp_dir().join(format!("pdfws-a6-{}.pdf", std::process::id()));
        let check = |text: &str| {
            std::fs::write(&path, text).unwrap();
            maybe_a6(&path)
        };
        assert!(check("%PDF-1.4 /MediaBox[0 0 595 842] /MediaBox[0 0 420 298]"));
        assert!(!check("%PDF-1.4 /MediaBox[0 0 595 842]"));
        // Розміри сховано у стиснених об'єктах: вирішує рушій.
        assert!(check("%PDF-1.5 /ObjStm"));
        assert!(!check("PK /MediaBox[0 0 298 420]"));
        std::fs::remove_file(path).unwrap();
    }
}
