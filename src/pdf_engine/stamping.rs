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
    /// Шаблон не каже, де штамп має стояти.
    pub bare: bool,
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
    /// Штампи, які вже є на сторінці.
    Standing { doc: DocId, page: Page },
    /// Вигляд плашки КЕП; `scale` - пікселів на одиницю сітки.
    Badge { look: BadgeLook, scale: [f32; 2] },
}

#[derive(Serialize, Deserialize)]
pub enum StampReply {
    /// `Ok(None)` - слот порожній.
    Look { look: Look, picture: Result<Option<Picture>, String> },
    Installed { slot: Slot, name: String, result: Result<(), String> },
    Page { doc: DocId, page: Page, ink: Option<Arc<Ink>>, stamped: bool },
    /// `turn` - повний поворот видимої сторінки, у чвертях.
    Standing { doc: DocId, page: Page, turn: u8, stamps: Vec<Movable> },
    Badge(Result<Picture, String>),
}

/// Штамп на сторінці, який можна перетягнути.
#[derive(Serialize, Deserialize)]
pub struct Movable {
    pub number: u8,
    /// У пунктах видимої сторінки, вісь Y згори вниз.
    pub rect: Rect,
    pub size: [u32; 2],
    #[serde(with = "serde_bytes")]
    pub rgba: Vec<u8>,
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
/// Пікселів на пункт у малюнку штампа, який перетягують.
const DETAIL: f32 = 3.0;

fn version(path: &Path) -> Option<Version> {
    files::stat(path).ok().map(|(size, time)| (time, size))
}

fn read_template(api: &Pdfium, path: &Path, slot: Slot) -> Result<Template, String> {
    let file = files::open_attached(path).map_err(|e| trf!("Не вдалося прочитати файл: {e}", "Could not read the file: {e}"))?;
    let mut doc = OpenDocument::open_with(api, file, None, false)
        .map_err(|_| tr!("Файл захищено паролем, пошкоджено або це не PDF.", "The file is password protected, damaged or is not a PDF.").to_owned())?;
    if !slot.is_top() {
        doc.remove_printed_year(api);
    }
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
                let (source, drawn) = docs.get_mut(&doc)?.drawn(api, page)?;
                let size = drawn.turned(source.sizes[drawn.index as usize]);
                let pixels = ink_finder::pixels(&Grid::of(size));
                let crop = [0, 0, pixels[0], pixels[1]];
                let request = RenderRequest { doc: doc.clone(), page: drawn, full: pixels, crop, thumb: false };
                let ink = source.render(api, &request).map(|rgba| Arc::new(Ink::new(pixels, &gray(&rgba))));
                let stamped = source.export_page(api, drawn.index).is_some_and(|pdf| ap_embedder::is_stamped(&pdf));
                StampReply::Page { doc, page, ink, stamped }
            }
            StampRequest::Standing { doc, page } => {
                let source = docs.get_mut(&doc)?.source(page)?;
                // Сторінок зі штампами мало, тому решту далі не розбираємо.
                let pdf = if source.has_stamps(api, page.index) { source.export_page(api, page.index) } else { None };
                let (turn, found) = pdf.and_then(|pdf| ap_embedder::standing(&pdf, page.turn)).unwrap_or_default();
                let draw = |s: ap_embedder::Standing| {
                    let side = [s.rect[2] - s.rect[0], s.rect[3] - s.rect[1]];
                    let detail = DETAIL.min(MAX_SIDE / side[0].max(side[1]));
                    let size = side.map(|v| ((v * detail).round() as u32).max(1));
                    let rgba = render_transparent(api, &s.pdf, size)?;
                    Some(Movable { number: s.number, rect: s.rect, size, rgba })
                };
                StampReply::Standing { doc, page, turn, stamps: found.into_iter().filter_map(draw).collect() }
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
        picture(api, &pdf, rect, look.scale).map(|p| Some(Picture { bare: template.bare, ..p }))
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
    Ok(Picture { rect, empty, bare: false, size, rgba })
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

/// Які з написів `texts` складають рік у кінці рядка з «№»: `2026`, `2026 р.`. Порожньо, якщо року там немає
/// або його надруковано разом із чимось іще.
fn printed_year(texts: &[(Rect, &[char])]) -> Vec<usize> {
    let Some((sign, _)) = texts.iter().find(|t| t.1.contains(&'№')) else { return Vec::new() };
    let mut row: Vec<usize> = (0..texts.len())
        .filter(|i| {
            let r = texts[*i].0;
            !texts[*i].1.is_empty() && r[0] >= sign[0] && r[1] < sign[3] && r[3] > sign[1]
        })
        .collect();
    row.sort_by(|a, b| texts[*a].0[0].total_cmp(&texts[*b].0[0]));
    let chars: Vec<(char, usize)> = row.iter().flat_map(|i| texts[*i].1.iter().map(|c| (*c, *i))).collect();
    let line: String = chars.iter().map(|c| c.0).collect();
    let line = line.trim_end_matches('.');
    let line = ["року", "рік", "р"].iter().find_map(|w| line.strip_suffix(w)).unwrap_or(line);
    let digits = line.chars().rev().take_while(char::is_ascii_digit).count();
    let start = line.chars().count() - digits;
    if digits != 4 || chars[start].0 != '2' || chars[start + 1].0 != '0' {
        return Vec::new();
    }
    let year: Vec<usize> = row.into_iter().filter(|i| chars[start..].iter().any(|c| c.1 == *i)).collect();
    if chars[..start].iter().any(|c| year.contains(&c.1)) { Vec::new() } else { year }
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

    /// Чи є на сторінці анотації-штампи.
    fn has_stamps(&mut self, api: &Pdfium, index: u32) -> bool {
        let Some(page) = self.page(api, index as usize) else { return false };
        // SAFETY: сторінка відкрита, анотація закривається тут же.
        unsafe {
            (0..(api.FPDFPage_GetAnnotCount)(page)).any(|i| {
                let annotation = (api.FPDFPage_GetAnnot)(page, i);
                if annotation.is_null() {
                    return false;
                }
                let kind = (api.FPDFAnnot_GetSubtype)(annotation);
                (api.FPDFPage_CloseAnnot)(annotation);
                kind == ffi::ANNOTATION_STAMP
            })
        }
    }

    /// Прибирає рік, надрукований у рядку «Вх.№ ... 2026 р.»: програма пише в цей рядок повну дату.
    fn remove_printed_year(&mut self, api: &Pdfium) {
        let Some(page) = self.page(api, 0) else { return };
        let mut texts: Vec<(ffi::PageObject, Rect, Vec<char>)> = Vec::new();
        // SAFETY: сторінка відкрита, а її об'єкти живуть разом із нею; буфер має розмір, який назвав PDFium.
        unsafe {
            let layer = (api.FPDFText_LoadPage)(page);
            for i in 0..(api.FPDFPage_CountObjects)(page) {
                let object = (api.FPDFPage_GetObject)(page, i);
                if (api.FPDFPageObj_GetType)(object) != ffi::OBJECT_TEXT || layer.is_null() {
                    continue;
                }
                let bytes = (api.FPDFTextObj_GetText)(object, layer, ptr::null_mut(), 0);
                let mut text = vec![0u16; bytes as usize / 2];
                (api.FPDFTextObj_GetText)(object, layer, text.as_mut_ptr(), bytes);
                let text = String::from_utf16_lossy(&text).chars().filter(|c| !c.is_whitespace() && *c != '\0').collect();
                let mut r = [0.0; 4];
                let [left, bottom, right, top] = &mut r;
                (api.FPDFPageObj_GetBounds)(object, left, bottom, right, top);
                texts.push((object, r, text));
            }
            if !layer.is_null() {
                (api.FPDFText_ClosePage)(layer);
            }
            let row: Vec<_> = texts.iter().map(|t| (t.1, t.2.as_slice())).collect();
            let year = printed_year(&row);
            let removed = year.iter().filter(|i| (api.FPDFPage_RemoveObject)(page, texts[**i].0) != 0).count();
            if removed > 0 {
                (api.FPDFPage_GenerateContent)(page);
            }
        }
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
            self.shift(api, pages, path, true)?;
            self.embed(path, index, items, font)?;
        }
        self.check(api, path, pages.len(), true)
    }

    fn embed(&self, path: &Path, index: usize, items: &[Item], font: &[u8]) -> Result<(), String> {
        append(path, |pdf, out| ap_embedder::embed(pdf, self.password.as_deref(), index, items, font, out))
    }

    /// Пересуває у файлі `path`, складеному зі сторінок `pages`, штампи, які перетягнув користувач.
    /// `locked` - файл успадкував пароль документа.
    pub(super) fn shift(&self, api: &Pdfium, pages: &[Page], path: &Path, locked: bool) -> Result<(), String> {
        let moved: Vec<_> = pages.iter().enumerate().filter(|(_, p)| p.is_shifted()).map(|(i, p)| (i, p.shifts)).collect();
        if moved.is_empty() {
            return Ok(());
        }
        let password = self.password.as_deref().filter(|_| locked);
        append(path, |pdf, out| ap_embedder::shift(pdf, password, &moved, out))?;
        self.check(api, path, pages.len(), locked)
    }

    /// Те саме для файлу, який за потреби можна скласти зі сторінок ще раз.
    pub(super) fn shift_or_rewrite(&self, api: &Pdfium, pages: &[Page], path: &Path, locked: bool) -> Result<(), String> {
        self.shift(api, pages, path, locked).or_else(|_| {
            let draft = self.compose(api, pages, !locked)?;
            files::remove(path).map_err(|e| e.to_string())?;
            self.write_draft(api, draft, path, pages.len(), locked)?;
            self.shift(api, pages, path, locked)
        })
    }
}

/// Замінює файл доповненим: `change` отримує його вміст і пише новий.
fn append(path: &Path, change: impl FnOnce(Vec<u8>, &mut BufWriter<std::fs::File>) -> Result<(), String>) -> Result<(), String> {
    let failed = |e: std::io::Error| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}");
    let mut pdf = Vec::new();
    files::open_attached(path).and_then(|mut f| f.read_to_end(&mut pdf)).map_err(failed)?;
    // Новий вміст пишемо поруч: якщо він не складеться, вихідний файл іще потрібен.
    let next = files::stamped(path);
    let written = files::create(&next).map_err(failed).and_then(|file| {
        let mut out = BufWriter::with_capacity(1 << 20, file);
        change(pdf, &mut out)?;
        out.flush().and_then(|()| out.get_ref().sync_all()).map_err(failed)
    });
    let done = written.and_then(|()| files::rename(&next, path).map_err(failed));
    if done.is_err() {
        let _ = files::remove(&next);
    }
    done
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
    const BOTTOM: Rect = [390.0, 20.0, 590.0, 80.0];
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
            // Рядок номера: базова лінія на 28,9 пт від низу, правий край - 586,8 пт.
            let grid = Grid::of(set.info().sizes[0]);
            let shift = grid.home(BOTTOM)[0] - BOTTOM[0];
            let line = grid.to_view([460.0 + shift, 27.0, 587.0 + shift, 37.0]).map(|v| v as usize);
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
    fn standing_stamps_can_be_moved() {
        let mut env = Env::new("standing");
        env.install_both();
        let turned = |r: i64| dictionary! { "Rotate" => r };
        let (tall, wide) = (a4(), [0.0, 0.0, A4[1], A4[0]]);
        for (name, media, extra) in [
            ("А4", tall, Dictionary::new()),
            ("А3", [0.0, 0.0, 841.92, 1190.4], Dictionary::new()),
            ("обрізана", [0.0, 0.0, 800.0, 1100.0], dictionary! { "CropBox" => numbers(&[100.0, 120.0, 695.2, 961.92]) }),
            ("90", wide, turned(90)),
            ("180", tall, turned(180)),
            ("270", wide, turned(270)),
        ] {
            let path = env.write("page.pdf", pdf(media, extra, "", &[]));
            let mut set = env.open(&path, None);
            let (stamping, places) = both(set.info().sizes[0]);
            set.save(&env.api, &main_pages(1), &path, false, Some((&stamping, &mut env.stamps))).unwrap();
            let before = fs::read(&path).unwrap();
            let ask = |stamps: &mut Stamps, set: SourceSet, page: Page| {
                let mut docs = HashMap::from([(DocId::from("d"), set)]);
                let reply = stamps.answer(&env.api, &mut docs, StampRequest::Standing { doc: "d".into(), page });
                let Some(StampReply::Standing { turn, stamps, .. }) = reply else { panic!("немає відповіді") };
                (docs.remove("d").unwrap(), turn, stamps)
            };
            let near = |a: Rect, b: Rect, by: [f32; 2]| [0, 1, 2, 3].iter().all(|i| (a[*i] - b[*i] - by[i % 2]).abs() < 0.2);
            let (back, turn, found) = ask(&mut env.stamps, set, Page::main(0));
            set = back;
            assert_eq!(found.iter().map(|s| s.number).collect::<Vec<_>>(), [1, 2], "{name}");
            for (s, wanted) in found.iter().zip(places) {
                assert!(near(s.rect, wanted, [0.0; 2]), "{name}: {:?} {wanted:?}", s.rect);
                // Малюнок - самий штамп на прозорому тлі.
                let at = |x: f32, y: f32| ((s.size[1] as f32 * y) as usize * s.size[0] as usize + (s.size[0] as f32 * x) as usize) * 4;
                assert_eq!(s.rgba[at(0.1, 0.85)..][..4], [255, 0, 0, 255], "{name}");
                assert_eq!(s.rgba[at(0.1, 0.15) + 3], 0, "{name}");
            }

            // Верхній - вниз і праворуч, нижній - угору й ліворуч.
            let view = [[60.0, 150.0], [-120.0, -200.0]];
            let mut page = Page::main(0);
            for (s, by) in found.iter().zip(view) {
                page = page.with_shift(s.number, crate::stamps::across(turn, by)).unwrap();
            }
            let show = |set: &mut SourceSet, page: Page| {
                let size = set.sources[&0].sizes[0].map(|v| v.round() as u32);
                let (doc, page) = set.drawn(&env.api, page).unwrap();
                let request = RenderRequest { doc: "d".into(), page, full: size, crop: [0, 0, size[0], size[1]], thumb: false };
                (doc.render(&env.api, &request).unwrap(), size)
            };
            let wanted = [0, 1].map(|i| crate::stamps::moved(places[i], view[i]));
            let check = |pixels: &(Vec<u8>, [u32; 2])| {
                wanted.iter().for_each(|r| check_marks(pixels, *r, name));
                // На старому місці порожньо.
                let r = places[0];
                let i = ((r[1] + (r[3] - r[1]) * 0.85) as usize * pixels.1[0] as usize + (r[0] + (r[2] - r[0]) * 0.1) as usize) * 4;
                assert_eq!(pixels.0[i..i + 3], [255; 3], "{name}");
            };
            check(&show(&mut set, page));
            // Сам документ до збереження не змінюється.
            places.iter().for_each(|r| check_marks(&show(&mut set, Page::main(0)), *r, name));
            assert_eq!(fs::read(&path).unwrap(), before);

            // Копія і сам файл.
            let copy = env.dir.join("копія.pdf");
            set.save(&env.api, &[page], &copy, true, None).unwrap();
            let mut other = env.open(&copy, None);
            check(&show(&mut other, Page::main(0)));
            other.close(&env.api);
            set.save(&env.api, &[page], &path, false, None).unwrap();
            check(&show(&mut set, Page::main(0)));
            let after = fs::read(&path).unwrap();
            assert_eq!(after[..before.len()], before[..], "{name}: дописано в кінець");
            assert!(after.len() < before.len() + 4000, "{name}: {}", after.len());
            let doc = Document::load_mem(&after).unwrap();
            let annots = doc.get_page_annotations(doc.page_iter().next().unwrap()).unwrap();
            assert_eq!(annots.len(), 4);
            // Спливне вікно йде за штампом.
            let old = Document::load_mem(&before).unwrap();
            let rects = |doc: &Document| -> Vec<Vec<f32>> {
                let all = doc.get_page_annotations(doc.page_iter().next().unwrap()).unwrap();
                all.iter().map(|a| a.get(b"Rect").unwrap().as_array().unwrap().iter().map(|v| v.as_float().unwrap()).collect()).collect()
            };
            let (a, b) = (rects(&old), rects(&doc));
            assert!((0..4).all(|i| ((b[1][i] - a[1][i]) - (b[0][i] - a[0][i])).abs() < 0.01), "{name}");
            // Ще раз, уже зі збереженого.
            let (back, _, found) = ask(&mut env.stamps, set, Page::main(0));
            assert!(found.iter().zip(wanted).all(|(s, w)| near(s.rect, w, [0.0; 2])), "{name}");
            back.close(&env.api);
        }
        assert_eq!(fs::read_dir(&env.dir).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "tmp")).count(), 0);
    }

    #[test]
    fn moved_stamp_survives_page_edits() {
        let mut env = Env::new("mixed");
        env.install_both();
        let path = env.dir.join("locked.pdf");
        fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/locked_form.pdf"), &path).unwrap();
        let mut set = env.open(&path, Some("пароль1"));
        let count = set.info().sizes.len();
        let (stamping, places) = both(set.info().sizes[0]);
        set.save(&env.api, &main_pages(count), &path, false, Some((&stamping, &mut env.stamps))).unwrap();
        // Один штамп у цьому файлі вже був, тому нижній - третій. Сторінка переїжджає в кінець.
        let mut pages = main_pages(count).to_vec();
        pages[0] = pages[0].with_shift(3, [-100.0, 150.0]).unwrap();
        pages.rotate_left(1);
        set.save(&env.api, &pages, &path, false, None).unwrap();
        let size = set.info().sizes[count - 1].map(|v| v.round() as u32);
        let request = RenderRequest { doc: "d".into(), page: Page::main(count - 1), full: size, crop: [0, 0, size[0], size[1]], thumb: false };
        let pixels = (set.sources.get_mut(&0).unwrap().render(&env.api, &request).unwrap(), size);
        check_marks(&pixels, crate::stamps::moved(places[1], [-100.0, -150.0]), "нижній");
        set.close(&env.api);
        assert!(SourceSet::open(&env.api, path, None).is_err(), "пароль має лишитися");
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

    /// Сторінка завбільшки зі штамп: рамка 170 x 68 і написи `words` (місце, текст) по 7 пт.
    fn small_template(words: &[(f32, f32, &str)]) -> Document {
        use crate::stamps::font;
        use subsetter::GlyphRemapper;
        use ttf_parser::Face;
        let data = fs::read(font::system("times.ttf")).unwrap();
        let face = Face::parse(&data, 0).unwrap();
        let mut map = GlyphRemapper::new();
        let mut content = String::from("0.2 0.4 0.8 RG 1.4 w 0.7 32 168.6 66.6 re S");
        let mut chars = Vec::new();
        for (x, y, text) in words {
            let codes: String = text
                .chars()
                .map(|c| {
                    let code = map.remap(face.glyph_index(c).unwrap().0);
                    chars.push((code, c));
                    format!("{code:04X}")
                })
                .collect();
            content += &format!(" BT /F1 7 Tf {x} {y} Td <{codes}> Tj ET");
        }
        let mut doc = pdf([0.0, 0.0, 170.16, 99.36], Dictionary::new(), &content, &[]);
        let subset = subsetter::subset(&data, 0, &map).unwrap();
        let font = font::embed(&mut doc, &face, &map, subset, chars);
        let page = doc.page_iter().next().unwrap();
        let resources = dictionary! { "Font" => dictionary! { "F1" => font } };
        doc.get_object_mut(page).unwrap().as_dict_mut().unwrap().set("Resources", resources);
        doc
    }

    #[test]
    fn bare_stamp_takes_the_place_from_the_old_script() {
        let mut env = Env::new("bare");
        let words = [(8.0, 80.0, "Суд 2026"), (8.0, 47.0, "Вх.№"), (35.0, 47.0, "ЕП-"), (130.0, 47.0, "20"), (137.0, 47.0, "26"), (155.0, 47.0, "р.")];
        let file = env.write("Вхідна ел.pdf", small_template(&words));
        for slot in [Slot::IncomingEmail, Slot::ECourt] {
            install(&env.api, slot, &file, &env.stamps.dir).unwrap();
            let look = Look { slot, text: None, shift: [0.0; 2], scale: [4.0; 2] };
            let picture = env.stamps.draw(&env.api, &look).unwrap().unwrap();
            let [x, top] = slot.corner();
            // Натуральна величина, лівий верхній кут там, де ставив скрипт.
            let expected = [x, top - 68.06, x + 170.0, top];
            assert!(picture.bare && picture.rect.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1.6), "{:?}", picture.rect);
            // Чи є щось намальоване між `x0..x1` і `y0..y1` від лівого верхнього кута.
            let [w, _] = picture.size;
            let drawn = |x: [f32; 2], y: [f32; 2]| {
                let cells = |v: [f32; 2]| (v[0] * 4.0) as u32..(v[1] * 4.0) as u32;
                cells(y).any(|y| cells(x).any(|x| picture.rgba[((y * w + x) * 4 + 3) as usize] > 60))
            };
            assert!(drawn([8.0, 48.0], [44.0, 54.0]), "«Вх.№ ЕП-» лишається");
            assert!(drawn([8.0, 40.0], [12.0, 20.0]), "рік в іншому рядку лишається");
            // Рік прибирається лише там, куди програма пише дату.
            assert_eq!(drawn([125.0, 165.0], [44.0, 56.0]), slot.is_top());
        }
    }

    /// Шаблони з теки `PDFWS_STAMPS` (назви файлів - як у слотів) ставить на чистий аркуш поруч: `out-*.pdf`.
    #[test]
    #[ignore = "потрібні власні шаблони"]
    fn own_templates_on_a_blank_sheet() {
        let mut env = Env::new("own");
        let own = PathBuf::from(std::env::var_os("PDFWS_STAMPS").unwrap());
        env.stamps = Stamps::new(own.clone());
        for top in Slot::TOP {
            for bottom in Slot::BOTTOM {
                let path = own.join(format!("out-{top:?}-{bottom:?}.pdf"));
                pdf(a4(), Dictionary::new(), "", &[]).save(&path).unwrap();
                let stamps = [top, bottom].map(|slot| {
                    let text = slot.entry_text("1234", Date { day: 28, month: 12, year: 2026 });
                    let look = Look { slot, text: text.clone(), shift: [0.0; 2], scale: [1.0; 2] };
                    let r = env.stamps.draw(&env.api, &look).unwrap().unwrap().rect;
                    let [x, y] = slot.beside(Some(bottom));
                    Placed { slot, text, shift: [0.0; 2], at: [r[0] + x, r[1] + y] }
                });
                let mut set = env.open(&path, None);
                let stamping = Stamping { number: "1234".into(), stamps: stamps.into() };
                set.save(&env.api, &main_pages(1), &path, false, Some((&stamping, &mut env.stamps))).unwrap();
                set.close(&env.api);
            }
        }
    }

    #[test]
    fn printed_year_is_found_only_at_the_end_of_the_number_line() {
        let find = |words: &[&str]| {
            let words: Vec<Vec<char>> = words.iter().map(|w| w.chars().collect()).collect();
            let row: Vec<_> = words.iter().enumerate().map(|(i, w)| ([i as f32 * 20.0, 10.0, i as f32 * 20.0 + 15.0, 18.0], w.as_slice())).collect();
            printed_year(&row)
        };
        assert_eq!(find(&["Вх.№", "ЕП-", "20", "2", "6", "", "р."]), [2, 3, 4, 6]);
        assert_eq!(find(&["№", "2027", "року"]), [1, 2]);
        assert_eq!(find(&["№", "2026"]), [1]);
        for other in [&["№", "ЕП- 2026 р."][..], &["№", "р."], &["№", "12345678"], &["2026", "р."], &["№"], &[]] {
            assert!(find(other).is_empty(), "{other:?}");
        }
    }

    #[test]
    fn badge_is_exported_onto_the_chosen_page() {
        let env = Env::new("badge");
        let path = env.write("a.pdf", pdf(a4(), Dictionary::new(), "", &[]));
        let before = fs::read(&path).unwrap();
        let mut set = env.open(&path, None);
        let extra = env.write("b.pdf", pdf([0.0, 0.0, A4[1], A4[0]], dictionary! { "Rotate" => 90 }, "", &[]));
        set.attach_file(&env.api, 1, &extra).unwrap();
        let pages = [Page::main(0), Page::new(1, 0)];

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
