//! Пошук таблиці на знімку: лінії -> сітка -> комірки (з об'єднаннями) -> HTML для Word.
//!
//! Таблиці без ліній діляться за порожніми смугами, але лише на пряме прохання користувача.

use super::Gray;
use crate::pdf_engine::text_layer::PtRect;
use std::ops::Range;

/// Прямокутник `[x0, y0, x1, y1]` у пікселях.
type Rect = [usize; 4];

#[derive(Debug, PartialEq)]
pub struct Cell {
    pub row: usize,
    pub col: usize,
    pub rows: usize,
    pub cols: usize,
    pub rect: Rect,
}

pub struct Table {
    /// Межі колонок і рядків у пікселях.
    pub x: Vec<usize>,
    pub y: Vec<usize>,
    /// Зліва направо, згори вниз.
    pub cells: Vec<Cell>,
}

pub enum Block {
    /// Рядки пікселів над, під або між таблицями.
    Text(Range<usize>),
    Table(Table),
}

/// Пряма лінія майже вздовж осі. `along` - уздовж неї, `across` - упоперек.
#[derive(Clone, Debug)]
struct Segment {
    along: [usize; 2],
    across: [usize; 2],
    /// Положення на початку й у кінці: різниця дає перекіс скану.
    ends: [f32; 2],
}

impl Segment {
    fn len(&self) -> usize {
        self.along[1] - self.along[0]
    }

    fn center(&self) -> f32 {
        (self.ends[0] + self.ends[1]) / 2.0
    }
}

/// Розкреслені таблиці. Стирає їхні лінії та за потреби вирівнює перекошений знімок
/// (тоді повертає `true`: координати вже не збігаються з оригіналом).
pub fn ruled(image: &mut Gray) -> (Vec<Block>, bool) {
    let mut lines = find_lines(image);
    let slope = skew(&lines[0], image.dpi);
    let turned = !tables(&lines, image.dpi).is_empty() && slope.abs() * image.width as f32 > 3.0;
    if turned {
        *image = straighten(image, slope);
        lines = find_lines(image);
    }
    let mut found = tables(&lines, image.dpi);
    // Більша таблиця важливіша; решта не має перекривати її по висоті.
    found.sort_by_key(|(t, _)| std::cmp::Reverse((t.x[t.x.len() - 1] - t.x[0]) * (t.y[t.y.len() - 1] - t.y[0])));
    let mut accepted: Vec<(Table, [Vec<Segment>; 2])> = Vec::new();
    for (table, segments) in found {
        let (top, bottom) = (table.y[0], table.y[table.y.len() - 1]);
        if accepted.iter().all(|(t, _)| bottom <= t.y[0] || top >= t.y[t.y.len() - 1]) {
            accepted.push((table, segments));
        }
    }
    accepted.sort_by_key(|(t, _)| t.y[0]);

    let (mut blocks, mut from) = (Vec::new(), 0);
    for (table, [horizontal, vertical]) in accepted {
        for s in &horizontal {
            erase(image, [s.along[0], s.across[0], s.along[1], s.across[1]]);
        }
        for s in &vertical {
            erase(image, [s.across[0], s.along[0], s.across[1], s.along[1]]);
        }
        blocks.push(Block::Text(from..table.y[0]));
        from = table.y[table.y.len() - 1];
        blocks.push(Block::Table(table));
    }
    if !blocks.is_empty() {
        blocks.push(Block::Text(from..image.height));
    }
    (blocks, turned)
}

fn erase(image: &mut Gray, [x0, y0, x1, y1]: Rect) {
    // Згладжений край лінії світліший за саму лінію, тому беремо із запасом.
    let (x, y) = (x0.saturating_sub(2)..(x1 + 2).min(image.width), y0.saturating_sub(2)..(y1 + 2).min(image.height));
    for row in y {
        image.pixels[row * image.width + x.start..row * image.width + x.end].fill(255);
    }
}

/// Горизонтальні й вертикальні лінії.
fn find_lines(image: &Gray) -> [Vec<Segment>; 2] {
    let (w, h) = (image.width, image.height);
    let mut turned = vec![0; w * h];
    for y in 0..h {
        for x in 0..w {
            turned[x * h + y] = image.pixels[y * w + x];
        }
    }
    [segments(&image.pixels, w, h, image.dpi), segments(&turned, h, w, image.dpi)]
}

