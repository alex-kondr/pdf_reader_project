//! Рушій PDF: єдиний потік-власник PDFium і всіх відкритих документів.
//!
//! PDFium не дозволяє паралельних викликів у межах процесу, тому замість пулу потоків
//! тут один потік із пріоритетами: спершу команди (відкрити/закрити), потім рендер.
//! Список бажаних рендерів UI щокадру замінює повністю, тож застарілі запити
//! після прокручування чи зуму просто не виконуються. Копіювання великого виділення
//! йде по сторінці за раз, упереміш із рендером.

mod ffi;
pub mod sniffer;
pub mod text_layer;

use ffi::Pdfium;
use sniffer::FileKind;
use text_layer::{PageText, PtRect, RawChar};
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CString, c_int, c_ulong, c_void},
    fs::{File, OpenOptions},
    os::windows::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Condvar, Mutex},
    thread,
};

pub type DocId = Arc<str>;

/// Розмір сторінки в пунктах (з урахуванням CropBox і Rotate).
pub type PageSize = [f32; 2];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderRequest {
    pub doc: DocId,
    pub page: usize,
    /// Повний розмір сторінки в пікселях за потрібного масштабу.
    pub full: [u32; 2],
    /// Вирізана ділянка `[x, y, w, h]` усередині `full`.
    pub crop: [u32; 4],
}

impl RenderRequest {
    pub fn is_whole_page(&self) -> bool {
        self.crop == [0, 0, self.full[0], self.full[1]]
    }
}

pub struct RenderedImage {
    pub request: RenderRequest,
    /// RGBA, непрозоре. Порожнє, якщо сторінку не вдалося відрендерити.
    pub rgba: Vec<u8>,
}

/// Позиція в тексті документа: сторінка та номер символу.
pub type TextPos = (usize, usize);

/// Звідки взяти текст.
#[derive(Clone, Debug)]
pub enum Source {
    /// Текстовий шар; ділянки з битими шрифтами повертаються зображеннями.
    Range { from: TextPos, to: TextPos },
    /// Прямокутник сторінки, завжди зображення.
    Area { page: usize, rect: PtRect },
}

/// Фрагмент сторінки для OCR, непрозорий RGBA.
pub struct Snapshot {
    pub size: [u32; 2],
    pub rgba: Vec<u8>,
    pub dpi: u32,
}

pub enum Part {
    Text(String),
    Image(Snapshot),
}

pub struct Extracted {
    pub token: u64,
    /// Розпізнавати через Gemini, а не офлайн.
    pub ai: bool,
    pub parts: Vec<Part>,
    /// Сторінки з битим шрифтом понад ліміт `MAX_IMAGES`.
    pub skipped: usize,
}

const OCR_DPI: f32 = 300.0;
/// Для великих форматів DPI зменшується, щоб сторона не перевищила цього розміру.
const OCR_MAX_SIDE: f32 = 5000.0;
const OCR_PADDING: f32 = 6.0;
const MAX_IMAGES: usize = 20;

#[derive(Debug, Clone)]
pub enum OpenError {
    /// Потрібен пароль; `wrong` - попередній не підійшов.
    Password { wrong: bool },
    /// Файл розпізнано, але його обробка належить до наступних етапів.
    Unsupported(FileKind),
    Failed(String),
}

pub enum EngineEvent {
    Opened { id: DocId, pages: Arc<[PageSize]>, file_size: u64 },
    OpenFailed { id: DocId, error: OpenError },
    /// Документ закрито, дескриптор файлу вже звільнено.
    Closed { id: DocId },
    Rendered(RenderedImage),
    Text { id: DocId, page: usize, text: Arc<PageText> },
    Extracted(Extracted),
}

enum Command {
    Open { id: DocId, path: PathBuf, password: Option<String> },
    Close { id: DocId },
    Text { id: DocId, page: usize },
    Extract(Job),
}

