//! Друк напряму через драйвер принтера: двосторонній, з підгонкою до А4, кілька сторінок на аркуші, на конвертах А6.

pub mod dialog_ui;
mod grid;
mod preview;

use crate::{
    branding,
    pdf_engine::{PageSize, page_model::Page},
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, GetLastError},
        Graphics::{
            Gdi::{
                CreateDCW, DEVMODEW, DM_COLLATE, DM_COPIES, DM_DEFAULTSOURCE, DM_DUPLEX, DM_FORMNAME, DM_IN_BUFFER,
                DM_ORIENTATION, DM_OUT_BUFFER, DM_PAPERLENGTH, DM_PAPERSIZE, DM_PAPERWIDTH, DMCOLLATE_TRUE,
                DMDUP_HORIZONTAL, DMDUP_SIMPLEX, DMDUP_VERTICAL, DeleteDC, GET_DEVICE_CAPS_INDEX, GetDeviceCaps, HDC,
                HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX, PHYSICALOFFSETY, PHYSICALWIDTH, VERTRES,
            },
            Printing::{
                ClosePrinter, DocumentPropertiesW, EnumPrintersW, GetDefaultPrinterW, OpenPrinterW, PRINTER_ENUM_CONNECTIONS,
                PRINTER_ENUM_LOCAL, PRINTER_HANDLE, PRINTER_INFO_4W,
            },
        },
        Storage::Xps::{
            AbortDoc, DC_BINNAMES, DC_BINS, DC_COLLATE, DC_COPIES, DC_DUPLEX, DC_PAPERS, DOCINFOW, DeviceCapabilitiesW, EndDoc,
            EndPage, PRINTER_DEVICE_CAPABILITIES, StartDocW, StartPage,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

const PAPER_A3: i16 = 8;
const PAPER_A4: i16 = 9;
const PAPER_A5: i16 = 11;
const PAPER_A6: i16 = 70;
const PAPER_CUSTOM: i16 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paper {
    /// А4, сторінку вписано в поле друку.
    FitA4,
    /// Конверт або картка А6 у справжньому розмірі, вміст - біля верхнього краю.
    A6,
    /// Без зміни розміру, папір за форматом сторінки.
    Actual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Duplex {
    Off,
    LongEdge,
    ShortEdge,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub printer: String,
    pub paper: Paper,
    pub duplex: Duplex,
    /// Код лотка драйвера; `None` - на розсуд принтера.
    pub tray: Option<i16>,
    pub copies: u16,
    /// Скільки сторінок на одному боці аркуша. Більше ніж одна - завжди на А4.
    pub per_side: usize,
    /// Друкувати у файл, не питаючи; лише для віртуальних принтерів.
    pub output: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
pub struct Sheet {
    pub page: Page,
    /// Розмір із урахуванням повороту.
    pub size: PageSize,
    /// Місце в документі.
    pub number: usize,
}

/// Одна сторінка на папері: `rect` у точках принтера, `page` уже повернуто.
#[derive(Clone, Copy, Debug)]
pub struct Spot {
    pub page: Page,
    pub dc: isize,
    pub dpi: f32,
    pub rect: [i32; 4],
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    Cancelled,
    Failed(String),
}

// --- Принтери ---

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capabilities {
    pub duplex: bool,
    pub a6: bool,
    pub trays: Vec<(i16, String)>,
    collate: bool,
    copies: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Printers {
    pub names: Vec<String>,
    pub default: Option<String>,
}

fn printers() -> Printers {
    let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let (mut needed, mut count) = (0, 0);
    // SAFETY: буфер має розмір, який просить Windows, і вирівнювання структури; рядки лежать у ньому ж.
    let mut names = unsafe {
        let _ = EnumPrintersW(flags, None, 4, None, &mut needed, &mut count);
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        let bytes = std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), buffer.len() * 8);
        match EnumPrintersW(flags, None, 4, Some(bytes), &mut needed, &mut count) {
            Ok(()) => std::slice::from_raw_parts(buffer.as_ptr().cast::<PRINTER_INFO_4W>(), count as usize)
                .iter()
                .filter_map(|p| p.pPrinterName.to_string().ok())
                .collect(),
            Err(_) => Vec::new(),
        }
    };
    names.sort_by_key(|n: &String| n.to_lowercase());
    let mut name = [0u16; 512];
    let mut len = name.len() as u32;
    // SAFETY: довжину буфера передано.
    let found = unsafe { GetDefaultPrinterW(Some(PWSTR(name.as_mut_ptr())), &mut len) }.as_bool();
    let default = found.then(|| String::from_utf16_lossy(&name[..(len as usize).saturating_sub(1)]));
    Printers { names, default }
}

fn capabilities(printer: &str) -> Capabilities {
    let name = HSTRING::from(printer);
    // SAFETY: без буфера повертається лише кількість; з буфером - рівно стільки ж елементів.
    let ask = |what: PRINTER_DEVICE_CAPABILITIES| unsafe { DeviceCapabilitiesW(&name, PCWSTR::null(), what, None, None) };
    let fill = |what: PRINTER_DEVICE_CAPABILITIES, unit: usize| {
        let count = ask(what).max(0) as usize;
        let mut buffer = vec![0u16; count * unit];
        if count > 0 {
            unsafe { DeviceCapabilitiesW(&name, PCWSTR::null(), what, Some(PWSTR(buffer.as_mut_ptr())), None) };
        }
        buffer
    };
    const TRAY_NAME: usize = 24;
    let (trays, names) = (fill(DC_BINS, 1), fill(DC_BINNAMES, TRAY_NAME));
    let trays = trays.iter().zip(names.chunks_exact(TRAY_NAME)).map(|(code, name)| {
        let end = name.iter().position(|c| *c == 0).unwrap_or(TRAY_NAME);
        (*code as i16, String::from_utf16_lossy(&name[..end]).trim().to_owned())
    });
    Capabilities {
        duplex: ask(DC_DUPLEX) == 1,
        a6: fill(DC_PAPERS, 1).contains(&(PAPER_A6 as u16)),
        trays: trays.filter(|(_, name)| !name.is_empty()).collect(),
        collate: ask(DC_COLLATE) == 1,
        copies: ask(DC_COPIES),
    }
}

/// Список принтерів та їхні можливості. Мережевий принтер може відповідати секундами, тому все у фоні.
#[derive(Clone, Default)]
pub struct Catalog(Arc<Mutex<Known>>);

#[derive(Default)]
struct Known {
    printers: Option<Printers>,
    loading: bool,
    /// `None` - відповідь ще готується.
    capabilities: HashMap<String, Option<Arc<Capabilities>>>,
}

impl Catalog {
    /// Перечитує список; до відповіді діє старий. `done` викликається в іншому потоці.
    pub fn refresh(&self, done: impl FnOnce() + Send + 'static) {
        let mut known = self.0.lock().unwrap();
        if !std::mem::replace(&mut known.loading, true) {
            let shared = self.0.clone();
            thread::spawn(move || {
                let found = printers();
                let mut known = shared.lock().unwrap();
                (known.printers, known.loading) = (Some(found), false);
                drop(known);
                done();
            });
        }
    }

    pub fn printers(&self) -> Option<Printers> {
        self.0.lock().unwrap().printers.clone()
    }

    pub fn capabilities(&self, printer: &str, done: impl FnOnce() + Send + 'static) -> Option<Arc<Capabilities>> {
        let mut known = self.0.lock().unwrap();
        if let Some(found) = known.capabilities.get(printer) {
            return found.clone();
        }
        known.capabilities.insert(printer.into(), None);
        let (shared, printer) = (self.0.clone(), printer.to_owned());
        thread::spawn(move || {
            let found = Arc::new(capabilities(&printer));
            shared.lock().unwrap().capabilities.insert(printer, Some(found));
            done();
        });
        None
    }
}

// --- Розташування на папері ---

/// Папір і поле друку в точках принтера.
#[derive(Clone, Copy, Debug)]
struct Area {
    dpi: [f32; 2],
    printable: [f32; 2],
    physical: [f32; 2],
    offset: [f32; 2],
}

/// Де на папері стоїть сторінка й на скільки чвертей її повернути.
fn place(size: PageSize, area: &Area, paper: Paper) -> ([i32; 4], u8) {
    let turned = |turn: u8| if turn % 2 == 1 { [size[1], size[0]] } else { size };
    let fit = |turn: u8| {
        let s = turned(turn);
        (0..2).map(|i| area.printable[i] / area.dpi[i] * 72.0 / s[i].max(1.0)).fold(f32::MAX, f32::min)
    };
    // Верх альбомної сторінки йде до лівого краю, де документ скріплюють.
    let turn = if fit(3) > fit(0) * 1.01 { 3 } else { 0 };
    let scale = match paper {
        Paper::FitA4 => fit(turn),
        Paper::A6 => fit(turn).min(1.0),
        Paper::Actual => 1.0,
    };
    let s = turned(turn);
    let mut rect = [0; 4];
    for i in 0..2 {
        let side = s[i] / 72.0 * area.dpi[i] * scale;
        let start = match paper {
            Paper::FitA4 => (area.printable[i] - side) / 2.0,
            // Конверт подають верхнім краєм, тож менша за нього наклейка має стояти якнайвище.
            Paper::A6 if i == 1 => 0.0,
            Paper::A6 => {
                ((area.physical[i] - side) / 2.0 - area.offset[i]).min(area.printable[i] - side).max(0.0)
            }
            Paper::Actual => (area.physical[i] - side) / 2.0 - area.offset[i],
        };
        (rect[i], rect[i + 2]) = (start.round() as i32, side.round() as i32);
    }
    (rect, turn)
}

/// Поле друку А4 в пунктах, поки справжнього ще не знаємо.
const FIELD: PageSize = [595.0 - 2.0 * MARGIN, 842.0 - 2.0 * MARGIN];
const MARGIN: f32 = 12.0;

/// Місця всіх сторінок завдання в точках принтера.
fn place_all(sheets: &[Sheet], area: &Area, options: &Options) -> Vec<([i32; 4], u8)> {
    if options.per_side <= 1 {
        return sheets.iter().map(|s| place(s.size, area, options.paper)).collect();
    }
    let field = [0, 1].map(|i| area.printable[i] / area.dpi[i] * 72.0);
    let dots = |c: grid::Cell| ([0, 1, 2, 3].map(|i| (c.rect[i] / 72.0 * area.dpi[i % 2]).round() as i32), c.turn);
    sides(sheets, options.per_side, field, options.paper == Paper::FitA4).iter().flat_map(|s| s.on_paper(field)).map(dots).collect()
}

fn sides(sheets: &[Sheet], per_side: usize, field: PageSize, fit: bool) -> Vec<grid::Side> {
    let sizes: Vec<_> = sheets.iter().map(|s| s.size).collect();
    grid::arrange(&sizes, per_side, field, fit)
}

/// Стандартний папір для сторінки в справжньому розмірі.
fn paper_code(size: PageSize) -> i16 {
    let [w, h] = size.map(|v| v * 25.4 / 72.0);
    let (short, long) = (w.min(h), w.max(h));
    [(PAPER_A3, 297.0, 420.0), (PAPER_A5, 148.0, 210.0), (PAPER_A6, 105.0, 148.0)]
        .into_iter()
        .find(|(_, a, b)| (short - a).abs() < 4.0 && (long - b).abs() < 4.0)
        .map_or(PAPER_A4, |p| p.0)
}

/// «1-3, 7, 10-» -> номери сторінок від нуля. `None` - запис незрозумілий або сторінок немає.
pub fn parse_range(text: &str, count: usize) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for part in text.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        let number = |s: &str, empty: usize| if s.trim().is_empty() { Some(empty) } else { s.trim().parse().ok() };
        let (from, to) = match part.split_once(['-', '–']) {
            Some((a, b)) => (number(a, 1)?, number(b, count)?),
            None => (part.parse().ok()?, part.parse().ok()?),
        };
        if from == 0 || from > to || to > count {
            return None;
        }
        out.extend(from - 1..to);
    }
    (!out.is_empty()).then_some(out)
}

