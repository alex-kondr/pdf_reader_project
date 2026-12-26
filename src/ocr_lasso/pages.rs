//! Розпізнавання цілих сторінок для пошуку: кілька потоків, кожен зі своїм рушієм.
//!
//! Потоки з'являються лише за потреби й зникають, коли роботи немає: разом вони займають помітну пам'ять.

use super::{Gray, tesseract::Tesseract, to_gray};
use crate::{
    pdf_engine::{PageSize, Snapshot, text_layer::PageText},
    text_clean::fix_number_sign,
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
    done: Box<dyn FnOnce(Result<PageText, String>) + Send>,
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

    /// `size` - розмір сторінки в пунктах. `done` викликається в іншому потоці.
    pub fn read(&self, image: &Snapshot, size: PageSize, done: impl FnOnce(Result<PageText, String>) + Send + 'static) {
        let job = Job { image: to_gray(image), size, done: Box::new(done) };
        let mut state = self.shared.0.lock().unwrap();
        state.jobs.push_back(job);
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
            Ok(engine) => engine.words(&job.image).map(|lines| to_text(lines, &job.image, job.size)),
            Err(e) => Err(e.clone()),
        };
        (job.done)(result);
    }
}

fn to_text(mut lines: Vec<Vec<(String, [f32; 4])>>, image: &Gray, size: PageSize) -> PageText {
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
    PageText::from_words(&lines)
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
        (0..4).for_each(|i| engine.look_up("d".into(), Page::main(i), 7, false));
        let mut scans = Vec::new();
        while scans.len() < 4 {
            if let EngineEvent::Searchable { scan, token: 7, .. } = received.recv().unwrap() {
                scans.push(scan);
            }
        }
        // Звичайний текст, битий шрифт, скан.
        assert_eq!(scans, [false, true, true, false]);

        engine.look_up("d".into(), Page::main(2), 8, true);
        let (image, size) = loop {
            if let EngineEvent::Pictured { image, size, token: 8, .. } = received.recv().unwrap() {
                break (image.unwrap(), size);
            }
        };
        engine.stop();
        let (done, result) = channel();
        Pool::new(libs).read(&image, size, move |r| drop(done.send(r)));
        let text = result.recv().unwrap().unwrap();
        let all: String = text.chars().iter().collect();
        assert!(all.contains("Заява про щорічну відпустку") && all.contains("№ 157/26-Вх"), "{all}");
        // Скан займає 456 x 115 пт від точки (60, 127); заголовок - його другий рядок.
        let at = all[..all.find("Заява").unwrap()].chars().count();
        let r = text.rects(at..at + 5)[0];
        assert!(r[0] > 60.0 && r[2] < 200.0 && r[1] > 127.0 && r[3] < 175.0 && r[3] - r[1] < 25.0, "{r:?}");
    }
}
