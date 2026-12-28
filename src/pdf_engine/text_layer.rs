//! Текстовий шар сторінки: пошук символу під мишею, підсвічування, перевірка шрифтів.

use serde::{Deserialize, Serialize};
use std::ops::Range;

/// `[x0, y0, x1, y1]` у пунктах від верхнього лівого кута показаної сторінки.
pub type PtRect = [f32; 4];

pub struct RawChar {
    pub unicode: u32,
    pub map_error: bool,
    /// Невидимий шар поверх скану.
    pub hidden: bool,
    pub rect: PtRect,
    /// Кегль у пунктах.
    pub size: f32,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PageText {
    chars: Vec<char>,
    rects: Vec<PtRect>,
    broken: Vec<bool>,
    hidden: Vec<bool>,
    /// Кегль; 0 - невідомо.
    sizes: Vec<f32>,
    /// Рядки стоять сторчма: сторінка лежить на боці.
    sideways: bool,
}

impl PageText {
    pub fn new(raw: Vec<RawChar>) -> Self {
        let mut text = Self::default();
        let mojibake = is_mojibake(&raw);
        for c in raw {
            let mut char = char::from_u32(c.unicode).unwrap_or('\u{fffd}');
            if mojibake {
                char = cp1251(char);
            }
            let control = char.is_control() && !matches!(char, '\t' | '\r' | '\n' | '\u{2}');
            let private = matches!(char, '\u{e000}'..='\u{f8ff}');
            text.broken.push(char == '\u{fffd}' || control || private || c.map_error);
            text.chars.push(char);
            text.rects.push(c.rect);
            text.hidden.push(c.hidden);
            text.sizes.push(if c.size.is_finite() { c.size } else { 0.0 });
        }
        text
    }

    /// Розпізнаний текст: рядки зі слів. Ширина слова ділиться між його літерами порівну.
    pub fn from_words(lines: &[Vec<(String, PtRect)>]) -> Self {
        let mut text = Self::default();
        for line in lines {
            for (i, (word, r)) in line.iter().enumerate() {
                if i > 0 {
                    text.push(' ', [line[i - 1].1[2], r[1], r[0], r[3]]);
                }
                let step = (r[2] - r[0]) / word.chars().count().max(1) as f32;
                for (n, c) in word.chars().enumerate() {
                    let x = r[0] + step * n as f32;
                    text.push(c, [x, r[1], x + step, r[3]]);
                }
            }
            text.push('\n', [0.0; 4]);
        }
        text
    }

    /// Той самий текст після повороту сторінки розміром `size` на `turns` чвертей.
    pub fn turned(mut self, size: [f32; 2], turns: u8) -> Self {
        self.sideways ^= turns % 2 == 1;
        self.rects.iter_mut().filter(|r| **r != [0.0; 4]).for_each(|r| *r = super::turn_rect(*r, size, turns));
        self
    }

    fn push(&mut self, char: char, rect: PtRect) {
        self.chars.push(char);
        self.rects.push(rect);
        self.broken.push(false);
        self.hidden.push(false);
        self.sizes.push(0.0);
    }

    /// Розпізнаний текст сторінки після її власного: власний точніший, тому там, де він є, лишається він.
    /// Номери символів власного тексту не змінюються.
    pub fn over(&self, recognized: &Self) -> Self {
        if self.is_broken(0..usize::MAX) {
            return recognized.clone();
        }
        let own = self.rects(0..usize::MAX);
        let covered = |r: &PtRect| {
            let (x, y) = (f32::midpoint(r[0], r[2]), f32::midpoint(r[1], r[3]));
            own.iter().any(|o| (o[0]..=o[2]).contains(&x) && (o[1]..=o[3]).contains(&y))
        };
        let mut text = self.clone();
        text.sideways = recognized.sideways;
        if text.chars.last().is_some_and(|c| *c != '\n') {
            text.push('\n', [0.0; 4]);
        }
        for i in (0..recognized.chars.len()).filter(|i| !recognized.visible(*i) || !covered(&recognized.rects[*i])) {
            text.push(recognized.chars[i], recognized.rects[i]);
        }
        text
    }

    /// Скільки на сторінці видимих літер і скільки невидимих.
    pub fn letters(&self) -> (usize, usize) {
        let all = self.chars.iter().zip(&self.hidden).filter(|(c, _)| !c.is_whitespace());
        all.fold((0, 0), |(visible, hidden), (_, h)| if *h { (visible, hidden + 1) } else { (visible + 1, hidden) })
    }

