//! Життєвий цикл документів, незалежний від вікна: рушій PDF <-> UI <-> IPC.
//!
//! Інваріанти подій:
//! * `DOCUMENT_READY` - лише після показу першої сторінки (`mark_ready` викликає UI);
//! * `DOCUMENT_CLOSED` - лише після того, як рушій звільнив файл.

use crate::{
    config::{self, Settings, WindowMode},
    ipc_server::{DocInfo, Handler, Node, now_ms},
    ocr_lasso::{self, Gemini, Outcome},
    page_editor::converters,
    pdf_engine::{
        self, DocId, Drawing, Engine, EngineEvent, Extracted, Input, Mode, OpenError, PageSize, Part, RenderRequest,
        RenderedImage, Source,
        page_model::{Page, Pages},
        same_path, shrink,
        sniffer::FileKind,
        stamping::{StampReply, StampRequest},
        text_layer::PageText,
    },
    printing::{self, Failure, Options, Paper, Sheet},
    stamps::Stamping,
    viewer,
    win_pipe::BrokerLock,
};
use eframe::egui;
use serde_json::{Value, json};
use std::{
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::Duration,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    Graphics::Gdi::ScreenToClient,
    UI::WindowsAndMessaging::{
        GetCursorPos, IsIconic, PostMessageW, SW_HIDE, SW_RESTORE, SetForegroundWindow, ShowWindow, ShowWindowAsync, WM_CLOSE,
    },
};

pub enum UiMessage {
    /// Новий документ почав відкриватися.
    Opening { id: DocId, path: PathBuf },
    /// Документ уже відкрито: лише показати його.
    Activate(DocId),
    /// Word або зображення перетворюється на PDF, це може тривати кілька секунд.
    Converting(DocId),
    /// `converted` - у документа ще немає власного PDF-файлу.
    Opened { id: DocId, info: pdf_engine::DocInfo, converted: bool },
    OpenFailed { id: DocId, error: OpenError },
    Closed(DocId),
    Rendered(RenderedImage),
    Text { id: DocId, page: Page, text: Arc<PageText> },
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
    Shrinking { token: u64, done: usize, total: usize },
    Shrunk { token: u64, outcome: shrink::Outcome },
    /// Хід друку; `token` - з `Documents::print`.
    Printing { token: u64, done: usize, total: usize },
    Printed { token: u64, result: Result<(), Failure> },
    /// Стільки сторінок із битим шрифтом лишилися нерозпізнаними.
    Skipped { token: u64, pages: usize },
}

struct Entry {
    id: DocId,
    /// Шлях, з яким документ відкрили: за ним його знає зовнішня програма.
    path: PathBuf,
    /// Де документ живе зараз; інший після «Зберегти як».
    current: PathBuf,
    /// Відкрито тимчасовий PDF, отриманий з Word або зображення.
    converted: bool,
    dirty: bool,
    /// Порожньо, доки документ не відкрито.
    pages: Arc<[PageSize]>,
    ready: bool,
    closing: bool,
    /// Завдань друку, які ще малюють сторінки: до їх кінця файл не закривається.
    printing: usize,
}

pub struct Documents {
    engine: OnceLock<Engine>,
    ocr: OnceLock<ocr_lasso::Service>,
    converter: converters::Service,
    node: OnceLock<Arc<Node>>,
    entries: Mutex<Vec<Entry>>,
    entries_changed: Condvar,
    ui: Mutex<Sender<UiMessage>>,
    ctx: OnceLock<egui::Context>,
    hwnd: AtomicIsize,
    shutting_down: AtomicBool,
    /// Розмір області перегляду та піксельна щільність з останнього кадру.
    viewport: Mutex<Option<([f32; 2], f32)>>,
}

