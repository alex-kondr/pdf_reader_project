//! Текст сторінок для виділення й копіювання: власний текст PDF або розпізнаний зі скану.
//!
//! Користувач виділяє однаково і текст, і скан: якщо на сторінці картинка, вона розпізнається сама,
//! щойно на ній затримається курсор.

use crate::{
    ocr_lasso::pages::workers,
    pdf_engine::{ScanPage, page_model::Page, text_layer::PageText},
    search::Request,
    text_store::Reading,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    sync::Arc,
};

/// Відповіді на ці запити належать виділенню, решта - пошуку.
const MINE: u64 = 1 << 63;
/// Сторінку, де стільки власного тексту, можна виділяти, не чекаючи розпізнавання картинок на ній.
const ENOUGH: usize = 200;
/// Стільки сторінок водночас розпізнається, поки користувач читає.
const CALM: usize = 2;
/// Стільки сторінок рушій читає наперед під час копіювання.
const AHEAD: usize = 16;

pub fn is_mine(token: u64) -> bool {
    token & MINE != 0
}

enum State {
    /// Рушій читає текст сторінки.
    Asked,
    /// Це скан: `own` - те, що на ньому є й без розпізнавання.
    Scan { picture: ScanPage, own: Arc<PageText>, reading: bool },
}

/// Копіювання тексту багатьох сторінок.
struct Job {
    waiting: VecDeque<(usize, Page, Range<usize>)>,
    parts: Vec<Option<String>>,
    recognized: bool,
    broken: bool,
}

#[derive(Debug, PartialEq)]
pub struct Collected {
    pub parts: Vec<String>,
    /// Власний текст сторінок місцями не читається через шрифт, а розпізнавати їх ніхто не став.
    pub broken: bool,
}

/// Читає сторінки одного документа.
#[derive(Default)]
pub struct Reader {
    pages: HashMap<Page, State>,
    /// Розпізнане: ключ - вміст сторінки, тому перестановка й збереження документа його не скасовують.
    readings: HashMap<ScanPage, Reading>,
    /// Сторінки, у виданому тексті яких є розпізнане.
    mixed: HashSet<Page>,
    generation: u64,
    job: Option<Job>,
}

/// Текст сторінки, який можна показувати. `last` - іншого вже не буде.
pub struct Ready {
    pub page: Page,
    pub text: Arc<PageText>,
    pub last: bool,
}

impl Reader {
    fn token(&self) -> u64 {
        MINE | self.generation
    }

    fn request(&self, page: Page, picture: Option<ScanPage>) -> Request {
        Request { page, token: self.token(), picture }
    }

    /// Запит на текст сторінки; `None` - його вже надіслано.
    pub fn ask(&mut self, page: Page) -> Option<Request> {
        if self.pages.contains_key(&page) {
            return None;
        }
        self.pages.insert(page, State::Asked);
        Some(self.request(page, None))
    }

    /// Власний текст сторінки, якого досить, щоб виділяти ще до розпізнавання.
    pub fn early(&self, page: Page) -> Option<Arc<PageText>> {
        let State::Scan { own, .. } = self.pages.get(&page)? else { return None };
        (own.letters().0 >= ENOUGH && !own.is_broken(0..usize::MAX)).then(|| own.clone())
    }

    /// Рушій прочитав сторінку. `known` - текст скану, розпізнаний раніше.
    pub fn page_read(&mut self, page: Page, token: u64, own: Arc<PageText>, scan: Option<ScanPage>, known: Option<Reading>) -> Option<Ready> {
        if token != self.token() || !matches!(self.pages.get(&page), Some(State::Asked)) {
            return None;
        }
        let known = scan.and_then(|s| known.or_else(|| self.readings.get(&s).cloned()));
        match (scan, known) {
            (Some(picture), None) => {
                self.pages.insert(page, State::Scan { picture, own, reading: false });
                self.early(page).map(|text| Ready { page, text, last: false })
            }
            (Some(picture), Some(reading)) => {
                let text = Arc::new(own.over(&reading.text()));
                self.readings.insert(picture, reading);
                Some(self.finish(page, text, true))
            }
            (None, _) => Some(self.finish(page, own, false)),
        }
    }

