//! Сторінка цілком для збереження у Word: слова на своїх місцях і розкреслені таблиці з умістом комірок.

use super::{
    Gray, numero_header,
    pages::{read, to_points},
    table::{self, Block},
    tesseract::{Tesseract, WORKERS},
    to_gray,
};
use crate::{
    pdf_engine::{
        PageSize, Snapshot,
        text_layer::{PageText, PtRect},
    },
    text_clean::clean,
    text_store::{Lines, Reading},
};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub rect: PtRect,
    /// Кегль у пунктах, приблизно.
    pub size: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
    Both,
}

#[derive(Debug)]
pub struct SheetCell {
    pub row: usize,
    pub col: usize,
    pub rows: usize,
    pub cols: usize,
    pub text: String,
    pub align: Align,
}

/// Таблиця: межі колонок і рядків - у пунктах.
#[derive(Debug)]
pub struct SheetTable {
    pub x: Vec<f32>,
    pub y: Vec<f32>,
    pub cells: Vec<SheetCell>,
    /// Кегль тексту в комірках; 0 - невідомо.
    pub size: f32,
}

/// Сторінка, повернута рівно.
#[derive(Debug, Default)]
pub struct Sheet {
    pub size: PageSize,
    /// Частини рядків поза таблицями: у кожній слова йдуть зліва направо.
    pub lines: Vec<Vec<Word>>,
    /// Згори вниз.
    pub tables: Vec<SheetTable>,
}

/// Читає сторінки одну за одною. Рушій розпізнавання завантажується за першої потреби.
pub struct SheetReader {
    dir: PathBuf,
    workers: usize,
    engine: Option<Tesseract>,
}

impl SheetReader {
    /// `share` - скільки таких читачів працює водночас.
    pub fn new(dir: PathBuf, share: usize) -> Self {
        Self { dir, workers: (WORKERS / share.max(1)).max(1), engine: None }
    }

    fn engine(&mut self) -> Result<&mut Tesseract, String> {
        if self.engine.is_none() {
            self.engine = Some(Tesseract::load(&self.dir, self.workers)?);
        }
        self.engine.as_mut().ok_or_else(String::new)
    }

    /// Розпізнає скан, про який ще нічого не відомо.
    pub fn recognize(&mut self, image: &Snapshot, size: PageSize) -> Result<Reading, String> {
        read(self.engine()?, to_gray(image), size)
    }