struct Job {
    doc: DocId,
    source: Source,
    out: Extracted,
}

#[derive(Default)]
struct Queue {
    commands: VecDeque<Command>,
    wanted: VecDeque<RenderRequest>,
    /// Рендериться просто зараз; UI ще не знає про результат і може попросити його знову.
    rendering: Option<RenderRequest>,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

pub struct Engine {
    shared: Shared,
}

impl Engine {
    /// `on_event` викликається в потоці рушія.
    pub fn start(dll: PathBuf, on_event: impl Fn(EngineEvent) + Send + 'static) -> Self {
        let shared = Shared::default();
        let queue = shared.clone();
        thread::Builder::new()
            .name("pdf-engine".into())
            .spawn(move || run(&dll, &queue, on_event))
            .expect("не вдалося створити потік рушія PDF");
        Self { shared }
    }

    fn push(&self, command: Command) {
        self.shared.0.lock().unwrap().commands.push_back(command);
        self.shared.1.notify_one();
    }

    pub fn open(&self, id: DocId, path: PathBuf, password: Option<String>) {
        self.push(Command::Open { id, path, password });
    }

    pub fn close(&self, id: DocId) {
        self.push(Command::Close { id });
    }

    /// Текстовий шар сторінки; відповідь - `EngineEvent::Text`.
    pub fn load_text(&self, id: DocId, page: usize) {
        self.push(Command::Text { id, page });
    }

    /// Відповідь - `EngineEvent::Extracted` із тим самим `token`.
    pub fn extract(&self, doc: DocId, source: Source, token: u64, ai: bool) {
        let out = Extracted { token, ai, parts: Vec::new(), skipped: 0 };
        self.push(Command::Extract(Job { doc, source, out }));
    }