    pub fn recognized(&mut self, page: Page, token: u64, result: Result<Reading, String>) -> Option<Ready> {
        if token != self.token() {
            return None;
        }
        let Some(State::Scan { picture, own, reading: true }) = self.pages.get(&page) else { return None };
        let (picture, own) = (*picture, own.clone());
        let Ok(reading) = result else { return Some(self.finish(page, own, false)) };
        let text = Arc::new(own.over(&reading.text()));
        self.readings.insert(picture, reading);
        Some(self.finish(page, text, true))
    }

    /// Запам'ятовує розпізнане для пошуку, щоб не робити того самого двічі.
    pub fn learn(&mut self, picture: ScanPage, reading: &Reading) {
        self.readings.entry(picture).or_insert_with(|| reading.clone());
    }

    pub fn known(&self, picture: &ScanPage) -> Option<&Reading> {
        self.readings.get(picture)
    }

    /// Усе розпізнане досі.
    pub fn readings(&self) -> &HashMap<ScanPage, Reading> {
        &self.readings
    }

    fn finish(&mut self, page: Page, text: Arc<PageText>, recognized: bool) -> Ready {
        self.pages.remove(&page);
        if recognized {
            self.mixed.insert(page);
        }
        if let Some(job) = &mut self.job {
            // Та сама сторінка може трапитися в документі двічі.
            while let Some(at) = job.waiting.iter().position(|w| w.1 == page) {
                let Some((part, _, range)) = job.waiting.remove(at) else { break };
                job.recognized |= recognized;
                job.broken |= !recognized && text.is_broken(range.clone());
                job.parts[part] = Some(text.text(range));
            }
        }
        Ready { page, text, last: true }
    }

    /// Чи доведеться ще чекати на розпізнавання цієї сторінки.
    pub fn is_scan(&self, page: Page) -> bool {
        matches!(self.pages.get(&page), Some(State::Scan { .. }))
    }

    /// Починає розпізнавати сторінку. `now` - користувач уже чекає на текст.
    pub fn recognize(&mut self, page: Page, now: bool) -> Option<Request> {
        self.start(page, if now { usize::MAX } else { CALM })
    }

    fn start(&mut self, page: Page, limit: usize) -> Option<Request> {
        let busy = self.pages.values().filter(|s| matches!(s, State::Scan { reading: true, .. })).count();
        let token = self.token();
        match self.pages.get_mut(&page) {
            Some(State::Scan { picture, reading, .. }) if !*reading && busy < limit => {
                *reading = true;
                Some(Request { page, token, picture: Some(*picture) })
            }
            _ => None,
        }
    }

    /// Збирає текст вказаних частин сторінок для копіювання. Те, що вже показано, читати вдруге не треба.
    pub fn collect(&mut self, pages: Vec<(Page, Range<usize>, Option<Arc<PageText>>)>) {
        let mut job = Job { waiting: VecDeque::new(), parts: vec![None; pages.len()], recognized: false, broken: false };
        for (i, (page, range, shown)) in pages.into_iter().enumerate() {
            match shown.filter(|t| range.end <= t.chars().len()) {
                Some(text) => {
                    let recognized = self.mixed.contains(&page);
                    job.recognized |= recognized;
                    job.broken |= !recognized && text.is_broken(range.clone());
                    job.parts[i] = Some(text.text(range));
                }
                None => job.waiting.push_back((i, page, range)),
            }
        }
        self.job = Some(job);
    }

    /// Запити, яких бракує для копіювання.
    pub fn requests(&mut self) -> Vec<Request> {
        let Some(job) = &self.job else { return Vec::new() };
        let next: Vec<Page> = job.waiting.iter().take(AHEAD).map(|w| w.1).collect();
        let mut out: Vec<Request> = next.iter().filter_map(|p| self.ask(*p)).collect();
        out.extend(next.iter().filter_map(|p| self.start(*p, workers() + 2)));
        out
    }

    /// Скільки сторінок уже зібрано і скільки треба; `None` - нічого не копіюється.
    pub fn progress(&self) -> Option<(usize, usize)> {
        self.job.as_ref().map(|j| (j.parts.len() - j.waiting.len(), j.parts.len()))
    }

    pub fn collected(&mut self) -> Option<Collected> {
        let job = self.job.take_if(|j| j.waiting.is_empty())?;
        Some(Collected { parts: job.parts.into_iter().flatten().collect(), broken: job.broken && !job.recognized })
    }

    pub fn stop(&mut self) {
        self.job = None;
    }

