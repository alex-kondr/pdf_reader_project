//! Розпізнавання цілих сторінок для пошуку й виділення тексту: кілька потоків, кожен зі своїм рушієм.
//!
//! Потоки з'являються лише за потреби й зникають, коли роботи немає: разом вони займають помітну пам'ять.

use super::{Gray, tesseract::{Quality, Tesseract}, to_gray};
use crate::{
    pdf_engine::{PageSize, Snapshot, turn_rect},
    text_clean::fix_number_sign,
    text_store::{Lines, Reading},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

/// Через стільки часу без роботи потік звільняє пам'ять.
const IDLE: Duration = Duration::from_secs(20);

struct Job {
    image: Gray,
    size: PageSize,
    done: Box<dyn FnOnce(Result<Reading, String>) + Send>,
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    threads: usize,
    idle: usize,
}

pub struct Pool {
    dir: PathBuf,
    shared: Arc<(Mutex<State>, Condvar)>,
}

/// Половина потоків процесора: користувач тим часом читає документ.
pub fn workers() -> usize {
    (thread::available_parallelism().map_or(2, usize::from) / 2).clamp(1, 8)
}

impl Pool {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, shared: Arc::default() }
    }

    /// `size` - розмір сторінки в пунктах, `urgent` - поза чергою. `done` викликається в іншому потоці.
    pub fn read(&self, image: &Snapshot, size: PageSize, urgent: bool, done: impl FnOnce(Result<Reading, String>) + Send + 'static) {
        let job = Job { image: to_gray(image), size, done: Box::new(done) };
        let mut state = self.shared.0.lock().unwrap();
        if urgent { state.jobs.push_front(job) } else { state.jobs.push_back(job) }
        if state.jobs.len() > state.idle && state.threads < workers() {
            state.threads += 1;
            let (dir, shared) = (self.dir.clone(), self.shared.clone());
            thread::Builder::new()
                .name("page-ocr".into())
                .spawn(move || work(&dir, &shared))
                .expect("не вдалося створити потік OCR");
        }
        drop(state);
        self.shared.1.notify_one();
    }
}

fn work(dir: &std::path::Path, (state, ready): &(Mutex<State>, Condvar)) {
    // SAFETY: псевдодескриптор власного потоку.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut engine = None;
    loop {
        let job = {
            let mut state = state.lock().unwrap();
            state.idle += 1;
            let (mut state, _) = ready.wait_timeout_while(state, IDLE, |s| s.jobs.is_empty()).unwrap();
            state.idle -= 1;
            let Some(job) = state.jobs.pop_front() else {
                state.threads -= 1;
                return;
            };
            job
        };
        let engine = engine.get_or_insert_with(|| Tesseract::load(dir, 1));
        let result = match engine {
            Ok(engine) => read(engine, job.image, job.size),
            Err(e) => Err(e.clone()),
        };
        (job.done)(result);
    }
}

/// Певність, з якою Tesseract читає рівний друкований текст, - понад 90, а догори дриґом - близько 20.
const GOOD: f32 = 70.0;

impl Quality {
    fn is_good(&self) -> bool {
        self.letters >= 20.0 && self.mean >= GOOD
    }

    fn weight(&self) -> f32 {
        self.letters * (self.mean - 30.0).max(0.0)
    }

    /// Чверті оберту, після яких рядки стануть рівно.
    fn turn(&self) -> u8 {
        if self.upright { 0 } else { 3 }
    }
}

