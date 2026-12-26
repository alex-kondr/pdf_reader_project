//! Малювання сторінок на принтері: вектором, а де PDFium цього не вміє - картинкою.

use super::{
    DocId, OpenDocument,
    ffi::{self, PageObject, Pdfium},
    page_model::Page,
};
use serde::{Deserialize, Serialize};
use std::ffi::{c_int, c_ulong};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CloseEnhMetaFile, CreateEnhMetaFileW, DIB_RGB_COLORS, DeleteEnhMetaFile, GetDC,
            GetDeviceCaps, GetEnhMetaFileBits, HDC, HORZRES, HORZSIZE, MM_ANISOTROPIC, PlayEnhMetaFile, ReleaseDC, SRCCOPY,
            SetEnhMetaFileBits, SetMapMode, SetViewportExtEx, SetWindowExtEx, StretchDIBits, VERTRES, VERTSIZE,
        },
    },
    core::PCWSTR,
};

/// Куди й що намалювати.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Drawing {
    pub doc: DocId,
    /// `turn` уже враховує поворот під папір.
    pub page: Page,
    /// Контекст принтера; належить потоку друку й процесу рушія не передається.
    #[serde(skip)]
    pub dc: isize,
    /// Роздільність принтера.
    pub dpi: f32,
    /// `x, y, ширина, висота` у точках принтера.
    pub rect: [i32; 4],
    /// Лише картинкою, без вектора.
    pub picture: bool,
}