/// Лінія - темний гребінь: по обидва боки від неї світліше. Тому суцільна заливка
/// шапки таблиці лінією не вважається, а бліда рамка вважається.
fn segments(pixels: &[u8], w: usize, h: usize, dpi: u32) -> Vec<Segment> {
    const CONTRAST: i32 = 40;
    let dpi = dpi as usize;
    let (reach, min_run, bridge) = ((dpi / 25).max(2), (dpi / 6).max(8), dpi / 50);
    struct Run {
        x: [usize; 2],
        y: usize,
        group: usize,
    }
    let mut runs: Vec<Run> = Vec::new();
    let mut parent: Vec<usize> = Vec::new();
    let mut previous = 0..0;
    for y in 0..h {
        let row = &pixels[y * w..(y + 1) * w];
        let beside = |x: usize, dy: isize| match y.checked_add_signed(dy) {
            Some(y) if y < h => i32::from(pixels[y * w + x]),
            _ => 255,
        };
        let start = runs.len();
        let mut run: Option<[usize; 2]> = None;
        let mut flush = |run: Option<[usize; 2]>, runs: &mut Vec<Run>| {
            let Some(x) = run.filter(|r| r[1] - r[0] >= min_run) else { return };
            let group = parent.len();
            parent.push(group);
            for other in &runs[previous.clone()] {
                if other.x[0] <= x[1] + bridge && x[0] <= other.x[1] + bridge {
                    let (a, b) = (root(&mut parent, other.group), root(&mut parent, group));
                    parent[b] = a;
                }
            }
            runs.push(Run { x, y, group });
        };
        for (x, p) in row.iter().enumerate() {
            let p = i32::from(*p);
            let ridge = p < 215 && beside(x, -(reach as isize)).min(beside(x, reach as isize)) - p > CONTRAST;
            if ridge {
                run = match run {
                    Some([a, b]) if x - b <= bridge => Some([a, x + 1]),
                    other => {
                        flush(other, &mut runs);
                        Some([x, x + 1])
                    }
                };
            }
        }
        flush(run, &mut runs);
        previous = start..runs.len();
    }

    let mut groups: std::collections::BTreeMap<usize, Vec<&Run>> = std::collections::BTreeMap::new();
    for run in &runs {
        groups.entry(root(&mut parent, run.group)).or_default().push(run);
    }
    let mut out = Vec::new();
    for runs in groups.values() {
        let along = [runs.iter().map(|r| r.x[0]).min().unwrap_or(0), runs.iter().map(|r| r.x[1]).max().unwrap_or(0)];
        let across = [runs[0].y, runs[runs.len() - 1].y + 1];
        let area: usize = runs.iter().map(|r| r.x[1] - r.x[0]).sum();
        // Середнє положення рядків, що доходять до кожного з кінців.
        let end = |near: &dyn Fn(&Run) -> bool| {
            let at: Vec<f32> = runs.iter().filter(|r| near(r)).map(|r| r.y as f32 + 0.5).collect();
            at.iter().sum::<f32>() / at.len().max(1) as f32
        };
        let slack = min_run / 2;
        let ends = [end(&|r| r.x[0] <= along[0] + slack), end(&|r| r.x[1] + slack >= along[1])];
        if area / (along[1] - along[0]) <= dpi / 18 {
            out.push(Segment { along, across, ends });
        }
    }
    out
}

fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// Нахил довгих горизонтальних ліній: медіана, зважена на довжину.
fn skew(horizontal: &[Segment], dpi: u32) -> f32 {
    let mut slopes: Vec<(f32, usize)> = horizontal
        .iter()
        .filter(|s| s.len() >= dpi as usize)
        .map(|s| ((s.ends[1] - s.ends[0]) / s.len() as f32, s.len()))
        .collect();
    slopes.sort_by(|a, b| a.0.total_cmp(&b.0));
    let half = slopes.iter().map(|s| s.1).sum::<usize>() / 2;
    let mut sum = 0;
    slopes.iter().find(|s| {
        sum += s.1;
        sum > half
    }).map_or(0.0, |s| s.0)
}

