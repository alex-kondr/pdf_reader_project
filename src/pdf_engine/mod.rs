//! Рушій PDF: окремий ізольований процес (`sandbox`), у якому єдиний потік володіє PDFium і всіма
//! відкритими документами. Застосунок керує ним через `Engine` (`host`), файли теж відкриває застосунок (`files`).
//!
//! PDFium не дозволяє паралельних викликів у межах процесу, тому замість пулу потоків
//! тут один потік із пріоритетами: спершу команди (відкрити/закрити), потім рендер.
//! Список бажаних рендерів UI щокадру замінює повністю, тож застарілі запити
//! після прокручування чи зуму просто не виконуються. Копіювання великого виділення
//! йде по сторінці за раз, упереміш із рендером.

mod ffi;
mod files;
mod host;
pub mod page_model;
mod print;
pub mod sandbox;
mod save;
pub mod shrink;
pub mod sniffer;
pub mod stamping;
pub mod text_layer;
mod wire;

use ffi::Pdfium;
#[cfg(test)]
use files::open_attached;
use files::{Broker, open_shared};
pub use host::{Engine, Isolation};
pub use print::Drawing;
pub use save::same_path;
use page_model::{Page, Pages};
use serde::{Deserialize, Serialize};
use shrink::{Shrink, Step};
use sniffer::FileKind;
use stamping::{StampReply, Stamps};
use crate::lang;
use crate::links::Link;
use crate::threats::{self, Findings, Scanner, antivirus};
use sha2::{Digest, Sha256};
use text_layer::{PageText, PtRect, RawChar};
use wire::{Doing, Order, Report};
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CString, c_int, c_ulong, c_void},
    fs::File,
    io::{Read, Write},
    os::windows::{fs::FileExt, io::{FromRawHandle, RawHandle}},
    path::PathBuf,
    ptr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::channel,
    },
    thread,
};

pub type DocId = Arc<str>;

/// Розмір сторінки в пунктах (з урахуванням CropBox і Rotate).
pub type PageSize = [f32; 2];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
pub struct RenderedImage {
    pub request: RenderRequest,
    /// RGBA, непрозоре. Порожнє, якщо сторінку не вдалося відрендерити.
    #[serde(with = "serde_bytes")]
    pub rgba: Vec<u8>,
}

/// Позиція в тексті документа: місце сторінки в документі та номер символу.
pub type TextPos = (usize, usize);

/// Звідки взяти текст.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Source {
    /// Текстовий шар; ділянки з битими шрифтами повертаються зображеннями.
    Range { from: TextPos, to: TextPos },
    /// Прямокутник сторінки, завжди зображення.
    Area { page: usize, rect: PtRect },
}

/// Фрагмент сторінки для OCR, непрозорий RGBA.
#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub size: [u32; 2],
    #[serde(with = "serde_bytes")]
    pub rgba: Vec<u8>,
    pub dpi: u32,
    /// Надійний текстовий шар обведеної ділянки в пікселях знімка. Порожньо для сканів.
    pub chars: Vec<(char, PtRect)>,
}

/// Як обробити текст перед копіюванням.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// Розкреслену таблицю скопіювати таблицею, решту - текстом.
    Auto,
    Text,
    /// Таблиця, навіть якщо в неї немає ліній.
    Table,
}

#[derive(Serialize, Deserialize)]
pub enum Part {
    Text(String),
    Image(Snapshot),
}

#[derive(Serialize, Deserialize)]
pub struct Extracted {
    pub token: u64,
    pub mode: Mode,
    pub parts: Vec<Part>,
    /// Сторінки з битим шрифтом понад ліміт `MAX_IMAGES`.
    pub skipped: usize,
}

/// Скан, текст якого треба розпізнати.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OpenError {
    /// Потрібен пароль; `wrong` - попередній не підійшов.
    Password { wrong: bool },
    /// Файл розпізнано, але його обробка належить до наступних етапів.
    Unsupported(FileKind),
    Failed(String),
}

