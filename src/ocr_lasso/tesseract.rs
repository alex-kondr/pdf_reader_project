//! Офлайн OCR: Tesseract 5.2 (C API) з моделями `ukr+eng`.
//!
//! Windows.Media.Ocr не має української мови взагалі, тому рушій вбудовано.

#![allow(non_snake_case)]

use super::Gray;
use libloading::Library;
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

type Api = *mut c_void;

const OEM_LSTM_ONLY: c_int = 1;
const PSM_SINGLE_BLOCK: c_int = 6;
/// Сторінка з колонками, заголовками й таблицями: рушій сам шукає блоки тексту.
const PSM_AUTO: c_int = 3;
/// Рядок сторінки: слова та їхні місця в пікселях (ліво, верх, право, низ).
pub type Line = Vec<(String, [f32; 4])>;

/// Наскільки прочитане схоже на справжній текст.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quality {
    /// Літери в словах, довших за одну літеру.
    pub letters: f32,
    /// Середня певність рушія на літеру, 0-100.
    pub mean: f32,
    /// `false` - рядки стоять сторчма. Tesseract сам читає сторінку, яку повернули праворуч.
    pub upright: bool,
}

/// Стільки частин великого фрагмента розпізнається одночасно.
pub const WORKERS: usize = 3;
/// Менші частини не варті поділу (близько двох рядків тексту на 300 DPI).
const MIN_PART: usize = 120;

pub struct Tesseract {
    set_image: unsafe extern "C" fn(Api, *const u8, c_int, c_int, c_int, c_int),
    set_dpi: unsafe extern "C" fn(Api, c_int),
    get_text: unsafe extern "C" fn(Api) -> *mut c_char,
    get_tsv: unsafe extern "C" fn(Api, c_int) -> *mut c_char,
    set_mode: unsafe extern "C" fn(Api, c_int),
    free_text: unsafe extern "C" fn(*const c_char),
    delete: unsafe extern "C" fn(Api),
    workers: Vec<Worker>,
    // Порядок важливий: tesseract50.dll залежить від leptonica.
    _tesseract: Library,
    _leptonica: Library,
}

struct Worker(Api);
// SAFETY: кожен екземпляр API незалежний, а `&mut Worker` не дає двом потокам узяти один.
unsafe impl Send for Worker {}

impl Tesseract {
    /// `dir` містить DLL і папку `tessdata`.
    pub fn load(dir: &Path, workers: usize) -> Result<Self, String> {
        let library = |name: &str| {
            // SAFETY: завантажуємо лише власні бібліотеки за абсолютним шляхом.
            unsafe { Library::new(dir.join(name)) }.map_err(|e| trf!("Не вдалося завантажити {name}: {e}", "Could not load {name}: {e}"))
        };
        let leptonica = library("leptonica-1.82.0.dll")?;
        let tesseract = library("tesseract50.dll")?;
        // Tesseract відкриває моделі через fopen і не розуміє кирилиці у шляху,
        // тому шлях відносний. Решта програми користується лише абсолютними.
        std::env::set_current_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;

        // SAFETY: сигнатури відповідають tesseract/capi.h версії 5.2.
        unsafe {
            let bind = |e: libloading::Error| format!("tesseract50.dll: {e}");
            let create = *tesseract.get::<unsafe extern "C" fn() -> Api>(b"TessBaseAPICreate\0").map_err(bind)?;
            let init = *tesseract
                .get::<unsafe extern "C" fn(Api, *const c_char, *const c_char, c_int) -> c_int>(
                    b"TessBaseAPIInit2\0",
                )
                .map_err(bind)?;
            let set_mode = *tesseract
                .get::<unsafe extern "C" fn(Api, c_int)>(b"TessBaseAPISetPageSegMode\0")
                .map_err(bind)?;
            let mut this = Self {
                set_image: *tesseract.get(b"TessBaseAPISetImage\0").map_err(bind)?,
                set_dpi: *tesseract.get(b"TessBaseAPISetSourceResolution\0").map_err(bind)?,
                get_text: *tesseract.get(b"TessBaseAPIGetUTF8Text\0").map_err(bind)?,
                get_tsv: *tesseract.get(b"TessBaseAPIGetTsvText\0").map_err(bind)?,
                set_mode,
                free_text: *tesseract.get(b"TessDeleteText\0").map_err(bind)?,
                delete: *tesseract.get(b"TessBaseAPIDelete\0").map_err(bind)?,
                workers: Vec::new(),
                _tesseract: tesseract,
                _leptonica: leptonica,
            };
            for _ in 0..workers {
                let api = create();
                this.workers.push(Worker(api));
                if init(api, c"tessdata".as_ptr(), c"ukr+eng".as_ptr(), OEM_LSTM_ONLY) != 0 {
                    return Err(tr!("Не вдалося прочитати моделі OCR з папки tessdata.", "Could not read the OCR models from the tessdata folder.").into());
                }
                set_mode(api, PSM_SINGLE_BLOCK);
            }
            Ok(this)
        }
    }

