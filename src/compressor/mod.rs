//! Стиснення сканів під ліміт пошти. Тут лише робота із зображеннями; сторінки PDF - `pdf_engine::shrink`.
//!
//! Текстовий аркуш на нижчих рівнях ділиться на шари: чорні літери окремо, без втрат (JBIG2),
//! а печатки й підписи - легким кольоровим тлом. Так текст різкіший за JPEG і в кілька разів менший.

pub mod dialog_ui;
mod jbig2;
pub mod raster;

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use raster::Map;
pub use raster::Raster;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread,
    time::Duration,
};

/// Один рівень якості.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Level {
    pub dpi: f32,
    pub quality: u8,
    /// DPI чорного шару для текстових аркушів; `None` - увесь аркуш одним JPEG.
    pub text_dpi: Option<f32>,
}

const fn level(dpi: f32, quality: u8, text_dpi: Option<f32>) -> Level {
    Level { dpi, quality, text_dpi }
}

/// Від найкращої якості до найменшого розміру; останній ще читабельний.
pub const LIMIT_LEVELS: [Level; 6] = [
    level(180.0, 75, None),
    level(180.0, 62, None),
    level(150.0, 62, None),
    level(150.0, 50, Some(300.0)),
    level(125.0, 45, Some(240.0)),
    level(110.0, 35, Some(200.0)),
];
/// Рівень для розбиття на частини: різкий текст за невеликого розміру.
pub const PARTS_LEVEL: Level = LIMIT_LEVELS[3];
pub const HIGH: Level = level(200.0, 80, None);
pub const MEDIUM: Level = level(150.0, 65, None);
pub const SMALL: Level = level(120.0, 50, Some(240.0));

/// Тло текстового аркуша: печаткам і підписам цього досить.
const BACK_DPI: f32 = 100.0;
const BACK_QUALITY: u8 = 45;

pub struct Picture {
    pub raster: Raster,
    /// Роздільність за розміром на сторінці.
    pub dpi: f32,
}

/// Шар зображення, готовий для потоку PDF.
pub struct Layer {
    width: usize,
    height: usize,
    /// Словник зображення без розмірів і довжини.
    kind: &'static str,
    data: Vec<u8>,
}

/// Шари знизу вгору.
pub struct Encoded(Vec<Layer>);

impl Encoded {
    /// Байти у файлі разом зі службовими записами.
    pub fn size(&self) -> u64 {
        self.0.iter().map(|l| l.data.len() as u64 + 260).sum::<u64>() + 420
    }
}

fn jpeg(image: &Raster, quality: u8) -> Option<Layer> {
    let mut data = Vec::new();
    let mut encoder = Encoder::new(&mut data, quality);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder.set_optimized_huffman_tables(true);
    let (color, kind) = match image.channels {
        1 => (ColorType::Luma, "/ColorSpace/DeviceGray/BitsPerComponent 8/Filter/DCTDecode"),
        _ => (ColorType::Rgb, "/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter/DCTDecode"),
    };
    let (width, height) = (u16::try_from(image.width).ok()?, u16::try_from(image.height).ok()?);
    encoder.encode(&image.data, width, height, color).ok()?;
    Some(Layer { width: image.width, height: image.height, kind, data })
}

/// Кодує зображення для рівнів `wanted`. `None` - рівень пропущено або не вдався.
pub fn encode(picture: Picture, whiten: bool, levels: &[Level], wanted: std::ops::RangeInclusive<usize>) -> Vec<Option<Arc<Encoded>>> {
    const MAX_DPI: f32 = 300.0;
    let Picture { mut raster, mut dpi } = picture;
    if dpi > MAX_DPI * 1.05 {
        raster = raster.at_dpi(dpi, MAX_DPI);
        dpi = MAX_DPI;
    }
    if whiten {
        raster.whiten();
    }
    let gray = raster.gray();
    let map = Map::new(&raster, &gray, dpi);
    // Сірий JPEG менший за кольоровий, а чорно-білий аркуш нічого не втрачає.
    let raster = if map.has_color() { raster } else { gray.clone() };
    let mut text = None;
    let mut sizes: HashMap<u32, Raster> = HashMap::new();
    let mut out: Vec<Option<Arc<Encoded>>> = Vec::with_capacity(levels.len());
    for (i, level) in levels.iter().enumerate() {
        if !wanted.contains(&i) {
            out.push(None);
            continue;
        }
        let encoded = match level.text_dpi.filter(|_| !map.is_photo()) {
            Some(text_dpi) => {
                let (letters, back) = text.get_or_insert_with(|| {
                    let letters = map.text_only(&raster, &gray);
                    let back = raster::back(&raster, &letters, dpi, BACK_DPI).and_then(|b| jpeg(&b, BACK_QUALITY));
                    (letters, back.map(Arc::new))
                });
                let (ink, width) = raster::ink(letters, dpi, text_dpi);
                let mask = Layer {
                    width,
                    height: ink.len() / width,
                    kind: MASK,
                    data: jbig2::encode(&ink, width),
                };
                let back = back.as_deref().map(|b| Layer { data: b.data.clone(), ..*b });
                Some(Encoded(back.into_iter().chain([mask]).collect()))
            }
            None => {
                let small = sizes.entry(level.dpi as u32).or_insert_with(|| raster.at_dpi(dpi, level.dpi));
                jpeg(small, level.quality).map(|l| Encoded(vec![l]))
            }
        };
        out.push(encoded.map(Arc::new));
    }
    out
}

