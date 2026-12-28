//! Життєвий цикл документів, незалежний від вікна: рушій PDF <-> UI <-> IPC.
//!
//! Інваріанти подій:
//! * `DOCUMENT_READY` - лише після показу першої сторінки (`mark_ready` викликає UI);
//! * `DOCUMENT_CLOSED` - лише після того, як рушій звільнив файл.

use crate::{
    config::{self, KepSettings, Settings, WindowMode},
    context,
    drops::{self, Borrowed},
    lang::Language,
    ipc_server::{DocInfo, Handler, Node, now_ms},
    links::Link,
    kep_crypto::{self, Refusal, Summary, auto_pair::{self, Targets}, client},
    modules::{self, Module},
    ocr_lasso::{self, Outcome},
    page_editor::converters,
    page_reader,
    pdf_engine::{
        self, DocId, Drawing, Engine, EngineEvent, Extracted, Input, Isolation, Mode, OpenError, PageSize, Part, RenderRequest,
        RenderedImage, ScanPage, Source,
        page_model::{Page, Pages},
        same_path, shrink,
        sniffer::{self, FileKind},
        stamping::{Badge, StampReply, StampRequest},
        text_layer::PageText,
    },
    printing::{self, Failure, Options, Paper, Sheet},
    search,
    scanner::{self, Device, Driver, Profile, Scan},
    stamps::Stamping,
    threats::{Findings, antivirus},
    text_store::{Reading, Store},
    viewer,
    win_pipe::BrokerLock,
    word_export::{self, Unread},
};
use eframe::egui;
use kep_helper::{Failure as KepFailure, Format, Signer, Trouble};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::Duration,
};
use zeroize::Zeroizing;
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DwmSetWindowAttribute},
        Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint, ScreenToClient},
    },
    UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowRect, IsIconic, IsZoomed, PostMessageW, SW_HIDE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER,
        SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, WM_CLOSE,
    },
};

pub enum UiMessage {
    /// Новий документ почав відкриватися.
    Opening { id: DocId, path: PathBuf },
    /// Документ уже відкрито: лише показати його.
    Activate(DocId),
    /// Word або зображення перетворюється на PDF, це може тривати кілька секунд.
    Converting(DocId),
    /// Підписаний файл перевіряється й розпаковується.
    Checking(DocId),
    /// До окремого підпису не знайдено файлу-оригіналу.
    OriginalNeeded(DocId),
    /// Підпис перевірено. `sources` - решта документів контейнера, останній - протокол;
    /// порожньо, якщо протокол і є документом.
    Report { id: DocId, sources: Vec<(u32, Arc<[PageSize]>)>, summary: Summary },
    /// Підпис поруч із документом перевірити не вдалося.
    KepNote { id: DocId, text: String },
    KeyAliases(Vec<String>),
    KeyDevices(Result<Vec<(String, String)>, String>),
    KeyOpened(Result<Signer, KepFailure>),
    /// Записаний файл із підписом.
    Signed(Result<PathBuf, KepFailure>),
    AuthoritiesUpdated(Result<(), String>),
    /// `converted` - у документа ще немає власного PDF-файлу.
    Opened { id: DocId, info: pdf_engine::DocInfo, converted: bool },
    OpenFailed { id: DocId, error: OpenError },
    /// У документі є активний вміст; `malware` - антивірус упізнав вірус.
    Suspicious { id: DocId, findings: Findings, malware: bool },
    /// Записано копію без активного вмісту.
    Cleaned(Result<PathBuf, String>),
    Closed(DocId),
    Rendered(RenderedImage),
    /// Текст сторінки; `scan` - текст треба ще розпізнати, `known` - його розпізнано раніше.
    /// `token` - з `Documents::look_up`.
    Searchable { id: DocId, page: Page, token: u64, text: Arc<PageText>, scan: Option<ScanPage>, known: Option<Reading>, links: Vec<Link> },
    /// Розпізнана сторінка.
    Recognized { id: DocId, page: Page, token: u64, scan: ScanPage, result: Result<Reading, String> },
    /// Текст або таблиця для буфера обміну; `token` - з `Documents::extract`.
    Copied { token: u64, result: Outcome },
    /// Файли готові до вставлення; `token` - з `Documents::attach`.
    Attached { id: DocId, token: u64, sources: Vec<(u32, Arc<[PageSize]>)>, errors: Vec<String> },
    /// `info` немає, якщо збережено лише окрему копію сторінок.
    /// `stamped` - документ проштамповано.
    Saved { id: DocId, path: PathBuf, info: Option<pdf_engine::DocInfo>, stamped: bool },
    Stamp(StampReply),
    SaveFailed { id: DocId, error: String },
    /// Зовнішня програма просить закрити документ із незбереженими змінами.
    CloseRequested(DocId),
    /// Хід стиснення; `token` - з `Documents::shrink`.
    Shrinking { token: u64, progress: shrink::Progress },
    Shrunk { token: u64, outcome: shrink::Outcome },
    /// Хід друку; `token` - з `Documents::print`.
    Printing { token: u64, done: usize, total: usize },
    Printed { token: u64, result: Result<(), Failure> },
    /// Хід збереження у Word; `token` - з `Documents::export_word`.
    Exporting { token: u64, done: usize, total: usize },
    Exported { token: u64, path: PathBuf, result: Result<Unread, Failure> },
    /// Відповідь драйвера сканерів.
    Scanners { driver: Driver, result: Result<Vec<Device>, String> },
    /// Хід сканування; `token` - з `Documents::scan`.
    Scanning { token: u64, pages: usize },
    /// `None` - скасовано.
    Scanned { token: u64, result: Result<Option<Scan>, String> },
    ModuleProgress { module: Module, done: u64, total: u64 },
    ModuleInstalled { module: Module, result: Result<(), String> },
    /// Вектори запиту або сторінки для пошуку за змістом.
    Context(context::Outcome),
    /// Стільки сторінок із битим шрифтом лишилися нерозпізнаними.
    Skipped { token: u64, pages: usize },
}

/// Протокол і документи контейнера, які чекають на відкриття першого.
struct Pending {
    inputs: VecDeque<Input>,
    /// Документ дістали з контейнера, а не відкрили сам файл.
    container: bool,
    summary: Summary,
}

impl Pending {
    fn discard(self) {
        for input in self.inputs.into_iter().filter(|i| i.temporary) {
            let _ = fs::remove_file(input.path);
        }
    }
}

/// Документ, який підписують.
pub struct SignJob {
    pub pages: Pages,
    pub badge: Option<Badge>,
    pub format: Format,
    pub timestamp: bool,
    pub targets: Targets,
}

/// Позначає сторінки протоколу серед доданих файлів; звичайні токени починаються з 1.
const REPORT_TOKEN: u64 = 0;

/// Запити сторінок для збереження у Word. Старші два біти позначають виділення тексту й друк.
const EXPORT_TOKEN: u64 = 1 << 61;

