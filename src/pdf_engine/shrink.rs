//! Стиснення документа: зображення сторінок замінюються легшими, решта вмісту лишається як є.
//!
//! Робота йде дрібними кроками в потоці рушія, упереміш із рендером, а кодування - на решті ядер.

use super::{
    DocId, OpenDocument, SourceSet,
    ffi::{self, Matrix, PageObject, Pdfium},
    files,
    page_model::{Pages, main_pages},
    save::{self, Draft},
};
use crate::compressor::{self, Encoded, HIGH, LIMIT_LEVELS, Level, MEDIUM, PARTS_LEVEL, Picture, Pool, Raster, SMALL, Work};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{c_int, c_ulong},
    hash::{DefaultHasher, Hash, Hasher},
    os::windows::fs::FileExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Goal {
    /// Найкраща якість, за якої файл не більший за стільки байтів.
    Limit(u64),
    Level(Level),
    /// Кілька файлів, кожен не більший за стільки байтів.
    Parts(u64),
    /// Лише оцінити розмір для кожного рівня.
    Forecast,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub pages: Pages,
    pub goal: Goal,
    pub whiten: bool,
    /// Для `Forecast` не використовується.
    pub target: PathBuf,
    /// Діє лише в застосунку: рушію про скасування повідомляють окремо.
    #[serde(skip)]
    pub cancel: Arc<AtomicBool>,
}

/// Очікувані розміри в байтах.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Forecast {
    pub high: u64,
    pub medium: u64,
    pub small: u64,
    /// Найменший розмір одним файлом.
    pub smallest: u64,
    /// Розмір для розбиття на частини.
    pub parts: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Outcome {
    Forecast(Forecast),
    /// Готові файли та їхні розміри. `oversized` - окремі сторінки, більші за ліміт самі по собі.
    Saved { files: Vec<(PathBuf, u64)>, oversized: usize },
    /// Одним файлом у ліміт не вміститися; `parts` - приблизна кількість частин.
    TooLarge { parts: usize },
    Failed(String),
    Cancelled,
}

/// Дрібніші зображення майже нічого не дають, а перекодування їх псує.
const MIN_RAW: u64 = 15_000;
const SAMPLES: usize = 6;
/// Для прогнозу досить оглянути стільки сторінок, решта схожі.
const SAMPLE_PAGES: usize = 40;

/// Що саме зараз робиться.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// Шукаємо зображення; лік у сторінках.
    Search,
    /// Стискаємо; лік у зображеннях.
    Encode,
    /// Пишемо файл; лік у частинах, `total` = 0 - один файл.
    Write,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub stage: Stage,
    pub done: usize,
    pub total: usize,
    /// Байти вже оброблених зображень до і після стиснення.
    pub before: u64,
    pub after: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    /// Номер об'єкта на сторінці.
    Image(c_int),
    /// Уся сторінка: маски, вкладені форми й інше, що по одному не замінити.
    Page,
}

#[derive(Debug)]
struct Found {
    target: Target,
    key: (u64, u64),
    raw: u64,
    area: f32,
    dpi: f32,
}

struct Source {
    page: usize,
    target: Target,
    raw: u64,
    /// Площа на сторінці у квадратних пунктах: за нею оцінюється розмір.
    area: f32,
    dpi: f32,
    levels: Option<Vec<Option<Arc<Encoded>>>>,
    /// Рівні нижче за цей не рахували.
    last: usize,
    /// JPEG, який ми самі не розпакували.
    unusual: bool,
    /// На скількох місцях стоїть.
    seen: usize,
}

impl Source {
    /// Нове зображення, якщо воно справді легше за наявне.
    fn encoded(&self, level: usize) -> Option<&Arc<Encoded>> {
        self.levels.as_ref()?[level].as_ref().filter(|e| e.size() * 20 < self.raw * 19)
    }

    fn size(&self, level: usize) -> u64 {
        self.encoded(level).map_or(self.raw, |e| e.size())
    }
}

struct Spot {
    page: usize,
    target: Target,
    source: usize,
}

pub(super) struct Shrink {
    pub doc: DocId,
    pub token: u64,
    request: Request,
    levels: Vec<Level>,
    pool: Pool,
    /// Сторінки, на яких шукаємо зображення, і наступна з них.
    look: Vec<usize>,
    next_page: usize,
    /// Чи однаково розпаковують JPEG PDFium і ми: джерело, колірний простір, біти.
    trusted: HashMap<(u32, c_int, u32), bool>,
    writing: bool,
    /// Найнижчий рівень, який зараз рахуємо; `None` - пробу ще не оцінено.
    lowest: Option<usize>,
    /// Перший рівень за оцінкою проби й у скільки разів важчий за нього попередній.
    skipped: Option<(usize, f64)>,
    sources: Vec<Source>,
    known: HashMap<(u64, u64), usize>,
    spots: Vec<Spot>,
    /// Зображення, які ще треба закодувати, від останнього.
    todo: Option<Vec<usize>>,
    done: usize,
}

pub(super) enum Step {
    Continue(Progress),
    Finished(Outcome),
}

impl Shrink {
    pub fn new(doc: DocId, token: u64, request: Request) -> Self {
        let levels = match request.goal {
            Goal::Limit(_) => LIMIT_LEVELS.to_vec(),
            Goal::Level(level) => vec![level],
            Goal::Parts(_) => vec![PARTS_LEVEL],
            Goal::Forecast => vec![HIGH, MEDIUM, SMALL, LIMIT_LEVELS[LIMIT_LEVELS.len() - 1], PARTS_LEVEL],
        };
        let pool = Pool::new(levels.clone(), request.whiten);
        let pages = request.pages.len();
        let look = if request.goal == Goal::Forecast && pages > SAMPLE_PAGES {
            (0..SAMPLE_PAGES).map(|i| (2 * i + 1) * pages / (2 * SAMPLE_PAGES)).collect()
        } else {
            (0..pages).collect()
        };
        Self {
            doc,
            token,
            request,
            levels,
            pool,
            look,
            next_page: 0,
            trusted: HashMap::new(),
            writing: false,
            lowest: None,
            skipped: None,
            sources: Vec::new(),
            known: HashMap::new(),
            spots: Vec::new(),
            todo: None,
            done: 0,
        }
    }

    fn progress(&self, stage: Stage, done: usize, total: usize) -> Progress {
        let level = self.pool.first_level().min(self.levels.len() - 1);
        let ready = || self.sources.iter().filter(|s| s.levels.is_some());
        Progress { stage, done, total, before: ready().map(|s| s.raw).sum(), after: ready().map(|s| s.size(level)).sum() }
    }

