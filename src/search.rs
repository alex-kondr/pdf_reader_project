//! Пошук тексту в документі. Скани розпізнаються лише тоді, коли в них справді щось шукають,
//! а розпізнане лишається в пам'яті, доки документ відкрито.

use crate::{
    context::{self, Job, Outcome, Passage, likeness},
    look::{self, icons},
    modules::{Module, Modules, Order},
    ocr_lasso::pages::workers,
    pdf_engine::{
        DocId, PageSize, ScanPage,
        page_model::{Page, Pages},
        text_layer::{PageText, PtRect},
    },
    text_store::Reading,
};
use eframe::egui::{
    self, Color32, FontId, Key, Modifiers, RichText, Sense, TextStyle, Ui, pos2,
    text::{LayoutJob, TextFormat, TextWrapping},
    vec2,
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

/// Одна літера є майже всюди: шукати її немає сенсу.
const SHORTEST: usize = 2;
/// Стільки сторінок рушій перевіряє наперед.
const AHEAD: usize = 16;
/// Скільки літер показувати до й після знайденого.
const BEFORE: usize = 28;
const AFTER: usize = 70;
const ROW: f32 = 62.0;
/// Скільки найближчих за змістом уривків показувати.
const BEST: usize = 10;
/// Стільки сторінок чекає на модель водночас: новий запит має відповісти швидко.
const PAGES_COMPARED: usize = 4;

/// Текст, зведений до вигляду, у якому однакове для читача збігається: без регістру, видів лапок,
/// апострофів і переносів. Кирилиця й латиниця, схожі на вигляд, теж однакові: OCR їх плутає.
#[derive(Clone, Debug, Default, PartialEq)]
struct Folded {
    chars: Vec<char>,
    /// Номер символу в тексті сторінки.
    at: Vec<u32>,
}

fn fold(text: &[char]) -> Folded {
    let mut out = Folded::default();
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        let hyphen = matches!(c, '-' | '\u{2}' | '\u{ad}' | '\u{2010}');
        // Перенос слова в кінці рядка: дефіс зникає лише між малими літерами.
        let next = i + 1 + text[i + 1..].iter().take_while(|c| c.is_whitespace()).count();
        let wrapped = matches!(c, '\u{2}' | '\u{ad}') || text[i + 1..next].iter().any(|c| matches!(c, '\r' | '\n'));
        if hyphen && wrapped {
            let letter = |c: Option<&char>| c.is_some_and(|c| c.is_lowercase());
            if !(letter(text[..i].last()) && letter(text.get(next))) {
                out.push('-', i);
            }
            i = next;
            continue;
        }
        if let Some(end) = spaced_word(text, i) {
            (i..end).step_by(2).for_each(|n| out.push_folded(text[n], n));
            i = end;
            continue;
        }
        out.push_folded(c, i);
        i += 1;
    }
    if out.chars.last() == Some(&' ') {
        out.chars.pop();
        out.at.pop();
    }
    out
}

/// Кінець слова, набраного врозбивку: `Н А К А З`.
fn spaced_word(text: &[char], start: usize) -> Option<usize> {
    if start > 0 && !text[start - 1].is_whitespace() {
        return None;
    }
    let mut end = start;
    while text.get(end).is_some_and(|c| c.is_uppercase()) && text.get(end + 1).is_none_or(|c| c.is_whitespace()) {
        end += 1;
        if text.get(end) != Some(&' ') || !text.get(end + 1).is_some_and(|c| c.is_uppercase()) {
            break;
        }
        end += 1;
    }
    // Три окремі літери ще можуть бути ініціалами чи позначками.
    (end >= start + 7).then_some(end)
}

impl Folded {
    fn push(&mut self, c: char, at: usize) {
        self.chars.push(c);
        self.at.push(at as u32);
    }

    fn push_folded(&mut self, c: char, at: usize) {
        if c.is_whitespace() {
            if self.chars.last().is_some_and(|c| *c != ' ') {
                self.push(' ', at);
            }
            return;
        }
        for c in c.to_lowercase() {
            // Літера й окремий знак над нею: `и` + U+0306.
            match (self.chars.last_mut(), c) {
                (Some(last @ 'и'), '\u{306}') => *last = 'й',
                (Some(last @ 'і'), '\u{308}') => *last = 'ї',
                _ => self.push(same_look(c), at),
            }
        }
    }

    /// Місця `needle` у вихідному тексті.
    fn find<'a>(&'a self, needle: &'a [char]) -> impl Iterator<Item = Range<usize>> + 'a {
        let mut from = 0;
        std::iter::from_fn(move || {
            let left = self.chars.get(from..).filter(|_| !needle.is_empty())?;
            let start = from + left.windows(needle.len()).position(|w| w == needle)?;
            from = start + needle.len();
            Some(self.at[start] as usize..self.at[from - 1] as usize + 1)
        })
    }
}

