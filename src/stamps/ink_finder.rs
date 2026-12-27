//! Пошук вільного від тексту місця для штампа (2D Integral Image).

use super::{Grid, Rect};
use serde::{Deserialize, Serialize};

/// Стільки темних точок під штампом - ще шум сканера.
pub const TOLERANCE: i32 = 25;
const PAD: f32 = 2.0;
/// Шаблони мають унизу прозору смугу приблизно такої висоти; більшої не враховуємо.
pub const MAX_EMPTY: f32 = 9.0;
/// Тіні країв сканера.
const BORDER: usize = 8;

/// Темні точки сторінки на її сітці, одна точка на одиницю.
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "Dark", into = "Dark")]
pub struct Ink {
    size: [usize; 2],
    dark: Vec<bool>,
    sums: Vec<i32>,
}

/// Те, що передає процес рушія; суми застосунок рахує сам.
#[derive(Serialize, Deserialize)]
struct Dark(u32, u32, Vec<bool>);

impl From<Ink> for Dark {
    fn from(ink: Ink) -> Self {
        Self(ink.size[0] as u32, ink.size[1] as u32, ink.dark)
    }
}

impl TryFrom<Dark> for Ink {
    type Error = &'static str;

    fn try_from(Dark(w, h, dark): Dark) -> Result<Self, Self::Error> {
        let size = [w, h].map(|v| v as usize);
        if size[0] > 4000 || size[1] > 4000 || size[0] * size[1] != dark.len() {
            return Err(tr!("неправильний розмір сторінки", "invalid page size"));
        }
        let mut ink = Self { size, dark, sums: Vec::new() };
        ink.sum();
        Ok(ink)
    }
}

/// Розмір рендера для `Ink::new`.
pub fn pixels(grid: &Grid) -> [u32; 2] {
    grid.size.map(|v| (v.round() as u32).clamp(1, 4000))
}

impl Ink {
    /// `gray` - яскравість сторінки, рядками згори вниз.
    pub fn new(size: [u32; 2], gray: &[u8]) -> Self {
        let size = size.map(|v| v as usize);
        let [w, h] = size;
        let mut histogram = [0usize; 256];
        gray.iter().for_each(|v| histogram[*v as usize] += 1);
        let mut left = gray.len() / 2;
        let median = histogram.iter().position(|n| left < *n || { left -= n; false }).unwrap_or(255);
        let limit = median.saturating_sub(35).min(200) as u8;

        let inside = |x: usize, y: usize| x >= BORDER && y >= BORDER && x + BORDER < w && y + BORDER < h;
        let raw: Vec<bool> = gray.iter().enumerate().map(|(i, v)| *v < limit && inside(i % w, i / w)).collect();
        let mut dark = vec![false; raw.len()];
        for y in 1..h.saturating_sub(1) {
            for x in 1..w.saturating_sub(1) {
                let at = y * w + x;
                if raw[at] {
                    let row = |i: usize| raw[i - 1..=i + 1].iter().filter(|v| **v).count();
                    dark[at] = row(at - w) + row(at) + row(at + w) >= 3;
                }
            }
        }
        let mut ink = Self { size, dark, sums: Vec::new() };
        ink.sum();
        ink
    }

    fn sum(&mut self) {
        let [w, h] = self.size;
        self.sums = vec![0; (w + 1) * (h + 1)];
        for y in 0..h {
            let mut row = 0;
            for x in 0..w {
                row += i32::from(self.dark[y * w + x]);
                self.sums[(y + 1) * (w + 1) + x + 1] = self.sums[y * (w + 1) + x + 1] + row;
            }
        }
    }

    /// Рядки й стовпці точок під прямокутником.
    fn cells(&self, r: Rect) -> [usize; 4] {
        let [w, h] = self.size.map(|v| v as f32);
        let to = |v: f32, max: f32| v.round().clamp(0.0, max) as usize;
        [to(r[0], w), to(h - r[3], h), to(r[2], w), to(h - r[1], h)]
    }

    /// Скільки темних точок закриє штамп, у якого знизу `empty` одиниць прозорі.
    pub fn score(&self, r: Rect, empty: f32) -> i32 {
        let [c0, r0, c1, r1] = self.cells([r[0] - PAD, r[1] + empty - PAD, r[2] + PAD, r[3] + PAD]);
        if c1 <= c0 || r1 <= r0 {
            return 0;
        }
        let at = |y: usize, x: usize| self.sums[y * (self.size[0] + 1) + x];
        at(r1, c1) - at(r0, c1) - at(r1, c0) + at(r0, c0)
    }

