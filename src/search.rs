//! Пошук тексту в документі. Скани розпізнаються лише тоді, коли в них справді щось шукають,
//! а розпізнане лишається в пам'яті, доки документ відкрито.

use crate::{
    look::{self, icons},
    ocr_lasso::pages::workers,
    pdf_engine::{
        page_model::{Page, Pages},
        text_layer::{PageText, PtRect},
    },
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

/// Текст, зведений до вигляду, у якому однакове для читача збігається: без регістру, видів лапок,
/// апострофів і переносів. Кирилиця й латиниця, схожі на вигляд, теж однакові: OCR їх плутає.
#[derive(Debug, Default, PartialEq)]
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

struct Known {
    text: Arc<PageText>,
    folded: Folded,
    scan: Scan,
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
    pub picture: bool,
}

pub enum Answer {
    Close,
    /// Показати місце на сторінці.
    Show { page: usize, rect: PtRect },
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
    paused: bool,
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
            (self.needle, self.listed, self.current, self.paused) = (needle, None, None, false);
        }
    }

    pub fn page_read(&mut self, page: Page, token: u64, text: Arc<PageText>, scan: bool) {
        if token == self.token && self.asked.remove(&page) {
            let scan = if scan { Scan::Waiting } else { Scan::No };
            self.known.insert(page, Known { folded: fold(text.chars()), text, scan });
            self.listed = None;
        }
    }

    pub fn recognized(&mut self, page: Page, token: u64, result: Result<PageText, String>) {
        let Some(known) = self.known.get_mut(&page).filter(|k| token == self.token && k.scan == Scan::Reading) else {
            return;
        };
        known.scan = Scan::Failed;
        if let Ok(text) = result {
            let text = known.text.over(&text);
            *known = Known { folded: fold(text.chars()), text: Arc::new(text), scan: Scan::Done };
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
        for page in known.values_mut().filter(|k| k.scan == Scan::Reading) {
            page.scan = Scan::Waiting;
        }
        (self.known, self.listed) = (known, None);
    }

    /// Нові запити до рушія. Спершу текст усіх сторінок, бо це швидко, потім розпізнавання сканів.
    pub fn requests(&mut self, pages: &Pages) -> Vec<Request> {
        let mut out = Vec::new();
        if !self.active() || self.paused {
            return out;
        }
        let from = self.anchor.min(pages.len());
        let order = || pages[from..].iter().chain(&pages[..from]).copied();
        for page in order() {
            if self.asked.len() >= AHEAD {
                return out;
            }
            if !self.known.contains_key(&page) && self.asked.insert(page) {
                out.push(Request { page, token: self.token, picture: false });
            }
        }
        if !self.asked.is_empty() {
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
                out.push(Request { page, token: self.token, picture: true });
            }
        }
        out
    }

    /// Складає список знайденого, якщо щось змінилося.
    fn update(&mut self, pages: &Pages) {
        if self.listed.as_ref() == Some(pages) {
            return;
        }
        let same = self.listed.is_none();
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
        if self.current.is_none() && !self.hits.is_empty() {
            let next = self.hits.partition_point(|h| h.page < self.anchor);
            self.current = self.hits.get(next).or(self.hits.first()).cloned();
            self.reveal = true;
        }
    }

    fn position(&self) -> Option<usize> {
        let current = self.current.as_ref()?;
        self.hits.iter().position(|h| h == current)
    }

    pub fn step(&mut self, back: bool) {
        let count = self.hits.len();
        if count > 0 {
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
        let from = self.hits.partition_point(|h| h.page < shown.start);
        let visible = self.hits[from..].iter().take_while(|h| h.page < shown.end);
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
    pub fn show(&mut self, ui: &mut Ui, pages: &Pages, at: usize) -> Vec<Answer> {
        let c = look::colors(ui);
        let mut answers = Vec::new();
        if look::panel_title(ui, "Пошук", "Закрити (Esc)") {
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
        let field = egui::TextEdit::singleline(&mut self.query).id(id).hint_text("Слово або фраза");
        let field = ui.add(field.desired_width(f32::INFINITY).margin(egui::Margin::symmetric(9, 6)));
        if std::mem::take(&mut self.focus) {
            field.request_focus();
            select_all(ui, id, self.query.chars().count());
        }
        self.set_query(at);
        self.update(pages);

        let (done, scans) = self.progress(pages);
        let checked = pages.iter().filter(|p| self.known.contains_key(p)).count();
        let finished = checked == pages.len() && done == scans;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let count = self.hits.len();
            let text = match self.position() {
                Some(i) => format!("{} з {count}", i + 1),
                None if self.needle.is_empty() => String::new(),
                None if finished => "Нічого не знайдено".into(),
                None => "Поки нічого".into(),
            };
            ui.label(RichText::new(text).color(if count > 0 { c.text } else { c.weak }));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_enabled_ui(count > 0, |ui| {
                    if look::tool(ui, icons::RIGHT, None, "Наступний (Enter або F3)").clicked() {
                        step = Some(false);
                    }
                    if look::tool(ui, icons::LEFT, None, "Попередній (Shift+Enter або Shift+F3)").clicked() {
                        step = Some(true);
                    }
                });
            });
        });
        if let Some(back) = step {
            self.step(back);
        }

        if self.needle.is_empty() {
            let hint = "Текст сканів розпізнається на цьому комп'ютері, щойно ви почнете шукати. До закриття документа вдруге це робити не доведеться.";
            ui.label(RichText::new(hint).color(c.weak));
        } else if !finished {
            let (text, share) = if checked < pages.len() {
                (format!("Перевірено сторінок: {checked} з {}", pages.len()), checked as f32 / pages.len() as f32)
            } else {
                (format!("Розпізнано сканів: {done} з {scans}"), done as f32 / scans as f32)
            };
            ui.add(egui::ProgressBar::new(share).desired_height(6.0).fill(c.accent));
            ui.horizontal(|ui| {
                ui.label(RichText::new(text).color(c.weak));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(if self.paused { "Продовжити" } else { "Зупинити" }).clicked() {
                        self.paused = !self.paused;
                    }
                });
            });
        }
        let failed = pages.iter().filter_map(|p| self.known.get(p)).filter(|k| k.scan == Scan::Failed).count();
        if failed > 0 && !self.needle.is_empty() {
            ui.colored_label(c.warn.text, format!("Не вдалося розпізнати сторінок: {failed}"));
        }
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
                let page = format!("Сторінка {}", hit.page + 1);
                response.widget_info(|| egui::WidgetInfo::selected(egui::Role::ListItem, true, selected, &page));
                let inner = rect.shrink2(vec2(0.0, 2.0));
                if selected || response.hovered() {
                    ui.painter().rect_filled(inner, 8, if selected { c.accent_soft } else { c.hover });
                }
                let color = if selected { c.accent_text } else { c.weak };
                let at = inner.min + vec2(10.0, 5.0);
                ui.painter().text(at, egui::Align2::LEFT_TOP, page, FontId::proportional(12.0), color);
                let galley = ui.painter().layout_job(snippet(ui, known.text.chars(), &hit.range, inner.width() - 20.0));
                ui.painter().galley(pos2(at.x, at.y + 16.0), galley, c.text);
                if response.clicked() {
                    chosen = Some(hit.clone());
                }
            }
        });
        self.scrolled = shown.state.clamped_offset().y;
        if chosen.is_some() {
            (self.current, self.reveal) = (chosen, true);
        }
    }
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
        assert_eq!(asked.iter().map(|r| (r.page.index, r.picture)).collect::<Vec<_>>(), [(2, false), (3, false), (0, false), (1, false)]);
        assert!(s.requests(&pages).is_empty());
        for (i, text, scan) in [(0, "наказ", false), (1, "", true), (3, "інше", false)] {
            s.page_read(pages[i], 0, page(text), scan);
        }
        // Розпізнаємо лише тоді, коли відомо, скільки сканів є.
        assert!(s.requests(&pages).is_empty());
        s.page_read(pages[2], 0, page(""), true);
        let scans: Vec<_> = s.requests(&pages).into_iter().map(|r| (r.page.index, r.picture)).collect();
        assert_eq!(scans, [(2, true), (1, true)]);
        assert_eq!(s.progress(&pages), (0, 2));

        s.update(&pages);
        assert_eq!((s.hits.len(), s.current.as_ref().unwrap().page), (1, 0));
        s.recognized(pages[2], 0, Ok(PageText::clone(&page("Наказ і ще наказ"))));
        s.recognized(pages[1], 0, Err("ні".into()));
        s.update(&pages);
        // Знайдене раніше лишається поточним, номер змінюється.
        assert_eq!((s.hits.len(), s.position(), s.progress(&pages)), (3, Some(0), (2, 2)));
        s.step(true);
        assert_eq!(s.position(), Some(2));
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

    #[test]
    fn saving_keeps_recognized_text() {
        let old: Pages = [3, 1, 0].map(Page::main).into();
        let mut s = started("слово", 0);
        s.requests(&old);
        for (p, text) in old.iter().zip(["слово", "", "інше"]) {
            s.page_read(*p, 0, page(text), text.is_empty());
        }
        assert_eq!(s.requests(&old).len(), 1);
        s.renumber(&old, false);
        let new = main_pages(3);
        s.update(&new);
        assert_eq!(s.hits, [Hit { page: 0, range: 0..5 }]);
        // Відповідь на старий запит могла б стосуватися вже іншої сторінки.
        s.recognized(new[1], 0, Ok(PageText::clone(&page("слово"))));
        assert_eq!(s.progress(&new), (0, 1));
        assert_eq!(s.requests(&new), [Request { page: new[1], token: 1, picture: true }]);
        // На проштампованій сторінці з'явився новий текст.
        s.renumber(&new, true);
        assert_eq!(s.requests(&new), [Request { page: new[0], token: 2, picture: false }]);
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
        let frame = |s: &mut Search, events: Vec<egui::Event>| {
            let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 600.0)));
            let mut answers = Vec::new();
            let mut output = ctx.run_ui(egui::RawInput { screen_rect, events, ..Default::default() }, |ui| {
                answers = s.show(ui, &pages, 0);
            });
            output.textures_delta.clear();
            answers
        };
        let key = |modifiers| egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers };
        frame(&mut s, vec![]);
        frame(&mut s, vec![]);
        frame(&mut s, vec![egui::Event::Text("наказ".into())]);
        assert_eq!(s.requests(&pages).len(), 2);
        s.page_read(pages[0], 0, page("Наказ перший"), false);
        s.page_read(pages[1], 0, page("Другий наказ"), false);
        assert!(matches!(&frame(&mut s, vec![])[..], [Answer::Show { page: 0, rect: [0.0, 0.0, 40.0, 10.0] }]));
        assert!(frame(&mut s, vec![]).is_empty());
        assert!(matches!(&frame(&mut s, vec![key(Modifiers::NONE)])[..], [Answer::Show { page: 1, .. }]));
        assert!(matches!(&frame(&mut s, vec![key(Modifiers::SHIFT)])[..], [Answer::Show { page: 0, .. }]));
        // Після Enter поле лишається активним: запит можна виправити.
        frame(&mut s, vec![egui::Event::Text("и".into())]);
        assert_eq!((s.query.as_str(), s.hits.len()), ("накази", 0));
    }
}
