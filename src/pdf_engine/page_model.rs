//! Віртуальний порядок сторінок документа. Файл не змінюється до збереження.

use super::PageSize;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
    sync::Arc,
};

/// Сторінка документа: звідки вона взята і як додатково повернута.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Page {
    /// 0 - сам документ, далі - додані файли.
    pub source: u32,
    pub index: u32,
    /// Чверті оберту за годинниковою стрілкою понад `/Rotate` файлу.
    pub turn: u8,
}

impl Page {
    pub fn main(index: usize) -> Self {
        Self { source: 0, index: index as u32, turn: 0 }
    }

    pub fn is_same_sheet(&self, other: &Self) -> bool {
        (self.source, self.index) == (other.source, other.index)
    }

    /// Розмір із урахуванням повороту.
    pub fn turned(&self, [w, h]: PageSize) -> PageSize {
        if self.turn % 2 == 1 { [h, w] } else { [w, h] }
    }
}

pub type Pages = Arc<[Page]>;

pub fn main_pages(count: usize) -> Pages {
    (0..count).map(Page::main).collect()
}

/// Список сторінок із Undo/Redo. Знімок списку на 1000 сторінок займає 12 КБ,
/// тому історія зберігає знімки, а не зворотні операції.
pub struct PageModel {
    pages: Pages,
    saved: Pages,
    sizes: HashMap<u32, Arc<[PageSize]>>,
    undo: Vec<Pages>,
    redo: Vec<Pages>,
}

impl PageModel {
    pub fn new(sizes: Arc<[PageSize]>) -> Self {
        let pages = main_pages(sizes.len());
        Self { saved: pages.clone(), pages, sizes: HashMap::from([(0, sizes)]), undo: Vec::new(), redo: Vec::new() }
    }

    pub fn pages(&self) -> &Pages {
        &self.pages
    }

    pub fn size(&self, page: Page) -> PageSize {
        page.turned(self.sizes[&page.source][page.index as usize])
    }

    pub fn sizes(&self) -> Arc<[PageSize]> {
        self.pages.iter().map(|p| self.size(*p)).collect()
    }