    /// Замінює чергу рендеру; перший елемент має найвищий пріоритет.
    pub fn set_wanted(&self, wanted: Vec<RenderRequest>) {
        let mut queue = self.shared.0.lock().unwrap();
        queue.wanted = wanted.into_iter().filter(|r| queue.rendering.as_ref() != Some(r)).collect();
        if !queue.wanted.is_empty() {
            self.shared.1.notify_one();
        }
    }
}

enum Task {
    Command(Command),
    Render(RenderRequest),
    Extract(Job),
}

fn run(dll: &Path, shared: &Shared, on_event: impl Fn(EngineEvent)) {
    let pdfium = Pdfium::load(dll);
    let mut docs: HashMap<DocId, OpenDocument> = HashMap::new();
    // Нове копіювання замінює незакінчене старе.
    let mut job: Option<Job> = None;
    let mut job_turn = true;

    loop {
        let task = {
            let mut queue = shared.0.lock().unwrap();
            loop {
                if let Some(c) = queue.commands.pop_front() {
                    break Task::Command(c);
                }
                if (job_turn || queue.wanted.is_empty())
                    && let Some(j) = job.take()
                {
                    job_turn = false;
                    break Task::Extract(j);
                }
                job_turn = true;
                if let Some(r) = queue.wanted.pop_front() {
                    queue.rendering = Some(r.clone());
                    break Task::Render(r);
                }
                queue = shared.1.wait(queue).unwrap();
            }
        };

        match task {
            Task::Command(Command::Open { id, path, password }) => {
                let result = match &pdfium {
                    Ok(api) => OpenDocument::open(api, &path, password.as_deref()),
                    Err(e) => Err(OpenError::Failed(format!("Не вдалося завантажити pdfium.dll. {e}"))),
                };
                on_event(match result {
                    Ok(doc) => {
                        let (pages, file_size) = (doc.sizes.clone(), doc.file_size);
                        docs.insert(id.clone(), doc);
                        EngineEvent::Opened { id, pages, file_size }
                    }
                    Err(error) => EngineEvent::OpenFailed { id, error },
                });
            }
            Task::Command(Command::Close { id }) => {
                if let (Some(doc), Ok(api)) = (docs.remove(&id), &pdfium) {
                    doc.close(api);
                }
                on_event(EngineEvent::Closed { id });
            }
            Task::Command(Command::Text { id, page }) => {
                if let (Some(doc), Ok(api)) = (docs.get_mut(&id), &pdfium) {
                    let text = Arc::new(doc.text(api, page));
                    on_event(EngineEvent::Text { id, page, text });
                }
            }
            Task::Command(Command::Extract(new)) => {
                job = Some(new);
                job_turn = true;
            }
            Task::Extract(mut current) => {
                let finished = match (docs.get_mut(&current.doc), &pdfium) {
                    (Some(doc), Ok(api)) => doc.extract_step(api, &mut current),
                    _ => true,
                };
                if finished {
                    on_event(EngineEvent::Extracted(current.out));
                } else {
                    job = Some(current);
                }
            }
            Task::Render(request) => {
                if let (Some(doc), Ok(api)) = (docs.get_mut(&request.doc), &pdfium) {
                    let rgba = doc.render(api, &request).unwrap_or_default();
                    on_event(EngineEvent::Rendered(RenderedImage { request, rgba }));
                }
                shared.0.lock().unwrap().rendering = None;
            }
        }
    }
}

/// Читання блоками: PDFium запитує дані дрібними шматками по ~512 байт.
struct BlockReader {
    file: File,
    block: Vec<u8>,
    block_start: u64,
}

const BLOCK: u64 = 64 * 1024;

impl BlockReader {
    fn read(&mut self, position: u64, out: &mut [u8]) -> std::io::Result<()> {
        if out.len() as u64 >= BLOCK {
            return read_exact_at(&self.file, position, out);
        }
        let mut done = 0;
        while done < out.len() {
            let at = position + done as u64;
            let start = at / BLOCK * BLOCK;
            if self.block.is_empty() || self.block_start != start {
                self.block.resize(BLOCK as usize, 0);
                let mut filled = 0;
                while filled < self.block.len() {
                    match self.file.seek_read(&mut self.block[filled..], start + filled as u64) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) => {
                            self.block.clear();
                            return Err(e);
                        }
                    }
                }
                self.block.truncate(filled);
                self.block_start = start;
            }
            let offset = (at - start) as usize;
            let n = self.block.len().saturating_sub(offset).min(out.len() - done);
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            out[done..done + n].copy_from_slice(&self.block[offset..offset + n]);
            done += n;
        }
        Ok(())
    }
}

fn read_exact_at(file: &File, mut position: u64, mut out: &mut [u8]) -> std::io::Result<()> {
    while !out.is_empty() {
        match file.seek_read(out, position)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                position += n as u64;
                out = &mut out[n..];
            }
        }
    }
    Ok(())
}

unsafe extern "C" fn get_block(param: *mut c_void, position: c_ulong, out: *mut u8, size: c_ulong) -> c_int {
    // SAFETY: param вказує на BlockReader, що живе довше за документ; буфер надає PDFium.
    let (reader, out) = unsafe {
        (&mut *param.cast::<BlockReader>(), std::slice::from_raw_parts_mut(out, size as usize))
    };
    c_int::from(reader.read(position.into(), out).is_ok())
}

struct OpenDocument {
    handle: ffi::Document,
    sizes: Arc<[PageSize]>,
    file_size: u64,
    /// Нещодавно завантажені сторінки, найновіша остання.
    pages: Vec<(usize, ffi::Page)>,
    /// Модуль форм, лише якщо в документі є поля.
    form: Option<(ffi::Form, *mut ffi::FormFillInfo)>,
    /// Обидва вказівники належать нам і звільняються після FPDF_CloseDocument.
    access: *mut ffi::FileAccess,
    reader: *mut BlockReader,
}

const LOADED_PAGES: usize = 6;
const A4: PageSize = [595.2, 841.92];

