//! Рушій PDF: єдиний потік-власник PDFium і всіх відкритих документів.
//!
//! PDFium не дозволяє паралельних викликів у межах процесу, тому замість пулу потоків
//! тут один потік із пріоритетами: спершу команди (відкрити/закрити), потім рендер.
//! Список бажаних рендерів UI щокадру замінює повністю, тож застарілі запити
//! після прокручування чи зуму просто не виконуються. Копіювання великого виділення
//! йде по сторінці за раз, упереміш із рендером.

mod ffi;
pub mod page_model;
mod print;
mod save;
pub mod shrink;
pub mod sniffer;
pub mod stamping;
pub mod text_layer;

use ffi::Pdfium;
pub use print::Drawing;
pub use save::same_path;
use page_model::{Page, Pages};
use shrink::{Shrink, Step};
use sniffer::FileKind;
use stamping::{Badge, StampReply, StampRequest, Stamps};
use crate::{stamps::Stamping, threats::{Findings, Scanner, antivirus}};
use sha2::{Digest, Sha256};
use text_layer::{PageText, PtRect, RawChar};
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CString, c_int, c_ulong, c_void},
    fs::{File, OpenOptions},
    os::windows::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
};

pub type DocId = Arc<str>;

/// Розмір сторінки в пунктах (з урахуванням CropBox і Rotate).
pub type PageSize = [f32; 2];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderRequest {
    pub doc: DocId,
    pub page: Page,
    /// Повний розмір сторінки в пікселях за потрібного масштабу.
    pub full: [u32; 2],
    /// Вирізана ділянка `[x, y, w, h]` усередині `full`.
    pub crop: [u32; 4],
    /// Мініатюра для бічної панелі, а не сторінка для перегляду.
    pub thumb: bool,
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

/// Позиція в тексті документа: місце сторінки в документі та номер символу.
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
    /// Надійний текстовий шар обведеної ділянки в пікселях знімка. Порожньо для сканів.
    pub chars: Vec<(char, PtRect)>,
}

/// Як обробити текст перед копіюванням.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Розкреслену таблицю скопіювати таблицею, решту - текстом.
    Auto,
    Text,
    /// Таблиця, навіть якщо в неї немає ліній.
    Table,
    /// Gemini замість офлайн OCR.
    Ai,
}

pub enum Part {
    Text(String),
    Image(Snapshot),
}

pub struct Extracted {
    pub token: u64,
    pub mode: Mode,
    pub parts: Vec<Part>,
    /// Сторінки з битим шрифтом понад ліміт `MAX_IMAGES`.
    pub skipped: usize,
}

/// Скан, текст якого треба розпізнати.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanPage {
    /// Відбиток вмісту: однаковий, доки не зміниться те, що на сторінці видно. Поворот на нього не впливає.
    pub key: [u8; 32],
    /// Чверті оберту, з якими сторінку показано.
    pub turn: u8,
}

/// Один оберт прямокутника за годинниковою стрілкою разом зі сторінкою висотою `h`.
fn turn_once([x0, y0, x1, y1]: PtRect, h: f32) -> PtRect {
    [h - y1, x0, h - y0, x1]
}

/// Місце `rect` після `turns` чвертей оберту сторінки розміром `size` за годинниковою стрілкою.
pub fn turn_rect(rect: PtRect, [w, h]: PageSize, turns: u8) -> PtRect {
    (0..turns % 4).fold(rect, |r, i| turn_once(r, if i % 2 == 0 { h } else { w }))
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
    Opened { id: DocId, info: DocInfo },
    /// У документі є активний вміст. `file` - сам файл для антивіруса, порожній, якщо завеликий.
    Suspicious { id: DocId, findings: Findings, file: Vec<u8> },
    OpenFailed { id: DocId, error: OpenError },
    /// Документ закрито, дескриптор файлу вже звільнено.
    Closed { id: DocId },
    Rendered(RenderedImage),
    Text { id: DocId, page: Page, text: Arc<PageText> },
    Extracted(Extracted),
    /// Текст сторінки для пошуку; `scan` - сторінку треба ще розпізнати.
    Searchable { id: DocId, page: Page, token: u64, text: Arc<PageText>, scan: Option<ScanPage> },
    /// Уся сторінка зображенням; `None` - намалювати не вдалося. `size` - у пунктах.
    Pictured { id: DocId, page: Page, token: u64, scan: ScanPage, image: Option<Snapshot>, size: PageSize },
    /// Файли додано до документа; їхні сторінки ще ніде не стоять.
    Attached { id: DocId, token: u64, sources: Vec<(u32, Arc<[PageSize]>)>, errors: Vec<String> },
    /// `info` - якщо документ тепер живе у збереженому файлі, `None` - якщо це окрема копія сторінок.
    /// `stamped` - вшитий вхідний номер.
    Saved { id: DocId, path: PathBuf, info: Option<DocInfo>, stamped: Option<String> },
    SaveFailed { id: DocId, error: String },
    Stamp(StampReply),
    /// Хід стиснення; `total` = 0, доки зображення ще шукають.
    Shrinking { token: u64, progress: shrink::Progress },
    Shrunk { token: u64, outcome: shrink::Outcome },
}