    /// Виконує невелику частину роботи. `report` - хід запису, який іде одним кроком.
    pub fn step(&mut self, api: &Pdfium, doc: &mut SourceSet, report: &dyn Fn(Progress)) -> Step {
        if self.request.cancel.load(Ordering::Relaxed) {
            return Step::Finished(Outcome::Cancelled);
        }
        if let Goal::Limit(limit) = self.request.goal
            && self.next_page == 0
            && let Some(outcome) = self.fits_already(api, doc, limit)
        {
            return Step::Finished(outcome);
        }
        let started = Instant::now();
        while self.next_page < self.look.len() {
            self.find(api, doc, self.look[self.next_page]);
            self.next_page += 1;
            if started.elapsed() > Duration::from_millis(30) {
                return Step::Continue(self.progress(Stage::Search, self.next_page, self.look.len()));
            }
        }
        if self.writing {
            let outcome = self.finish(api, doc, report).unwrap_or_else(Outcome::Failed);
            if matches!(outcome, Outcome::TooLarge { .. }) && self.lowest() < self.levels.len() - 1 {
                self.writing = false;
                self.todo = Some(self.widen());
                return Step::Continue(self.progress(Stage::Encode, self.done, self.sources.len()));
            }
            return Step::Finished(outcome);
        }
        let mut todo = self.todo.take().unwrap_or_else(|| self.choose());
        while !self.pool.is_full()
            && let Some(index) = todo.pop()
        {
            match self.work(api, doc, index) {
                Some(work) => self.pool.submit(index, work),
                None => {
                    self.sources[index].levels = Some(vec![None; self.levels.len()]);
                    self.sources[index].last = usize::MAX;
                    self.done += 1;
                }
            }
            if started.elapsed() > Duration::from_millis(30) {
                break;
            }
        }
        // Коли лишилося тільки чекати на кодування, не крутимо цикл даремно.
        let wait = if todo.is_empty() || self.pool.is_full() { 15 } else { 0 };
        while !self.pool.is_idle() {
            match self.pool.take(Duration::from_millis(wait)) {
                Ok(Some(ready)) => {
                    let lowest = self.lowest();
                    let source = &mut self.sources[ready.index];
                    source.unusual |= ready.levels.is_none();
                    if ready.levels.is_none() || ready.last < lowest {
                        // Поки це зображення кодувалося, знадобилися ще й нижчі рівні.
                        todo.push(ready.index);
                    } else {
                        (source.levels, source.last) = (ready.levels, ready.last);
                        self.done += 1;
                    }
                }
                Ok(None) => break,
                Err(()) => return Step::Finished(Outcome::Failed(tr!("Не вдалося обробити зображення.", "Could not process the images.").into())),
            }
        }
        if let Goal::Limit(limit) = self.request.goal
            && let Some(outcome) = self.prune(doc, limit, &mut todo)
        {
            return Step::Finished(outcome);
        }
        if !todo.is_empty() || !self.pool.is_idle() {
            let total = self.done + self.pool.waiting() + todo.len();
            self.todo = Some(todo);
            return Step::Continue(self.progress(Stage::Encode, self.done, total));
        }
        if self.request.goal == Goal::Forecast {
            return Step::Finished(Outcome::Forecast(self.forecast(doc)));
        }
        if let Goal::Limit(limit) = self.request.goal
            && self.is_too_modest(limit)
        {
            self.pool.all_levels();
            (self.skipped, self.lowest, self.done) = (None, Some(self.levels.len() - 1), 0);
            self.sources.iter_mut().for_each(|s| s.levels = None);
            self.todo = Some((0..self.sources.len()).collect());
            return Step::Continue(self.progress(Stage::Encode, 0, self.sources.len()));
        }
        // Окремий крок, щоб про запис устигли сказати користувачу.
        self.writing = true;
        Step::Continue(self.progress(Stage::Write, 0, 0))
    }

    /// Файл уже в межах ліміту: якість не чіпаємо.
    fn fits_already(&self, api: &Pdfium, doc: &mut SourceSet, limit: u64) -> Option<Outcome> {
        let main = doc.sources.get(&0)?;
        if main.file_size > limit || self.request.pages[..] != main_pages(main.sizes.len())[..] {
            return None;
        }
        let size = main.file_size;
        let target = self.request.target.clone();
        Some(match doc.save(api, &self.request.pages, &target, true, None) {
            Ok(()) => Outcome::Saved { files: vec![(target, size)], oversized: 0 },
            Err(e) => Outcome::Failed(e),
        })
    }

    fn find(&mut self, api: &Pdfium, doc: &mut SourceSet, at: usize) {
        let page = self.request.pages[at];
        let exact = self.request.goal != Goal::Forecast;
        let Some(from) = doc.source(page) else { return };
        for Found { target, key, raw, area, dpi } in from.images(api, page.index as usize, exact) {
            // Той самий бланк чи логотип на багатьох сторінках лежить у файлі один раз.
            let key = if target == Target::Page { (u64::MAX - u64::from(page.source), page.index.into()) } else { key };
            let next = self.sources.len();
            let source = *self.known.entry(key).or_insert(next);
            if source == next {
                self.sources.push(Source { page: at, target, raw, area, dpi, levels: None, last: 0, unusual: false, seen: 0 });
            }
            self.sources[source].seen += 1;
            self.spots.push(Spot { page: at, target, source });
        }
    }

    fn choose(&self) -> Vec<usize> {
        let all = self.sources.len();
        if self.request.goal == Goal::Forecast && all > SAMPLES {
            return (0..SAMPLES).map(|i| (2 * i + 1) * all / (2 * SAMPLES)).collect();
        }
        let mut order: Vec<usize> = (0..all).rev().collect();
        if matches!(self.request.goal, Goal::Limit(_)) {
            // Спершу проба з усього документа: за нею видно, який рівень якості підійде.
            (0..SAMPLES.min(all)).for_each(|i| order.swap(all - 1 - i, all - 1 - (2 * i + 1) * all / (2 * SAMPLES.min(all))));
        }
        order
    }

    fn work(&mut self, api: &Pdfium, doc: &mut SourceSet, index: usize) -> Option<Work> {
        let source = &self.sources[index];
        let page = self.request.pages[source.page];
        let from = doc.source(page)?;
        if let Target::Image(object) = source.target
            && !source.unusual
            && let Some((data, size, [space, bits])) = from.jpeg(api, page.index as usize, object)
        {
            // Перший JPEG кожного виду звіряємо з PDFium: у документі буває власний колірний профіль.
            let trusted = *self.trusted.entry((page.source, space, bits as u32)).or_insert_with(|| {
                !from.inverts_images()
                    && compressor::decode_jpeg(&data, size)
                        .zip(from.image(api, page.index as usize, object))
                        .is_some_and(|(ours, theirs)| ours.is_close_to(&theirs))
            });
            if trusted {
                return Some(Work::Jpeg { data, size, dpi: source.dpi });
            }
        }
        let raster = match source.target {
            Target::Image(object) => from.image(api, page.index as usize, object)?,
            Target::Page => from.whole_page(api, page.index as usize, source.dpi)?,
        };
        Some(Work::Picture(Picture { raster, dpi: source.dpi }))
    }

    /// Сума за готовими зображеннями лише росте: рівні, що вже перевищили ліміт, далі не рахуємо.
    /// Найнижчий рівень, який зараз рахуємо.
    fn lowest(&self) -> usize {
        self.lowest.unwrap_or(self.levels.len() - 1)
    }

    /// Проба помилилася: потрібні й нижчі рівні. Повертає зображення, які треба порахувати знову.
    fn widen(&mut self) -> Vec<usize> {
        let last = self.levels.len() - 1;
        self.pool.stop_at(usize::MAX);
        self.lowest = Some(last);
        let again: Vec<usize> =
            (0..self.sources.len()).filter(|i| self.sources[*i].levels.is_some() && self.sources[*i].last < last).collect();
        again.iter().for_each(|i| self.sources[*i].levels = None);
        self.done -= again.len();
        again
    }

    /// Чи вмістився б і кращий рівень, який проба порадила пропустити.
    fn is_too_modest(&self, limit: u64) -> bool {
        self.skipped.is_some_and(|(first, times)| {
            let total: u64 = self.sources.iter().map(|s| s.size(first)).sum();
            total as f64 * times + self.rest_guess() as f64 <= limit as f64
        })
    }

    fn prune(&mut self, doc: &SourceSet, limit: u64, todo: &mut Vec<usize>) -> Option<Outcome> {
        let last = self.levels.len() - 1;
        if self.lowest.is_none() && self.done >= SAMPLES && !todo.is_empty() {
            let forecast = self.by_area(last);
            // Запас на різні сторінки: нижчий рівень рахуємо, лише якщо він може знадобитися.
            let room = limit.saturating_sub(self.rest(doc)) as f64;
            let first = (0..=last).find(|l| forecast[*l] <= room * 1.15).unwrap_or(last);
            let lowest = (first..=last).find(|l| forecast[*l] <= room * 0.85).unwrap_or(last);
            self.pool.skip_to(first);
            self.pool.stop_at(lowest);
            self.lowest = Some(lowest);
            self.skipped = first.checked_sub(1).map(|better| (first, forecast[better] / forecast[first].max(1.0)));
        }
        let ready = || self.sources.iter().filter(|s| s.levels.is_some());
        let lowest = self.lowest();
        if lowest < last && ready().map(|s| s.size(lowest)).sum::<u64>() > limit {
            todo.extend(self.widen());
            return None;
        }
        let first = (0..=last).find(|l| ready().map(|s| s.size(*l)).sum::<u64>() <= limit);
        if let Some(first) = first {
            self.pool.skip_to(first);
            return None;
        }
        let area = |s: &Source| f64::from(s.area);
        let share = ready().map(area).sum::<f64>() / self.sources.iter().map(area).sum::<f64>().max(1.0);
        // Рівень для частин приблизно в півтора раза важчий за останній.
        let total = ready().map(|s| s.size(last)).sum::<u64>() as f64 * 1.6 / share.max(0.001);
        Some(Outcome::TooLarge { parts: ((total / limit as f64).ceil() as usize).clamp(2, self.request.pages.len().max(2)) })
    }

