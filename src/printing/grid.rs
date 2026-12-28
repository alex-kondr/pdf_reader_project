//! Кілька сторінок на одному боці аркуша. Те саме розташування бере і принтер, і прев'ю.

use crate::pdf_engine::PageSize;

/// Скільки сторінок можна розмістити на боці.
pub const CHOICES: [usize; 6] = [1, 2, 4, 6, 8, 16];
/// Проміжок між сторінками в пунктах, 3 мм.
const GAP: f32 = 8.5;

/// Місце сторінки на боці: `rect` у пунктах від кута поля друку, `turn` - чверті повороту.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    pub rect: [f32; 4],
    pub turn: u8,
}

/// Бік аркуша так, як його читають. Альбомний на книжковому папері друкується повернутим.
#[derive(Clone, Debug)]
pub struct Side {
    pub size: PageSize,
    pub cells: Vec<Cell>,
}

impl Side {
    pub fn is_landscape(&self) -> bool {
        self.size[0] > self.size[1]
    }

    /// Ті самі місця на полі друку `printable`, у якого аркуш може лежати іншим боком.
    pub fn on_paper(&self, printable: PageSize) -> Vec<Cell> {
        if self.is_landscape() == (printable[0] > printable[1]) {
            return self.cells.clone();
        }
        let turned = |c: &Cell| {
            let [x, y, w, h] = c.rect;
            Cell { rect: [y, self.size[0] - x - w, h, w], turn: (c.turn + 3) % 4 }
        };
        self.cells.iter().map(turned).collect()
    }
}

/// Менша й більша кількість рядків або стовпців.
fn grid(per_side: usize) -> [usize; 2] {
    match per_side {
        0 | 1 => [1, 1],
        2 => [1, 2],
        3 | 4 => [2, 2],
        5 | 6 => [2, 3],
        7 | 8 => [2, 4],
        _ => [4, 4],
    }
}

/// Місця для сторінок завдання, по `per_side` на боці, зліва направо й зверху вниз. `fit` - повертати сторінки й аркуш
/// так, щоб сторінки були якнайбільшими; без нього вони стоять рівно, а аркуш - як перша з них.
/// Положення аркуша й сітка спільні для всіх боків: інакше надруковане з двох боків незручно гортати.
pub fn arrange(sizes: &[PageSize], per_side: usize, printable: PageSize, fit: bool) -> Vec<Side> {
    let [short, long] = [printable[0].min(printable[1]), printable[0].max(printable[1])];
    let first_is_landscape = sizes.first().is_some_and(|s| s[0] > s[1]);
    let [a, b] = grid(per_side);
    let mut best: Option<(f32, usize, Vec<Side>)> = None;
    for landscape in [false, true] {
        if !fit && landscape != first_is_landscape {
            continue;
        }
        let size = if landscape { [long, short] } else { [short, long] };
        for count in [[a, b], [b, a]] {
            let sides: Vec<_> = sizes.chunks(per_side.max(1)).map(|pages| Side { size, cells: cells(pages, count, size, fit) }).collect();
            let all = || sides.iter().flat_map(|s| &s.cells);
            let area: f32 = all().map(|c| c.rect[2] * c.rect[3]).sum();
            let turned = all().filter(|c| c.turn != 0).count();
            // За однакового розміру краще те, де менше повернутих сторінок.
            let better = best.as_ref().is_none_or(|(most, least, _)| area > most * 1.01 || (area > most * 0.99 && turned < *least));
            if better {
                best = Some((area, turned, sides));
            }
        }
    }
    best.map_or_else(Vec::new, |b| b.2)
}