    /// `own` - власний текст сторінки, `reading` - розпізнаний, якщо на ній є скан.
    pub fn read(&mut self, image: &Snapshot, size: PageSize, own: &PageText, reading: Option<&Reading>) -> Result<Sheet, String> {
        let turn = reading.map_or(0, |r| r.turn);
        let mut gray = turned(to_gray(image), turn);
        let own = own.clone().turned(size, turn);
        let size = if turn % 2 == 0 { size } else { [size[1], size[0]] };
        let scale = [size[0] / gray.width.max(1) as f32, size[1] / gray.height.max(1) as f32];

        let (blocks, straightened) = table::ruled(&mut gray);
        let tables: Vec<table::Table> = blocks.into_iter().filter_map(|b| if let Block::Table(t) = b { Some(t) } else { None }).collect();
        let areas: Vec<PtRect> = tables
            .iter()
            .map(|t| {
                let (x, y) = (|v: usize| v as f32 * scale[0], |v: usize| v as f32 * scale[1]);
                [x(t.x[0]), y(t.y[0]), x(t.x[t.x.len() - 1]), y(t.y[t.y.len() - 1])]
            })
            .collect();
        let in_table = |r: &PtRect| {
            let (x, y) = (f32::midpoint(r[0], r[2]), f32::midpoint(r[1], r[3]));
            areas.iter().any(|a| (a[0]..a[2]).contains(&x) && (a[1]..a[3]).contains(&y))
        };

        // Після вирівнювання перекошеного скану рядки біля таблиці вже не там, де їх прочитано.
        let moved = straightened && reading.is_some();
        let again: Lines = if moved {
            let mut rest = Gray { width: gray.width, height: gray.height, dpi: gray.dpi, pixels: gray.pixels.clone() };
            for t in &tables {
                let (from, to) = (t.y[0] * rest.width, t.y[t.y.len() - 1] * rest.width);
                rest.pixels[from..to].fill(255);
            }
            to_points(self.engine()?.words(&rest)?.0, &rest, size)
        } else {
            Lines::new()
        };
        let recognized: &Lines = if moved { &again } else { reading.map_or(&again, |r| &r.lines) };
        let lines = lines_of(&own, recognized);

        let chars: Vec<(char, PtRect)> = if straightened {
            Vec::new()
        } else {
            let px = |r: PtRect| [r[0] / scale[0], r[1] / scale[1], r[2] / scale[0], r[3] / scale[1]];
            own.inside([0.0, 0.0, size[0], size[1]]).into_iter().map(|(c, r)| (c, px(r))).collect()
        };
        // На вирівняному знімку таблицю вже стерто, а кегль її тексту видно й за першим читанням.
        let before = reading.filter(|_| moved).map(|r| lines_of(&own, &r.lines));
        let mut sheet = Sheet { size, lines: Vec::new(), tables: Vec::new() };
        for (table, area) in tables.iter().zip(&areas) {
            let sizes = before.as_ref().unwrap_or(&lines).iter().flatten().filter(|w| {
                let (x, y) = (f32::midpoint(w.rect[0], w.rect[2]), f32::midpoint(w.rect[1], w.rect[3]));
                (area[0]..area[2]).contains(&x) && (area[1]..area[3]).contains(&y)
            });
            let known = median(sizes.map(|w| w.size).collect());
            let cells = self.cells(table, &gray, &chars)?;
            sheet.tables.push(SheetTable {
                x: table.x.iter().map(|v| *v as f32 * scale[0]).collect(),
                y: table.y.iter().map(|v| *v as f32 * scale[1]).collect(),
                cells,
                size: known,
            });
        }
        sheet.lines = lines
            .into_iter()
            .map(|l| l.into_iter().filter(|w| !in_table(&w.rect)).collect::<Vec<_>>())
            .filter(|l| !l.is_empty())
            .collect();
        Ok(sheet)
    }

    fn cells(&mut self, table: &table::Table, gray: &Gray, chars: &[(char, PtRect)]) -> Result<Vec<SheetCell>, String> {
        let mut images = Vec::new();
        // `Err` - номер зображення, яке треба розпізнати.
        let texts: Vec<Result<String, usize>> = table
            .cells
            .iter()
            .map(|c| match (table::cell_text(chars, c.rect), table::cell_image(gray, c.rect)) {
                (Some(text), _) => Ok(text),
                (None, None) => Ok(String::new()),
                (None, Some(image)) => {
                    images.push(image);
                    Err(images.len() - 1)
                }
            })
            .collect();
        let recognized = if images.is_empty() { Vec::new() } else { self.engine()?.recognize_all(&images)? };
        let cells = table.cells.iter().zip(texts).enumerate().map(|(i, (cell, text))| {
            let from_ocr = text.is_err();
            let mut text = table::unwrap_lines(&clean(&text.unwrap_or_else(|i| recognized[i].clone())));
            if i == 0 && from_ocr {
                text = numero_header(&text);
            }
            SheetCell { row: cell.row, col: cell.col, rows: cell.rows, cols: cell.cols, text, align: align_in(gray, cell.rect) }
        });
        Ok(cells.collect())
    }
}

