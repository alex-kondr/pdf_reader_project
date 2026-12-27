//! Робота рушія зі штампами: шаблони, живий макет, темні місця сторінки, вшивання під час збереження.

use super::{DocId, OpenDocument, RenderRequest, SourceSet, ffi, ffi::Pdfium, files, page_model::Page};
use crate::stamps::{
    Grid, Rect, Slot, Stamping,
    ap_embedder::{self, Item, Template},
    font::Line,
    ink_finder::{self, Ink},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{c_int, c_ulong, c_void},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    ptr,
    sync::Arc,
    time::SystemTime,
};

/// Який саме вигляд штампа потрібен.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub slot: Slot,
    pub text: Option<String>,
    /// Калібрування рядка в міліметрах.
    pub shift: [f32; 2],
    /// Пікселів на одиницю сітки.
    pub scale: [f32; 2],
}

#[derive(Serialize, Deserialize)]
pub struct Picture {
    /// Місце на базовій сторінці А4.
    pub rect: Rect,
    /// Висота прозорої смуги знизу.
    pub empty: f32,
    pub size: [u32; 2],
    /// RGBA з прозорістю, не помножене на неї.
    #[serde(with = "serde_bytes")]
    pub rgba: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum StampRequest {
    Look(Look),
    /// Поставити файл користувача в слот.
    Install { slot: Slot, file: PathBuf },
    /// Темні місця сторінки й наявні на ній штампи.
    Page { doc: DocId, page: Page },
    /// Вигляд плашки КЕП; `scale` - пікселів на одиницю сітки.
    Badge { look: BadgeLook, scale: [f32; 2] },
}

#[derive(Serialize, Deserialize)]
pub enum StampReply {
    /// `Ok(None)` - слот порожній.
    Look { look: Look, picture: Result<Option<Picture>, String> },
    Installed { slot: Slot, name: String, result: Result<(), String> },
    Page { doc: DocId, page: Page, ink: Option<Arc<Ink>>, stamped: bool },
    Badge(Result<Picture, String>),
}

/// Намальована плашка КЕП: сторінка А4 і місце плашки на ній.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BadgeLook {
    pub pdf: Arc<[u8]>,
    pub rect: Rect,
}

/// Плашка, поставлена на сторінку: `at` - лівий нижній кут на сітці сторінки.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Badge {
    pub look: BadgeLook,
    pub page: usize,
    pub at: [f32; 2],
}

impl BadgeLook {
    fn template(&self) -> Result<Template, String> {
        Template::read(&self.pdf, Slot::Kep, || Some(self.rect))
    }
}

type Version = (SystemTime, u64);

/// Прочитані шаблони та шрифт. Змінений файл шаблону перечитується.
pub(super) struct Stamps {
    dir: PathBuf,
    templates: HashMap<Slot, (Version, Result<Template, String>)>,
    font: Option<Vec<u8>>,
}

impl Stamps {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self { dir, templates: HashMap::new(), font: None }
    }
}

const MAX_SIDE: f32 = 4000.0;

fn version(path: &Path) -> Option<Version> {
    files::stat(path).ok().map(|(size, time)| (time, size))
}

fn read_template(api: &Pdfium, path: &Path, slot: Slot) -> Result<Template, String> {
    let file = files::open_attached(path).map_err(|e| trf!("Не вдалося прочитати файл: {e}", "Could not read the file: {e}"))?;
    let mut doc = OpenDocument::open_with(api, file, None, false)
        .map_err(|_| tr!("Файл захищено паролем, пошкоджено або це не PDF.", "The file is password protected, damaged or is not a PDF.").to_owned())?;
    let page = doc.export_page(api, 0);
    let result = page.ok_or_else(|| tr!("Не вдалося прочитати сторінку шаблону.", "Could not read the template page.").into()).and_then(|pdf| {
        // Малюємо лише вміст без повороту: у таких координатах живе вигляд штампа.
        Template::read(&pdf, slot, || doc.drawn_bounds(api))
    });
    doc.close(api);
    result
}