#[derive(Serialize, Deserialize)]
pub enum EngineEvent {
    Opened { id: DocId, info: DocInfo },
    /// У документі є активний вміст. `file` - сам файл для антивіруса, порожній, якщо завеликий.
    Suspicious { id: DocId, findings: Findings, #[serde(with = "serde_bytes")] file: Vec<u8> },
    OpenFailed { id: DocId, error: OpenError },
    /// Документ закрито, дескриптор файлу вже звільнено.
    Closed { id: DocId },
    Rendered(RenderedImage),
    Extracted(Extracted),
    /// Текст сторінки; `scan` - сторінку треба ще розпізнати. `links` - лише для сторінки, яку показано.
    Searchable { id: DocId, page: Page, token: u64, text: Arc<PageText>, scan: Option<ScanPage>, links: Vec<Link> },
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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

/// Завдання разом із номером, під яким його знає застосунок.
type Numbered<T> = (u64, T);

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
    thorough: bool,
}

#[derive(Default)]
struct Queue {
    orders: VecDeque<Numbered<Order>>,
    /// Пошук чергується з рендером, щоб сторінки гортались і під час розпізнавання.
    lookups: VecDeque<Numbered<Lookup>>,
    wanted: VecDeque<RenderRequest>,
    /// Рендериться просто зараз або вже надіслане: застосунок ще не знає про результат і може попросити його знову.
    /// Число - котре це зображення від запуску застосунку.
    sent: VecDeque<Numbered<RenderRequest>>,
    rendered: u64,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

enum Task {
    Order(u64, Order),
    Render(RenderRequest),
    Extract(Numbered<Job>),
    Shrink(Numbered<Box<Shrink>>),
    LookUp(Numbered<Lookup>),
    Check(Check),
}

/// Тіло процесу рушія. Канали йому лишив застосунок.
pub fn work() {
    let pipes = std::env::var(sandbox::PIPES).unwrap_or_default();
    let Some((input, output)) = pipes.split_once(',').and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))) else {
        return;
    };
    // SAFETY: дескриптори успадковано саме для цього, і більше їх ніхто не бере.
    let [input, output] = [input, output].map(|h| unsafe { File::from_raw_handle(h as RawHandle) });
    // Глибоко вкладені документи потребують більшого стека, ніж має головний потік.
    const STACK: usize = 8 << 20;
    let engine = thread::Builder::new().stack_size(STACK).spawn(move || serve(input, output));
    if engine.is_ok_and(|t| t.join().is_err()) {
        std::process::exit(101);
    }
}

/// Виконує завдання з `input`, доки застосунок не закриє канал.
fn serve(mut input: impl Read + Send + 'static, output: impl Write + Send + 'static) {
    let Ok((_, Order::Start { dll, stamps, owner, rendered, language })) = wire::read::<Numbered<Order>>(&mut input) else { return };
    let _ = files::OWNER.set(owner);
    lang::set(language);
    let out: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(output)));
    let shared = Shared::default();
    shared.0.lock().unwrap().rendered = rendered;
    let (answer, answers) = channel();
    files::connect(Broker { out: out.clone(), answers });

    let queue = shared.clone();
    thread::spawn(move || {
        let mut cancels: HashMap<u64, Arc<AtomicBool>> = HashMap::new();
        loop {
            let (seq, order) = wire::read::<Numbered<Order>>(&mut input).unwrap_or((0, Order::Stop));
            let stop = matches!(order, Order::Stop);
            {
                let mut queue = queue.0.lock().unwrap();
                match order {
                    Order::Answer(a) => {
                        let _ = answer.send(a);
                        continue;
                    }
                    Order::Speak(language) => {
                        lang::set(language);
                        continue;
                    }
                    Order::Cancel { token } => {
                        cancels.remove(&token).into_iter().for_each(|c| c.store(true, Ordering::Relaxed));
                        continue;
                    }
                    Order::Wanted { seen, wanted } => {
                        queue.sent.retain(|(n, _)| *n > seen);
                        queue.wanted = wanted.into_iter().filter(|r| !queue.sent.iter().any(|(_, s)| s == r)).collect();
                    }
                    Order::LookUp { id: doc, page, token, picture, thorough } => {
                        queue.lookups.push_back((seq, Lookup { doc, page, token, picture, thorough }));
                    }
                    Order::Shrink { id, token, mut request } => {
                        request.cancel = Arc::default();
                        cancels.retain(|_, c| Arc::strong_count(c) > 1);
                        cancels.insert(token, request.cancel.clone());
                        queue.orders.push_back((seq, Order::Shrink { id, token, request }));
                    }
                    order => queue.orders.push_back((seq, order)),
                }
            }
            queue.1.notify_one();
            if stop {
                return;
            }
        }
    });
    run(Pdfium::load(&dll), Stamps::new(stamps), &shared, &out);
}