    /// Очікуваний розмір усіх зображень для кожного рівня: за площею вже готових.
    fn by_area(&self, last: usize) -> Vec<f64> {
        let ready = || self.sources.iter().filter(|s| s.levels.is_some());
        let area = ready().map(|s| f64::from(s.area)).sum::<f64>().max(1.0);
        let all = self.sources.iter().map(|s| f64::from(s.area)).sum::<f64>();
        (0..=last).map(|l| ready().map(|s| s.size(l)).sum::<u64>() as f64 * all / area).collect()
    }

    /// Усе, крім зображень, які замінюємо: оцінка за розміром файлів.
    fn rest(&self, doc: &SourceSet) -> u64 {
        let files: u64 = doc.sources.values().map(|d| d.file_size).sum();
        files.saturating_sub(self.sources.iter().map(|s| s.raw).sum())
    }

    fn forecast(&self, doc: &SourceSet) -> Forecast {
        // Оглянуто не всі сторінки: решта важить так само, крім спільного для багатьох сторінок.
        let times = self.request.pages.len() as f64 / self.look.len().max(1) as f64;
        let whole = |s: &Source, bytes: u64| if s.seen > 1 { bytes as f64 } else { bytes as f64 * times };
        let files: u64 = doc.sources.values().map(|d| d.file_size).sum();
        let rest = files.saturating_sub(self.sources.iter().map(|s| whole(s, s.raw)).sum::<f64>() as u64);
        let samples = || self.sources.iter().filter(|s| s.levels.is_some());
        let sampled: f32 = samples().map(|s| s.area).sum();
        let size = |level: usize| {
            let per_area = samples().map(|s| s.size(level)).sum::<u64>() as f32 / sampled.max(1.0);
            rest + self.sources.iter().map(|s| whole(s, s.raw.min((s.area * per_area) as u64))).sum::<f64>() as u64
        };
        Forecast { high: size(0), medium: size(1), small: size(2), smallest: size(3), parts: size(4) }
    }

    fn finish(&self, api: &Pdfium, doc: &mut SourceSet, report: &dyn Fn(Progress)) -> Result<Outcome, String> {
        let target = &self.request.target;
        if doc.path.as_deref().is_some_and(|p| save::same_path(p, target)) {
            return Err(tr!("Цей файл зараз відкрито. Оберіть іншу назву.", "This file is open right now. Choose another name.").into());
        }
        if let Goal::Parts(limit) = self.request.goal {
            return self.split(api, doc, limit, report);
        }
        let temporary = files::temporary(target);
        let all = 0..self.request.pages.len();
        let attempt = |level| self.write(api, doc, all.clone(), level, &temporary);
        let result = match self.request.goal {
            Goal::Limit(limit) => {
                let total = |level: usize| self.sources.iter().map(|s| s.size(level)).sum::<u64>();
                let last = self.lowest();
                let pick = |rest: u64| (0..=last).find(|l| rest + total(*l) <= limit);
                let guess = pick(self.rest_guess()).unwrap_or(last);
                attempt(guess).and_then(|size| {
                    let rest = size.saturating_sub(total(guess));
                    let better = pick(rest);
                    if size <= limit && better.is_none_or(|b| b >= guess) {
                        return Ok(Some(size));
                    }
                    for level in better.unwrap_or(last)..=last {
                        let size = attempt(level)?;
                        if size <= limit {
                            return Ok(Some(size));
                        }
                    }
                    Ok(None)
                })
            }
            _ => attempt(0).map(Some),
        };
        let outcome = match result {
            Ok(Some(size)) => save::replace(&temporary, target)
                .map(|()| Outcome::Saved { files: vec![(target.clone(), size)], oversized: 0 }),
            Ok(None) => {
                let Goal::Limit(limit) = self.request.goal else { return Err(String::new()) };
                Ok(Outcome::TooLarge { parts: (self.rest(doc) / limit + 1).clamp(2, self.request.pages.len().max(2) as u64) as usize })
            }
            Err(e) => Err(e),
        };
        let _ = files::remove(&temporary);
        outcome
    }

    /// Перше наближення для службових даних; точне значення дає перший же запис.
    fn rest_guess(&self) -> u64 {
        self.request.pages.len() as u64 * 1500
    }

    /// Жадібно набирає сторінки в кожен том. Розмір кожного перевіряється за справжнім файлом.
    fn split(&self, api: &Pdfium, doc: &mut SourceSet, limit: u64, report: &dyn Fn(Progress)) -> Result<Outcome, String> {
        let count = self.request.pages.len();
        let mut weights = vec![(self.rest(doc) / count as u64).clamp(1000, 20_000); count];
        self.spots.iter().for_each(|s| weights[s.page] += self.sources[s.source].size(0));
        let name = free_name(&self.request.target);
        let part = |n: usize| files::part(&self.request.target, &name, n);
        let mut files: Vec<(PathBuf, u64)> = Vec::new();
        let mut oversized = 0;
        let mut from = 0;
        let expected = (weights.iter().sum::<u64>() / limit.max(1) + 1) as usize;
        while from < count {
            if self.request.cancel.load(Ordering::Relaxed) {
                files.iter().for_each(|(f, _)| drop(files::remove(f)));
                return Ok(Outcome::Cancelled);
            }
            report(self.progress(Stage::Write, files.len(), expected.max(files.len() + 1)));
            let mut sum = 0;
            let fits = weights[from..].iter().take_while(|w| { sum += **w; sum <= limit }).count().max(1);
            let mut to = from + fits;
            let target = part(files.len() + 1);
            let temporary = files::temporary(&target);
            let written = loop {
                let size = match self.write(api, doc, from..to, 0, &temporary) {
                    Ok(size) => size,
                    Err(e) => break Err(e),
                };
                if size <= limit || to - from == 1 {
                    oversized += usize::from(size > limit);
                    break Ok(size);
                }
                to = from + ((to - from) * limit as usize * 97 / 100 / size as usize).clamp(1, to - from - 1);
            };
            let result = written.and_then(|size| save::replace(&temporary, &target).map(|()| size));
            match result {
                Ok(size) => files.push((target, size)),
                Err(e) => {
                    // Неповний набір частин лише збив би з пантелику.
                    let _ = files::remove(&temporary);
                    files.iter().for_each(|(f, _)| drop(files::remove(f)));
                    return Err(e);
                }
            }
            from = to;
        }
        Ok(Outcome::Saved { files, oversized })
    }

    /// Складає сторінки `range` із новими зображеннями й повертає розмір файлу.
    fn write(
        &self,
        api: &Pdfium,
        doc: &SourceSet,
        range: std::ops::Range<usize>,
        level: usize,
        path: &Path,
    ) -> Result<u64, String> {
        let pages = &self.request.pages[range.clone()];
        let mut draft = doc.compose(api, pages, false)?;
        let locked = matches!(draft, Draft::Copy(_));
        if !locked || pages.iter().any(|p| p.source != 0) {
            // Старі зображення PDFium викидає лише тоді, коли сторінку прочитано з файлу, а не додано в пам'яті.
            let _ = files::remove(path);
            doc.write_draft(api, draft, path, pages.len(), locked)?;
            let file = files::open_attached(path).map_err(|e| e.to_string())?;
            let _ = files::remove(path);
            draft = OpenDocument::open_with(api, file, doc.password.as_deref().filter(|_| locked), false)
                .map(Draft::Copy)
                .map_err(|_| tr!("Не вдалося скласти сторінки.", "Could not assemble the pages."))?;
        }
        let mut images = Vec::new();
        let mut places: HashMap<usize, usize> = HashMap::new();
        let mut spots: Vec<(usize, Target, usize)> = Vec::new();
        for spot in self.spots.iter().filter(|s| range.contains(&s.page)) {
            let Some(encoded) = self.sources[spot.source].encoded(level) else { continue };
            let image = *places.entry(spot.source).or_insert_with(|| {
                images.push(encoded.clone());
                images.len() - 1
            });
            spots.push((spot.page - range.start, spot.target, image));
        }
        if replace_images(api, draft.handle(), &images, &spots).is_none() {
            draft.close(api);
            return Err(tr!("Не вдалося замінити зображення.", "Could not replace the images.").into());
        }
        let _ = files::remove(path);
        doc.write_draft(api, draft, path, pages.len(), locked)?;
        doc.shift(api, pages, path, locked)?;
        files::stat(path).map(|(size, _)| size).map_err(|e| e.to_string())
    }
}