fn is_export(token: u64) -> bool {
    token >> 61 == 1
}

struct Entry {
    id: DocId,
    /// Шлях, з яким документ відкрили: за ним його знає зовнішня програма.
    path: PathBuf,
    /// Де документ живе зараз; інший після «Зберегти як».
    current: PathBuf,
    /// Відкрито тимчасовий PDF, отриманий з Word або зображення.
    converted: bool,
    /// Файл узято з архіву: він лежить у тимчасовій папці, а `path` - де його запропонують зберегти.
    borrowed: Option<Borrowed>,
    /// Документ із підписаного файлу або під паролем: доки його не збережено, тексту на диск не пишемо.
    private: bool,
    dirty: bool,
    /// Порожньо, доки документ не відкрито.
    pages: Arc<[PageSize]>,
    ready: bool,
    closing: bool,
    /// Підпис ще перевіряється: `DOCUMENT_READY` чекає на протокол.
    checking: bool,
    /// Перша сторінка вже на екрані (`visible`), але перевірка ще триває.
    painted: Option<bool>,
    pending: Option<Pending>,
    kep: Option<Summary>,
    /// Завдань друку й збереження у Word, які ще читають сторінки: до їх кінця файл не закривається.
    printing: usize,
}

impl Entry {
    fn new(path: &Path) -> Self {
        Self {
            id: format!("{:08x}", RandomState::new().hash_one((now_ms(), std::process::id())) as u32).into(),
            path: path.into(),
            current: path.into(),
            converted: false,
            borrowed: None,
            private: false,
            dirty: false,
            pages: Arc::new([]),
            ready: false,
            closing: false,
            checking: false,
            painted: None,
            pending: None,
            kep: None,
            printing: 0,
        }
    }

    /// Файл, з якого читати.
    fn file(&self) -> &Path {
        self.borrowed.as_ref().map_or(&self.path, Borrowed::path)
    }

    /// Чи живе документ у файлі `path`.
    fn lives_in(&self, path: &Path) -> bool {
        self.borrowed.is_none() && same_path(&self.current, path)
    }
}

pub struct Documents {
    engine: OnceLock<Engine>,
    ocr: OnceLock<ocr_lasso::Service>,
    page_ocr: ocr_lasso::pages::Pool,
    context: OnceLock<context::Service>,
    /// Розпізнаний раніше текст сканів.
    pub texts: Arc<Store>,
    converter: converters::Service,
    kep: kep_crypto::Service,
    me: OnceLock<Weak<Self>>,
    node: OnceLock<Arc<Node>>,
    entries: Mutex<Vec<Entry>>,
    entries_changed: Condvar,
    /// Хто чекає на сторінку для збереження у Word: ключ - номер запиту.
    exports: Mutex<HashMap<u64, Sender<EngineEvent>>>,
    export_requests: AtomicU64,
    ui: Mutex<Sender<UiMessage>>,
    ctx: OnceLock<egui::Context>,
    hwnd: AtomicIsize,
    shutting_down: AtomicBool,
    /// Розмір області перегляду та піксельна щільність з останнього кадру.
    viewport: Mutex<Option<([f32; 2], f32)>>,
}

/// Друкується на конверті: сам А6 (105 x 148 мм) у будь-якій орієнтації або поштова наклейка 100 x 100 мм.
pub fn is_a6([w, h]: PageSize) -> bool {
    let mm = |pt: f32| pt * 25.4 / 72.0;
    let (short, long) = (mm(w.min(h)), mm(w.max(h)));
    (97.0..=115.0).contains(&short) && ((140.0..=165.0).contains(&long) || (97.0..=103.0).contains(&long))
}

/// Файли з архіву, які додають до документа: PDF видалить рушій, щойно відкриє, решту вже перетворено.
fn given_away(files: &[PathBuf], mut inputs: Vec<Result<Input, String>>) -> Vec<Result<Input, String>> {
    inputs.iter_mut().flatten().filter(|i| files.contains(&i.path)).for_each(|i| i.temporary |= drops::is_borrowed(&i.path));
    let used = |f: &&PathBuf| inputs.iter().flatten().any(|i| i.path == **f);
    files.iter().filter(|f| !used(f)).for_each(|f| drops::discard(f));
    inputs
}

/// Аргумент запуску: файл відкривають із самого застосунку, тож про друк А6 не питаємо.
pub const OPEN_FLAG: &str = "--open";

/// Документ у власному вікні (режим `SeparateWindows`).
pub fn spawn_window(path: &Path) -> std::io::Result<Child> {
    Command::new(std::env::current_exe()?).arg(OPEN_FLAG).arg(path).spawn()
}

pub fn printed_event(id: &str, path: &Path, options: &Options) -> Value {
    let paper = match options.paper {
        Paper::FitA4 => "A4",
        Paper::A6 => "A6",
        Paper::Actual => "ACTUAL",
    };
    json!({
        "event": "DOCUMENT_PRINTED", "ts": now_ms(), "pid": std::process::id(),
        "doc_id": id, "path": path.to_string_lossy(), "paper": paper, "printer": options.printer,
    })
}

impl Documents {
    pub fn start(settings: &Settings, lock: Option<BrokerLock>) -> (Arc<Self>, Receiver<UiMessage>) {
        let (tx, rx) = channel();
        let docs = Arc::new(Self {
            engine: OnceLock::new(),
            ocr: OnceLock::new(),
            page_ocr: ocr_lasso::pages::Pool::new(config::exe_dir().unwrap_or_default()),
            context: OnceLock::new(),
            texts: Arc::new(Store::new(config::user_dir().join("text"), settings.remember_text)),
            converter: converters::Service::start(),
            kep: kep_crypto::Service::start(),
            me: OnceLock::new(),
            node: OnceLock::new(),
            entries: Mutex::default(),
            entries_changed: Condvar::new(),
            exports: Mutex::default(),
            export_requests: AtomicU64::new(0),
            ui: Mutex::new(tx),
            ctx: OnceLock::new(),
            hwnd: AtomicIsize::new(0),
            shutting_down: AtomicBool::new(false),
            viewport: Mutex::new(None),
        });
        let weak = Arc::downgrade(&docs);
        let _ = docs.me.set(weak.clone());
        let dir = config::exe_dir().unwrap_or_default();
        let dll = dir.join("pdfium.dll");
        let ocr_docs = weak.clone();
        let _ = docs.ocr.set(ocr_lasso::Service::start(dir, move |token, result| {
            if let Some(docs) = ocr_docs.upgrade() {
                docs.notify(UiMessage::Copied { token, result });
            }
        }));
        let context_docs = weak.clone();
        let _ = docs.context.set(context::Service::new(move |outcome| {
            if let Some(docs) = context_docs.upgrade() {
                docs.notify(UiMessage::Context(outcome));
            }
        }));
        let engine = Engine::start(dll, move |event| {
            if let Some(docs) = weak.upgrade() {
                docs.on_engine_event(event);
            }
        });
        let _ = docs.engine.set(engine);
        let _ = docs.node.set(Node::start(settings.pipe_name.clone(), docs.clone(), lock));
        (docs, rx)
    }