/// Поки документ відкрито, інші програми можуть його читати, але не змінювати.
/// Якщо файл уже хтось відкрив на запис, послаблюємо вимогу, щоб усе одно показати його.
fn open_shared(path: &Path) -> std::io::Result<File> {
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path) {
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => File::open(path),
        other => other,
    }
}

impl OpenDocument {
    fn open(api: &Pdfium, path: &Path, password: Option<&str>) -> Result<Self, OpenError> {
        let failed = |e: std::io::Error| OpenError::Failed(format!("Не вдалося прочитати файл: {e}"));
        let mut file = open_shared(path).map_err(failed)?;
        let file_size = file.metadata().map_err(failed)?.len();
        match sniffer::sniff(&mut file).map_err(failed)? {
            FileKind::Pdf => {}
            other => return Err(OpenError::Unsupported(other)),
        }
        let len = c_ulong::try_from(file_size)
            .map_err(|_| OpenError::Failed("Файли понад 4 ГБ не підтримуються.".into()))?;
        let c_password = CString::new(password.unwrap_or_default())
            .map_err(|_| OpenError::Password { wrong: true })?;

        let reader = Box::into_raw(Box::new(BlockReader { file, block: Vec::new(), block_start: 0 }));
        let access = Box::into_raw(Box::new(ffi::FileAccess { len, get_block, param: reader.cast() }));
        // SAFETY: access і reader живуть до `close`.
        let handle = unsafe { (api.FPDF_LoadCustomDocument)(access, c_password.as_ptr()) };
        let mut doc = Self { handle, sizes: Arc::new([]), file_size, pages: Vec::new(), form: None, access, reader };
        if handle.is_null() {
            let code = unsafe { (api.FPDF_GetLastError)() };
            doc.close(api);
            return Err(match code {
                ffi::ERR_PASSWORD => OpenError::Password { wrong: password.is_some() },
                ffi::ERR_SECURITY => OpenError::Failed("Непідтримуваний тип шифрування PDF.".into()),
                _ => OpenError::Failed("Файл пошкоджено або це не PDF.".into()),
            });
        }

        if unsafe { (api.FPDF_GetFormType)(handle) } != ffi::FORM_TYPE_NONE {
            let info = Box::into_raw(Box::new(ffi::FormFillInfo::new()));
            // SAFETY: info живе до FPDFDOC_ExitFormFillEnvironment у `close`.
            doc.form = Some((unsafe { (api.FPDFDOC_InitFormFillEnvironment)(handle, info) }, info));
        }

        let count = unsafe { (api.FPDF_GetPageCount)(handle) };
        if count <= 0 {
            doc.close(api);
            return Err(OpenError::Failed("У документі немає жодної сторінки.".into()));
        }
        doc.sizes = (0..count)
            .map(|i| {
                let mut size = ffi::SizeF::default();
                let ok = unsafe { (api.FPDF_GetPageSizeByIndexF)(handle, i, &mut size) } != 0;
                if ok && size.width >= 1.0 && size.height >= 1.0 { [size.width, size.height] } else { A4 }
            })
            .collect();
        Ok(doc)
    }

    fn page(&mut self, api: &Pdfium, index: usize) -> Option<ffi::Page> {
        if let Some(at) = self.pages.iter().position(|(i, _)| *i == index) {
            let entry = self.pages.remove(at);
            self.pages.push(entry);
            return Some(entry.1);
        }
        let page = unsafe { (api.FPDF_LoadPage)(self.handle, index as c_int) };
        if page.is_null() {
            return None;
        }
        if self.pages.len() == LOADED_PAGES {
            let oldest = self.pages.remove(0).1;
            self.close_page(api, oldest);
        }
        if let Some((form, _)) = self.form {
            unsafe { (api.FORM_OnAfterLoadPage)(page, form) };
        }
        self.pages.push((index, page));
        Some(page)
    }