/// Чорна маска: крізь неї видно тло.
const MASK: &str = "/ImageMask true/BitsPerComponent 1/Filter/JBIG2Decode";

#[cfg(test)]
pub fn mask_only(ink: &[bool], width: usize) -> Arc<Encoded> {
    let data = jbig2::encode(ink, width);
    Arc::new(Encoded(vec![Layer { width, height: ink.len() / width, kind: MASK, data }]))
}

/// PDF, у якому кожне зображення - окрема сторінка `PAGE_SIDE` x `PAGE_SIDE`. Рушій бере їх як готові об'єкти.
pub fn to_pdf(images: &[Arc<Encoded>]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = vec![0; 3];
    let mut object = |out: &mut Vec<u8>, number: usize, head: &str, stream: Option<&[u8]>| {
        offsets.resize(offsets.len().max(number + 1), 0);
        offsets[number] = out.len();
        out.extend(format!("{number} 0 obj\n{head}\n").bytes());
        if let Some(data) = stream {
            out.extend(b"stream\n");
            out.extend(data);
            out.extend(b"\nendstream\n");
        }
        out.extend(b"endobj\n");
    };
    let (mut next, mut kids) = (3, String::new());
    for Encoded(layers) in images.iter().map(|i| &**i) {
        let page = next;
        next += 2 + layers.len();
        kids += &format!("{page} 0 R ");
        let (mut names, mut content) = (String::new(), format!("q {PAGE_SIDE} 0 0 {PAGE_SIDE} 0 0 cm 0 g"));
        for (k, layer) in layers.iter().enumerate() {
            let number = page + 2 + k;
            names += &format!("/I{k} {number} 0 R");
            content += &format!(" /I{k} Do");
            let Layer { width, height, kind, data } = layer;
            let head = format!(
                "<</Type/XObject/Subtype/Image/Width {width}/Height {height}{kind}/Interpolate true/Length {}>>",
                data.len()
            );
            object(&mut out, number, &head, Some(data));
        }
        content += " Q";
        let head = format!(
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 {PAGE_SIDE} {PAGE_SIDE}]/Contents {} 0 R/Resources<</XObject<<{names}>>>>>>",
            page + 1
        );
        object(&mut out, page, &head, None);
        object(&mut out, page + 1, &format!("<</Length {}>>", content.len()), Some(content.as_bytes()));
    }
    object(&mut out, 1, "<</Type/Catalog/Pages 2 0 R>>", None);
    object(&mut out, 2, &format!("<</Type/Pages/Count {}/Kids[{kids}]>>", images.len()), None);
    let (xref, size) = (out.len(), offsets.len());
    out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
    offsets[1..].iter().for_each(|o| out.extend(format!("{o:010} 00000 n \n").bytes()));
    out.extend(format!("trailer\n<</Size {size}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n").bytes());
    out
}

pub const PAGE_SIDE: u32 = 1000;

/// Що треба стиснути.
pub enum Work {
    Picture(Picture),
    /// JPEG просто з документа: розпакування займає більшість часу, тому теж іде на всі ядра.
    Jpeg { data: Vec<u8>, size: [usize; 2], dpi: f32 },
}

/// `None` - файл незвичний або пошкоджений: нехай розбирається PDFium.
pub fn decode_jpeg(data: &[u8], [width, height]: [usize; 2]) -> Option<Raster> {
    use zune_jpeg::{JpegDecoder, zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions}};
    let options = DecoderOptions::default().set_strict_mode(true).set_max_width(20_000).set_max_height(20_000);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
    decoder.decode_headers().ok()?;
    let channels = match decoder.info()?.components {
        1 => 1,
        3 => 3,
        _ => return None,
    };
    decoder.set_options(options.jpeg_set_out_colorspace(if channels == 1 { ColorSpace::Luma } else { ColorSpace::RGB }));
    let data = decoder.decode().ok()?;
    (decoder.dimensions() == Some((width, height)) && data.len() == width * height * channels)
        .then_some(Raster { width, height, channels, data })
}

struct Task {
    index: usize,
    work: Work,
}

pub struct Ready {
    pub index: usize,
    /// `None` - JPEG не розпакувався.
    pub levels: Option<Vec<Option<Arc<Encoded>>>>,
    /// Найнижчий рівень, до якого рахували.
    pub last: usize,
}

/// Кодує зображення на всіх ядрах, лишаючи одне для інтерфейсу.
pub struct Pool {
    /// `None` лише під час знищення: так потоки дізнаються, що роботи більше не буде.
    tasks: Option<Sender<Task>>,
    ready: Receiver<Ready>,
    first_level: Arc<AtomicUsize>,
    last_level: Arc<AtomicUsize>,
    waiting: usize,
    limit: usize,
}