fn same_look(c: char) -> char {
    match c {
        'a' => 'а',
        'b' => 'в',
        'c' => 'с',
        'e' => 'е',
        'h' => 'н',
        'i' => 'і',
        'k' => 'к',
        'm' => 'м',
        'o' => 'о',
        'p' => 'р',
        't' => 'т',
        'x' => 'х',
        'y' => 'у',
        'ï' => 'ї',
        '’' | '‘' | 'ʼ' | '`' | '´' | '′' => '\'',
        '«' | '»' | '“' | '”' | '„' | '‟' => '"',
        '–' | '—' | '‑' | '−' | '‒' | '\u{2010}' => '-',
        c => c,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scan {
    /// Тексту сторінки досить, розпізнавати нічого.
    No,
    Waiting,
    Reading,
    Done,
    Failed,
}

#[derive(Clone)]
struct Known {
    text: Arc<PageText>,
    folded: Folded,
    scan: Scan,
    /// Що саме розпізнавати; для сторінок зі своїм текстом порожньо.
    picture: Option<ScanPage>,
    /// Розмір, з яким показано розпізнану сторінку.
    size: PageSize,
    /// Стільки чвертей оберту бракує, щоб сторінка стала рівно; `sure` - це відомо точно.
    turn: u8,
    sure: bool,
    meaning: Meaning,
}

/// Уривки сторінки для пошуку за змістом.
#[derive(Clone, Default)]
enum Meaning {
    #[default]
    Unknown,
    Asked,
    /// Уривок і основи його слів.
    Ready(Vec<(Passage, HashSet<String>)>),
}

impl Known {
    fn new(text: Arc<PageText>, picture: Option<ScanPage>) -> Self {
        let scan = if picture.is_some() { Scan::Waiting } else { Scan::No };
        Self { folded: fold(text.chars()), text, scan, picture, size: [0.0; 2], turn: 0, sure: true, meaning: Meaning::Unknown }
    }

    fn read(&mut self, reading: &Reading) {
        let [w, h] = reading.size;
        self.size = if reading.turn % 2 == 1 { [h, w] } else { [w, h] };
        (self.turn, self.sure, self.scan) = (reading.turn, reading.sure, Scan::Done);
        self.text = Arc::new(self.text.over(&reading.text()));
        self.folded = fold(self.text.chars());
        self.meaning = Meaning::Unknown;
    }

    /// Та сама розпізнана сторінка після повороту. `None` - її треба прочитати знову.
    fn turned(&self, turns: u8) -> Option<Self> {
        let turn = (4 + self.turn - turns) % 4;
        // Текст, прочитаний невпевнено, годиться, лише якщо здогад про поворот підтвердили.
        if self.scan != Scan::Done || !self.sure && turn != 0 {
            return None;
        }
        let text = Arc::new(PageText::clone(&self.text).turned(self.size, turns));
        let [w, h] = self.size;
        let picture = self.picture.map(|p| ScanPage { turn: (p.turn + turns) % 4, ..p });
        let size = if turns % 2 == 1 { [h, w] } else { [w, h] };
        Some(Self { folded: fold(text.chars()), text, scan: Scan::Done, picture, size, turn, sure: true, meaning: self.meaning.clone() })
    }
}

/// Доки розпізнавати скани. Перший збіг часто і є тим, що шукали, тому далі йдемо лише на прохання.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reach {
    /// До нового збігу понад цю кількість.
    Next(usize),
    All,
    Stopped,
}

impl Default for Reach {
    fn default() -> Self {
        Self::Next(0)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Hit {
    /// Місце сторінки в документі.
    page: usize,
    range: Range<usize>,
}

/// Чого пошуку бракує від рушія.
#[derive(Debug, PartialEq)]
pub struct Request {
    pub page: Page,
    pub token: u64,
    /// Сторінку треба розпізнати, а не лише прочитати її текст.
    pub picture: Option<ScanPage>,
}

pub enum Answer {
    Close,
    /// Показати місце на сторінці.
    Show { page: usize, rect: PtRect },
    GoTo(usize),
    /// Повернути сторінки на вказані чверті оберту.
    Turn(Vec<(usize, u8)>),
    Install(Order),
}

/// Пошук одного документа.
#[derive(Default)]
pub struct Search {
    pub open: bool,
    focus: bool,
    query: String,
    needle: Vec<char>,
    known: HashMap<Page, Known>,
    /// Сторінки, текст яких рушій зараз читає.
    asked: HashSet<Page>,
    /// Після збереження номери сторінок інші, тому відповіді на старі запити не потрібні.
    token: u64,
    hits: Vec<Hit>,
    /// Сторінки, для яких складено `hits`; `None` - скласти знову.
    listed: Option<Pages>,
    current: Option<Hit>,
    /// Показати поточний результат на сторінці.
    reveal: bool,
    /// З якої сторінки шукати.
    anchor: usize,
    reach: Reach,
    /// Перейти до нового збігу, щойно він з'явиться; `before` - сторінки, де збіги вже були.
    jump: bool,
    before: HashSet<usize>,
    /// Скільки сторінок ще не перевірено.
    rest: usize,
    /// Шукати за змістом, а не за точними словами.
    by_meaning: bool,
    /// Модуль для цього встановлено.
    able: bool,
    /// Запит, уже надісланий моделі, і останній отриманий вектор разом із його запитом.
    question: String,
    vector: Option<(String, context::Vector)>,
    trouble: Option<String>,
    /// Користувач уже вибрав результат сам, тому кращий, знайдений згодом, екран не перемикає.
    chosen: bool,
    /// Про поворот цих сторінок користувач відповів «Ні».
    declined: HashSet<Page>,
    /// Наскільки прокручено список знайденого.
    scrolled: f32,
}

impl Search {
    /// Відкриває панель; пошук піде від сторінки `at`.
    pub fn show_up(&mut self, at: usize) {
        (self.open, self.focus) = (true, true);
        if self.current.is_none() {
            self.anchor = at;
        }
    }

    fn active(&self) -> bool {
        self.open && !self.needle.is_empty()
    }

    fn set_query(&mut self, at: usize) {
        let needle = fold(&self.query.trim().chars().collect::<Vec<_>>()).chars;
        let needle = if needle.len() < SHORTEST { Vec::new() } else { needle };
        if needle != self.needle {
            // Уточнений запит шукаємо з місця, де вже стоїмо.
            self.anchor = self.current.as_ref().map_or(at, |h| h.page);
            (self.needle, self.listed, self.current) = (needle, None, None);
            (self.reach, self.jump, self.chosen) = (Reach::default(), false, false);
        }
    }

    /// `known` - текст скану, розпізнаний колись раніше.
    pub fn page_read(&mut self, page: Page, token: u64, text: Arc<PageText>, scan: Option<ScanPage>, known: Option<Reading>) {
        if token == self.token && self.asked.remove(&page) {
            let mut new = Known::new(text, scan);
            if let Some(reading) = known {
                new.read(&reading);
            }
            self.known.insert(page, new);
            self.listed = None;
        }
    }

    pub fn recognized(&mut self, page: Page, token: u64, result: Result<Reading, String>) {
        let Some(known) = self.known.get_mut(&page).filter(|k| token == self.token && k.scan == Scan::Reading) else {
            return;
        };
        known.scan = Scan::Failed;
        if let Ok(reading) = result {
            known.read(&reading);
            self.listed = None;
        }
    }

    /// Документ збережено: сторінки `old` тепер звуться за порядком. `changed` - першу сторінку змінено.
    pub fn renumber(&mut self, old: &Pages, changed: bool) {
        self.token += 1;
        self.asked.clear();
        let mut known: HashMap<Page, Known> = old
            .iter()
            .enumerate()
            .skip(usize::from(changed))
            .filter_map(|(i, page)| Some((Page::main(i), self.known.remove(page)?)))
            .collect();
        for page in known.values_mut() {
            if page.scan == Scan::Reading {
                page.scan = Scan::Waiting;
            }
            if matches!(page.meaning, Meaning::Asked) {
                page.meaning = Meaning::Unknown;
            }
        }
        (self.known, self.listed) = (known, None);
    }

    /// Нові запити до рушія. Спершу текст усіх сторінок, бо це швидко, потім розпізнавання сканів.
    pub fn requests(&mut self, pages: &Pages) -> Vec<Request> {
        let mut out = Vec::new();
        if !self.active() || self.reach == Reach::Stopped {
            return out;
        }
        let from = self.anchor.min(pages.len());
        let order = || pages[from..].iter().chain(&pages[..from]).copied();
        for page in order() {
            if self.asked.len() >= AHEAD {
                return out;
            }
            if !self.known.contains_key(&page) && self.asked.insert(page) {
                out.push(Request { page, token: self.token, picture: None });
            }
        }
        if !self.asked.is_empty() || !self.running() {
            return out;
        }
        let mut reading = self.known.values().filter(|k| k.scan == Scan::Reading).count();
        for page in order() {
            if reading >= workers() + 2 {
                break;
            }
            if let Some(known) = self.known.get_mut(&page).filter(|k| k.scan == Scan::Waiting) {
                known.scan = Scan::Reading;
                reading += 1;
                out.push(Request { page, token: self.token, picture: known.picture });
            }
        }
        out
    }

    /// Чи треба розпізнавати далі.
    fn running(&self) -> bool {
        match self.reach {
            // Найближче за змістом видно лише тоді, коли порівняно все.
            Reach::Next(_) if self.by_meaning => true,
            Reach::Next(count) => self.hits.len() <= count,
            Reach::All => true,
            Reach::Stopped => false,
        }
    }

    /// Чого бракує від мовної моделі: вектор запиту й уривки прочитаних сторінок.
    pub fn questions(&mut self, doc: &DocId, pages: &Pages) -> Vec<Job> {
        let mut jobs = Vec::new();
        if !self.active() || !self.by_meaning || !self.able || self.trouble.is_some() {
            return jobs;
        }
        let query = self.query.trim();
        if self.question != query {
            self.question = query.to_owned();
            jobs.push(Job::Query { doc: doc.clone(), text: query.to_owned() });
        }
        if self.reach == Reach::Stopped {
            return jobs;
        }
        let mut asked = self.known.values().filter(|k| matches!(k.meaning, Meaning::Asked)).count();
        let from = self.anchor.min(pages.len());
        for page in pages[from..].iter().chain(&pages[..from]) {
            if asked >= PAGES_COMPARED {
                break;
            }
            let read = |k: &&mut Known| !matches!(k.scan, Scan::Waiting | Scan::Reading) && matches!(k.meaning, Meaning::Unknown);
            if let Some(known) = self.known.get_mut(page).filter(read) {
                let text = known.text.chars();
                let passages: Vec<_> = passages(text).into_iter().map(|r| (r.clone(), joined(&text[r]))).collect();
                if passages.is_empty() {
                    known.meaning = Meaning::Ready(Vec::new());
                    self.listed = None;
                    continue;
                }
                known.meaning = Meaning::Asked;
                asked += 1;
                jobs.push(Job::Page { doc: doc.clone(), page: *page, token: self.token, passages });
            }
        }
        jobs
    }

    pub fn compared(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Query { text, vector, .. } => self.vector = Some((text, vector)),
            Outcome::Page { page, token, passages, .. } => {
                let Some(known) = self.known.get_mut(&page).filter(|k| token == self.token && matches!(k.meaning, Meaning::Asked)) else {
                    return;
                };
                let text = known.text.chars();
                known.meaning = Meaning::Ready(passages.into_iter().map(|p| (p.clone(), stems(&text[p.range]))).collect());
            }
            Outcome::Failed { error, .. } => {
                self.trouble = Some(error);
                self.question.clear();
                for known in self.known.values_mut().filter(|k| matches!(k.meaning, Meaning::Asked)) {
                    known.meaning = Meaning::Unknown;
                }
            }
        }
        self.listed = None;
    }

    /// Уривки, найближчі до запиту за змістом, від найкращого.
    fn closest(&self, pages: &Pages) -> Vec<Hit> {
        let Some((_, vector)) = &self.vector else { return Vec::new() };
        let words = stems(&self.query.chars().collect::<Vec<_>>());
        let mut found = Vec::new();
        for (page, known) in pages.iter().enumerate().filter_map(|(i, p)| Some((i, self.known.get(p)?))) {
            let Meaning::Ready(passages) = &known.meaning else { continue };
            for (passage, own) in passages {
                // Спільні слова лише трохи підсилюють схожість змісту.
                let common = words.intersection(own).count() as f32 / words.len().max(1) as f32;
                let score = likeness(vector, &passage.vector) + 0.2 * common;
                found.push((score, Hit { page, range: passage.range.clone() }));
            }
        }
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        let floor = found.first().map_or(0.0, |best| (best.0 - 0.2).max(0.25));
        // Та сама фраза на різних сторінках (колонтитул, бланк) не має витісняти решту.
        let mut seen = HashSet::new();
        let new = |hit: &Hit| {
            let known = pages.get(hit.page).and_then(|p| self.known.get(p));
            known.is_some_and(|k| seen.insert(joined(&k.text.chars()[hit.range.clone()])))
        };
        found.into_iter().take_while(|f| f.0 >= floor).map(|f| f.1).filter(new).take(BEST).collect()
    }

    fn update_by_meaning(&mut self, pages: &Pages) {
        // Доки вектора нового запиту немає, попередній список не блимає.
        if self.needle.is_empty() || self.vector.as_ref().is_some_and(|(text, _)| text == self.query.trim()) {
            self.listed = Some(pages.clone());
            self.hits = if self.needle.is_empty() { Vec::new() } else { self.closest(pages) };
        }
        let lost = self.current.as_ref().is_none_or(|c| !self.hits.contains(c));
        // Кращий уривок показуємо, коли порівняно все: інакше сторінки стрибали б під час пошуку.
        if lost || !self.chosen && self.rest == 0 && self.current.as_ref() != self.hits.first() {
            self.current = self.hits.first().cloned();
            self.reveal = self.current.is_some();
        }
    }

    /// Шукає далі до наступного збігу й переходить до нього.
    fn look_further(&mut self) {
        if self.reach != Reach::All {
            self.reach = Reach::Next(self.hits.len());
        }
        (self.jump, self.before) = (true, self.hits.iter().map(|h| h.page).collect());
    }

    /// Повернуті сторінки вдруге не розпізнаємо: досить повернути їхній текст. Пересунутий штамп тексту не змінює.
    fn follow_turns(&mut self, pages: &Pages) {
        for page in pages.iter() {
            if !self.known.contains_key(page) {
                let still = page.is_shifted().then(|| self.known.get(&page.still())).flatten();
                let still = still.filter(|k| matches!(k.scan, Scan::Done | Scan::No)).cloned();
                let turned = |p: Page| (1..4).find_map(|t| self.known.get(&Page { turn: (p.turn + t) % 4, ..p })?.turned(4 - t));
                let old = still.or_else(|| turned(*page)).or_else(|| turned(page.still()));
                if let Some(known) = old {
                    self.asked.remove(page);
                    self.known.insert(*page, known);
                }
            }
        }
    }

    /// Складає список знайденого, якщо щось змінилося.
    fn update(&mut self, pages: &Pages) {
        if self.listed.as_ref() == Some(pages) {
            return;
        }
        let same = self.listed.is_none();
        self.follow_turns(pages);
        if self.by_meaning {
            return self.update_by_meaning(pages);
        }
        self.listed = Some(pages.clone());
        self.hits.clear();
        if self.needle.is_empty() {
            return;
        }
        for (page, known) in pages.iter().enumerate().filter_map(|(i, p)| Some((i, self.known.get(p)?))) {
            self.hits.extend(known.folded.find(&self.needle).map(|range| Hit { page, range }));
        }
        // Сторінки могли переставити, а розпізнаний текст - додатися до наявного.
        if let Some(h) = &self.current
            && (!same || !self.hits.contains(h))
        {
            self.current = self.hits.iter().find(|new| new.page >= h.page).cloned();
        }
        if self.jump {
            self.jump_to_new();
        }
        if self.current.is_none() && !self.hits.is_empty() {
            let next = self.hits.partition_point(|h| h.page < self.anchor);
            self.current = self.hits.get(next).or(self.hits.first()).cloned();
            self.reveal = true;
        }
    }

    /// Новий збіг, найближчий за порядком пошуку.
    fn jump_to_new(&mut self) {
        let order = |h: &&Hit| (h.page < self.anchor, h.page);
        let new = self.hits.iter().filter(|h| !self.before.contains(&h.page)).min_by_key(order).cloned();
        if new.is_some() {
            (self.current, self.reveal, self.jump) = (new, true, false);
        }
    }

    fn position(&self) -> Option<usize> {
        let current = self.current.as_ref()?;
        self.hits.iter().position(|h| h == current)
    }

    pub fn step(&mut self, back: bool) {
        let count = self.hits.len();
        self.chosen = true;
        if !back && !self.by_meaning && self.rest > 0 && !self.needle.is_empty() && self.position().is_none_or(|i| i + 1 == count) {
            self.look_further();
        } else if count > 0 {
            let at = self.position().map_or(0, |i| if back { i + count - 1 } else { i + 1 } % count);
            (self.current, self.reveal) = (Some(self.hits[at].clone()), true);
        }
    }

    fn rects(&self, pages: &Pages, hit: &Hit) -> Vec<PtRect> {
        let known = pages.get(hit.page).and_then(|p| self.known.get(p));
        known.map(|k| k.text.rects(hit.range.clone())).unwrap_or_default()
    }

    /// Підсвічені місця на сторінках `shown`; `true` - поточний результат.
    pub fn marks(&self, pages: &Pages, shown: Range<usize>) -> Vec<(usize, PtRect, bool)> {
        if !self.active() || self.listed.as_ref() != Some(pages) {
            return Vec::new();
        }
        let visible = self.hits.iter().filter(|h| shown.contains(&h.page));
        visible
            .flat_map(|h| {
                let current = self.current.as_ref() == Some(h);
                self.rects(pages, h).into_iter().map(move |r| (h.page, r, current))
            })
            .collect()
    }

    /// Скільки сканів уже розпізнано й скільки їх усього.
    fn progress(&self, pages: &Pages) -> (usize, usize) {
        let scans = pages.iter().filter_map(|p| self.known.get(p)).filter(|k| k.scan != Scan::No);
        scans.fold((0, 0), |(done, all), k| (done + usize::from(matches!(k.scan, Scan::Done | Scan::Failed)), all + 1))
    }

    /// `at` - сторінка, яку зараз читають.
    pub fn show(&mut self, ui: &mut Ui, pages: &Pages, at: usize, modules: &mut Modules) -> Vec<Answer> {
        let c = look::colors(ui);
        let mut answers = Vec::new();
        if look::panel_title(ui, tr!("Пошук", "Search"), tr!("Закрити (Esc)", "Close (Esc)")) {
            answers.push(Answer::Close);
        }
        ui.add_space(6.0);
        let id = ui.make_persistent_id("search-text");
        // Enter забираємо раніше за поле: інакше воно втрачає фокус.
        let mut step = None;
        if ui.memory(|m| m.has_focus(id)) {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                    step = Some(true);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    step = Some(false);
                }
            });
        }
        let field = egui::TextEdit::singleline(&mut self.query).id(id).hint_text(tr!("Слово або фраза", "Word or phrase"));
        let field = ui.add(field.desired_width(f32::INFINITY).margin(egui::Margin::symmetric(9, 6)));
        if std::mem::take(&mut self.focus) {
            field.request_focus();
            select_all(ui, id, self.query.chars().count());
        }
        let hint = tr!("Шукати за змістом: знайдеться й те, що в документі сказано іншими словами", "Search by meaning: also finds what the document says in other words");
        if ui.checkbox(&mut self.by_meaning, tr!("По контексту", "By meaning")).on_hover_text(hint).changed() {
            (self.listed, self.current, self.reach, self.chosen) = (None, None, Reach::default(), false);
            (self.jump, self.trouble, self.anchor) = (false, None, at);
            self.hits.clear();
        }
        self.able = modules.has(Module::Context);
        self.set_query(at);
        if self.by_meaning && !self.able {
            ui.add_space(6.0);
            answers.extend(modules.show(ui, Module::Context).map(Answer::Install));
            self.hits.clear();
            return answers;
        }
        self.update(pages);

        let (done, scans) = self.progress(pages);
        let checked = pages.iter().filter(|p| self.known.contains_key(p)).count();
        let before = std::mem::replace(&mut self.rest, pages.len() - checked + scans - done);
        let mut compared = pages.len();
        if self.by_meaning {
            let ready = |p: &&Page| self.known.get(p).is_some_and(|k| matches!(k.meaning, Meaning::Ready(_)));
            compared = pages.iter().filter(ready).count();
            self.rest = pages.len() - compared;
            if self.rest == 0 && before > 0 {
                self.listed = None;
                self.update(pages);
            }
        }
        let finished = self.rest == 0;
        self.jump &= !finished;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let count = self.hits.len();
            let text = match self.position() {
                Some(i) => trf!("{} з {count}", "{} of {count}", i + 1),
                None if self.needle.is_empty() => String::new(),
                None if finished => tr!("Нічого не знайдено", "Nothing found").into(),
                None if self.reach == Reach::Stopped => tr!("Поки нічого", "Nothing yet").into(),
                None => tr!("Шукаю...", "Searching...").into(),
            };
            ui.label(RichText::new(text).color(if count > 0 { c.text } else { c.weak }));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_enabled_ui(count > 0, |ui| {
                    if look::tool(ui, icons::RIGHT, None, tr!("Наступний (Enter або F3)", "Next (Enter or F3)")).clicked() {
                        step = Some(false);
                    }
                    if look::tool(ui, icons::LEFT, None, tr!("Попередній (Shift+Enter або Shift+F3)", "Previous (Shift+Enter or Shift+F3)")).clicked() {
                        step = Some(true);
                    }
                });
            });
        });
        if let Some(back) = step {
            self.step(back);
        }

        if self.needle.is_empty() {
            let hint = if self.by_meaning {
                tr!("Опишіть, що шукаєте, своїми словами. Наприклад: «коли платити за оренду».", "Describe what you are looking for in your own words. For example: “when to pay the rent”.")
            } else {
                tr!("Текст сканів розпізнається на цьому комп'ютері, щойно ви почнете шукати.", "The text of scans is recognized on this computer as soon as you start searching.")
            };
            ui.label(RichText::new(hint).color(c.weak));
        } else if let Some(trouble) = &self.trouble {
            ui.colored_label(c.warn.text, trouble);
            if ui.button(tr!("Спробувати ще раз", "Try again")).clicked() {
                self.trouble = None;
            }
        } else if self.by_meaning && !finished && self.reach == Reach::Stopped {
            ui.label(RichText::new(trf!("Ще не порівняно сторінок: {}", "Pages not compared yet: {}", self.rest)).color(c.weak));
            if ui.button(tr!("Продовжити", "Continue")).clicked() {
                self.reach = Reach::All;
            }
        } else if !finished && !self.running() {
            ui.label(RichText::new(trf!("Ще не перевірено сканів: {}", "Scans not checked yet: {}", self.rest)).color(c.weak));
            ui.horizontal(|ui| {
                if ui.button(tr!("Шукати далі", "Search on")).on_hover_text(tr!("До наступного збігу. Те саме робить Enter на останньому", "To the next match. Enter on the last one does the same")).clicked() {
                    self.look_further();
                }
                if ui.button(tr!("Знайти все", "Find all")).on_hover_text(tr!("Розпізнати решту сканів і показати всі збіги", "Recognize the remaining scans and show all matches")).clicked() {
                    self.reach = Reach::All;
                }
            });
        } else if !finished {
            let (text, share) = if checked < pages.len() {
                (trf!("Перевірено сторінок: {checked} з {}", "Pages checked: {checked} of {}", pages.len()), checked as f32 / pages.len() as f32)
            } else if done < scans {
                (trf!("Розпізнано сканів: {done} з {scans}", "Scans recognized: {done} of {scans}"), done as f32 / scans as f32)
            } else {
                (trf!("Порівняно сторінок: {compared} з {}", "Pages compared: {compared} of {}", pages.len()), compared as f32 / pages.len() as f32)
            };
            ui.add(egui::ProgressBar::new(share).desired_height(6.0).fill(c.accent));
            ui.horizontal(|ui| {
                ui.label(RichText::new(text).color(c.weak));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(tr!("Зупинити", "Stop")).clicked() {
                        (self.reach, self.jump) = (Reach::Stopped, false);
                    }
                });
            });
        }
        let failed = pages.iter().filter_map(|p| self.known.get(p)).filter(|k| k.scan == Scan::Failed).count();
        if failed > 0 && !self.needle.is_empty() {
            ui.colored_label(c.warn.text, trf!("Не вдалося розпізнати сторінок: {failed}", "Pages that could not be recognized: {failed}"));
        }
        answers.extend(self.lying(ui, pages));
        ui.add_space(6.0);
        self.list(ui, pages);

        if std::mem::take(&mut self.reveal)
            && let Some(hit) = &self.current
            && let Some(rect) = self.rects(pages, hit).first()
        {
            answers.push(Answer::Show { page: hit.page, rect: *rect });
        }
        answers
    }

    /// Сторінки, що лежать на боці чи догори дриґом: певні можна повернути разом, про сумнівні питаємо.
    fn lying(&mut self, ui: &mut Ui, pages: &Pages) -> Option<Answer> {
        let c = look::colors(ui);
        let lying = pages.iter().enumerate().filter_map(|(i, p)| Some((i, *p, self.known.get(p).filter(|k| k.turn != 0)?)));
        let lying = lying.filter(|(_, p, _)| !self.declined.contains(p));
        let (sure, doubtful): (Vec<_>, Vec<_>) = lying.map(|(i, p, k)| (i, p, k.turn, k.sure)).partition(|p| p.3);
        let mut answer = None;
        if !sure.is_empty() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let text = if let [(i, ..)] = sure[..] { trf!("Сторінка {} лежить нерівно", "Page {} is not upright", i + 1) } else { trf!("Сторінок лежить нерівно: {}", "Pages that are not upright: {}", sure.len()) };
                ui.label(RichText::new(text).color(c.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let hint = tr!("Текст на них уже знайдено й так. Файл зміниться лише після збереження, Ctrl+Z поверне все назад", "Their text has been found anyway. The file changes only when you save it, and Ctrl+Z undoes everything");
                    if ui.small_button(tr!("Повернути", "Rotate")).on_hover_text(hint).clicked() {
                        answer = Some(Answer::Turn(sure.iter().map(|p| (p.0, p.2)).collect()));
                    }
                });
            });
        }
        if let Some((i, page, turn, _)) = doubtful.first() {
            ui.add_space(4.0);
            let how = if *turn == 2 { tr!("догори дриґом", "upside down") } else { tr!("на боці", "sideways") };
            ui.label(RichText::new(trf!("Здається, сторінка {} лежить {how}. Повернути?", "Page {} seems to be {how}. Rotate it?", i + 1)).color(c.text));
            ui.horizontal(|ui| {
                if ui.small_button(tr!("Повернути", "Rotate")).clicked() {
                    answer = Some(Answer::Turn(vec![(*i, *turn)]));
                }
                if ui.small_button(tr!("Ні", "No")).clicked() {
                    self.declined.insert(*page);
                }
                if ui.small_button(tr!("Показати", "Show")).clicked() {
                    answer = Some(Answer::GoTo(*i));
                }
            });
        }
        answer
    }

    fn list(&mut self, ui: &mut Ui, pages: &Pages) {
        let c = look::colors(ui);
        let mut chosen = None;
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        // Поточний результат має бути видно й у списку.
        if let Some(i) = self.position().filter(|_| self.reveal) {
            let top = i as f32 * ROW;
            let height = ui.available_height();
            if top < self.scrolled || top + ROW > self.scrolled + height {
                area = area.vertical_scroll_offset((top - height / 3.0).max(0.0));
            }
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let shown = area.id_salt("hits").show_rows(ui, ROW, self.hits.len(), |ui, rows| {
            for i in rows {
                let hit = &self.hits[i];
                let Some(known) = pages.get(hit.page).and_then(|p| self.known.get(p)) else { continue };
                let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                let selected = self.current.as_ref() == Some(hit);
                let page = trf!("Сторінка {}", "Page {}", hit.page + 1);
                response.widget_info(|| egui::WidgetInfo::selected(egui::Role::ListItem, true, selected, &page));
                let inner = rect.shrink2(vec2(0.0, 2.0));
                if selected || response.hovered() {
                    ui.painter().rect_filled(inner, 8, if selected { c.accent_soft } else { c.hover });
                }
                let color = if selected { c.accent_text } else { c.weak };
                let at = inner.min + vec2(10.0, 5.0);
                ui.painter().text(at, egui::Align2::LEFT_TOP, page, FontId::proportional(12.0), color);
                let width = inner.width() - 20.0;
                let job = if self.by_meaning { passage(ui, &known.text.chars()[hit.range.clone()], width) } else { snippet(ui, known.text.chars(), &hit.range, width) };
                let galley = ui.painter().layout_job(job);
                ui.painter().galley(pos2(at.x, at.y + 16.0), galley, c.text);
                if response.clicked() {
                    chosen = Some(hit.clone());
                }
            }
        });
        self.scrolled = shown.state.clamped_offset().y;
        if chosen.is_some() {
            (self.current, self.reveal, self.chosen) = (chosen, true, true);
        }
    }
}

