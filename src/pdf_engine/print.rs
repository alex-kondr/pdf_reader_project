//! Малювання сторінок на принтері: вектором, а де PDFium цього не вміє - картинкою.

use super::{
    DocId, OpenDocument,
    ffi::{self, PageObject, Pdfium},
    page_model::Page,
};
use std::ffi::{c_int, c_ulong};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HDC, SRCCOPY, SetViewportOrgEx, StretchDIBits,
};

/// Куди й що намалювати. Контекст належить потоку друку, який чекає на відповідь.
#[derive(Clone, Debug)]
pub struct Drawing {
    pub doc: DocId,
    /// `turn` уже враховує поворот під папір.
    pub page: Page,
    pub dc: isize,
    /// Роздільність принтера.
    pub dpi: f32,
    /// `x, y, ширина, висота` у точках принтера.
    pub rect: [i32; 4],
}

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
    pub(super) fn draw(&mut self, api: &Pdfium, drawing: &Drawing) -> bool {
        let Some(page) = self.page(api, drawing.page.index as usize) else { return false };
        let dc = HDC(drawing.dc as _);
        // SAFETY: сторінка відкрита, контекст живе, доки потік друку чекає на відповідь.
        unsafe {
            // Поля форм PDFium малює лише в картинку.
            let plain = self.form.is_none()
                && (api.FPDFPage_HasTransparency)(page) == 0
                && !(0..(api.FPDFPage_CountObjects)(page))
                    .any(|i| has_mask(api, page, (api.FPDFPage_GetObject)(page, i), 3));
            if !plain {
                return self.draw_raster(api, page, dc, drawing).is_some();
            }
            let [x, y, w, h] = drawing.rect;
            // Зсув через контекст: для деяких сторінок PDFium нехтує власними start_x і start_y.
            if !SetViewportOrgEx(dc, x, y, None).as_bool() {
                return false;
            }
            let flags = ffi::FLAG_ANNOT | ffi::FLAG_PRINTING;
            let done = (api.FPDF_RenderPage)(dc.0, page, 0, 0, w, h, drawing.page.turn.into(), flags) != 0;
            let _ = SetViewportOrgEx(dc, 0, 0, None);
            done
        }
    }

    /// SAFETY: сторінка належить документу, контекст дійсний.
    unsafe fn draw_raster(&self, api: &Pdfium, page: ffi::Page, dc: HDC, drawing: &Drawing) -> Option<()> {
        let [x, y, width, height] = drawing.rect;
        let scale = (RASTER_DPI / drawing.dpi).min(1.0);
        let [w, h] = [width, height].map(|v| ((v as f32 * scale).round() as c_int).max(1));
        // Рядки DIB вирівняно до 4 байтів.
        let stride = (w * 3 + 3) / 4 * 4;
        let mut data = vec![255u8; stride as usize * h as usize];
        let (turn, flags) = (drawing.page.turn.into(), ffi::FLAG_ANNOT | ffi::FLAG_PRINTING);
        unsafe {
            let bitmap = (api.FPDFBitmap_CreateEx)(w, h, ffi::BITMAP_BGR, data.as_mut_ptr().cast(), stride);
            if bitmap.is_null() {
                return None;
            }
            (api.FPDF_RenderPageBitmap)(bitmap, page, 0, 0, w, h, turn, flags);
            if let Some((form, _)) = self.form {
                (api.FPDF_FFLDraw)(form, bitmap, page, 0, 0, w, h, turn, flags);
            }
            (api.FPDFBitmap_Destroy)(bitmap);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    // Від'ємна висота: перший рядок угорі.
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 24,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let bits = Some(data.as_ptr().cast());
            let lines = StretchDIBits(dc, x, y, width, height, 0, 0, w, h, bits, &info, DIB_RGB_COLORS, SRCCOPY);
            (lines > 0).then_some(())
        }
    }
}