impl Stamps {
    fn load(&mut self, api: &Pdfium, slot: Slot) -> Result<Option<(&Template, &[u8])>, String> {
        let path = self.dir.join(slot.file_name());
        let Some(now) = version(&path) else {
            self.templates.remove(&slot);
            return Ok(None);
        };
        if self.templates.get(&slot).is_none_or(|t| t.0 != now) {
            self.templates.insert(slot, (now, read_template(api, &path, slot)));
        }
        if self.font.is_none() {
            self.font = Some(files::font()?);
        }
        match (&self.templates[&slot].1, &self.font) {
            (Ok(template), Some(font)) => Ok(Some((template, font))),
            (Err(e), _) => Err(e.clone()),
            _ => Ok(None),
        }
    }

    pub(super) fn answer(
        &mut self,
        api: &Pdfium,
        docs: &mut HashMap<DocId, SourceSet>,
        request: StampRequest,
    ) -> Option<StampReply> {
        Some(match request {
            StampRequest::Look(look) => {
                let picture = self.draw(api, &look);
                StampReply::Look { look, picture }
            }
            StampRequest::Install { slot, file } => {
                let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                StampReply::Installed { slot, name, result: install(api, slot, &file, &self.dir) }
            }
            StampRequest::Page { doc, page } => {
                let source = docs.get_mut(&doc)?.source(page)?;
                let size = page.turned(source.sizes[page.index as usize]);
                let pixels = ink_finder::pixels(&Grid::of(size));
                let crop = [0, 0, pixels[0], pixels[1]];
                let request = RenderRequest { doc: doc.clone(), page, full: pixels, crop, thumb: false };
                let ink = source.render(api, &request).map(|rgba| Arc::new(Ink::new(pixels, &gray(&rgba))));
                let stamped = source.export_page(api, page.index).is_some_and(|pdf| ap_embedder::is_stamped(&pdf));
                StampReply::Page { doc, page, ink, stamped }
            }
            StampRequest::Badge { look, scale } => {
                let picture = look.template().and_then(|t| t.preview(None, &[])).and_then(|pdf| picture(api, &pdf, look.rect, scale));
                StampReply::Badge(picture)
            }
        })
    }

    fn draw(&mut self, api: &Pdfium, look: &Look) -> Result<Option<Picture>, String> {
        let Some((template, font)) = self.load(api, look.slot)? else { return Ok(None) };
        let line = look.text.as_ref().map(|t| Line::new(font, t, look.shift)).transpose()?;
        let rect = template.bounds(line.as_ref());
        let pdf = template.preview(line.as_ref(), font)?;
        picture(api, &pdf, rect, look.scale).map(Some)
    }
}

/// Малює сторінку зі штампом; `rect` - місце штампа на А4.
fn picture(api: &Pdfium, pdf: &[u8], rect: Rect, scale: [f32; 2]) -> Result<Picture, String> {
    let size = [(rect[2] - rect[0]) * scale[0], (rect[3] - rect[1]) * scale[1]];
    let fit = (MAX_SIDE / size[0].max(size[1])).min(1.0);
    let size = size.map(|v| ((v * fit).round() as u32).max(1));
    let rgba = render_transparent(api, pdf, size).ok_or(tr!("Не вдалося намалювати штамп.", "Could not draw the stamp."))?;
    let clear = |row: &&[u8]| row.as_chunks::<4>().0.iter().all(|p| p[3] < 16);
    let rows = rgba.chunks_exact(size[0] as usize * 4).rev().take_while(clear).count();
    let empty = rows as f32 / size[1] as f32 * (rect[3] - rect[1]);
    Ok(Picture { rect, empty, size, rgba })
}

/// Перевіряє файл і кладе його в слот.
fn install(api: &Pdfium, slot: Slot, file: &Path, dir: &Path) -> Result<(), String> {
    read_template(api, file, slot)?;
    let target = dir.join(slot.file_name());
    let temporary = files::temporary(&target);
    let copy = || {
        // Новий файл, а не копія зі старим часом: за часом помічається заміна шаблону.
        let mut new = files::create(&temporary)?;
        io::copy(&mut files::open_attached(file)?, &mut new)?;
        new.sync_all()?;
        drop(new);
        files::rename(&temporary, &target)
    };
    copy().map_err(|e| {
        let _ = files::remove(&temporary);
        trf!("Не вдалося зберегти шаблон: {e}", "Could not save the template: {e}")
    })
}