/// Поворот навколо центра з білінійною інтерполяцією.
fn straighten(image: &Gray, slope: f32) -> Gray {
    let (w, h) = (image.width, image.height);
    let (sin, cos) = slope.atan().sin_cos();
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let mut pixels = vec![255; w * h];
    for (i, out) in pixels.iter_mut().enumerate() {
        let (dx, dy) = ((i % w) as f32 - cx, (i / w) as f32 - cy);
        let (x, y) = (cx + dx * cos - dy * sin, cy + dx * sin + dy * cos);
        if x >= 0.0 && y >= 0.0 && x < (w - 1) as f32 && y < (h - 1) as f32 {
            let (at, fx, fy) = (y as usize * w + x as usize, x.fract(), y.fract());
            let p = |i: usize| f32::from(image.pixels[i]);
            let top = p(at) * (1.0 - fx) + p(at + 1) * fx;
            let bottom = p(at + w) * (1.0 - fx) + p(at + w + 1) * fx;
            *out = (top * (1.0 - fy) + bottom * fy) as u8;
        }
    }
    Gray { width: w, height: h, dpi: image.dpi, pixels }
}

/// Таблиці з ліній, що перетинаються. Окремі підкреслення й рамки відпадають.
fn tables([horizontal, vertical]: &[Vec<Segment>; 2], dpi: u32) -> Vec<(Table, [Vec<Segment>; 2])> {
    let touch = dpi as usize / 25;
    let n = horizontal.len();
    let mut parent: Vec<usize> = (0..n + vertical.len()).collect();
    let near = |at: f32, [from, to]: [usize; 2]| at + touch as f32 >= from as f32 && at <= (to + touch) as f32;
    for (i, h) in horizontal.iter().enumerate() {
        for (j, v) in vertical.iter().enumerate() {
            if near(v.center(), h.along) && near(h.center(), v.along) {
                let (a, b) = (root(&mut parent, i), root(&mut parent, n + j));
                parent[b] = a;
            }
        }
    }
    let mut roots: Vec<usize> = (0..parent.len()).map(|i| root(&mut parent, i)).collect();
    let groups = roots.clone();
    roots.sort_unstable();
    roots.dedup();
    roots
        .into_iter()
        .filter_map(|r| {
            let pick = |all: &[Segment], offset: usize| -> Vec<Segment> {
                all.iter().enumerate().filter(|(i, _)| groups[i + offset] == r).map(|(_, s)| s.clone()).collect()
            };
            let (h, v) = (pick(horizontal, 0), pick(vertical, n));
            Some((grid(&h, &v, touch)?, [h, v]))
        })
        .collect()
}

/// Межі сітки: лінії одного напрямку плюс кінці перпендикулярних (таблиця без бічних ліній
/// або обрізана рамкою ласо).
fn borders(lines: &[Segment], crossing: &[Segment], touch: usize) -> Vec<usize> {
    let mut at: Vec<(f32, usize)> = lines.iter().map(|s| (s.center(), s.len())).collect();
    at.extend(crossing.iter().map(|s| (s.along[0] as f32, 0)).min_by(|a, b| a.0.total_cmp(&b.0)));
    at.extend(crossing.iter().map(|s| (s.along[1] as f32, 0)).max_by(|a, b| a.0.total_cmp(&b.0)));
    at.sort_by(|a, b| a.0.total_cmp(&b.0));
    at.chunk_by(|a, b| b.0 - a.0 <= touch as f32)
        .map(|near| {
            let weight: usize = near.iter().map(|n| n.1).sum();
            if weight == 0 {
                return near[0].0 as usize;
            }
            (near.iter().map(|n| n.0 * n.1 as f32).sum::<f32>() / weight as f32) as usize
        })
        .collect()
}