/// Власний текст сторінки і розпізнане там, де власного немає.
fn lines_of(own: &PageText, recognized: &Lines) -> Vec<Vec<Word>> {
    let broken = own.is_broken(0..usize::MAX);
    let mut lines = if broken { Vec::new() } else { own_lines(own) };
    let covered = if broken { Vec::new() } else { own.rects(0..usize::MAX) };
    let is_covered = |r: &PtRect| {
        let (x, y) = (f32::midpoint(r[0], r[2]), f32::midpoint(r[1], r[3]));
        covered.iter().any(|o| (o[0]..=o[2]).contains(&x) && (o[1]..=o[3]).contains(&y))
    };
    for line in recognized {
        let words: Vec<Word> = line
            .iter()
            .filter(|(text, r)| !text.trim().is_empty() && !is_covered(r))
            .map(|(text, r)| Word { text: text.clone(), rect: *r, size: 0.0 })
            .collect();
        // Висота слова залежить від його літер, тому кегль рядка - середина за всіма словами.
        let size = median(words.iter().filter_map(|w| Some((w.rect[3] - w.rect[1]) / ink_height(&w.text)?)).collect());
        let height = words.iter().map(|w| w.rect[3] - w.rect[1]).fold(0.0, f32::max);
        let size = if size > 0.0 { size } else { height };
        if !words.is_empty() {
            lines.push(words.into_iter().map(|w| Word { size, ..w }).collect());
        }
    }
    lines
}

/// Частка кегля, яку займають по висоті літери слова. `None` - за розділовими знаками висоти не видно.
fn ink_height(word: &str) -> Option<f32> {
    let (mut middle, mut tall, mut deep) = (false, false, false);
    for c in word.chars() {
        tall |= c.is_uppercase() || c.is_numeric() || "бвіїйфёbdfhklit№()«»/".contains(c) && c != 'в';
        deep |= "руфщцдґgjpqy(),;/".contains(c);
        middle |= c.is_alphanumeric();
    }
    middle.then_some(0.48 + if tall { 0.23 } else { 0.0 } + if deep { 0.2 } else { 0.0 })
}

/// Слова власного тексту: символи йдуть так, як їх записано у файлі.
fn own_lines(own: &PageText) -> Vec<Vec<Word>> {
    let mut lines: Vec<Vec<Word>> = Vec::new();
    let mut gap = true;
    let mut fresh = true;
    for (c, r, size) in own.placed() {
        if c.is_whitespace() || r[2] <= r[0] && r[3] <= r[1] {
            gap = true;
            fresh |= matches!(c, '\r' | '\n');
            continue;
        }
        let height = (r[3] - r[1]).max(1.0);
        // Прямокутник символу охоплює весь рядок шрифту, а це приблизно й є кегль.
        let size = if (height * 0.5..height * 2.0).contains(&size) { size } else { height };
        let last = lines.last_mut().and_then(|l| l.last_mut());
        if let Some(last) = last {
            let level = (f32::midpoint(r[1], r[3]) - f32::midpoint(last.rect[1], last.rect[3])).abs() < height * 0.5;
            let step = r[0] - last.rect[2];
            if !fresh && !gap && level && (-height..height * 0.3).contains(&step) {
                last.text.push(c);
                last.rect = [last.rect[0].min(r[0]), last.rect[1].min(r[1]), last.rect[2].max(r[2]), last.rect[3].max(r[3])];
                last.size = last.size.max(size);
                continue;
            }
            fresh |= !level || step < -height * 0.5;
        }
        let word = Word { text: c.into(), rect: r, size };
        match lines.last_mut() {
            Some(line) if !fresh => line.push(word),
            _ => lines.push(vec![word]),
        }
        (gap, fresh) = (false, false);
    }
    lines
}