fn gray(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>().0.iter().map(|p| crate::compressor::raster::luma(p)).collect()
}

fn render_transparent(api: &Pdfium, pdf: &[u8], [w, h]: [u32; 2]) -> Option<Vec<u8>> {
    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    let [w, h] = [w, h].map(|v| v as c_int);
    // SAFETY: буфери `pdf` і `rgba` живуть довше за документ і bitmap.
    unsafe {
        let doc = (api.FPDF_LoadMemDocument64)(pdf.as_ptr().cast(), pdf.len(), ptr::null());
        if doc.is_null() {
            return None;
        }
        let page = (api.FPDF_LoadPage)(doc, 0);
        let bitmap = (api.FPDFBitmap_CreateEx)(w, h, ffi::BITMAP_BGRA, rgba.as_mut_ptr().cast(), w * 4);
        let ready = !page.is_null() && !bitmap.is_null();
        if ready {
            let flags = ffi::FLAG_ANNOT | ffi::FLAG_REVERSE_BYTE_ORDER;
            (api.FPDF_RenderPageBitmap)(bitmap, page, 0, 0, w, h, 0, flags);
        }
        if !bitmap.is_null() {
            (api.FPDFBitmap_Destroy)(bitmap);
        }
        if !page.is_null() {
            (api.FPDF_ClosePage)(page);
        }
        (api.FPDF_CloseDocument)(doc);
        ready.then_some(rgba)
    }
}

/// Починається так само, як `ffi::FileWrite`, але пише в пам'ять.
#[repr(C)]
struct MemoryWrite {
    version: c_int,
    write_block: unsafe extern "C" fn(*mut MemoryWrite, *const c_void, c_ulong) -> c_int,
    out: Vec<u8>,
}

unsafe extern "C" fn write_memory(this: *mut MemoryWrite, data: *const c_void, size: c_ulong) -> c_int {
    // SAFETY: PDFium передає наш MemoryWrite і буфер із `size` байтів.
    unsafe { (*this).out.extend_from_slice(std::slice::from_raw_parts(data.cast::<u8>(), size as usize)) };
    1
}

impl OpenDocument {
    /// Одна сторінка окремим PDF без стиснутих таблиць, паролів і пошкоджень оригіналу.
    pub(super) fn export_page(&self, api: &Pdfium, index: u32) -> Option<Vec<u8>> {
        let mut out = MemoryWrite { version: 1, write_block: write_memory, out: Vec::new() };
        // SAFETY: новий документ закривається тут же, `out` живе довше за виклик.
        let saved = unsafe {
            let new = (api.FPDF_CreateNewDocument)();
            let saved = (api.FPDF_ImportPagesByIndex)(new, self.handle, &(index as c_int), 1, 0) != 0
                && (api.FPDF_SaveAsCopy)(new, ptr::from_mut(&mut out).cast(), ffi::SAVE_NO_INCREMENTAL) != 0;
            (api.FPDF_CloseDocument)(new);
            saved
        };
        saved.then_some(out.out)
    }