fn grid(horizontal: &[Segment], vertical: &[Segment], touch: usize) -> Option<Table> {
    const MAX_CELLS: usize = 5000;
    let (x, y) = (borders(vertical, horizontal, touch), borders(horizontal, vertical, touch));
    let (cols, rows) = (x.len().checked_sub(1)?, y.len().checked_sub(1)?);
    if cols < 2 || rows < 1 || cols * rows > MAX_CELLS {
        return None;
    }
    // Чи намальовано межу `at` уздовж проміжку `span` хоча б наполовину.
    let drawn = |lines: &[Segment], at: usize, span: [usize; 2]| {
        let covered: usize = lines
            .iter()
            .filter(|s| (s.center() - at as f32).abs() <= touch as f32)
            .map(|s| s.along[1].min(span[1]).saturating_sub(s.along[0].max(span[0])))
            .sum();
        covered * 2 >= span[1] - span[0]
    };
    let cells = merge(&x, &y, |row, col, right| {
        if right { drawn(vertical, x[col + 1], [y[row], y[row + 1]]) } else { drawn(horizontal, y[row + 1], [x[col], x[col + 1]]) }
    });
    let columns = cells.iter().map(|c| c.col).max()?;
    (columns > 0).then_some(Table { x, y, cells })
}

/// Об'єднує сусідні клітинки сітки, між якими немає межі, до прямокутних комірок.
fn merge(x: &[usize], y: &[usize], border: impl Fn(usize, usize, bool) -> bool) -> Vec<Cell> {
    let (cols, rows) = (x.len() - 1, y.len() - 1);
    let mut parent: Vec<usize> = (0..cols * rows).collect();
    let join = |parent: &mut Vec<usize>, a: usize, b: usize| {
        let (a, b) = (root(parent, a), root(parent, b));
        parent[a.max(b)] = a.min(b);
        a != b
    };
    for i in 0..cols * rows {
        let (row, col) = (i / cols, i % cols);
        if col + 1 < cols && !border(row, col, true) {
            join(&mut parent, i, i + 1);
        }
        if row + 1 < rows && !border(row, col, false) {
            join(&mut parent, i, i + cols);
        }
    }
    loop {
        let mut boxes: std::collections::BTreeMap<usize, Rect> = std::collections::BTreeMap::new();
        for i in 0..cols * rows {
            let (row, col) = (i / cols, i % cols);
            let b = boxes.entry(root(&mut parent, i)).or_insert([col, row, col, row]);
            *b = [b[0].min(col), b[1].min(row), b[2].max(col), b[3].max(row)];
        }
        // Г-подібну фігуру доповнюємо до прямокутника.
        let mut changed = false;
        for (group, [c0, r0, c1, r1]) in &boxes {
            for row in *r0..=*r1 {
                for col in *c0..=*c1 {
                    changed |= join(&mut parent, *group, row * cols + col);
                }
            }
        }
        if !changed {
            let mut cells: Vec<Cell> = boxes
                .into_values()
                .map(|[c0, r0, c1, r1]| Cell {
                    row: r0,
                    col: c0,
                    rows: r1 - r0 + 1,
                    cols: c1 - c0 + 1,
                    rect: [x[c0], y[r0], x[c1 + 1], y[r1 + 1]],
                })
                .collect();
            cells.sort_by_key(|c| (c.row, c.col));
            return cells;
        }
    }
}

const INK: u8 = 140;

/// Таблиця без ліній: рядки тексту й порожні вертикальні смуги між колонками.
pub fn unruled(image: &Gray) -> Option<Table> {
    let (w, dpi) = (image.width, image.dpi as usize);
    let inked = |row: &[u8]| row.iter().filter(|p| **p < INK).count() > 1;
    let rows: Vec<bool> = image.pixels.chunks_exact(w).map(inked).collect();
    let mut bands = spans(&rows, dpi / 75);
    bands.retain(|b| b.len() >= dpi / 50);
    let mut heights: Vec<usize> = bands.iter().map(|b| b.len()).collect();
    heights.sort_unstable();
    let height = *heights.get(heights.len() / 2)?;

    // Скільки рядків мають текст у кожному стовпці пікселів.
    let ink: Vec<Vec<bool>> = bands
        .iter()
        .map(|b| (0..w).map(|x| b.clone().any(|y| image.pixels[y * w + x] < INK)).collect())
        .collect();
    let busy: Vec<bool> = (0..w).map(|x| ink.iter().filter(|b| b[x]).count() * 10 > bands.len()).collect();
    let columns = spans(&busy, (dpi / 12).max(height * 9 / 10));
    if columns.len() < 2 {
        return None;
    }
    let middle = |a: &Range<usize>, b: &Range<usize>| usize::midpoint(a.end, b.start);
    let edges = |parts: &[Range<usize>], end: usize| {
        let inner = parts.windows(2).map(|p| middle(&p[0], &p[1]));
        std::iter::once(0).chain(inner).chain([end]).collect::<Vec<_>>()
    };
    let (x, y) = (edges(&columns, w), edges(&bands, image.height));
    // Заголовок через кілька колонок перетинає межу між ними.
    let gap = height / 3;
    let cells = merge(&x, &y, |row, col, right| {
        !right || !ink[row][x[col + 1].saturating_sub(gap)..(x[col + 1] + gap).min(w)].contains(&true)
    });
    Some(Table { x, y, cells })
}

