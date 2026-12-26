//! Обробка сканованого аркуша: відбілювання паперу, зменшення, відділення тексту від кольорового тла.

/// Растр: 1 канал (сірий) або 3 (RGB).
#[derive(Clone)]
pub struct Raster {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pub data: Vec<u8>,
}

pub fn luma(p: &[u8]) -> u8 {
    match p {
        [r, g, b, ..] => ((u32::from(*r) * 77 + u32::from(*g) * 150 + u32::from(*b) * 29) >> 8) as u8,
        [v, ..] => *v,
        [] => 0,
    }
}

/// Значення, нижче за яке лежить `share` точок гістограми.
fn percentile(histogram: &[u32; 256], share: f32) -> u8 {
    let limit = (histogram.iter().sum::<u32>() as f32 * share) as u32;
    let mut seen = 0;
    histogram.iter().position(|n| { seen += n; seen > limit }).unwrap_or(255) as u8
}

impl Raster {
    fn histogram(&self, channel: Option<usize>, keep: impl Fn(u8) -> bool) -> [u32; 256] {
        // Для статистики досить кожного четвертого рядка.
        let step = if self.height > 1000 { 4 } else { 1 };
        let mut out = [0; 256];
        for row in self.data.chunks_exact(self.width * self.channels).step_by(step) {
            for p in row.chunks_exact(self.channels) {
                let l = luma(p);
                if keep(l) {
                    out[channel.map_or(l, |c| p[c]) as usize] += 1;
                }
            }
        }
        out
    }

    /// Папір стає білим, літери - темнішими. Фотографії без світлого тла не змінюються.
    pub fn whiten(&mut self) {
        const NOISE: f32 = 22.0;
        const BLACK: f32 = 30.0;
        const SPREAD: usize = 14;
        let all = self.histogram(None, |_| true);
        // Папір - це пік гістограми: багато точок майже однакової світлості. У фотографії піка немає.
        let around = |v: usize| all[v - SPREAD..(v + SPREAD + 1).min(256)].iter().sum::<u32>();
        let paper = (150..256).max_by_key(|v| around(*v)).unwrap_or(255);
        if around(paper) * 4 < all.iter().sum::<u32>() {
            return;
        }
        let paper = paper as u8;
        // Кожен канал окремо: жовтуватий папір теж стає білим, а печатка зберігає колір.
        let own: Vec<u8> = (0..self.channels)
            .map(|c| percentile(&self.histogram(Some(c), |l| l.abs_diff(paper) <= 12), 0.5))
            .collect();
        if let [r, _, b] = own[..] {
            // Папір буває теплим, а однаково світле небо на фото - синє чи строкате.
            const COOL: u8 = 25;
            const WARM: u8 = 75;
            let same = |p: &[u8]| p.iter().zip(&own).all(|(v, o)| v.abs_diff(*o) <= 20);
            let share = self.data.chunks_exact(3).filter(|p| same(p)).count() * 4;
            if b.saturating_sub(r) > COOL || r.saturating_sub(b) > WARM || share < self.width * self.height {
                return;
            }
        }
        let tables: Vec<[u8; 256]> = own
            .iter()
            .map(|own| {
                let white = (f32::from(*own) - NOISE).max(BLACK + 60.0);
                std::array::from_fn(|v| ((v as f32 - BLACK) * 255.0 / (white - BLACK)).clamp(0.0, 255.0) as u8)
            })
            .collect();
        match &tables[..] {
            [r, g, b] => self.data.as_chunks_mut::<3>().0.iter_mut().for_each(|p| {
                *p = [r[p[0] as usize], g[p[1] as usize], b[p[2] as usize]];
            }),
            _ => self.data.iter_mut().for_each(|v| *v = tables[0][*v as usize]),
        }
    }

    /// Те саме зображення з точністю до заокруглень різних розпакувальників.
    pub fn is_close_to(&self, other: &Self) -> bool {
        let shape = |r: &Self| (r.width, r.height, r.channels);
        let step = self.channels * 7;
        let pairs = || self.data.iter().zip(&other.data).step_by(step).chain(self.data.iter().zip(&other.data).skip(step - 1).step_by(step));
        shape(self) == shape(other) && pairs().map(|(a, b)| u64::from(a.abs_diff(*b))).sum::<u64>() <= 3 * pairs().count() as u64
    }

    pub fn gray(&self) -> Self {
        let data = match self.channels {
            3 => self.data.as_chunks::<3>().0.iter().map(|p| luma(p)).collect(),
            _ => self.data.clone(),
        };
        Self { channels: 1, data, ..*self }
    }

