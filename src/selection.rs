//! Виділення тексту й рамка поверх сторінок. Координати - пункти сторінки.

use crate::pdf_engine::{
    TextPos,
    text_layer::{PageText, PtRect},
};
use std::{collections::HashMap, ops::Range, sync::Arc};

/// Сторінка й точка на ній; точка може бути й поза аркушем.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub page: usize,
    pub at: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Char,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lasso {
    pub from: Place,
    pub to: [f32; 2],
}

/// Менша рамка - випадковий рух миші.
const MIN_LASSO: f32 = 3.0;

impl Lasso {
    pub fn rect(&self, [w, h]: [f32; 2]) -> Option<PtRect> {
        let (a, b) = (self.from.at, self.to);
        let r = [
            a[0].min(b[0]).clamp(0.0, w),
            a[1].min(b[1]).clamp(0.0, h),
            a[0].max(b[0]).clamp(0.0, w),
            a[1].max(b[1]).clamp(0.0, h),
        ];
        (r[2] - r[0] >= MIN_LASSO && r[3] - r[1] >= MIN_LASSO).then_some(r)
    }
}

/// Стільки сторінок тексту тримаємо біля поточної.
const KEEP_AROUND: usize = 20;

#[derive(Default)]
pub struct Selection {
    /// `None` - запит уже надіслано; `true` - картинки на сторінці теж прочитано.
    texts: HashMap<usize, Option<(Arc<PageText>, bool)>>,
    range: Option<(TextPos, TextPos)>,
    /// Точки, з яких рахується `range`; чекають, доки завантажиться текст обох сторінок.
    points: Option<(Place, Place, Unit)>,
}

impl Selection {
    /// `true` - текст треба запросити в рушія.
    pub fn need_text(&mut self, page: usize) -> bool {
        if self.texts.contains_key(&page) {
            return false;
        }
        self.texts.retain(|p, text| text.is_none() || p.abs_diff(page) <= KEEP_AROUND);
        self.texts.insert(page, None);
        true
    }

    /// `last` - іншого тексту в цієї сторінки вже не буде. Місця символів, відомих раніше, у ньому ті самі.
    pub fn set_text(&mut self, page: usize, text: Arc<PageText>, last: bool) {
        self.texts.insert(page, Some((text, last)));
        self.resolve();
    }

    pub fn text(&self, page: usize) -> Option<&Arc<PageText>> {
        self.texts.get(&page)?.as_ref().map(|(text, _)| text)
    }

    /// Прочитати текст сторінок знову: документ збережено.
    pub fn reload(&mut self) {
        self.texts.clear();
    }

    pub fn clear(&mut self) {
        (self.range, self.points) = (None, None);
    }

    pub fn select_all(&mut self, pages: usize) {
        self.points = None;
        self.range = Some(((0, 0), (pages - 1, usize::MAX)));
    }

    pub fn select(&mut self, from: Place, to: Place, unit: Unit) {
        self.points = Some((from, to, unit));
        self.resolve();
    }

    /// Сторінки, без тексту яких виділення ще не визначене.
    pub fn pending_pages(&self) -> Vec<usize> {
        self.points.map_or(Vec::new(), |(a, b, _)| vec![a.page, b.page])
    }

    /// Текст, за яким уже можна визначити місце. Точка на ще не розпізнаній картинці чекає.
    fn ready(&self, place: Place) -> Option<&PageText> {
        let (text, last) = self.texts.get(&place.page)?.as_ref()?;
        (*last || text.is_near(place.at)).then_some(text)
    }

    fn resolve(&mut self) {
        let Some((from, to, unit)) = self.points else { return };
        let (Some(a), Some(b)) = (self.ready(from), self.ready(to)) else { return };
        let span = |text: &PageText, place: Place| match unit {
            Unit::Char => {
                let caret = text.caret_at(place.at);
                caret..caret
            }
            Unit::Word => text.word_at(place.at),
            Unit::Line => text.line_at(place.at),
        };
        let (a, b) = (span(a, from), span(b, to));
        let start = (from.page, a.start).min((to.page, b.start));
        let end = (from.page, a.end).max((to.page, b.end));
        self.range = (start != end).then_some((start, end));
        self.points = None;
    }

    pub fn range(&self) -> Option<(TextPos, TextPos)> {
        self.range
    }

    /// Виділена частина сторінки.
    pub fn on_page(&self, page: usize) -> Option<Range<usize>> {
        let (from, to) = self.range?;
        (from.0..=to.0).contains(&page).then(|| {
            let start = if page == from.0 { from.1 } else { 0 };
            let end = if page == to.0 { to.1 } else { usize::MAX };
            start..end
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::text_layer::RawChar;

    fn text(s: &str) -> Arc<PageText> {
        let chars = s.chars().enumerate().map(|(i, c)| RawChar {
            unicode: c.into(),
            map_error: false,
            hidden: false,
            size: 0.0,
            rect: [i as f32 * 10.0, 0.0, i as f32 * 10.0 + 10.0, 20.0],
        });
        Arc::new(PageText::new(chars.collect()))
    }

    #[test]
    fn selection_waits_for_text_and_spans_pages() {
        let mut s = Selection::default();
        let place = |page, x| Place { page, at: [x, 10.0] };
        // Тягнемо знизу вгору: порядок має виправитися.
        s.select(place(2, 21.0), place(0, 11.0), Unit::Char);
        assert_eq!((s.range(), s.pending_pages()), (None, vec![2, 0]));
        assert!(s.need_text(2) && !s.need_text(2));
        s.set_text(2, text("третя"), true);
        s.set_text(0, text("перша"), true);
        assert_eq!(s.range(), Some(((0, 1), (2, 2))));
        assert_eq!((s.on_page(0), s.on_page(1), s.on_page(2)), (Some(1..usize::MAX), Some(0..usize::MAX), Some(0..2)));
        assert_eq!(s.on_page(3), None);

        s.set_text(0, text("два слова"), true);
        s.select(place(0, 55.0), place(0, 55.0), Unit::Word);
        assert_eq!(s.range(), Some(((0, 4), (0, 9))));
        s.select(place(0, 11.0), place(0, 12.0), Unit::Char);
        assert_eq!(s.range(), None);
    }

    #[test]
    fn picture_waits_for_recognition() {
        let mut s = Selection::default();
        let place = |x, y| Place { page: 0, at: [x, y] };
        s.set_text(0, text("текст"), false);
        s.select(place(1.0, 10.0), place(29.0, 10.0), Unit::Char);
        assert_eq!(s.range(), Some(((0, 0), (0, 3))));
        s.clear();
        // Нижче - картинка, яку ще не прочитано: найближчий рядок тексту не підходить.
        s.select(place(1.0, 200.0), place(29.0, 200.0), Unit::Char);
        assert_eq!((s.range(), s.pending_pages()), (None, vec![0, 0]));
        let words = PageText::from_words(&[vec![("скан".into(), [0.0, 190.0, 40.0, 210.0])]]);
        s.set_text(0, Arc::new(text("текст").over(&words)), true);
        assert_eq!(s.range(), Some(((0, 6), (0, 9))));
    }

    #[test]
    fn lasso_is_clamped_to_page() {
        let lasso = |to| Lasso { from: Place { page: 0, at: [100.0, 50.0] }, to };
        assert_eq!(lasso([-20.0, 900.0]).rect([595.0, 842.0]), Some([0.0, 50.0, 100.0, 842.0]));
        assert_eq!(lasso([101.0, 300.0]).rect([595.0, 842.0]), None);
    }
}