    pub fn attach_window(&self, ctx: egui::Context, hwnd: isize) {
        self.hwnd.store(hwnd, Ordering::Relaxed);
        let _ = self.ctx.set(ctx);
    }

    fn engine(&self) -> &Engine {
        self.engine.get().expect("рушій запускається у start()")
    }

    fn emit(&self, event: Value) {
        if let Some(node) = self.node.get() {
            node.emit(event);
        }
    }

    /// Чи працює рушій PDF в ізольованому процесі.
    pub fn isolation(&self) -> Isolation {
        self.engine().isolation()
    }

    pub fn speak(&self, language: Language) {
        self.engine().speak(language);
    }

    pub fn ipc_status(&self) -> &'static str {
        self.node.get().map_or(tr!("вимкнено", "off"), |n| n.status())
    }

    fn notify(&self, message: UiMessage) {
        let _ = self.ui.lock().unwrap().send(message);
        if let Some(ctx) = self.ctx.get() {
            ctx.request_repaint();
        }
    }

    fn window(&self) -> Option<HWND> {
        let raw = self.hwnd.load(Ordering::Relaxed);
        (raw != 0).then_some(HWND(raw as _))
    }

    /// Лівий верхній кут і розмір вікна в пікселях; `None` - розгорнуте або згорнуте.
    pub fn window_place(&self) -> Option<[i32; 4]> {
        let hwnd = self.window()?;
        let mut r = RECT::default();
        // SAFETY: вікно наше, структура живе до кінця виклику.
        unsafe {
            if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return None;
            }
            GetWindowRect(hwnd, &mut r).ok()?;
        }
        Some([r.left, r.top, r.right - r.left, r.bottom - r.top])
    }

    /// Нічого не робить, якщо екрана, на якому було вікно, вже немає.
    pub fn place_window(&self, [x, y, w, h]: [i32; 4]) {
        let Some(hwnd) = self.window() else { return };
        // Досить, щоб було видно середину заголовка: за нього вікно можна перетягнути.
        let title = POINT { x: x + w / 2, y: y + 16 };
        // SAFETY: звичайний виклик без вказівників.
        if w < 200 || h < 150 || unsafe { MonitorFromPoint(title, MONITOR_DEFAULTTONULL) }.is_invalid() {
            return;
        }
        // На екрані з іншим масштабом Windows після першого разу змінює розмір.
        for _ in 0..2 {
            // SAFETY: вікно наше.
            let _ = unsafe { SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
        }
    }

    pub fn color_title(&self, background: egui::Color32, text: egui::Color32) {
        if let Some(hwnd) = self.window() {
            color_title(hwnd, background, text);
        }
    }

    pub fn is_minimized(&self) -> bool {
        self.window().is_some_and(|h| unsafe { IsIconic(h) }.as_bool())
    }

    /// Курсор миші в пікселях області вікна.
    pub fn cursor_position(&self) -> Option<[f32; 2]> {
        let mut p = POINT::default();
        // SAFETY: звичайні виклики з локальною змінною.
        let ok = unsafe { GetCursorPos(&mut p).is_ok() && ScreenToClient(self.window()?, &mut p).as_bool() };
        ok.then_some([p.x as f32, p.y as f32])
    }

    pub fn has_documents(&self) -> bool {
        !self.entries.lock().unwrap().is_empty()
    }

    /// Відкриває документ у цьому процесі або показує вже відкритий.
    pub fn open(&self, path: &Path) -> DocId {
        let file = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let beside = auto_pair::signature_beside(&file);
        let borrowed = Borrowed::new(&file);
        let path = match (&borrowed, file.file_name()) {
            (Some(_), Some(name)) => config::documents_dir().join(name),
            _ => file.clone(),
        };
        let id: DocId = {
            let mut entries = self.entries.lock().unwrap();
            if let Some(e) = entries.iter().find(|e| borrowed.is_none() && !e.closing && e.lives_in(&path)) {
                let id = e.id.clone();
                drop(entries);
                self.notify(UiMessage::Activate(id.clone()));
                return id;
            }
            let entry = Entry { checking: beside.is_some(), converted: borrowed.is_some(), borrowed, ..Entry::new(&path) };
            let id = entry.id.clone();
            entries.push(entry);
            id
        };
        self.announce(&id, &path);
        if auto_pair::without_signature(&path) != path {
            self.kep.run(client::Client::warm);
        }
        self.engine().open(id.clone(), Input { path: file.clone(), temporary: false }, None);
        if let (Some(sign), Some(docs)) = (beside, self.me.get().and_then(Weak::upgrade)) {
            docs.check_beside(id.clone(), file, sign);
        }
        id
    }

    /// Чи взято документ з архіву і ще нікуди не збережено.
    pub fn is_borrowed(&self, id: &DocId) -> bool {
        self.entries.lock().unwrap().iter().any(|e| e.id == *id && e.borrowed.is_some())
    }

    fn announce(&self, id: &DocId, path: &Path) {
        self.emit(json!({
            "event": "DOCUMENT_OPENING", "ts": now_ms(), "pid": std::process::id(),
            "doc_id": &**id, "path": path.to_string_lossy(),
        }));
        self.notify(UiMessage::Opening { id: id.clone(), path: path.into() });
    }

    /// Опитує драйвери сканерів, кожен окремо; результати - `UiMessage::Scanners`.
    pub fn find_scanners(self: &Arc<Self>, drivers: Vec<Driver>) {
        for driver in drivers {
            let docs = self.clone();
            std::thread::spawn(move || {
                let result = scanner::devices(driver, &docs.shutting_down);
                docs.notify(UiMessage::Scanners { driver, result });
            });
        }
    }

    /// Результат - `UiMessage::Scanned` із тим самим `token`.
    pub fn scan(self: &Arc<Self>, profile: Profile, blank_limit: f32, token: u64, cancel: Arc<AtomicBool>) {
        let docs = self.clone();
        std::thread::spawn(move || {
            let progress = |pages| docs.notify(UiMessage::Scanning { token, pages });
            let result = scanner::scan(&profile, blank_limit, &cancel, progress);
            docs.notify(UiMessage::Scanned { token, result });
        });
    }

    /// Результат - `UiMessage::ModuleInstalled`.
    pub fn install_module(self: &Arc<Self>, (module, cancel): modules::Order) {
        let docs = self.clone();
        std::thread::spawn(move || {
            let mut shown = 0;
            let result = module.install(&cancel, |done, total| {
                // Повідомлення щомегабайта, а не на кожен пакет.
                if done >> 20 != shown || done == total {
                    shown = done >> 20;
                    docs.notify(UiMessage::ModuleProgress { module, done, total });
                }
            });
            docs.notify(UiMessage::ModuleInstalled { module, result });
        });
    }

    /// Додає скан до документа; результат - `UiMessage::Attached`.
    pub fn attach_scan(&self, id: &DocId, pdf: PathBuf, token: u64) {
        self.engine().attach(id.clone(), token, vec![Ok(Input { path: pdf, temporary: true })]);
    }

    /// Відкриває скан як новий документ. `path` - де його запропонують зберегти: файлу там ще немає.
    pub fn open_scan(&self, pdf: PathBuf, path: &Path) -> DocId {
        let entry = Entry { converted: true, dirty: true, ..Entry::new(path) };
        let id = entry.id.clone();
        self.entries.lock().unwrap().push(entry);
        self.announce(&id, path);
        self.engine().open(id.clone(), Input { path: pdf, temporary: true }, None);
        id
    }

    /// Перевіряє підпис, що лежить поруч зі звичайним документом. Сам документ тим часом уже показано.
    fn check_beside(self: Arc<Self>, id: DocId, path: PathBuf, sign: PathBuf) {
        let docs = self.clone();
        self.kep.run(move |client| {
            let error = match kep_crypto::check_beside(client, &path, &sign, true) {
                Ok(Some((report, summary))) => {
                    return docs.add_report(&id, Pending { inputs: [report].into(), container: false, summary });
                }
                Ok(None) => None,
                Err(Refusal::Failed(e)) => Some(e),
                Err(Refusal::OriginalNeeded) => None,
            };
            if let Some(e) = error {
                let name = sign.file_name().unwrap_or_default().to_string_lossy();
                docs.notify(UiMessage::KepNote { id: id.clone(), text: trf!("Підпис {name} не перевірено. {e}", "The signature {name} was not verified. {e}") });
            }
            docs.finish_check(&id);
        });
    }

    /// Дістає документ із підписаного файлу. `original` - файл, який указав користувач.
    pub fn unpack(self: &Arc<Self>, id: DocId, original: Option<PathBuf>) {
        let path = {
            let mut entries = self.entries.lock().unwrap();
            let Some(e) = entries.iter_mut().find(|e| e.id == id && !e.closing) else { return };
            (e.converted, e.private, e.checking) = (true, true, true);
            e.file().to_owned()
        };
        self.notify(UiMessage::Checking(id.clone()));
        let docs = self.clone();
        self.kep.run(move |client| match kep_crypto::open(client, &docs.converter, &path, original, true) {
            Ok(opened) => {
                let mut inputs: VecDeque<Input> = opened.pages.into_iter().chain([opened.report]).collect();
                let first = inputs.pop_front();
                let pending = Pending { inputs, container: true, summary: opened.summary };
                // Під замком: закриття або вже позначене, або стане в чергу після відкриття.
                let mut entries = docs.entries.lock().unwrap();
                match (entries.iter_mut().find(|e| e.id == id && !e.closing), first) {
                    (Some(e), Some(first)) => {
                        e.pending = Some(pending);
                        docs.engine().open(id, first, None);
                    }
                    (_, first) => {
                        pending.discard();
                        first.filter(|f| f.temporary).map(|f| fs::remove_file(f.path));
                    }
                }
            }
            Err(Refusal::OriginalNeeded) => docs.notify(UiMessage::OriginalNeeded(id)),
            Err(Refusal::Failed(e)) => docs.on_engine_event(EngineEvent::OpenFailed { id, error: OpenError::Failed(e) }),
        });
    }

    /// Додає протокол до документа, щойно той відкриється.
    fn add_report(&self, id: &DocId, pending: Pending) {
        let mut entries = self.entries.lock().unwrap();
        let Some(e) = entries.iter_mut().find(|e| e.id == *id && !e.closing) else { return pending.discard() };
        if e.pages.is_empty() {
            e.pending = Some(pending);
            return;
        }
        e.kep = Some(pending.summary.clone());
        if pending.inputs.is_empty() {
            drop(entries);
            self.notify(UiMessage::Report { id: id.clone(), sources: Vec::new(), summary: pending.summary });
        } else {
            self.engine().attach(id.clone(), REPORT_TOKEN, pending.inputs.into_iter().map(Ok).collect());
        }
    }

    /// Сторінки протоколу вже в документі.
    pub fn report_shown(&self, id: &DocId, pages: Arc<[PageSize]>, dirty: bool) {
        self.set_pages(id, pages, dirty);
        self.finish_check(id);
    }

    fn finish_check(&self, id: &DocId) {
        let painted = {
            let mut entries = self.entries.lock().unwrap();
            entries.iter_mut().find(|e| e.id == *id).and_then(|e| {
                e.checking = false;
                e.painted.take()
            })
        };
        if let Some(visible) = painted {
            self.mark_ready(id, visible);
        }
    }

    /// Назви ключів у контейнері; результат - `UiMessage::KeyAliases`.
    pub fn find_aliases(self: &Arc<Self>, key: PathBuf) {
        let docs = self.clone();
        self.kep.run(move |client| {
            let names = if auto_pair::has_extension(&key, &["jks"]) { kep_crypto::aliases(client, &key) } else { Vec::new() };
            docs.notify(UiMessage::KeyAliases(names));
        });
    }

    /// Результат - `UiMessage::KeyDevices`.
    pub fn find_devices(self: &Arc<Self>) {
        let docs = self.clone();
        self.kep.run(move |client| docs.notify(UiMessage::KeyDevices(kep_crypto::devices(client))));
    }

    /// Запускає бібліотеку підпису, поки користувач уводить пароль.
    pub fn warm_kep(&self) {
        self.kep.run(client::Client::warm);
    }

    /// Результат - `UiMessage::KeyOpened`. Ключ лишається відкритим до `close_key`.
    pub fn open_key(self: &Arc<Self>, profile: KepSettings, password: Zeroizing<String>) {
        let docs = self.clone();
        self.kep.run(move |client| docs.notify(UiMessage::KeyOpened(kep_crypto::open_key(client, &profile, password))));
    }

    pub fn close_key(&self) {
        self.kep.run(kep_crypto::close_key);
    }

    /// Результат - `UiMessage::AuthoritiesUpdated`.
    pub fn update_authorities(self: &Arc<Self>) {
        let docs = self.clone();
        self.kep.run(move |client| docs.notify(UiMessage::AuthoritiesUpdated(client.update_authorities())));
    }

    /// Підписує сторінки документа відкритим ключем; сам документ не змінюється. Результат - `UiMessage::Signed`.
    pub fn sign(self: &Arc<Self>, id: &DocId, job: SignJob) {
        let docs = self.clone();
        let failed = |text: String| KepFailure { trouble: Trouble::Other, text };
        let draft = match converters::temp_pdf() {
            Ok(path) => path,
            Err(e) => return self.notify(UiMessage::Signed(Err(failed(trf!("Не вдалося створити тимчасовий файл: {e}", "Could not create a temporary file: {e}"))))),
        };
        let SignJob { pages, badge, format, timestamp, targets } = job;
        self.engine().export(id.clone(), pages, draft.clone(), badge, move |exported| {
            let service = docs.clone();
            service.kep.run(move |client| {
                let document = exported.map_err(failed).and_then(|()| {
                    fs::read(&draft).map_err(|e| failed(trf!("Не вдалося прочитати тимчасовий файл: {e}", "Could not read the temporary file: {e}")))
                });
                let _ = fs::remove_file(&draft);
                let result = document.and_then(|document| {
                    let signed = kep_crypto::sign(client, &document, format, &targets.name, timestamp)?;
                    write_signed(&targets, &document, &signed).map_err(failed)?;
                    Ok(targets.sign)
                });
                docs.notify(UiMessage::Signed(result));
            });
        });
    }

    /// Записує в `target` копію сторінок без скриптів, команд і вкладень; відповідь - `UiMessage::Cleaned`.
    pub fn save_clean(self: &Arc<Self>, id: &DocId, pages: Pages, target: PathBuf) {
        let docs = self.clone();
        let draft = match converters::temp_pdf() {
            Ok(draft) => draft,
            Err(e) => return self.notify(UiMessage::Cleaned(Err(trf!("Не вдалося створити тимчасовий файл: {e}", "Could not create a temporary file: {e}")))),
        };
        self.engine().export(id.clone(), pages, draft.clone(), None, move |exported| {
            let finish = {
                let (docs, draft, target) = (docs.clone(), draft.clone(), target.clone());
                move |result: Result<(), String>| {
                    let _ = fs::remove_file(&draft);
                    docs.notify(UiMessage::Cleaned(result.map(|()| target)));
                }
            };
            match exported {
                // Розбирач має справу з ворожим файлом, тож працює там само, де й рушій.
                Ok(()) => docs.engine().clean(draft, target, finish),
                Err(e) => finish(Err(e)),
            }
        });
    }

    pub fn retry_with_password(&self, id: &DocId, password: String) {
        let path = self.entries.lock().unwrap().iter_mut().find(|e| e.id == *id).map(|e| {
            e.private = true;
            e.file().to_owned()
        });
        if let Some(path) = path {
            self.engine().open(id.clone(), Input { path, temporary: false }, Some(password));
        }
    }

    pub fn close(&self, id: &str) -> bool {
        let id = {
            let mut entries = self.entries.lock().unwrap();
            let Some(e) = entries.iter_mut().find(|e| &*e.id == id) else { return false };
            if e.closing {
                return true;
            }
            e.closing = true;
            if e.printing > 0 {
                // Закриється, щойно піде на принтер остання сторінка.
                return true;
            }
            e.id.clone()
        };
        self.engine().close(id);
        true
    }

    /// Word або зображення, відкриті як документ: перетворюємо й відкриваємо результат.
    fn convert(self: &Arc<Self>, id: DocId) {
        let path = {
            let mut entries = self.entries.lock().unwrap();
            let Some(e) = entries.iter_mut().find(|e| e.id == id && !e.closing) else { return };
            e.converted = true;
            e.file().to_owned()
        };
        self.notify(UiMessage::Converting(id.clone()));
        let docs = self.clone();
        self.converter.convert(vec![path], move |mut results| match results.pop() {
            Some(Ok(input)) => {
                // Під замком: закриття або вже позначене, або стане в чергу після відкриття.
                let entries = docs.entries.lock().unwrap();
                if entries.iter().any(|e| e.id == id && !e.closing) {
                    docs.engine().open(id, input, None);
                } else {
                    let _ = std::fs::remove_file(input.path);
                }
            }
            Some(Err(e)) => docs.on_engine_event(EngineEvent::OpenFailed { id, error: OpenError::Failed(e) }),
            None => {}
        });
    }

    /// Готує файли до вставлення в документ; результат - `UiMessage::Attached`.
    pub fn attach(self: &Arc<Self>, id: &DocId, files: Vec<PathBuf>, token: u64) {
        let (docs, id) = (self.clone(), id.clone());
        let is_signed = |path: &PathBuf| {
            let kind = File::open(path).and_then(|mut f| sniffer::sniff(&mut f));
            matches!(kind, Ok(FileKind::Cms | FileKind::Asic))
        };
        if !files.iter().any(is_signed) {
            return self.converter.convert(files.clone(), move |inputs| docs.engine().attach(id, token, given_away(&files, inputs)));
        }
        // Підписані файли додаються разом зі своїми протоколами.
        let taken = files.clone();
        self.kep.run(move |client| {
            let mut plain = Vec::new();
            let parts: Vec<Option<Vec<Result<Input, String>>>> = files
                .into_iter()
                .map(|file| {
                    if !is_signed(&file) {
                        plain.push(file);
                        return None;
                    }
                    let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    Some(match kep_crypto::open(client, &docs.converter, &file, None, true) {
                        Ok(opened) => opened.pages.into_iter().chain([opened.report]).map(Ok).collect(),
                        Err(Refusal::OriginalNeeded) => vec![Err(trf!("{name}: поруч немає документа, якого стосується підпис.", "{name}: the document this signature belongs to is not next to it."))],
                        Err(Refusal::Failed(e)) => vec![Err(format!("{name}: {e}"))],
                    })
                })
                .collect();
            let service = docs.clone();
            service.converter.convert(plain, move |converted| {
                let mut converted = converted.into_iter();
                let inputs = parts.into_iter().flat_map(|p| p.unwrap_or_else(|| converted.next().into_iter().collect()));
                docs.engine().attach(id, token, given_away(&taken, inputs.collect()));
            });
        });
    }

    /// Результат - `UiMessage::Saved` або `UiMessage::SaveFailed`.
    pub fn save(&self, id: &DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping>) {
        let error = {
            let entries = self.entries.lock().unwrap();
            if entries.iter().any(|e| e.id != *id && e.lives_in(&target)) {
                Some(tr!("Цей файл відкрито в іншій вкладці. Оберіть іншу назву.", "This file is open in another tab. Choose another name."))
            } else if !copy && entries.iter().any(|e| e.id == *id && e.printing > 0) {
                // Після збереження сторінки мають інші номери, а друк ще йде за старими.
                Some(tr!(
                    "Документ ще друкується або зберігається у Word. Збережіть його, щойно це завершиться.",
                    "The document is still being printed or saved as Word. Save it as soon as that is finished."
                ))
            } else {
                None
            }
        };
        if let Some(error) = error.map(str::to_owned) {
            return self.notify(UiMessage::SaveFailed { id: id.clone(), error });
        }
        self.engine().save(id.clone(), pages, target, copy, stamping);
    }

    /// Результат - `UiMessage::Stamp`.
    pub fn stamp(&self, request: StampRequest) {
        self.engine().stamp(request);
    }

    /// Стискає сторінки в новий файл; результат - `UiMessage::Shrunk` із тим самим `token`.
    pub fn shrink(&self, id: &DocId, token: u64, request: shrink::Request) {
        let busy = request.goal != shrink::Goal::Forecast
            && self.entries.lock().unwrap().iter().any(|e| e.lives_in(&request.target));
        if busy {
            let outcome = shrink::Outcome::Failed(tr!("Цей файл зараз відкрито. Оберіть іншу назву.", "This file is open right now. Choose another name.").into());
            return self.notify(UiMessage::Shrunk { token, outcome });
        }
        self.engine().shrink(id.clone(), token, request);
    }

    /// Друкує у власному потоці; результат - `UiMessage::Printed` із тим самим `token`.
    pub fn print(self: &Arc<Self>, id: &DocId, sheets: Vec<Sheet>, options: Options, token: u64, cancel: Arc<AtomicBool>) {
        let (id, path) = {
            let mut entries = self.entries.lock().unwrap();
            let Some(e) = entries.iter_mut().find(|e| e.id == *id && !e.closing) else { return };
            e.printing += 1;
            (e.id.clone(), e.path.clone())
        };
        let docs = self.clone();
        std::thread::spawn(move || {
            let title = path.file_name().unwrap_or_default().to_string_lossy();
            let draw = |s: printing::Spot| {
                docs.engine().draw(Drawing { doc: id.clone(), page: s.page, dc: s.dc, dpi: s.dpi, rect: s.rect, picture: false })
            };
            let progress = |done, total| docs.notify(UiMessage::Printing { token, done, total });
            let result = printing::run(&title, &sheets, &options, &cancel, draw, progress);
            if result.is_ok() {
                docs.emit(printed_event(&id, &path, &options));
            }
            docs.notify(UiMessage::Printed { token, result });
            docs.pages_read(id);
        });
    }

    /// Друк або збереження у Word більше не потребує сторінок документа.
    fn pages_read(&self, id: DocId) {
        let close = {
            let mut entries = self.entries.lock().unwrap();
            entries.iter_mut().find(|e| e.id == id).is_some_and(|e| {
                e.printing -= 1;
                e.printing == 0 && e.closing
            })
        };
        self.entries_changed.notify_all();
        if close {
            self.engine().close(id);
        }
    }

    /// Зберігає текст сторінок у файл Word; результат - `UiMessage::Exported` із тим самим `token`.
    /// `known` - уже розпізнані скани.
    pub fn export_word(self: &Arc<Self>, id: &DocId, pages: Pages, target: PathBuf, known: HashMap<ScanPage, Reading>, token: u64, cancel: Arc<AtomicBool>) {
        let (id, private) = {
            let mut entries = self.entries.lock().unwrap();
            // Файл Word міг бути джерелом відкритого документа: розпізнаний текст його не замінить.
            if entries.iter().any(|e| same_path(&e.path, &target) || e.lives_in(&target)) {
                let error = tr!("Цей файл зараз відкрито. Оберіть іншу назву.", "This file is open right now. Choose another name.");
                return self.notify(UiMessage::Exported { token, path: target, result: Err(Failure::Failed(error.into())) });
            }
            let Some(e) = entries.iter_mut().find(|e| e.id == *id && !e.closing) else { return };
            e.printing += 1;
            (e.id.clone(), e.private)
        };
        let docs = self.clone();
        std::thread::spawn(move || {
            let source = word_export::Source {
                ask: |page, picture| docs.page_for_word(&id, page, picture, &cancel),
                known: |scan: &ScanPage| known.get(scan).cloned().or_else(|| docs.texts.load(scan)),
                learn: |scan: &ScanPage, reading: &Reading| {
                    if !private {
                        docs.texts.save(scan, reading);
                    }
                },
            };
            let progress = |done, total| docs.notify(UiMessage::Exporting { token, done, total });
            let dir = config::exe_dir().unwrap_or_default();
            let result = word_export::run(&pages, &target, &dir, &source, &cancel, progress);
            docs.notify(UiMessage::Exported { token, path: target, result });
            docs.pages_read(id.clone());
        });
    }

    /// Чекає на текст або зображення сторінки.
    fn page_for_word(&self, id: &DocId, page: Page, picture: Option<ScanPage>, cancel: &AtomicBool) -> Result<EngineEvent, Failure> {
        let token = EXPORT_TOKEN | self.export_requests.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = channel();
        self.exports.lock().unwrap().insert(token, answer);
        self.engine().look_up(id.clone(), page, token, picture, true);
        loop {
            match answered.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => return Ok(event),
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    self.exports.lock().unwrap().remove(&token);
                    return Err(Failure::Cancelled);
                }
                Err(_) => {}
            }
        }
    }

    /// Користувач змінив сторінки: зовнішня програма має бачити поточний стан.
    pub fn set_pages(&self, id: &DocId, pages: Arc<[PageSize]>, dirty: bool) {
        if let Some(e) = self.entries.lock().unwrap().iter_mut().find(|e| e.id == *id) {
            (e.pages, e.dirty) = (pages, dirty);
        }
    }

    pub fn set_viewport(&self, size: [f32; 2], pixels_per_point: f32) {
        *self.viewport.lock().unwrap() = Some((size, pixels_per_point));
    }

    pub fn set_wanted(&self, wanted: Vec<RenderRequest>) {
        self.engine().set_wanted(wanted);
    }

    /// Текст сторінки (`UiMessage::Searchable`), а з `picture` - розпізнаний зі скану (`Recognized`).
    pub fn look_up(&self, id: &DocId, search::Request { page, token, picture }: search::Request) {
        self.engine().look_up(id.clone(), page, token, picture, page_reader::is_mine(token));
    }

    /// Робота для пошуку за змістом; відповідь - `UiMessage::Context`.
    pub fn compare(&self, job: context::Job) {
        if let Some(service) = self.context.get() {
            service.run(job);
        }
    }

    /// Готує офлайн OCR заздалегідь, поки користувач ще обводить фрагмент.
    pub fn warm_ocr(&self) {
        if let Some(ocr) = self.ocr.get() {
            ocr.warm();
        }
    }

    /// Дістає текст; результат - `UiMessage::Copied` із тим самим `token`.
    pub fn extract(&self, id: &DocId, pages: Pages, source: Source, token: u64, mode: Mode) {
        self.engine().extract(id.clone(), pages, source, token, mode);
    }

    fn on_extracted(&self, Extracted { token, mode, parts, skipped }: Extracted) {
        if skipped > 0 {
            self.notify(UiMessage::Skipped { token, pages: skipped });
        }
        let ocr = self.ocr.get().filter(|_| parts.iter().any(|p| matches!(p, Part::Image(_))));
        match ocr {
            None => {
                let result = ocr_lasso::join(parts, |_| Err(tr!("OCR недоступний.", "OCR is not available.").into()));
                self.notify(UiMessage::Copied { token, result });
            }
            Some(ocr) => ocr.recognize(token, parts, mode),
        }
    }

    /// Перша сторінка на екрані (`visible`) або готова у фоновій вкладці чи згорнутому вікні.
    pub fn mark_ready(&self, id: &str, visible: bool) {
        let mut entries = self.entries.lock().unwrap();
        let Some(e) = entries.iter_mut().find(|e| &*e.id == id && !e.ready && !e.closing) else { return };
        if e.checking {
            e.painted = Some(visible);
            return;
        }
        e.ready = true;
        // Під замком, щоб CLOSED не міг випередити READY.
        self.emit(json!({
            "event": "DOCUMENT_READY", "ts": now_ms(), "pid": std::process::id(),
            "hwnd": self.hwnd.load(Ordering::Relaxed), "doc_id": &*e.id, "path": e.path.to_string_lossy(),
            "pages": e.pages.len(), "is_a6": e.pages.first().copied().is_some_and(is_a6),
            "kep_verified": e.kep.as_ref().is_some_and(|k| k.status == kep_helper::Status::Valid),
            "has_report_page": e.kep.is_some(), "visible": visible,
        }));
    }

    fn on_engine_event(self: &Arc<Self>, event: EngineEvent) {
        match event {
            EngineEvent::Opened { id, info } => {
                let (pages, mut converted, mut pending) = (info.sizes.clone(), false, None);
                if let Some(e) = self.entries.lock().unwrap().iter_mut().find(|e| e.id == id) {
                    e.pages = pages.clone();
                    converted = e.converted;
                    pending = e.pending.take();
                }
                self.notify(UiMessage::Opened { id: id.clone(), info, converted });
                if let Some(pending) = pending {
                    self.add_report(&id, pending);
                }
                // Починаємо першу сторінку одразу, не чекаючи наступного кадру UI.
                let viewport = *self.viewport.lock().unwrap();
                if let Some((size, ppp)) = viewport {
                    self.set_wanted(vec![viewer::first_request(&id, pages, size, ppp)]);
                }
            }
            EngineEvent::Suspicious { id, findings, file } => {
                self.notify(UiMessage::Suspicious { id: id.clone(), findings: findings.clone(), malware: false });
                let docs = self.clone();
                std::thread::spawn(move || {
                    if antivirus::is_malware(&file, &id) == Some(true) {
                        docs.notify(UiMessage::Suspicious { id, findings, malware: true });
                    }
                });
            }
            EngineEvent::OpenFailed {
                id,
                error: OpenError::Unsupported(FileKind::Image | FileKind::Docx | FileKind::LegacyWord),
            } => self.convert(id),
            EngineEvent::OpenFailed { id, error: OpenError::Unsupported(FileKind::Cms | FileKind::Asic) } => self.unpack(id, None),
            EngineEvent::OpenFailed { id, error } => {
                // Документ із контейнера не відкрився: показуємо решту, щонайменше протокол.
                let next = {
                    let mut entries = self.entries.lock().unwrap();
                    let entry = entries.iter_mut().find(|e| e.id == id && !e.closing);
                    entry.and_then(|e| e.pending.as_mut().filter(|p| p.container)?.inputs.pop_front())
                };
                if let Some(next) = next {
                    return self.engine().open(id, next, None);
                }
                // Запит пароля - ще не помилка: користувач може його ввести.
                let reason = match &error {
                    OpenError::Password { .. } => None,
                    OpenError::Unsupported(_) => Some("unsupported_type"),
                    OpenError::Failed(_) => Some("cannot_open"),
                };
                if let Some(reason) = reason {
                    let mut entries = self.entries.lock().unwrap();
                    if let Some(at) = entries.iter().position(|e| e.id == id && !e.closing) {
                        let entry = entries.remove(at);
                        self.emit_failed(&entry, reason);
                    }
                }
                self.notify(UiMessage::OpenFailed { id, error });
            }
            EngineEvent::Closed { id } => {
                let mut entries = self.entries.lock().unwrap();
                if let Some(at) = entries.iter().position(|e| e.id == id) {
                    let entry = entries.remove(at);
                    if entry.pages.is_empty() {
                        self.emit_failed(&entry, "cancelled");
                    } else {
                        self.emit(json!({
                            "event": "DOCUMENT_CLOSED", "ts": now_ms(), "pid": std::process::id(),
                            "doc_id": &*id, "path": entry.path.to_string_lossy(),
                            "final_path": entry.current.to_string_lossy(), "file_unlocked": true,
                        }));
                    }
                }
                drop(entries);
                self.entries_changed.notify_all();
                self.notify(UiMessage::Closed(id));
            }
            EngineEvent::Rendered(image) => self.notify(UiMessage::Rendered(image)),
            EngineEvent::Searchable { token, .. } | EngineEvent::Pictured { token, .. } if is_export(token) => {
                // Немає - збереження скасовано.
                if let Some(waiting) = self.exports.lock().unwrap().remove(&token) {
                    let _ = waiting.send(event);
                }
            }
            EngineEvent::Searchable { id, page, token, text, scan, links } => {
                let known = scan.and_then(|scan| self.texts.load(&scan));
                self.notify(UiMessage::Searchable { id, page, token, text, scan, known, links });
            }
            EngineEvent::Pictured { id, page, token, scan, image, size } => {
                let docs = self.me.get().cloned().unwrap_or_default();
                let private = self.entries.lock().unwrap().iter().any(|e| e.id == id && e.private);
                let texts = self.texts.clone();
                let done = move |result| {
                    if let Ok(reading) = &result
                        && !private
                    {
                        texts.save(&scan, reading);
                    }
                    if let Some(docs) = docs.upgrade() {
                        docs.notify(UiMessage::Recognized { id, page, token, scan, result });
                    }
                };
                match image {
                    Some(image) => self.page_ocr.read(&image, size, page_reader::is_mine(token), done),
                    None => done(Err(tr!("Сторінку не вдалося намалювати.", "The page could not be drawn.").into())),
                }
            }
            EngineEvent::Extracted(extracted) => self.on_extracted(extracted),
            EngineEvent::Attached { id, token: REPORT_TOKEN, sources, .. } => {
                let summary = self.entries.lock().unwrap().iter().find(|e| e.id == id).and_then(|e| e.kep.clone());
                if let Some(summary) = summary {
                    self.notify(UiMessage::Report { id, sources, summary });
                }
            }
            EngineEvent::Attached { id, token, sources, errors } => {
                self.notify(UiMessage::Attached { id, token, sources, errors });
            }
            EngineEvent::Stamp(reply) => self.notify(UiMessage::Stamp(reply)),
            EngineEvent::Saved { id, path, info, stamped } => {
                if let (Some(info), Some(e)) =
                    (&info, self.entries.lock().unwrap().iter_mut().find(|e| e.id == id))
                {
                    // Захищений паролем документ лишається захищеним і після збереження.
                    e.private &= !e.converted;
                    (e.pages, e.dirty, e.converted) = (info.sizes.clone(), false, false);
                    e.current = path.clone();
                    e.borrowed = None;
                }
                if let Some(number) = &stamped {
                    let opened = self.entries.lock().unwrap().iter().find(|e| e.id == id).map(|e| e.path.clone());
                    self.emit(json!({
                        "event": "DOCUMENT_STAMPED", "ts": now_ms(), "pid": std::process::id(),
                        "doc_id": &*id, "path": opened.unwrap_or_default().to_string_lossy(),
                        "entry_number": number, "output_path": path.to_string_lossy(),
                    }));
                }
                self.notify(UiMessage::Saved { id, path, info, stamped: stamped.is_some() });
            }
            EngineEvent::Shrinking { token, progress } => self.notify(UiMessage::Shrinking { token, progress }),
            EngineEvent::Shrunk { token, outcome } => self.notify(UiMessage::Shrunk { token, outcome }),
            EngineEvent::SaveFailed { id, error } => self.notify(UiMessage::SaveFailed { id, error }),
        }
    }

    fn emit_failed(&self, entry: &Entry, reason: &str) {
        self.emit(json!({
            "event": "DOCUMENT_OPEN_FAILED", "ts": now_ms(), "pid": std::process::id(),
            "doc_id": &*entry.id, "path": entry.path.to_string_lossy(), "reason": reason, "file_unlocked": true,
        }));
    }

    /// Просить головне вікно закритися; працює і для згорнутого.
    pub fn request_window_close(&self) {
        if let Some(h) = self.window() {
            let _ = unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    }

    /// Закриває всі файли й дочікується відправлення подій. Викликається перед виходом.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Some(h) = self.window() {
            let _ = unsafe { ShowWindow(h, SW_HIDE) };
        }
        self.set_wanted(Vec::new());
        let ids: Vec<DocId> = self.entries.lock().unwrap().iter().map(|e| e.id.clone()).collect();
        for id in ids {
            self.close(&id);
        }
        let entries = self.entries.lock().unwrap();
        // Розпочатий друк доводимо до кінця: вікно вже сховано, а папір уже йде.
        let printing = |e: &mut Vec<Entry>| e.iter().any(|e| e.printing > 0);
        let (entries, _) = self.entries_changed.wait_timeout_while(entries, Duration::from_secs(600), printing).unwrap();
        // Важка сторінка може ще рендеритися, тому запас часу великий.
        let _ = self.entries_changed.wait_timeout_while(entries, Duration::from_secs(20), |e| !e.is_empty());
        if let Some(node) = self.node.get() {
            node.flush(Duration::from_secs(1));
        }
    }
}