    /// Межі вмісту першої сторінки в координатах PDF, без анотацій.
    fn drawn_bounds(&mut self, api: &Pdfium) -> Option<Rect> {
        const DETAIL: f32 = 2.0;
        let page = self.page(api, 0)?;
        let mut area = ffi::RectF::default();
        // SAFETY: сторінка відкрита, буфер живе довше за bitmap.
        unsafe {
            if (api.FPDFPage_GetRotation)(page) > 0 || (api.FPDF_GetPageBoundingBox)(page, &mut area) == 0 {
                return None;
            }
            let side = [area.right - area.left, area.top - area.bottom];
            let size = side.map(|v| ((v * DETAIL).round() as c_int).clamp(1, 8000));
            let mut rgba = vec![255u8; size[0] as usize * size[1] as usize * 4];
            let bitmap = (api.FPDFBitmap_CreateEx)(size[0], size[1], ffi::BITMAP_BGRX, rgba.as_mut_ptr().cast(), size[0] * 4);
            if bitmap.is_null() {
                return None;
            }
            (api.FPDF_RenderPageBitmap)(bitmap, page, 0, 0, size[0], size[1], 0, ffi::FLAG_REVERSE_BYTE_ORDER);
            (api.FPDFBitmap_Destroy)(bitmap);
            let r = ink_finder::drawn_bounds(size.map(|v| v as u32), &gray(&rgba))?;
            let [x, y] = [side[0] / size[0] as f32, side[1] / size[1] as f32];
            Some([area.left + r[0] * x, area.bottom + r[1] * y, area.left + r[2] * x, area.bottom + r[3] * y])
        }
    }
}

impl SourceSet {
    /// Вшиває штампи в уже записаний файл `path`.
    pub(super) fn stamp(
        &self,
        api: &Pdfium,
        pages: &[Page],
        path: &Path,
        stamping: &Stamping,
        stamps: &mut Stamps,
    ) -> Result<(), String> {
        let missing = |slot: Slot| trf!("Штамп «{}» не завантажено.", "The “{}” stamp is not loaded.", slot.name());
        for placed in &stamping.stamps {
            stamps.load(api, placed.slot)?.ok_or_else(|| missing(placed.slot))?;
        }
        let font = stamps.font.as_deref().unwrap_or_default();
        let items = stamping
            .stamps
            .iter()
            .map(|p| {
                let template = stamps.templates[&p.slot].1.as_ref().map_err(Clone::clone)?;
                let line = p.text.as_ref().map(|t| Line::new(font, t, p.shift)).transpose()?;
                Ok(Item { template, line, at: p.at })
            })
            .collect::<Result<Vec<_>, String>>()?;

        self.embed_or_rewrite(api, pages, path, 0, &items, font)
    }

    /// Записує сторінки в новий файл `path`, за потреби з плашкою КЕП. Сам документ не змінюється.
    pub(super) fn export(&mut self, api: &Pdfium, pages: &[Page], path: &Path, badge: Option<&Badge>) -> Result<(), String> {
        self.write(api, pages, path, false)?;
        let Some(badge) = badge else { return Ok(()) };
        let template = badge.look.template()?;
        self.embed_or_rewrite(api, pages, path, badge.page, &[Item { template: &template, line: None, at: badge.at }], &[])
    }

    fn embed_or_rewrite(&self, api: &Pdfium, pages: &[Page], path: &Path, index: usize, items: &[Item], font: &[u8]) -> Result<(), String> {
        if self.embed(path, index, items, font).is_err() {
            // Нестандартна структура: PDFium переписує файл начисто, після чого його можна доповнити.
            let draft = self.compose(api, pages, false)?;
            files::remove(path).map_err(|e| e.to_string())?;
            self.write_draft(api, draft, path, pages.len(), true)?;
            self.embed(path, index, items, font)?;
        }
        self.check(api, path, pages.len(), true)
    }