    fn close_page(&self, api: &Pdfium, page: ffi::Page) {
        unsafe {
            if let Some((form, _)) = self.form {
                (api.FORM_OnBeforeClosePage)(page, form);
            }
            (api.FPDF_ClosePage)(page);
        }
    }

    fn render(&mut self, api: &Pdfium, request: &RenderRequest) -> Option<Vec<u8>> {
        let [x, y, w, h] = request.crop.map(|v| v as c_int);
        let [full_w, full_h] = request.full.map(|v| v as c_int);
        if w <= 0 || h <= 0 {
            return None;
        }
        let page = self.page(api, request.page)?;
        let mut rgba = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: буфер має рівно w*h*4 байтів і живе довше за bitmap.
        unsafe {
            let bitmap = (api.FPDFBitmap_CreateEx)(w, h, ffi::BITMAP_BGRX, rgba.as_mut_ptr().cast(), w * 4);
            if bitmap.is_null() {
                return None;
            }
            (api.FPDFBitmap_FillRect)(bitmap, 0, 0, w, h, 0xFFFF_FFFF);
            let flags = ffi::FLAG_ANNOT | ffi::FLAG_REVERSE_BYTE_ORDER;
            (api.FPDF_RenderPageBitmap)(bitmap, page, -x, -y, full_w, full_h, 0, flags);
            if let Some((form, _)) = self.form {
                (api.FPDF_FFLDraw)(form, bitmap, page, -x, -y, full_w, full_h, 0, flags);
            }
            (api.FPDFBitmap_Destroy)(bitmap);
        }
        // Четвертий байт у форматі BGRx не визначений.
        rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        Some(rgba)
    }