#[derive(Clone, Debug)]
pub struct DocInfo {
    pub sizes: Arc<[PageSize]>,
    pub file_size: u64,
    /// Є вбудований цифровий підпис, який зламається після зміни файлу.
    pub signed: bool,
}

/// Файл для відкриття.
#[derive(Clone, Debug)]
pub struct Input {
    pub path: PathBuf,
    /// Результат конвертації: файл видаляється, щойно рушій його відкрив.
    pub temporary: bool,
}

/// Викликається в потоці рушія.
type Exported = Box<dyn FnOnce(Result<(), String>) + Send>;

enum Command {
    Open { id: DocId, input: Input, password: Option<String> },
    Attach { id: DocId, token: u64, files: Vec<Result<Input, String>> },
    Save { id: DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping> },
    Export { id: DocId, pages: Pages, target: PathBuf, badge: Option<Badge>, done: Exported },
    Stamp(StampRequest),
    Close { id: DocId },
    Text { id: DocId, page: Page },
    Shrink { id: DocId, token: u64, request: shrink::Request },
    Draw { drawing: Drawing, reply: Sender<bool> },
    Stop,
    Extract(Job),
}

struct Job {
    doc: DocId,
    pages: Pages,
    source: Source,
    out: Extracted,
}

/// Пошук активного вмісту: порціями, коли рушію більше нічого робити.
struct Check {
    doc: DocId,
    at: u64,
    scanner: Scanner,
}

/// Сторінка для пошуку: спершу її текст, а якщо це скан - зображення для OCR.
struct Lookup {
    doc: DocId,
    page: Page,
    token: u64,
    picture: Option<ScanPage>,
}

#[derive(Default)]
struct Queue {
    commands: VecDeque<Command>,
    /// Пошук чергується з рендером, щоб сторінки гортались і під час розпізнавання.
    lookups: VecDeque<Lookup>,
    wanted: VecDeque<RenderRequest>,
    /// Рендериться просто зараз; UI ще не знає про результат і може попросити його знову.
    rendering: Option<RenderRequest>,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

pub struct Engine {
    shared: Shared,
    thread: JoinHandle<()>,
}

impl Engine {
    /// `on_event` викликається в потоці рушія.
    pub fn start(dll: PathBuf, on_event: impl Fn(EngineEvent) + Send + 'static) -> Self {
        let shared = Shared::default();
        let queue = shared.clone();
        let thread = thread::Builder::new()
            .name("pdf-engine".into())
            .spawn(move || run(&dll, &queue, on_event))
            .expect("не вдалося створити потік рушія PDF");
        Self { shared, thread }
    }

    /// Закриває всі документи й вивантажує PDFium. Без цього другий рушій у процесі запускати не можна.
    pub fn stop(self) {
        self.push(Command::Stop);
        let _ = self.thread.join();
    }

    fn push(&self, command: Command) {
        self.shared.0.lock().unwrap().commands.push_back(command);
        self.shared.1.notify_one();
    }

    pub fn open(&self, id: DocId, input: Input, password: Option<String>) {
        self.push(Command::Open { id, input, password });
    }

    /// Додає файли як джерела сторінок; відповідь - `EngineEvent::Attached` із тим самим `token`.
    pub fn attach(&self, id: DocId, token: u64, files: Vec<Result<Input, String>>) {
        self.push(Command::Attach { id, token, files });
    }

    /// Записує `pages` у `target`. `copy` - окремий файл, документ лишається при своєму.
    pub fn save(&self, id: DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping>) {
        self.push(Command::Save { id, pages, target, copy, stamping });
    }

    /// Записує сторінки в новий файл; документ лишається при своєму і вважається не збереженим.
    pub fn export(
        &self,
        id: DocId,
        pages: Pages,
        target: PathBuf,
        badge: Option<Badge>,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        self.push(Command::Export { id, pages, target, badge, done: Box::new(done) });
    }

    /// Підготовка штампів; відповідь - `EngineEvent::Stamp`.
    pub fn stamp(&self, request: StampRequest) {
        self.push(Command::Stamp(request));
    }

    pub fn close(&self, id: DocId) {
        self.push(Command::Close { id });
    }

    /// Текстовий шар сторінки; відповідь - `EngineEvent::Text`.
    pub fn load_text(&self, id: DocId, page: Page) {
        self.push(Command::Text { id, page });
    }

