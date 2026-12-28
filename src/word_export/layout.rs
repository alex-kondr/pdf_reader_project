//! Розкладка сторінки для Word: з рядків на своїх місцях - абзаци, колонки й таблиці.
//!
//! Рядок PDF нічого не знає про абзац, тому межі абзаців видно лише з того, як рядки стоять:
//! де закінчився попередній, чи є відступ, чи більший проміжок.

use crate::{
    ocr_lasso::sheet::{Align, Sheet, SheetTable, Word, median},
    pdf_engine::{PageSize, text_layer::PtRect},
    text_clean::{clean_line, continue_paragraph, fix_number_sign},
};
use std::ops::Range;

/// Абзац. Місця - у пунктах від лівого краю сторінки, `right` - від правого краю тексту.
#[derive(Clone, Debug, PartialEq)]
pub struct Paragraph {
    pub text: String,
    pub size: f32,
    pub align: Align,
    pub left: f32,
    /// Початок першого рядка.
    pub first: f32,
    pub right: f32,
    /// Місця табуляцій; `true` - текст стоїть ліворуч від місця, а не праворуч.
    pub tabs: Vec<(f32, bool)>,
    /// Порожньо над абзацом, пункти.
    pub before: f32,
    /// Відстань між рядками, 1 - звичайна.
    pub spacing: f32,
    /// Останній рядок доходить до правого краю: абзац може тривати на наступній сторінці.
    pub open: bool,
}

#[derive(Debug, PartialEq)]
pub struct Cell {
    pub row: usize,
    pub col: usize,
    pub rows: usize,
    pub cols: usize,
    pub content: Vec<Paragraph>,
}

#[derive(Debug, PartialEq)]
pub struct Grid {
    /// Межі колонок у пунктах від лівого краю сторінки.
    pub x: Vec<f32>,
    /// Найменша висота рядків; 0 - за вмістом.
    pub heights: Vec<f32>,
    pub cells: Vec<Cell>,
    /// Без ліній: текст, який на сторінці стоїть поруч.
    pub ruled: bool,
    pub before: f32,
}

#[derive(Debug, PartialEq)]
pub enum Block {
    Text(Paragraph),
    Grid(Grid),
}

#[derive(Debug, Default, PartialEq)]
pub struct Leaf {
    pub size: PageSize,
    /// Краї вмісту сторінки.
    pub area: PtRect,
    pub blocks: Vec<Block>,
    /// Сторінка починається посеред абзацу, який уже є на попередній.
    pub joined: bool,
}

/// Рядок сторінки: частини, розділені широкими проміжками.
#[derive(Clone, Debug)]
struct Line {
    parts: Vec<Vec<Word>>,
    rect: PtRect,
    size: f32,
}

fn join(rects: impl Iterator<Item = PtRect>) -> PtRect {
    rects.reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]).unwrap_or_default()
}

fn rect_of(words: &[Word]) -> PtRect {
    join(words.iter().map(|w| w.rect))
}

fn middle(r: &PtRect) -> f32 {
    f32::midpoint(r[1], r[3])
}

/// Висота звичайного рядка відносно кегля.
const LINE: f32 = 1.15;

impl Line {
    fn new(parts: Vec<Vec<Word>>) -> Self {
        let rect = join(parts.iter().map(|p| rect_of(p)));
        let size = median(parts.iter().flatten().flat_map(|w| std::iter::repeat_n(w.size, w.text.chars().count())).collect());
        Self { parts, rect, size }
    }

    fn text(&self) -> String {
        self.parts.iter().map(|p| clean_line(&words_text(p))).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\t")
    }

    /// Верх і низ рядка, яким його покаже Word. Літери скану нижчі за рядок, тому рахуємо від середини.
    fn edges(&self) -> [f32; 2] {
        [-0.5, 0.5].map(|side| middle(&self.rect) + side * LINE * self.size)
    }

    fn first_word(&self) -> f32 {
        self.parts[0][0].rect[2] - self.parts[0][0].rect[0]
    }
}

