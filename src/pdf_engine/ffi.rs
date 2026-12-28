//! Мінімальні FFI-біндинги до pdfium.dll (збірка chromium/8179, заголовки fpdfview.h, fpdf_text.h, fpdf_edit.h, fpdf_ppo.h, fpdf_save.h).
//!
//! PDFium не є потокобезпечним: усі виклики робить лише потік рушія (`super::Engine`).

#![allow(non_snake_case)]

use libloading::Library;
use std::{
    ffi::{c_char, c_int, c_uint, c_ulong, c_void},
    path::Path,
    ptr,
};

pub type Document = *mut c_void;
pub type Page = *mut c_void;
pub type Bitmap = *mut c_void;
pub type TextPage = *mut c_void;
pub type Form = *mut c_void;
pub type PageObject = *mut c_void;
pub type Attachment = *mut c_void;
pub type Annotation = *mut c_void;
pub type Link = *mut c_void;
pub type Action = *mut c_void;
pub type XObject = *mut c_void;
pub type ClipPath = *const c_void;
pub type PathSegment = *const c_void;

pub const ERR_PASSWORD: c_ulong = 4;
pub const ERR_SECURITY: c_ulong = 5;
pub const FORM_TYPE_NONE: c_int = 0;
pub const BITMAP_BGRX: c_int = 3;
pub const FLAG_ANNOT: c_int = 0x01;
/// Вихід у порядку RGBx замість BGRx.
pub const FLAG_REVERSE_BYTE_ORDER: c_int = 0x10;

/// Невидимий текст: так сканери зберігають результат власного OCR поверх зображення.
pub const TEXT_INVISIBLE: c_int = 3;
pub const BITMAP_GRAY: c_int = 1;
pub const BITMAP_BGR: c_int = 2;
pub const BITMAP_BGRA: c_int = 4;
pub const OBJECT_TEXT: c_int = 1;
pub const OBJECT_IMAGE: c_int = 3;
pub const OBJECT_SHADING: c_int = 4;
pub const OBJECT_FORM: c_int = 5;
pub const ANNOTATION_STAMP: c_int = 13;
/// Дія «відкрити адресу».
pub const ACTION_URI: c_ulong = 3;
/// Рендер на принтер.
pub const FLAG_PRINTING: c_int = 0x800;

/// Записати файл повністю, без старих версій об'єктів.
pub const SAVE_NO_INCREMENTAL: c_ulong = 2;

#[repr(C)]
#[derive(Default)]
pub struct SizeF {
    pub width: f32,
    pub height: f32,
}

/// FS_RECTF: координати сторінки, вісь Y знизу вгору.
#[repr(C)]
#[derive(Default)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// FS_MATRIX: x' = a*x + c*y + e, y' = b*x + d*y + f.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Matrix {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub e: f32,
    pub f: f32,
}

/// FPDF_IMAGEOBJ_METADATA.
#[repr(C)]
#[derive(Default)]
pub struct ImageMetadata {
    pub width: c_uint,
    pub height: c_uint,
    pub horizontal_dpi: f32,
    pub vertical_dpi: f32,
    pub bits_per_pixel: c_uint,
    /// 0 - невідомий: так позначено зображення-маски.
    pub colorspace: c_int,
    pub marked_content_id: c_int,
}

#[repr(C)]
pub struct FileAccess {
    pub len: c_ulong,
    pub get_block: unsafe extern "C" fn(*mut c_void, c_ulong, *mut u8, c_ulong) -> c_int,
    pub param: *mut c_void,
}

#[repr(C)]
pub struct FileWrite {
    pub version: c_int,
    pub write_block: unsafe extern "C" fn(*mut FileWrite, *const c_void, c_ulong) -> c_int,
    /// Далі - наші дані; PDFium їх не торкається.
    pub out: std::io::BufWriter<std::fs::File>,
    pub error: Option<std::io::Error>,
}

#[repr(C)]
pub struct SystemTime([u16; 8]);

type This = *mut FormFillInfo;

/// FPDF_FORMFILLINFO версії 1 (збірка без XFA та JavaScript).
///
/// Модуль форм потрібен лише для малювання полів, тому обов'язкові колбеки порожні.
#[repr(C)]
pub struct FormFillInfo {
    version: c_int,
    release: *const c_void,
    invalidate: extern "C" fn(This, Page, f64, f64, f64, f64),
    output_selected_rect: *const c_void,
    set_cursor: extern "C" fn(This, c_int),
    set_timer: extern "C" fn(This, c_int, *const c_void) -> c_int,
    kill_timer: extern "C" fn(This, c_int),
    get_local_time: extern "C" fn(This) -> SystemTime,
    on_change: *const c_void,
    get_page: extern "C" fn(This, Document, c_int) -> Page,
    get_current_page: extern "C" fn(This, Document) -> Page,
    get_rotation: extern "C" fn(This, Page) -> c_int,
    execute_named_action: extern "C" fn(This, *const c_char),
    set_text_field_focus: *const c_void,
    do_uri_action: *const c_void,
    do_go_to_action: *const c_void,
    js_platform: *const c_void,
    /// Поля версії 2; PDFium їх не читає за version = 1.
    unused: [*const c_void; 24],
}

