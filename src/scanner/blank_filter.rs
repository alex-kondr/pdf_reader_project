//! Порожні звороти після двостороннього сканування.
//!
//! Помилка в бік «не порожня» нешкідлива, тому сторінка вважається порожньою, лише коли темного
//! мало загалом і воно ніде не скупчене: короткий підпис займає менше ніж 0,1% аркуша.

const MARGIN_MM: f32 = 10.0;
const TILE_MM: f32 = 5.0;
/// Частка темного в клітинці, від якої там щось написано.
const MARKED: f32 = 0.02;
/// Стільки клітинок ще можуть займати пил і скоба.
const SPECKS: usize = 3;
const CONTRAST: u8 = 40;

/// `limit` - частка темних точок у відсотках. `gray` - рядки по `width` точок.
pub fn is_blank(gray: &[u8], width: usize, dpi: f32, limit: f32) -> bool {
    let height = gray.len() / width.max(1);
    let px = |mm: f32| (mm * dpi / 25.4).round() as usize;
    // Тіні краю аркуша не рахуються; на дрібних сканах поле не з'їдає всього.
    let (mx, my) = (px(MARGIN_MM).min(width / 6).max(1), px(MARGIN_MM).min(height / 6).max(1));
    if width < 8 || height < 8 {
        return false;
    }
    let mut histogram = [0u32; 256];
    for row in gray.chunks_exact(width).take(height - my).skip(my) {
        row[mx..width - mx].iter().for_each(|v| histogram[*v as usize] += 1);
    }
    let total: u32 = histogram.iter().sum();
    let mut seen = 0;
    let paper = histogram.iter().position(|n| { seen += n; seen * 2 > total }).unwrap_or(255) as u8;
    // Темний аркуш - фотографія або кольоровий бланк.
    if paper < 100 {
        return false;
    }
    let threshold = u32::from(paper - CONTRAST) * 9;
    let tile = px(TILE_MM).max(4);
    let columns = (width - 2 * mx).div_ceil(tile);
    let mut tiles = vec![0u32; columns * (height - 2 * my).div_ceil(tile)];
    let mut sums = vec![0u32; width];
    for y in my..height - my {
        // Середнє 3x3 прибирає поодинокі точки.
        let rows = [y - 1, y, y + 1].map(|y| &gray[y * width..(y + 1) * width]);
        for (x, sum) in sums.iter_mut().enumerate() {
            *sum = u32::from(rows[0][x]) + u32::from(rows[1][x]) + u32::from(rows[2][x]);
        }
        let line = &mut tiles[(y - my) / tile * columns..];
        for x in mx..width - mx {
            if sums[x - 1] + sums[x] + sums[x + 1] < threshold {
                line[(x - mx) / tile] += 1;
            }
        }
    }
    let dark: u32 = tiles.iter().sum();
    let marked = tiles.iter().filter(|n| **n as f32 > MARKED * (tile * tile) as f32).count();
    dark as f32 * 100.0 < limit * total as f32 && marked <= SPECKS
}

#[cfg(test)]
mod tests {
    use super::*;

    const DPI: f32 = 150.0;
    const W: usize = 1240;
    const H: usize = 1754;

    /// Сіруватий папір із шумом сканера.
    fn paper() -> Vec<u8> {
        let mut seed = 7u32;
        (0..W * H)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                215 + (seed >> 28) as u8
            })
            .collect()
    }

    fn rect(page: &mut [u8], [x, y, w, h]: [usize; 4], value: u8) {
        (y..y + h).for_each(|y| page[y * W + x..y * W + x + w].fill(value));
    }

    fn blank(page: &[u8]) -> bool {
        is_blank(page, W, DPI, 0.35)
    }

    #[test]
    fn empty_backs_are_dropped() {
        assert!(blank(&paper()));
        assert!(blank(&vec![255; W * H]));
        // Тінь краю, пил і слід від скоби.
        let mut page = paper();
        rect(&mut page, [0, 0, 40, H], 60);
        rect(&mut page, [0, H - 30, W, 30], 20);
        rect(&mut page, [90, 90, 3, 50], 70);
        for i in 0..200 {
            page[(i * 7919 + 100_000) % (W * H)] = 0;
        }
        assert!(blank(&page));
    }

    #[test]
    fn faint_content_is_kept() {
        // Один короткий рядок тексту: 25 літер по 1,2 x 2 мм зі штрихами 2 точки - 0,06% аркуша.
        let mut page = paper();
        for i in 0..25 {
            rect(&mut page, [300 + i * 13, 800, 2, 12], 90);
            rect(&mut page, [300 + i * 13, 804, 7, 2], 90);
        }
        assert!(!blank(&page));
        // Блідий підпис олівцем: навскісна лінія завдовжки 6 см.
        let mut page = paper();
        for i in 0..350 {
            rect(&mut page, [400 + i, 1200 + i / 4, 2, 2], 150);
        }
        assert!(!blank(&page));
        // Темний бланк чи фотографія.
        assert!(!blank(&vec![80; W * H]));
    }
}