    fn text(&mut self, api: &Pdfium, index: usize) -> PageText {
        let Some(page) = self.page(api, index) else { return PageText::default() };
        // Уявний «екран» зі 100 точок на пункт: PDFium сам врахує CropBox і Rotate.
        const PRECISION: f32 = 100.0;
        let [w, h] = self.sizes[index].map(|v| (v * PRECISION) as c_int);
        let to_view = |x: f32, y: f32| {
            let (mut dx, mut dy) = (0, 0);
            unsafe { (api.FPDF_PageToDevice)(page, 0, 0, w, h, 0, x.into(), y.into(), &mut dx, &mut dy) };
            [dx as f32 / PRECISION, dy as f32 / PRECISION]
        };
        // SAFETY: сторінка завантажена, текстова сторінка закривається тут же.
        unsafe {
            let text = (api.FPDFText_LoadPage)(page);
            if text.is_null() {
                return PageText::default();
            }
            let chars = (0..(api.FPDFText_CountChars)(text))
                .map(|i| {
                    let mut r = ffi::RectF::default();
                    (api.FPDFText_GetLooseCharBox)(text, i, &mut r);
                    let (a, b) = (to_view(r.left, r.top), to_view(r.right, r.bottom));
                    RawChar {
                        unicode: (api.FPDFText_GetUnicode)(text, i),
                        map_error: (api.FPDFText_HasUnicodeMapError)(text, i) == 1,
                        rect: [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])],
                    }
                })
                .collect();
            (api.FPDFText_ClosePage)(text);
            PageText::new(chars)
        }
    }

    /// Обробляє одну сторінку завдання. `true` - завдання виконано.
    fn extract_step(&mut self, api: &Pdfium, job: &mut Job) -> bool {
        match &mut job.source {
            Source::Area { page, rect } => {
                job.out.parts.extend(self.snapshot(api, *page, *rect).map(Part::Image));
                true
            }
            Source::Range { from, to } => {
                let page = from.0;
                let last = page >= to.0.min(self.sizes.len() - 1);
                let text = self.text(api, page);
                let range = from.1..if last { to.1 } else { usize::MAX };
                if !text.is_broken(range.clone()) {
                    job.out.parts.push(Part::Text(text.text(range)));
                } else if job.out.parts.iter().filter(|p| matches!(p, Part::Image(_))).count() < MAX_IMAGES {
                    let rects = text.rects(range);
                    job.out.parts.extend(self.snapshot_of(api, page, &rects).map(Part::Image));
                } else {
                    job.out.skipped += 1;
                }
                *from = (page + 1, 0);
                last
            }
        }
    }

    fn snapshot(&mut self, api: &Pdfium, page: usize, rect: PtRect) -> Option<Snapshot> {
        let [w, h] = *self.sizes.get(page)?;
        let side = (rect[2] - rect[0]).max(rect[3] - rect[1]).max(1.0);
        let scale = (OCR_DPI / 72.0).min(OCR_MAX_SIDE / side);
        let full = [w, h].map(|v| (v * scale).round().max(1.0));
        let lo = |v: f32| (v * scale - OCR_PADDING).floor().max(0.0) as u32;
        let hi = |v: f32, max: f32| (v * scale + OCR_PADDING).ceil().min(max) as u32;
        let (x, y) = (lo(rect[0]), lo(rect[1]));
        let size = [hi(rect[2], full[0]).checked_sub(x)?, hi(rect[3], full[1]).checked_sub(y)?];
        let request = RenderRequest {
            doc: "".into(),
            page,
            full: full.map(|v| v as u32),
            crop: [x, y, size[0], size[1]],
        };
        let rgba = self.render(api, &request)?;
        Some(Snapshot { size, rgba, dpi: (scale * 72.0).round() as u32 })
    }

    /// Знімок лише вказаних рядків: усе інше в межах спільного прямокутника зафарбовано білим.
    fn snapshot_of(&mut self, api: &Pdfium, page: usize, rects: &[PtRect]) -> Option<Snapshot> {
        let all = rects.iter().copied().reduce(|a, b| {
            [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
        })?;
        let mut image = self.snapshot(api, page, all)?;
        let scale = image.dpi as f32 / 72.0;
        let origin = [all[0], all[1]].map(|v| (v * scale - OCR_PADDING).floor().max(0.0));
        let width = image.size[0] as usize;
        let mut keep = vec![false; image.rgba.len() / 4];
        for r in rects {
            let span = |axis: usize, max: usize| {
                let lo = (r[axis] * scale - origin[axis] - 2.0).max(0.0) as usize;
                let hi = (r[axis + 2] * scale - origin[axis] + 2.0).max(0.0) as usize;
                lo.min(max)..hi.min(max)
            };
            let columns = span(0, width);
            for y in span(1, image.size[1] as usize) {
                keep[y * width + columns.start..y * width + columns.end].fill(true);
            }
        }
        for (pixel, _) in image.rgba.as_chunks_mut::<4>().0.iter_mut().zip(keep).filter(|(_, k)| !k) {
            pixel.fill(255);
        }
        Some(image)
    }

    fn close(mut self, api: &Pdfium) {
        for (_, page) in std::mem::take(&mut self.pages) {
            self.close_page(api, page);
        }
        // SAFETY: порядок важливий: сторінки, форма, документ, і лише потім джерело даних.
        unsafe {
            if let Some((form, info)) = self.form.take() {
                (api.FPDFDOC_ExitFormFillEnvironment)(form);
                drop(Box::from_raw(info));
            }
            if !self.handle.is_null() {
                (api.FPDF_CloseDocument)(self.handle);
                self.handle = ptr::null_mut();
            }
            drop(Box::from_raw(self.access));
            drop(Box::from_raw(self.reader));
        }
    }
}