/// Назва без розширення, для якої ще немає жодної частини.
fn free_name(target: &Path) -> String {
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    (1..)
        .map(|n| if n == 1 { stem.to_string() } else { format!("{stem} ({n})") })
        .find(|name| files::stat(&files::part(target, name, 1)).is_err())
        .unwrap_or_default()
}

/// Замінює зображення в чернетці. `spots`: сторінка, що замінити, номер у `images`.
fn replace_images(
    api: &Pdfium,
    draft: ffi::Document,
    images: &[Arc<Encoded>],
    spots: &[(usize, Target, usize)],
) -> Option<()> {
    if spots.is_empty() {
        return Some(());
    }
    let data = compressor::to_pdf(images);
    // SAFETY: `data` живе довше за документ, усі об'єкти закриваються тут же.
    unsafe {
        let donor = (api.FPDF_LoadMemDocument64)(data.as_ptr().cast(), data.len(), ptr::null());
        if donor.is_null() {
            return None;
        }
        let shared: Vec<ffi::XObject> =
            (0..images.len()).map(|i| (api.FPDF_NewXObjectFromPage)(draft, donor, i as c_int)).collect();
        let done = if shared.iter().any(|x| x.is_null()) {
            None
        } else {
            spots.chunk_by(|a, b| a.0 == b.0).try_for_each(|group| {
                let page = (api.FPDF_LoadPage)(draft, group[0].0 as c_int);
                if page.is_null() {
                    return None;
                }
                let done = group.iter().try_for_each(|(_, target, image)| place(api, page, *target, shared[*image]));
                let done = done.filter(|()| (api.FPDFPage_GenerateContent)(page) != 0);
                (api.FPDF_ClosePage)(page);
                done
            })
        };
        shared.into_iter().filter(|x| !x.is_null()).for_each(|x| (api.FPDF_CloseXObject)(x));
        (api.FPDF_CloseDocument)(donor);
        done
    }
}

/// SAFETY: сторінка й об'єкт мають бути відкриті.
unsafe fn place(api: &Pdfium, page: ffi::Page, target: Target, image: ffi::XObject) -> Option<()> {
    unsafe {
        let (matrix, index) = match target {
            Target::Image(index) => {
                let old = (api.FPDFPage_GetObject)(page, index);
                let mut matrix = Matrix::default();
                if old.is_null()
                    || (api.FPDFPageObj_GetMatrix)(old, &mut matrix) == 0
                    || (api.FPDFPage_RemoveObject)(page, old) == 0
                {
                    return None;
                }
                (api.FPDFPageObj_Destroy)(old);
                (matrix, index)
            }
            Target::Page => {
                let mut kept = 0;
                for index in (0..(api.FPDFPage_CountObjects)(page)).rev() {
                    let object = (api.FPDFPage_GetObject)(page, index);
                    // Текст лишаємо невидимим, щоб його й далі можна було шукати й копіювати.
                    if (api.FPDFPageObj_GetType)(object) == ffi::OBJECT_TEXT
                        && (api.FPDFTextObj_SetTextRenderMode)(object, ffi::TEXT_INVISIBLE) != 0
                    {
                        kept += 1;
                    } else if (api.FPDFPage_RemoveObject)(page, object) != 0 {
                        (api.FPDFPageObj_Destroy)(object);
                    }
                }
                let mut bounds = ffi::RectF::default();
                if (api.FPDF_GetPageBoundingBox)(page, &mut bounds) == 0 {
                    return None;
                }
                (page_matrix(&bounds, (api.FPDFPage_GetRotation)(page)), kept)
            }
        };
        let side = compressor::PAGE_SIDE as f32;
        let Matrix { a, b, c, d, e, f } = matrix;
        let scaled = Matrix { a: a / side, b: b / side, c: c / side, d: d / side, e, f };
        let object = (api.FPDF_NewFormObjectFromXObject)(image);
        if object.is_null() || (api.FPDFPageObj_SetMatrix)(object, &scaled) == 0 {
            return None;
        }
        ((api.FPDFPage_InsertObjectAtIndex)(page, object, index as usize) != 0).then_some(())
    }
}

/// Кладе одиничний квадрат на всю сторінку так, щоб після `/Rotate` він стояв рівно.
fn page_matrix(r: &ffi::RectF, rotation: c_int) -> Matrix {
    let (w, h) = (r.right - r.left, r.top - r.bottom);
    match rotation {
        1 => Matrix { a: 0.0, b: h, c: -w, d: 0.0, e: r.right, f: r.bottom },
        2 => Matrix { a: -w, b: 0.0, c: 0.0, d: -h, e: r.right, f: r.top },
        3 => Matrix { a: 0.0, b: -h, c: w, d: 0.0, e: r.left, f: r.top },
        _ => Matrix { a: w, b: 0.0, c: 0.0, d: h, e: r.left, f: r.bottom },
    }
}

/// Чи прямокутник обрізання не ховає помітної частини зображення: після заміни обрізання зникне.
///
/// SAFETY: об'єкт має належати відкритій сторінці.
unsafe fn is_clipped(api: &Pdfium, object: PageObject, [left, bottom, right, top]: [f32; 4]) -> bool {
    unsafe {
        let clip = (api.FPDFPageObj_GetClipPath)(object);
        let paths = if clip.is_null() { 0 } else { (api.FPDFClipPath_CountPaths)(clip) };
        (0..paths).any(|path| {
            let count = (api.FPDFClipPath_CountPathSegments)(clip, path);
            let mut seen = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            for i in 0..count {
                let (mut x, mut y) = (0.0, 0.0);
                (api.FPDFPathSegment_GetPoint)((api.FPDFClipPath_GetPathSegment)(clip, path, i), &mut x, &mut y);
                seen = [seen[0].min(x), seen[1].min(y), seen[2].max(x), seen[3].max(y)];
            }
            let shown = (right.min(seen[2]) - left.max(seen[0])).max(0.0) * (top.min(seen[3]) - bottom.max(seen[1])).max(0.0);
            count > 5 || shown < (right - left) * (top - bottom) * 0.95
        })
    }
}

/// Назва фільтра, якщо він один.
///
/// SAFETY: об'єкт-зображення має належати відкритій сторінці.
unsafe fn single_filter(api: &Pdfium, object: PageObject) -> Option<String> {
    let mut name = [0u8; 24];
    let length = unsafe {
        if (api.FPDFImageObj_GetImageFilterCount)(object) != 1 {
            return None;
        }
        (api.FPDFImageObj_GetImageFilter)(object, 0, name.as_mut_ptr().cast(), name.len() as c_ulong) as usize
    };
    Some(String::from_utf8_lossy(name.get(..length.checked_sub(1)?)?).into_owned())
}