/// Конверт А6 (105 x 148 мм) у будь-якій орієнтації.
pub fn is_a6([w, h]: PageSize) -> bool {
    let mm = |pt: f32| pt * 25.4 / 72.0;
    (97.0..=115.0).contains(&mm(w.min(h))) && (140.0..=165.0).contains(&mm(w.max(h)))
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
            converter: converters::Service::start(),
            node: OnceLock::new(),
            entries: Mutex::default(),
            entries_changed: Condvar::new(),
            ui: Mutex::new(tx),
            ctx: OnceLock::new(),
            hwnd: AtomicIsize::new(0),
            shutting_down: AtomicBool::new(false),
            viewport: Mutex::new(None),
        });
        let weak = Arc::downgrade(&docs);
        let dir = config::exe_dir().unwrap_or_default();
        let dll = dir.join("pdfium.dll");
        let ocr_docs = weak.clone();
        let _ = docs.ocr.set(ocr_lasso::Service::start(dir, move |token, result| {
            if let Some(docs) = ocr_docs.upgrade() {
                docs.notify(UiMessage::Copied { token, result });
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

    pub fn ipc_status(&self) -> &'static str {
        self.node.get().map_or("вимкнено", |n| n.status())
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
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let id: DocId = {
            let mut entries = self.entries.lock().unwrap();
            if let Some(e) = entries.iter().find(|e| !e.closing && same_path(&e.current, &path)) {
                let id = e.id.clone();
                drop(entries);
                self.notify(UiMessage::Activate(id.clone()));
                return id;
            }
            let id: DocId = format!("{:08x}", RandomState::new().hash_one((now_ms(), std::process::id())) as u32).into();
            entries.push(Entry {
                id: id.clone(),
                path: path.clone(),
                current: path.clone(),
                converted: false,
                dirty: false,
                pages: Arc::new([]),
                ready: false,
                closing: false,
                printing: 0,
            });
            id
        };
        self.emit(json!({
            "event": "DOCUMENT_OPENING", "ts": now_ms(), "pid": std::process::id(),
            "doc_id": &*id, "path": path.to_string_lossy(),
        }));
        self.notify(UiMessage::Opening { id: id.clone(), path: path.clone() });
        self.engine().open(id.clone(), Input { path, temporary: false }, None);
        id
    }

    pub fn retry_with_password(&self, id: &DocId, password: String) {
        let path = self.entries.lock().unwrap().iter().find(|e| e.id == *id).map(|e| e.path.clone());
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
            e.path.clone()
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
        self.converter.convert(files, move |inputs| docs.engine().attach(id, token, inputs));
    }

    /// Результат - `UiMessage::Saved` або `UiMessage::SaveFailed`.
    pub fn save(&self, id: &DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping>) {
        let error = {
            let entries = self.entries.lock().unwrap();
            if entries.iter().any(|e| e.id != *id && same_path(&e.current, &target)) {
                Some("Цей файл відкрито в іншій вкладці. Оберіть іншу назву.")
            } else if !copy && entries.iter().any(|e| e.id == *id && e.printing > 0) {
                // Після збереження сторінки мають інші номери, а друк ще йде за старими.
                Some("Документ друкується. Збережіть його, щойно друк завершиться.")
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
            && self.entries.lock().unwrap().iter().any(|e| same_path(&e.current, &request.target));
        if busy {
            let outcome = shrink::Outcome::Failed("Цей файл зараз відкрито. Оберіть іншу назву.".into());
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
                docs.engine().draw(Drawing { doc: id.clone(), page: s.page, dc: s.dc, dpi: s.dpi, rect: s.rect })
            };
            let progress = |done, total| docs.notify(UiMessage::Printing { token, done, total });
            let result = printing::run(&title, &sheets, &options, &cancel, draw, progress);
            if result.is_ok() {
                docs.emit(printed_event(&id, &path, &options));
            }
            docs.notify(UiMessage::Printed { token, result });
            let close = {
                let mut entries = docs.entries.lock().unwrap();
                entries.iter_mut().find(|e| e.id == id).is_some_and(|e| {
                    e.printing -= 1;
                    e.printing == 0 && e.closing
                })
            };
            docs.entries_changed.notify_all();
            if close {
                docs.engine().close(id);
            }
        });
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

    pub fn load_text(&self, id: &DocId, page: Page) {
        self.engine().load_text(id.clone(), page);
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
                let result = ocr_lasso::join(parts, |_| Err("OCR недоступний.".into()));
                self.notify(UiMessage::Copied { token, result });
            }
            Some(ocr) if mode == Mode::Ai => match config::gemini_key() {
                Some(key) => ocr.recognize_with_ai(token, parts, Gemini { key, model: Settings::load().gemini_model }),
                None => {
                    let text = "Для ШІ-OCR додайте ключ Gemini в «Налаштування».".to_owned();
                    self.notify(UiMessage::Copied { token, result: Err(text) });
                }
            },
            Some(ocr) => ocr.recognize(token, parts, mode),
        }
    }

    /// Перша сторінка на екрані (`visible`) або готова у фоновій вкладці чи згорнутому вікні.
    pub fn mark_ready(&self, id: &str, visible: bool) {
        let mut entries = self.entries.lock().unwrap();
        let Some(e) = entries.iter_mut().find(|e| &*e.id == id && !e.ready && !e.closing) else { return };
        e.ready = true;
        // Під замком, щоб CLOSED не міг випередити READY.
        self.emit(json!({
            "event": "DOCUMENT_READY", "ts": now_ms(), "pid": std::process::id(),
            "hwnd": self.hwnd.load(Ordering::Relaxed), "doc_id": &*e.id, "path": e.path.to_string_lossy(),
            "pages": e.pages.len(), "is_a6": e.pages.first().copied().is_some_and(is_a6),
            "kep_verified": false, "has_report_page": false, "visible": visible,
        }));
    }

    fn on_engine_event(self: &Arc<Self>, event: EngineEvent) {
        match event {
            EngineEvent::Opened { id, info } => {
                let (pages, mut converted) = (info.sizes.clone(), false);
                if let Some(e) = self.entries.lock().unwrap().iter_mut().find(|e| e.id == id) {
                    e.pages = pages.clone();
                    converted = e.converted;
                }
                self.notify(UiMessage::Opened { id: id.clone(), info, converted });
                // Починаємо першу сторінку одразу, не чекаючи наступного кадру UI.
                let viewport = *self.viewport.lock().unwrap();
                if let Some((size, ppp)) = viewport {
                    self.set_wanted(vec![viewer::first_request(&id, pages, size, ppp)]);
                }
            }
            EngineEvent::OpenFailed {
                id,
                error: OpenError::Unsupported(FileKind::Image | FileKind::Docx | FileKind::LegacyWord),
            } => self.convert(id),
            EngineEvent::OpenFailed { id, error } => {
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
            EngineEvent::Text { id, page, text } => self.notify(UiMessage::Text { id, page, text }),
            EngineEvent::Extracted(extracted) => self.on_extracted(extracted),
            EngineEvent::Attached { id, token, sources, errors } => {
                self.notify(UiMessage::Attached { id, token, sources, errors });
            }
            EngineEvent::Stamp(reply) => self.notify(UiMessage::Stamp(reply)),
            EngineEvent::Saved { id, path, info, stamped } => {
                if let (Some(info), Some(e)) =
                    (&info, self.entries.lock().unwrap().iter_mut().find(|e| e.id == id))
                {
                    (e.pages, e.dirty, e.converted) = (info.sizes.clone(), false, false);
                    e.current = path.clone();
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
            EngineEvent::Shrinking { token, done, total } => self.notify(UiMessage::Shrinking { token, done, total }),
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
        self.activate();
        Ok(json!({"doc_id": &*id, "pid": std::process::id()}))
    }

    fn close_document(&self, doc_id: &str) -> bool {
        let dirty = self.entries.lock().unwrap().iter().find(|e| &*e.id == doc_id && e.dirty).map(|e| e.id.clone());
        if let Some(id) = dirty {
            // Чужа команда не має знищити правки: вирішує користувач.
            self.notify(UiMessage::CloseRequested(id));
            self.activate();
            return true;
        }
        self.close(doc_id)
    }

    fn activate(&self) {
        if let Some(h) = self.window() {
            unsafe {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindowAsync(h, SW_RESTORE);
                }
                let _ = SetForegroundWindow(h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_a6;

    #[test]
    fn a6_detection() {
        assert!(is_a6([297.6, 419.5]));
        assert!(is_a6([419.5, 297.6]));
        assert!(!is_a6([595.2, 841.9])); // A4
        assert!(!is_a6([419.5, 595.2])); // A5
        // Допуски з плану охоплюють і конверт C6 (114 x 162 мм).
        assert!(is_a6([323.1, 459.2]));
    }
}