    pub fn recognize(&mut self, image: &Gray) -> Result<String, String> {
        let w = image.width;
        let parts: Vec<Region> = split_rows(image, self.workers.len())
            .into_iter()
            .map(|rows| Region {
                width: w,
                height: rows.len(),
                dpi: image.dpi,
                pixels: &image.pixels[rows.start * w..rows.end * w],
            })
            .collect();
        self.run(&parts).map(|t| t.concat())
    }

    /// Окремі зображення (комірки таблиці), результати в тому самому порядку.
    pub fn recognize_all(&mut self, images: &[Gray]) -> Result<Vec<String>, String> {
        let regions: Vec<Region> = images
            .iter()
            .map(|i| Region { width: i.width, height: i.height, dpi: i.dpi, pixels: &i.pixels })
            .collect();
        self.run(&regions)
    }

    /// Слова цілої сторінки за рядками, місця - у пікселях.
    pub fn words(&mut self, image: &Gray) -> Result<(Vec<Line>, Quality), String> {
        let api = self.workers[0].0;
        // SAFETY: розміри відповідають буферу; Tesseract копіює його в SetImage.
        let raw = unsafe {
            (self.set_mode)(api, PSM_AUTO);
            let (w, h) = (image.width as c_int, image.height as c_int);
            (self.set_image)(api, image.pixels.as_ptr(), w, h, 1, w);
            (self.set_dpi)(api, image.dpi as c_int);
            (self.get_tsv)(api, 0)
        };
        if raw.is_null() {
            return Err(tr!("Рушій OCR не зміг обробити сторінку.", "The OCR engine could not process the page.").into());
        }
        // SAFETY: рядок щойно отримано від Tesseract, звільняємо його один раз.
        let table = unsafe {
            let table = CStr::from_ptr(raw).to_string_lossy().into_owned();
            (self.free_text)(raw);
            table
        };
        Ok(parse_words(&table))
    }

    fn run(&mut self, regions: &[Region]) -> Result<Vec<String>, String> {
        let (set_image, set_dpi, get_text, free_text) = (self.set_image, self.set_dpi, self.get_text, self.free_text);
        // `words` перемикає рушій на цілу сторінку, а в такому режимі самотня цифра в комірці губиться.
        // SAFETY: рушій живий, інших потоків ще немає.
        self.workers.iter().for_each(|w| unsafe { (self.set_mode)(w.0, PSM_SINGLE_BLOCK) });
        let next = AtomicUsize::new(0);
        let read = |worker: &mut Worker, r: &Region| {
            // SAFETY: розміри відповідають буферу; Tesseract копіює його в SetImage.
            unsafe {
                set_image(worker.0, r.pixels.as_ptr(), r.width as c_int, r.height as c_int, 1, r.width as c_int);
                set_dpi(worker.0, r.dpi as c_int);
                let raw = get_text(worker.0);
                if raw.is_null() {
                    return None;
                }
                let text = CStr::from_ptr(raw).to_string_lossy().into_owned();
                free_text(raw);
                Some(text)
            }
        };
        let mut texts: Vec<Option<String>> = vec![None; regions.len()];
        let done: Vec<(usize, Option<String>)> = thread::scope(|scope| {
            let running: Vec<_> = self
                .workers
                .iter_mut()
                .take(regions.len())
                .map(|worker| {
                    let (next, read) = (&next, &read);
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        while let Some(region) = {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            regions.get(i).map(|r| (i, r))
                        } {
                            out.push((region.0, read(worker, region.1)));
                        }
                        out
                    })
                })
                .collect();
            running.into_iter().filter_map(|t| t.join().ok()).flatten().collect()
        });
        for (i, text) in done {
            texts[i] = text;
        }
        let texts: Option<Vec<String>> = texts.into_iter().collect();
        texts.ok_or_else(|| tr!("Рушій OCR не зміг обробити фрагмент.", "The OCR engine could not process the fragment.").into())
    }
}