/// Слова через пробіл; великий проміжок - через два: так видно межу слів у «З А Я В А  П Р О».
fn words_text(words: &[Word]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            let gap = w.rect[0] - words[i - 1].rect[2];
            out += if gap > w.size { "  " } else { " " };
        }
        out += &w.text;
    }
    out
}

/// Ділить рядок на частини там, де проміжок завеликий для пробілу.
fn split(mut words: Vec<Word>) -> Vec<Vec<Word>> {
    let gaps: Vec<f32> = words.windows(2).map(|w| w[1].rect[0] - w[0].rect[2]).collect();
    // У розтягнутому на всю ширину рядку великі всі пробіли, а не один.
    let mut sorted = gaps.clone();
    sorted.sort_by(f32::total_cmp);
    let usual = if gaps.len() >= 3 { sorted[(gaps.len() - 1) / 2] } else { 0.0 };
    let mut parts = Vec::new();
    for i in (0..gaps.len()).rev() {
        if gaps[i] > (words[i].size * 1.8).max(usual * 3.0) {
            parts.push(words.split_off(i + 1));
        }
    }
    parts.push(words);
    parts.reverse();
    parts
}

/// Збирає рядки сторінки з частин, які стоять на одному рівні.
fn rows(parts: Vec<Vec<Word>>) -> Vec<Line> {
    let mut parts: Vec<Vec<Word>> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    parts.sort_by(|a, b| a[0].rect[0].total_cmp(&b[0].rect[0]));
    let mut rows: Vec<Vec<Vec<Word>>> = Vec::new();
    for part in parts {
        let first = part[0].rect;
        // Рядок скану буває трохи похилим, тому порівнюємо сусідні слова, а не весь рядок.
        let row = rows.iter_mut().filter_map(|row| {
            let last = row.last()?.last()?.rect;
            let height = (first[3] - first[1]).min(last[3] - last[1]);
            let overlap = first[3].min(last[3]) - first[1].max(last[1]);
            (overlap > height * 0.5 && first[0] > last[2] - height).then_some((overlap, row))
        });
        match row.max_by(|a, b| a.0.total_cmp(&b.0)) {
            Some((_, row)) => row.push(part),
            None => rows.push(vec![part]),
        }
    }
    let mut lines: Vec<Line> = rows.into_iter().map(|row| Line::new(split(row.into_iter().flatten().collect()))).collect();
    lines.sort_by(|a, b| middle(&a.rect).total_cmp(&middle(&b.rect)));
    lines
}

/// Порожні смуги, які ділять рядки по вертикалі на колонки.
fn gutters(lines: &[Line]) -> Vec<[f32; 2]> {
    let mut spans: Vec<[f32; 2]> = lines.iter().flat_map(|l| l.parts.iter().map(|p| rect_of(p))).map(|r| [r[0], r[2]]).collect();
    spans.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let width = lines.iter().map(|l| l.size).fold(0.0, f32::max).max(8.0);
    let (mut out, mut end) = (Vec::new(), f32::MAX);
    for [x0, x1] in spans {
        if x0 - end > width {
            out.push([end, x0]);
        }
        end = if end == f32::MAX { x1 } else { end.max(x1) };
    }
    out
}