impl FormFillInfo {
    pub fn new() -> Self {
        extern "C" fn invalidate(_: This, _: Page, _: f64, _: f64, _: f64, _: f64) {}
        extern "C" fn set_cursor(_: This, _: c_int) {}
        extern "C" fn set_timer(_: This, _: c_int, _: *const c_void) -> c_int {
            0
        }
        extern "C" fn kill_timer(_: This, _: c_int) {}
        extern "C" fn get_local_time(_: This) -> SystemTime {
            SystemTime([0; 8])
        }
        extern "C" fn get_page(_: This, _: Document, _: c_int) -> Page {
            ptr::null_mut()
        }
        extern "C" fn get_current_page(_: This, _: Document) -> Page {
            ptr::null_mut()
        }
        extern "C" fn get_rotation(_: This, _: Page) -> c_int {
            0
        }
        extern "C" fn execute_named_action(_: This, _: *const c_char) {}
        Self {
            version: 1,
            release: ptr::null(),
            invalidate,
            output_selected_rect: ptr::null(),
            set_cursor,
            set_timer,
            kill_timer,
            get_local_time,
            on_change: ptr::null(),
            get_page,
            get_current_page,
            get_rotation,
            execute_named_action,
            set_text_field_focus: ptr::null(),
            do_uri_action: ptr::null(),
            do_go_to_action: ptr::null(),
            js_platform: ptr::null(),
            unused: [ptr::null(); 24],
        }
    }
}

