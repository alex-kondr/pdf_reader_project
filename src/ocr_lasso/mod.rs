//! Розпізнавання фрагментів сторінки у фоновому потоці.

mod gemini;
pub mod pages;
mod table;
mod tesseract;

use crate::{
    pdf_engine::{Mode, Part, Snapshot},
    text_clean::clean,
};
pub use gemini::Gemini;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{Sender, channel},
    },
    thread,
};
use tesseract::{Tesseract, WORKERS};

/// Сірий фрагмент, готовий до розпізнавання.
struct Gray {
    width: usize,
    height: usize,
    dpi: u32,
    pixels: Vec<u8>,
}

/// Сіре зображення з легким підвищенням контрасту: 1-й і 99-й процентилі стають чорним і білим.
fn to_gray(image: &Snapshot) -> Gray {
    let mut pixels: Vec<u8> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| ((u32::from(p[0]) * 77 + u32::from(p[1]) * 150 + u32::from(p[2]) * 29) >> 8) as u8)
        .collect();
    stretch(&mut pixels);
    Gray { width: image.size[0] as usize, height: image.size[1] as usize, dpi: image.dpi, pixels }
}

fn stretch(pixels: &mut [u8]) {
    let mut histogram = [0usize; 256];
    pixels.iter().for_each(|p| histogram[usize::from(*p)] += 1);
    let percentile = |share: usize| {
        let mut left = pixels.len() * share / 100;
        histogram.iter().position(|n| {
            let found = *n > left;
            left = left.saturating_sub(*n);
            found
        })
    };
    let (lo, hi) = (percentile(1).unwrap_or(0) as i32, percentile(99).unwrap_or(255) as i32);
    // Майже рівний фон не розтягуємо, щоб не перетворити шум на «текст».
    if hi - lo >= 40 {
        let table: Vec<u8> = (0..256).map(|v| ((v - lo) * 255 / (hi - lo)).clamp(0, 255) as u8).collect();
        pixels.iter_mut().for_each(|p| *p = table[usize::from(*p)]);
    }
}

/// `№` у заголовку колонки номерів: «Хо», «Мо з/п» -> «№», «№ з/п».
fn numero_header(text: &str) -> String {
    let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
    let misread = ["Хо", "Хе", "Мо", "Ме", "Ле", "Ne", "Nе", "Nо", "М»", "М°", "N°"].contains(&word);
    if misread && ["", "з/п", "п/п"].contains(&rest) { format!("№ {rest}").trim_end().into() } else { text.into() }
}

/// Готове для буфера обміну.
#[derive(Debug, Default, PartialEq)]
pub struct Copied {
    pub text: String,
    pub table: Option<CopiedTable>,
}

#[derive(Debug, PartialEq)]
pub struct CopiedTable {
    pub html: String,
    pub rows: usize,
    pub cols: usize,
}

pub type Outcome = Result<Copied, String>;

enum Job {
    /// Завантажити рушій заздалегідь.
    Warm,
    Recognize { token: u64, parts: Vec<Part>, mode: Mode },
}

type Done = Arc<dyn Fn(u64, Outcome) + Send + Sync>;

pub struct Service {
    jobs: Sender<Job>,
    done: Done,
}

impl Service {
    /// `dir` - папка з бібліотеками. Рушій завантажується лише за першої потреби.
    pub fn start(dir: PathBuf, done: impl Fn(u64, Outcome) + Send + Sync + 'static) -> Self {
        let done: Done = Arc::new(done);
        let (jobs, queue) = channel();
        let report = done.clone();
        thread::Builder::new()
            .name("ocr".into())
            .spawn(move || {
                let mut engine: Option<Tesseract> = None;
                for job in queue {
                    let mut error = None;
                    if engine.is_none() {
                        match Tesseract::load(&dir, WORKERS) {
                            Ok(e) => engine = Some(e),
                            Err(e) => error = Some(e),
                        }
                    }
                    if let Job::Recognize { token, parts, mode } = job {
                        let result = match &mut engine {
                            Some(engine) => recognize(engine, parts, mode),
                            None => Err(error.unwrap_or_default()),
                        };
                        report(token, result);
                    }
                }
            })
            .expect("не вдалося створити потік OCR");
        Self { jobs, done }
    }

    pub fn warm(&self) {
        let _ = self.jobs.send(Job::Warm);
    }

    pub fn recognize(&self, token: u64, parts: Vec<Part>, mode: Mode) {
        let _ = self.jobs.send(Job::Recognize { token, parts, mode });
    }

    /// Окремий потік: повільна мережа не має затримувати офлайн OCR.
    pub fn recognize_with_ai(&self, token: u64, parts: Vec<Part>, gemini: Gemini) {
        let done = self.done.clone();
        thread::spawn(move || done(token, join(parts, |image| gemini.recognize(image))));
    }
}