/// Намальована для принтера сторінка.
#[derive(Serialize, Deserialize)]
pub enum Print {
    /// Метафайл EMF: лінії й літери лишаються вектором.
    Metafile(#[serde(with = "serde_bytes")] Vec<u8>),
    /// BGR, рядки згори вниз, вирівняні до 4 байтів.
    Picture { size: [i32; 2], #[serde(with = "serde_bytes")] bgr: Vec<u8> },
}

/// Рядок BGR, вирівняний до 4 байтів.
fn stride(width: i32) -> usize {
    (width as usize * 3).next_multiple_of(4)
}

impl Print {
    /// Чи можна виводити це на принтер. Непридатний вектор варто замінити картинкою.
    pub fn is_safe(&self) -> bool {
        match self {
            Self::Metafile(data) => is_plain_metafile(data),
            Self::Picture { size: [w, h], bgr } => {
                (1..=1 << 16).contains(w) && (1..=1 << 16).contains(h) && bgr.len() == stride(*w) * *h as usize
            }
        }
    }

    /// Виводить сторінку на контекст принтера.
    pub fn play(&self, drawing: &Drawing) -> bool {
        let dc = HDC(drawing.dc as _);
        let [x, y, width, height] = drawing.rect;
        if !self.is_safe() {
            return false;
        }
        match self {
            Self::Metafile(data) => {
                // SAFETY: записи перевірено, контекст належить потоку, що викликає.
                unsafe {
                    let file = SetEnhMetaFileBits(data);
                    if file.is_invalid() {
                        return false;
                    }
                    let place = RECT { left: x, top: y, right: x + width, bottom: y + height };
                    let done = PlayEnhMetaFile(dc, file, &place).as_bool();
                    let _ = DeleteEnhMetaFile(Some(file));
                    done
                }
            }
            Self::Picture { size: [w, h], bgr } => {
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: *w,
                        // Від'ємна висота: перший рядок угорі.
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 24,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let bits = Some(bgr.as_ptr().cast());
                // SAFETY: довжину буфера щойно перевірено.
                unsafe { StretchDIBits(dc, x, y, width, height, 0, 0, *w, *h, bits, &info, DIB_RGB_COLORS, SRCCOPY) > 0 }
            }
        }
    }
}

/// Метафайл лише з тих записів, якими малює PDFium. Решта команд GDI, зокрема розширення драйверів,
/// у надісланому рушієм файлі означала б, що рушій захоплено.
fn is_plain_metafile(data: &[u8]) -> bool {
    let word = |at: usize| data.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut at = 0;
    loop {
        let (Some(kind), Some(size)) = (word(at), word(at + 4)) else { return false };
        let size = size as usize;
        if size < 8 || !size.is_multiple_of(4) || size > data.len() - at || (at == 0) != (kind == 1) || !RECORDS.contains(&kind) {
            return false;
        }
        at += size;
        if kind == 14 {
            return at == data.len();
        }
    }
}

/// Номери дозволених записів EMF (`[MS-EMF] 2.1.1`).
const RECORDS: &[u32] = &[
    1, 14, // початок і кінець
    2, 3, 4, 5, 6, 7, 8, // криві й ламані
    9, 10, 11, 12, 13, // системи координат
    16, 17, 18, 19, 20, 21, 22, 24, 25, 27, // режими, поточна точка
    28, 29, 30, 33, 34, 35, 36, 58, // відсікання, збереження стану, перетворення
    37, 38, 39, 40, 95, // пера й пензлі
    41, 42, 43, 44, 45, 46, 47, 54, 57, // прості фігури
    59, 60, 61, 62, 63, 64, 65, 66, 67, 68, // контури
    75, 76, 78, 80, 81, 82, 83, 84, // ділянки, зображення, шрифти й текст
    85, 86, 87, 88, 89, 90, 91, 98, 115, // 16-бітні криві, кольори, розташування
];

/// Вища роздільність лише роздуває чергу друку: скани рідко мають більше.
const RASTER_DPI: f32 = 300.0;

/// Чи є серед об'єктів маска. PDFium друкує такі сторінки картинкою з роздільністю принтера, а це сотні мегабайтів.
///
/// SAFETY: об'єкт має належати відкритій сторінці `page`.
unsafe fn has_mask(api: &Pdfium, page: ffi::Page, object: PageObject, depth: u32) -> bool {
    unsafe {
        match (api.FPDFPageObj_GetType)(object) {
            ffi::OBJECT_IMAGE => {
                let mut data = ffi::ImageMetadata::default();
                (api.FPDFImageObj_GetImageMetadata)(object, page, &mut data) != 0
                    && data.bits_per_pixel == 1
                    && data.colorspace == 0
            }
            ffi::OBJECT_FORM if depth > 0 => (0..(api.FPDFFormObj_CountObjects)(object).max(0))
                .any(|i| has_mask(api, page, (api.FPDFFormObj_GetObject)(object, i as c_ulong), depth - 1)),
            _ => false,
        }
    }
}

impl OpenDocument {
    pub(super) fn draw(&mut self, api: &Pdfium, drawing: &Drawing) -> Option<Print> {
        let page = self.page(api, drawing.page.index as usize)?;
        // SAFETY: сторінка відкрита.
        unsafe {
            // Поля форм PDFium малює лише в картинку.
            let plain = !drawing.picture
                && self.form.is_none()
                && (api.FPDFPage_HasTransparency)(page) == 0
                && !(0..(api.FPDFPage_CountObjects)(page))
                    .any(|i| has_mask(api, page, (api.FPDFPage_GetObject)(page, i), 3));
            if plain { metafile(api, page, drawing) } else { self.picture(api, page, drawing) }
        }
    }

    /// SAFETY: сторінка належить документу.
    unsafe fn picture(&self, api: &Pdfium, page: ffi::Page, drawing: &Drawing) -> Option<Print> {
        let scale = (RASTER_DPI / drawing.dpi).min(1.0);
        let size = [drawing.rect[2], drawing.rect[3]].map(|v| ((v as f32 * scale).round() as c_int).max(1));
        let [w, h] = size;
        let mut bgr = vec![255u8; stride(w) * h as usize];
        let (turn, flags) = (drawing.page.turn.into(), ffi::FLAG_ANNOT | ffi::FLAG_PRINTING);
        unsafe {
            let bitmap = (api.FPDFBitmap_CreateEx)(w, h, ffi::BITMAP_BGR, bgr.as_mut_ptr().cast(), stride(w) as c_int);
            if bitmap.is_null() {
                return None;
            }
            (api.FPDF_RenderPageBitmap)(bitmap, page, 0, 0, w, h, turn, flags);
            if let Some((form, _)) = self.form {
                (api.FPDF_FFLDraw)(form, bitmap, page, 0, 0, w, h, turn, flags);
            }
            (api.FPDFBitmap_Destroy)(bitmap);
        }
        Some(Print::Picture { size, bgr })
    }
}

/// Малює сторінку в метафайл, одиниця координат якого - точка принтера.
///
/// SAFETY: сторінка відкрита.
unsafe fn metafile(api: &Pdfium, page: ffi::Page, drawing: &Drawing) -> Option<Print> {
    let [_, _, w, h] = drawing.rect;
    unsafe {
        let screen = GetDC(None);
        let caps = |index| GetDeviceCaps(Some(screen), index).max(1);
        let ([sx, sy], [mx, my]) = ([caps(HORZRES), caps(VERTRES)], [caps(HORZSIZE), caps(VERTSIZE)]);
        // PDFium відсікає все поза екраном, з яким пов'язано метафайл, тож сторінка має на ньому вміститися.
        let fit = (f64::from(sx) / f64::from(w)).min(f64::from(sy) / f64::from(h));
        let view = [w, h].map(|v| ((f64::from(v) * fit) as i32).max(1));
        // Рамка в сотих міліметра.
        let frame = |i: usize, mm: i32, px: i32| (f64::from(view[i]) * f64::from(mm) * 100.0 / f64::from(px)).round() as i32;
        let frame = RECT { left: 0, top: 0, right: frame(0, mx, sx), bottom: frame(1, my, sy) };
        let dc = CreateEnhMetaFileW(Some(screen), PCWSTR::null(), Some(&frame), PCWSTR::null());
        ReleaseDC(None, screen);
        if dc.is_invalid() {
            return None;
        }
        SetMapMode(dc, MM_ANISOTROPIC);
        let mut ok = SetWindowExtEx(dc, w, h, None).as_bool() && SetViewportExtEx(dc, view[0], view[1], None).as_bool();
        let flags = ffi::FLAG_ANNOT | ffi::FLAG_PRINTING;
        ok = ok && (api.FPDF_RenderPage)(dc.0, page, 0, 0, w, h, drawing.page.turn.into(), flags) != 0;
        let file = CloseEnhMetaFile(dc);
        if file.is_invalid() {
            return None;
        }
        let mut data = vec![0; GetEnhMetaFileBits(file, None) as usize];
        ok = ok && GetEnhMetaFileBits(file, Some(&mut data)) as usize == data.len();
        let _ = DeleteEnhMetaFile(Some(file));
        ok.then_some(Print::Metafile(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{PDFIUM_TESTS, RenderRequest, files};
    use std::path::Path;
    use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject};

    /// Те, що побачив би принтер: `play` на білому аркуші в пам'яті.
    fn paper(print: &Print, drawing: &Drawing, [w, h]: [i32; 2]) -> Vec<u8> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        // SAFETY: зображення живе, доки його пікселі не скопійовано.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, bitmap.into());
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (w * h * 4) as usize);
            pixels.fill(255);
            assert!(print.play(&Drawing { dc: dc.0 as isize, ..drawing.clone() }));
            let _ = GdiFlush();
            let out = pixels.to_vec();
            SelectObject(dc, old);
            let _ = (DeleteObject(bitmap.into()), DeleteDC(dc));
            out
        }
    }

    /// Надруковане збігається з тим, що на екрані, до самих країв аркуша.
    #[test]
    fn metafile_matches_the_screen() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let api = Pdfium::load(&root.join("libs/pdfium.dll")).unwrap();
        // Літери й лінії в усіх кутах, на останній сторінці - ще й повернуто.
        let content = |w: i32, h: i32| {
            let text = |x: i32, y: i32| format!("BT /F 24 Tf {x} {y} Td (Corner) Tj ET\n");
            format!(
                "0 0 0 rg {}{}{}{}2 w 3 3 {} {} re S 0.2 0.4 0.8 rg {} {} 120 90 re f",
                text(20, 20), text(w - 110, 20), text(20, h - 40), text(w - 110, h - 40), w - 6, h - 6, w / 2, h / 2
            )
        };
        for (name, size, turn) in [("книжкова", [595, 842], 0), ("альбомна", [842, 595], 0), ("повернута", [595, 842], 1)] {
            use lopdf::{Dictionary, Document, Object, Stream, dictionary};
            let mut pdf = Document::with_version("1.5");
            let pages = pdf.new_object_id();
            let font = pdf.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
            let stream = pdf.add_object(Stream::new(Dictionary::new(), content(size[0], size[1]).into_bytes()));
            let page = pdf.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages, "Contents" => stream,
                "MediaBox" => vec![0.into(), 0.into(), size[0].into(), size[1].into()],
                "Resources" => dictionary! { "Font" => dictionary! { "F" => font } },
            });
            pdf.objects.insert(pages, dictionary! { "Type" => "Pages", "Kids" => vec![Object::from(page)], "Count" => 1 }.into());
            let catalog = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
            pdf.trailer.set("Root", catalog);
            let path = std::env::temp_dir().join(format!("pdfws-print-{}.pdf", std::process::id()));
            pdf.save(&path).unwrap();