    fn embed(&self, path: &Path, index: usize, items: &[Item], font: &[u8]) -> Result<(), String> {
        let failed = |e: std::io::Error| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}");
        let mut pdf = Vec::new();
        files::open_attached(path).and_then(|mut f| f.read_to_end(&mut pdf)).map_err(failed)?;
        // Новий вміст пишемо поруч: якщо він не складеться, вихідний файл іще потрібен.
        let next = files::stamped(path);
        let written = files::create(&next).map_err(failed).and_then(|file| {
            let mut out = BufWriter::with_capacity(1 << 20, file);
            ap_embedder::embed(pdf, self.password.as_deref(), index, items, font, &mut out)?;
            out.flush().and_then(|()| out.get_ref().sync_all()).map_err(failed)
        });
        let done = written.and_then(|()| files::rename(&next, path).map_err(failed));
        if done.is_err() {
            let _ = files::remove(&next);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use crate::{
        pdf_engine::{PDFIUM_TESTS, page_model::main_pages},
        stamps::{A4, Date, Placed},
    };
    use lopdf::{Dictionary, Document, Object, Stream, dictionary};

    const TOP: Rect = [30.0, 720.0, 230.0, 800.0];
    const BOTTOM: Rect = [380.0, 40.0, 580.0, 100.0];
    /// Червоний ліворуч унизу, зелений праворуч угорі, решта прозора.
    const MARKS: &str = "1 0 0 rg 0 0 40 20 re f 0 0.6 0 rg 160 40 40 20 re f";

    struct Env {
        dir: PathBuf,
        api: Pdfium,
        stamps: Stamps,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn numbers(r: &[f32]) -> Object {
        Object::Array(r.iter().map(|v| (*v).into()).collect())
    }

    /// Одна сторінка: `media`, додаткові поля й анотації-штампи.
    fn pdf(media: Rect, extra: Dictionary, content: &str, stamps: &[Rect]) -> Document {
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        let content = doc.add_object(Stream::new(Dictionary::new(), content.into()));
        let annots: Vec<Object> = stamps
            .iter()
            .map(|r| {
                let form = dictionary! {
                    "Type" => "XObject", "Subtype" => "Form", "BBox" => numbers(&[0.0, 0.0, 200.0, 60.0]),
                    "Resources" => Dictionary::new(),
                };
                let form = doc.add_object(Stream::new(form, MARKS.into()));
                let (stamp, popup) = (doc.new_object_id(), doc.new_object_id());
                doc.objects.insert(popup, dictionary! {
                    "Type" => "Annot", "Subtype" => "Popup", "Parent" => stamp,
                    "Rect" => numbers(&[r[0], r[1] - 20.0, r[2], r[1] - 5.0]),
                }.into());
                doc.objects.insert(stamp, dictionary! {
                    "Type" => "Annot", "Subtype" => "Stamp", "Rect" => numbers(r), "F" => 2, "Popup" => popup,
                    "T" => Object::string_literal("Канцелярія"), "AP" => dictionary! { "N" => form },
                }.into());
                [stamp.into(), popup.into()]
            })
            .collect::<Vec<[Object; 2]>>()
            .concat();
        let mut page = dictionary! {
            "Type" => "Page", "Parent" => pages, "MediaBox" => numbers(&media), "Contents" => content,
            "Annots" => annots, "Resources" => Dictionary::new(),
        };
        page.extend(&extra);
        let page = doc.add_object(page);
        doc.objects.insert(pages, dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }.into());
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        doc
    }

    fn a4() -> Rect {
        [0.0, 0.0, A4[0], A4[1]]
    }

    impl Env {
        fn new(name: &str) -> Self {
            let guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let api = Pdfium::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("libs/pdfium.dll")).unwrap();
            let dir = std::env::temp_dir().join(format!("pdfws-stamp-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(dir.join("stamps")).unwrap();
            let stamps = Stamps::new(dir.join("stamps"));
            Self { dir, api, stamps, _guard: guard }
        }

        fn write(&self, name: &str, mut doc: Document) -> PathBuf {
            let path = self.dir.join(name);
            doc.save(&path).unwrap();
            path
        }

        /// Старий файл із двома штампами кладемо в обидва слоти.
        fn install_both(&mut self) {
            let old = self.write("КЕП+Вх.pdf", pdf(a4(), Dictionary::new(), "", &[BOTTOM, TOP]));
            for slot in [Slot::Kep, Slot::Incoming] {
                install(&self.api, slot, &old, &self.stamps.dir).unwrap();
            }
        }

        fn open(&self, path: &Path, password: Option<&str>) -> SourceSet {
            SourceSet::open(&self.api, path.into(), password.map(str::to_owned)).ok().unwrap()
        }

        fn draw(&self, set: &mut SourceSet) -> (Vec<u8>, [u32; 2]) {
            let doc = set.sources.get_mut(&0).unwrap();
            let size = doc.sizes[0].map(|v| v.round() as u32);
            let request =
                RenderRequest { doc: "d".into(), page: Page::main(0), full: size, crop: [0, 0, size[0], size[1]], thumb: false };
            (doc.render(&self.api, &request).unwrap(), size)
        }
    }

    fn both(size: [f32; 2]) -> (Stamping, [Rect; 2]) {
        let grid = Grid::of(size);
        let date = Date { day: 24, month: 12, year: 2026 };
        let rects = [TOP, BOTTOM].map(|r| grid.home(r));
        let placed = [Slot::Kep, Slot::Incoming].into_iter().zip(rects).map(|(slot, r)| Placed {
            slot,
            text: slot.entry_text("14528", date),
            shift: [0.0; 2],
            at: [r[0], r[1]],
        });
        (Stamping { number: "14528".into(), stamps: placed.collect() }, rects.map(|r| grid.to_view(r)))
    }

    /// Чи стоїть штамп рівно й саме там, де був макет.
    fn check_marks(pixels: &(Vec<u8>, [u32; 2]), r: Rect, name: &str) {
        let (rgba, [w, _]) = pixels;
        let at = |x: f32, y: f32| {
            let i = ((r[1] + (r[3] - r[1]) * y) as usize * *w as usize + (r[0] + (r[2] - r[0]) * x) as usize) * 4;
            [rgba[i], rgba[i + 1], rgba[i + 2]]
        };
        assert_eq!(at(0.1, 0.85), [255, 0, 0], "{name}: {r:?}");
        assert_eq!(at(0.9, 0.15), [0, 153, 0], "{name}: {r:?}");
        assert_eq!(at(0.1, 0.15), [255, 255, 255], "{name}: {r:?}");
        assert_eq!(at(0.9, 0.95), [255, 255, 255], "{name}: {r:?}");
    }

    #[test]
    fn stamps_stand_upright_on_any_page() {
        let mut env = Env::new("pages");
        env.install_both();
        let crop = |r: Rect| dictionary! { "CropBox" => numbers(&r) };
        let turned = |r: i64| dictionary! { "Rotate" => r };
        let (tall, wide) = (a4(), [0.0, 0.0, A4[1], A4[0]]);
        for (name, media, extra) in [
            ("А4", tall, Dictionary::new()),
            ("А3", [0.0, 0.0, 841.92, 1190.4], Dictionary::new()),
            ("зсунута", [-50.0, 100.0, 545.2, 941.92], Dictionary::new()),
            ("обрізана", [0.0, 0.0, 800.0, 1100.0], crop([100.0, 120.0, 695.2, 961.92])),
            ("альбомна", wide, Dictionary::new()),
            ("90", wide, turned(90)),
            ("180", tall, turned(180)),
            ("270", wide, turned(-90)),
            ("альбомна 90", tall, turned(90)),
        ] {
            let path = env.write("page.pdf", pdf(media, extra, "", &[]));
            let mut set = env.open(&path, None);
            let (stamping, places) = both(set.info().sizes[0]);
            let pages = main_pages(1);
            set.save(&env.api, &pages, &path, false, Some((&stamping, &mut env.stamps))).unwrap();
            let pixels = env.draw(&mut set);
            places.iter().for_each(|r| check_marks(&pixels, *r, name));
            // Рядок номера: 273 мм від верху, закінчується на 198 мм.
            let grid = Grid::of(set.info().sizes[0]);
            let shift = grid.home(BOTTOM)[0] - BOTTOM[0];
            let line = grid.to_view([470.0 + shift, 66.0, 562.0 + shift, 76.0]).map(|v| v as usize);
            let dark = (line[1]..line[3])
                .flat_map(|y| (line[0]..line[2]).map(move |x| (y * pixels.1[0] as usize + x) * 4))
                .filter(|i| pixels.0[*i] < 140)
                .count();
            assert!(dark > 60, "{name}: номера не видно ({dark})");
            set.close(&env.api);
        }
    }

    #[test]
    fn original_bytes_survive_and_second_stamp_is_noticed() {
        let mut env = Env::new("bytes");
        env.install_both();
        let path = env.write("Лист.pdf", pdf(a4(), Dictionary::new(), "0 0 0 rg 50 300 400 200 re f", &[]));
        let before = fs::read(&path).unwrap();
        let mut set = env.open(&path, None);
        let page = |stamps: &mut Stamps, set: SourceSet, api: &Pdfium| {
            let mut docs = HashMap::from([(DocId::from("d"), set)]);
            let request = StampRequest::Page { doc: "d".into(), page: Page::main(0) };
            let Some(StampReply::Page { ink: Some(ink), stamped, .. }) = stamps.answer(api, &mut docs, request) else {
                panic!("немає відповіді")
            };
            (docs.remove("d").unwrap(), ink, stamped)
        };
        let (back, ink, stamped) = page(&mut env.stamps, set, &env.api);
        set = back;
        assert!(!stamped);
        assert!(ink.score([100.0, 350.0, 200.0, 400.0], 0.0) > 1000);
        assert_eq!(ink.score(BOTTOM, 0.0), 0);

        let (stamping, _) = both(A4);
        // Копія не чіпає відкритого документа.
        let copy = env.dir.join("копія.pdf");
        set.save(&env.api, &main_pages(1), &copy, true, Some((&stamping, &mut env.stamps))).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        set.save(&env.api, &main_pages(1), &path, false, Some((&stamping, &mut env.stamps))).unwrap();
        let after = fs::read(&path).unwrap();
        // Дописано в кінець: вбудований підпис охоплює ті самі байти.
        assert_eq!(after[..before.len()], before[..]);
        assert!(after.len() < before.len() + 60_000, "шрифт має бути підмножиною: {}", after.len());

        let doc = Document::load_mem(&after).unwrap();
        let page_id = doc.page_iter().next().unwrap();
        let annots = doc.get_page_annotations(page_id).unwrap();
        let kinds: Vec<&[u8]> = annots.iter().map(|a| a.get(b"Subtype").unwrap().as_name().unwrap()).collect();
        assert_eq!(kinds, [b"Stamp".as_slice(), b"Popup", b"Stamp", b"Popup"]);
        assert!(annots.iter().all(|a| a.get(b"P").unwrap().as_reference().unwrap() == page_id));
        assert_eq!(annots[0].get(b"F").unwrap().as_i64().unwrap(), 4);
        assert_eq!(fs::read_dir(&env.dir).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "tmp")).count(), 0);

        let (back, ink, stamped) = page(&mut env.stamps, set, &env.api);
        assert!(stamped);
        // Наявний штамп - теж зайняте місце.
        assert!(ink.score(BOTTOM, 0.0) > 25);
        // Ще один поверх дописаного файлу.
        set = back;
        set.save(&env.api, &main_pages(1), &path, false, Some((&stamping, &mut env.stamps))).unwrap();
        set.close(&env.api);
    }