    /// Сторінка для пошуку: відповідь - `EngineEvent::Searchable`, а з `picture` - `EngineEvent::Pictured`.
    pub fn look_up(&self, doc: DocId, page: Page, token: u64, picture: Option<ScanPage>) {
        self.shared.0.lock().unwrap().lookups.push_back(Lookup { doc, page, token, picture });
        self.shared.1.notify_one();
    }

    /// Відповідь - `EngineEvent::Extracted` із тим самим `token`.
    pub fn extract(&self, doc: DocId, pages: Pages, source: Source, token: u64, mode: Mode) {
        let out = Extracted { token, mode, parts: Vec::new(), skipped: 0 };
        self.push(Command::Extract(Job { doc, pages, source, out }));
    }

    /// Стискає сторінки в новий файл; хід - `EngineEvent::Shrinking`, кінець - `EngineEvent::Shrunk`.
    pub fn shrink(&self, id: DocId, token: u64, request: shrink::Request) {
        self.push(Command::Shrink { id, token, request });
    }

    /// Малює сторінку на принтері й чекає, доки це буде зроблено.
    pub fn draw(&self, drawing: Drawing) -> bool {
        let (reply, done) = channel();
        self.push(Command::Draw { drawing, reply });
        done.recv().unwrap_or(false)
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
    Shrink(Box<Shrink>),
    LookUp(Lookup),
    Check(Check),
}

fn run(dll: &Path, shared: &Shared, on_event: impl Fn(EngineEvent)) {
    let pdfium = Pdfium::load(dll);
    let mut docs: HashMap<DocId, SourceSet> = HashMap::new();
    // Нове копіювання замінює незакінчене старе.
    let mut job: Option<Job> = None;
    let mut job_turn = true;
    let mut shrinks: VecDeque<Box<Shrink>> = VecDeque::new();
    let mut shrink_turn = true;
    let mut lookup_turn = true;
    let mut stamps = Stamps::new(crate::stamps::dir());
    let mut checks: VecDeque<Check> = VecDeque::new();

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
                if (shrink_turn || queue.wanted.is_empty())
                    && let Some(s) = shrinks.pop_front()
                {
                    shrink_turn = false;
                    break Task::Shrink(s);
                }
                shrink_turn = true;
                if (lookup_turn || queue.wanted.is_empty())
                    && let Some(l) = queue.lookups.pop_front()
                {
                    lookup_turn = false;
                    break Task::LookUp(l);
                }
                lookup_turn = true;
                if let Some(r) = queue.wanted.pop_front() {
                    queue.rendering = Some(r.clone());
                    break Task::Render(r);
                }
                if let Some(c) = checks.pop_front() {
                    break Task::Check(c);
                }
                queue = shared.1.wait(queue).unwrap();
            }
        };