/// Скільки рядків від першого стоять колонками поруч, і де проміжки між колонками.
fn columns(lines: &[Line]) -> Option<(usize, Vec<f32>)> {
    let mut found = None;
    for n in 2..=lines.len() {
        // Великий проміжок закінчує колонки: далі вже інша частина сторінки.
        let (above, line) = (&lines[n - 2], &lines[n - 1]);
        let space = line.edges()[0] - above.edges()[1];
        if space > above.size * 1.8 {
            break;
        }
        // Після порожнього рядка колонка триває, лише якщо рядок починається там само, де й попередні.
        // Інакше це вже заголовок під ними.
        let start = line.rect[0];
        let familiar = lines[..n - 1].iter().flat_map(|l| &l.parts).any(|p| (p[0].rect[0] - start).abs() < line.size);
        if space > above.size * 0.6 && line.parts.len() == 1 && !familiar {
            break;
        }
        let gaps = gutters(&lines[..n]);
        if gaps.is_empty() {
            if n > 2 {
                break;
            }
            continue;
        }
        found = Some((n, gaps));
    }
    let (n, gaps) = found?;
    let lines = &lines[..n];
    let mut cuts: Vec<f32> = gaps.iter().map(|g| f32::midpoint(g[0], g[1])).collect();
    // У кожній колонці має бути щонайменше два рядки.
    loop {
        let counts: Vec<usize> = sides(&cuts).map(|s| lines.iter().filter(|l| l.parts.iter().any(|p| within(p, &s))).count()).collect();
        let Some(thin) = counts.iter().position(|c| *c < 2) else { break };
        if cuts.is_empty() {
            return None;
        }
        cuts.remove(thin.min(cuts.len() - 1));
    }
    if cuts.is_empty() {
        return None;
    }
    // Рядки, де заповнено кожну колонку, - це перелік («посада - ім'я»), і рядками він читається краще.
    let full = lines.iter().filter(|l| sides(&cuts).all(|s| l.parts.iter().any(|p| within(p, &s)))).count();
    let filled = sides(&cuts).all(|s| {
        let widths: Vec<f32> = lines.iter().flat_map(|l| &l.parts).filter(|p| within(p, &s)).map(|p| rect_of(p)).map(|r| r[2] - r[0]).collect();
        let widest = widths.iter().copied().fold(0.0, f32::max);
        widths.len() >= 5 && widths.iter().filter(|w| **w > widest * 0.75).count() * 3 >= widths.len() * 2
    });
    (filled || full * 5 < n * 4).then_some((n, cuts))
}

fn sides(cuts: &[f32]) -> impl Iterator<Item = Range<f32>> + '_ {
    (0..=cuts.len()).map(|i| i.checked_sub(1).map_or(f32::MIN, |i| cuts[i])..cuts.get(i).copied().unwrap_or(f32::MAX))
}

fn within(words: &[Word], side: &Range<f32>) -> bool {
    let r = rect_of(words);
    side.contains(&f32::midpoint(r[0], r[2]))
}

/// Чи починається рядок із позначки пункту: «1.», «2)», «-», «•».
fn is_item(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or_default();
    let number = word.trim_end_matches(['.', ')']);
    let numbered = number.len() < word.len() && number.chars().count() <= 8;
    matches!(word, "-" | "–" | "—" | "•" | "·" | "") && text.contains(' ')
        || numbered && number.split('.').all(|n| !n.is_empty() && n.len() <= 3 && n.chars().all(|c| c.is_ascii_digit()))
}

/// Збирає абзаци з рядків, що стоять один під одним між `left` і `right`.
fn paragraphs(lines: &[Line], [left, right]: [f32; 2], mut top: f32) -> Vec<Paragraph> {
    let width = (right - left).max(1.0);
    let centered = |l: &Line| {
        let (a, b) = (l.rect[0] - left, right - l.rect[2]);
        l.parts.len() == 1 && a > width * 0.06 && b > width * 0.06 && (a - b).abs() < width * 0.04
    };
    let pitch = median(lines.windows(2).map(|w| middle(&w[1].rect) - middle(&w[0].rect)).filter(|p| *p > 0.0).collect());
    let mut out: Vec<Paragraph> = Vec::new();
    let mut from = 0;
    while from < lines.len() {
        let first = &lines[from];
        // Адресат праворуч угорі: у нього власний лівий край, а правий - там, де закінчується найдовший рядок.
        let aside = |l: &Line| l.rect[0] > left + width * 0.3;
        let mut edge = right;
        if first.parts.len() == 1 && !centered(first) && aside(first) {
            let same = lines[from..].iter().take_while(|l| (l.rect[0] - first.rect[0]).abs() < first.size && l.parts.len() == 1);
            edge = same.map(|l| l.rect[2]).fold(0.0, f32::max);
        }
        let mut to = from + 1;
        while to < lines.len() && continues(&lines[from..to], &lines[to], [left, edge], pitch, &centered) {
            to += 1;
        }
        let group = &lines[from..to];
        out.push(paragraph(group, [left, right], edge, centered(first), top));
        top = group[group.len() - 1].edges()[1];
        from = to;
    }
    out
}