    /// Усі стовпці однакової довжини, місця літер - справжні числа.
    pub fn is_valid(&self) -> bool {
        [self.rects.len(), self.broken.len(), self.hidden.len(), self.sizes.len()] == [self.chars.len(); 4]
            && self.rects.iter().flatten().all(|v| v.is_finite())
    }

    pub fn chars(&self) -> &[char] {
        &self.chars
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    fn visible(&self, i: usize) -> bool {
        let [x0, y0, x1, y1] = self.rects[i];
        !matches!(self.chars[i], '\r' | '\n') && x1 > x0 && y1 > y0
    }

    /// Найближчий символ: спершу за рядком, потім за відстанню в рядку.
    fn nearest(&self, [x, y]: [f32; 2]) -> Option<usize> {
        let distance = |i: &usize| {
            let r = self.rects[*i];
            let dx = (r[0] - x).max(x - r[2]).max(0.0);
            let dy = (r[1] - y).max(y - r[3]).max(0.0);
            dy * 10.0 + dx
        };
        (0..self.chars.len()).filter(|i| self.visible(*i)).min_by(|a, b| distance(a).total_cmp(&distance(b)))
    }

    /// Позиція між символами, найближча до точки.
    pub fn caret_at(&self, p: [f32; 2]) -> usize {
        self.nearest(p).map_or(0, |i| i + usize::from(p[0] > (self.rects[i][0] + self.rects[i][2]) / 2.0))
    }

    pub fn is_over(&self, [x, y]: [f32; 2]) -> bool {
        self.nearest([x, y]).is_some_and(|i| {
            let r = self.rects[i];
            x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
        })
    }

    /// Чи є текст так близько, що користувач показує саме на нього.
    pub fn is_near(&self, [x, y]: [f32; 2]) -> bool {
        self.nearest([x, y]).is_some_and(|i| {
            let r = self.rects[i];
            let reach = (r[3] - r[1]).clamp(6.0, 20.0);
            x >= r[0] - reach * 2.0 && x <= r[2] + reach * 2.0 && y >= r[1] - reach * 0.6 && y <= r[3] + reach * 0.6
        })
    }

    pub fn word_at(&self, p: [f32; 2]) -> Range<usize> {
        self.expand(p, |c| c.is_alphanumeric() || matches!(c, '\'' | '’' | 'ʼ' | '-' | '/'))
    }

    pub fn line_at(&self, p: [f32; 2]) -> Range<usize> {
        self.expand(p, |c| !matches!(c, '\r' | '\n'))
    }

    fn expand(&self, p: [f32; 2], inside: impl Fn(char) -> bool) -> Range<usize> {
        let Some(at) = self.nearest(p) else { return 0..0 };
        let start = self.chars[..at].iter().rposition(|c| !inside(*c)).map_or(0, |i| i + 1);
        let end = self.chars[at..].iter().position(|c| !inside(*c)).map_or(self.chars.len(), |i| at + i);
        start..end.max(at + 1)
    }

    pub fn clamp(&self, range: Range<usize>) -> Range<usize> {
        let end = range.end.min(self.chars.len());
        range.start.min(end)..end
    }

    /// Прямокутники виділення: сусідні символи одного рядка злиті.
    pub fn rects(&self, range: Range<usize>) -> Vec<PtRect> {
        let mut out: Vec<PtRect> = Vec::new();
        for i in self.clamp(range).filter(|i| self.visible(*i)) {
            let r = self.rects[i];
            if let Some(last) = out.last_mut() {
                let width = (r[2] - r[0]).min(last[2] - last[0]);
                let beside = r[2].min(last[2]) - r[0].max(last[0]) > width * 0.5
                    && r[1].max(last[1]) - r[3].min(last[3]) < width * 1.5;
                let height = (r[3] - r[1]).min(last[3] - last[1]);
                let overlap = r[3].min(last[3]) - r[1].max(last[1]);
                if self.sideways && beside || overlap > height * 0.5 && r[0] >= last[0] - height && r[0] - last[2] < height * 1.5 {
                    *last = [last[0].min(r[0]), last[1].min(r[1]), last[2].max(r[2]), last[3].max(r[3])];
                    continue;
                }
            }
            out.push(r);
        }
        out
    }

    /// Видимі символи з центром у прямокутнику. Пробіл між ними означає пробіл або інше місце сторінки.
    /// Порожньо, якщо шар пошкоджений.
    pub fn inside(&self, rect: PtRect) -> Vec<(char, PtRect)> {
        let (mut out, mut gap, mut broken) = (Vec::new(), false, 0);
        for i in 0..self.chars.len() {
            let r = self.rects[i];
            let center = [(r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0];
            let within = (rect[0]..rect[2]).contains(&center[0]) && (rect[1]..rect[3]).contains(&center[1]);
            if self.chars[i].is_whitespace() || self.hidden[i] || !within {
                gap = true;
                continue;
            }
            broken += usize::from(self.broken[i]);
            if std::mem::take(&mut gap) && !out.is_empty() {
                out.push((' ', r));
            }
            out.push((self.chars[i], r));
        }
        if broken > 0 { Vec::new() } else { out }
    }

    /// Придатні для читання символи з місцями й кеглем, у порядку файлу.
    pub fn placed(&self) -> impl Iterator<Item = (char, PtRect, f32)> + '_ {
        (0..self.chars.len()).filter(|i| !self.broken[*i]).map(|i| (self.chars[i], self.rects[i], self.sizes[i]))
    }

    pub fn text(&self, range: Range<usize>) -> String {
        self.clamp(range).filter(|i| !self.broken[*i]).map(|i| self.chars[i]).collect()
    }

    /// Чи пошкоджена таблиця шрифту: понад п'яту частину символів прочитати не можна.
    pub fn is_broken(&self, range: Range<usize>) -> bool {
        let (mut total, mut bad) = (0, 0);
        for i in self.clamp(range).filter(|i| self.broken[*i] || !self.chars[*i].is_whitespace()) {
            total += 1;
            bad += usize::from(self.broken[i]);
        }
        bad * 5 > total
    }
}

/// Кирилиця у cp1251, яку PDF видає за Latin-1: `Äèðåêòîð` замість `Директор`.
/// У жодній європейській мові літери з діакритикою не переважають.
fn is_mojibake(raw: &[RawChar]) -> bool {
    let (mut latin1, mut letters) = (0, 0);
    for c in raw {
        latin1 += usize::from((0xC0..=0xFF).contains(&c.unicode));
        letters += usize::from(char::from_u32(c.unicode).is_some_and(char::is_alphabetic));
    }
    latin1 >= 6 && latin1 * 10 >= letters * 6
}

fn cp1251(c: char) -> char {
    match c {
        '\u{c0}'..='\u{ff}' => char::from_u32(c as u32 - 0xC0 + 0x410).unwrap_or(c),
        '\u{a5}' => 'Ґ',
        '\u{b4}' => 'ґ',
        '\u{a8}' => 'Ё',
        '\u{b8}' => 'ё',
        '\u{aa}' => 'Є',
        '\u{ba}' => 'є',
        '\u{af}' => 'Ї',
        '\u{bf}' => 'ї',
        '\u{b2}' => 'І',
        '\u{b3}' => 'і',
        '\u{b9}' => '№',
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Моноширинний текст 10 x 20 пт на символ.
    fn page(text: &str) -> PageText {
        let (mut x, mut y) = (0.0, 0.0);
        PageText::new(
            text.chars()
                .map(|c| {
                    let rect = [x, y, x + 10.0, y + 20.0];
                    x += 10.0;
                    if c == '\n' {
                        (x, y) = (0.0, y + 30.0);
                    }
                    RawChar { unicode: c.into(), map_error: false, hidden: false, rect, size: 0.0 }
                })
                .collect(),
        )
    }

    #[test]
    fn hit_testing_and_highlight() {
        let p = page("Номер 157/26-Вх\nдата");
        assert_eq!((p.caret_at([12.0, 5.0]), p.caret_at([18.0, 5.0])), (1, 2));
        assert_eq!(p.caret_at([500.0, 40.0]), 20);
        assert_eq!(p.text(p.word_at([75.0, 10.0])), "157/26-Вх");
        assert_eq!(p.text(p.line_at([5.0, 35.0])), "дата");
        assert_eq!(p.rects(3..18), vec![[30.0, 0.0, 150.0, 20.0], [0.0, 30.0, 20.0, 50.0]]);
        assert_eq!(p.text(0..usize::MAX), "Номер 157/26-Вх\nдата");
        assert!(PageText::default().rects(0..9).is_empty() && PageText::default().caret_at([0.0, 0.0]) == 0);
    }

    #[test]
    fn broken_fonts_are_detected() {
        assert!(page("\u{fffd}\u{fffd}\u{1} а").is_broken(0..9));
        assert!(!page("\u{f0b7} пункт списку").is_broken(0..99));
        assert!(!page("").is_broken(0..9));
        let fixed = page("Äèðåêòîðó, ï³äïèñ ¹ 5");
        assert_eq!(fixed.text(0..99), "Директору, підпис № 5");
        assert_eq!(page("été déjà vu, garçon").text(0..99), "été déjà vu, garçon");
    }
}