/// Записує підпис і, якщо його ще немає на диску, сам документ.
fn write_signed(targets: &Targets, document: &[u8], signed: &[u8]) -> Result<(), String> {
    let write = |path: &Path, bytes: &[u8]| {
        // Імена вибрано вільними, але файл міг з'явитися, поки користувач підписував.
        let new = File::create_new(path).and_then(|mut f| {
            // Наш щойно створений файл: недописаним його не лишаємо.
            std::io::Write::write_all(&mut f, bytes).and_then(|()| f.sync_all()).inspect_err(|_| drop(fs::remove_file(path)))
        });
        new.map_err(|e| trf!("Не вдалося записати {}: {e}", "Could not write {}: {e}", path.file_name().unwrap_or_default().to_string_lossy()))
    };
    if let Some(path) = &targets.document {
        write(path, document)?;
    }
    write(&targets.sign, signed).inspect_err(|_| {
        // Документ без підпису лише збив би з пантелику.
        targets.document.as_ref().map(fs::remove_file);
    })
}

impl Handler for Documents {
    fn documents(&self) -> Vec<DocInfo> {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .filter(|e| !e.pages.is_empty())
            .map(|e| DocInfo {
                doc_id: e.id.to_string(),
                path: e.current.to_string_lossy().into_owned(),
                pages: e.pages.len(),
                is_dirty: e.dirty,
                pid: std::process::id(),
            })
            .collect()
    }