/// Чи належить рядок `next` до абзацу з рядків `above`.
fn continues(above: &[Line], next: &Line, [left, right]: [f32; 2], pitch: f32, centered: &impl Fn(&Line) -> bool) -> bool {
    let (first, last) = (&above[0], &above[above.len() - 1]);
    let size = last.size.max(1.0);
    let step = middle(&next.rect) - middle(&last.rect);
    if last.parts.len() > 1 || next.parts.len() > 1 || (next.size - size).abs() > size * 0.2 {
        return false;
    }
    // Відстань між рядками абзацу однакова, а перед новим абзацом буває більша.
    let usual = if above.len() > 1 { (middle(&last.rect) - middle(&first.rect)) / (above.len() - 1) as f32 } else { pitch.min(size * 2.2) };
    if step > usual * 1.3 + 1.0 || step > size * 3.0 {
        return false;
    }
    if centered(last) != centered(next) && centered(first) {
        return false;
    }
    // Якби перше слово вміщалося в попередній рядок, його б не перенесли.
    let space = size * 0.3;
    if last.rect[2] + space + next.first_word() < right - size * 0.6 {
        return false;
    }
    if centered(last) && centered(next) {
        return true;
    }
    let text = next.text();
    let indent = next.rect[0] - if above.len() > 1 { last.rect[0] } else { left };
    let ended = last.text().ends_with(['.', ':', ';', '!', '?']);
    if is_item(&text) && (ended || indent > size * 0.5) {
        return false;
    }
    // Новий рядок з відступом - новий абзац; виступ буває лише в пункту переліку.
    let hanging = above.len() == 1 && is_item(&first.text());
    indent < size || hanging || above.len() == 1 && (next.rect[0] - first.rect[0]).abs() < size * 0.5
}

fn paragraph(lines: &[Line], [left, right]: [f32; 2], edge: f32, centered: bool, top: f32) -> Paragraph {
    let (first, last) = (&lines[0], &lines[lines.len() - 1]);
    let size = median(lines.iter().map(|l| l.size).collect());
    let mut text = String::new();
    for line in lines {
        continue_paragraph(&mut text, &line.text());
    }
    let text = fix_number_sign(&text).replace(['\u{2}', '\u{ad}'], "-");
    let near = size * 0.7;
    let rest = lines[1..].iter().map(|l| l.rect[0]).fold(f32::MAX, f32::min);
    let snap = |x: f32| if (x - left).abs() < near { left } else { x };
    let body = &lines[..lines.len() - 1];
    let even = body.len() > 1 && body.iter().all(|l| (edge - l.rect[2]).abs() < near) || body.len() == 1 && (edge - first.rect[2]).abs() < near * 0.4;
    let one_line = lines.len() == 1;
    let align = if centered {
        Align::Center
    } else if one_line && first.parts.len() == 1 && first.rect[0] > left + (right - left) * 0.3 && (right - first.rect[2]).abs() < near {
        Align::Right
    } else if even {
        Align::Both
    } else {
        Align::Left
    };
    let start = snap(first.rect[0]);
    // Один рядок із невеликим відступом - це звичайний абзац, а не зсунутий увесь.
    let indented = one_line && start - left < (right - left) * 0.2;
    let (left, start) = match align {
        Align::Center | Align::Right => (left, left),
        _ if one_line && indented => (left, start),
        _ if one_line => (start, start),
        _ => (snap(rest), start),
    };
    let tabs = first.parts[1..].iter().map(|p| rect_of(p)).map(|r| if (right - r[2]).abs() < near { (r[2], true) } else { (r[0], false) });
    let pitch = if one_line { 0.0 } else { (middle(&last.rect) - middle(&first.rect)) / (lines.len() - 1) as f32 };
    let gap = first.edges()[0] - top;
    // Рядки, що стоять тісніше за звичайне, так і лишаємо: інакше сторінка не вміститься на аркуш.
    let spacing = if one_line { 1.0 + gap.min(0.0) / (size * LINE) } else { pitch / (size * LINE) }.clamp(0.85, 2.5);
    // Додаткову відстань Word лишає і над першим рядком.
    let before = gap - (spacing - 1.0).max(0.0) * size * LINE;
    Paragraph {
        text,
        size,
        align,
        left,
        first: start,
        right: if edge < right && align != Align::Right { (right - edge - size).max(0.0) } else { 0.0 },
        tabs: tabs.collect(),
        before: if before < size * 0.15 { 0.0 } else { before },
        spacing,
        open: align != Align::Center && first.parts.len() == 1 && right - last.rect[2] < (right - left) * 0.12,
    }
}