/// PDFium один на процес, а тести виконуються паралельно.
#[cfg(test)]
pub static PDFIUM_TESTS: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// Зашифрований (AES-256) документ: поле форми на 1-й сторінці, 2-га повернута на 90°.
    #[test]
    fn password_form_fields_and_crop() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let api = Pdfium::load(&root.join("libs/pdfium.dll")).unwrap();
        let path = root.join("tests/fixtures/locked_form.pdf");

        assert!(matches!(OpenDocument::open(&api, &path, None), Err(OpenError::Password { wrong: false })));
        assert!(matches!(OpenDocument::open(&api, &path, Some("ні")), Err(OpenError::Password { wrong: true })));
        let mut doc = OpenDocument::open(&api, &path, Some("пароль1")).ok().unwrap();
        let [first, second] = [doc.sizes[0], doc.sizes[1]];
        assert!(first[0] < first[1] && second[0] > second[1], "Rotate має враховуватися: {first:?} {second:?}");

        let request = |page, full, crop| RenderRequest { doc: "d".into(), page, full, crop };
        let whole = doc.render(&api, &request(0, [595, 842], [0, 0, 595, 842])).unwrap();
        // Поле займає x 60..260, y 700..730 пт від низу сторінки.
        let dark = (112..142)
            .flat_map(|y| (65..255).map(move |x| (y * 595 + x) * 4))
            .filter(|i| whole[*i] < 100)
            .count();
        assert!(dark > 50, "значення поля форми не намальовано ({dark} темних пікселів)");

        // Вирізана ділянка збігається з тим самим місцем цілої сторінки.
        let crop = doc.render(&api, &request(0, [595, 842], [50, 100, 220, 60])).unwrap();
        let same = (0..60).all(|y| {
            let at = ((y + 100) * 595 + 50) * 4;
            crop[y * 220 * 4..(y + 1) * 220 * 4] == whole[at..at + 220 * 4]
        });
        assert!(same);
        doc.close(&api);
    }

    #[test]
    fn text_layer_positions_and_broken_fonts() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let api = Pdfium::load(&root.join("libs/pdfium.dll")).unwrap();
        let mut doc = OpenDocument::open(&api, &root.join("tests/fixtures/text_and_scan.pdf"), None).ok().unwrap();
        let mut extract = |source| {
            let out = Extracted { token: 0, ai: false, parts: Vec::new(), skipped: 0 };
            let mut job = Job { doc: "d".into(), source, out };
            while !doc.extract_step(&api, &mut job) {}
            job.out.parts
        };
        // Сторінка 1: кирилиця, збережена як Latin-1, відновлюється без OCR.
        let parts = extract(Source::Range { from: (0, 0), to: (0, usize::MAX) });
        let [Part::Text(text)] = &parts[..] else { panic!("очікувався текст") };
        assert_eq!(crate::text_clean::clean(text), "Директору підприємства\nЗаява № 15");

        // Увесь документ: текст, знімок битої сторінки, порожній текст скану.
        let parts = extract(Source::Range { from: (0, 0), to: (2, usize::MAX) });
        assert!(matches!(&parts[..], [Part::Text(_), Part::Image(_), Part::Text(t)] if t.is_empty()));

        // Рядок з базовою лінією y = 740 пт лежить за ~102 пт від верху, починаючи з x = 60.
        let first = doc.text(&api, 0);
        let r = first.rects(0..5)[0];
        assert!((r[0] - 60.0).abs() < 3.0 && r[1] < 100.0 && r[3] > 100.0 && r[3] < 112.0, "{r:?}");
        // Сторінка 2 альбомна через /Rotate 90; на екрані текст рівний, перший рядок на 100 пт від верху.
        let second = doc.text(&api, 1);
        assert!(second.is_broken(0..usize::MAX));
        let rects = second.rects(0..usize::MAX);
        let [a, b] = rects[..] else { panic!("{rects:?}") };
        assert!((a[0] - 60.0).abs() < 3.0 && a[2] > 300.0 && a[1] < 100.0 && a[3] > 100.0 && a[3] < 112.0, "{a:?}");
        assert!(b[1] > a[1] + 30.0, "{b:?}");
        doc.close(&api);
    }
}