/// Читає сторінку, як би вона не лежала. Рушій сам упорається з одним із боків,
/// тому погано прочитану сторінку досить перевернути догори дриґом і прочитати ще раз.
pub(super) fn read(engine: &mut Tesseract, mut image: Gray, size: PageSize) -> Result<Reading, String> {
    let (lines, first) = engine.words(&image)?;
    let (mut best, mut turn, mut quality) = (lines, first.turn(), first);
    if !first.is_good() {
        image.pixels.reverse();
        let (lines, second) = engine.words(&image)?;
        if second.weight() > first.weight() * 1.3 {
            (best, turn, quality) = (lines, (2 + second.turn()) % 4, second);
        }
    }
    let sure = quality.is_good();
    // Кілька невиразних слів ще нічого не кажуть про те, як лежить сторінка.
    let hint = sure || quality.letters >= 8.0 && quality.mean >= 45.0;
    let lines = to_points(best, &image, size);
    if !hint {
        return Ok(Reading { lines, size, turn: 0, sure });
    }
    // Рядки `lines` стоять сторчма лише тоді, коли сторінка лежить на боці.
    let (rest, upright) = (quality.turn(), if turn % 2 == 0 { size } else { [size[1], size[0]] });
    let lines = lines.into_iter().map(|l| l.into_iter().map(|(w, r)| (w, turn_rect(r, size, rest))).collect()).collect();
    Ok(Reading { lines, size: upright, turn, sure })
}

pub(super) fn to_points(mut lines: Lines, image: &Gray, size: PageSize) -> Lines {
    let (x, y) = (size[0] / image.width.max(1) as f32, size[1] / image.height.max(1) as f32);
    for line in &mut lines {
        // Знак № модель читає хибно; у рядку це видно за числом після нього.
        let joined = line.iter().map(|(word, _)| word.as_str()).collect::<Vec<_>>().join(" ");
        let fixed = fix_number_sign(&joined);
        for ((word, rect), fixed) in line.iter_mut().zip(fixed.split(' ')) {
            fixed.clone_into(word);
            *rect = [rect[0] * x, rect[1] * y, rect[2] * x, rect[3] * y];
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{Engine, EngineEvent, Input, PDFIUM_TESTS, page_model::Page};
    use std::sync::mpsc::channel;

    /// Увесь шлях пошуку: рушій відрізняє скан від тексту, а розпізнане слово стоїть на своєму місці.
    #[test]
    fn words_of_a_scan_stay_in_place() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let libs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("libs");
        let (events, received) = channel();
        let engine = Engine::start(libs.join("pdfium.dll"), move |e| drop(events.send(e)));
        let file = libs.join("../tests/fixtures/text_and_scan.pdf");
        engine.open("d".into(), Input { path: file, temporary: false }, None);
        // Останньої сторінки немає, але відповідь усе одно має бути.
        (0..4).for_each(|i| engine.look_up("d".into(), Page::main(i), 7, None, false));
        let mut scans = Vec::new();
        while scans.len() < 4 {
            if let EngineEvent::Searchable { scan, token: 7, .. } = received.recv().unwrap() {
                scans.push(scan);
            }
        }
        // Звичайний текст, битий шрифт, скан.
        assert_eq!(scans.iter().map(Option::is_some).collect::<Vec<_>>(), [false, true, true, false]);
        assert_ne!(scans[1], scans[2]);

        engine.look_up("d".into(), Page::main(2), 8, scans[2], false);
        let (image, size) = loop {
            if let EngineEvent::Pictured { image, size, token: 8, .. } = received.recv().unwrap() {
                break (image.unwrap(), size);
            }
        };
        engine.stop();
        let (done, result) = channel();
        Pool::new(libs).read(&image, size, false, move |r| drop(done.send(r)));
        let reading = result.recv().unwrap().unwrap();
        assert!(reading.sure && reading.turn == 0);
        let text = reading.text();
        let all: String = text.chars().iter().collect();
        assert!(all.contains("Заява про щорічну відпустку") && all.contains("№ 157/26-Вх"), "{all}");
        // Скан займає 456 x 115 пт від точки (60, 127); заголовок - його другий рядок.
        let at = all[..all.find("Заява").unwrap()].chars().count();
        let r = text.rects(at..at + 5)[0];
        assert!(r[0] > 60.0 && r[2] < 200.0 && r[1] > 127.0 && r[3] < 175.0 && r[3] - r[1] < 25.0, "{r:?}");
    }
}