/// Кегль, яким набрано більшість літер.
pub fn body_size(lines: &[Vec<Word>]) -> f32 {
    median(lines.iter().flatten().flat_map(|w| std::iter::repeat_n(w.size, w.text.chars().count())).collect())
}

/// Кегль тексту сторінки: дрібні розбіжності - це похибка, а не інший шрифт.
fn even_sizes(lines: &mut [Vec<Word>], usual: f32) {
    let body = body_size(lines);
    if body <= 0.0 {
        return;
    }
    // Сторінки одного документа набрано однаково, хоч на скані вони й виходять трохи різними.
    let common = if (body - usual).abs() < usual * 0.12 { usual.round() } else { body.round() };
    for w in lines.iter_mut().flatten() {
        w.size = if (w.size - body).abs() < body * 0.12 { common } else { (w.size * 2.0).round() / 2.0 }.clamp(4.0, 96.0);
    }
}

/// Номер сторінки у Word свій, а посеред тексту він лише заважає.
fn drop_page_number(lines: &mut Vec<Line>, height: f32, number: usize) {
    let is_number = |l: &Line| {
        let text = l.text();
        let edge = l.rect[3] < height * 0.1 || l.rect[1] > height * 0.9;
        edge && text.trim_matches(|c: char| "-–— ".contains(c)) == number.to_string()
    };
    if lines.len() > 1 {
        if lines.last().is_some_and(is_number) {
            lines.pop();
        } else if is_number(&lines[0]) {
            lines.remove(0);
        }
    }
}

/// `usual` - кегль більшості сторінок, `number` - номер сторінки, якщо їх у документі кілька.
pub fn arrange(mut sheet: Sheet, usual: f32, number: Option<usize>) -> Leaf {
    even_sizes(&mut sheet.lines, usual);
    let body = median(sheet.lines.iter().flatten().map(|w| w.size).collect());
    let mut lines = rows(sheet.lines);
    if let Some(number) = number {
        drop_page_number(&mut lines, sheet.size[1], number);
    }
    let text = join(lines.iter().map(|l| l.rect));
    let area = join(lines.iter().map(|l| l.rect).chain(sheet.tables.iter().map(|t| [t.x[0], t.y[0], t.x[t.x.len() - 1], t.y[t.y.len() - 1]])));
    let mut leaf = Leaf { size: sheet.size, area, blocks: Vec::new(), joined: false };
    let mut top = area[1];
    for table in sheet.tables {
        let above = lines.iter().take_while(|l| middle(&l.rect) < table.y[0]).count();
        let above: Vec<Line> = lines.drain(..above).collect();
        flow(&above, text, &mut top, &mut leaf.blocks);
        let bottom = table.y[table.y.len() - 1];
        leaf.blocks.push(Block::Grid(grid(table, body, top)));
        top = bottom;
    }
    flow(&lines, text, &mut top, &mut leaf.blocks);
    // Таблиця буває ширшою за текст, а поля сторінки спільні.
    let beyond = (area[2] - text[2]).max(0.0);
    for block in &mut leaf.blocks {
        if let Block::Text(p) = block {
            p.right += beyond;
        }
    }
    leaf
}