    /// Зменшення фільтром Катмулла-Рома: літери лишаються різкими.
    pub fn resize(&self, width: usize, height: usize) -> Self {
        use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::{Image, ImageRef}};
        let kind = if self.channels == 1 { PixelType::U8 } else { PixelType::U8x3 };
        let mut out = Image::new(width as u32, height as u32, kind);
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
        ImageRef::new(self.width as u32, self.height as u32, &self.data, kind)
            .ok()
            .and_then(|image| Resizer::new().resize(&image, &mut out, &options).ok())
            .expect("розміри растра відповідають його даним");
        Self { width, height, channels: self.channels, data: out.into_vec() }
    }

    /// Середнє за квадратом 5x5; лише для сірого.
    fn blurred(&self) -> Vec<u8> {
        const R: usize = 2;
        let (w, h) = (self.width, self.height);
        let mut columns = vec![0u32; w];
        let add = |columns: &mut [u32], y: usize, sign: u32| {
            columns.iter_mut().zip(&self.data[y * w..(y + 1) * w]).for_each(|(c, v)| *c = c.wrapping_add(sign.wrapping_mul((*v).into())));
        };
        (0..R.min(h)).for_each(|y| add(&mut columns, y, 1));
        let mut out = Vec::with_capacity(w * h);
        for y in 0..h {
            if y + R < h {
                add(&mut columns, y + R, 1);
            }
            if y > R {
                add(&mut columns, y - R - 1, u32::MAX);
            }
            let rows = ((y + R + 1).min(h) - y.saturating_sub(R)) as u32;
            let mut edge = |x: usize| {
                let near = &columns[x.saturating_sub(R)..(x + R + 1).min(w)];
                out.push((near.iter().sum::<u32>() / (rows * near.len() as u32)) as u8);
            };
            if rows as usize == 2 * R + 1 && w > 2 * R {
                (0..R).for_each(&mut edge);
                // Те саме ділення на 25, але множенням: так рядок рахується векторно.
                out.extend(columns.windows(2 * R + 1).map(|n| ((n[0] + n[1] + n[2] + n[3] + n[4]) * 5243 >> 17) as u8));
                (w - R..w).for_each(|x| {
                    let near = &columns[x - R..w];
                    out.push((near.iter().sum::<u32>() / (rows * near.len() as u32)) as u8);
                });
            } else {
                (0..w).for_each(edge);
            }
        }
        out
    }

    /// Зменшення з `from` до `to` DPI. Збільшення лише додало б байтів, тому його немає.
    pub fn at_dpi(&self, from: f32, to: f32) -> Self {
        if to >= from * 0.95 {
            return self.clone();
        }
        let side = |v: usize| ((v as f32 * to / from).round() as usize).max(1);
        self.resize(side(self.width), side(self.height))
    }
}

/// Клітинка аналізу: 1/9 дюйма, трохи більша за літеру.
const CELLS_PER_INCH: f32 = 9.0;
const SATURATED: u8 = 28;

/// Що де на аркуші: клітинки з кольором і клітинки з півтонами (фотографії).
pub struct Map {
    cell: f32,
    columns: usize,
    color: Vec<bool>,
    photo: Vec<bool>,
}

impl Map {
    pub fn new(image: &Raster, gray: &Raster, dpi: f32) -> Self {
        let cell = (dpi / CELLS_PER_INCH).max(4.0);
        let count = |v: usize| (v as f32 / cell).ceil() as usize;
        let (columns, rows) = (count(image.width), count(image.height));
        let mut photo = Vec::with_capacity(columns * rows);
        let mut color = Vec::with_capacity(columns * rows);
        let edge = |i: usize, max: usize| ((i as f32 * cell) as usize).min(max);
        for r in 0..rows {
            for k in 0..columns {
                let (ys, xs) = (edge(r, gray.height)..edge(r + 1, gray.height), edge(k, gray.width)..edge(k + 1, gray.width));
                let area = (ys.len() * xs.len()).max(1);
                let middle = ys
                    .clone()
                    .map(|y| gray.data[y * gray.width..][xs.clone()].iter().filter(|v| (70..170).contains(*v)).count())
                    .sum::<usize>();
                photo.push(middle * 5 > area * 2);
                color.push(image.channels == 3 && is_colored(image, ys, xs));
            }
        }
        Self { cell, columns, color, photo }
    }

    /// Чи є на аркуші печатка, підпис синьою ручкою тощо.
    pub fn has_color(&self) -> bool {
        self.color.iter().filter(|c| **c).count() >= 3
    }

    /// Аркуш здебільшого з фотографій: поділ на текст і тло його зіпсував би.
    pub fn is_photo(&self) -> bool {
        self.photo.iter().filter(|p| **p).count() * 4 > self.photo.len()
    }