    /// Документ збережено: сторінки звуться інакше, тому відповіді на старі запити не потрібні.
    pub fn renumber(&mut self) {
        self.generation += 1;
        self.pages.clear();
        self.mixed.clear();
        self.job = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Arc<PageText> {
        Arc::new(PageText::from_words(&[vec![(s.into(), [10.0, 10.0, 90.0, 20.0])]]))
    }

    fn reading(s: &str) -> Reading {
        Reading { lines: vec![vec![(s.into(), [10.0, 50.0, 90.0, 60.0])]], size: [100.0, 100.0], turn: 0, sure: true }
    }

    fn scan(key: u8) -> ScanPage {
        ScanPage { key: [key; 32], turn: 0 }
    }

    fn shown(ready: Option<Ready>) -> Option<(String, bool)> {
        ready.map(|r| (r.text.text(0..usize::MAX), r.last))
    }

    #[test]
    fn scan_is_recognized_only_when_wanted() {
        let mut r = Reader::default();
        let page = Page::main(0);
        let asked = r.ask(page).unwrap();
        assert!(is_mine(asked.token) && asked.picture.is_none() && r.ask(page).is_none());
        // Номер сторінки на скані - ще не текст, який виділяють.
        assert!(r.page_read(page, asked.token, text("5"), Some(scan(1)), None).is_none());
        assert!(r.is_scan(page));
        let request = r.recognize(page, false).unwrap();
        assert_eq!(request.picture, Some(scan(1)));
        assert!(r.recognize(page, true).is_none(), "двічі не розпізнаємо");
        assert_eq!(shown(r.recognized(page, request.token, Ok(reading("Наказ")))), Some(("5\nНаказ\n".into(), true)));
        // Та сама сторінка на іншому місці після збереження.
        r.renumber();
        let moved = Page::main(3);
        let asked = r.ask(moved).unwrap();
        assert_eq!(shown(r.page_read(moved, asked.token, text("5"), Some(scan(1)), None)), Some(("5\nНаказ\n".into(), true)));
        // Відповідь на запит, надісланий до збереження.
        assert!(r.recognized(page, request.token, Ok(reading("x"))).is_none());
    }

    #[test]
    fn page_with_own_text_does_not_wait_for_its_pictures() {
        let mut r = Reader::default();
        let page = Page::main(0);
        let own = "а".repeat(300);
        let token = r.ask(page).unwrap().token;
        assert_eq!(shown(r.page_read(page, token, text(&own), Some(scan(1)), None)), Some((format!("{own}\n"), false)));
        assert!(r.early(page).is_some());
        // Не більше двох одразу, поки ніхто не чекає.
        for i in 1..4 {
            let token = r.ask(Page::main(i)).unwrap().token;
            r.page_read(Page::main(i), token, text(""), Some(scan(i as u8 + 1)), None);
        }
        let calm = (0..4).filter(|i| r.recognize(Page::main(*i), false).is_some()).count();
        assert_eq!(calm, 2);
        assert!(r.recognize(Page::main(3), true).is_some());
        // Невдале розпізнавання лишає власний текст.
        assert_eq!(shown(r.recognized(page, token, Err("збій".into()))), Some((format!("{own}\n"), true)));
    }

    #[test]
    fn copying_waits_for_every_page() {
        let mut r = Reader::default();
        r.collect(vec![(Page::main(5), 1..4, Some(text("готова")))]);
        assert!(r.requests().is_empty());
        assert_eq!(r.collected(), Some(Collected { parts: vec!["ото".into()], broken: false }));
        r.collect(vec![(Page::main(0), 2..usize::MAX, None), (Page::main(1), 0..usize::MAX, Some(text("5"))), (Page::main(2), 0..3, None)]);
        let asked = r.requests();
        assert_eq!(asked.len(), 3);
        let token = asked[0].token;
        r.page_read(Page::main(2), token, text("третя"), None, None);
        r.page_read(Page::main(0), token, text("перша"), None, None);
        assert_eq!((r.progress(), r.collected()), (Some((2, 3)), None));
        r.page_read(Page::main(1), token, text(""), Some(scan(1)), None);
        let [Request { picture: Some(_), .. }] = &r.requests()[..] else { panic!() };
        r.recognized(Page::main(1), token, Ok(reading("друга")));
        let done = r.collected().unwrap();
        assert_eq!(done.parts, ["рша\n", "\nдруга\n", "тре"]);
        assert!(!done.broken && r.progress().is_none());
    }
}