    fn open_file(&self, path: &str) -> Result<Value, &'static str> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err("path_not_absolute");
        }
        if !path.is_file() {
            return Err("file_not_found");
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("shutting_down");
        }
        // Режим міг змінити інший процес, тому беремо його з файлу.
        if Settings::load().window_mode == WindowMode::SeparateWindows && self.has_documents() {
            let child = spawn_window(path).map_err(|_| "spawn_failed")?;
            return Ok(json!({"pid": child.id()}));
        }
        let id = self.open(path);
        let _ = self.activate();
        Ok(json!({"doc_id": &*id, "pid": std::process::id()}))
    }

    fn close_document(&self, doc_id: &str) -> bool {
        let dirty = self.entries.lock().unwrap().iter().find(|e| &*e.id == doc_id && e.dirty).map(|e| e.id.clone());
        if let Some(id) = dirty {
            // Чужа команда не має знищити правки: вирішує користувач.
            self.notify(UiMessage::CloseRequested(id));
            let _ = self.activate();
            return true;
        }
        self.close(doc_id)
    }

    fn activate(&self) -> Result<(), &'static str> {
        // Інакше новий екземпляр вирішить, що вікно вже є, і завершиться разом із цим.
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("shutting_down");
        }
        if let Some(h) = self.window() {
            unsafe {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindowAsync(h, SW_RESTORE);
                }
                let _ = SetForegroundWindow(h);
            }
        }
        Ok(())
    }
}

