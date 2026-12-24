//! Рушій PDF: єдиний потік-власник PDFium і всіх відкритих документів.
//!
//! PDFium не дозволяє паралельних викликів у межах процесу, тому замість пулу потоків
//! тут один потік із пріоритетами: спершу команди (відкрити/закрити), потім рендер.
//! Список бажаних рендерів UI щокадру замінює повністю, тож застарілі запити
//! після прокручування чи зуму просто не виконуються.

mod ffi;
pub mod sniffer;

use ffi::Pdfium;
use sniffer::FileKind;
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
}

enum Command {
    Open { id: DocId, path: PathBuf, password: Option<String> },
    Close { id: DocId },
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
}

fn run(dll: &Path, shared: &Shared, on_event: impl Fn(EngineEvent)) {
    let pdfium = Pdfium::load(dll);
    let mut docs: HashMap<DocId, OpenDocument> = HashMap::new();

    loop {
        let task = {
            let mut queue = shared.0.lock().unwrap();
            loop {
                if let Some(c) = queue.commands.pop_front() {
                    break Task::Command(c);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Зашифрований (AES-256) документ: поле форми на 1-й сторінці, 2-га повернута на 90°.
    /// PDFium однопотоковий, тому все в одному тесті.
    #[test]
    fn password_form_fields_and_crop() {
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
}