    #[test]
    fn edited_password_document_is_stamped() {
        let mut env = Env::new("locked");
        env.install_both();
        let path = env.dir.join("locked.pdf");
        fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/locked_form.pdf"), &path).unwrap();
        let mut set = env.open(&path, Some("пароль1"));
        let mut pages = main_pages(set.info().sizes.len()).to_vec();
        for edit in [false, true] {
            if edit {
                pages.reverse();
            }
            let first = set.sources[&0].sizes[pages[0].index as usize];
            let (stamping, places) = both(first);
            set.save(&env.api, &pages, &path, false, Some((&stamping, &mut env.stamps))).unwrap();
            pages = main_pages(pages.len()).to_vec();
            let pixels = env.draw(&mut set);
            check_marks(&pixels, places[1], if edit { "змінений" } else { "без змін" });
        }
        set.close(&env.api);
        assert!(SourceSet::open(&env.api, path, None).is_err(), "пароль має лишитися");
    }

    #[test]
    fn template_may_be_plain_page() {
        let mut env = Env::new("plain");
        let content = "0 0 1 RG 2 w 401 51 150 40 re S";
        let plain = env.write("Вх.pdf", pdf(a4(), Dictionary::new(), content, &[]));
        install(&env.api, Slot::Incoming, &plain, &env.stamps.dir).unwrap();
        let look = Look { slot: Slot::Incoming, text: None, shift: [0.0; 2], scale: [2.0; 2] };
        let picture = env.stamps.draw(&env.api, &look).unwrap().unwrap();
        let expected = [400.0, 50.0, 552.0, 92.0];
        assert!(picture.rect.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1.5), "{:?}", picture.rect);
        assert!(picture.empty < 2.0);
        // Прозоре тло, синя рамка.
        let [w, h] = picture.size.map(|v| v as usize);
        assert_eq!(picture.rgba[(h / 2 * w + w / 2) * 4 + 3], 0);
        assert!(picture.rgba.chunks(4).filter(|p| p[2] > 200 && p[3] > 200).count() > 1000);