    /// Та сама сторінка, на якій `r` уже зайнято іншим штампом.
    pub fn with_taken(&self, r: Rect) -> Self {
        let mut ink = self.clone();
        let [c0, r0, c1, r1] = self.cells(r);
        for y in r0..r1 {
            ink.dark[y * self.size[0] + c0..y * self.size[0] + c1.max(c0)].fill(true);
        }
        ink.sum();
        ink
    }

    pub fn place(&self, home: Rect, empty: f32, top: bool) -> Rect {
        if self.score(home, empty) <= TOLERANCE {
            home
        } else if top {
            self.place_top(home, empty)
        } else {
            self.place_bottom(home, empty)
        }
    }

    fn place_top(&self, home: Rect, empty: f32) -> Rect {
        let [page_w, page_h] = self.size.map(|v| v as f32);
        let [w, h] = [home[2] - home[0], home[3] - home[1]];
        // 415 і 239 на А4; на сторінках іншої форми - та сама частка.
        let lowest = page_h * 415.0 / 842.0;
        let rightmost = (page_w * 239.0 / 595.0).min(page_w - w - 4.0);
        let mut best = (self.score(home, empty), 0.0, home);
        for y in steps(page_h - h - 4.0, lowest, -5.0) {
            for x in steps(6.0, rightmost, 6.0) {
                let r = [x, y, x + w, y + h];
                let far = (x - home[0]).abs() * 1.8 + (y - home[1]).abs();
                best = nearer(best, (excess(self.score(r, empty)), far, r));
            }
        }
        best.2
    }

    fn place_bottom(&self, home: Rect, empty: f32) -> Rect {
        let [page_w, page_h] = self.size.map(|v| v as f32);
        let [w, h] = [home[2] - home[0], home[3] - home[1]];
        let fits = |r: &Rect| r[0] >= 0.0 && r[2] <= page_w;
        // Спершу піднімаємо вздовж правого краю.
        let mut right = (self.score(home, empty), home);
        for dy in steps(5.0, 300.0, 5.0) {
            let y = home[1] + dy;
            if y + h > page_h * 0.55 {
                break;
            }
            for x in [home[0], page_w - w - 6.0, 402.0, 385.0, 365.0] {
                let r = [x, y, x + w, y + h];
                let score = if fits(&r) { self.score(r, empty) } else { continue };
                if score <= TOLERANCE {
                    return r;
                }
                if score < right.0 {
                    right = (score, r);
                }
            }
        }
        // Потім шукаємо ліворуч унизу.
        let mut left = (i32::MAX, 0.0, home);
        for y in steps(home[1].round(), (page_h * 0.55 - h).min(279.0), 5.0) {
            for x in steps(8.0, page_w - w - 6.0, 8.0) {
                let r = [x, y, x + w, y + h];
                let far = (y - home[1]).max(0.0) * 1.4 + (x - 16.0).abs() * 0.4;
                left = nearer(left, (excess(self.score(r, empty)), far, r));
            }
        }
        if left.0 == 0 || (left.0 as f32) < right.0 as f32 * 0.65 { left.2 } else { right.1 }
    }
}

type Candidate = (i32, f32, Rect);

fn nearer(best: Candidate, new: Candidate) -> Candidate {
    if (new.0, new.1) < (best.0, best.1) { new } else { best }
}

fn excess(score: i32) -> i32 {
    if score <= TOLERANCE { 0 } else { score }
}

fn steps(from: f32, to: f32, step: f32) -> impl Iterator<Item = f32> {
    let count = ((to - from) / step + 1.0 + 1e-3).max(0.0) as usize;
    (0..count).map(move |i| from + i as f32 * step)
}