/// Ділить текст на уривки з одного чи кількох речень: такі модель порівнює найкраще.
fn passages(text: &[char]) -> Vec<Range<usize>> {
    /// Коротші речення об'єднуються, довші уривки діляться між словами.
    const ENOUGH: usize = 60;
    const MOST: usize = 320;
    let (mut out, mut start) = (Vec::new(), 0);
    let mut close = |range: Range<usize>| {
        let from = range.start + text[range.clone()].iter().take_while(|c| c.is_whitespace()).count();
        let to = range.end - text[from..range.end].iter().rev().take_while(|c| c.is_whitespace()).count();
        if text[from..to.max(from)].iter().filter(|c| c.is_alphabetic()).count() >= 8 {
            out.push(from..to);
        }
    };
    for i in 0..text.len() {
        let (length, gap) = (i + 1 - start, text.get(i + 1).is_none_or(|c| c.is_whitespace()));
        let next = text[i + 1..].iter().find(|c| !c.is_whitespace());
        let sentence = matches!(text[i], '.' | '!' | '?' | ';') && gap && next.is_none_or(|c| !c.is_lowercase());
        // Порожній рядок відділяє заголовок або абзац.
        let paragraph = text[i] == '\n' && text[..i].iter().rev().find(|c| **c != '\r') == Some(&'\n');
        if sentence && length >= ENOUGH || paragraph && length > 1 || length >= MOST && gap {
            close(start..i + 1);
            start = i + 1;
        }
    }
    close(start..text.len());
    out
}