/// Шукає `/Decode` з масивом, відмінним від звичайного `[0 1 0 1 0 1]`.
fn has_custom_decode(read: impl Fn(u64, &mut [u8]) -> usize) -> bool {
    const KEY: &[u8] = b"/Decode";
    /// Масив може перетнути межу блоку.
    const TAIL: usize = 128;
    let mut block = vec![0u8; 4 << 20];
    let mut at = 0;
    loop {
        let mut filled = 0;
        while filled < block.len() {
            match read(at + filled as u64, &mut block[filled..]) {
                0 => break,
                n => filled += n,
            }
        }
        let data = &block[..filled];
        let custom = memchr::memmem::find_iter(data, KEY).any(|i| {
            let rest = data[i + KEY.len()..].trim_ascii_start();
            match rest.first() {
                Some(b'[') => {
                    let end = rest.iter().take(TAIL).position(|b| *b == b']').unwrap_or(1);
                    let numbers = String::from_utf8_lossy(&rest[1..end.max(1)]);
                    let mut numbers = numbers.split_ascii_whitespace().map(str::parse::<f32>);
                    // Ключ на краю блоку побачимо цілим у наступному.
                    end > 1 && !(0..).zip(&mut numbers).all(|(n, v)| v == Ok((n % 2) as f32))
                }
                // Посилання на масив деінде.
                Some(b'0'..=b'9') => data.get(i + KEY.len()).is_some_and(u8::is_ascii_whitespace),
                _ => false,
            }
        });
        if custom || filled < block.len() {
            return custom;
        }
        at += (filled - TAIL) as u64;
    }
}

/// Байти, площа й роздільність усіх зображень об'єкта, разом із вкладеними.
///
/// SAFETY: об'єкт має належати відкритій сторінці.
unsafe fn nested(api: &Pdfium, object: PageObject, depth: u32, scale: f32) -> (u64, f32) {
    unsafe {
        let mut matrix = Matrix::default();
        (api.FPDFPageObj_GetMatrix)(object, &mut matrix);
        let own = matrix.a.hypot(matrix.b).max(matrix.c.hypot(matrix.d)) * scale;
        match (api.FPDFPageObj_GetType)(object) {
            ffi::OBJECT_IMAGE => {
                let (mut w, mut h) = (0, 0);
                (api.FPDFImageObj_GetImagePixelSize)(object, &mut w, &mut h);
                let raw = (api.FPDFImageObj_GetImageDataRaw)(object, ptr::null_mut(), 0);
                (raw.into(), w.max(h) as f32 * 72.0 / own.max(1.0))
            }
            ffi::OBJECT_FORM if depth > 0 => (0..(api.FPDFFormObj_CountObjects)(object).max(0))
                .map(|i| nested(api, (api.FPDFFormObj_GetObject)(object, i as c_ulong), depth - 1, own))
                .fold((0, 0.0f32), |a, b| (a.0 + b.0, a.1.max(b.1))),
            _ => (0, 0.0),
        }
    }
}

impl OpenDocument {
    /// Зображення сторінки, які варто стискати. `exact` - порівнювати вміст, а не лише розміри.
    fn images(&mut self, api: &Pdfium, index: usize, exact: bool) -> Vec<Found> {
        let [w, h] = self.sizes[index];
        let Some(page) = self.page(api, index) else { return Vec::new() };
        let (mut found, mut awkward) = (Vec::new(), Vec::new());
        let mut shading = false;
        // SAFETY: сторінка відкрита, об'єкти належать їй.
        unsafe {
            for i in 0..(api.FPDFPage_CountObjects)(page) {
                let object = (api.FPDFPage_GetObject)(page, i);
                let kind = (api.FPDFPageObj_GetType)(object);
                shading |= kind == ffi::OBJECT_SHADING;
                if kind != ffi::OBJECT_IMAGE && kind != ffi::OBJECT_FORM {
                    continue;
                }
                let (raw, dpi) = nested(api, object, 3, 1.0);
                let [mut left, mut bottom, mut right, mut top] = [0.0; 4];
                (api.FPDFPageObj_GetBounds)(object, &mut left, &mut bottom, &mut right, &mut top);
                let area = (right - left) * (top - bottom);
                if raw == 0 || area <= 0.0 || dpi <= 0.0 {
                    continue;
                }
                let mut data = ffi::ImageMetadata::default();
                // Метадані JPEG 2000 PDFium дістає повним розпакуванням, а це буває секунда на сторінку.
                let jpx = kind == ffi::OBJECT_IMAGE && single_filter(api, object).as_deref() == Some("JPXDecode");
                let known = |data: &mut ffi::ImageMetadata| {
                    if jpx {
                        (api.FPDFImageObj_GetImagePixelSize)(object, &mut data.width, &mut data.height) != 0
                    } else {
                        (api.FPDFImageObj_GetImageMetadata)(object, page, data) != 0
                            && !(data.bits_per_pixel == 1 && data.colorspace == 0)
                    }
                };
                let plain = kind == ffi::OBJECT_IMAGE
                    && raw >= MIN_RAW
                    && (api.FPDFPageObj_HasTransparency)(object) == 0
                    && known(&mut data)
                    && !is_clipped(api, object, [left, bottom, right, top]);
                if plain {
                    let mut hasher = DefaultHasher::new();
                    (data.width, data.height).hash(&mut hasher);
                    if exact {
                        let mut bytes = vec![0u8; raw as usize];
                        (api.FPDFImageObj_GetImageDataRaw)(object, bytes.as_mut_ptr().cast(), raw as c_ulong);
                        bytes.hash(&mut hasher);
                    }
                    found.push(Found { target: Target::Image(i), key: (raw, hasher.finish()), raw, area, dpi });
                } else {
                    awkward.push((raw, area, dpi));
                }
            }
        }
        if shading {
            // Після зміни сторінки PDFium губить градієнти, тож такі зображення по одному не чіпаємо.
            awkward.extend(found.drain(..).map(|f| (f.raw, f.area, f.dpi)));
        }
        let covered: f32 = awkward.iter().map(|a| a.1).sum();
        let raw = awkward.iter().map(|a| a.0).chain(found.iter().map(|f| f.raw)).sum();
        if covered > w * h * 0.6 && raw >= MIN_RAW * 2 {
            let dpi = awkward.iter().map(|a| a.2).fold(150.0, f32::max).min(300.0);
            return vec![Found { target: Target::Page, key: (0, 0), raw, area: w * h, dpi }];
        }
        found
    }

    /// Байти звичайного JPEG, його розміри, колірний простір і біти на піксель.
    #[allow(clippy::type_complexity)]
    fn jpeg(&mut self, api: &Pdfium, index: usize, object: c_int) -> Option<(Vec<u8>, [usize; 2], [c_int; 2])> {
        const GRAY: c_int = 1;
        const RGB: c_int = 2;
        const ICC: c_int = 7;
        let page = self.page(api, index)?;
        // SAFETY: сторінка відкрита, розмір буфера - той, який назвав PDFium.
        unsafe {
            let object = (api.FPDFPage_GetObject)(page, object);
            if single_filter(api, object)? != "DCTDecode" {
                return None;
            }
            let mut about = ffi::ImageMetadata::default();
            if (api.FPDFImageObj_GetImageMetadata)(object, page, &mut about) == 0 || ![GRAY, RGB, ICC].contains(&about.colorspace) {
                return None;
            }
            let mut data = vec![0u8; (api.FPDFImageObj_GetImageDataRaw)(object, ptr::null_mut(), 0) as usize];
            (api.FPDFImageObj_GetImageDataRaw)(object, data.as_mut_ptr().cast(), data.len() as c_ulong);
            Some((data, [about.width as usize, about.height as usize], [about.colorspace, about.bits_per_pixel as c_int]))
        }
    }

    /// Чи є у файлі зображення з незвичним `/Decode`, наприклад негатив. API PDFium про це не каже,
    /// а словники зображень завжди лежать у файлі незапакованими.
    fn inverts_images(&self) -> bool {
        // SAFETY: читач живе, доки відкрито документ, і поза цим потоком не використовується.
        let file = unsafe { &(*self.reader).file };
        has_custom_decode(|at, buffer| file.seek_read(buffer, at).unwrap_or(0))
    }