        let empty = env.write("пусто.pdf", pdf(a4(), Dictionary::new(), "", &[]));
        assert!(install(&env.api, Slot::Incoming, &empty, &env.stamps.dir).is_err());
        // Невдала заміна лишає попередній шаблон.
        assert!(env.stamps.draw(&env.api, &look).unwrap().is_some());
        let other = env.stamps.draw(&env.api, &Look { slot: Slot::Kep, ..look });
        assert!(other.unwrap().is_none());
    }

    #[test]
    fn badge_is_exported_onto_the_chosen_page() {
        let env = Env::new("badge");
        let path = env.write("a.pdf", pdf(a4(), Dictionary::new(), "", &[]));
        let before = fs::read(&path).unwrap();
        let mut set = env.open(&path, None);
        let extra = env.write("b.pdf", pdf([0.0, 0.0, A4[1], A4[0]], dictionary! { "Rotate" => 90 }, "", &[]));
        set.attach_file(&env.api, 1, &extra).unwrap();
        let pages = [Page::main(0), Page { source: 1, index: 0, turn: 0 }];

        // Плашка: той самий малюнок із мітками, намальований просто на аркуші.
        let marks = format!("1 0 0 1 {} {} cm {MARKS}", BOTTOM[0], BOTTOM[1]);
        let mut sheet = Vec::new();
        pdf(a4(), Dictionary::new(), &marks, &[]).save_to(&mut sheet).unwrap();
        let look = BadgeLook { pdf: sheet.into(), rect: BOTTOM };
        let picture = look.template().and_then(|t| t.preview(None, &[])).and_then(|p| picture(&env.api, &p, BOTTOM, [1.0; 2])).unwrap();
        assert_eq!(picture.size, [200, 60]);
        assert_eq!(picture.rgba[(50 * 200 + 20) * 4..][..4], [255, 0, 0, 255]);

        let at = [100.0, 300.0];
        let target = env.dir.join("signed.pdf");
        set.export(&env.api, &pages, &target, Some(&Badge { look, page: 1, at })).unwrap();
        // Сам документ не змінився і лишився відкритим.
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut out = env.open(&target, None);
        assert_eq!(out.info().sizes.len(), 2);
        let doc = out.sources.get_mut(&0).unwrap();
        let request = |i| RenderRequest { doc: "d".into(), page: Page::main(i), full: [595, 842], crop: [0, 0, 595, 842], thumb: false };
        let place = Grid::of([595.0, 842.0]).to_view([at[0], at[1], at[0] + 200.0, at[1] + 60.0]);
        check_marks(&(doc.render(&env.api, &request(1)).unwrap(), [595, 842]), place, "відмітка");
        assert!(doc.render(&env.api, &request(0)).unwrap().iter().all(|v| *v == 255), "перша сторінка лишилася чистою");
        out.close(&env.api);

        // Без змін і без відмітки підписуються ті самі байти, що на диску.
        let plain = env.dir.join("plain.pdf");
        set.export(&env.api, &[Page::main(0)], &plain, None).unwrap();
        assert_eq!(fs::read(&plain).unwrap(), before);
        set.close(&env.api);
    }
}