/// Заголовок вікна кольору самої програми: інакше у світлій темі чорна назва губиться на темному акценті Windows.
/// Windows 10 цього не вміє й лишає свій колір.
pub fn color_title(hwnd: HWND, background: egui::Color32, text: egui::Color32) {
    for (attribute, color) in [(DWMWA_CAPTION_COLOR, background), (DWMWA_TEXT_COLOR, text)] {
        let color = u32::from_le_bytes([color.r(), color.g(), color.b(), 0]);
        // SAFETY: вікно наше, а значення живе до кінця виклику.
        let _ = unsafe { DwmSetWindowAttribute(hwnd, attribute, (&raw const color).cast(), 4) };
    }
}

#[cfg(test)]
mod tests {
    use super::is_a6;

    #[test]
    fn a6_detection() {
        assert!(is_a6([297.6, 419.5]));
        assert!(is_a6([419.5, 297.6]));
        // Наклейки «Укрпошти».
        assert!(is_a6([282.96, 282.96]) && is_a6([283.56, 283.56]));
        assert!(!is_a6([340.0, 340.0]) && !is_a6([283.0, 360.0]) && !is_a6([226.0, 226.0]));
        assert!(!is_a6([595.2, 841.9])); // A4
        assert!(!is_a6([419.5, 595.2])); // A5
        // Допуски з плану охоплюють і конверт C6 (114 x 162 мм).
        assert!(is_a6([323.1, 459.2]));
    }
}