    fn image(&mut self, api: &Pdfium, index: usize, object: c_int) -> Option<Raster> {
        let page = self.page(api, index)?;
        // SAFETY: буфер належить bitmap і читається до його знищення.
        unsafe {
            let bitmap = (api.FPDFImageObj_GetBitmap)((api.FPDFPage_GetObject)(page, object));
            if bitmap.is_null() {
                return None;
            }
            let [width, height, stride] =
                [api.FPDFBitmap_GetWidth, api.FPDFBitmap_GetHeight, api.FPDFBitmap_GetStride].map(|f| f(bitmap) as usize);
            let bytes = match (api.FPDFBitmap_GetFormat)(bitmap) {
                ffi::BITMAP_GRAY => 1,
                ffi::BITMAP_BGR => 3,
                ffi::BITMAP_BGRX | ffi::BITMAP_BGRA => 4,
                _ => 0,
            };
            let buffer = (api.FPDFBitmap_GetBuffer)(bitmap);
            let raster = (bytes > 0 && width > 0 && height > 0 && !buffer.is_null()).then(|| {
                let channels = if bytes == 1 { 1 } else { 3 };
                let mut data = Vec::with_capacity(width * height * channels);
                for row in std::slice::from_raw_parts(buffer, stride * height).chunks_exact(stride) {
                    match bytes {
                        1 => data.extend_from_slice(&row[..width]),
                        _ => row[..width * bytes].chunks_exact(bytes).for_each(|p| data.extend([p[2], p[1], p[0]])),
                    }
                }
                Raster { width, height, channels, data }
            });
            (api.FPDFBitmap_Destroy)(bitmap);
            raster
        }
    }