        match task {
            Task::Command(Command::Open { id, input, password }) => {
                let result = match &pdfium {
                    Ok(api) => SourceSet::open(api, input, password),
                    Err(e) => Err(OpenError::Failed(format!("Не вдалося завантажити pdfium.dll. {e}"))),
                };
                on_event(match result {
                    Ok(doc) => {
                        let info = doc.info();
                        docs.insert(id.clone(), doc);
                        checks.push_back(Check { doc: id.clone(), at: 0, scanner: Scanner::default() });
                        EngineEvent::Opened { id, info }
                    }
                    Err(error) => EngineEvent::OpenFailed { id, error },
                });
            }
            Task::Command(Command::Attach { id, token, files }) => {
                if let (Some(doc), Ok(api)) = (docs.get_mut(&id), &pdfium) {
                    let (sources, errors) = doc.attach(api, files);
                    on_event(EngineEvent::Attached { id, token, sources, errors });
                }
            }
            Task::Command(Command::Stamp(request)) => {
                if let Ok(api) = &pdfium
                    && let Some(reply) = stamps.answer(api, &mut docs, request)
                {
                    on_event(EngineEvent::Stamp(reply));
                }
            }
            Task::Command(Command::Save { id, pages, target, copy, stamping }) => {
                if let (Some(doc), Ok(api)) = (docs.get_mut(&id), &pdfium) {
                    let stamp = stamping.as_ref().map(|s| (s, &mut stamps));
                    on_event(match doc.save(api, &pages, &target, copy, stamp) {
                        Ok(()) => {
                            let info = (!copy).then(|| doc.info());
                            // Документ тепер живе в іншому файлі: недочитану перевірку починаємо спочатку.
                            if let Some(check) = checks.iter_mut().find(|c| c.doc == id).filter(|_| !copy) {
                                *check = Check { doc: id.clone(), at: 0, scanner: Scanner::default() };
                            }
                            EngineEvent::Saved { id, path: target, info, stamped: stamping.map(|s| s.number) }
                        }
                        Err(error) => EngineEvent::SaveFailed { id, error },
                    });
                }
            }
            Task::Command(Command::Export { id, pages, target, badge, done }) => done(match (docs.get_mut(&id), &pdfium) {
                (Some(doc), Ok(api)) => doc.export(api, &pages, &target, badge.as_ref()),
                _ => Err("Документ закрито.".into()),
            }),
            Task::Command(Command::Close { id }) => {
                if let (Some(doc), Ok(api)) = (docs.remove(&id), &pdfium) {
                    doc.close(api);
                }
                on_event(EngineEvent::Closed { id });
            }
            Task::Command(Command::Text { id, page }) => {
                if let (Some(doc), Ok(api)) = (docs.get_mut(&id).and_then(|d| d.source(page)), &pdfium) {
                    let text = Arc::new(doc.text(api, page));
                    on_event(EngineEvent::Text { id, page, text });
                }
            }
            Task::Command(Command::Draw { drawing, reply }) => {
                let done = match (docs.get_mut(&drawing.doc).and_then(|d| d.source(drawing.page)), &pdfium) {
                    (Some(doc), Ok(api)) => doc.draw(api, &drawing),
                    _ => false,
                };
                let _ = reply.send(done);
            }
            Task::Command(Command::Stop) => {
                if let Ok(api) = &pdfium {
                    docs.into_values().for_each(|d| d.close(api));
                    // SAFETY: усі документи закрито, інших викликів уже не буде.
                    unsafe { (api.FPDF_DestroyLibrary)() };
                }
                return;
            }
            Task::Command(Command::Shrink { id, token, request }) => {
                shrinks.push_back(Box::new(Shrink::new(id, token, request)));
            }
            Task::Shrink(mut current) => {
                let token = current.token;
                let report = |progress| on_event(EngineEvent::Shrinking { token, progress });
                let step = match (docs.get_mut(&current.doc), &pdfium) {
                    (Some(doc), Ok(api)) => current.step(api, doc, &report),
                    _ => Step::Finished(shrink::Outcome::Cancelled),
                };
                on_event(match step {
                    Step::Continue(progress) => {
                        shrinks.push_front(current);
                        EngineEvent::Shrinking { token, progress }
                    }
                    Step::Finished(outcome) => EngineEvent::Shrunk { token, outcome },
                });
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
            Task::LookUp(Lookup { doc: id, page, token, picture }) => {
                // Відповідь потрібна завжди: пошук рахує сторінки, на які чекає.
                let mut doc = docs.get_mut(&id).and_then(|d| d.source(page)).zip(pdfium.as_ref().ok());
                on_event(if let Some(scan) = picture {
                    let size = doc.as_ref().map_or(A4, |(d, _)| page.turned(d.sizes[page.index as usize]));
                    let image = doc.and_then(|(d, api)| d.snapshot(api, page, [0.0, 0.0, size[0], size[1]]));
                    EngineEvent::Pictured { id, page, token, scan, image, size }
                } else {
                    let text = doc.as_mut().map(|(d, api)| d.text(api, page)).unwrap_or_default();
                    let scan = doc.and_then(|(d, api)| d.needs_ocr(api, page, &text).then(|| d.scan_page(api, page, &text)));
                    EngineEvent::Searchable { id, page, token, text: Arc::new(text), scan }
                });
            }
            Task::Check(mut check) => {
                // Документ могли вже закрити.
                let Some((doc, api)) = docs.get(&check.doc).and_then(|d| d.sources.get(&0)).zip(pdfium.as_ref().ok()) else { continue };
                if doc.check_step(&mut check) {
                    checks.push_front(check);
                    continue;
                }
                let findings = doc.findings(api, check.scanner.found);
                if !findings.is_empty() {
                    let mut file = Vec::new();
                    if doc.file_size <= antivirus::MAX_SIZE {
                        file.resize(doc.file_size as usize, 0);
                        if read_exact_at(doc.file(), 0, &mut file).is_err() {
                            file.clear();
                        }
                    }
                    on_event(EngineEvent::Suspicious { id: check.doc, findings, file });
                }
            }
            Task::Render(request) => {
                if let (Some(doc), Ok(api)) = (docs.get_mut(&request.doc).and_then(|d| d.source(request.page)), &pdfium) {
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

/// Документ користувача: власний файл (джерело 0) і додані до нього.
struct SourceSet {
    /// Звідки відкрито; `None` - тимчасовий результат конвертації.
    path: Option<PathBuf>,
    password: Option<String>,
    sources: HashMap<u32, OpenDocument>,
    next: u32,
    signed: bool,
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

/// Доданий файл лишається відкритим до збереження, тож не заважаємо його видалити чи перейменувати.
fn open_attached(path: &Path) -> std::io::Result<File> {
    const READ_AND_DELETE: u32 = 1 | 4;
    OpenOptions::new().read(true).share_mode(READ_AND_DELETE).open(path)
}

fn open_input(input: &Input, own: bool) -> Result<File, OpenError> {
    let file = if own && !input.temporary { open_shared(&input.path) } else { open_attached(&input.path) };
    if input.temporary {
        // Дескриптор лишається дійсним, а файл зникне навіть після аварійного завершення.
        let _ = std::fs::remove_file(&input.path);
    }
    file.map_err(read_failed)
}

fn read_failed(e: std::io::Error) -> OpenError {
    OpenError::Failed(format!("Не вдалося прочитати файл: {e}"))
}

/// # Safety
/// `object` має належати завантаженій сторінці.
unsafe fn hash_object(api: &Pdfium, object: ffi::PageObject, hash: &mut Sha256, depth: usize) {
    const DEPTH: usize = 8;
    // SAFETY: буфер має розмір, який назвав сам PDFium.
    unsafe {
        let kind = (api.FPDFPageObj_GetType)(object);
        let mut bounds = [0.0f32; 4];
        let [left, bottom, right, top] = &mut bounds;
        (api.FPDFPageObj_GetBounds)(object, left, bottom, right, top);
        hash.update(kind.to_le_bytes());
        bounds.iter().for_each(|v| hash.update(((v * 10.0).round() as i32).to_le_bytes()));
        if kind == ffi::OBJECT_IMAGE {
            let size = (api.FPDFImageObj_GetImageDataRaw)(object, ptr::null_mut(), 0);
            let mut data = vec![0u8; size as usize];
            (api.FPDFImageObj_GetImageDataRaw)(object, data.as_mut_ptr().cast(), size);
            hash.update(size.to_le_bytes());
            hash.update(data);
        } else if kind == ffi::OBJECT_FORM && depth < DEPTH {
            for i in 0..(api.FPDFFormObj_CountObjects)(object).max(0) {
                hash_object(api, (api.FPDFFormObj_GetObject)(object, i as c_ulong), hash, depth + 1);
            }
        }
    }
}

impl SourceSet {
    fn open(api: &Pdfium, input: Input, password: Option<String>) -> Result<Self, OpenError> {
        let main = OpenDocument::open(api, open_input(&input, true)?, password.as_deref())?;
        // SAFETY: документ щойно відкрито.
        let signed = unsafe { (api.FPDF_GetSignatureCount)(main.handle) } > 0;
        let path = (!input.temporary).then_some(input.path);
        Ok(Self { path, password, sources: HashMap::from([(0, main)]), next: 1, signed })
    }

    fn info(&self) -> DocInfo {
        let main = self.sources.get(&0);
        DocInfo {
            sizes: main.map_or_else(|| Arc::new([]) as Arc<_>, |d| d.sizes.clone()),
            file_size: main.map_or(0, |d| d.file_size),
            signed: self.signed,
        }
    }

    fn source(&mut self, page: Page) -> Option<&mut OpenDocument> {
        self.sources.get_mut(&page.source).filter(|d| (page.index as usize) < d.sizes.len())
    }

    fn attach(&mut self, api: &Pdfium, files: Vec<Result<Input, String>>) -> (Vec<(u32, Arc<[PageSize]>)>, Vec<String>) {
        let (mut added, mut errors) = (Vec::new(), Vec::new());
        for file in files {
            let opened = file.and_then(|input| {
                let name = input.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                open_input(&input, false).and_then(|f| OpenDocument::open(api, f, None)).map_err(|e| match e {
                    OpenError::Password { .. } => format!("{name}: файл захищено паролем."),
                    OpenError::Unsupported(_) => format!("{name}: файл не схожий на PDF."),
                    OpenError::Failed(e) => format!("{name}: {e}"),
                })
            });
            match opened {
                Ok(doc) => {
                    added.push((self.next, doc.sizes.clone()));
                    self.sources.insert(self.next, doc);
                    self.next += 1;
                }
                Err(e) => errors.push(e),
            }
        }
        (added, errors)
    }

    /// Обробляє одну сторінку завдання. `true` - завдання виконано.
    fn extract_step(&mut self, api: &Pdfium, job: &mut Job) -> bool {
        match &mut job.source {
            Source::Area { page, rect } => {
                if let Some(page) = job.pages.get(*page).copied()
                    && let Some(doc) = self.source(page)
                    && let Some(mut image) = doc.snapshot(api, page, *rect)
                {
                    if matches!(job.out.mode, Mode::Auto | Mode::Table) {
                        image.chars = doc.chars_inside(api, page, *rect, &image);
                    }
                    job.out.parts.push(Part::Image(image));
                }
                true
            }
            Source::Range { from, to } => {
                let at = from.0;
                let last = at >= to.0.min(job.pages.len() - 1);
                let page = job.pages[at.min(job.pages.len() - 1)];
                let range = from.1..if last { to.1 } else { usize::MAX };
                *from = (at + 1, 0);
                let Some(doc) = self.source(page) else { return last };
                let text = doc.text(api, page);
                if !text.is_broken(range.clone()) {
                    job.out.parts.push(Part::Text(text.text(range)));
                } else if job.out.parts.iter().filter(|p| matches!(p, Part::Image(_))).count() < MAX_IMAGES {
                    let rects = text.rects(range);
                    job.out.parts.extend(doc.snapshot_of(api, page, &rects).map(Part::Image));
                } else {
                    job.out.skipped += 1;
                }
                last
            }
        }
    }

    fn close(self, api: &Pdfium) {
        self.sources.into_values().for_each(|d| d.close(api));
    }
}

impl OpenDocument {
    fn open(api: &Pdfium, file: File, password: Option<&str>) -> Result<Self, OpenError> {
        Self::open_with(api, file, password, true)
    }

    fn open_with(api: &Pdfium, mut file: File, password: Option<&str>, forms: bool) -> Result<Self, OpenError> {
        let failed = read_failed;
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

        if forms && unsafe { (api.FPDF_GetFormType)(handle) } != ffi::FORM_TYPE_NONE {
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

    fn file(&self) -> &File {
        // SAFETY: reader живе до `close`.
        unsafe { &(*self.reader).file }
    }

    /// Переглядає наступну порцію файлу. `false` - файл закінчився.
    fn check_step(&self, check: &mut Check) -> bool {
        const PORTION: usize = 2 << 20;
        let mut data = vec![0; PORTION];
        let read = self.file().seek_read(&mut data, check.at).unwrap_or(0);
        check.at += read as u64;
        check.scanner.feed(&data[..read]);
        read > 0
    }

    /// Доповнює знайдене тим, що знає сам PDFium: він читає й зашифровані документи.
    fn findings(&self, api: &Pdfium, mut found: Findings) -> Findings {
        const NAMES: c_int = 50;
        // SAFETY: документ відкрито, розмір буфера - у байтах.
        unsafe {
            found.script |= (api.FPDFDoc_GetJavaScriptActionCount)(self.handle) > 0;
            for i in 0..(api.FPDFDoc_GetAttachmentCount)(self.handle).min(NAMES) {
                let attachment = (api.FPDFDoc_GetAttachment)(self.handle, i);
                if attachment.is_null() {
                    continue;
                }
                let mut name = [0u16; 512];
                let size = (api.FPDFAttachment_GetName)(attachment, name.as_mut_ptr(), size_of_val(&name) as c_ulong) as usize;
                let name = String::from_utf16_lossy(&name[..(size / 2).saturating_sub(1).min(511)]);
                found.attachment = true;
                found.names.push(if name.is_empty() { "без назви".into() } else { name });
            }
        }
        found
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
        let page = self.page(api, request.page.index as usize)?;
        let turn = request.page.turn.into();
        let mut rgba = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: буфер має рівно w*h*4 байтів і живе довше за bitmap.
        unsafe {
            let bitmap = (api.FPDFBitmap_CreateEx)(w, h, ffi::BITMAP_BGRX, rgba.as_mut_ptr().cast(), w * 4);
            if bitmap.is_null() {
                return None;
            }
            (api.FPDFBitmap_FillRect)(bitmap, 0, 0, w, h, 0xFFFF_FFFF);
            let flags = ffi::FLAG_ANNOT | ffi::FLAG_REVERSE_BYTE_ORDER;
            (api.FPDF_RenderPageBitmap)(bitmap, page, -x, -y, full_w, full_h, turn, flags);
            if let Some((form, _)) = self.form {
                (api.FPDF_FFLDraw)(form, bitmap, page, -x, -y, full_w, full_h, turn, flags);
            }
            (api.FPDFBitmap_Destroy)(bitmap);
        }
        // Четвертий байт у форматі BGRx не визначений.
        rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        Some(rgba)
    }

    fn text(&mut self, api: &Pdfium, which: Page) -> PageText {
        let index = which.index as usize;
        let Some(page) = self.page(api, index) else { return PageText::default() };
        // Уявний «екран» зі 100 точок на пункт: PDFium сам врахує CropBox і Rotate.
        const PRECISION: f32 = 100.0;
        let [w, h] = which.turned(self.sizes[index]).map(|v| (v * PRECISION) as c_int);
        let to_view = |x: f32, y: f32| {
            let (mut dx, mut dy) = (0, 0);
            unsafe { (api.FPDF_PageToDevice)(page, 0, 0, w, h, which.turn.into(), x.into(), y.into(), &mut dx, &mut dy) };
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
                    let object = (api.FPDFText_GetTextObject)(text, i);
                    RawChar {
                        hidden: !object.is_null()
                            && (api.FPDFTextObj_GetTextRenderMode)(object) == ffi::TEXT_INVISIBLE,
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

    /// Чи доведеться розпізнавати сторінку, щоб знайти на ній текст.
    fn needs_ocr(&mut self, api: &Pdfium, which: Page, text: &PageText) -> bool {
        /// Стільки тексту на скані вже не буває випадково: колонтитул чи штамп коротші.
        const ENOUGH: usize = 400;
        let (visible, hidden) = text.letters();
        if visible > 0 && text.is_broken(0..usize::MAX) {
            return true;
        }
        // Невидимий текст над сканом залишила інша програма розпізнавання.
        if visible >= ENOUGH || hidden >= 20 {
            return false;
        }
        let index = which.index as usize;
        let [w, h] = self.sizes[index];
        let Some(page) = self.page(api, index) else { return false };
        let (mut pictures, mut objects) = (0.0, 0);
        // SAFETY: сторінка завантажена, а її об'єкти живуть разом із нею.
        unsafe {
            for i in 0..(api.FPDFPage_CountObjects)(page) {
                let object = (api.FPDFPage_GetObject)(page, i);
                objects += 1;
                if matches!((api.FPDFPageObj_GetType)(object), ffi::OBJECT_IMAGE | ffi::OBJECT_FORM) {
                    let [mut left, mut bottom, mut right, mut top] = [0.0; 4];
                    (api.FPDFPageObj_GetBounds)(object, &mut left, &mut bottom, &mut right, &mut top);
                    pictures += ((right - left) * (top - bottom)).max(0.0);
                }
            }
        }
        // Майже без тексту: скан, картинка з текстом або літери, перетворені на контури.
        // Якщо текст є, розпізнаємо лише велике зображення, а не логотип.
        let enough = if visible < 20 { 0.02 } else { 0.25 };
        pictures > w * h * enough || visible < 20 && objects > visible.div_ceil(8) + 2
    }

    /// Відбиток того, що розпізнаватиме OCR: зображення, літери, місця всіх об'єктів.
    fn scan_page(&mut self, api: &Pdfium, which: Page, text: &PageText) -> ScanPage {
        /// Збільшити, якщо розпізнавання стане помітно іншим: старі записи тоді не підійдуть.
        const VERSION: u8 = 1;
        let mut hash = Sha256::new();
        hash.update([VERSION]);
        let [w, h] = self.sizes[which.index as usize];
        for side in [w.min(h), w.max(h)] {
            hash.update(((side * 10.0).round() as i32).to_le_bytes());
        }
        let mut turn = which.turn;
        text.chars().iter().for_each(|c| hash.update(u32::from(*c).to_le_bytes()));
        if let Some(page) = self.page(api, which.index as usize) {
            // SAFETY: сторінка завантажена, а її об'єкти живуть разом із нею.
            unsafe {
                turn = ((api.FPDFPage_GetRotation)(page).rem_euclid(4) as u8 + turn) % 4;
                hash.update((api.FPDFPage_GetAnnotCount)(page).to_le_bytes());
                for i in 0..(api.FPDFPage_CountObjects)(page) {
                    hash_object(api, (api.FPDFPage_GetObject)(page, i), &mut hash, 0);
                }
            }
        }
        ScanPage { key: hash.finalize().into(), turn }
    }

    /// Видимі символи ділянки в пікселях її знімка.
    fn chars_inside(&mut self, api: &Pdfium, page: Page, rect: PtRect, image: &Snapshot) -> Vec<(char, PtRect)> {
        let scale = image.dpi as f32 / 72.0;
        let [x, y] = origin(rect, scale);
        let to_px = |r: PtRect| [r[0] * scale - x, r[1] * scale - y, r[2] * scale - x, r[3] * scale - y];
        self.text(api, page).inside(rect).into_iter().map(|(c, r)| (c, to_px(r))).collect()
    }

    fn snapshot(&mut self, api: &Pdfium, page: Page, rect: PtRect) -> Option<Snapshot> {
        let [w, h] = page.turned(self.sizes[page.index as usize]);
        let side = (rect[2] - rect[0]).max(rect[3] - rect[1]).max(1.0);
        let scale = (OCR_DPI / 72.0).min(OCR_MAX_SIDE / side);
        let full = [w, h].map(|v| (v * scale).round().max(1.0));
        let [x, y] = origin(rect, scale).map(|v| v as u32);
        let hi = |v: f32, max: f32| (v * scale + OCR_PADDING).ceil().min(max) as u32;
        let size = [hi(rect[2], full[0]).checked_sub(x)?, hi(rect[3], full[1]).checked_sub(y)?];
        let request = RenderRequest {
            doc: "".into(),
            page,
            full: full.map(|v| v as u32),
            crop: [x, y, size[0], size[1]],
            thumb: false,
        };
        let rgba = self.render(api, &request)?;
        Some(Snapshot { size, rgba, dpi: (scale * 72.0).round() as u32, chars: Vec::new() })
    }

    /// Знімок лише вказаних рядків: усе інше в межах спільного прямокутника зафарбовано білим.
    fn snapshot_of(&mut self, api: &Pdfium, page: Page, rects: &[PtRect]) -> Option<Snapshot> {
        let all = rects.iter().copied().reduce(|a, b| {
            [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
        })?;
        let mut image = self.snapshot(api, page, all)?;
        let scale = image.dpi as f32 / 72.0;
        let origin = origin(all, scale);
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

/// Лівий верхній кут знімка ділянки в пікселях сторінки.
fn origin(rect: PtRect, scale: f32) -> [f32; 2] {
    [rect[0], rect[1]].map(|v| (v * scale - OCR_PADDING).floor().max(0.0))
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

        let open = |password| OpenDocument::open(&api, File::open(&path).unwrap(), password);
        assert!(matches!(open(None), Err(OpenError::Password { wrong: false })));
        assert!(matches!(open(Some("ні")), Err(OpenError::Password { wrong: true })));
        let mut doc = open(Some("пароль1")).ok().unwrap();
        let [first, second] = [doc.sizes[0], doc.sizes[1]];
        assert!(first[0] < first[1] && second[0] > second[1], "Rotate має враховуватися: {first:?} {second:?}");

        let request = |page, full, crop| RenderRequest { doc: "d".into(), page: Page::main(page), full, crop, thumb: false };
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

        // Повернута сторінка: рядок 1 оригіналу стає правим стовпцем.
        let mut turned = request(0, [842, 595], [0, 0, 842, 595]);
        turned.page.turn = 1;
        let turned = doc.render(&api, &turned).unwrap();
        let ink = (65..255).flat_map(|y| (842 - 142..842 - 112).map(move |x| (y * 842 + x) * 4));
        assert!(ink.filter(|i| turned[*i] < 100).count() > 50, "поворот має бути за годинниковою стрілкою");
        doc.close(&api);
    }

    #[test]
    fn active_content_is_reported() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let path = std::env::temp_dir().join(format!("pdfws-active-{}.pdf", std::process::id()));
        std::fs::write(&path, crate::threats::suspicious()).unwrap();
        let (tx, events) = channel();
        let engine = Engine::start(root.join("libs/pdfium.dll"), move |e| drop(tx.send(e)));
        let next = || events.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        engine.open("clean".into(), Input { path: root.join("tests/fixtures/text_and_scan.pdf"), temporary: false }, None);
        assert!(matches!(next(), EngineEvent::Opened { .. }));
        engine.open("bad".into(), Input { path: path.clone(), temporary: false }, None);
        assert!(matches!(next(), EngineEvent::Opened { .. }));
        // Про звичайний документ подій немає.
        let EngineEvent::Suspicious { id, findings, file } = next() else { panic!("очікувалося попередження") };
        assert_eq!((&*id, &findings.names[..]), ("bad", &["invoice.vbs".to_owned()][..]));
        assert!(findings.script && findings.launch && findings.send && findings.is_dangerous());
        assert_eq!(file, std::fs::read(&path).unwrap());
        engine.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn text_layer_positions_and_broken_fonts() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let api = Pdfium::load(&root.join("libs/pdfium.dll")).unwrap();
        let input = Input { path: root.join("tests/fixtures/text_and_scan.pdf"), temporary: false };
        let mut doc = SourceSet::open(&api, input, None).ok().unwrap();
        let pages = page_model::main_pages(3);
        let mut extract = |source| {
            let out = Extracted { token: 0, mode: Mode::Auto, parts: Vec::new(), skipped: 0 };
            let mut job = Job { doc: "d".into(), pages: pages.clone(), source, out };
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
        let main = doc.sources.get_mut(&0).unwrap();
        let first = main.text(&api, Page::main(0));
        let r = first.rects(0..5)[0];
        assert!((r[0] - 60.0).abs() < 3.0 && r[1] < 100.0 && r[3] > 100.0 && r[3] < 112.0, "{r:?}");
        // Сторінка 2 альбомна через /Rotate 90; на екрані текст рівний, перший рядок на 100 пт від верху.
        let second = main.text(&api, Page::main(1));
        assert!(second.is_broken(0..usize::MAX));
        let rects = second.rects(0..usize::MAX);
        let [a, b] = rects[..] else { panic!("{rects:?}") };
        assert!((a[0] - 60.0).abs() < 3.0 && a[2] > 300.0 && a[1] < 100.0 && a[3] > 100.0 && a[3] < 112.0, "{a:?}");
        assert!(b[1] > a[1] + 30.0, "{b:?}");
        doc.close(&api);
    }
}