/// Текст без таблиць: абзаци й колонки.
fn flow(lines: &[Line], area: PtRect, top: &mut f32, out: &mut Vec<Block>) {
    let (mut from, mut plain) = (0, 0);
    let add = |range: Range<usize>, top: &mut f32, out: &mut Vec<Block>| {
        if let Some(last) = lines[range.clone()].last() {
            out.extend(paragraphs(&lines[range], [area[0], area[2]], *top).into_iter().map(Block::Text));
            *top = last.edges()[1];
        }
    };
    while from < lines.len() {
        let Some((n, cuts)) = columns(&lines[from..]) else {
            from += 1;
            continue;
        };
        add(plain..from, top, out);
        let group = &lines[from..from + n];
        let rect = join(group.iter().map(|l| l.rect));
        let mut x = vec![area[0]];
        x.extend(&cuts);
        x.push(area[2].max(rect[2]));
        let cells = sides(&cuts).enumerate().map(|(col, side)| {
            let own = group.iter().map(|l| l.parts.iter().filter(|p| within(p, &side)).cloned().collect::<Vec<_>>());
            let own: Vec<Line> = own.filter(|p| !p.is_empty()).map(Line::new).collect();
            let edges = join(own.iter().map(|l| l.rect));
            Cell { row: 0, col, rows: 1, cols: 1, content: paragraphs(&own, [edges[0], edges[2]], rect[1]) }
        });
        let grid = Grid { x, heights: vec![0.0], cells: cells.collect(), ruled: false, before: (rect[1] - *top).max(0.0) };
        out.push(Block::Grid(grid));
        *top = rect[3];
        from += n;
        plain = from;
    }
    add(plain..from, top, out);
}

fn grid(table: SheetTable, body: f32, top: f32) -> Grid {
    let size = if table.size > 0.0 { table.size } else if body > 0.0 { body } else { 11.0 };
    let size = if (size - body).abs() < body * 0.12 { body } else { size.round().clamp(5.0, 40.0) };
    let cells = table.cells.into_iter().map(|c| {
        let left = table.x[c.col];
        let paragraph = Paragraph {
            text: c.text,
            size,
            align: c.align,
            left,
            first: left,
            right: 0.0,
            tabs: Vec::new(),
            before: 0.0,
            spacing: 1.0,
            open: false,
        };
        Cell { row: c.row, col: c.col, rows: c.rows, cols: c.cols, content: vec![paragraph] }
    });
    Grid {
        cells: cells.collect(),
        // Word додає до висоти рядка свої поля, тому беремо трохи менше.
        heights: table.y.windows(2).map(|y| (y[1] - y[0]) * 0.95).collect(),
        before: (table.y[0] - top).max(0.0),
        x: table.x,
        ruled: true,
    }
}