    /// Сірий аркуш, на якому лишився тільки чорний текст: фотографії та кольорові точки зафарбовано білим.
    pub fn text_only(&self, image: &Raster, gray: &Raster) -> Raster {
        const COLORED: u8 = 48;
        let mut out = gray.clone();
        for (y, row) in out.data.chunks_exact_mut(gray.width).enumerate() {
            let line = (y as f32 / self.cell) as usize * self.columns;
            for (x, v) in row.iter_mut().enumerate().filter(|(_, v)| **v < 255) {
                let at = line + ((x as f32 / self.cell) as usize).min(self.columns - 1);
                let colored = || match image.data[(y * image.width + x) * image.channels..] {
                    [r, g, b, ..] => r.max(g).max(b) - r.min(g).min(b) > COLORED,
                    _ => false,
                };
                if self.photo[at] || (self.color[at] && colored()) {
                    *v = 255;
                }
            }
        }
        out
    }
}

/// Усереднення 4x4 гасить кольорову облямівку, яку сканер дає чорним літерам.
fn is_colored(image: &Raster, ys: std::ops::Range<usize>, xs: std::ops::Range<usize>) -> bool {
    let (mut blocks, mut colored) = (0, 0);
    for y in ys.clone().step_by(4) {
        for x in xs.clone().step_by(4) {
            let mut sum = [0u32; 3];
            let mut n = 0;
            for yy in y..(y + 4).min(ys.end) {
                for p in image.data[(yy * image.width + x) * 3..(yy * image.width + (x + 4).min(xs.end)) * 3].as_chunks::<3>().0 {
                    (0..3).for_each(|c| sum[c] += u32::from(p[c]));
                    n += 1;
                }
            }
            let [r, g, b] = sum.map(|v| v / n.max(1));
            blocks += 1;
            colored += usize::from(r.max(g).max(b) - r.min(g).min(b) > SATURATED.into());
        }
    }
    colored * 20 > blocks
}

/// Чорні точки шару тексту та його ширина.
pub fn ink(text: &Raster, dpi: f32, to: f32) -> (Vec<bool>, usize) {
    // Тонкі штрихи після сканування сірі. Поріг вищий за середину, а різкість додає їм ваги,
    // інакше зникає перекладинка в «н» і літера стає схожою на «п».
    const THRESHOLD: i32 = 190;
    let small = text.at_dpi(dpi, to);
    let soft = small.blurred();
    (small.data.iter().zip(soft).map(|(v, s)| 2 * i32::from(*v) - i32::from(s) < THRESHOLD).collect(), small.width)
}

/// Усе, крім чорного тексту: печатки, підписи, фотографії, бліді написи. `None` - там чистий папір.
pub fn back(image: &Raster, text_only: &Raster, dpi: f32, to: f32) -> Option<Raster> {
    const EDGE: u8 = 200;
    let (w, h, c) = (image.width, image.height, image.channels);
    // Літера разом із розмитим краєм, інакше довкола тексту лишилися б сірі тіні.
    let reach = (dpi / 130.0).round().max(1.0) as usize;
    let mut text = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            if text_only.data[y * w + x] < EDGE {
                let (x0, x1) = (x.saturating_sub(reach), (x + reach + 1).min(w));
                text[y * w + x0..y * w + x1].fill(true);
            }
        }
    }
    let sideways = text.clone();
    for d in 1..=reach {
        let shift = d * w;
        if shift < text.len() {
            text[shift..].iter_mut().zip(&sideways).for_each(|(t, s)| *t |= s);
            text.iter_mut().zip(&sideways[shift..]).for_each(|(t, s)| *t |= s);
        }
    }
    // Точки печатки біля самої літери належать тлу, навіть якщо їх накрив розмитий край.
    for ((t, own), p) in text.iter_mut().zip(&text_only.data).zip(image.data.chunks_exact(c)) {
        *t = *t && (*own < 255 || luma(p) >= EDGE);
    }
    let side = |v: usize| ((v as f32 * (to / dpi).min(1.0)).round() as usize).max(1);
    let (ow, oh) = (side(w), side(h));
    let mut out = Raster { width: ow, height: oh, channels: c, data: Vec::with_capacity(ow * oh * c) };
    let mut faint = 0;
    for oy in 0..oh {
        let ys = oy * h / oh..((oy + 1) * h / oh).max(oy * h / oh + 1);
        for ox in 0..ow {
            let xs = ox * w / ow..((ox + 1) * w / ow).max(ox * w / ow + 1);
            let (mut sum, mut n) = ([0u32; 3], 0);
            for y in ys.clone() {
                for x in xs.clone().filter(|x| !text[y * w + x]) {
                    (0..c).for_each(|k| sum[k] += u32::from(image.data[(y * w + x) * c + k]));
                    n += 1;
                }
            }
            // Під суцільною літерою тло не видно, там лишається папір.
            let mean = sum.map(|v| v.checked_div(n).unwrap_or(255) as u8);
            let clean = mean[..c].iter().all(|v| *v >= 244);
            faint += usize::from(mean[..c].iter().any(|v| *v < 225));
            out.data.extend(mean[..c].iter().map(|v| if clean { 255 } else { *v }));
        }
    }
    (faint * 5000 > ow * oh).then_some(out)
}
