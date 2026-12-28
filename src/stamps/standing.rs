//! Перетягування штампів, які вже є в документі: накладених цією програмою, скриптом чи іншим редактором.

use super::{Rect, across, moved};
use crate::{
    pdf_engine::{page_model::Page, stamping::Movable},
    viewer::Overlay,
};
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use std::{collections::HashMap, ops::Range};

/// Номери макетів штампів, які вже є на сторінках; менші належать панелі штампів.
const FIRST: usize = 1 << 20;

pub fn is_standing(id: usize) -> bool {
    id >= FIRST
}

fn id(at: usize, number: u8) -> usize {
    FIRST + at * 256 + usize::from(number)
}

struct One {
    number: u8,
    /// Місце у файлі.
    rect: Rect,
    texture: TextureHandle,
}

#[derive(Default)]
struct Sheet {
    turn: u8,
    stamps: Vec<One>,
}

impl Sheet {
    fn place(&self, one: &One, page: &Page) -> Rect {
        moved(one.rect, across(self.turn, page.shift_of(one.number)))
    }
}

struct Lifted {
    id: usize,
    /// Звідки взяли і де штамп тепер.
    from: Rect,
    to: Rect,
    /// Користувач іще тримає кнопку.
    held: bool,
}

/// Штампи на сторінках одного документа.
#[derive(Default)]
pub struct Standing {
    /// Ключ - сторінка без зсувів; `None` - рушій іще шукає.
    sheets: HashMap<Page, Option<Sheet>>,
    lifted: Option<Lifted>,
}

impl Standing {
    pub fn receive(&mut self, ctx: &egui::Context, page: Page, turn: u8, stamps: Vec<Movable>) {
        // Сторінку могли запитати ще до збереження.
        let Some(sheet) = self.sheets.get_mut(&page) else { return };
        let load = |s: Movable| {
            let image = ColorImage::from_rgba_unmultiplied(s.size.map(|v| v as usize), &s.rgba);
            One { number: s.number, rect: s.rect, texture: ctx.load_texture("standing", image, TextureOptions::LINEAR) }
        };
        *sheet = Some(Sheet { turn, stamps: stamps.into_iter().map(load).collect() });
    }

    /// Файл збережено: штампи стоять на нових місцях, а сторінки звуться інакше.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// Макети штампів на видимих сторінках. `held` - кнопку миші ще не відпустили, `fresh` - чи є вже малюнок сторінки.
    pub fn layout(&mut self, seen: Range<usize>, page: impl Fn(usize) -> Page, held: bool, fresh: impl Fn(Page) -> bool, mut ask: impl FnMut(Page)) -> Vec<Overlay> {
        self.lifted.take_if(|l| l.held && !held);
        let mut out = Vec::new();
        for at in seen {
            let page = page(at);
            let sheet = self.sheets.entry(page.still()).or_insert_with(|| {
                ask(page.still());
                None
            });
            let Some(sheet) = sheet else { continue };
            for one in &sheet.stamps {
                let (id, now) = (id(at, one.number), sheet.place(one, &page));
                // Доки сторінку не перемальовано, штамп видно на ній ще на старому місці.
                self.lifted.take_if(|l| l.id == id && !l.held && fresh(page));
                let (rect, from) = match &self.lifted {
                    Some(l) if l.id == id => (if l.held { l.to } else { now }, l.from),
                    _ => (now, now),
                };
                out.push(Overlay { id, page: at, texture: one.texture.id(), rect, warn: false, standing: Some(from) });
            }
        }
        out
    }

    fn find(&self, wanted: usize, page: impl Fn(usize) -> Page) -> Option<(usize, Page, &Sheet, &One)> {
        let (at, number) = (Self::page_of(wanted), (wanted - FIRST) % 256);
        let page = page(at);
        let sheet = self.sheets.get(&page.still())?.as_ref()?;
        Some((at, page, sheet, sheet.stamps.iter().find(|s| usize::from(s.number) == number)?))
    }