/// Текст уривка одним рядком, без переносів слів.
fn joined(text: &[char]) -> String {
    let mut out = String::new();
    for (i, c) in text.iter().enumerate() {
        let wrapped = matches!(c, '-' | '\u{2}' | '\u{ad}') && matches!(text.get(i + 1), Some('\r' | '\n'));
        if wrapped || matches!(c, '\u{2}' | '\u{ad}') {
            out.push('\u{2}');
        } else if !c.is_whitespace() {
            out.push(*c);
        } else if !out.ends_with([' ', '\u{2}']) {
            out.push(' ');
        }
    }
    out.replace('\u{2}', "").trim().to_owned()
}

/// Перші літери слів: у різних відмінках вони ті самі.
fn stems(text: &[char]) -> HashSet<String> {
    let folded: String = fold(text).chars.into_iter().collect();
    let words = folded.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| w.chars().count() > 2);
    words.map(|w| w.chars().take(5).collect()).collect()
}

fn select_all(ui: &Ui, id: egui::Id, len: usize) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(len))));
    state.store(ui.ctx(), id);
}

/// Знайдене разом із сусідніми словами, щоб два рядки списку пояснювали, про що мова.
fn around(text: &[char], range: &Range<usize>) -> [String; 3] {
    let line = |chars: &[char]| {
        let text: String = chars.iter().filter(|c| !matches!(c, '\u{2}' | '\u{ad}')).collect();
        let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if chars.first().is_some_and(|c| c.is_whitespace()) {
            line.insert(0, ' ');
        }
        if chars.last().is_some_and(|c| c.is_whitespace()) && line.len() > 1 {
            line.push(' ');
        }
        line
    };
    let mut from = range.start.saturating_sub(BEFORE);
    if from > 0 {
        // Починаємо з цілого слова.
        from += text[from..range.start].iter().position(|c| c.is_whitespace()).map_or(0, |i| i + 1);
    }
    let before = line(&text[from..range.start]);
    let before = if from > 0 { format!("...{before}") } else { before };
    [before, line(&text[range.clone()]), line(&text[range.end..text.len().min(range.end + AFTER)])]
}