    pub fn is_dirty(&self) -> bool {
        self.pages != self.saved
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    fn commit(&mut self, pages: Vec<Page>) {
        if self.pages[..] != pages[..] {
            self.undo.push(std::mem::replace(&mut self.pages, pages.into()));
            self.redo.clear();
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo.pop() else { return false };
        self.redo.push(std::mem::replace(&mut self.pages, previous));
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else { return false };
        self.undo.push(std::mem::replace(&mut self.pages, next));
        true
    }

    /// Кожну сторінку на свою кількість чвертей; скасовується одним кроком.
    pub fn turn(&mut self, turns: &[(usize, u8)]) {
        let mut pages = self.pages.to_vec();
        for (i, turn) in turns {
            if let Some(p) = pages.get_mut(*i) {
                p.turn = (p.turn + turn) % 4;
            }
        }
        self.commit(pages);
    }

    pub fn rotate(&mut self, which: &BTreeSet<usize>, quarter_turns: u8) {
        let mut pages = self.pages.to_vec();
        for (_, p) in pages.iter_mut().enumerate().filter(|(i, _)| which.contains(i)) {
            p.turn = (p.turn + quarter_turns) % 4;
        }
        self.commit(pages);
    }

    /// `false` - не можна видалити всі сторінки.
    pub fn delete(&mut self, which: &BTreeSet<usize>) -> bool {
        let left: Vec<Page> =
            self.pages.iter().enumerate().filter(|(i, _)| !which.contains(i)).map(|(_, p)| *p).collect();
        if left.is_empty() {
            return false;
        }
        self.commit(left);
        true
    }

    /// Переносить сторінки в проміжок перед `at` (у нумерації до переміщення). Повертає їхні нові місця.
    pub fn move_to(&mut self, which: &BTreeSet<usize>, at: usize) -> Range<usize> {
        let (mut before, mut moved, mut after) = (Vec::new(), Vec::new(), Vec::new());
        for (i, p) in self.pages.iter().enumerate() {
            let part = if which.contains(&i) { &mut moved } else if i < at { &mut before } else { &mut after };
            part.push(*p);
        }
        let new = before.len()..before.len() + moved.len();
        self.commit([before, moved, after].concat());
        new
    }

    /// Додає в кінець сторінки, які належать самому документу (протокол КЕП): це не правка,
    /// тому скасувати її не можна і документ не стає зміненим.
    pub fn append(&mut self, source: u32, sizes: Arc<[PageSize]>) {
        let new: Vec<Page> = (0..sizes.len() as u32).map(|index| Page { source, index, turn: 0 }).collect();
        self.sizes.insert(source, sizes);
        for list in [&mut self.pages, &mut self.saved].into_iter().chain(&mut self.undo).chain(&mut self.redo) {
            *list = [&list[..], &new].concat().into();
        }
    }

    /// Документ, якого ще немає на диску: закрити його без запитання не можна.
    pub fn mark_unsaved(&mut self) {
        self.saved = Arc::new([]);
    }

    /// Вставляє скан без порожніх сторінок. Пропущені лишаються в джерелі: їх поверне `restore`.
    pub fn insert_scan(&mut self, at: usize, source: u32, sizes: Arc<[PageSize]>, blank: &BTreeSet<usize>) -> Range<usize> {
        let at = at.min(self.pages.len());
        let new: Vec<Page> = (0..sizes.len())
            .filter(|i| !blank.contains(i))
            .map(|i| Page { source, index: i as u32, turn: 0 })
            .collect();
        self.sizes.insert(source, sizes);
        let range = at..at + new.len();
        self.commit([&self.pages[..at], &new, &self.pages[at..]].concat());
        range
    }

    /// Повертає пропущені сторінки скану на їхні місця: за попереднім аркушем того самого джерела.
    /// Якщо жодного з них немає, сторінки стають перед `fallback`.
    pub fn restore(&mut self, source: u32, blank: &BTreeSet<usize>, fallback: usize) -> bool {
        let Some(count) = self.sizes.get(&source).map(|s| s.len()) else { return false };
        let mut pages = self.pages.to_vec();
        for i in blank.iter().copied().filter(|i| *i < count) {
            let page = Page { source, index: i as u32, turn: 0 };
            if pages.iter().any(|p| p.is_same_sheet(&page)) {
                continue;
            }
            let own = |p: &Page, wanted: &dyn Fn(u32) -> bool| p.source == source && wanted(p.index);
            let before = (0..i as u32).rev().find_map(|n| pages.iter().position(|p| own(p, &|v| v == n)));
            let after = || (i as u32 + 1..count as u32).find_map(|n| pages.iter().position(|p| own(p, &|v| v == n)));
            let at = before.map(|b| b + 1).or_else(after).unwrap_or(fallback.min(pages.len()));
            pages.insert(at, page);
        }
        let changed = pages[..] != self.pages[..];
        self.commit(pages);
        changed
    }

    /// Вставляє всі сторінки файлів однією операцією. Повертає їхні місця.
    pub fn insert(&mut self, at: usize, sources: Vec<(u32, Arc<[PageSize]>)>) -> Range<usize> {
        let at = at.min(self.pages.len());
        let mut new = Vec::new();
        for (source, sizes) in sources {
            new.extend((0..sizes.len() as u32).map(|index| Page { source, index, turn: 0 }));
            self.sizes.insert(source, sizes);
        }
        let range = at..at + new.len();
        self.commit([&self.pages[..at], &new, &self.pages[at..]].concat());
        range
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A4: PageSize = [595.0, 842.0];

    fn order(m: &PageModel) -> Vec<(u32, u32, u8)> {
        m.pages().iter().map(|p| (p.source, p.index, p.turn)).collect()
    }

    #[test]
    fn skipped_scan_pages_return_to_their_places() {
        let mut m = PageModel::new(Arc::new([A4; 2]));
        let blank = BTreeSet::from([0, 3, 5]);
        assert_eq!(m.insert_scan(9, 4, Arc::new([A4; 6]), &blank), 2..5);
        let indexes = |m: &PageModel| m.pages().iter().filter(|p| p.source == 4).map(|p| p.index).collect::<Vec<_>>();
        assert_eq!(indexes(&m), [1, 2, 4]);
        assert!(m.restore(4, &blank, 0));
        assert_eq!(indexes(&m), [0, 1, 2, 3, 4, 5]);
        assert_eq!(m.pages()[0], Page::main(0));
        assert!(!m.restore(4, &blank, 0) && !m.restore(9, &blank, 0));
        assert!(m.undo() && indexes(&m) == [1, 2, 4] && m.undo() && m.pages().len() == 2);
        // Усі сторінки порожні.
        let all = (0..2).collect();
        assert_eq!(m.insert_scan(1, 5, Arc::new([A4; 2]), &all), 1..1);
        assert!(!m.is_dirty() && m.restore(5, &all, 1));
        assert_eq!(order(&m), [(0, 0, 0), (5, 0, 0), (5, 1, 0), (0, 1, 0)]);
        let mut fresh = PageModel::new(Arc::new([A4]));
        fresh.mark_unsaved();
        assert!(fresh.is_dirty());
    }

    #[test]
    fn edits_and_full_undo() {
        let mut m = PageModel::new(vec![A4; 5].into());
        assert!(!m.is_dirty() && !m.undo());
        // Група 1 і 3 переїжджає в кінець, потім назад перед другу сторінку.
        assert_eq!(m.move_to(&[0, 2].into(), 5), 3..5);
        assert_eq!(order(&m), [(0, 1, 0), (0, 3, 0), (0, 4, 0), (0, 0, 0), (0, 2, 0)]);
        assert_eq!(m.move_to(&[3, 4].into(), 1), 1..3);
        assert_eq!(order(&m), [(0, 1, 0), (0, 0, 0), (0, 2, 0), (0, 3, 0), (0, 4, 0)]);

        assert_eq!(m.insert(1, vec![(1, vec![A4; 2].into()), (2, vec![[842.0, 595.0]].into())]), 1..4);
        assert_eq!(m.pages().len(), 8);
        m.rotate(&[3].into(), 3);
        assert_eq!((order(&m)[3], m.sizes()[3]), ((2, 0, 3), A4));
        assert!(m.delete(&[1, 2].into()));
        assert!(!m.delete(&(0..6).collect()));
        assert_eq!(order(&m)[..3], [(0, 1, 0), (2, 0, 3), (0, 0, 0)]);

        let last = order(&m);
        while m.undo() {}
        assert!(!m.is_dirty() && order(&m)[4] == (0, 4, 0));
        while m.redo() {}
        assert_eq!(order(&m), last);
        // Нова дія після Undo відкидає Redo.
        m.undo();
        m.rotate(&[0].into(), 1);
        assert!(!m.can_redo());
    }

    #[test]
    fn appended_pages_belong_to_the_document() {
        let mut m = PageModel::new(vec![A4; 2].into());
        m.append(1, vec![A4].into());
        assert!(!m.is_dirty() && !m.can_undo());
        assert_eq!(order(&m), [(0, 0, 0), (0, 1, 0), (1, 0, 0)]);
        // Правки, зроблені ще до появи протоколу, скасовуються, а протокол лишається.
        m.delete(&[0].into());
        m.append(2, vec![A4].into());
        m.undo();
        assert!(!m.is_dirty());
        assert_eq!(order(&m), [(0, 0, 0), (0, 1, 0), (1, 0, 0), (2, 0, 0)]);
    }

    #[test]
    fn dropping_in_place_changes_nothing() {
        let mut m = PageModel::new(vec![A4; 4].into());
        for at in [1, 2, 3] {
            assert_eq!(m.move_to(&[1, 2].into(), at), 1..3);
        }
        m.rotate(&[0].into(), 0);
        assert!(!m.can_undo() && !m.is_dirty());
        for _ in 0..4 {
            m.rotate(&[0].into(), 1);
        }
        assert!(m.can_undo() && !m.is_dirty());
    }
}