fn cells(sizes: &[PageSize], count: [usize; 2], size: PageSize, fit: bool) -> Vec<Cell> {
    let cell = [0, 1].map(|i| (size[i] - GAP * (count[i] - 1) as f32) / count[i] as f32);
    let place = |(index, page): (usize, &PageSize)| {
        let page = page.map(|v| v.max(1.0));
        let scale = |[w, h]: PageSize| (cell[0] / w).min(cell[1] / h);
        let lying = [page[1], page[0]];
        // Верх повернутої сторінки - ліворуч, як і для однієї сторінки на аркуші.
        let (page, turn) = if fit && scale(lying) > scale(page) * 1.01 { (lying, 3) } else { (page, 0) };
        let scale = if fit { scale(page) } else { scale(page).min(1.0) };
        let at = [index % count[0], index / count[0]];
        let [w, h] = page.map(|v| v * scale);
        let start = |i: usize, side: f32| at[i] as f32 * (cell[i] + GAP) + (cell[i] - side) / 2.0;
        Cell { rect: [start(0, w), start(1, h), w, h], turn }
    };
    sizes.iter().enumerate().map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A4: PageSize = [595.0, 842.0];
    const LYING: PageSize = [842.0, 595.0];
    const FIELD: PageSize = [571.0, 818.0];

    fn one(sizes: &[PageSize], per_side: usize, fit: bool) -> Side {
        let mut sides = arrange(sizes, per_side, FIELD, fit);
        assert_eq!(sides.len(), 1);
        sides.remove(0)
    }

    fn check(side: &[Cell], field: PageSize) {
        for (i, a) in side.iter().enumerate() {
            let [x, y, w, h] = a.rect;
            assert!(x > -0.1 && y > -0.1 && x + w < field[0] + 0.1 && y + h < field[1] + 0.1, "{a:?} {field:?}");
            for b in &side[i + 1..] {
                let [p, q, r, s] = b.rect;
                assert!(x + w <= p || p + r <= x || y + h <= q || q + s <= y, "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn pages_never_overlap_or_leave_the_paper() {
        let kinds = [A4, LYING, [298.0, 420.0], [300.0, 2000.0], [2400.0, 1700.0]];
        for per_side in CHOICES {
            for count in 1..=per_side {
                for shift in 0..kinds.len() {
                    let sizes: Vec<_> = (0..count).map(|i| kinds[(i + shift) % kinds.len()]).collect();
                    for fit in [false, true] {
                        let side = one(&sizes, per_side, fit);
                        assert_eq!(side.cells.len(), count);
                        check(&side.cells, side.size);
                        for field in [FIELD, [FIELD[1], FIELD[0]]] {
                            check(&side.on_paper(field), field);
                        }
                        // Пропорції сторінки не змінюються.
                        for (cell, size) in side.cells.iter().zip(&sizes) {
                            let [w, h] = if cell.turn == 0 { *size } else { [size[1], size[0]] };
                            assert!((cell.rect[2] / cell.rect[3] / (w / h) - 1.0).abs() < 0.01);
                            assert!(fit || cell.turn == 0);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fitting_turns_pages_to_make_them_bigger() {
        let width = |sizes: &[PageSize], per_side, fit| {
            let side = one(sizes, per_side, fit);
            (side.is_landscape(), side.cells.iter().map(|c| c.rect[2].min(c.rect[3])).fold(f32::MAX, f32::min))
        };
        // Дві книжкові сторінки: без підгонки одна під одною, з нею - поруч на альбомному аркуші.
        let (plain, small) = width(&[A4; 2], 2, false);
        let (turned, big) = width(&[A4; 2], 2, true);
        assert!(!plain && turned && big > small * 1.35, "{small} {big}");
        // Вісім - так само, а чотири й шістнадцять уже стоять найкраще.
        assert!(width(&[A4; 8], 8, true).1 > width(&[A4; 8], 8, false).1 * 1.35);
        for n in [4, 16] {
            assert_eq!(width(&vec![A4; n], n, true), width(&vec![A4; n], n, false));
        }
        // Альбомна серед книжкових повертається й стає такою ж великою.
        let side = one(&[A4, LYING, A4, A4], 4, true);
        assert_eq!(side.cells.iter().map(|c| c.turn).collect::<Vec<_>>(), [0, 3, 0, 0]);
        assert!((side.cells[1].rect[2] - side.cells[0].rect[2]).abs() < 0.5);
        // Самі альбомні лишаються прямо, повертається аркуш.
        let side = one(&[LYING; 4], 4, true);
        assert!(side.is_landscape() && side.cells.iter().all(|c| c.turn == 0));
        // Маленьку сторінку збільшує лише підгонка.
        assert!(width(&[[100.0, 140.0]], 4, false).1 < 101.0 && width(&[[100.0, 140.0]], 4, true).1 > 250.0);
    }

    #[test]
    fn all_sides_of_a_job_lie_the_same_way() {
        // На другому боці порівну книжкових і альбомних.
        let sides = arrange(&[A4, A4, LYING, A4, A4], 2, FIELD, true);
        assert_eq!(sides.iter().map(|s| s.cells.len()).collect::<Vec<_>>(), [2, 2, 1]);
        assert!(sides.iter().all(Side::is_landscape));
        assert_eq!(sides[1].cells.iter().map(|c| c.turn).collect::<Vec<_>>(), [3, 0]);
        assert!(arrange(&[], 4, FIELD, true).is_empty());
    }

    #[test]
    fn landscape_side_is_turned_on_portrait_paper() {
        let side = one(&[A4; 2], 2, true);
        // Перша сторінка - ліворуч, друга - праворуч.
        assert!(side.cells[0].rect[0] < side.cells[1].rect[0]);
        let paper = side.on_paper(FIELD);
        // Верх аркуша - біля лівого краю паперу, тож перша сторінка внизу.
        assert!(paper[0].rect[1] > paper[1].rect[1] && paper.iter().all(|c| c.turn == 3));
        assert_eq!(side.on_paper([FIELD[1], FIELD[0]]), side.cells);
    }
}