pub fn median(mut values: Vec<f32>) -> f32 {
    values.sort_by(f32::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or_default()
}

/// Вирівнювання видно з полів навколо літер у комірці.
fn align_in(gray: &Gray, [x0, y0, x1, y1]: [usize; 4]) -> Align {
    let inked = |x: &usize| (y0..y1).filter(|y| gray.pixels[y * gray.width + x] < 128).count() >= 2;
    let (Some(first), Some(last)) = ((x0..x1).find(inked), (x0..x1).rev().find(inked)) else { return Align::Left };
    let width = (x1 - x0) as f32;
    let (left, right) = ((first - x0) as f32 / width, (x1 - 1 - last) as f32 / width);
    // Чверть сантиметра від межі має будь-яка комірка.
    let near = gray.dpi as f32 / 10.0 / width;
    if left > near.max(0.08) && right > near.max(0.08) && (left - right).abs() < 0.08 {
        Align::Center
    } else if right < near.max(0.06) && left > 0.3 {
        Align::Right
    } else {
        Align::Left
    }
}

/// Знімок, повернутий на `turns` чвертей за годинниковою стрілкою.
fn turned(mut image: Gray, turns: u8) -> Gray {
    let (w, h) = (image.width, image.height);
    match turns % 4 {
        0 => {}
        2 => image.pixels.reverse(),
        quarter => {
            let mut pixels = vec![255; w * h];
            for y in 0..h {
                for x in 0..w {
                    // Верхній рядок стає правим стовпцем, а при оберті назад - лівим.
                    let (nx, ny) = if quarter == 1 { (h - 1 - y, x) } else { (y, w - 1 - x) };
                    pixels[ny * h + nx] = image.pixels[y * w + x];
                }
            }
            image = Gray { width: h, height: w, dpi: image.dpi, pixels };
        }
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_turns_like_the_page() {
        let image = || Gray { width: 3, height: 2, dpi: 300, pixels: vec![1, 2, 3, 4, 5, 6] };
        let once = turned(image(), 1);
        assert_eq!((once.width, once.height, once.pixels), (2, 3, vec![4, 1, 5, 2, 6, 3]));
        assert_eq!(turned(turned(image(), 1), 3).pixels, image().pixels);
        assert_eq!(turned(image(), 2).pixels, [6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn letters_tell_the_font_size() {
        // Те саме слово того самого кегля, але різної висоти літер.
        for (word, height) in [("сосна", 5.5), ("НАКАЗ", 8.0), ("Прошу", 10.3)] {
            let size = height / ink_height(word).unwrap();
            assert!((11.0..13.0).contains(&size), "{word}: {size}");
        }
        assert_eq!(ink_height("..."), None);
    }

    /// Перекошений скан: текст навколо таблиці лишається текстом, а таблиця - таблицею.
    #[test]
    fn scanned_page_keeps_text_and_table_apart() {
        let libs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("libs");
        let raw = include_bytes!("../../tests/fixtures/table_scan.gray.z");
        let mut pixels = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&raw[..]), &mut pixels).unwrap();
        let size = [2480, pixels.len() as u32 / 2480];
        let rgba = pixels.iter().flat_map(|v| [*v, *v, *v, 255]).collect();
        let image = Snapshot { size, rgba, dpi: 300, chars: Vec::new() };
        let points = size.map(|v| v as f32 * 72.0 / 300.0);
        let mut reader = SheetReader::new(libs, 1);
        let reading = reader.recognize(&image, points).unwrap();
        let sheet = reader.read(&image, points, &PageText::default(), Some(&reading)).unwrap();
        let [table] = &sheet.tables[..] else { panic!("{:?}", sheet.tables.len()) };
        assert_eq!((table.y.len() - 1, table.x.len() - 1), (6, 5));
        let texts: Vec<&str> = table.cells.iter().map(|c| c.text.as_str()).collect();
        assert!(texts.contains(&"Заробітна плата працівників") && texts[0] == "№", "{texts:?}");
        assert!((7.0..16.0).contains(&table.size), "{}", table.size);
        let around = sheet.lines.iter().map(|l| l.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("\n");
        println!("{around}\n{:?}", table.cells.iter().map(|c| c.align).collect::<Vec<_>>());
        assert!(around.contains("Відомість про залишки коштів") && !around.contains("Заробітна"), "{around}");
    }
}