fn passage(ui: &Ui, text: &[char], width: f32) -> LayoutJob {
    let mut job = LayoutJob::simple(joined(text), FontId::proportional(13.0), look::colors(ui).text, width);
    job.wrap.max_rows = 2;
    job
}

fn snippet(ui: &Ui, text: &[char], range: &Range<usize>, width: f32) -> LayoutJob {
    let c = look::colors(ui);
    let bold = FontId::new(13.0, TextStyle::Heading.resolve(ui.style()).family);
    let format = |font_id, color, background| TextFormat { font_id, color, background, ..Default::default() };
    let plain = format(FontId::proportional(13.0), c.text, Color32::TRANSPARENT);
    let [before, found, after] = around(text, range);
    let mut job = LayoutJob::default();
    job.append(&before, 0.0, plain.clone());
    job.append(&found, 0.0, format(bold, c.warn.text, c.warn.back));
    job.append(&after, 0.0, plain);
    job.wrap = TextWrapping { max_width: width, max_rows: 2, ..Default::default() };
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::page_model::main_pages;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    fn found(text: &str, query: &str) -> Vec<String> {
        let text = chars(text);
        let needle = fold(&chars(query)).chars;
        fold(&text).find(&needle).map(|r| text[r].iter().collect()).collect()
    }

    #[test]
    fn same_text_is_found_however_it_is_typed() {
        for (text, query, expected) in [
            ("Наказ про відпустку", "НАКАЗ", "Наказ"),
            ("щорічна\r\nвідпустка", "щорічна відпустка", "щорічна\r\nвідпустка"),
            ("перевірка під\u{2}\r\nпису", "підпису", "під\u{2}\r\nпису"),
            ("перевірка під-\nпису", "підпису", "під-\nпису"),
            ("№ 157/26-\nВх", "157/26-вх", "157/26-\nВх"),
            ("об’єкт ʼ", "об'єкт", "об’єкт"),
            ("ТОВ «Світ»", "\"світ\"", "«Світ»"),
            ("з 1 – 5 січня", "1 - 5", "1 – 5"),
            // Латинські `i`, `o`, `H` замість кирилиці.
            ("пiдпиc Hаказ", "підпис наказ", "пiдпиc Hаказ"),
            ("пі\u{308}д краи\u{306}", "край", "краи\u{306}"),
            ("Н А К А З № 5", "наказ № 5", "Н А К А З № 5"),
        ] {
            let result = found(text, query);
            let end = expected.trim_end_matches('\u{306}');
            assert!(result.len() == 1 && result[0].trim_end_matches('\u{306}') == end, "{query}: {result:?}");
        }
        assert_eq!(found("ааа аа", "аа").len(), 2);
        assert!(found("наказ", "накази").is_empty() && found("будь-який", "будьякий").is_empty());
        assert_eq!(found("Т. Г. Шевченко", "т. г."), ["Т. Г."]);
        assert!(found("текст", "").is_empty());
    }

    fn page(text: &str) -> Arc<PageText> {
        let words = |line: &str| line.split(' ').enumerate().map(|(i, w)| (w.to_owned(), [i as f32 * 50.0, 0.0, i as f32 * 50.0 + 40.0, 10.0])).collect();
        Arc::new(PageText::from_words(&text.lines().map(words).collect::<Vec<_>>()))
    }

    const SCAN: Option<ScanPage> = Some(ScanPage { key: [0; 32], turn: 0 });

    fn reading(text: &str, turn: u8, sure: bool) -> Reading {
        let word = |(i, w): (usize, &str)| (w.to_owned(), [i as f32 * 50.0, 0.0, i as f32 * 50.0 + 40.0, 10.0]);
        Reading { lines: text.lines().map(|l| l.split(' ').enumerate().map(word).collect()).collect(), size: [600.0, 800.0], turn, sure }
    }

    fn started(query: &str, at: usize) -> Search {
        let mut s = Search { query: query.into(), ..Default::default() };
        s.show_up(at);
        s.set_query(at);
        s
    }

    #[test]
    fn scans_are_read_only_when_needed_and_once() {
        let pages = main_pages(4);
        // Без запиту нічого не робимо.
        assert!(started("", 0).requests(&pages).is_empty() && started("а", 0).requests(&pages).is_empty());

        let mut s = started("наказ", 2);
        let asked = s.requests(&pages);
        assert_eq!(asked.iter().map(|r| (r.page.index, r.picture)).collect::<Vec<_>>(), [2, 3, 0, 1].map(|i| (i, None)));
        assert!(s.requests(&pages).is_empty());
        for (i, text, scan) in [(0, "вступ", None), (1, "", SCAN), (3, "інше", None)] {
            s.page_read(pages[i], 0, page(text), scan, None);
        }
        // Розпізнаємо лише тоді, коли відомо, скільки сканів є.
        assert!(s.requests(&pages).is_empty());
        s.page_read(pages[2], 0, page(""), SCAN, None);
        let scans: Vec<_> = s.requests(&pages).into_iter().map(|r| (r.page.index, r.picture)).collect();
        assert_eq!(scans, [(2, SCAN), (1, SCAN)]);
        assert_eq!(s.progress(&pages), (0, 2));

        s.update(&pages);
        assert!(s.hits.is_empty());
        s.recognized(pages[2], 0, Ok(reading("Наказ і ще наказ", 0, true)));
        s.recognized(pages[1], 0, Err("ні".into()));
        s.update(&pages);
        // Знайдене раніше лишається поточним, номер змінюється.
        assert_eq!((s.hits.len(), s.position(), s.progress(&pages)), (2, Some(0), (2, 2)));
        s.step(true);
        assert_eq!(s.position(), Some(1));
        s.step(false);
        assert_eq!(s.position(), Some(0));

        // Новий запит уже нічого не розпізнає.
        s.query = "ще".into();
        s.set_query(0);
        s.update(&pages);
        assert!(s.requests(&pages).is_empty() && s.hits == [Hit { page: 2, range: 8..10 }]);
        assert_eq!(s.marks(&pages, 1..3), [(2, [100.0, 0.0, 140.0, 10.0], true)]);
        assert!(s.marks(&pages, 0..2).is_empty());
    }

    /// Рушій прочитав усі сторінки: це скани без тексту.
    fn scans(s: &mut Search, pages: &Pages) {
        while !s.requests(pages).is_empty() {
            s.asked.clone().into_iter().for_each(|p| s.page_read(p, 0, page(""), SCAN, None));
        }
    }

    #[test]
    fn recognition_stops_at_the_first_match() {
        let pages = main_pages(60);
        let mut s = started("наказ", 0);
        s.requests(&pages);
        while !s.asked.is_empty() {
            s.asked.clone().into_iter().for_each(|p| s.page_read(p, 0, page(""), SCAN, None));
            if s.known.len() < 60 {
                s.requests(&pages);
            }
        }
        s.update(&pages);
        // Відповідає на запити, як розпізнавання: слово є на сторінках 5, 6 і 50.
        let answer = |s: &mut Search| {
            let mut read = 0;
            loop {
                let asked = s.requests(&pages);
                if asked.is_empty() {
                    break read;
                }
                for r in asked {
                    read += 1;
                    let text = if [5, 6, 50].contains(&r.page.index) { "Наказ" } else { "інше" };
                    s.recognized(r.page, 0, Ok(reading(text, 0, true)));
                }
                s.update(&pages);
                s.rest = 60 - s.progress(&pages).0;
            }
        };
        let read = answer(&mut s);
        let place = |s: &Search| (s.current.as_ref().unwrap().page, s.hits.len());
        assert!(read < 30 && place(&s).0 == 5, "{read}");
        // Розпізнані за компанію сторінки теж у списку; далі - лише на прохання.
        assert_eq!(place(&s), (5, 2));
        s.step(false);
        assert!(place(&s) == (6, 2) && answer(&mut s) == 0);
        s.step(false);
        assert!(answer(&mut s) > 0 && place(&s) == (50, 3), "{:?}", place(&s));
        s.reach = Reach::Stopped;
        assert!(answer(&mut s) == 0 && s.rest > 0 || s.rest == 0);
        s.reach = Reach::All;
        answer(&mut s);
        assert_eq!((s.rest, place(&s)), (0, (50, 3)));
        s.step(false);
        assert_eq!(place(&s), (5, 3));
    }

    #[test]
    fn turned_pages_are_not_read_again() {
        let pages = main_pages(3);
        let mut s = started("наказ", 0);
        scans(&mut s, &pages);
        for (i, (turn, sure)) in [(1, true), (2, false), (0, false)].into_iter().enumerate() {
            s.recognized(pages[i], 0, Ok(reading("Наказ", turn, sure)));
        }
        s.update(&pages);
        // На сторінці, що лежить на боці, підсвічене слово теж лежить.
        assert_eq!(s.marks(&pages, 0..1), [(0, [0.0, 560.0, 10.0, 600.0], true)]);
        let mut model = crate::pdf_engine::page_model::PageModel::new([[800.0, 600.0]; 3].into());
        model.turn(&[(0, 1), (1, 2), (2, 1)]);
        let turned = model.pages().clone();
        s.update(&turned);
        assert_eq!(s.marks(&turned, 0..2), [(0, [0.0, 0.0, 40.0, 10.0], true), (1, [0.0, 0.0, 40.0, 10.0], false)]);
        assert!(s.known[&turned[0]].turn == 0 && s.known[&turned[1]].turn == 0);
        // Про третю нічого не було відомо, тож її треба прочитати знову.
        assert_eq!(s.requests(&turned).iter().map(|r| r.page).collect::<Vec<_>>(), [turned[2]]);
    }

    #[test]
    fn saving_keeps_recognized_text() {
        let old: Pages = [3, 1, 0].map(Page::main).into();
        let mut s = started("слово", 0);
        s.requests(&old);
        for (p, text) in old.iter().zip(["слово", "", "інше"]) {
            s.page_read(*p, 0, page(text), SCAN.filter(|_| text.is_empty()), None);
        }
        s.reach = Reach::All;
        assert_eq!(s.requests(&old).len(), 1);
        s.renumber(&old, false);
        let new = main_pages(3);
        s.update(&new);
        assert_eq!(s.hits, [Hit { page: 0, range: 0..5 }]);
        // Відповідь на старий запит могла б стосуватися вже іншої сторінки.
        s.recognized(new[1], 0, Ok(reading("слово", 0, true)));
        assert_eq!(s.progress(&new), (0, 1));
        assert_eq!(s.requests(&new), [Request { page: new[1], token: 1, picture: SCAN }]);
        // На проштампованій сторінці з'явився новий текст.
        s.renumber(&new, true);
        assert_eq!(s.requests(&new), [Request { page: new[0], token: 2, picture: None }]);
    }

    #[test]
    fn passages_are_whole_sentences() {
        let long = "Орендар сплачує орендодавцю плату щомісяця не пізніше десятого числа шляхом безготівкового переказу на рахунок. ";
        let text = chars(&format!("НАКАЗ\n\nПро відпустку.\n\n{long}{long}{long}Кінець речення №\u{a0}5 тут."));
        let found: Vec<String> = passages(&text).into_iter().map(|r| joined(&text[r])).collect();
        assert_eq!(found.len(), 5, "{found:?}");
        assert_eq!(found[0], "Про відпустку.");
        assert!(found[1].starts_with("Орендар") && found[1].ends_with("рахунок.") && found[4].ends_with("№ 5 тут."));
        let endless = chars(&"слово ".repeat(200));
        assert!(passages(&endless).iter().all(|r| r.len() < 330));
        assert!(passages(&chars("5 12 7\n\n. . .")).is_empty() && passages(&[]).is_empty());
        assert_eq!(joined(&chars("приміщен-\r\nня  під\u{2}\nпису - так")), "приміщення підпису - так");
    }

    #[test]
    fn closest_meaning_comes_first() {
        let pages = main_pages(3);
        let doc: DocId = "d".into();
        let mut s = started("дні відпочинку", 0);
        (s.by_meaning, s.able) = (true, true);
        s.requests(&pages);
        for (i, text) in ["Прошу надати щорічну відпустку", "Плата за оренду", "Відпочинок надається всім"].into_iter().enumerate() {
            s.page_read(pages[i], 0, page(text), None, None);
        }
        let jobs = s.questions(&doc, &pages);
        assert!(matches!(&jobs[0], Job::Query { text, .. } if text == "дні відпочинку") && jobs.len() == 4);
        assert!(s.questions(&doc, &pages).is_empty());
        let vectors = [[0.9f32, 0.1], [0.0, 1.0], [0.85, 0.1]];
        for job in jobs {
            s.compared(match job {
                Job::Query { doc, text } => Outcome::Query { doc, text, vector: [1.0, 0.0].into() },
                Job::Page { doc, page, token, passages } => {
                    let vector: context::Vector = vectors[page.index as usize].into();
                    let passages = passages.into_iter().map(|(range, _)| Passage { range, vector: vector.clone() }).collect();
                    Outcome::Page { doc, page, token, passages }
                }
            });
        }
        s.update(&pages);
        // Спільна основа «відпо» переважує невелику різницю; про оренду зовсім не те.
        assert_eq!(s.hits.iter().map(|h| h.page).collect::<Vec<_>>(), [2, 0]);
        assert_eq!(s.position(), Some(0));
        s.step(false);
        assert_eq!(s.position(), Some(1));
        s.compared(Outcome::Failed { doc: doc.clone(), error: "збій".into() });
        assert!(s.questions(&doc, &pages).is_empty());
    }

    #[test]
    fn neighbours_explain_the_result() {
        let text = chars("Прошу надати мені частину щорічної\nвідпустки з 24.12.2026 тривалістю 14 днів");
        let at = text.iter().collect::<String>().find("відпустки").unwrap();
        let at = text.iter().collect::<String>()[..at].chars().count();
        assert_eq!(around(&text, &(at..at + 9)), ["...мені частину щорічної ", "відпустки", " з 24.12.2026 тривалістю 14 днів"]);
        assert_eq!(around(&text, &(0..5))[0], "");
    }

    #[test]
    fn panel_answers_to_keys_and_clicks() {
        let ctx = egui::Context::default();
        let pages = main_pages(2);
        let mut s = Search::default();
        s.show_up(0);
        let mut modules = Modules::default();
        let mut frame = |s: &mut Search, events: Vec<egui::Event>| {
            let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 600.0)));
            let mut answers = Vec::new();
            let mut output = ctx.run_ui(egui::RawInput { screen_rect, events, ..Default::default() }, |ui| {
                answers = s.show(ui, &pages, 0, &mut modules);
            });
            output.textures_delta.clear();
            answers
        };
        let key = |modifiers| egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers };
        frame(&mut s, vec![]);
        frame(&mut s, vec![]);
        frame(&mut s, vec![egui::Event::Text("наказ".into())]);
        assert_eq!(s.requests(&pages).len(), 2);
        s.page_read(pages[0], 0, page("Наказ перший"), None, None);
        s.page_read(pages[1], 0, page("Другий наказ"), None, None);
        assert!(matches!(&frame(&mut s, vec![])[..], [Answer::Show { page: 0, rect: [0.0, 0.0, 40.0, 10.0] }]));
        assert!(frame(&mut s, vec![]).is_empty());
        assert!(matches!(&frame(&mut s, vec![key(Modifiers::NONE)])[..], [Answer::Show { page: 1, .. }]));
        assert!(matches!(&frame(&mut s, vec![key(Modifiers::SHIFT)])[..], [Answer::Show { page: 0, .. }]));
        // Після Enter поле лишається активним: запит можна виправити.
        frame(&mut s, vec![egui::Event::Text("и".into())]);
        assert_eq!((s.query.as_str(), s.hits.len()), ("накази", 0));
    }
}