fn recognize(engine: &mut Tesseract, parts: Vec<Part>, mode: Mode) -> Outcome {
    if let ([Part::Image(image)], Mode::Auto | Mode::Table) = (&parts[..], mode) {
        if let Some(copied) = recognize_table(engine, image, mode)? {
            return Ok(copied);
        }
        if mode == Mode::Table {
            return Err(tr!("Таблиці тут не знайдено.", "No table found here.").into());
        }
    }
    join(parts, |image| engine.recognize(&to_gray(image)))
}

fn recognize_table(engine: &mut Tesseract, image: &Snapshot, mode: Mode) -> Result<Option<Copied>, String> {
    let mut gray = to_gray(image);
    let (mut blocks, turned) = table::ruled(&mut gray);
    if blocks.is_empty() && mode == Mode::Table {
        blocks.extend(table::unruled(&gray).map(table::Block::Table));
    }
    if blocks.is_empty() {
        return Ok(None);
    }
    // Точний текст із PDF кращий за OCR, доки знімок не повернуто.
    let chars = if turned { &[][..] } else { &image.chars[..] };
    let rect = |block: &table::Block| match block {
        table::Block::Text(rows) => vec![[0, rows.start, gray.width, rows.end]],
        table::Block::Table(t) => t.cells.iter().map(|c| c.rect).collect(),
    };
    // Комірки, яких немає в текстовому шарі, розпізнаються разом: `Err` - номер у цьому списку.
    let mut images = Vec::new();
    let mut read = |r| match (table::cell_text(chars, r), table::cell_image(&gray, r)) {
        (Some(text), _) => Ok(text),
        (None, None) => Ok(String::new()),
        (None, Some(image)) => {
            images.push(image);
            Err(images.len() - 1)
        }
    };
    let contents: Vec<Vec<Result<String, usize>>> =
        blocks.iter().map(|b| rect(b).into_iter().map(&mut read).collect()).collect();
    let recognized = engine.recognize_all(&images)?;

    let (mut text, mut html, mut size) = (Vec::new(), String::new(), None);
    for (block, cells) in blocks.iter().zip(contents) {
        let first_from_ocr = cells.first().is_some_and(Result::is_err);
        let cells = cells.into_iter().map(|c| clean(&c.unwrap_or_else(|i| recognized[i].clone())));
        match block {
            table::Block::Text(_) => {
                for paragraph in cells.filter(|c| !c.is_empty()) {
                    for line in paragraph.lines() {
                        html += &format!("<p>{}</p>", table::escape(line));
                    }
                    text.push(paragraph);
                }
            }
            table::Block::Table(t) => {
                let mut cells: Vec<String> = cells.map(|c| table::unwrap_lines(&c)).collect();
                // Заголовок першої колонки: модель `ukr` читає «№» як «Хо», і числа поруч немає.
                if let Some(first) = cells.first_mut().filter(|_| first_from_ocr) {
                    *first = numero_header(first);
                }
                html += &t.html(&cells, gray.dpi);
                text.push(t.plain(&cells));
                size.get_or_insert(t.size());
            }
        }
    }
    Ok(size.map(|(rows, cols)| Copied { text: text.join("\n"), table: Some(CopiedTable { html, rows, cols }) }))
}