/// Стовпці TSV: рівень, сторінка, блок, абзац, рядок, слово, x, y, ширина, висота, певність, текст.
fn parse_words(table: &str) -> (Vec<Line>, Quality) {
    let (mut lines, mut place) = (Vec::<Vec<_>>::new(), None);
    let (mut letters, mut sure, mut standing) = (0.0, 0.0, 0.0);
    for row in table.lines() {
        let fields: Vec<&str> = row.splitn(12, '\t').collect();
        let [level, _, block, paragraph, line, _, x, y, w, h, confidence, text] = fields[..] else { continue };
        let text = text.trim();
        if level != "5" || text.is_empty() {
            continue;
        }
        let [x, y, w, h] = [x, y, w, h].map(|v| v.parse::<f32>().unwrap_or(0.0));
        let count = text.chars().filter(|c| c.is_alphabetic()).count() as f32;
        if count > 1.0 {
            letters += count;
            sure += count * confidence.parse::<f32>().unwrap_or(0.0);
            // Коротке слово і в звичайному рядку буває вищим, ніж ширшим.
            standing += if count < 4.0 { 0.0 } else if h > w { count } else { -count };
        }
        if place.replace((block, paragraph, line)) != Some((block, paragraph, line)) {
            lines.push(Vec::new());
        }
        if let Some(line) = lines.last_mut() {
            line.push((text.to_owned(), [x, y, x + w, y + h]));
        }
    }
    (lines, Quality { letters, mean: sure / letters.max(1.0), upright: standing <= 0.0 })
}

/// Прямокутник сірих пікселів без копіювання.
struct Region<'a> {
    width: usize,
    height: usize,
    dpi: u32,
    pixels: &'a [u8],
}

impl Drop for Tesseract {
    fn drop(&mut self) {
        for worker in &self.workers {
            // SAFETY: створено в `load`, більше ніде не використовується.
            unsafe { (self.delete)(worker.0) };
        }
    }
}

/// Ділить зображення на приблизно рівні частини лише по порожніх рядках пікселів,
/// щоб не розрізати текст. Якщо таких немає (перекошений скан), частина одна.
fn split_rows(image: &Gray, max_parts: usize) -> Vec<std::ops::Range<usize>> {
    let height = image.height;
    let count = (height / MIN_PART).clamp(1, max_parts);
    let blank: Vec<bool> = image
        .pixels
        .chunks_exact(image.width.max(1))
        .map(|row| {
            let (lo, hi) = row.iter().fold((255u8, 0u8), |(lo, hi), p| (lo.min(*p), hi.max(*p)));
            hi - lo < 60
        })
        .collect();
    let mut cuts = vec![0];
    for i in 1..count {
        let ideal = height * i / count;
        let reach = height / count / 3;
        // Середина найближчого порожнього проміжку.
        let near = (0..reach).flat_map(|d| [ideal - d, ideal + d]).find(|y| blank[*y]);
        if let Some(y) = near {
            let top = (0..y).rev().take_while(|y| blank[*y]).last().unwrap_or(y);
            let bottom = (y..height).take_while(|y| blank[*y]).last().unwrap_or(y);
            let cut = usize::midpoint(top, bottom);
            if cut > cuts[cuts.len() - 1] && cut < height {
                cuts.push(cut);
            }
        }
    }
    cuts.push(height);
    cuts.windows(2).map(|w| w[0]..w[1]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_grouped_into_lines() {
        let table = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
            1\t1\t0\t0\t0\t0\t0\t0\t100\t100\t-1\t\n\
            5\t1\t1\t1\t1\t1\t10\t20\t30\t8\t96\tНаказ\n\
            5\t1\t1\t1\t1\t2\t45\t20\t10\t8\t90\t№\n\
            5\t1\t1\t1\t2\t1\t10\t40\t5\t8\t95\t \n\
            5\t1\t1\t1\t2\t2\t10\t40\t20\t8\t95\tдата\n";
        let (words, quality) = parse_words(table);
        assert!(quality.letters == 9.0 && (95.0..96.0).contains(&quality.mean) && quality.upright, "{quality:?}");
        assert_eq!(words, [
            vec![("Наказ".into(), [10.0, 20.0, 40.0, 28.0]), ("№".into(), [45.0, 20.0, 55.0, 28.0])],
            vec![("дата".into(), [10.0, 40.0, 30.0, 48.0])],
        ]);
    }

    #[test]
    fn split_only_between_lines() {
        // Рядки тексту по 40 пікселів через 20 порожніх.
        let (width, height) = (100, 900);
        let ink = |y: usize| y % 60 < 40;
        let pixels = (0..width * height).map(|i| if ink(i / width) && i % 7 == 0 { 0 } else { 255 }).collect();
        let parts = split_rows(&Gray { width, height, dpi: 300, pixels }, 3);
        assert_eq!(parts.len(), 3);
        assert!(parts[0].start == 0 && parts[2].end == height);
        assert!(parts.windows(2).all(|p| p[0].end == p[1].start && !ink(p[0].end)), "{parts:?}");

        let solid = Gray { width, height, dpi: 300, pixels: [0, 255].repeat(width * height / 2) };
        assert_eq!(split_rows(&solid, 3), vec![0..height]);
    }
}