    /// Уся сторінка без анотацій: печатки-анотації й поля форм лишаються у файлі окремо.
    fn whole_page(&mut self, api: &Pdfium, index: usize, dpi: f32) -> Option<Raster> {
        let [width, height] = self.sizes[index].map(|v| (v * dpi / 72.0).round().max(1.0) as usize);
        let page = self.page(api, index)?;
        let mut data = vec![255u8; width * height * 3];
        // SAFETY: буфер має рівно width * height * 3 байти й живе довше за bitmap.
        unsafe {
            let (w, h) = (width as c_int, height as c_int);
            let bitmap = (api.FPDFBitmap_CreateEx)(w, h, ffi::BITMAP_BGR, data.as_mut_ptr().cast(), w * 3);
            if bitmap.is_null() {
                return None;
            }
            (api.FPDF_RenderPageBitmap)(bitmap, page, 0, 0, w, h, 0, ffi::FLAG_REVERSE_BYTE_ORDER);
            (api.FPDFBitmap_Destroy)(bitmap);
        }
        Some(Raster { width, height, channels: 3, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use crate::pdf_engine::{PDFIUM_TESTS, page_model::Page};

    const PAGE: [usize; 2] = [300, 420];
    const DPI: usize = 200;

    fn api() -> Pdfium {
        Pdfium::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("libs/pdfium.dll")).unwrap()
    }

    /// PDF з готових тіл об'єктів; перший - каталог, другий - дерево сторінок.
    fn pdf(objects: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"%PDF-1.5\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n", i + 1).bytes());
            out.extend(body);
            out.extend(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).bytes());
        offsets.iter().for_each(|o| out.extend(format!("{o:010} 00000 n \n").bytes()));
        out.extend(format!("trailer<</Size {}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF", offsets.len() + 1).bytes());
        out
    }

    fn stream(head: &str, data: &[u8]) -> Vec<u8> {
        [format!("<<{head}/Length {}>>stream\n", data.len()).as_bytes(), data, b"\nendstream"].concat()
    }

    /// Сторінки: вміст, ресурси (зображення - `/I{n}`) і додаткові ключі. Шрифт - `/F`.
    fn document(pages: &[(&str, &str)], images: &[Vec<u8>]) -> Vec<u8> {
        let [w, h] = PAGE;
        let first = 4 + images.len();
        let kids: String = (0..pages.len()).map(|i| format!("{} 0 R ", first + i * 2)).collect();
        let names: String = (0..images.len()).map(|i| format!("/I{i} {} 0 R", 4 + i)).collect();
        let mut objects = vec![
            b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
            format!("<</Type/Pages/Count {}/Kids[{kids}]/MediaBox[0 0 {w} {h}]/Resources<</Font<</F 3 0 R>>/XObject<<{names}>>>>>>", pages.len()).into(),
            b"<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_vec(),
        ];
        objects.extend_from_slice(images);
        for (i, (content, keys)) in pages.iter().enumerate() {
            objects.push(format!("<</Type/Page/Parent 2 0 R{keys}/Contents {} 0 R>>", first + i * 2 + 1).into());
            objects.push(stream("", content.as_bytes()));
        }
        pdf(&objects)
    }

    fn jpeg(raster: &Raster) -> Vec<u8> {
        let mut data = Vec::new();
        let (w, h) = (raster.width as u16, raster.height as u16);
        jpeg_encoder::Encoder::new(&mut data, 95).encode(&raster.data, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        stream(&format!("/Type/XObject/Subtype/Image/Width {w}/Height {h}/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter/DCTDecode"), &data)
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("pdfws-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, name: &str, data: Vec<u8>) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, data).unwrap();
            path
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open(api: &Pdfium, path: &Path) -> SourceSet {
        SourceSet::open(api, path.into(), None).ok().unwrap()
    }

    fn view(api: &Pdfium, doc: &mut SourceSet, page: usize) -> Raster {
        doc.sources.get_mut(&0).unwrap().whole_page(api, page, DPI as f32).unwrap()
    }

    fn text(api: &Pdfium, doc: &mut SourceSet, page: usize) -> String {
        doc.sources.get_mut(&0).unwrap().text(api, Page::main(page)).text(0..usize::MAX)
    }

    fn run(api: &Pdfium, doc: &mut SourceSet, pages: Pages, goal: Goal, target: &Path) -> Outcome {
        let request = Request { pages, goal, whiten: true, target: target.into(), cancel: Arc::default() };
        let mut shrink = Shrink::new("d".into(), 1, request);
        loop {
            if let Step::Finished(outcome) = shrink.step(api, doc, &|_| {}) {
                return outcome;
            }
        }
    }

    fn noise(seed: &mut u32) -> i32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (*seed >> 24) as i32 % 9 - 4
    }

    /// Аркуш «зі сканера»: сіруватий папір із шумом, темно-сірий текст і синя печатка.
    fn scan(api: &Pdfium, dir: &Dir, seed: u32) -> Raster {
        let lines: String = (0..22)
            .map(|i| format!("BT /F 9 Tf 20 {} Td (Scanned line {i} of page {seed}, sum 18 777.08 UAH, No 157) Tj ET\n", 390 - i * 12))
            .collect();
        let path = dir.write("clean.pdf", document(&[(&lines, "")], &[]));
        let mut doc = open(api, &path);
        let mut page = view(api, &mut doc, 0);
        doc.close(api);
        fs::remove_file(path).unwrap();
        let mut seed = seed;
        let width = page.width;
        for (i, p) in page.data.chunks_exact_mut(3).enumerate() {
            let (x, y) = ((i % width) as f32 - 550.0, (i / width) as f32 - 850.0);
            let ring = (x.hypot(y) - 120.0).abs() < 5.0;
            let shift = noise(&mut seed);
            for (v, (paper, stamp)) in p.iter_mut().zip([(222, 40), (219, 60), (210, 190)]) {
                let base = if ring && *v > 128 { stamp } else { 45 + i32::from(*v) * (paper - 45) / 255 };
                *v = (base + shift) as u8;
            }
        }
        page
    }

    /// Плавні кольори без паперу.
    fn photo() -> Raster {
        let [width, height] = PAGE.map(|v| v * DPI / 72);
        let mut seed = 7;
        let wave = |v: usize, k: f32| ((v as f32 / k).sin() * 90.0 + 128.0) as i32;
        let data = (0..width * height)
            .flat_map(|i| {
                let (x, y, n) = (i % width, i / width, noise(&mut seed));
                [wave(x, 90.0) + n, wave(y, 130.0) + n, wave(x + y, 170.0) + n].map(|v| v.clamp(0, 255) as u8)
            })
            .collect();
        Raster { width, height, channels: 3, data }
    }

    const FULL: &str = "q 300 0 0 420 0 0 cm";

    /// Скан із прихованим текстом, той самий скан іще раз, фото.
    fn scans(api: &Pdfium, dir: &Dir) -> SourceSet {
        let hidden = |i: usize, n: usize| format!("{FULL} /I{i} Do Q BT /F 20 Tf 3 Tr 50 300 Td (hidden {n}) Tj ET");
        let (a, b, c) = (hidden(0, 1), hidden(0, 2), hidden(1, 3));
        let images = [jpeg(&scan(api, dir, 1)), jpeg(&photo())];
        let path = dir.write("Скан.pdf", document(&[(&a, ""), (&b, "/Rotate 90"), (&c, "")], &images));
        open(api, &path)
    }

    fn dark(r: &Raster, limit: u8) -> Vec<bool> {
        r.data.chunks_exact(3).map(|p| p.iter().all(|v| *v < limit)).collect()
    }

    fn share(flags: impl IntoIterator<Item = bool>) -> f32 {
        let (mut hits, mut all) = (0, 0);
        flags.into_iter().for_each(|f| { hits += u32::from(f); all += 1 });
        hits as f32 / all.max(1) as f32
    }

    #[test]
    fn jbig2_is_lossless() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("jbig2"));
        let mut seed = 3u32;
        let mut random = |one_in: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % one_in == 0
        };
        for (width, height) in [(1, 1), (7, 5), (8, 8), (33, 40), (640, 481)] {
            let patterns: [Vec<bool>; 5] = [
                vec![false; width * height],
                vec![true; width * height],
                (0..width * height).map(|_| random(2)).collect(),
                (0..width * height).map(|_| random(40)).collect(),
                (0..width * height).map(|i| i % width / 3 % 2 == 0 && i / width % 11 < 9).collect(),
            ];
            for (n, ink) in patterns.iter().enumerate() {
                let path = dir.write("mask.pdf", compressor::to_pdf(&[compressor::mask_only(ink, width)]));
                let mut doc = open(&api, &path);
                let seen = doc.sources.get_mut(&0).unwrap().image(&api, 0, 0).unwrap();
                assert_eq!((seen.width, seen.height), (width, height));
                let seen: Vec<u8> = seen.data.chunks_exact(seen.channels).map(|p| p[0]).collect();
                // Маска може прийти і прямою, і оберненою, але однаково для всіх точок.
                let same = share(seen.iter().zip(ink).map(|(v, i)| (*v < 128) == *i));
                assert!(same == 1.0 || same == 0.0, "{width}x{height}, візерунок {n}: збіг {same}");
                doc.close(&api);
            }
        }
    }

    #[test]
    fn scan_stays_readable() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("readable"));
        let mut doc = scans(&api, &dir);
        let before = doc.info().file_size;
        let target = dir.0.join("менший.pdf");
        let level = Level { dpi: 120.0, quality: 50, text_dpi: Some(200.0) };
        let outcome = run(&api, &mut doc, main_pages(3), Goal::Level(level), &target);
        let Outcome::Saved { files, oversized: 0 } = outcome else { panic!("{outcome:?}") };
        // Старі зображення не лишилися всередині, спільний аркуш записано один раз.
        assert!(files[0].1 * 5 < before, "{before} -> {}", files[0].1);

        let mut small = open(&api, &target);
        assert_eq!(small.info().sizes, doc.info().sizes);
        for page in 0..3 {
            assert!(text(&api, &mut small, page).contains(&format!("hidden {}", page + 1)));
        }
        for page in 0..2 {
            let (old, new) = (view(&api, &mut doc, page), view(&api, &mut small, page));
            // Кожен штрих на місці: темне лишилося темним, папір став білим.
            let (was, now) = (dark(&old, 90), dark(&new, 150));
            assert!(share(was.iter().copied()) > 0.01);
            let kept = share(was.iter().zip(&now).filter(|(w, _)| **w).map(|(_, n)| *n));
            assert!(kept > 0.97, "сторінка {page}: лишилося {kept} тексту");
            let paper = old.data.chunks_exact(3).zip(new.data.chunks_exact(3)).filter(|(o, _)| o.iter().all(|v| *v > 200));
            let white = share(paper.map(|(_, n)| n.iter().all(|v| *v > 235)));
            assert!(white > 0.97, "сторінка {page}: білого {white}");
            let blue = |r: &Raster| r.data.chunks_exact(3).filter(|p| i32::from(p[2]) - i32::from(p[0]) > 70).count() as f32;
            let ratio = blue(&new) / blue(&old);
            assert!((0.7..1.4).contains(&ratio), "сторінка {page}: печатка {ratio}");
        }
        let (old, new) = (view(&api, &mut doc, 2), view(&api, &mut small, 2));
        let differ: u64 = old.data.iter().zip(&new.data).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        assert!(differ < old.data.len() as u64 * 6, "фото змінилося: {}", differ as f32 / old.data.len() as f32);
        small.close(&api);
        doc.close(&api);
    }

    #[test]
    fn limit_and_parts_are_kept() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("limit"));
        let mut doc = scans(&api, &dir);
        let before = doc.info().file_size;
        // Додані сторінки з іншого файлу стискаються так само.
        let extra: Vec<_> = (10..14).map(|n| jpeg(&scan(&api, &dir, n))).collect();
        let contents: Vec<String> = (0..4).map(|i| format!("{FULL} /I{i} Do Q")).collect();
        let pages: Vec<_> = contents.iter().map(|c| (c.as_str(), "")).collect();
        let extra = dir.write("extra.pdf", document(&pages, &extra));
        let added = [doc.attach_file(&api, 1, &extra).unwrap()];
        let mut pages = main_pages(3).to_vec();
        pages.extend((0..4).map(|index| Page::new(added[0].0, index)));
        let pages: Pages = pages.into();

        // Уже вміщається: копія без змін.
        let same = dir.0.join("same.pdf");
        let outcome = run(&api, &mut doc, main_pages(3), Goal::Limit(before), &same);
        assert!(matches!(outcome, Outcome::Saved { .. }), "{outcome:?}");
        assert_eq!(fs::read(&same).unwrap(), fs::read(dir.0.join("Скан.pdf")).unwrap());

        let Outcome::Forecast(forecast) = run(&api, &mut doc, pages.clone(), Goal::Forecast, Path::new("")) else { panic!() };
        assert!(forecast.high >= forecast.medium && forecast.medium > forecast.small && forecast.small >= forecast.smallest);
        let target = dir.0.join("mail.pdf");
        let limit = forecast.small * 5 / 4;
        let outcome = run(&api, &mut doc, pages.clone(), Goal::Limit(limit), &target);
        let Outcome::Saved { files, .. } = outcome else { panic!("{outcome:?}") };
        let real = fs::metadata(&target).unwrap().len();
        assert!(files[0].1 == real && real <= limit, "{real} > {limit}");
        let small = open(&api, &target);
        assert_eq!(small.info().sizes.len(), 7);
        small.close(&api);

        // Замалий ліміт: одним файлом не вийде, частинами - так.
        fs::remove_file(&target).unwrap();
        let limit = forecast.smallest / 2;
        let outcome = run(&api, &mut doc, pages.clone(), Goal::Limit(limit), &target);
        assert!(matches!(outcome, Outcome::TooLarge { parts: 2..=7 }), "{outcome:?}");
        assert!(!target.exists());
        let outcome = run(&api, &mut doc, pages.clone(), Goal::Parts(limit), &target);
        let Outcome::Saved { files, oversized: 0 } = outcome else { panic!("{outcome:?}") };
        assert!(files.len() > 1 && files[0].0.ends_with("mail_Частина_1.pdf"), "{files:?}");
        let mut count = 0;
        for (path, size) in &files {
            assert!(*size <= limit && fs::metadata(path).unwrap().len() == *size);
            let part = open(&api, path);
            count += part.info().sizes.len();
            part.close(&api);
        }
        assert_eq!(count, 7);

        // Власний файл не перезаписується, скасування нічого не лишає.
        let own = doc.path.clone().unwrap();
        assert!(matches!(run(&api, &mut doc, pages.clone(), Goal::Level(SMALL), &own), Outcome::Failed(_)));
        let cancel = Arc::new(AtomicBool::new(true));
        let request = Request { pages, goal: Goal::Level(SMALL), whiten: true, target: dir.0.join("no.pdf"), cancel };
        let step = Shrink::new("d".into(), 1, request).step(&api, &mut doc, &|_| {});
        assert!(matches!(step, Step::Finished(Outcome::Cancelled)));
        doc.close(&api);
        assert!(dir.names().iter().all(|n| !n.contains(".tmp") && n != "no.pdf"), "{:?}", dir.names());
    }

    /// Перші переглянуті аркуші не схожі на решту: вибір якості однаково той самий, що й за повного перебору.
    #[test]
    fn misleading_samples_do_not_change_the_choice() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("samples"));
        let mut seed = 7;
        let (width, height) = (420, 594);
        // Різні аркуші, щоб кожен був окремим зображенням.
        let mut sheet = |strength: i32| {
            let data = (0..width * height).flat_map(|i| [(120 + (i / 9 % 60) as i32 + noise(&mut seed) * strength / 8).clamp(0, 255) as u8; 3]);
            jpeg(&Raster { width, height, channels: 3, data: data.collect() })
        };
        const COUNT: usize = 20;
        let sampled: Vec<usize> = (0..SAMPLES).map(|i| (2 * i + 1) * COUNT / (2 * SAMPLES)).collect();
        for (name, inside, outside) in [("light", 1, 12), ("heavy", 12, 1)] {
            let images: Vec<_> = (0..COUNT).map(|i| sheet(if sampled.contains(&i) { inside } else { outside })).collect();
            let contents: Vec<String> = (0..COUNT).map(|i| format!("{FULL} /I{i} Do Q")).collect();
            let pages: Vec<_> = contents.iter().map(|c| (c.as_str(), "")).collect();
            let mut doc = open(&api, &dir.write(&format!("{name}.pdf"), document(&pages, &images)));
            let size = doc.info().file_size;
            let mut go = |limit: u64, full: bool| {
                let target = dir.0.join("out.pdf");
                let request =
                    Request { pages: main_pages(COUNT), goal: Goal::Limit(limit), whiten: false, target, cancel: Arc::default() };
                let mut shrink = Shrink::new("d".into(), 1, request);
                shrink.lowest = full.then(|| shrink.levels.len() - 1);
                loop {
                    if let Step::Finished(outcome) = shrink.step(&api, &mut doc, &|_| {}) {
                        break outcome;
                    }
                }
            };
            for part in [2, 4, 6, 9] {
                let (quick, full) = (go(size * part / 10, false), go(size * part / 10, true));
                assert_eq!(format!("{quick:?}"), format!("{full:?}"), "{name} {part}");
            }
            doc.close(&api);
        }
    }

    /// Замір: `PDFWS_BENCH=файл.pdf cargo test --release -- --ignored speed --nocapture`.
    #[test]
    #[ignore = "замір швидкості на власному файлі"]
    fn speed() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("speed"));
        let path = PathBuf::from(std::env::var("PDFWS_BENCH").unwrap());
        for goal in [Goal::Forecast, Goal::Level(MEDIUM), Goal::Level(SMALL), Goal::Parts(3 << 20), Goal::Limit(60 << 20)] {
            let mut doc = open(&api, &path);
            let pages = main_pages(doc.info().sizes.len());
            let request = Request { pages, goal, whiten: true, target: dir.0.join("out.pdf"), cancel: Arc::default() };
            let mut shrink = Shrink::new("d".into(), 1, request);
            let start = Instant::now();
            let (mut found, mut encoded) = (None, None);
            let outcome = loop {
                match shrink.step(&api, &mut doc, &|_| {}) {
                    Step::Continue(p) if p.stage == Stage::Encode => drop(found.get_or_insert(start.elapsed())),
                    Step::Continue(p) if p.stage == Stage::Write => drop(encoded.get_or_insert(start.elapsed())),
                    Step::Continue(_) => {}
                    Step::Finished(outcome) => break outcome,
                }
            };
            let text = format!("{outcome:?}");
            println!("{goal:?}: пошук {found:?}, кодування до {encoded:?}, разом {:?}; {}", start.elapsed(), &text[..text.floor_char_boundary(120)]);
            doc.close(&api);
        }
    }

    #[test]
    fn unusual_decode_arrays_are_noticed() {
        let custom = |text: &str, gap: usize| {
            let data = [vec![b' '; gap], text.as_bytes().to_vec(), vec![b' '; 300]].concat();
            has_custom_decode(|at, buffer| {
                let from = data.len().min(at as usize);
                let n = buffer.len().min(data.len() - from);
                buffer[..n].copy_from_slice(&data[from..from + n]);
                n
            })
        };
        for gap in [0, (4 << 20) - 140, (4 << 20) - 9, (4 << 20) + 5] {
            assert!(custom("<</Decode[1 0]>>", gap) && custom("<</Decode [ 0 1 1 0 0 1 ]>>", gap) && custom("/Decode 12 0 R", gap));
            assert!(!custom("<</Decode[0 1]/DecodeParms[<<>>]>>", gap) && !custom("/Decode [0 1.0 0 1 0 1]", gap));
            assert!(!custom("/DecodeParms<</K -1>>", gap));
        }
    }

    /// Негатив розпаковує PDFium, решту - ми самі; вигляд сторінок однаковий.
    #[test]
    fn inverted_jpeg_keeps_its_look() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("inverted"));
        let page = scan(&api, &dir, 3);
        let negative = Raster { data: page.data.iter().map(|v| 255 - v).collect(), ..page.clone() };
        let mut inverted = jpeg(&negative);
        inverted.splice(2..2, b"/Decode[1 0 1 0 1 0]".iter().copied());
        let content = |i: usize| format!("q 300 0 0 420 0 0 cm /I{i} Do Q");
        let (a, b) = (content(0), content(1));
        let path = dir.write("a.pdf", document(&[(&a, ""), (&b, "")], &[jpeg(&page), inverted]));
        let mut doc = open(&api, &path);
        let target = dir.0.join("b.pdf");
        let outcome = run(&api, &mut doc, main_pages(2), Goal::Level(MEDIUM), &target);
        assert!(matches!(outcome, Outcome::Saved { oversized: 0, .. }), "{outcome:?}");
        let mut small = open(&api, &target);
        for index in 0..2 {
            let (was, now) = (dark(&view(&api, &mut doc, index), 90), dark(&view(&api, &mut small, index), 160));
            let kept = share(was.iter().zip(&now).filter(|(w, _)| **w).map(|(_, n)| *n));
            assert!(kept > 0.95 && share(now) < share(was) * 2.5, "сторінка {index}: лишилося {kept}");
        }
        small.close(&api);
        doc.close(&api);
    }

    #[test]
    fn unusual_images() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (api, dir) = (api(), Dir::new("unusual"));
        let page = scan(&api, &dir, 5);
        let form = |name: &str| stream(&format!("/Type/XObject/Subtype/Form/BBox[0 0 1 1]/Resources<</XObject<</I {name}>>>>"), b"/I Do");
        let images = [jpeg(&page), form("4 0 R")];
        let nested = format!("{FULL} /I1 Do Q BT /F 20 Tf 3 Tr 50 300 Td (nested) Tj ET");
        // Обрізане зображення після заміни показало б приховане.
        let clipped = "q 0 0 150 420 re W n 300 0 0 420 0 0 cm /I0 Do Q";
        let path = dir.write("a.pdf", document(&[(&nested, ""), (&nested, "/Rotate 270"), (clipped, "")], &images));
        let mut doc = open(&api, &path);
        let target = dir.0.join("b.pdf");
        let outcome = run(&api, &mut doc, main_pages(3), Goal::Level(SMALL), &target);
        assert!(matches!(outcome, Outcome::Saved { oversized: 0, .. }), "{outcome:?}");
        let mut small = open(&api, &target);
        assert_eq!(small.info().sizes, doc.info().sizes);
        for index in 0..3 {
            let (old, new) = (view(&api, &mut doc, index), view(&api, &mut small, index));
            let (was, now) = (dark(&old, 90), dark(&new, 160));
            let kept = share(was.iter().zip(&now).filter(|(w, _)| **w).map(|(_, n)| *n));
            assert!(kept > 0.95, "сторінка {index}: лишилося {kept}");
            assert!(share(now) < share(was) * 2.5, "сторінка {index}: зайве чорне");
        }
        assert!(text(&api, &mut small, 1).contains("nested"));
        let hidden = view(&api, &mut small, 2);
        assert!(hidden.data.chunks_exact(hidden.width * 3).all(|row| row[hidden.width * 2..].iter().all(|v| *v == 255)));
        small.close(&api);
        doc.close(&api);
    }
}