/// Продовжує останній абзац попередньої сторінки першим абзацом цієї, якщо це одне речення.
pub fn continue_leaf(previous: &mut Leaf, next: &mut Leaf) -> bool {
    let (Some(Block::Text(end)), Some(Block::Text(start))) = (previous.blocks.last_mut(), next.blocks.first()) else { return false };
    let unfinished = end.open && !end.text.ends_with(['.', '!', '?', ':', ';']) && end.tabs.is_empty() && start.tabs.is_empty();
    let goes_on = start.text.starts_with(|c: char| c.is_lowercase()) && !is_item(&start.text) && start.align != Align::Center;
    if previous.size != next.size || !unfinished || !goes_on || (start.size - end.size).abs() > 1.0 {
        return false;
    }
    continue_paragraph(&mut end.text, &start.text);
    end.open = start.open;
    next.blocks.remove(0);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Рядок тексту кеглем 12: літера завширшки 6 пунктів.
    fn line(text: &str, x: f32, y: f32) -> Vec<Word> {
        let mut at = x;
        text.split(' ')
            .map(|w| {
                let width = w.chars().count() as f32 * 6.0;
                let word = Word { text: w.into(), rect: [at, y, at + width, y + 13.0], size: 12.0 };
                at += width + 3.0;
                word
            })
            .collect()
    }

    fn leaf(lines: Vec<Vec<Word>>) -> Leaf {
        arrange(Sheet { size: [595.0, 842.0], lines, tables: Vec::new() }, 12.0, Some(1))
    }

    fn texts(leaf: &Leaf) -> Vec<&str> {
        leaf.blocks.iter().map(|b| if let Block::Text(p) = b { p.text.as_str() } else { "[таблиця]" }).collect()
    }

    #[test]
    fn wrapped_lines_become_paragraphs() {
        let long = "слово слово слово слово слово слово слово слово слово слово слово слово сло-";
        let page = leaf(vec![
            line("НАКАЗ", 270.0, 60.0),
            line(&format!("Перше {}", &long[..long.len() - 14]), 90.0, 100.0),
            line(long, 57.0, 115.0),
            line("во закінчення першого.", 57.0, 130.0),
            line("Друге речення коротке.", 90.0, 145.0),
            line("1. Пункт переліку.", 57.0, 160.0),
            line("2. Інший пункт.", 57.0, 175.0),
            line("1", 290.0, 800.0),
        ]);
        let found = texts(&page);
        assert_eq!(found.len(), 5, "{found:#?}");
        assert_eq!(found[0], "НАКАЗ");
        assert!(found[1].starts_with("Перше слово") && found[1].ends_with("слово слово закінчення першого."), "{found:#?}");
        assert_eq!(found[2..], ["Друге речення коротке.", "1. Пункт переліку.", "2. Інший пункт."]);
        let Block::Text(title) = &page.blocks[0] else { panic!() };
        let Block::Text(body) = &page.blocks[1] else { panic!() };
        assert_eq!((title.align, body.left, body.first), (Align::Center, 57.0, 90.0));
        assert!((body.before - 25.0).abs() < 1.0 && (1.0..1.2).contains(&body.spacing));
    }

    #[test]
    fn signature_line_keeps_its_places() {
        let mut signature = line("Директор", 57.0, 100.0);
        signature.extend(line("Ірина КОВАЛЬ", 420.0, 100.0));
        let mut second = line("Бухгалтер", 57.0, 130.0);
        second.extend(line("Олег ШЕВЧУК", 420.0, 130.0));
        let page = leaf(vec![signature, second]);
        assert_eq!(texts(&page), ["Директор\tІрина КОВАЛЬ", "Бухгалтер\tОлег ШЕВЧУК"]);
        let Block::Text(p) = &page.blocks[0] else { panic!() };
        assert_eq!(p.tabs.len(), 1);
    }

    #[test]
    fn letterhead_and_addressee_stay_side_by_side() {
        let mut lines = Vec::new();
        for (i, text) in ["ТОВ «Приклад»", "вул. Садова, 1", "м. Київ"].iter().enumerate() {
            lines.push(line(text, 57.0, 60.0 + 22.0 * i as f32));
        }
        for (i, text) in ["Начальнику відділу", "кадрового забезпечення", "Петренку Олегу", "Івановичу", "вул. Лісова, 5"].iter().enumerate() {
            lines.push(line(text, 340.0, 53.0 + 14.0 * i as f32));
        }
        let long = "слово слово слово слово слово слово слово слово слово слово слово слово";
        lines.push(line(long, 57.0, 180.0));
        lines.push(line("кінець.", 57.0, 195.0));
        let page = leaf(lines);
        let [Block::Grid(grid), Block::Text(body)] = &page.blocks[..] else { panic!("{:#?}", page.blocks) };
        assert!(!grid.ruled && grid.cells.len() == 2);
        let column = |i: usize| grid.cells[i].content.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join(" ");
        assert_eq!(column(0), "ТОВ «Приклад» вул. Садова, 1 м. Київ");
        assert!(column(1).starts_with("Начальнику відділу кадрового") && column(1).ends_with("вул. Лісова, 5"));
        assert!(body.text.ends_with("слово кінець."));
    }

    #[test]
    fn sentence_goes_on_across_pages() {
        let long = "слово слово слово слово слово слово слово слово слово слово слово слово";
        let mut one = leaf(vec![line(long, 57.0, 700.0), line(long, 57.0, 715.0)]);
        let mut two = leaf(vec![line("триває далі.", 57.0, 60.0), line("Нове речення.", 57.0, 100.0)]);
        assert!(continue_leaf(&mut one, &mut two));
        assert!(texts(&one)[0].ends_with("слово триває далі.") && texts(&two) == ["Нове речення."]);
        assert!(!continue_leaf(&mut one, &mut two));
    }

    #[test]
    fn list_marks() {
        for (text, item) in [("1. Так", true), ("1.2.3) Так", true), ("- так", true), ("24.12.2026 року", false), ("слово", false), ("-", false)] {
            assert_eq!(is_item(text), item, "{text}");
        }
    }
}
