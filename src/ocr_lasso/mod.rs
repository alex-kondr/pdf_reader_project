//! Розпізнавання фрагментів сторінки у фоновому потоці.

mod gemini;
mod tesseract;

use crate::{
    pdf_engine::{Part, Snapshot},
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
use tesseract::Tesseract;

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
    Gray { width: image.size[0] as usize, height: image.size[1] as usize, dpi: image.dpi, pixels }
}

enum Job {
    /// Завантажити рушій заздалегідь.
    Warm,
    Recognize { token: u64, parts: Vec<Part> },
}

type Done = Arc<dyn Fn(u64, Result<String, String>) + Send + Sync>;

pub struct Service {
    jobs: Sender<Job>,
    done: Done,
}

impl Service {
    /// `dir` - папка з бібліотеками. Рушій завантажується лише за першої потреби.
    pub fn start(dir: PathBuf, done: impl Fn(u64, Result<String, String>) + Send + Sync + 'static) -> Self {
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
                        match Tesseract::load(&dir) {
                            Ok(e) => engine = Some(e),
                            Err(e) => error = Some(e),
                        }
                    }
                    if let Job::Recognize { token, parts } = job {
                        let result = match &mut engine {
                            Some(engine) => join(parts, |image| engine.recognize(&to_gray(image))),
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

    pub fn recognize(&self, token: u64, parts: Vec<Part>) {
        let _ = self.jobs.send(Job::Recognize { token, parts });
    }

    /// Окремий потік: повільна мережа не має затримувати офлайн OCR.
    pub fn recognize_with_ai(&self, token: u64, parts: Vec<Part>, gemini: Gemini) {
        let done = self.done.clone();
        thread::spawn(move || done(token, join(parts, |image| gemini.recognize(image))));
    }
}

/// Збирає текст із частин; `recognize` викликається лише для зображень.
pub fn join(parts: Vec<Part>, mut recognize: impl FnMut(&Snapshot) -> Result<String, String>) -> Result<String, String> {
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
    Ok(out)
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
        };
        let text = to_gray(&image(&[80, 80, 150, 200, 200]));
        assert_eq!((text.pixels[0], text.pixels[4]), (0, 255));
        assert_eq!(to_gray(&image(&[200, 210, 205])).pixels, [200, 210, 205]);
    }

    /// Увесь шлях: рушій PDF -> знімок -> Tesseract -> очищений текст.
    #[test]
    fn lasso_reads_ukrainian_scan() {
        use crate::pdf_engine::{Engine, EngineEvent, PDFIUM_TESTS, Source};
        use std::{path::Path, sync::mpsc::channel, time::Instant};
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let libs = Path::new(env!("CARGO_MANIFEST_DIR")).join("libs");
        let file = libs.join("../tests/fixtures/text_and_scan.pdf");
        let (texts, recognized) = channel();
        let service = Service::start(libs.clone(), move |_, result| texts.send(result).unwrap());
        let (events, received) = channel();
        let engine = Engine::start(libs.join("pdfium.dll"), move |e| drop(events.send(e)));
        engine.open("d".into(), file, None);
        let read = |source| {
            engine.extract("d".into(), source, 1, false);
            let start = Instant::now();
            loop {
                match received.recv().unwrap() {
                    EngineEvent::Extracted(e) => service.recognize(1, e.parts),
                    EngineEvent::OpenFailed { error, .. } => panic!("{error:?}"),
                    _ => continue,
                }
                let text = recognized.recv().unwrap().unwrap();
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

    #[test]
    fn parts_are_joined_in_order() {
        let snapshot = Snapshot { size: [1, 1], rgba: vec![0; 4], dpi: 300 };
        let parts = vec![Part::Text("один \r\n".into()), Part::Image(snapshot), Part::Text(" ".into())];
        assert_eq!(join(parts, |_| Ok("Два\n".into())).unwrap(), "один\nДва");
    }
}