            let mut doc = OpenDocument::open(&api, files::open_attached(&path).unwrap(), None).ok().unwrap();
            let page = Page { turn, ..Page::main(0) };
            // Принтер на 300 dpi, сторінка зі зсувом.
            let [w, h] = page.turned([size[0] as f32, size[1] as f32]).map(|v| (v * 300.0 / 72.0) as i32);
            let drawing = Drawing { doc: "d".into(), page, dc: 0, dpi: 300.0, rect: [40, 30, w, h], picture: false };
            let print = doc.draw(&api, &drawing).unwrap();
            assert!(matches!(print, Print::Metafile(_)), "{name}: має бути вектор");
            let picture = doc.draw(&api, &Drawing { picture: true, ..drawing.clone() }).unwrap();
            assert!(matches!(picture, Print::Picture { .. }) && picture.is_safe());
            let sheet = [w + 80, h + 60];
            let printed = paper(&print, &drawing, sheet);
            let full = [w as u32, h as u32];
            let screen = doc.render(&api, &RenderRequest { doc: "d".into(), page, full, crop: [0, 0, full[0], full[1]], thumb: false }).unwrap();
            doc.close(&api);
            std::fs::remove_file(path).unwrap();

            // Порівнюємо клітинками: згладжування країв у принтера й екрана різне.
            const CELL: i32 = 16;
            let dark = |data: &[u8], stride: i32, dx: i32, dy: i32, cx: i32, cy: i32| -> f32 {
                let cells = (0..CELL).flat_map(|y| (0..CELL).map(move |x| (x, y)));
                let sum: i32 = cells.map(|(x, y)| 255 - i32::from(data[(((cy + y + dy) * stride + cx + x + dx) * 4 + 1) as usize])).sum();
                sum as f32 / (CELL * CELL) as f32
            };
            let (mut worst, mut ink) = (0.0f32, 0);
            for cy in (0..h - CELL).step_by(CELL as usize) {
                for cx in (0..w - CELL).step_by(CELL as usize) {
                    let (a, b) = (dark(&printed, sheet[0], 40, 30, cx, cy), dark(&screen, w, 0, 0, cx, cy));
                    ink += i32::from(b > 20.0);
                    worst = worst.max((a - b).abs());
                }
            }
            assert!(ink > 300 && worst < 45.0, "{name}: різниця {worst}, клітинок із вмістом {ink}");
        }
    }

    #[test]
    fn foreign_metafile_records_are_refused() {
        let record = |kind: u32, size: u32| [kind.to_le_bytes(), size.to_le_bytes(), [0; 4], [0; 4]].concat();
        let file = |middle: &[u8]| [&record(1, 16)[..], middle, &record(14, 16)].concat();
        assert!(is_plain_metafile(&file(&record(54, 16))));
        // Команда драйверу, коментар GDI+, брехлива довжина, обірваний файл.
        for bad in [file(&record(105, 16)), file(&record(70, 16)), file(&record(54, 4000)), file(&record(54, 0)), record(1, 16), Vec::new()] {
            assert!(!is_plain_metafile(&bad));
        }
    }
}