/// Межі всього намальованого на сторінці; `None`, якщо вона порожня.
pub fn drawn_bounds([w, h]: [u32; 2], gray: &[u8]) -> Option<Rect> {
    let mut found: Option<Rect> = None;
    for (i, _) in gray.iter().enumerate().filter(|(_, v)| **v < 250) {
        let (x, y) = ((i % w as usize) as f32, (h as usize - 1 - i / w as usize) as f32);
        let dot = [x, y, x + 1.0, y + 1.0];
        found = Some(found.map_or(dot, |r| super::union(r, dot)));
    }
    found.map(|r| [r[0] - 1.0, r[1] - 1.0, r[2] + 1.0, r[3] + 1.0])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: [u32; 2] = [595, 842];
    const BOTTOM: Rect = [390.0, 30.0, 580.0, 90.0];
    const TOP: Rect = [20.0, 740.0, 240.0, 820.0];

    /// Сторінка з «текстом» у прямокутниках PDF-координат.
    fn page(text: &[Rect]) -> Ink {
        let mut gray = vec![245u8; 595 * 842];
        for r in text {
            for y in (842.0 - r[3]) as usize..(842.0 - r[1]) as usize {
                for x in (r[0] as usize..r[2] as usize).filter(|x| y % 12 < 6 && x % 5 < 3) {
                    gray[y * 595 + x] = 30;
                }
            }
        }
        Ink::new(SIZE, &gray)
    }

    fn overlap(a: Rect, b: Rect) -> bool {
        a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
    }

    #[test]
    fn empty_place_is_kept() {
        let ink = page(&[[60.0, 200.0, 540.0, 600.0]]);
        assert_eq!(ink.place(BOTTOM, 0.0, false), BOTTOM);
        assert_eq!(ink.place(TOP, 0.0, true), TOP);
    }

    #[test]
    fn dust_and_scanner_edges_are_ignored() {
        let mut gray = vec![230u8; 595 * 842];
        // Тінь краю і поодинокі порошинки.
        (0..842).for_each(|y| gray[y * 595..y * 595 + 7].fill(0));
        (0..500).for_each(|i| gray[(i * 7919) % (595 * 842)] = 0);
        let ink = Ink::new(SIZE, &gray);
        assert_eq!(ink.score([0.0, 0.0, 595.0, 842.0], 0.0), 0);
        // Темний папір - це тло, а не чорнило.
        assert_eq!(Ink::new(SIZE, &vec![90; 595 * 842]).score([0.0, 0.0, 595.0, 842.0], 0.0), 0);
    }

    #[test]
    fn stamps_move_off_the_text() {
        // Підпис на місці нижнього штампа: штамп піднімається вздовж правого краю.
        let sign = [350.0, 40.0, 560.0, 100.0];
        let r = page(&[sign]).place(BOTTOM, 0.0, false);
        assert!(!overlap(r, sign) && r[0] == BOTTOM[0] && r[1] > 90.0, "{r:?}");
        // Правий край зайнятий до середини: штамп переходить ліворуч.
        let column = [300.0, 20.0, 590.0, 470.0];
        let r = page(&[column]).place(BOTTOM, 0.0, false);
        assert!(!overlap(r, column) && r[0] < 110.0, "{r:?}");
        // Прозорий низ штампа може лягти на текст.
        assert_eq!(page(&[sign]).place(BOTTOM, 9.0, false)[1], 95.0);
        // Бланк угорі ліворуч.
        let head = [20.0, 760.0, 300.0, 820.0];
        let r = page(&[head]).place(TOP, 0.0, true);
        assert!(!overlap(r, head) && r[1] >= 414.0, "{r:?}");
    }

    #[test]
    fn second_stamp_avoids_the_first() {
        let ink = page(&[]).with_taken(BOTTOM);
        assert!(!overlap(ink.place(BOTTOM, 0.0, false), BOTTOM));
    }

    #[test]
    fn full_page_still_gives_a_place_inside() {
        let ink = page(&[[0.0, 0.0, 595.0, 842.0]]);
        for (home, top) in [(BOTTOM, false), (TOP, true)] {
            let r = ink.place(home, 0.0, top);
            assert!(r[0] >= 0.0 && r[1] >= 0.0 && r[2] <= 595.0 && r[3] <= 842.0, "{r:?}");
        }
        // Сторінка, вужча за сам штамп.
        Ink::new([120, 300], &vec![0; 36000]).place([0.0, 30.0, 190.0, 90.0], 0.0, false);
    }

    #[test]
    fn bounds_of_drawing() {
        let mut gray = vec![255u8; 100 * 50];
        gray[10 * 100 + 20] = 0;
        gray[19 * 100 + 59] = 200;
        assert_eq!(drawn_bounds([100, 50], &gray), Some([19.0, 29.0, 61.0, 41.0]));
        assert_eq!(drawn_bounds([100, 50], &vec![255; 5000]), None);
    }
}