/// `[0, 1, 2, 6]` -> «1-3, 7».
pub fn format_range(pages: impl IntoIterator<Item = usize>) -> String {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for page in pages {
        match runs.last_mut() {
            Some(run) if run.1 + 1 == page => run.1 = page,
            _ => runs.push((page, page)),
        }
    }
    let texts = runs.iter().map(|(a, b)| if a == b { format!("{}", a + 1) } else { format!("{}-{}", a + 1, b + 1) });
    texts.collect::<Vec<_>>().join(", ")
}

// --- Друк ---

struct PrinterHandle(PRINTER_HANDLE);

impl Drop for PrinterHandle {
    fn drop(&mut self) {
        // SAFETY: дескриптор відкрито в `devmode`.
        let _ = unsafe { ClosePrinter(self.0) };
    }
}

/// Контекст принтера; незакінчене завдання скасовується.
struct Context {
    dc: HDC,
    started: bool,
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: контекст створено в `run` і більше ніде не використовується.
        unsafe {
            if self.started {
                AbortDoc(self.dc);
            }
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Налаштування завдання: стандартні для користувача плюс вибране в діалозі.
/// Буфер із `u64`: структура драйвера має бути вирівняна й довша за `DEVMODEW`.
fn devmode(name: &HSTRING, options: &Options, first: PageSize, known: &Capabilities, copies: u16) -> Result<Vec<u64>, String> {
    let unavailable = || trf!("Принтер «{}» недоступний.", "The printer “{}” is not available.", options.printer);
    let mut handle = PRINTER_HANDLE::default();
    // SAFETY: усі буфери мають розмір, який назвав драйвер.
    unsafe {
        OpenPrinterW(name, &mut handle, None).map_err(|_| unavailable())?;
        let printer = PrinterHandle(handle);
        let size = DocumentPropertiesW(None, printer.0, name, None, None, 0);
        if size < size_of::<DEVMODEW>() as i32 {
            return Err(unavailable());
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8) + 1];
        let mode = buffer.as_mut_ptr().cast::<DEVMODEW>();
        if DocumentPropertiesW(None, printer.0, name, Some(mode), None, DM_OUT_BUFFER.0) < 0 {
            return Err(unavailable());
        }
        let m = &mut *mode;
        let code = match options.paper {
            _ if options.per_side > 1 => PAPER_A4,
            Paper::FitA4 => PAPER_A4,
            Paper::A6 => PAPER_A6,
            Paper::Actual => paper_code(first),
        };
        m.dmFields |= DM_PAPERSIZE | DM_ORIENTATION;
        m.dmFields &= !(DM_FORMNAME | DM_PAPERLENGTH | DM_PAPERWIDTH);
        let sheet = &mut m.Anonymous1.Anonymous1;
        sheet.dmPaperSize = code;
        if code == PAPER_A6 && !known.a6 {
            // Драйвер не знає А6 за назвою: пробуємо власний розмір, у десятих міліметра.
            (sheet.dmPaperSize, sheet.dmPaperWidth, sheet.dmPaperLength) = (PAPER_CUSTOM, 1050, 1480);
            m.dmFields |= DM_PAPERLENGTH | DM_PAPERWIDTH;
        }
        sheet.dmOrientation = if first[0] > first[1] { 2 } else { 1 };
        if let Some(tray) = options.tray {
            sheet.dmDefaultSource = tray;
            m.dmFields |= DM_DEFAULTSOURCE;
        }
        sheet.dmCopies = copies as i16;
        m.dmFields |= DM_COPIES;
        if known.collate {
            m.dmCollate = DMCOLLATE_TRUE;
            m.dmFields |= DM_COLLATE;
        }
        if known.duplex {
            m.dmDuplex = match options.duplex {
                Duplex::Off => DMDUP_SIMPLEX,
                Duplex::LongEdge => DMDUP_VERTICAL,
                Duplex::ShortEdge => DMDUP_HORIZONTAL,
            };
            m.dmFields |= DM_DUPLEX;
        }
        // Драйвер узгоджує поля між собою.
        if DocumentPropertiesW(None, printer.0, name, Some(mode), Some(mode), (DM_IN_BUFFER | DM_OUT_BUFFER).0) < 0 {
            return Err(unavailable());
        }
        Ok(buffer)
    }
}

/// Друкує аркуші по черзі, на кожному боці - `options.per_side` сторінок. `draw` малює сторінку й повертає `false`, якщо не вдалося.
/// `progress` отримує кількість готових сторінок і загальну.
pub fn run(
    title: &str,
    sheets: &[Sheet],
    options: &Options,
    cancel: &AtomicBool,
    mut draw: impl FnMut(Spot) -> bool,
    mut progress: impl FnMut(usize, usize),
) -> Result<(), Failure> {
    let failed = |text: String| Failure::Failed(text);
    let first = sheets.first().ok_or_else(|| failed(tr!("Немає сторінок для друку.", "There are no pages to print.").into()))?.size;
    let per_side = options.per_side.max(1);
    let first = if per_side == 1 { first } else { sides(sheets, per_side, FIELD, options.paper == Paper::FitA4)[0].size };
    let known = capabilities(&options.printer);
    let copies = options.copies.clamp(1, 999);
    // Копії робить драйвер, якщо вміє складати їх по порядку; інакше повторюємо сторінки самі.
    let by_driver = copies == 1 || (known.collate && known.copies >= copies.into());
    let name = HSTRING::from(&options.printer);
    let mode = devmode(&name, options, first, &known, if by_driver { copies } else { 1 }).map_err(failed)?;

    // SAFETY: `mode` містить узгоджену драйвером структуру і живе до кінця функції.
    let dc = unsafe { CreateDCW(w!("WINSPOOL"), &name, PCWSTR::null(), Some(mode.as_ptr().cast())) };
    if dc.is_invalid() {
        return Err(failed(trf!("Принтер «{}» не відповідає.", "The printer “{}” is not responding.", options.printer)));
    }
    let mut context = Context { dc, started: false };
    let get = |index: GET_DEVICE_CAPS_INDEX| unsafe { GetDeviceCaps(Some(dc), index) } as f32;
    let area = Area {
        dpi: [get(LOGPIXELSX), get(LOGPIXELSY)],
        printable: [get(HORZRES), get(VERTRES)],
        physical: [get(PHYSICALWIDTH), get(PHYSICALHEIGHT)],
        offset: [get(PHYSICALOFFSETX), get(PHYSICALOFFSETY)],
    };
    let places = place_all(sheets, &area, options);
    let title = HSTRING::from(format!("{title} - {}", branding::app_name()));
    let output = options.output.as_ref().map(|f| HSTRING::from(f.as_os_str()));
    let info = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: PCWSTR(title.as_ptr()),
        lpszOutput: output.as_ref().map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr())),
        ..Default::default()
    };
    let broken = || {
        // SAFETY: код помилки щойно невдалого виклику.
        match unsafe { GetLastError() } {
            ERROR_CANCELLED => Failure::Cancelled,
            code => Failure::Failed(trf!("Принтер «{}» не прийняв завдання (код {}).", "The printer “{}” did not accept the job (code {}).", options.printer, code.0)),
        }
    };
    // SAFETY: контекст дійсний, рядки живуть до кінця функції.
    unsafe {
        if StartDocW(dc, &info) <= 0 {
            return Err(broken());
        }
        context.started = true;
        let rounds = if by_driver { 1 } else { copies as usize };
        let total = rounds * sheets.len();
        for round in 0..rounds {
            for (side, (pages, places)) in sheets.chunks(per_side).zip(places.chunks(per_side)).enumerate() {
                for (i, (sheet, &(rect, turn))) in pages.iter().zip(places).enumerate() {
                    let done = side * per_side + i;
                    progress(round * sheets.len() + done, total);
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Failure::Cancelled);
                    }
                    if i == 0 && StartPage(dc) <= 0 {
                        return Err(broken());
                    }
                    let page = Page { turn: (sheet.page.turn + turn) % 4, ..sheet.page };
                    if !draw(Spot { page, dc: dc.0 as isize, dpi: area.dpi[0], rect }) {
                        return Err(failed(trf!("Не вдалося надрукувати сторінку {}.", "Could not print page {}.", done + 1)));
                    }
                }
                if EndPage(dc) <= 0 {
                    return Err(broken());
                }
            }
            // Наступна копія має початися з нового аркуша.
            if options.duplex != Duplex::Off && sheets.len().div_ceil(per_side) % 2 == 1 && round + 1 < rounds {
                StartPage(dc);
                EndPage(dc);
            }
        }
        progress(total, total);
        if EndDoc(dc) <= 0 {
            return Err(broken());
        }
    }
    context.started = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{Drawing, Engine, EngineEvent, Input, PDFIUM_TESTS};
    use std::{path::Path, sync::mpsc::channel, time::Duration};

    const A4: PageSize = [595.0, 842.0];
    const A6: PageSize = [298.0, 420.0];

    /// Папір `w` x `h` мм за 600 DPI з полями по 4 мм.
    fn area(w: f32, h: f32) -> Area {
        let px = |mm: f32| mm / 25.4 * 600.0;
        Area { dpi: [600.0; 2], printable: [px(w - 8.0), px(h - 8.0)], physical: [px(w), px(h)], offset: [px(4.0); 2] }
    }

    fn inside([x, y, w, h]: [i32; 4], a: &Area) -> bool {
        x >= -1 && y >= -1 && (x + w) as f32 <= a.printable[0] + 1.0 && (y + h) as f32 <= a.printable[1] + 1.0
    }

    #[test]
    fn pages_are_placed_on_paper() {
        let a4 = area(210.0, 297.0);
        for size in [A4, [842.0, 595.0], A6, [1190.0, 842.0], [300.0, 2000.0]] {
            let (rect, turn) = place(size, &a4, Paper::FitA4);
            assert!(inside(rect, &a4), "{size:?}: {rect:?}");
            assert_eq!(turn == 3, size[0] > size[1], "{size:?}");
            // Пропорції ті самі, хоча б одна сторона займає все поле, решта - по центру.
            let [w, h] = if turn == 3 { [size[1], size[0]] } else { size };
            assert!((rect[2] as f32 / rect[3] as f32 / (w / h) - 1.0).abs() < 0.01);
            assert!((0..2).any(|i| (rect[i + 2] as f32 - a4.printable[i]).abs() < 2.0));
            assert!((0..2).all(|i| ((2 * rect[i] + rect[i + 2]) as f32 - a4.printable[i]).abs() < 3.0));
        }
        // Справжній розмір: центр сторінки збігається з центром паперу.
        let (rect, turn) = place(A4, &a4, Paper::Actual);
        assert!(turn == 0 && (rect[2] as f32 / 600.0 * 72.0 - 595.0).abs() < 0.2 && rect[0] < 0);

        // Конверт на своєму папері вписується в поле друку, на більшому - 1:1.
        let a6 = area(105.0, 148.0);
        for size in [A6, [420.0, 298.0]] {
            let (rect, turn) = place(size, &a6, Paper::A6);
            assert!(inside(rect, &a6) && (turn == 3) == (size[0] > size[1]), "{rect:?} {turn}");
        }
        // Поштова наклейка 100 x 100 мм: угорі, посередині за шириною.
        let (rect, turn) = place([283.0, 283.0], &a6, Paper::A6);
        assert!(inside(rect, &a6) && turn == 0 && rect[1] == 0 && rect[2] == rect[3], "{rect:?}");
        assert!(((2 * rect[0] + rect[2]) as f32 - a6.printable[0]).abs() < 3.0, "{rect:?}");
        let (rect, _) = place(A6, &a4, Paper::A6);
        assert_eq!(rect[1], 0);
        assert!((rect[2] as f32 / 600.0 * 72.0 - 298.0).abs() < 0.2);
    }

    #[test]
    fn page_ranges() {
        assert_eq!(parse_range("1-3, 7", 10).unwrap(), [0, 1, 2, 6]);
        assert_eq!(parse_range(" 9 - ; -2", 10).unwrap(), [8, 9, 0, 1]);
        for bad in ["", " , ", "0", "11", "3-1", "a", "1-b", "2-99"] {
            assert_eq!(parse_range(bad, 10), None, "{bad}");
        }
        assert_eq!(format_range([0, 1, 2, 6, 8, 9]), "1-3, 7, 9-10");
        assert_eq!(paper_code(A6), PAPER_A6);
        assert_eq!(paper_code([842.0, 595.0]), PAPER_A4);
    }

    /// Справжнє завдання друку через віртуальний принтер Windows. Папір не витрачається ніколи.
    #[test]
    fn prints_through_windows_spooler() {
        const VIRTUAL: &str = "Microsoft Print to PDF";
        if !printers().names.iter().any(|n| n == VIRTUAL) {
            eprintln!("«{VIRTUAL}» не встановлено, перевірку пропущено");
            return;
        }
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (tx, events) = channel();
        let start = |tx: std::sync::mpsc::Sender<EngineEvent>| {
            Engine::start(root.join("libs/pdfium.dll"), move |e| drop(tx.send(e)))
        };
        let engine = start(tx.clone());
        let output = std::env::temp_dir().join(format!("pdfws-print-{}.pdf", std::process::id()));
        let open = |engine: &Engine, id: &str, path: &Path, password: Option<&str>| {
            engine.open(id.into(), Input { path: path.into(), temporary: false }, password.map(Into::into));
            match events.recv_timeout(Duration::from_secs(10)).unwrap() {
                EngineEvent::Opened { info, .. } => info.sizes,
                _ => panic!("{} не відкрився", path.display()),
            }
        };
        // Форма (друкується картинкою) та звичайний текст (вектором); у першій 2-га сторінка альбомна.
        // Останнє - скільки сторінок на боці аркуша.
        for (name, password, per_side) in [("locked_form.pdf", Some("пароль1"), 1), ("text_and_scan.pdf", None, 1), ("text_and_scan.pdf", None, 2)] {
            let sizes = open(&engine, name, &root.join("tests/fixtures").join(name), password);
            let sheets: Vec<_> = sizes.iter().enumerate().map(|(i, s)| Sheet { page: Page::main(i), size: *s, number: i }).collect();
            let options = Options {
                printer: VIRTUAL.into(),
                paper: Paper::FitA4,
                duplex: Duplex::Off,
                tray: None,
                copies: 1,
                per_side,
                output: Some(output.clone()),
            };
            let draw = |s: Spot| engine.draw(Drawing { doc: name.into(), page: s.page, dc: s.dc, dpi: s.dpi, rect: s.rect, picture: false });
            let mut seen = Vec::new();
            run("Перевірка", &sheets, &options, &AtomicBool::new(false), draw, |done, all| seen.push((done, all))).unwrap();
            assert_eq!(seen.last(), Some(&(sheets.len(), sheets.len())));
            // Драйвер дописує файл уже після EndDoc.
            let started = std::time::Instant::now();
            while !std::fs::read(&output).is_ok_and(|d| d.trim_ascii_end().ends_with(b"%%EOF")) {
                assert!(started.elapsed() < Duration::from_secs(20), "файл друку не з'явився");
                thread::sleep(Duration::from_millis(20));
            }
            let printed = open(&engine, "out", &output, None);
            assert_eq!(printed.len(), sheets.len().div_ceil(per_side));
            let upright = |[w, h]: &PageSize| [w.min(*h), w.max(*h)];
            assert!(printed.iter().map(upright).all(|[w, h]| (w - 595.0).abs() < 3.0 && (h - 842.0).abs() < 3.0), "{printed:?}");
            // На кожному аркуші щось надруковано.
            for index in 0..printed.len() {
                let full = printed[index].map(|v| v.round() as u32);
                let request = crate::pdf_engine::RenderRequest {
                    doc: "out".into(),
                    page: Page::main(index),
                    full,
                    crop: [0, 0, full[0], full[1]],
                    thumb: false,
                };
                engine.set_wanted(vec![request]);
                let EngineEvent::Rendered(image) = events.recv_timeout(Duration::from_secs(10)).unwrap() else { panic!() };
                let dark = image.rgba.chunks_exact(4).filter(|p| p[0] < 128).count();
                assert!(dark > 30, "{name}, сторінка {index}: {dark} темних точок");
            }
            for doc in ["out", name] {
                engine.close(doc.into());
                assert!(matches!(events.recv_timeout(Duration::from_secs(10)), Ok(EngineEvent::Closed { .. })));
            }
            std::fs::remove_file(&output).unwrap();
        }
        // Після зупинки в тому ж процесі працює новий рушій.
        engine.stop();
        let engine = start(tx);
        open(&engine, "again", &root.join("tests/fixtures/text_and_scan.pdf"), None);
        engine.stop();
    }
}