    /// Місце сторінки в документі за номером макета.
    pub fn page_of(id: usize) -> usize {
        (id - FIRST) / 256
    }

    /// Користувач тягне штамп: `at` - лівий верхній кут на видимій сторінці.
    pub fn drag(&mut self, wanted: usize, at: [f32; 2], page: impl Fn(usize) -> Page, size: [f32; 2]) {
        let Some((_, page, sheet, one)) = self.find(wanted, page) else { return };
        let from = sheet.place(one, &page);
        // За край сторінки штамп не виходить, хіба що він там уже був.
        let fix = |axis: usize| {
            let length = from[axis + 2] - from[axis];
            let (low, high) = (from[axis].min(0.0), (size[axis] - length).max(from[axis]));
            at[axis].clamp(low, high.max(low)) - from[axis]
        };
        let to = moved(from, [fix(0), fix(1)]);
        self.lifted = Some(Lifted { id: wanted, from, to, held: true });
    }

    /// Користувач відпустив штамп: місце сторінки в документі, номер штампа й зсув від місця у файлі в координатах PDF.
    pub fn drop(&mut self, wanted: usize, page: impl Fn(usize) -> Page) -> Option<(usize, u8, [f32; 2])> {
        let to = self.lifted.as_mut().filter(|l| l.id == wanted).map(|l| {
            l.held = false;
            l.to
        })?;
        let (at, _, sheet, one) = self.find(wanted, page)?;
        Some((at, one.number, across(sheet.turn, [to[0] - one.rect[0], to[1] - one.rect[1]])))
    }

    /// Штамп лишається там, де був.
    pub fn put_back(&mut self) {
        self.lifted = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standing_stamp_follows_the_mouse() {
        let ctx = egui::Context::default();
        for turn in 0..4 {
            let mut s = Standing::default();
            let mut page = Page::main(2);
            let mut asked = Vec::new();
            assert!(s.layout(0..1, |_| page, false, |_| true, |p| asked.push(p)).is_empty());
            assert!(s.layout(0..1, |_| page, false, |_| true, |p| asked.push(p)).is_empty());
            assert_eq!(asked, [page]);
            let stamp = Movable { number: 3, rect: [400.0, 750.0, 570.0, 845.0], size: [1, 1], rgba: vec![0; 4] };
            s.receive(&ctx, page, turn, vec![stamp]);
            let near = |a: Rect, b: Rect| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.06);
            let show = |s: &mut Standing, page: Page, held, fresh| {
                let all = s.layout(0..1, |_| page, held, |_| fresh, |_| panic!("запитано двічі"));
                (all[0].id, all[0].rect, all[0].standing.unwrap())
            };
            let (id, rect, from) = show(&mut s, page, false, true);
            assert!(is_standing(id) && rect == from);

            // Двічі поспіль; за край сторінки не виходить.
            for (at, wanted) in [([100.0, 200.0], [100.0, 200.0, 270.0, 295.0]), ([900.0, -50.0], [425.0, 0.0, 595.0, 95.0])] {
                let before = show(&mut s, page, false, true).1;
                s.drag(id, at, |_| page, [595.0, 841.0]);
                let (_, rect, from) = show(&mut s, page, true, true);
                assert!(near(rect, wanted) && near(from, before), "{turn}: {rect:?} {from:?}");
                let (place, number, by) = s.drop(id, |_| page).unwrap();
                assert_eq!((place, number), (0, 3));
                page = page.with_shift(number, by).unwrap();
                // Стара картинка сторінки ще на екрані.
                let (_, rect, from) = show(&mut s, page, false, false);
                assert!(near(rect, wanted) && near(from, before), "{turn}: {rect:?} {from:?}");
                let (_, rect, from) = show(&mut s, page, false, true);
                assert!(near(rect, wanted) && rect == from);
            }
        }
    }
}