/// Відрізки `true`; коротші за `bridge` розриви ігноруються.
fn spans(values: &[bool], bridge: usize) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for i in (0..values.len()).filter(|i| values[*i]) {
        match out.last_mut() {
            Some(last) if i - last.end <= bridge => last.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// Вміст комірки, обрізаний до тексту, з білим полем. `None` - порожня.
pub fn cell_image(image: &Gray, [x0, y0, x1, y1]: Rect) -> Option<Gray> {
    let mut cell = Gray { width: x1 - x0, height: y1 - y0, dpi: image.dpi, pixels: Vec::new() };
    for y in y0..y1 {
        cell.pixels.extend_from_slice(&image.pixels[y * image.width + x0..y * image.width + x1]);
    }
    let mut sorted = cell.pixels.clone();
    sorted.sort_unstable();
    // Білий текст на темній шапці.
    if *sorted.get(sorted.len() / 2)? < 110 {
        cell.pixels.iter_mut().for_each(|p| *p = 255 - *p);
    }
    super::stretch(&mut cell.pixels);

    let dark = |x: usize, y: usize| cell.pixels[y * cell.width + x] < INK;
    let min_ink = (image.dpi as usize / 100).pow(2).max(2);
    if cell.pixels.iter().filter(|p| **p < INK).count() < min_ink {
        return None;
    }
    let columns: Vec<usize> = (0..cell.width).filter(|x| (0..cell.height).any(|y| dark(*x, y))).collect();
    let lines: Vec<usize> = (0..cell.height).filter(|y| (0..cell.width).any(|x| dark(x, *y))).collect();
    let (left, right) = (*columns.first()?, *columns.last()? + 1);
    let (top, bottom) = (*lines.first()?, *lines.last()? + 1);
    let pad = image.dpi as usize / 20;
    let (width, height) = (right - left + 2 * pad, bottom - top + 2 * pad);
    let mut pixels = vec![255; width * height];
    for y in top..bottom {
        let from = &cell.pixels[y * cell.width + left..y * cell.width + right];
        let at = (y - top + pad) * width + pad;
        pixels[at..at + from.len()].copy_from_slice(from);
    }
    Some(Gray { width, height, dpi: image.dpi, pixels })
}

/// Текст комірки з текстового шару; `None` - у шарі тут нічого немає.
pub fn cell_text(chars: &[(char, PtRect)], rect: Rect) -> Option<String> {
    let rect = rect.map(|v| v as f32);
    let mut out = String::new();
    let mut last: Option<PtRect> = None;
    let mut gap = false;
    for (c, r) in chars {
        let center = [(r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0];
        let inside = (rect[0]..rect[2]).contains(&center[0]) && (rect[1]..rect[3]).contains(&center[1]);
        if *c == ' ' || !inside {
            gap = true;
            continue;
        }
        if let Some(l) = last {
            let height = r[3] - r[1];
            if (center[1] - (l[1] + l[3]) / 2.0).abs() > height * 0.5 {
                out.push('\n');
            } else if gap || r[0] - l[2] > height * 0.3 {
                out.push(' ');
            }
        }
        out.push(*c);
        (last, gap) = (Some(*r), false);
    }
    last.map(|_| out)
}

/// Рядки всередині комірки - це переноси через її ширину, а не абзаци.
pub fn unwrap_lines(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let hyphen = out.ends_with('-') && line.starts_with(char::is_lowercase);
        if hyphen && out[..out.len() - 1].ends_with(char::is_alphabetic) {
            out.pop();
        } else if !out.is_empty() {
            out.push(' ');
        }
        out += line;
    }
    out
}

impl Table {
    pub fn size(&self) -> (usize, usize) {
        (self.y.len() - 1, self.x.len() - 1)
    }

    /// Таблиця для Word: ширина колонок як в оригіналі, об'єднані комірки збережено.
    pub fn html(&self, texts: &[String], dpi: u32) -> String {
        let points = |px: usize| px as f32 * 72.0 / dpi as f32;
        let mut out = String::from("<table border=1 cellspacing=0 cellpadding=4 style=\"border-collapse:collapse\">");
        for row in 0..self.y.len() - 1 {
            out += "<tr>";
            for (cell, text) in self.cells.iter().zip(texts).filter(|(c, _)| c.row == row) {
                out += "<td";
                for (name, n) in [("colspan", cell.cols), ("rowspan", cell.rows)] {
                    if n > 1 {
                        out += &format!(" {name}={n}");
                    }
                }
                let width = points(cell.rect[2] - cell.rect[0]);
                out += &format!(" style=\"width:{width:.1}pt;border:solid windowtext 1.0pt\">{}</td>", escape(text));
            }
            out += "</tr>";
        }
        out + "</table>"
    }

    /// Той самий вміст для програм без таблиць: колонки через табуляцію.
    pub fn plain(&self, texts: &[String]) -> String {
        let (rows, cols) = self.size();
        let mut grid = vec![vec![""; cols]; rows];
        for (cell, text) in self.cells.iter().zip(texts) {
            grid[cell.row][cell.col] = text;
        }
        grid.iter().map(|r| r.join("\t")).collect::<Vec<_>>().join("\n")
    }
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(width: usize, height: usize) -> Gray {
        Gray { width, height, dpi: 300, pixels: vec![255; width * height] }
    }

    fn fill(image: &mut Gray, [x0, y0, x1, y1]: Rect, value: u8) {
        for y in y0..y1 {
            image.pixels[y * image.width + x0..y * image.width + x1].fill(value);
        }
    }

    /// Таблиця 3 x 3 від (100, 200): клітинки 300 x 100, лінії 3 пікселі.
    fn sample() -> Gray {
        let mut g = blank(1200, 700);
        for i in 0..=3 {
            fill(&mut g, [100, 200 + i * 100, 1003, 203 + i * 100], 60);
            fill(&mut g, [100 + i * 300, 200, 103 + i * 300, 503], 60);
        }
        // «Текст» комірок і підкреслення під таблицею.
        for i in 0..9 {
            fill(&mut g, [150 + i % 3 * 300, 240 + i / 3 * 100, 250 + i % 3 * 300, 262 + i / 3 * 100], 0);
        }
        fill(&mut g, [100, 650, 700, 653], 0);
        g
    }

    fn only_table(blocks: Vec<Block>) -> Table {
        let tables: Vec<Table> =
            blocks.into_iter().filter_map(|b| if let Block::Table(t) = b { Some(t) } else { None }).collect();
        assert_eq!(tables.len(), 1);
        tables.into_iter().next().unwrap()
    }

    #[test]
    fn ruled_grid_with_text_around() {
        let mut g = sample();
        let (blocks, turned) = ruled(&mut g);
        assert!(!turned);
        assert!(matches!(&blocks[..], [Block::Text(a), Block::Table(_), Block::Text(b)]
            if a.start == 0 && a.end.abs_diff(201) < 3 && b.end == 700));
        let table = only_table(blocks);
        assert_eq!((table.size(), table.cells.len()), ((3, 3), 9));
        assert!(table.x.iter().zip([101, 401, 701, 1001]).all(|(a, b)| a.abs_diff(b) <= 2), "{:?}", table.x);
        // Лінії стерто, текст лишився.
        let cell = cell_image(&g, table.cells[4].rect).unwrap();
        assert_eq!((cell.width, cell.height), (100 + 30, 22 + 30));
    }

    #[test]
    fn merged_cells_open_sides_and_shaded_header() {
        let mut g = sample();
        // Без бічних рамок; у шапці об'єднано дві комірки, шапка залита сірим.
        for x in [100, 1000] {
            fill(&mut g, [x, 203, x + 3, 300], 255);
            fill(&mut g, [x, 303, x + 3, 400], 255);
            fill(&mut g, [x, 403, x + 3, 500], 255);
        }
        fill(&mut g, [103, 203, 701, 300], 200);
        // Рядки 2-3 першої колонки об'єднано.
        fill(&mut g, [100, 400, 401, 403], 255);
        let table = only_table(ruled(&mut g).0);
        assert_eq!(table.size(), (3, 3));
        let spans: Vec<_> = table.cells.iter().map(|c| (c.row, c.col, c.rows, c.cols)).collect();
        assert_eq!(spans, [(0, 0, 1, 2), (0, 2, 1, 1), (1, 0, 2, 1), (1, 1, 1, 1), (1, 2, 1, 1), (2, 1, 1, 1), (2, 2, 1, 1)]);

        let texts: Vec<String> = ["А < Б", "2", "3", "4", "5", "6", "7"].map(String::from).into();
        let html = table.html(&texts, 300);
        assert!(html.contains("<td colspan=2 ") && html.contains("<td rowspan=2 ") && html.contains("А &lt; Б"), "{html}");
        assert_eq!(table.plain(&texts), "А < Б\t\t2\n3\t4\t5\n\t6\t7");
    }

    #[test]
    fn skewed_scan_is_straightened() {
        // Нахил 1° проти сітки.
        let mut g = straighten(&sample(), -0.0175);
        let (blocks, turned) = ruled(&mut g);
        assert!(turned);
        let table = only_table(blocks);
        assert_eq!((table.size(), table.cells.len()), ((3, 3), 9));
        assert!(table.cells.iter().all(|c| cell_image(&g, c.rect).is_some_and(|i| i.width.abs_diff(130) < 6)));
    }

    #[test]
    fn text_frame_and_underlines_are_not_tables() {
        let mut g = blank(1000, 600);
        fill(&mut g, [100, 100, 900, 103], 0);
        fill(&mut g, [100, 300, 900, 303], 0);
        assert!(ruled(&mut g).0.is_empty());
        // Рамка навколо тексту - одна комірка.
        fill(&mut g, [100, 100, 103, 303], 0);
        fill(&mut g, [897, 100, 900, 303], 0);
        assert!(ruled(&mut g).0.is_empty());
    }

    #[test]
    fn unruled_columns() {
        let mut g = blank(1000, 500);
        fill(&mut g, [100, 20, 800, 50], 0); // заголовок через усі колонки
        for row in 1..12 {
            for (x, width) in [(50, 200), (400, 90), (700, 150)] {
                fill(&mut g, [x, 20 + row * 40, x + width, 45 + row * 40], 0);
            }
        }
        let table = unruled(&g).unwrap();
        assert_eq!(table.size(), (12, 3));
        assert_eq!((table.cells[0].cols, table.cells.len()), (3, 1 + 11 * 3));
        let mut paragraph = blank(1000, 200);
        fill(&mut paragraph, [20, 20, 980, 50], 0);
        fill(&mut paragraph, [20, 70, 980, 100], 0);
        assert!(unruled(&paragraph).is_none());
    }

    #[test]
    fn cell_text_from_layer() {
        let at = |c, x: f32, y: f32| (c, [x, y, x + 10.0, y + 20.0]);
        let chars = [at('а', 0.0, 0.0), at('б', 10.0, 0.0), at(' ', 0.0, 0.0), at('в', 30.0, 0.0), at('г', 0.0, 30.0), at('д', 200.0, 0.0)];
        assert_eq!(cell_text(&chars, [0, 0, 100, 60]).as_deref(), Some("аб в\nг"));
        assert_eq!(cell_text(&chars, [0, 100, 100, 160]), None);
        assert_eq!(unwrap_lines("щоріч-\nна відпустка\n\n24 дні"), "щорічна відпустка 24 дні");
    }
}