/// Збирає текст із частин; `recognize` викликається лише для зображень.
pub fn join(parts: Vec<Part>, mut recognize: impl FnMut(&Snapshot) -> Result<String, String>) -> Outcome {
    let mut out = String::new();
    for part in parts {
        let text = match part {
            Part::Text(text) => text,
            Part::Image(image) => recognize(&image)?,
        };
        let text = clean(&text);
        if !text.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out += &text;
        }
    }
    Ok(Copied { text: out, table: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_is_stretched_but_blank_stays_blank() {
        let image = |values: &[u8]| Snapshot {
            size: [values.len() as u32, 1],
            rgba: values.iter().flat_map(|v| [*v, *v, *v, 255]).collect(),
            dpi: 300,
            chars: Vec::new(),
        };
        let text = to_gray(&image(&[80, 80, 150, 200, 200]));
        assert_eq!((text.pixels[0], text.pixels[4]), (0, 255));
        assert_eq!(to_gray(&image(&[200, 210, 205])).pixels, [200, 210, 205]);
    }

    /// Увесь шлях: рушій PDF -> знімок -> Tesseract -> очищений текст.
    #[test]
    fn lasso_reads_ukrainian_scan() {
        use crate::pdf_engine::{Engine, EngineEvent, Input, PDFIUM_TESTS, Source, page_model::main_pages};
        use std::{path::Path, sync::mpsc::channel, time::Instant};
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let libs = Path::new(env!("CARGO_MANIFEST_DIR")).join("libs");
        let file = libs.join("../tests/fixtures/text_and_scan.pdf");
        let (texts, recognized) = channel();
        let service = Service::start(libs.clone(), move |_, result| texts.send(result).unwrap());
        let (events, received) = channel();
        let engine = Engine::start(libs.join("pdfium.dll"), move |e| drop(events.send(e)));
        engine.open("d".into(), Input { path: file, temporary: false }, None);
        let read = |source| {
            engine.extract("d".into(), main_pages(3), source, 1, Mode::Auto);
            let start = Instant::now();
            loop {
                match received.recv().unwrap() {
                    EngineEvent::Extracted(e) => service.recognize(1, e.parts, e.mode),
                    EngineEvent::OpenFailed { error, .. } => panic!("{error:?}"),
                    _ => continue,
                }
                let Copied { text, table: None } = recognized.recv().unwrap().unwrap() else { panic!("тут немає таблиці") };
                println!("{} мс", start.elapsed().as_millis());
                return text;
            }
        };
        // Скан займає 456 x 115 пт від точки (60, 127).
        let scan = Source::Area { page: 2, rect: [60.0, 127.0, 516.0, 242.0] };
        read(scan.clone());
        let text = read(scan);
        for expected in [
            "Заява про щорічну відпустку",
            "Прошу надати мені, Євгенії Іщенко, частину щорічної відпустки з 24.12.2026 тривалістю 14 календарних днів.",
            "справи № 157/26-Вх, під'їзд 3.",
            "Підпис перевірено, об'єкт знаходиться у місті Київ.",
        ] {
            assert!(text.contains(expected), "немає «{expected}» у:\n{text}");
        }
        assert_eq!(read(Source::Area { page: 2, rect: [60.0, 400.0, 516.0, 500.0] }), "");
        // Бита таблиця ToUnicode: копіювання саме переходить на OCR.
        let broken = read(Source::Range { from: (1, 0), to: (1, usize::MAX) });
        assert!(broken.contains("2026") && broken.contains("NOT COPY THIS"), "{broken}");
        engine.close("d".into());
        while !matches!(received.recv().unwrap(), EngineEvent::Closed { .. }) {}
    }

    /// Перекошений зашумлений скан із сірою шапкою та об'єднаними комірками.
    #[test]
    fn scanned_table_becomes_html() {
        let libs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("libs");
        let raw = include_bytes!("../../tests/fixtures/table_scan.gray.z");
        let mut pixels = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&raw[..]), &mut pixels).unwrap();
        let size = [2480, pixels.len() as u32 / 2480];
        let rgba = pixels.iter().flat_map(|v| [*v, *v, *v, 255]).collect();
        let image = Snapshot { size, rgba, dpi: 300, chars: Vec::new() };
        let mut engine = Tesseract::load(&libs, WORKERS).unwrap();
        let start = std::time::Instant::now();
        let copied = recognize(&mut engine, vec![Part::Image(image)], Mode::Auto).unwrap();
        println!("{} мс\n{}", start.elapsed().as_millis(), copied.text);
        let table = copied.table.expect("таблицю не знайдено");
        println!("{}", table.html);
        assert_eq!((table.rows, table.cols), (6, 5));
        assert!(copied.text.starts_with("Відомість про залишки коштів\n"), "{}", copied.text);
        for row in [
            "1\tЗаробітна плата працівників\t125 340,50\t118 900,00\tвиконано",
            "2\tКомунальні послуги\t18 777,08\t19 003,14\t",
            "4\tВідрядження\t7 000,00\t0,00\tперенесено",
        ] {
            assert!(copied.text.contains(row), "немає «{row}» у:\n{}", copied.text);
        }
        assert!(copied.text.contains("\n№\t"), "{}", copied.text);
        assert!(table.html.contains("<td colspan=2 ") && table.html.matches("<td rowspan=2 ").count() == 3);
    }

    #[test]
    fn numero_in_the_first_header() {
        for (raw, fixed) in [("Хо", "№"), ("Мо з/п", "№ з/п"), ("№ п/п", "№ п/п"), ("Мо дітей", "Мо дітей"), ("", "")] {
            assert_eq!(numero_header(raw), fixed);
        }
    }

    #[test]
    fn parts_are_joined_in_order() {
        let snapshot = Snapshot { size: [1, 1], rgba: vec![0; 4], dpi: 300, chars: Vec::new() };
        let parts = vec![Part::Text("один \r\n".into()), Part::Image(snapshot), Part::Text(" ".into())];
        assert_eq!(join(parts, |_| Ok("Два\n".into())).unwrap().text, "один\nДва");
    }
}