impl Pool {
    pub fn new(levels: Vec<Level>, whiten: bool) -> Self {
        let threads = thread::available_parallelism().map_or(2, usize::from).saturating_sub(1).clamp(1, 16);
        let (tasks, queue) = channel::<Task>();
        let (done, ready) = channel();
        let queue = Arc::new(Mutex::new(queue));
        let first_level = Arc::new(AtomicUsize::new(0));
        let last_level = Arc::new(AtomicUsize::new(usize::MAX));
        for _ in 0..threads {
            let (queue, done, levels) = (queue.clone(), done.clone(), levels.clone());
            let (first, last) = (first_level.clone(), last_level.clone());
            thread::spawn(move || {
                loop {
                    let Ok(Task { index, work }) = queue.lock().unwrap().recv() else { return };
                    let wanted = first.load(Ordering::Relaxed)..=last.load(Ordering::Relaxed);
                    // Збій на одному зображенні означає лише, що воно лишиться без змін.
                    let work = std::panic::AssertUnwindSafe(|| {
                        let picture = match work {
                            Work::Picture(picture) => picture,
                            Work::Jpeg { data, size, dpi } => Picture { raster: decode_jpeg(&data, size)?, dpi },
                        };
                        Some(encode(picture, whiten, &levels, wanted.clone()))
                    });
                    let levels = std::panic::catch_unwind(work).unwrap_or_else(|_| Some(vec![None; levels.len()]));
                    if done.send(Ready { index, levels, last: *wanted.end() }).is_err() {
                        return;
                    }
                }
            });
        }
        // Кольоровий аркуш А4 300 DPI займає 26 МБ, тому черга коротка.
        Self { tasks: Some(tasks), ready, first_level, last_level, waiting: 0, limit: threads + 2 }
    }

    pub fn submit(&mut self, index: usize, work: Work) {
        if self.tasks.as_ref().is_some_and(|t| t.send(Task { index, work }).is_ok()) {
            self.waiting += 1;
        }
    }

    pub fn is_full(&self) -> bool {
        self.waiting >= self.limit
    }

    pub fn waiting(&self) -> usize {
        self.waiting
    }

    pub fn is_idle(&self) -> bool {
        self.waiting == 0
    }

    /// Найкращий рівень, який ще може вміститися в ліміт.
    pub fn first_level(&self) -> usize {
        self.first_level.load(Ordering::Relaxed)
    }

    /// Рівні, нижчі за цей, поки що не потрібні.
    pub fn stop_at(&self, level: usize) {
        self.last_level.store(level, Ordering::Relaxed);
    }

    /// Знову рахувати всі рівні.
    pub fn all_levels(&self) {
        self.first_level.store(0, Ordering::Relaxed);
        self.last_level.store(usize::MAX, Ordering::Relaxed);
    }

    /// Рівні, вищі за цей, не вмістяться в ліміт.
    pub fn skip_to(&self, level: usize) {
        self.first_level.fetch_max(level, Ordering::Relaxed);
    }

    pub fn take(&mut self, timeout: Duration) -> Result<Option<Ready>, ()> {
        match self.ready.recv_timeout(timeout) {
            Ok(ready) => {
                self.waiting -= 1;
                Ok(Some(ready))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            // Усі потоки впали.
            Err(RecvTimeoutError::Disconnected) => Err(()),
        }
    }
}

#[cfg(test)]
mod timing {
    use super::*;
    use std::time::Instant;

    /// Замір кроків для одного JPEG: `PDFWS_JPEG=файл`.
    #[test]
    #[ignore = "замір швидкості на власному файлі"]
    fn steps() {
        let data = std::fs::read(std::env::var("PDFWS_JPEG").unwrap()).unwrap();
        let clock = |name: &str, start: Instant| println!("{name}: {:.1} мс", start.elapsed().as_secs_f64() * 1000.0);
        for _ in 0..2 {
            let t = Instant::now();
            let mut raster = decode_jpeg(&data, [2480, 3508]).unwrap();
            clock("decode", t);
            let t = Instant::now();
            raster.whiten();
            clock("whiten", t);
            let t = Instant::now();
            let gray = raster.gray();
            clock("gray", t);
            let t = Instant::now();
            let map = Map::new(&raster, &gray, 300.0);
            clock("map", t);
            for level in [HIGH, MEDIUM] {
                let t = Instant::now();
                let small = raster.at_dpi(300.0, level.dpi);
                clock("  resize", t);
                let t = Instant::now();
                jpeg(&small, level.quality);
                clock("  jpeg", t);
            }
            let t = Instant::now();
            let letters = map.text_only(&raster, &gray);
            clock("letters", t);
            let t = Instant::now();
            let back = raster::back(&raster, &letters, 300.0, BACK_DPI);
            clock("back", t);
            let t = Instant::now();
            back.and_then(|b| jpeg(&b, BACK_QUALITY));
            clock("back jpeg", t);
            for dpi in [300.0, 240.0] {
                let t = Instant::now();
                let (ink, width) = raster::ink(&letters, 300.0, dpi);
                clock("  ink", t);
                let t = Instant::now();
                jbig2::encode(&ink, width);
                clock("  jbig2", t);
            }
        }
    }
}