macro_rules! pdfium_api {
    ($(fn $name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub struct Pdfium {
            $(pub $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            // Вказівники дійсні, доки завантажена бібліотека.
            _lib: Library,
        }

        impl Pdfium {
            fn bind(lib: Library) -> Result<Self, libloading::Error> {
                // SAFETY: сигнатури відповідають заголовкам PDFium.
                unsafe {
                    $(let $name = *lib.get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
                        concat!(stringify!($name), "\0").as_bytes(),
                    )?;)*
                    Ok(Self { $($name,)* _lib: lib })
                }
            }
        }
    };
}

pdfium_api! {
    fn FPDF_InitLibrary();
    fn FPDF_GetLastError() -> c_ulong;
    fn FPDF_LoadCustomDocument(*mut FileAccess, *const c_char) -> Document;
    fn FPDF_CloseDocument(Document);
    fn FPDF_GetPageCount(Document) -> c_int;
    fn FPDF_GetPageSizeByIndexF(Document, c_int, *mut SizeF) -> c_int;
    fn FPDF_LoadPage(Document, c_int) -> Page;
    fn FPDF_ClosePage(Page);
    fn FPDFBitmap_CreateEx(c_int, c_int, c_int, *mut c_void, c_int) -> Bitmap;
    fn FPDFBitmap_FillRect(Bitmap, c_int, c_int, c_int, c_int, c_uint) -> c_int;
    fn FPDFBitmap_Destroy(Bitmap);
    fn FPDF_RenderPageBitmap(Bitmap, Page, c_int, c_int, c_int, c_int, c_int, c_int);
    fn FPDF_GetFormType(Document) -> c_int;
    fn FPDFDOC_InitFormFillEnvironment(Document, *mut FormFillInfo) -> Form;
    fn FPDFDOC_ExitFormFillEnvironment(Form);
    fn FORM_OnAfterLoadPage(Page, Form);
    fn FORM_OnBeforeClosePage(Page, Form);
    fn FPDF_FFLDraw(Form, Bitmap, Page, c_int, c_int, c_int, c_int, c_int, c_int);
    fn FPDF_PageToDevice(Page, c_int, c_int, c_int, c_int, c_int, f64, f64, *mut c_int, *mut c_int) -> c_int;
    fn FPDFText_LoadPage(Page) -> TextPage;
    fn FPDFText_ClosePage(TextPage);
    fn FPDFText_CountChars(TextPage) -> c_int;
    fn FPDFText_GetUnicode(TextPage, c_int) -> c_uint;
    fn FPDFText_HasUnicodeMapError(TextPage, c_int) -> c_int;
    fn FPDFText_GetLooseCharBox(TextPage, c_int, *mut RectF) -> c_int;
    fn FPDFText_GetFontSize(TextPage, c_int) -> f64;
    fn FPDFText_GetMatrix(TextPage, c_int, *mut Matrix) -> c_int;
    fn FPDFText_GetTextObject(TextPage, c_int) -> PageObject;
    fn FPDFTextObj_GetTextRenderMode(PageObject) -> c_int;
    fn FPDFTextObj_GetText(PageObject, TextPage, *mut u16, c_ulong) -> c_ulong;
    fn FPDF_CreateNewDocument() -> Document;
    fn FPDF_ImportPagesByIndex(Document, Document, *const c_int, c_ulong, c_int) -> c_int;
    fn FPDF_MovePages(Document, *const c_int, c_ulong, c_int) -> c_int;
    fn FPDFPage_Delete(Document, c_int);
    fn FPDFPage_GetRotation(Page) -> c_int;
    fn FPDFPage_SetRotation(Page, c_int);
    fn FPDF_SaveAsCopy(Document, *mut FileWrite, c_ulong) -> c_int;
    fn FPDF_GetSignatureCount(Document) -> c_int;
    fn FPDFDoc_GetJavaScriptActionCount(Document) -> c_int;
    fn FPDFDoc_GetAttachmentCount(Document) -> c_int;
    fn FPDFDoc_GetAttachment(Document, c_int) -> Attachment;
    fn FPDFAttachment_GetName(Attachment, *mut u16, c_ulong) -> c_ulong;
    fn FPDF_DestroyLibrary();
    fn FPDF_LoadMemDocument64(*const c_void, usize, *const c_char) -> Document;
    fn FPDF_GetPageBoundingBox(Page, *mut RectF) -> c_int;
    fn FPDF_RenderPage(*mut c_void, Page, c_int, c_int, c_int, c_int, c_int, c_int) -> c_int;
    fn FPDFPage_HasTransparency(Page) -> c_int;
    fn FPDFPage_CountObjects(Page) -> c_int;
    fn FPDFPage_GetAnnotCount(Page) -> c_int;
    fn FPDFPage_GetAnnot(Page, c_int) -> Annotation;
    fn FPDFPage_CloseAnnot(Annotation);
    fn FPDFAnnot_GetSubtype(Annotation) -> c_int;
    fn FPDFLink_Enumerate(Page, *mut c_int, *mut Link) -> c_int;
    fn FPDFLink_GetAnnotRect(Link, *mut RectF) -> c_int;
    fn FPDFLink_GetAction(Link) -> Action;
    fn FPDFAction_GetType(Action) -> c_ulong;
    fn FPDFAction_GetURIPath(Document, Action, *mut c_void, c_ulong) -> c_ulong;
    fn FPDFPage_GetObject(Page, c_int) -> PageObject;
    fn FPDFPage_InsertObjectAtIndex(Page, PageObject, usize) -> c_int;
    fn FPDFPage_RemoveObject(Page, PageObject) -> c_int;
    fn FPDFPage_GenerateContent(Page) -> c_int;
    fn FPDFPageObj_Destroy(PageObject);
    fn FPDFPageObj_GetType(PageObject) -> c_int;
    fn FPDFPageObj_GetBounds(PageObject, *mut f32, *mut f32, *mut f32, *mut f32) -> c_int;
    fn FPDFPageObj_GetMatrix(PageObject, *mut Matrix) -> c_int;
    fn FPDFPageObj_SetMatrix(PageObject, *const Matrix) -> c_int;
    fn FPDFPageObj_HasTransparency(PageObject) -> c_int;
    fn FPDFPageObj_GetClipPath(PageObject) -> ClipPath;
    fn FPDFClipPath_CountPaths(ClipPath) -> c_int;
    fn FPDFClipPath_CountPathSegments(ClipPath, c_int) -> c_int;
    fn FPDFClipPath_GetPathSegment(ClipPath, c_int, c_int) -> PathSegment;
    fn FPDFPathSegment_GetPoint(PathSegment, *mut f32, *mut f32) -> c_int;
    fn FPDFTextObj_SetTextRenderMode(PageObject, c_int) -> c_int;
    fn FPDFFormObj_CountObjects(PageObject) -> c_int;
    fn FPDFFormObj_GetObject(PageObject, c_ulong) -> PageObject;
    fn FPDFImageObj_GetBitmap(PageObject) -> Bitmap;
    fn FPDFImageObj_GetImageDataRaw(PageObject, *mut c_void, c_ulong) -> c_ulong;
    fn FPDFImageObj_GetImageFilterCount(PageObject) -> c_int;
    fn FPDFImageObj_GetImageFilter(PageObject, c_int, *mut c_void, c_ulong) -> c_ulong;
    fn FPDFImageObj_GetImageMetadata(PageObject, Page, *mut ImageMetadata) -> c_int;
    fn FPDFImageObj_GetImagePixelSize(PageObject, *mut c_uint, *mut c_uint) -> c_int;
    fn FPDFBitmap_GetFormat(Bitmap) -> c_int;
    fn FPDFBitmap_GetBuffer(Bitmap) -> *const u8;
    fn FPDFBitmap_GetWidth(Bitmap) -> c_int;
    fn FPDFBitmap_GetHeight(Bitmap) -> c_int;
    fn FPDFBitmap_GetStride(Bitmap) -> c_int;
    fn FPDF_NewXObjectFromPage(Document, Document, c_int) -> XObject;
    fn FPDF_CloseXObject(XObject);
    fn FPDF_NewFormObjectFromXObject(XObject) -> PageObject;
}

impl Pdfium {
    pub fn load(path: &Path) -> Result<Self, String> {
        // SAFETY: завантажуємо лише власну pdfium.dll за абсолютним шляхом.
        let api = unsafe { Library::new(path) }
            .and_then(Self::bind)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        unsafe { (api.FPDF_InitLibrary)() };
        Ok(api)
    }
}