type Out = Arc<Mutex<Box<dyn Write + Send>>>;

fn send(out: &Out, report: &Report) {
    // Завелика відповідь - така сама відмова, як і збій: застосунок запустить рушій знову.
    let frame = wire::frame(report).unwrap_or_else(|e| panic!("{e}"));
    // Якщо застосунку вже немає, канал завдань теж закриється.
    let _ = out.lock().unwrap().write_all(&frame);
}

fn clean(mut from: File, mut to: File) -> Result<(), String> {
    let mut pdf = Vec::new();
    from.read_to_end(&mut pdf).map_err(|e| trf!("Не вдалося прочитати тимчасовий файл: {e}", "Could not read the temporary file: {e}"))?;
    let copy = std::panic::catch_unwind(|| threats::clean(&pdf))
        .unwrap_or_else(|_| Err(tr!("Не вдалося створити безпечну копію: файл пошкоджено.", "Could not create a safe copy: the file is damaged.").into()))?;
    to.write_all(&copy).and_then(|()| to.sync_all()).map_err(|e| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"))
}

fn run(pdfium: Result<Pdfium, String>, mut stamps: Stamps, shared: &Shared, out: &Out) {
    let report = |r: Report| send(out, &r);
    let on_event = |e: EngineEvent| send(out, &Report::Event(e));
    let mut docs: HashMap<DocId, SourceSet> = HashMap::new();
    // Нове копіювання замінює незакінчене старе.
    let mut job: Option<Numbered<Job>> = None;
    let mut job_turn = true;
    let mut shrinks: VecDeque<Numbered<Box<Shrink>>> = VecDeque::new();
    let mut shrink_turn = true;
    let mut lookup_turn = true;
    let mut checks: VecDeque<Check> = VecDeque::new();
    report(Report::Ready(pdfium.as_ref().map(|_| ()).map_err(Clone::clone)));

    loop {
        let task = {
            let mut queue = shared.0.lock().unwrap();
            loop {
                if let Some((seq, order)) = queue.orders.pop_front() {
                    break Task::Order(seq, order);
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
                    queue.rendered += 1;
                    let number = queue.rendered;
                    queue.sent.push_back((number, r.clone()));
                    break Task::Render(r);
                }
                if let Some(c) = checks.pop_front() {
                    break Task::Check(c);
                }
                queue = shared.1.wait(queue).unwrap();
            }
        };

        report(Report::Doing(match &task {
            Task::Order(seq, _) | Task::Extract((seq, _)) | Task::Shrink((seq, _)) | Task::LookUp((seq, _)) => Doing::Order(*seq),
            Task::Render(request) => Doing::Render(request.clone()),
            Task::Check(check) => Doing::Check(check.doc.clone()),
        }));
        match task {
            Task::Order(seq, order) => {
                match order {
                    Order::Open { id, path, password, main, extra, check } => {
                        let result = match &pdfium {
                            Ok(api) => main.map_err(OpenError::Failed).and_then(|file| {
                                let mut doc = SourceSet::new(api, file.take(), path, password)?;
                                doc.attach(api, extra);
                                Ok(doc)
                            }),
                            Err(e) => Err(OpenError::Failed(trf!("Не вдалося завантажити pdfium.dll. {e}", "Could not load pdfium.dll. {e}"))),
                        };
                        on_event(match result {
                            Ok(doc) => {
                                let info = doc.info();
                                docs.insert(id.clone(), doc);
                                if check {
                                    checks.push_back(Check { doc: id.clone(), at: 0, scanner: Scanner::default() });
                                }
                                EngineEvent::Opened { id, info }
                            }
                            Err(error) => EngineEvent::OpenFailed { id, error },
                        });
                    }
                    Order::Attach { id, token, files } => {
                        if let (Some(doc), Ok(api)) = (docs.get_mut(&id), &pdfium) {
                            let (sources, errors) = doc.attach(api, files);
                            on_event(EngineEvent::Attached { id, token, sources, errors });
                        }
                    }
                    Order::Stamp(request) => {
                        if let Ok(api) = &pdfium
                            && let Some(reply) = stamps.answer(api, &mut docs, request)
                        {
                            on_event(EngineEvent::Stamp(reply));
                        }
                    }
                    Order::Save { id, pages, target, copy, stamping } => {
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
                    Order::Export { id, pages, target, badge } => {
                        let result = match (docs.get_mut(&id), &pdfium) {
                            (Some(doc), Ok(api)) => doc.export(api, &pages, &target, badge.as_ref()),
                            _ => Err(tr!("Документ закрито.", "The document is closed.").into()),
                        };
                        report(Report::Exported(seq, result));
                    }
                    Order::Clean { from, to } => {
                        // Розбір великого файлу не має зупиняти перегляд.
                        let (from, to, out) = (from.take(), to.take(), out.clone());
                        thread::spawn(move || send(&out, &Report::Cleaned(seq, clean(from, to))));
                        continue;
                    }
                    Order::Close { id } => {
                        if let (Some(doc), Ok(api)) = (docs.remove(&id), &pdfium) {
                            doc.close(api);
                        }
                        on_event(EngineEvent::Closed { id });
                    }
                    Order::Draw(mut drawing) => {
                        let print = docs.get_mut(&drawing.doc).zip(pdfium.as_ref().ok()).and_then(|(set, api)| {
                            let (doc, page) = set.drawn(api, drawing.page)?;
                            drawing.page = page;
                            doc.draw(api, &drawing)
                        });
                        report(Report::Drawn(seq, print));
                    }
                    Order::Shrink { id, token, request } => {
                        shrinks.push_back((seq, Box::new(Shrink::new(id, token, request))));
                        continue;
                    }
                    Order::Extract { id: doc, pages, source, token, mode } => {
                        let out = Extracted { token, mode, parts: Vec::new(), skipped: 0 };
                        if let Some((old, _)) = job.replace((seq, Job { doc, pages, source, out })) {
                            report(Report::Done(old));
                        }
                        job_turn = true;
                        continue;
                    }
                    Order::Refuse(text) => report(Report::Refused(seq, text)),
                    Order::Stop => {
                        if let Ok(api) = &pdfium {
                            docs.into_values().for_each(|d| d.close(api));
                            // SAFETY: усі документи закрито, інших викликів уже не буде.
                            unsafe { (api.FPDF_DestroyLibrary)() };
                        }
                        return;
                    }
                    // Ці розбирає потік, що читає завдання.
                    Order::Start { .. } | Order::Wanted { .. } | Order::Cancel { .. } | Order::Speak(_) | Order::Answer(_) | Order::LookUp { .. } => {}
                }
                report(Report::Done(seq));
            }
            Task::Shrink((seq, mut current)) => {
                let token = current.token;
                let progressed = |progress| on_event(EngineEvent::Shrinking { token, progress });
                let step = match (docs.get_mut(&current.doc), &pdfium) {
                    (Some(doc), Ok(api)) => current.step(api, doc, &progressed),
                    _ => Step::Finished(shrink::Outcome::Cancelled),
                };
                match step {
                    Step::Continue(progress) => {
                        shrinks.push_front((seq, current));
                        progressed(progress);
                    }
                    Step::Finished(outcome) => {
                        on_event(EngineEvent::Shrunk { token, outcome });
                        report(Report::Done(seq));
                    }
                }
            }
            Task::Extract((seq, mut current)) => {
                let finished = match (docs.get_mut(&current.doc), &pdfium) {
                    (Some(doc), Ok(api)) => doc.extract_step(api, &mut current),
                    _ => true,
                };
                if finished {
                    on_event(EngineEvent::Extracted(current.out));
                    report(Report::Done(seq));
                } else {
                    job = Some((seq, current));
                }
            }
            Task::LookUp((seq, Lookup { doc: id, page, token, picture, thorough })) => {
                // Відповідь потрібна завжди: пошук рахує сторінки, на які чекає.
                let mut doc = docs.get_mut(&id).and_then(|d| d.source(page)).zip(pdfium.as_ref().ok());
                on_event(if let Some(scan) = picture {
                    let size = doc.as_ref().map_or(A4, |(d, _)| page.turned(d.sizes[page.index as usize]));
                    let image = doc.and_then(|(d, api)| d.snapshot(api, page, [0.0, 0.0, size[0], size[1]]));
                    EngineEvent::Pictured { id, page, token, scan, image, size }
                } else {
                    let text = doc.as_mut().map(|(d, api)| d.text(api, page)).unwrap_or_default();
                    let links = doc.as_mut().filter(|_| thorough).map(|(d, api)| d.links(api, page)).unwrap_or_default();
                    let scan = doc.and_then(|(d, api)| d.needs_ocr(api, page, &text, thorough).then(|| d.scan_page(api, page, &text)));
                    EngineEvent::Searchable { id, page, token, text: Arc::new(text), scan, links }
                });
                report(Report::Done(seq));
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
                    on_event(EngineEvent::Suspicious { id: check.doc.clone(), findings, file });
                }
                report(Report::Checked(check.doc));
            }
            Task::Render(request) => {
                // Відповідь потрібна завжди: за нею рахується, які зображення застосунок уже має.
                let rgba = docs.get_mut(&request.doc).zip(pdfium.as_ref().ok()).and_then(|(set, api)| {
                    let (doc, page) = set.drawn(api, request.page)?;
                    doc.render(api, &RenderRequest { page, ..request.clone() })
                });
                let rgba = rgba.unwrap_or_default();
                on_event(EngineEvent::Rendered(RenderedImage { request, rgba }));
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
    signed: bool,
    /// Сторінки з пересунутими штампами, складені для показу й друку. Новіші в кінці.
    moved: Vec<(Page, OpenDocument)>,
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
    /// Документ, прочитаний із пам'яті: тоді обидва вказівники порожні.
    memory: Vec<u8>,
}

const LOADED_PAGES: usize = 6;
const A4: PageSize = [595.2, 841.92];

fn read_failed(e: std::io::Error) -> OpenError {
    OpenError::Failed(trf!("Не вдалося прочитати файл: {e}", "Could not read the file: {e}"))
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
    fn new(api: &Pdfium, file: File, path: Option<PathBuf>, password: Option<String>) -> Result<Self, OpenError> {
        let main = OpenDocument::open(api, file, password.as_deref())?;
        // SAFETY: документ щойно відкрито.
        let signed = unsafe { (api.FPDF_GetSignatureCount)(main.handle) } > 0;
        Ok(Self { path, password, sources: HashMap::from([(0, main)]), signed, moved: Vec::new() })
    }

    /// Відкриває файл, у якому документ і житиме.
    fn open(api: &Pdfium, path: PathBuf, password: Option<String>) -> Result<Self, OpenError> {
        Self::new(api, open_shared(&path).map_err(read_failed)?, Some(path), password)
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

    /// Документ і сторінка в ньому, які треба малювати: пересунуті штампи стоять уже на нових місцях.
    fn drawn(&mut self, api: &Pdfium, page: Page) -> Option<(&mut OpenDocument, Page)> {
        const KEPT: usize = 4;
        let key = Page { turn: 0, ..page };
        if page.is_shifted() && !self.moved.iter().any(|m| m.0 == key) {
            let new = self.source(page)?.export_page(api, page.index).and_then(|pdf| {
                let mut out = Vec::new();
                crate::stamps::ap_embedder::shift(pdf, None, &[(0, page.shifts)], &mut out).ok()?;
                OpenDocument::from_memory(api, out)
            });
            if let Some(new) = new {
                if self.moved.len() == KEPT {
                    self.moved.remove(0).1.close(api);
                }
                self.moved.push((key, new));
            }
        }
        match self.moved.iter().position(|m| page.is_shifted() && m.0 == key) {
            Some(at) => Some((&mut self.moved[at].1, Page { turn: page.turn, ..Page::new(page.source, 0) })),
            None => self.source(page).map(|d| (d, page)),
        }
    }

    fn attach(&mut self, api: &Pdfium, files: Vec<wire::Extra>) -> (Vec<(u32, Arc<[PageSize]>)>, Vec<String>) {
        let (mut added, mut errors) = (Vec::new(), Vec::new());
        for (number, name, file) in files {
            let opened = file.and_then(|file| {
                OpenDocument::open(api, file.take(), None).map_err(|e| match e {
                    OpenError::Password { .. } => tr!("файл захищено паролем.", "the file is password protected.").into(),
                    OpenError::Unsupported(_) => tr!("файл не схожий на PDF.", "the file does not look like a PDF.").into(),
                    OpenError::Failed(e) => e,
                })
            });
            match opened {
                Ok(doc) => {
                    added.push((number, doc.sizes.clone()));
                    self.sources.insert(number, doc);
                }
                Err(e) if name.is_empty() => errors.push(e),
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        (added, errors)
    }

    #[cfg(test)]
    fn attach_file(&mut self, api: &Pdfium, number: u32, path: &std::path::Path) -> Option<(u32, Arc<[PageSize]>)> {
        let doc = OpenDocument::open(api, open_attached(path).ok()?, None).ok()?;
        let sizes = doc.sizes.clone();
        self.sources.insert(number, doc);
        Some((number, sizes))
    }

    /// Обробляє одну сторінку завдання. `true` - завдання виконано.
    fn extract_step(&mut self, api: &Pdfium, job: &mut Job) -> bool {
        match &mut job.source {
            Source::Area { page, rect } => {
                if let Some(page) = job.pages.get(*page).copied()
                    && let Some((doc, page)) = self.drawn(api, page)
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
        self.sources.into_values().chain(self.moved.into_iter().map(|m| m.1)).for_each(|d| d.close(api));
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
            .map_err(|_| OpenError::Failed(tr!("Файли понад 4 ГБ не підтримуються.", "Files over 4 GB are not supported.").into()))?;
        let c_password = CString::new(password.unwrap_or_default())
            .map_err(|_| OpenError::Password { wrong: true })?;

        let reader = Box::into_raw(Box::new(BlockReader { file, block: Vec::new(), block_start: 0 }));
        let access = Box::into_raw(Box::new(ffi::FileAccess { len, get_block, param: reader.cast() }));
        // SAFETY: access і reader живуть до `close`.
        let handle = unsafe { (api.FPDF_LoadCustomDocument)(access, c_password.as_ptr()) };
        let mut doc = Self { handle, sizes: Arc::new([]), file_size, pages: Vec::new(), form: None, access, reader, memory: Vec::new() };
        if handle.is_null() {
            let code = unsafe { (api.FPDF_GetLastError)() };
            doc.close(api);
            return Err(match code {
                ffi::ERR_PASSWORD => OpenError::Password { wrong: password.is_some() },
                ffi::ERR_SECURITY => OpenError::Failed(tr!("Непідтримуваний тип шифрування PDF.", "Unsupported type of PDF encryption.").into()),
                _ => OpenError::Failed(tr!("Файл пошкоджено або це не PDF.", "The file is damaged or is not a PDF.").into()),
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
            return Err(OpenError::Failed(tr!("У документі немає жодної сторінки.", "There are no pages in the document.").into()));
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

    /// Документ з однієї сторінки, який програма склала сама.
    fn from_memory(api: &Pdfium, memory: Vec<u8>) -> Option<Self> {
        // SAFETY: вміст вектора не рухається й живе до `close`.
        let handle = unsafe { (api.FPDF_LoadMemDocument64)(memory.as_ptr().cast(), memory.len(), ptr::null()) };
        if handle.is_null() {
            return None;
        }
        let mut size = ffi::SizeF::default();
        unsafe { (api.FPDF_GetPageSizeByIndexF)(handle, 0, &mut size) };
        let size = if size.width >= 1.0 && size.height >= 1.0 { [size.width, size.height] } else { A4 };
        let (access, reader) = (ptr::null_mut(), ptr::null_mut());
        Some(Self { handle, sizes: Arc::new([size]), file_size: 0, pages: Vec::new(), form: None, access, reader, memory })
    }

    /// Лише для документів із файлу.
    fn file(&self) -> &File {
        debug_assert!(self.memory.is_empty());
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
                found.names.push(if name.is_empty() { tr!("без назви", "unnamed").into() } else { name });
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
        let to_view = to_view(api, page, which, self.sizes[index]);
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
                    let object = (api.FPDFText_GetTextObject)(text, i);
                    let mut m = ffi::Matrix::default();
                    let scale = if (api.FPDFText_GetMatrix)(text, i, &mut m) == 0 { 1.0 } else { m.c.hypot(m.d) };
                    RawChar {
                        size: (api.FPDFText_GetFontSize)(text, i) as f32 * scale,
                        hidden: !object.is_null()
                            && (api.FPDFTextObj_GetTextRenderMode)(object) == ffi::TEXT_INVISIBLE,
                        unicode: (api.FPDFText_GetUnicode)(text, i),
                        map_error: (api.FPDFText_HasUnicodeMapError)(text, i) == 1,
                        rect: to_view(&r),
                    }
                })
                .collect();
            (api.FPDFText_ClosePage)(text);
            PageText::new(chars)
        }
    }

    /// Посилання на адреси. Перевіряє їх уже застосунок: цьому процесу віри немає.
    fn links(&mut self, api: &Pdfium, which: Page) -> Vec<Link> {
        const MOST: usize = 5000;
        const LONGEST: usize = 4096;
        let index = which.index as usize;
        let Some(page) = self.page(api, index) else { return Vec::new() };
        let to_view = to_view(api, page, which, self.sizes[index]);
        let (mut at, mut link, mut out) = (0, ptr::null_mut(), Vec::new());
        // SAFETY: сторінка завантажена, а її посилання живуть разом із нею; розмір буфера - у байтах.
        unsafe {
            while out.len() < MOST && (api.FPDFLink_Enumerate)(page, &mut at, &mut link) != 0 {
                let mut r = ffi::RectF::default();
                let action = (api.FPDFLink_GetAction)(link);
                if action.is_null() || (api.FPDFAction_GetType)(action) != ffi::ACTION_URI || (api.FPDFLink_GetAnnotRect)(link, &mut r) == 0 {
                    continue;
                }
                let mut address = vec![0u8; LONGEST];
                let size = (api.FPDFAction_GetURIPath)(self.handle, action, address.as_mut_ptr().cast(), LONGEST as c_ulong) as usize;
                if (2..=LONGEST).contains(&size) {
                    address.truncate(size - 1);
                    out.push(Link { rect: to_view(&r), address: String::from_utf8_lossy(&address).into_owned() });
                }
            }
        }
        out
    }

    /// Чи доведеться розпізнавати сторінку, щоб знайти на ній текст. `thorough` - шукати й картинки серед тексту.
    fn needs_ocr(&mut self, api: &Pdfium, which: Page, text: &PageText, thorough: bool) -> bool {
        /// Стільки тексту на скані вже не буває випадково: колонтитул чи штамп коротші.
        const ENOUGH: usize = 400;
        let (visible, hidden) = text.letters();
        if visible > 0 && text.is_broken(0..usize::MAX) {
            return true;
        }
        // Невидимий текст над сканом залишила інша програма розпізнавання.
        if visible >= ENOUGH && !thorough || hidden >= 20 {
            return false;
        }
        let index = which.index as usize;
        let [w, h] = self.sizes[index];
        let Some(page) = self.page(api, index) else { return false };
        // Серед великого тексту вкладений вміст - це зазвичай оформлення, а не картинка з текстом.
        let forms = visible < ENOUGH;
        let (mut pictures, mut objects) = (0.0, 0);
        // SAFETY: сторінка завантажена, а її об'єкти живуть разом із нею.
        unsafe {
            for i in 0..(api.FPDFPage_CountObjects)(page) {
                let object = (api.FPDFPage_GetObject)(page, i);
                objects += 1;
                let kind = (api.FPDFPageObj_GetType)(object);
                if kind == ffi::OBJECT_IMAGE || forms && kind == ffi::OBJECT_FORM {
                    let [mut left, mut bottom, mut right, mut top] = [0.0; 4];
                    (api.FPDFPageObj_GetBounds)(object, &mut left, &mut bottom, &mut right, &mut top);
                    pictures += ((right - left) * (top - bottom)).max(0.0);
                }
            }
        }
        // Майже без тексту: скан, картинка з текстом або літери, перетворені на контури.
        // Якщо текст є, розпізнаємо лише велике зображення, а не логотип.
        let enough = if visible < 20 { 0.02 } else if thorough { 0.05 } else { 0.25 };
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
            if !self.access.is_null() {
                drop(Box::from_raw(self.access));
                drop(Box::from_raw(self.reader));
            }
        }
    }
}

/// Переводить прямокутник PDF у пункти показаної сторінки. `size` - її розмір у файлі.
fn to_view(api: &Pdfium, page: ffi::Page, which: Page, size: PageSize) -> impl Fn(&ffi::RectF) -> PtRect {
    // Уявний «екран» зі 100 точок на пункт: PDFium сам врахує CropBox і Rotate.
    const PRECISION: f32 = 100.0;
    let [w, h] = which.turned(size).map(|v| (v * PRECISION) as c_int);
    let point = move |x: f32, y: f32| {
        let (mut dx, mut dy) = (0, 0);
        unsafe { (api.FPDF_PageToDevice)(page, 0, 0, w, h, which.turn.into(), x.into(), y.into(), &mut dx, &mut dy) };
        [dx as f32 / PRECISION, dy as f32 / PRECISION]
    };
    move |r| {
        let (a, b) = (point(r.left, r.top), point(r.right, r.bottom));
        [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]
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
    use std::path::Path;

    /// Не перевірка: так `sandbox` запускає процес рушія, коли застосунок - це самі тести.
    #[test]
    fn worker() {
        work();
    }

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

    /// Про пошкоджений файл пише ізольований процес, тож мова має дійти й до нього.
    #[test]
    fn errors_come_in_the_chosen_language() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let broken = std::env::temp_dir().join(format!("pdfws-broken-{}.pdf", std::process::id()));
        std::fs::write(&broken, "%PDF-1.4 ...").unwrap();
        let (tx, events) = channel();
        let engine = Engine::start(Path::new(env!("CARGO_MANIFEST_DIR")).join("libs/pdfium.dll"), move |e| drop(tx.send(e)));
        let error = |id: &str| {
            engine.open(id.into(), Input { path: broken.clone(), temporary: false }, None);
            loop {
                if let EngineEvent::OpenFailed { error: OpenError::Failed(e), .. } = events.recv_timeout(std::time::Duration::from_secs(30)).unwrap() {
                    return e;
                }
            }
        };
        assert_eq!(error("uk"), "Файл пошкоджено або це не PDF.");
        engine.speak(lang::Language::English);
        assert_eq!(error("en"), "The file is damaged or is not a PDF.");
        engine.stop();
        let _ = std::fs::remove_file(broken);
    }

    /// Посилання стоять на своїх місцях і на поверненій сторінці, а інших дій серед них немає.
    #[test]
    fn links_are_found() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let api = Pdfium::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("libs/pdfium.dll")).unwrap();
        let pdf = "%PDF-1.4
1 0 obj <</Type/Catalog/Pages 2 0 R>> endobj
2 0 obj <</Type/Pages/Kids[3 0 R]/Count 1>> endobj
3 0 obj <</Type/Page/Parent 2 0 R/MediaBox[0 0 400 600]/Annots[4 0 R 5 0 R 6 0 R]>> endobj
4 0 obj <</Type/Annot/Subtype/Link/Rect[100 500 200 520]/A<</S/URI/URI(https://site.ua/a)>>>> endobj
5 0 obj <</Type/Annot/Subtype/Link/Rect[0 0 50 50]/Dest[3 0 R/Fit]>> endobj
6 0 obj <</Type/Annot/Subtype/Link/Rect[0 0 50 50]/A<</S/Launch/F(a.exe)>>>> endobj
trailer <</Root 1 0 R>>
%%EOF";
        let mut doc = OpenDocument::from_memory(&api, pdf.into()).unwrap();
        for (turn, rect) in [(0, [100.0, 80.0, 200.0, 100.0]), (1, [500.0, 100.0, 520.0, 200.0])] {
            let links = doc.links(&api, Page { turn, ..Page::main(0) });
            let [Link { rect: r, address }] = &links[..] else { panic!("{links:?}") };
            assert!(address == "https://site.ua/a" && r.iter().zip(rect).all(|(a, b)| (a - b).abs() < 0.1), "{turn}: {links:?}");
        }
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
        let mut doc = SourceSet::open(&api, root.join("tests/fixtures/text_and_scan.pdf"), None).ok().unwrap();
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
