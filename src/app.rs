//! Головне вікно: вкладки, панель інструментів, рядок стану, діалоги.

use crate::{
    branding,
    context,
    compressor::dialog_ui::{self as shrink_ui, Dialog as ShrinkDialog},
    config::{self, DropMode, KepAutoSave, KepSettings, StampSettings, Settings, Theme, WindowGeometry, WindowMode},
    documents::{Documents, SignJob, UiMessage, is_a6, spawn_window},
    file_types,
    kep_crypto::{
        Summary, auto_pair, now,
        panel::{self as sign_ui, Panel as SignPanel},
    },
    look::{self, icons},
    modules::{Module, Modules},
    ocr_lasso::{Copied, Outcome},
    page_editor::{self, PageAction, Thumbs, ask},
    pdf_engine::{
        DocId, DocInfo, Isolation, Mode, OpenError, RenderRequest, Source,
        page_model::{Page, PageModel, Pages},
        shrink::{self, Goal},
        sniffer::FileKind,
        stamping::{StampReply, StampRequest},
    },
    printing::{
        Catalog, Failure,
        dialog_ui::{self as print_ui, Dialog as PrintDialog},
    },
    recent::{self, Recent},
    scanner::{
        self, Place, Profile, Scan, ScanSettings,
        panel::{self as scan_ui, Panel as ScanPanel},
    },
    search::{self, Search},
    start::{self, Start},
    stamps::{
        Slot, Stamping,
        panel::{self as stamp_ui, Draft as StampDraft, Panel as StampPanel, Subject},
    },
    threats::{self, Findings},
    updater::{Presence, Session, State as UpdateState, Updater},
    viewer::{self, Action, TextureCache, View, Zoom},
};
use kep_helper::{Failure as KepFailure, Status};
use eframe::egui::{self, Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText, Ui, ViewportCommand};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
};

enum TabState {
    Loading(&'static str),
    /// Окремий підпис, до якого треба вказати файл-оригінал. `ask` - ще не питали.
    OriginalNeeded { ask: bool },
    Password { input: String, wrong: bool, focus: bool },
    Failed(String),
    Open(Box<View>),
}

/// Перевірений підпис документа.
struct Kep {
    summary: Summary,
    /// Перша сторінка протоколу.
    report: Page,
}

struct Tab {
    id: DocId,
    path: PathBuf,
    file_size: u64,
    state: TabState,
    /// Перша сторінка намальована в попередньому кадрі, тобто вже на екрані.
    painted: bool,
    ready_sent: bool,
    thumbs: Thumbs,
    /// Відкрито Word або зображення: власного PDF-файлу ще немає.
    converted: bool,
    /// Файл має вбудований цифровий підпис.
    signed: bool,
    kep: Option<Kep>,
    /// Активний вміст документа і чи впізнав антивірус вірус.
    threat: Option<(Findings, bool)>,
    /// Чому підпис поруч із документом не перевірено.
    kep_note: Option<String>,
    saving: bool,
    close_after_save: bool,
    /// Користувач відмовився зберігати зміни.
    discard: bool,
    stamps: StampDraft,
    search: Search,
    /// Масштаб до розміщення штампів чи відмітки КЕП: тоді сторінку показано цілою.
    zoom_before: Option<Zoom>,
}

impl Tab {
    fn title(&self) -> String {
        self.path.file_name().unwrap_or(self.path.as_os_str()).to_string_lossy().into_owned()
    }

    fn view(&self) -> Option<&View> {
        match &self.state {
            TabState::Open(view) => Some(view),
            _ => None,
        }
    }

    /// Назва для PDF, якого ще немає на диску. Оригінал поруч із підписом перезаписувати не пропонуємо.
    fn save_name(&self) -> String {
        if self.kep.is_none() {
            return format!("{}.pdf", stem(&self.path));
        }
        let [plain, with_report] = auto_pair::report_names(&self.path);
        let path = if plain.exists() { with_report } else { plain };
        path.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    /// Місце першої сторінки протоколу в документі.
    fn report_page(&self) -> Option<usize> {
        let report = self.kep.as_ref()?.report;
        self.view()?.model().pages().iter().position(|p| p.is_same_sheet(&report))
    }

    fn is_dirty(&self) -> bool {
        !self.discard && self.view().is_some_and(|v| v.model().is_dirty())
    }
}

/// Питання, на яке користувач має відповісти.
enum Prompt {
    /// Закрити документ із незбереженими змінами.
    Unsaved(DocId),
    /// Що робити з файлами, кинутими на документ.
    Drop(Vec<PathBuf>),
    /// Збереження зламає вбудований цифровий підпис.
    Signed(DocId, PathBuf),
    /// Накладання штампів, яке потребує підтвердження: питання вже сформульовано.
    Stamp { id: DocId, target: PathBuf, stamping: Stamping, copy: bool, text: String },
}

enum ToastState {
    /// Дія ще триває.
    Working(&'static str),
    /// `table` - рядки й колонки, якщо скопійовано таблицю.
    Copied { text: String, table: Option<(usize, usize)> },
    Message(String),
    Printing { done: usize, total: usize, cancel: Arc<AtomicBool> },
}

/// Плашка біля курсора про результат дії.
struct Toast {
    token: u64,
    position: egui::Pos2,
    state: ToastState,
    /// Момент, після якого плашка зникає; `Working` чекає на результат.
    until: f64,
    /// Обведений фрагмент, який можна розпізнати інакше.
    retry: Option<(DocId, Pages, Source)>,
    skipped: usize,
}

/// Сканування, яке зараз триває.
struct Scanning {
    token: u64,
    cancel: Arc<AtomicBool>,
    name: String,
    pages: usize,
    /// Документ і аркуш, після якого стануть сторінки; без аркуша - в кінець.
    target: Option<(DocId, Option<Page>)>,
}

/// Скан, який рушій зараз під'єднує до документа.
struct NewScan {
    /// 0 - скан відкривається як новий документ.
    token: u64,
    id: DocId,
    after: Option<Page>,
    blank: BTreeSet<usize>,
    error: Option<String>,
}

/// Підсумок сканування над документом.
struct ScanNote {
    id: DocId,
    source: u32,
    added: usize,
    /// Пропущені порожні сторінки, які ще можна повернути.
    blank: BTreeSet<usize>,
    /// Місце для них, якщо інших сторінок скану немає.
    at: usize,
    error: Option<String>,
}

/// Документи, які повертаються після оновлення.
#[derive(Default)]
pub struct Restored {
    /// Документ і сторінка, на якій його лишили.
    pages: HashMap<DocId, usize>,
    active: Option<DocId>,
    error: Option<String>,
}

impl Restored {
    pub fn open(docs: &Documents, session: Session) -> Self {
        let mut restored = Self { error: session.error, ..Self::default() };
        for (i, (path, page)) in session.documents.into_iter().enumerate() {
            // Незбережений скан чи перенесений файл уже не відкрити.
            if path.is_file() {
                let id = docs.open(&path);
                restored.active.take_if(|_| i == session.active);
                restored.active.get_or_insert(id.clone());
                restored.pages.insert(id, page);
            }
        }
        restored
    }
}

pub struct App {
    docs: Arc<Documents>,
    messages: Receiver<UiMessage>,
    settings: Settings,
    cache: TextureCache,
    thumb_cache: TextureCache,
    tabs: Vec<Tab>,
    active: usize,
    window_title: String,
    page_input: Option<String>,
    show_settings: bool,
    settings_button: egui::Rect,
    thumbs_area: egui::Rect,
    prompt: Option<Prompt>,
    shrink: Option<ShrinkDialog>,
    print: Option<PrintDialog>,
    printers: Catalog,
    /// Вікно закриється, щойно вирішиться доля незбережених змін.
    closing_window: bool,
    /// Файли, що готуються до вставлення: документ і аркуш, після якого вони стануть.
    adding: HashMap<u64, (DocId, Option<Page>)>,
    notice: Option<String>,
    geometry: WindowGeometry,
    lasso_tool: bool,
    toast: Option<Toast>,
    last_token: u64,
    /// Введений у налаштуваннях ключ, ще не збережений.
    gemini_input: String,
    has_gemini_key: bool,
    stamps: StampPanel,
    signer: SignPanel,
    updating_authorities: bool,
    scanners: ScanPanel,
    modules: Modules,
    title_dark: Option<bool>,
    /// Ширина номера сторінки з масштабом.
    nav_width: f32,
    start: Start,
    recent: recent::List,
    /// Скільки байтів займає розпізнаний текст сканів, коли відкрито налаштування.
    stored_text: u64,
    /// Документ, для якого після відкриття потрібне вікно друку.
    print_when_open: Option<DocId>,
    scanning: Option<Scanning>,
    new_scan: Option<NewScan>,
    scan_note: Option<ScanNote>,
    updater: Updater,
    restored: Restored,
    /// Після закриття вікна запустити нову версію.
    restart: bool,
    /// Програма є в списку «Відкрити за допомогою».
    registered: bool,
}

const THUMB_CACHE_MB: usize = 48;
/// Замість номера вкладки: показано початковий екран, хоча документи можуть бути відкриті.
const HOME: usize = usize::MAX;

const fn ctrl(key: Key) -> KeyboardShortcut {
    KeyboardShortcut::new(Modifiers::CTRL, key)
}

impl App {
    pub fn new(
        ctx: &egui::Context,
        docs: Arc<Documents>,
        messages: Receiver<UiMessage>,
        settings: Settings,
        presence: Presence,
        mut restored: Restored,
    ) -> Self {
        look::setup(ctx, settings.theme);
        let repaint = ctx.clone();
        Self {
            docs,
            messages,
            cache: TextureCache::new(settings.texture_cache_mb),
            thumb_cache: TextureCache::new(THUMB_CACHE_MB),
            geometry: settings.window,
            stamps: StampPanel::new(&settings.stamps),
            signer: SignPanel::new(),
            updating_authorities: false,
            scanners: ScanPanel::default(),
            modules: Modules::default(),
            title_dark: None,
            nav_width: 280.0,
            start: Start::default(),
            stored_text: 0,
            recent: recent::List(if settings.remember_recent { recent::load() } else { Vec::new() }),
            print_when_open: None,
            scanning: None,
            new_scan: None,
            scan_note: None,
            updater: Updater::start(presence, move || repaint.request_repaint()),
            notice: restored.error.take().map(|e| format!("Оновлення не встановлено: {e}.")),
            restored,
            restart: false,
            registered: false,
            settings,
            tabs: Vec::new(),
            active: 0,
            window_title: String::new(),
            page_input: None,
            show_settings: false,
            settings_button: egui::Rect::NOTHING,
            thumbs_area: egui::Rect::NOTHING,
            prompt: None,
            shrink: None,
            print: None,
            printers: Catalog::default(),
            closing_window: false,
            adding: HashMap::new(),
            lasso_tool: false,
            toast: None,
            last_token: 0,
            gemini_input: String::new(),
            has_gemini_key: config::gemini_key().is_some(),
        }
    }

    fn tab_mut(&mut self, id: &DocId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == *id)
    }

    fn select(&mut self, index: usize) {
        self.active = index;
        // Панель підписання належить документу, для якого її відкрили.
        if self.signer.doc().is_some_and(|d| self.tabs.get(index).is_none_or(|t| t.id != *d)) {
            self.close_signer();
        }
        self.page_input = None;
    }

    fn process_messages(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.messages.try_recv() {
            match message {
                UiMessage::Opening { id, path } => self.push_loading(id, path),
                UiMessage::Activate(id) => {
                    if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                        self.select(i);
                    }
                }
                UiMessage::Converting(id) => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.state = TabState::Loading("Перетворення на PDF...");
                    }
                }
                UiMessage::Opened { id, info, converted } => {
                    let page = self.restored.pages.remove(&id);
                    if let Some(tab) = self.tab_mut(&id) {
                        (tab.file_size, tab.signed, tab.converted) = (info.file_size, info.signed, converted);
                        let mut view = View::new(info.sizes);
                        if let Some(page) = page {
                            view.go_to(page.min(view.page_count() - 1));
                        }
                        tab.state = TabState::Open(Box::new(view));
                    }
                    self.remember(&id, None);
                    if let Some(scan) = self.new_scan.take_if(|s| s.token == 0 && s.id == id) {
                        self.scan_opened(ctx, scan);
                    }
                    self.print_if_asked(ctx, &id);
                }
                UiMessage::Checking(id) => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.state = TabState::Loading("Перевірка КЕП...");
                    }
                }
                UiMessage::OriginalNeeded(id) => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.state = TabState::OriginalNeeded { ask: true };
                    }
                }
                UiMessage::Report { id, sources, summary } => self.show_report(ctx, &id, sources, summary),
                UiMessage::KepNote { id, text } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.kep_note = Some(text);
                    }
                }
                UiMessage::Suspicious { id, findings, malware } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.threat = Some((findings, malware));
                    }
                }
                UiMessage::Cleaned(Ok(path)) => {
                    self.show_message(ctx, "Безпечну копію збережено й відкрито.", 5.0);
                    self.open_paths(vec![path]);
                }
                UiMessage::Cleaned(Err(e)) => self.show_message(ctx, &e, 12.0),
                UiMessage::KeyAliases(names) => self.signer.set_aliases(names),
                UiMessage::KeyDevices(devices) => self.signer.set_devices(devices),
                UiMessage::KeyOpened(result) => self.key_opened(ctx, result),
                UiMessage::Signed(result) => self.finish_signing(ctx, result),
                UiMessage::AuthoritiesUpdated(result) => {
                    self.updating_authorities = false;
                    let text = result.err().unwrap_or_else(|| "Сертифікати надавачів оновлено.".into());
                    self.show_message(ctx, &text, 5.0);
                }
                UiMessage::Scanners { driver, result } => self.scanners.found(driver, result),
                UiMessage::Scanning { token, pages } => {
                    if let Some(scanning) = self.scanning.as_mut().filter(|s| s.token == token) {
                        scanning.pages = pages;
                    }
                }
                UiMessage::Scanned { token, result } => self.finish_scan(ctx, token, result),
                UiMessage::ModuleProgress { module, done, total } => self.modules.progress(module, done, total),
                UiMessage::ModuleInstalled { module, result } => {
                    let scanners = module == Module::Scan && result.is_ok();
                    self.modules.finished(module, result);
                    let answers = if scanners { self.scanners.module_installed() } else { Vec::new() };
                    self.scan_answers(ctx, answers);
                }
                UiMessage::Attached { id, token, sources, errors } if self.new_scan.as_ref().is_some_and(|s| s.token == token) => {
                    if let Some(scan) = self.new_scan.take() {
                        self.scan_attached(ctx, &id, scan, sources, errors);
                    }
                }
                UiMessage::Attached { id, token, sources, errors } => self.finish_adding(ctx, &id, token, sources, errors),
                UiMessage::Saved { id, path, info, stamped } => self.finish_save(ctx, &id, path, info, stamped),
                UiMessage::Stamp(reply) => self.receive_stamp(ctx, reply),
                UiMessage::SaveFailed { id, error } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        (tab.saving, tab.close_after_save) = (false, false);
                    }
                    self.closing_window = false;
                    self.show_message(ctx, &error, 12.0);
                }
                UiMessage::CloseRequested(id) => {
                    if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                        self.request_close(i);
                    }
                }
                UiMessage::OpenFailed { id, error } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.state = match error {
                            OpenError::Password { wrong } => {
                                TabState::Password { input: String::new(), wrong, focus: true }
                            }
                            OpenError::Unsupported(_) if threats::is_program(&tab.path) => TabState::Failed(PROGRAM.into()),
                            OpenError::Unsupported(kind) => TabState::Failed(unsupported_text(kind).into()),
                            OpenError::Failed(text) => TabState::Failed(text),
                        };
                    }
                }
                UiMessage::Closed(id) => self.remove_tab(&id),
                UiMessage::Text { id, page, text } => {
                    if let Some(Tab { state: TabState::Open(view), .. }) = self.tab_mut(&id)
                        // Сторінку могли встигнути переставити або повернути.
                        && let Some(at) = view.model().pages().iter().position(|p| *p == page)
                    {
                        view.selection.set_text(at, text);
                    }
                }
                UiMessage::Searchable { id, page, token, text, scan, known } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.search.page_read(page, token, text, scan, known);
                    }
                }
                UiMessage::Recognized { id, page, token, result } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.search.recognized(page, token, result);
                    }
                }
                UiMessage::Context(outcome) => {
                    let (context::Outcome::Query { doc, .. } | context::Outcome::Page { doc, .. } | context::Outcome::Failed { doc, .. }) = &outcome;
                    if let Some(tab) = self.tab_mut(&doc.clone()) {
                        tab.search.compared(outcome);
                    }
                }
                UiMessage::Shrinking { token, progress } => {
                    if let Some(dialog) = &mut self.shrink {
                        dialog.progress(token, progress);
                    }
                }
                UiMessage::Shrunk { token, outcome } => self.finish_shrink(ctx, token, outcome),
                UiMessage::Printing { token, done, total } => {
                    if let Some(toast) = self.toast.as_mut().filter(|t| t.token == token)
                        && let ToastState::Printing { done: d, total: t, .. } = &mut toast.state
                    {
                        (*d, *t) = (done, total);
                    }
                }
                UiMessage::Printed { token, result } => {
                    self.toast.take_if(|t| t.token == token);
                    match result {
                        Ok(()) => self.show_message(ctx, "Надіслано на друк.", 3.0),
                        Err(Failure::Cancelled) => self.show_message(ctx, "Друк скасовано.", 3.0),
                        Err(Failure::Failed(e)) => self.show_message(ctx, &e, 12.0),
                    }
                }
                UiMessage::Skipped { token, pages } => {
                    if let Some(toast) = self.toast.as_mut().filter(|t| t.token == token) {
                        toast.skipped = pages;
                    }
                }
                UiMessage::Copied { token, result } => self.finish_copy(ctx, token, result),
                UiMessage::Rendered(image) => {
                    let id = image.request.doc.clone();
                    let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { continue };
                    let first = !image.request.thumb && tab.view().is_some_and(|v| v.page(0) == image.request.page);
                    let cache = if image.request.thumb { &mut self.thumb_cache } else { &mut self.cache };
                    cache.insert(ctx, image);
                    let hidden = self.docs.is_minimized() || self.tabs.get(self.active).is_none_or(|t| t.id != id);
                    if first && hidden {
                        self.mark_ready(&id, false);
                    }
                }
            }
        }
        if let Some(i) = self.restored.active.as_ref().and_then(|id| self.tabs.iter().position(|t| t.id == *id)) {
            self.restored.active = None;
            self.select(i);
        }
    }

    /// Закриває вікно, щоб відкрити його вже в новій версії. Про незбережені зміни спитає `guard_window`.
    fn restart_updated(&mut self) {
        if self.scanning.is_some() || self.new_scan.is_some() {
            self.notice = Some("Дочекайтеся кінця сканування або скасуйте його.".into());
        } else if self.updater.is_only_window() {
            (self.restart, self.closing_window) = (true, true);
        } else {
            self.notice = Some("Закрийте інші вікна програми. Оновлення встановиться, коли закриється останнє.".into());
        }
    }

    fn session(&self) -> Session {
        // Файл, який не відкрився, після оновлення знову просити не треба.
        let open = || self.tabs.iter().enumerate().filter_map(|(i, t)| Some((i, t, t.view()?)));
        Session {
            documents: open().map(|(_, t, v)| (t.path.clone(), v.current_page())).collect(),
            active: open().position(|(i, ..)| i == self.active).unwrap_or(0),
            error: None,
        }
    }

    /// Запускає отримання тексту й показує плашку. Попереднє копіювання скасовується.
    fn start_copy(&mut self, ctx: &egui::Context, id: DocId, source: Source, mode: Mode, position: Option<egui::Pos2>) {
        let Some(view) = self.tab_mut(&id).and_then(|t| t.view()) else { return };
        let pages = view.model().pages().clone();
        self.last_token += 1;
        let position = position.or_else(|| ctx.pointer_latest_pos()).unwrap_or(ctx.content_rect().center());
        let retry = matches!(source, Source::Area { .. }).then(|| (id.clone(), pages.clone(), source.clone()));
        let state = ToastState::Working(match mode {
            Mode::Ai => "Розпізнавання через Gemini...",
            Mode::Table => "Розпізнавання таблиці...",
            _ => "Отримання тексту...",
        });
        self.toast = Some(Toast { token: self.last_token, position, state, until: f64::MAX, retry, skipped: 0 });
        self.docs.extract(&id, pages, source, self.last_token, mode);
    }

    fn finish_copy(&mut self, ctx: &egui::Context, token: u64, result: Outcome) {
        let Some(toast) = self.toast.as_mut().filter(|t| t.token == token) else { return };
        let now = ctx.input(|i| i.time);
        (toast.state, toast.until) = match result {
            Ok(Copied { text, .. }) if text.is_empty() => {
                (ToastState::Message("Тексту не знайдено. Буфер обміну не змінено.".into()), now + 4.0)
            }
            Ok(Copied { text, table: Some(table) }) => {
                // Word бере HTML, а «Блокнот» - текст із табуляціями.
                match arboard::Clipboard::new().and_then(|mut c| c.set_html(table.html, Some(text.clone()))) {
                    Ok(()) => (ToastState::Copied { text, table: Some((table.rows, table.cols)) }, now + 4.0),
                    Err(e) => (ToastState::Message(format!("Не вдалося скопіювати таблицю: {e}")), now + 6.0),
                }
            }
            Ok(Copied { text, table: None }) => {
                ctx.copy_text(text.clone());
                let time = if toast.skipped > 0 { 6.0 } else { 2.5 };
                (ToastState::Copied { text, table: None }, now + time)
            }
            Err(e) => (ToastState::Message(e), now + 6.0),
        };
    }

    fn show_message(&mut self, ctx: &egui::Context, text: &str, seconds: f64) {
        self.last_token += 1;
        let (position, now) = (ctx.pointer_latest_pos().unwrap_or(ctx.content_rect().center()), ctx.input(|i| i.time));
        let state = ToastState::Message(text.into());
        self.toast = Some(Toast { token: self.last_token, position, state, until: now + seconds, retry: None, skipped: 0 });
    }

    fn copy_selection(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let TabState::Open(view) = &tab.state else { return };
        if let Some((from, to)) = view.selection.range() {
            self.start_copy(ctx, tab.id.clone(), Source::Range { from, to }, Mode::Text, None);
        }
    }

    fn view_actions(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        let (id, actions) = (tab.id.clone(), std::mem::take(&mut view.actions));
        for action in actions {
            match action {
                Action::LoadText(page) => {
                    if let Some(page) = self.view_mut().map(|v| v.page(page)) {
                        self.docs.load_text(&id, page);
                    }
                }
                Action::StampMoved { at, .. } if self.signer.doc().is_some() => {
                    let page = self.signer.badge_page();
                    if let Some(size) = page.and_then(|p| Some(self.view_mut()?.page_size(p))) {
                        self.signer.drag(size, at);
                    }
                }
                Action::StampMoved { id, at } => {
                    if let Some(Tab { state: TabState::Open(view), stamps, .. }) = self.tabs.get_mut(self.active) {
                        StampPanel::drag(stamps, view.page_size(0), id, at);
                    }
                }
                Action::LassoStarted => self.docs.warm_ocr(),
                Action::Lasso { page, rect, ai } => {
                    let mode = if ai { Mode::Ai } else { Mode::Auto };
                    self.start_copy(ctx, id.clone(), Source::Area { page, rect }, mode, None);
                }
                Action::NoText => self.show_message(
                    ctx,
                    "На цій сторінці немає тексту для виділення.\nОбведіть фрагмент правою кнопкою миші.",
                    4.0,
                ),
            }
        }
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &mut self.toast else { return };
        let now = ctx.input(|i| i.time);
        if now >= toast.until {
            self.toast = None;
            return;
        }
        let mut again = None;
        let area = egui::Area::new(egui::Id::unique("copy-toast"))
            .order(egui::Order::Tooltip)
            .fixed_pos(toast.position + egui::vec2(12.0, 16.0))
            .constrain(true);
        let response = area.show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(320.0);
                match &toast.state {
                    ToastState::Working(text) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(*text);
                        });
                    }
                    ToastState::Copied { text, table } => {
                        match table {
                            Some((rows, cols)) => {
                                ui.label(format!("Скопійовано таблицю {rows} × {cols}. Вставте її у Word: Ctrl+V."))
                            }
                            None => ui.label(format!("Скопійовано: «{}»", preview(text))),
                        };
                        if toast.retry.is_some() {
                            ui.horizontal(|ui| {
                                let other = if table.is_some() {
                                    ("Текст", "Скопіювати цей фрагмент звичайним текстом", Mode::Text)
                                } else {
                                    ("Таблиця", "Скопіювати цей фрагмент таблицею для Word", Mode::Table)
                                };
                                let ai = ("ШІ", "Розпізнати цей фрагмент через Gemini (буде надіслано в Google)", Mode::Ai);
                                for (name, hint, mode) in [other, ai] {
                                    if ui.small_button(name).on_hover_text(hint).clicked() {
                                        again = Some(mode);
                                    }
                                }
                            });
                        }
                        if toast.skipped > 0 {
                            let text = format!("Не розпізнано сторінок із пошкодженим шрифтом: {}", toast.skipped);
                            ui.colored_label(ui.visuals().warn_fg_color, text);
                        }
                    }
                    ToastState::Message(text) => {
                        ui.label(text);
                    }
                    ToastState::Printing { done, total, cancel } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(match total {
                                0 => "Підготовка до друку...".into(),
                                _ => format!("Друк: сторінка {} з {total}", (done + 1).min(*total)),
                            });
                            if ui.small_button("Скасувати").clicked() {
                                cancel.store(true, Ordering::Relaxed);
                            }
                        });
                    }
                }
            });
        });
        if toast.until < f64::MAX {
            // Поки курсор на плашці, вона не зникає.
            if response.response.contains_pointer() {
                toast.until = toast.until.max(now + 1.0);
            }
            ctx.request_repaint_after(std::time::Duration::from_secs_f64((toast.until - now).max(0.02)));
        }
        if let Some(mode) = again
            && let Some((id, _, source)) = toast.retry.take_if(|(id, pages, _)| {
                // Після перестановки сторінок місце фрагмента вже інше.
                self.tabs.iter().any(|t| t.id == *id && t.view().is_some_and(|v| v.model().pages() == pages))
            })
        {
            let position = toast.position;
            self.start_copy(ctx, id, source, mode, Some(position));
        }
    }

    fn mark_ready(&mut self, id: &DocId, visible: bool) {
        let docs = self.docs.clone();
        if let Some(tab) = self.tab_mut(id).filter(|t| !t.ready_sent) {
            tab.ready_sent = true;
            docs.mark_ready(id, visible);
        }
    }

    fn remove_tab(&mut self, id: &DocId) {
        let Some(i) = self.tabs.iter().position(|t| t.id == *id) else { return };
        self.scan_note.take_if(|n| n.id == *id);
        self.tabs.remove(i);
        self.cache.forget(id);
        self.thumb_cache.forget(id);
        self.prompt.take_if(|p| matches!(p, Prompt::Unsaved(i) | Prompt::Signed(i, _) if i == id));
        self.shrink.take_if(|d| d.doc == *id);
        self.print.take_if(|d| d.doc == *id);
        if self.signer.doc() == Some(id) {
            self.close_signer();
        }
        let active = after_close(self.active, i, self.tabs.len());
        if active != self.active {
            self.select(active);
        }
        self.page_input = None;
        if self.tabs.is_empty() && self.settings.window_mode == WindowMode::SeparateWindows {
            self.docs.request_window_close();
        }
    }

    /// Закриває вкладку, спершу спитавши про незбережені зміни.
    fn request_close(&mut self, index: usize) {
        let Some(tab) = self.tabs.get_mut(index) else { return };
        if tab.saving {
            tab.close_after_save = true;
        } else if tab.is_dirty() {
            self.prompt = Some(Prompt::Unsaved(tab.id.clone()));
            self.select(index);
        } else {
            self.close_tab(index);
        }
    }

    fn close_tab(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else { return };
        let id = tab.id.clone();
        // Документа, який не відкрився, рушій уже не тримає.
        if !self.docs.close(&id) {
            self.remove_tab(&id);
        }
    }

    fn open_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        // Вкладка з'явиться лише після обробки черги повідомлень, тому рахуємо самі.
        let mut empty = self.tabs.is_empty();
        for path in paths {
            if self.settings.window_mode == WindowMode::SeparateWindows && !empty {
                if let Err(e) = spawn_window(&path) {
                    self.notice = Some(format!("Не вдалося відкрити нове вікно: {e}"));
                }
            } else {
                self.docs.open(&path);
                empty = false;
            }
        }
    }

    fn push_loading(&mut self, id: DocId, path: PathBuf) {
        self.tabs.push(Tab {
            id,
            path,
            file_size: 0,
            state: TabState::Loading("Відкриття..."),
            painted: false,
            ready_sent: false,
            thumbs: Thumbs::default(),
            converted: false,
            signed: false,
            kep: None,
            threat: None,
            kep_note: None,
            saving: false,
            close_after_save: false,
            discard: false,
            stamps: StampDraft::default(),
            search: Search::default(),
            zoom_before: None,
        });
        self.select(self.tabs.len() - 1);
    }

    fn open_dialog(&mut self, frame: &eframe::Frame) {
        let picked = pick_files(frame, "Відкрити документ");
        self.open_paths(picked);
    }

    /// Змінює сторінки активного документа. `None` - зараз не можна.
    fn edit<R>(&mut self, change: impl FnOnce(&mut PageModel, &mut Thumbs) -> R) -> Option<R> {
        let tab = self.tabs.get_mut(self.active).filter(|t| !t.saving)?;
        let TabState::Open(view) = &mut tab.state else { return None };
        let result = view.edit(|model| change(model, &mut tab.thumbs));
        self.docs.set_pages(&tab.id, view.model().sizes(), view.model().is_dirty());
        self.page_input = None;
        Some(result)
    }

    fn page_action(&mut self, ctx: &egui::Context, frame: &eframe::Frame, action: PageAction) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(view) = tab.view() else { return };
        let targets = tab.thumbs.targets(view.current_page());
        match action {
            PageAction::GoTo(page) => {
                if let Some(view) = self.view_mut() {
                    view.go_to(page);
                }
            }
            PageAction::Rotate(turns) => {
                self.edit(|m, _| m.rotate(&targets, turns));
            }
            PageAction::Delete => {
                let deleted = self.edit(|m, thumbs| {
                    let done = m.delete(&targets);
                    if done {
                        thumbs.clear();
                    }
                    done
                });
                if deleted == Some(false) {
                    self.show_message(ctx, "У документі має лишитися хоча б одна сторінка.", 4.0);
                }
            }
            PageAction::MoveTo(gap) => {
                self.edit(|m, thumbs| {
                    let moved = m.move_to(&targets, gap);
                    thumbs.select(moved);
                });
            }
            PageAction::Undo | PageAction::Redo => {
                self.edit(|m, thumbs| {
                    if if action == PageAction::Undo { m.undo() } else { m.redo() } {
                        thumbs.clear();
                    }
                });
            }
            PageAction::AddFiles => {
                let gap = targets.last().map_or(0, |p| p + 1);
                let files = pick_files(frame, "Додати файли");
                self.add_files(ctx, gap, files);
            }
            PageAction::Extract => {
                let pages: Pages = targets.iter().map(|i| view.page(*i)).collect();
                let numbers = match (targets.first(), targets.last()) {
                    (Some(a), Some(b)) if a < b => format!("{}-{}", a + 1, b + 1),
                    (Some(a), _) => (a + 1).to_string(),
                    _ => return,
                };
                let name = format!("{} (стор. {numbers}).pdf", stem(&tab.path));
                let id = tab.id.clone();
                if let Some(target) = pick_target(frame, "Зберегти вибрані сторінки", &tab.path, &name) {
                    self.start_working(ctx, "Збереження сторінок...");
                    self.docs.save(&id, pages, target, true, None);
                }
            }
        }
    }

    fn start_working(&mut self, ctx: &egui::Context, text: &'static str) {
        self.show_message(ctx, "", f64::MAX);
        if let Some(toast) = &mut self.toast {
            toast.state = ToastState::Working(text);
        }
    }

    /// Вставляє файли в проміжок перед сторінкою `gap`.
    fn add_files(&mut self, ctx: &egui::Context, gap: usize, files: Vec<PathBuf>) {
        let Some(tab) = self.tabs.get(self.active).filter(|_| !files.is_empty()) else { return };
        let Some(view) = tab.view() else { return };
        // Поки файли перетворюються, сторінки можуть переставити, тому запам'ятовуємо аркуш, а не номер.
        let after = gap.checked_sub(1).map(|i| view.page(i.min(view.page_count() - 1)));
        let id = tab.id.clone();
        self.start_working(ctx, "Додавання файлів...");
        self.adding.insert(self.last_token, (id.clone(), after));
        self.docs.attach(&id, files, self.last_token);
    }

    fn finish_adding(
        &mut self,
        ctx: &egui::Context,
        id: &DocId,
        token: u64,
        sources: Vec<(u32, Arc<[[f32; 2]]>)>,
        errors: Vec<String>,
    ) {
        self.toast.take_if(|t| t.token == token);
        let Some((_, after)) = self.adding.remove(&token) else { return };
        if !errors.is_empty() {
            self.show_message(ctx, &format!("Не вдалося додати:\n{}", errors.join("\n")), 12.0);
        }
        let Some(tab) = self.tab_mut(id).filter(|_| !sources.is_empty()) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        let new = view.edit(|m| {
            let at = after.map_or(0, |a| m.pages().iter().position(|p| p.is_same_sheet(&a)).map_or(m.pages().len(), |i| i + 1));
            m.insert(at, sources)
        });
        view.go_to(new.start);
        let sizes = view.model().sizes();
        tab.thumbs.select(new);
        self.docs.set_pages(id, sizes, true);
    }

    /// Запускає сканування за профілем; сторінки підуть у відкритий документ або в новий.
    fn start_scan(&mut self, ctx: &egui::Context, profile: &Profile, place: Place) {
        if self.scanning.is_some() {
            return self.show_message(ctx, "Сканування вже триває.", 3.0);
        }
        let target = self.tabs.get(self.active).filter(|t| place != Place::NewDocument && !t.saving).and_then(|t| {
            let view = t.view()?;
            Some((t.id.clone(), (place == Place::AfterCurrent).then(|| view.page(view.current_page()))))
        });
        self.last_token += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.docs.scan(profile.clone(), self.settings.scan.blank_limit, self.last_token, cancel.clone());
        let name = scanner::titles(std::slice::from_ref(profile)).remove(0);
        self.scanning = Some(Scanning { token: self.last_token, cancel, name, pages: 0, target });
        self.scan_note = None;
    }

    /// Сканує кнопкою з номером `index`; якщо сканера ще не вибрано - пропонує вибрати.
    fn scan_with(&mut self, ctx: &egui::Context, index: usize) {
        match self.settings.scan.profiles.get(index).filter(|p| !p.device.is_empty()).cloned() {
            Some(profile) => self.start_scan(ctx, &profile, profile.place),
            None => self.open_scanners(ctx, index),
        }
    }

    fn open_scanners(&mut self, ctx: &egui::Context, index: usize) {
        // Профілі могли змінити в іншому вікні.
        self.settings.scan = Settings::load().scan;
        self.modules.refresh();
        let answers = self.scanners.show_up(index);
        self.scan_answers(ctx, answers);
    }

    fn scan_answers(&mut self, ctx: &egui::Context, answers: Vec<scan_ui::Answer>) {
        for answer in answers {
            match answer {
                scan_ui::Answer::Search(drivers) => self.docs.find_scanners(drivers),
                scan_ui::Answer::Install(order) => self.docs.install_module(order),
                scan_ui::Answer::Scan(profile) => self.start_scan(ctx, &profile, profile.place),
                scan_ui::Answer::Settings(new) => self.change_scan_settings(new),
            }
        }
    }

    fn change_scan_settings(&mut self, new: ScanSettings) {
        self.settings.scan = new.clone();
        if let Err(e) = Settings::update(|s| s.scan = new) {
            self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
        }
    }

    fn finish_scan(&mut self, ctx: &egui::Context, token: u64, result: Result<Option<Scan>, String>) {
        let Some(scanning) = self.scanning.take_if(|s| s.token == token) else { return };
        let scan = match result {
            Ok(Some(scan)) => scan,
            Ok(None) => return self.show_message(ctx, "Сканування скасовано.", 3.0),
            Err(e) => return self.show_message(ctx, &e, 15.0),
        };
        // Документ могли закрити або саме зберігають: тоді скан стає новим документом, але не губиться.
        let target = scanning.target.filter(|(id, _)| self.tabs.iter().any(|t| t.id == *id && !t.saving && t.view().is_some()));
        let new = |token, id, after| NewScan { token, id, after, blank: scan.blank, error: scan.error };
        self.new_scan = Some(match target {
            Some((id, after)) => {
                self.docs.attach_scan(&id, scan.pdf, token);
                new(token, id, after)
            }
            None => new(0, self.docs.open_scan(scan.pdf, &scan_path()), None),
        });
    }

    fn scan_attached(
        &mut self,
        ctx: &egui::Context,
        id: &DocId,
        scan: NewScan,
        sources: Vec<(u32, Arc<[[f32; 2]]>)>,
        errors: Vec<String>,
    ) {
        let Some((source, sizes)) = sources.into_iter().next() else {
            return self.show_message(ctx, &format!("Не вдалося додати скан:\n{}", errors.join("\n")), 15.0);
        };
        let Some(tab) = self.tab_mut(id) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        let (new, at) = view.edit(|m| {
            let end = m.pages().len();
            let at = scan.after.and_then(|a| m.pages().iter().position(|p| p.is_same_sheet(&a))).map_or(end, |i| i + 1);
            (m.insert_scan(at, source, sizes, &scan.blank), at)
        });
        let added = new.len();
        if added > 0 {
            view.go_to(new.start);
            tab.thumbs.select(new);
        }
        let (sizes, dirty) = (view.model().sizes(), view.model().is_dirty());
        self.docs.set_pages(id, sizes, dirty);
        self.report_scan(ctx, ScanNote { id: id.clone(), source, added, blank: scan.blank, at, error: scan.error });
    }

    /// Скан відкрито як новий документ: файлу на диску ще немає, тому він одразу «змінений».
    fn scan_opened(&mut self, ctx: &egui::Context, scan: NewScan) {
        let Some(tab) = self.tab_mut(&scan.id) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        let count = view.page_count();
        // Документ без жодної сторінки неможливий: повністю порожній скан лишається як є.
        let blank = if scan.blank.len() < count { scan.blank } else { BTreeSet::new() };
        view.edit(|m| {
            m.mark_unsaved();
            m.delete(&blank)
        });
        let (added, sizes) = (view.page_count(), view.model().sizes());
        self.docs.set_pages(&scan.id, sizes, true);
        self.report_scan(ctx, ScanNote { id: scan.id, source: 0, added, blank, at: 0, error: scan.error });
    }

    fn report_scan(&mut self, ctx: &egui::Context, note: ScanNote) {
        if note.blank.is_empty() && note.error.is_none() {
            return self.show_message(ctx, &format!("Відскановано сторінок: {}", note.added), 3.0);
        }
        self.scan_note = Some(note);
    }

    /// Хід сканування і його підсумок.
    fn scan_banner(&mut self, ui: &mut Ui) {
        let show = |ui: &mut Ui, name: &'static str, warn: bool, text: String, buttons: &[&str]| {
            let mut clicked = None;
            let c = look::colors(ui);
            let (tint, icon) = if warn { (c.warn, icons::WARN) } else { (c.info, icons::SCAN) };
            look::banner(ui, name, tint, icon, &text, |ui| {
                for (i, button) in buttons.iter().enumerate() {
                    let pressed = if button.is_empty() { look::close(ui, tint.text, "Сховати") } else { ui.button(*button) };
                    if pressed.clicked() {
                        clicked = Some(i);
                    }
                }
            });
            clicked
        };
        if let Some(scanning) = &self.scanning {
            let stopping = scanning.cancel.load(Ordering::Relaxed);
            let text = match scanning.pages {
                _ if stopping => "Сканування зупиняється...".into(),
                0 => format!("{}: сканування...", scanning.name),
                n => format!("{}: відскановано сторінок: {n}", scanning.name),
            };
            if show(ui, "scanning", false, text, if stopping { &[] } else { &["Скасувати"] }).is_some() {
                scanning.cancel.store(true, Ordering::Relaxed);
            }
        }
        let active = self.tabs.get(self.active).map(|t| &t.id);
        let Some(note) = self.scan_note.as_ref().filter(|n| Some(&n.id) == active) else { return };
        let mut text = format!("Відскановано сторінок: {}.", note.added);
        if !note.blank.is_empty() {
            text += &format!(" Пропущено порожніх: {}.", note.blank.len());
        }
        if let Some(e) = &note.error {
            text = format!("{e} {text}");
        }
        // Порожня назва - хрестик.
        let buttons: &[&str] = if note.blank.is_empty() { &[""] } else { &["", "Повернути пропущені"] };
        let clicked = show(ui, "scan-note", note.error.is_some(), text, buttons);
        if clicked == Some(1)
            && let Some(note) = self.scan_note.take()
        {
            self.edit(|m, thumbs| {
                thumbs.clear();
                m.restore(note.source, &note.blank, note.at)
            });
        } else if clicked.is_some() {
            self.scan_note = None;
        }
    }

    /// Кнопки швидкого сканування: по одній на кожен профіль, у кутку - меню.
    fn scan_buttons(&mut self, ui: &mut Ui, compact: bool) {
        let profiles = self.settings.scan.profiles.clone();
        let free = self.scanning.is_none();
        for (i, (profile, title)) in profiles.iter().zip(scanner::titles(&profiles)).enumerate() {
            let ready = !profile.device.is_empty();
            let key = if i == 0 { " (F9)" } else { "" };
            let hint = if ready {
                format!("Сканувати{key}: {}, {}", profile.device, profile.driver.label())
            } else {
                "Вибрати сканер для цієї кнопки".into()
            };
            let button = ui.add_enabled_ui(free, |ui| look::rail(ui, icons::SCAN, &title, compact, false)).inner.on_hover_text(hint);
            let corner = egui::Rect::from_min_size(button.rect.right_top() - egui::vec2(24.0, 0.0), egui::vec2(24.0, 24.0));
            let more = ui.interact(corner, button.id.with("more"), egui::Sense::click()).on_hover_text("Куди сканувати, налаштування");
            more.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Меню сканера"));
            let c = look::colors(ui);
            if !compact || button.contains_pointer() || more.hovered() {
                if more.hovered() {
                    ui.painter().rect_filled(corner.shrink(2.0), 6, c.line);
                }
                look::icon(ui.painter(), corner.center(), 13.0, icons::DOWN, c.weak);
            }
            if button.clicked() && !more.clicked() {
                self.scan_with(ui.ctx(), i);
            }
            let menu = |ui: &mut Ui| {
                let places = [
                    (Place::End, "Додати в кінець документа"),
                    (Place::AfterCurrent, "Вставити після поточної сторінки"),
                    (Place::NewDocument, "Сканувати в новий документ"),
                ];
                for (place, text) in places {
                    if ui.add_enabled(free && ready, egui::Button::new(text)).clicked() {
                        self.start_scan(ui.ctx(), profile, place);
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Налаштувати...").clicked() {
                    self.open_scanners(ui.ctx(), i);
                    ui.close();
                }
            };
            egui::Popup::menu(&more).show(menu);
        }
        if profiles.is_empty() && look::rail(ui, icons::SCAN, "Сканувати", compact, false).clicked() {
            self.open_scanners(ui.ctx(), 0);
        }
    }

    /// `Ctrl+S`: у власний файл, а для Word і зображень - у новий PDF.
    fn save(&mut self, ctx: &egui::Context, frame: &eframe::Frame, index: usize, choose: bool) -> bool {
        let Some(tab) = self.tabs.get(index).filter(|t| !t.saving && t.view().is_some()) else { return false };
        let target = if choose || tab.converted {
            let name = tab.save_name();
            pick_target(frame, "Зберегти як", &tab.path, &name)
        } else if tab.is_dirty() {
            Some(tab.path.clone())
        } else {
            return false;
        };
        let (id, breaks_signature) = (tab.id.clone(), tab.signed && tab.is_dirty());
        match target {
            Some(target) if breaks_signature => self.prompt = Some(Prompt::Signed(id, target)),
            Some(target) => self.start_save(ctx, &id, target),
            None => return false,
        }
        true
    }

    fn start_save(&mut self, ctx: &egui::Context, id: &DocId, target: PathBuf) {
        let Some(tab) = self.tab_mut(id) else { return };
        let Some(pages) = tab.view().map(|v| v.model().pages().clone()) else { return };
        tab.saving = true;
        // Файли, які ще готуються, вже не потраплять у цей документ під старими номерами.
        self.start_working(ctx, "Збереження...");
        self.docs.save(id, pages, target, false, None);
    }

    /// Відкриває панель штампів із курсором у полі номера.
    fn open_stamps(&mut self) {
        if self.view_mut().is_none() {
            return;
        }
        self.close_signer();
        self.close_search();
        let docs = &self.docs;
        self.stamps.show_up(&mut |r| docs.stamp(r));
    }

    /// Макет штампів для поточного документа.
    fn layout_stamps(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        view.overlays.clear();
        // Штампи стоять угорі й унизу першої сторінки, відмітка КЕП - де завгодно: показуємо всю сторінку.
        let badge = self.signer.badge_page().filter(|_| self.signer.doc() == Some(&tab.id));
        let whole = badge.or(self.stamps.open.then_some(0));
        match (tab.zoom_before, whole) {
            (None, Some(page)) => {
                view.go_to(page);
                tab.zoom_before = Some(std::mem::replace(&mut view.zoom, Zoom::FitPage));
            }
            (Some(zoom), None) => {
                if view.zoom == Zoom::FitPage {
                    view.zoom = zoom;
                }
                tab.zoom_before = None;
            }
            _ => {}
        }
        if view.scale() <= 0.0 || tab.saving {
            return;
        }
        let subject = Subject {
            doc: &tab.id,
            page: view.page(0),
            size: view.page_size(0),
            zoom: view.scale() as f32 * ctx.pixels_per_point(),
            draft: &mut tab.stamps,
        };
        let docs = &self.docs;
        view.overlays = self.stamps.layout(subject, &self.settings.stamps, |r| docs.stamp(r));
    }

    fn receive_stamp(&mut self, ctx: &egui::Context, reply: StampReply) {
        match reply {
            StampReply::Badge(picture) => self.signer.receive_badge(ctx, picture),
            StampReply::Page { doc, page, ink, stamped } => {
                let badge = self.signer.badge_page().filter(|_| self.signer.doc() == Some(&doc));
                let Some(Tab { state: TabState::Open(view), stamps, .. }) = self.tabs.iter_mut().find(|t| t.id == doc) else { return };
                stamps.receive(page, view.page_size(0), ink.clone(), stamped);
                if let Some(at) = badge.filter(|b| *b < view.page_count() && view.page(*b) == page) {
                    self.signer.receive_page(page, view.page_size(at), ink);
                }
            }
            reply => {
                if let StampReply::Installed { slot, name, result: Ok(()) } = &reply {
                    self.change_stamp_settings(|s| {
                        s.names.insert(*slot, name.clone());
                    });
                }
                let docs = &self.docs;
                self.stamps.receive(ctx, reply, &mut |r| docs.stamp(r));
            }
        }
    }

    fn change_stamp_settings(&mut self, change: impl Fn(&mut StampSettings)) {
        change(&mut self.settings.stamps);
        if let Err(e) = Settings::update(|s| change(&mut s.stamps)) {
            self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
        }
    }

    fn stamp_panel(&mut self, ui: &mut Ui, frame: &eframe::Frame, keys: bool) {
        let Some(tab) = self.tabs.get_mut(self.active).filter(|_| self.stamps.open) else { return };
        let (TabState::Open(view), false) = (&tab.state, tab.saving) else { return };
        let (panel, settings, size) = (&mut self.stamps, &self.settings.stamps, view.page_size(0));
        let answers = egui::Panel::right("stamps")
            .frame(side_frame(ui))
            .resizable(false)
            .exact_size(300.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .show(ui, |ui| panel.show(ui, &mut tab.stamps, size, settings, keys))
                    .inner
            })
            .inner;
        for answer in answers {
            self.stamp_answer(ui.ctx(), frame, answer);
        }
    }

    fn stamp_answer(&mut self, ctx: &egui::Context, frame: &eframe::Frame, answer: stamp_ui::Answer) {
        match answer {
            stamp_ui::Answer::Apply { stamping, copy } => self.apply_stamps(ctx, frame, stamping, copy),
            stamp_ui::Answer::Settings(new) => self.change_stamp_settings(|s| {
                (s.top, s.bottom) = (new.top, new.bottom);
                (s.incoming_shift, s.incoming_email_shift) = (new.incoming_shift, new.incoming_email_shift);
            }),
            stamp_ui::Answer::PickTemplate(slot) => {
                let title = format!("Шаблон штампа «{}»", slot.name());
                let picked = rfd::FileDialog::new().set_parent(frame).set_title(title).add_filter("PDF", &["pdf"]).pick_file();
                if let Some(file) = picked {
                    self.stamps.forget(slot, None);
                    self.docs.stamp(StampRequest::Install { slot, file });
                }
            }
            stamp_ui::Answer::DeleteTemplate(slot) => self.delete_template(slot),
        }
    }

    fn change_kep_settings(&mut self, change: impl Fn(&mut KepSettings)) {
        change(&mut self.settings.kep);
        if let Err(e) = Settings::update(|s| change(&mut s.kep)) {
            self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
        }
    }

    /// Підпис перевірено: додає протокол у кінець документа.
    fn show_report(&mut self, ctx: &egui::Context, id: &DocId, sources: Vec<(u32, Arc<[[f32; 2]]>)>, summary: Summary) {
        let auto_save = self.settings.kep.auto_save_mode == KepAutoSave::AutoSaveAlongside;
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == *id) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        // Без доданих файлів протокол і є документом.
        let report = sources.last().map_or(Page::main(0), |(source, _)| Page { source: *source, index: 0, turn: 0 });
        view.edit(|m| sources.into_iter().for_each(|(source, sizes)| m.append(source, sizes)));
        tab.stamps.kep = summary.status != Status::Invalid;
        let signed = Some(summary.status == Status::Valid);
        tab.kep = Some(Kep { summary, report });
        // Протоколу в самому файлі немає, тому документ зберігається під новим іменем.
        tab.converted = true;
        let (sizes, dirty, path) = (view.model().sizes(), view.model().is_dirty(), tab.path.clone());
        let pages = view.model().pages().clone();
        // Вікна друку й стиснення могли відкрити ще до кінця перевірки.
        if let Some(dialog) = self.print.as_mut().filter(|d| d.doc == *id) {
            dialog.set_pages(pages.clone(), sizes.clone());
        }
        if let Some(dialog) = self.shrink.as_mut().filter(|d| d.doc == *id) {
            dialog.set_pages(pages);
        }
        self.docs.report_shown(id, sizes, dirty);
        self.remember(id, signed);
        if auto_save {
            match auto_pair::report_names(&path).into_iter().find(|p| !p.exists()) {
                Some(target) => self.start_save(ctx, id, target),
                None => self.show_message(ctx, "PDF із протоколом поруч уже є, тому новий не записано.", 5.0),
            }
        }
    }

    /// Додає документ до останніх. Скану й перетвореного файлу, яких ще немає на диску, там не буде.
    fn remember(&mut self, id: &DocId, signed: Option<bool>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == *id).filter(|_| self.settings.remember_recent) else { return };
        let scan = self.new_scan.as_ref().is_some_and(|s| s.id == *id);
        if let Some(view) = tab.view().filter(|_| !scan) {
            self.recent.add(Recent { signed, ..Recent::new(&tab.path, view.page_count()) });
        }
    }

    /// Попередження про скрипти, команди запуску й вкладені програми.
    fn threat_banner(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let Some((findings, malware)) = &tab.threat else { return };
        let c = look::colors(ui);
        let tint = if *malware || findings.is_dangerous() { c.bad } else { c.warn };
        let answer = if *malware { "АНТИВІРУС УПІЗНАВ ВІРУС. " } else { "" };
        let text = format!("{answer}{}", findings.text());
        let (mut hide, mut copy) = (false, false);
        look::banner(ui, "threat", tint, icons::WARN, &text, |ui| {
            hide = ui.button("Сховати").clicked();
            let hint = "Новий PDF без скриптів, команд і вкладених файлів. Сторінки лишаються, вбудований підпис - ні.";
            copy = ui.button("Зберегти безпечну копію").on_hover_text(hint).clicked();
        });
        if hide {
            tab.threat = None;
        }
        if copy && let Some(pages) = tab.view().map(|v| v.model().pages().clone()) {
            let (id, name) = (tab.id.clone(), format!("{} (безпечна копія).pdf", stem(&tab.path)));
            if let Some(target) = pick_target(frame, "Зберегти безпечну копію", &tab.path, &name) {
                self.docs.save_clean(&id, pages, target);
            }
        }
    }

    /// Картка зі станом підпису над документом.
    fn kep_banner(&mut self, ui: &mut Ui) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let (status, text) = match (&tab.kep, &tab.kep_note) {
            (Some(kep), _) => (kep.summary.status, &kep.summary.text),
            (None, Some(note)) => (Status::Unconfirmed, note),
            _ => return,
        };
        let c = look::colors(ui);
        let (icon, tint) = match status {
            Status::Valid => (icons::SHIELD, c.good),
            Status::Unconfirmed => (icons::WARN, c.warn),
            Status::Invalid => (icons::CLOSE, c.bad),
        };
        let report = tab.report_page();
        let mut go = false;
        look::banner(ui, "kep", tint, icon, text, |ui| {
            go = report.is_some() && ui.button("Протокол").on_hover_text("Перейти до сторінки протоколу").clicked();
        });
        if let (true, Some(page), Some(view)) = (go, report, self.view_mut()) {
            view.go_to(page);
        }
    }

    /// Вибір документа, якого стосується окремий підпис.
    fn pick_original(&mut self, frame: &eframe::Frame, id: &DocId, sign: &Path) {
        let dialog = rfd::FileDialog::new().set_parent(frame).set_title("Оберіть файл-оригінал для цього підпису .p7s");
        let picked = sign.parent().map_or(dialog.clone(), |dir| dialog.set_directory(dir)).pick_file();
        if let Some(original) = picked {
            self.docs.unpack(id.clone(), Some(original));
        }
    }

    fn open_signer(&mut self) {
        let Some(id) = self.tabs.get(self.active).filter(|t| t.view().is_some()).map(|t| t.id.clone()) else { return };
        self.stamps.open = false;
        self.close_search();
        self.signer.show_up(id);
        // Ключ і пристрій могли вибрати в іншому вікні.
        self.settings.kep = Settings::load().kep;
        self.docs.warm_kep();
        self.docs.find_aliases(self.settings.kep.key_path.clone().into());
    }

    fn close_signer(&mut self) {
        if self.signer.doc().is_some() {
            self.signer.close();
            self.docs.close_key();
        }
    }

    fn layout_badge(&mut self, ctx: &egui::Context) {
        let Some(at) = self.signer.badge_page() else { return };
        let Some(Tab { state: TabState::Open(view), .. }) = self.tabs.get_mut(self.active) else { return };
        if at >= view.page_count() || view.scale() <= 0.0 {
            return;
        }
        let zoom = view.scale() as f32 * ctx.pixels_per_point();
        let docs = &self.docs;
        view.overlays.extend(self.signer.layout(view.page(at), view.page_size(at), zoom, |r| docs.stamp(r)));
    }

    /// Остання сторінка самого документа, без протоколу.
    fn last_own_page(&self) -> usize {
        let Some(tab) = self.tabs.get(self.active) else { return 0 };
        let count = tab.view().map_or(1, |v| v.page_count());
        tab.report_page().filter(|p| *p > 0).unwrap_or(count) - 1
    }

    /// Відкриває пошук або ставить курсор у вже відкритий.
    fn open_search(&mut self) {
        if self.view_mut().is_none() {
            return;
        }
        // Панель праворуч одна.
        self.stamps.open = false;
        self.close_signer();
        self.modules.refresh();
        if let Some(Tab { state: TabState::Open(view), search, .. }) = self.tabs.get_mut(self.active) {
            search.show_up(view.current_page());
        }
    }

    fn close_search(&mut self) -> bool {
        self.tabs.get_mut(self.active).is_some_and(|t| std::mem::take(&mut t.search.open))
    }

    fn search_panel(&mut self, ui: &mut Ui) {
        let Some(Tab { id, state: TabState::Open(view), search, .. }) = self.tabs.get_mut(self.active) else { return };
        view.marks.clear();
        // Штампи й підпис діють у всіх вкладках, а пошук - лише у своїй.
        if !search.open || self.stamps.open || self.signer.doc().is_some() {
            return;
        }
        let pages = view.model().pages().clone();
        let mut turns = Vec::new();
        let answers = egui::Panel::right("search")
            .frame(side_frame(ui))
            .resizable(false)
            .exact_size(310.0)
            .show(ui, |ui| search.show(ui, &pages, view.current_page(), &mut self.modules))
            .inner;
        for answer in answers {
            match answer {
                search::Answer::Close => search.open = false,
                search::Answer::Show { page, rect } => view.reveal(page, rect),
                search::Answer::GoTo(page) => view.go_to(page),
                search::Answer::Turn(pages) => turns = pages,
                search::Answer::Install(order) => self.docs.install_module(order),
            }
        }
        for r in search.requests(&pages) {
            self.docs.look_up(id, r.page, r.token, r.picture);
        }
        search.questions(id, &pages).into_iter().for_each(|job| self.docs.compare(job));
        view.marks = search.marks(&pages, view.shown_pages());
        if !turns.is_empty() {
            self.edit(|m, _| m.turn(&turns));
        }
    }

    fn sign_panel(&mut self, ui: &mut Ui, frame: &eframe::Frame, keys: bool) {
        if self.signer.doc().is_none() {
            return;
        }
        let last = self.last_own_page();
        let Some(view) = self.tabs.get(self.active).and_then(|t| t.view()) else { return };
        let shown = sign_ui::Shown { current: view.current_page(), last, count: view.page_count() };
        let (panel, settings) = (&mut self.signer, &self.settings.kep);
        let answers = egui::Panel::right("sign")
            .frame(side_frame(ui))
            .resizable(false)
            .exact_size(310.0)
            .show(ui, |ui| egui::ScrollArea::vertical().show(ui, |ui| panel.show(ui, settings, shown, keys)).inner)
            .inner;
        for answer in answers {
            match answer {
                sign_ui::Answer::Close => self.close_signer(),
                sign_ui::Answer::PickKey => self.pick_key(frame),
                sign_ui::Answer::FindDevices => self.docs.find_devices(),
                sign_ui::Answer::OpenKey(password) => self.docs.open_key(self.settings.kep.clone(), password),
                sign_ui::Answer::Sign { timestamp } => self.start_signing(timestamp),
                sign_ui::Answer::Settings(new) => self.change_kep_settings(|s| *s = new.clone()),
                sign_ui::Answer::GoTo(page) => {
                    if let Some(view) = self.view_mut() {
                        view.go_to(page);
                    }
                }
            }
        }
    }

    fn pick_key(&mut self, frame: &eframe::Frame) {
        let mut dialog = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title("Файл особистого ключа")
            .add_filter("Ключі", &["dat", "zs2", "jks", "pfx", "p12", "pk8"])
            .add_filter("Усі файли", &["*"]);
        if let Some(dir) = Path::new(&self.settings.kep.key_path).parent().filter(|d| d.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(path) = dialog.pick_file() else { return };
        self.change_kep_settings(|s| {
            s.key_path = path.to_string_lossy().into_owned();
            s.key_alias.clear();
        });
        self.signer.set_aliases(Vec::new());
        self.docs.find_aliases(path);
    }

    fn key_opened(&mut self, ctx: &egui::Context, result: Result<kep_helper::Signer, KepFailure>) {
        if self.signer.doc().is_none() {
            // Панель закрили, поки ключ читався.
            return self.docs.close_key();
        }
        let last = self.last_own_page();
        if self.signer.key_opened(result, self.settings.kep.badge, last) {
            self.start_signing(true);
        }
        ctx.request_repaint();
    }

    fn start_signing(&mut self, timestamp: bool) {
        let Some(tab) = self.tabs.get(self.active).filter(|t| !t.saving && self.signer.doc() == Some(&t.id)) else { return };
        let (Some(view), Ok(badge)) = (tab.view(), self.signer.badge()) else { return };
        let on_disk = !tab.converted && !tab.is_dirty() && badge.is_none();
        let format = self.settings.kep.format;
        let targets = auto_pair::sign_targets(&tab.path, format, on_disk);
        let job = SignJob { pages: view.model().pages().clone(), badge, format, timestamp, targets };
        self.docs.sign(&tab.id, job);
        self.signer.signing();
    }

    fn finish_signing(&mut self, ctx: &egui::Context, result: Result<PathBuf, KepFailure>) {
        match result {
            Ok(path) => {
                self.close_signer();
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                self.show_message(ctx, &format!("Підписано. Поруч із документом створено:\n{name}"), 8.0);
            }
            Err(e) if self.signer.doc().is_some() => self.signer.failed(e),
            Err(e) => self.show_message(ctx, &e.text, 12.0),
        }
    }

    fn delete_template(&mut self, slot: Slot) {
        let error = std::fs::remove_file(slot.path()).err().filter(|e| e.kind() != std::io::ErrorKind::NotFound);
        self.stamps.forget(slot, error.map(|e| format!("Не вдалося видалити шаблон: {e}")));
        self.change_stamp_settings(|s| {
            s.names.remove(&slot);
        });
        let docs = &self.docs;
        self.stamps.refresh(&mut |r| docs.stamp(r));
    }

    fn apply_stamps(&mut self, ctx: &egui::Context, frame: &eframe::Frame, stamping: Stamping, copy: bool) {
        let Some(tab) = self.tabs.get(self.active).filter(|t| !t.saving && t.view().is_some()) else { return };
        let target = if copy || tab.converted {
            let name = if copy && !tab.converted { format!("{} (зі штампом).pdf", stem(&tab.path)) } else { tab.save_name() };
            pick_target(frame, "Зберегти зі штампами", &tab.path, &name)
        } else {
            Some(tab.path.clone())
        };
        let Some(target) = target else { return };
        let mut warnings = Vec::new();
        if tab.stamps.is_stamped() {
            warnings.push("Документ уже містить вхідний штамп. Буде додано ще один.");
        }
        if tab.signed && tab.is_dirty() {
            // Самі штампи лише дописуються в кінець файлу, а правки сторінок переписують його.
            warnings.push("У файлі є цифровий підпис. Через змінені сторінки він стане недійсним.");
        }
        let id = tab.id.clone();
        if warnings.is_empty() {
            self.start_stamping(ctx, &id, target, stamping, copy);
        } else {
            self.prompt = Some(Prompt::Stamp { id, target, stamping, copy, text: warnings.join("\n") });
        }
    }

    /// Окрема копія теж має всі правки, але відкритий документ лишається при своєму файлі.
    fn start_stamping(&mut self, ctx: &egui::Context, id: &DocId, target: PathBuf, stamping: Stamping, copy: bool) {
        let Some(tab) = self.tab_mut(id) else { return };
        let Some(pages) = tab.view().map(|v| v.model().pages().clone()) else { return };
        // Документ без власного файлу далі живе в щойно збереженому.
        let copy = copy && !tab.converted;
        tab.saving = true;
        self.start_working(ctx, "Накладання штампів...");
        self.docs.save(id, pages, target, copy, Some(stamping));
    }

    fn finish_save(&mut self, ctx: &egui::Context, id: &DocId, path: PathBuf, info: Option<DocInfo>, stamped: bool) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let done = if stamped { "Штампи накладено" } else { "Збережено" };
        self.show_message(ctx, &format!("{done}: {name}"), 3.0);
        if stamped {
            self.stamps.open = false;
            if let Some(tab) = self.tab_mut(id) {
                tab.saving = false;
            }
        }
        let (Some(info), Some(i)) = (info, self.tabs.iter().position(|t| t.id == *id)) else { return };
        let tab = &mut self.tabs[i];
        let report = tab.report_page();
        if let TabState::Open(view) = &mut tab.state {
            let old = view.model().pages().clone();
            self.cache.renumber(id, &old);
            self.thumb_cache.renumber(id, &old);
            tab.search.renumber(&old, stamped);
            view.saved(info.sizes);
            if stamped {
                self.cache.expire(id, view.page(0));
                self.thumb_cache.expire(id, view.page(0));
            }
        }
        if let (Some(kep), Some(at)) = (&mut tab.kep, report) {
            kep.report = Page::main(at);
        }
        // Сторінки мають нові джерела, а на першій могли з'явитися штампи.
        self.scan_note.take_if(|n| n.id == *id);
        tab.stamps.file_changed(stamped);
        (tab.path, tab.file_size, tab.signed) = (path, info.file_size, info.signed);
        (tab.saving, tab.converted) = (false, false);
        let close = std::mem::take(&mut tab.close_after_save);
        self.remember(id, None);
        if close {
            self.close_tab(i);
        }
    }

    /// Чи закриває документ вікно, якому належать клавіші.
    fn has_dialog(&self) -> bool {
        self.prompt.is_some() || self.shrink.is_some() || self.print.is_some() || self.stamps.manager || self.scanners.open
    }

    fn open_shrink(&mut self) {
        let Some(tab) = self.tabs.get(self.active).filter(|t| !t.saving) else { return };
        let Some(view) = tab.view() else { return };
        let pages = view.model().pages().clone();
        self.shrink =
            Some(ShrinkDialog::new(tab.id.clone(), pages, tab.file_size, tab.signed, self.settings.mail_limit_mb));
    }

    fn show_shrink(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(answer) = self.shrink.as_mut().and_then(|d| d.show(ctx)) else { return };
        let (goal, whiten) = match answer {
            shrink_ui::Answer::Close => return self.shrink = None,
            shrink_ui::Answer::Forecast { whiten } => (Goal::Forecast, whiten),
            shrink_ui::Answer::Save { goal, whiten } => (goal, whiten),
        };
        let Some(dialog) = &mut self.shrink else { return };
        let Some(tab) = self.tabs.iter().find(|t| t.id == dialog.doc) else { return };
        let mut target = PathBuf::new();
        if goal != Goal::Forecast {
            // Частини дістануть номери самі, тому їхня спільна назва - без «(стиснутий)».
            let suffix = if matches!(goal, Goal::Parts(_)) { "" } else { " (стиснутий)" };
            let name = format!("{}{suffix}.pdf", stem(&tab.path));
            match pick_target(frame, "Зберегти зі зменшеним розміром", &tab.path, &name) {
                Some(path) => target = path,
                None => return,
            }
            let limit = dialog.limit_mb;
            if limit != self.settings.mail_limit_mb {
                self.settings.mail_limit_mb = limit;
                let _ = Settings::update(|s| s.mail_limit_mb = limit);
            }
        }
        self.last_token += 1;
        let cancel = dialog.started(self.last_token, goal);
        let request = shrink::Request { pages: dialog.pages.clone(), goal, whiten, target, cancel };
        self.docs.shrink(&dialog.doc, self.last_token, request);
    }

    fn finish_shrink(&mut self, ctx: &egui::Context, token: u64, outcome: shrink::Outcome) {
        let Some(dialog) = &mut self.shrink else { return };
        match outcome {
            shrink::Outcome::Forecast(forecast) => return dialog.set_forecast(token, forecast),
            _ if !dialog.is_saving(token) => return,
            shrink::Outcome::TooLarge { parts } => return dialog.too_large(parts),
            shrink::Outcome::Failed(error) => return dialog.failed(Some(error)),
            shrink::Outcome::Cancelled => return dialog.failed(None),
            shrink::Outcome::Saved { files, oversized } => {
                let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let mut text: Vec<String> =
                    files.iter().take(6).map(|(path, size)| format!("{} - {}", name(path), size_text(*size))).collect();
                text.insert(0, if files.len() > 1 { format!("Збережено частин: {}", files.len()) } else { "Збережено:".into() });
                if files.len() > 6 {
                    text.push("...".into());
                }
                if oversized > 0 {
                    text.push(format!("Сторінок, які самі більші за ліміт: {oversized}"));
                }
                self.show_message(ctx, &text.join("\n"), 8.0);
            }
        }
        self.shrink = None;
    }

    fn open_print(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get(self.active).filter(|t| !t.saving) else { return };
        let Some(view) = tab.view() else { return };
        let ctx = ctx.clone();
        self.printers.refresh(move || ctx.request_repaint());
        // Принтер для конвертів могли щойно вибрати в іншому вікні.
        let saved = Settings::load();
        (self.settings.a6_printer, self.settings.a6_tray) = (saved.a6_printer, saved.a6_tray);
        let model = view.model();
        let selected = tab.thumbs.selected.iter().copied();
        let document = (model.pages().clone(), model.sizes());
        self.print =
            Some(PrintDialog::new(tab.id.clone(), tab.title(), document, view.current_page(), selected, &self.settings));
    }

    fn show_print(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.print else { return };
        match dialog.show(ctx, &self.settings, &self.printers) {
            None => {}
            Some(print_ui::Answer::Cancel) => self.print = None,
            Some(print_ui::Answer::Print { sheets, options }) => {
                dialog.remember(&mut self.settings);
                let _ = Settings::update(|s| dialog.remember(s));
                let id = dialog.doc.clone();
                self.print = None;
                let cancel = Arc::new(AtomicBool::new(false));
                self.show_message(ctx, "", f64::MAX);
                if let Some(toast) = &mut self.toast {
                    toast.state = ToastState::Printing { done: 0, total: 0, cancel: cancel.clone() };
                }
                self.docs.print(&id, sheets, options, self.last_token, cancel);
            }
        }
    }

    /// Показує поточне питання й виконує відповідь.
    fn show_prompt(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(prompt) = self.prompt.take() else { return };
        match prompt {
            Prompt::Unsaved(id) => {
                let Some(i) = self.tabs.iter().position(|t| t.id == id) else { return };
                let text = format!("Зберегти зміни у «{}»?", self.tabs[i].title());
                match ask(ctx, "Документ змінено", &text, &["Зберегти", "Не зберігати", "Скасувати"]) {
                    Some(0) => {
                        self.tabs[i].close_after_save = !self.closing_window;
                        if !self.save(ctx, frame, i, false) {
                            self.tabs[i].close_after_save = false;
                            self.closing_window = false;
                        }
                    }
                    Some(1) => {
                        self.tabs[i].discard = true;
                        if !self.closing_window {
                            self.close_tab(i);
                        }
                    }
                    Some(_) => self.closing_window = false,
                    None => self.prompt = Some(Prompt::Unsaved(id)),
                }
            }
            Prompt::Drop(files) => {
                let names: Vec<_> =
                    files.iter().take(5).map(|f| f.file_name().unwrap_or_default().to_string_lossy()).collect();
                let more = if files.len() > 5 { format!("\n... і ще {}", files.len() - 5) } else { String::new() };
                let text = names.join("\n") + &more;
                let buttons = ["Додати в кінець поточного PDF", "Відкрити як новий документ", "Скасувати"];
                match ask(ctx, "Що зробити з файлами?", &text, &buttons) {
                    Some(0) => self.add_files(ctx, usize::MAX, files),
                    Some(1) => self.open_paths(files),
                    Some(_) => {}
                    None => self.prompt = Some(Prompt::Drop(files)),
                }
            }
            Prompt::Signed(id, target) => {
                let text = "У файлі є цифровий підпис. Після збереження змін він стане недійсним.";
                match ask(ctx, "Підпис буде втрачено", text, &["Усе одно зберегти", "Скасувати"]) {
                    Some(0) => self.start_save(ctx, &id, target),
                    Some(_) => {
                        self.closing_window = false;
                        if let Some(tab) = self.tab_mut(&id) {
                            tab.close_after_save = false;
                        }
                    }
                    None => self.prompt = Some(Prompt::Signed(id, target)),
                }
            }
            Prompt::Stamp { id, target, stamping, copy, text } => {
                match ask(ctx, "Накласти штампи?", &text, &["Накласти", "Скасувати"]) {
                    Some(0) => self.start_stamping(ctx, &id, target, stamping, copy),
                    Some(_) => {}
                    None => self.prompt = Some(Prompt::Stamp { id, target, stamping, copy, text }),
                }
            }
        }
    }

    /// Не дає вікну закритися, поки є незбережені зміни.
    fn guard_window(&mut self, ctx: &egui::Context) {
        let unsettled = self.tabs.iter().any(|t| t.saving || t.is_dirty());
        if unsettled && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.closing_window = true;
            if self.docs.is_minimized() {
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(ViewportCommand::Focus);
            }
        }
        // Користувач передумав закривати вікно.
        self.restart &= self.closing_window;
        if self.closing_window && self.prompt.is_none() && !self.tabs.iter().any(|t| t.saving) {
            match self.tabs.iter().position(Tab::is_dirty) {
                Some(i) => {
                    self.select(i);
                    self.prompt = Some(Prompt::Unsaved(self.tabs[i].id.clone()));
                }
                None => {
                    // Намір перезапуститися має дожити до on_exit.
                    self.closing_window = self.restart;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    /// Файли з Провідника: на панелі мініатюр вони стають у вказаний проміжок.
    fn drop_files(&mut self, ctx: &egui::Context, files: Vec<PathBuf>) {
        if files.is_empty() || self.has_dialog() {
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active).filter(|t| !t.saving && t.view().is_some()) else {
            return self.open_paths(files);
        };
        match (tab.thumbs.gap.take(), self.settings.drop_mode) {
            (Some(gap), _) => self.add_files(ctx, gap, files),
            (None, DropMode::Ask) => self.prompt = Some(Prompt::Drop(files)),
            (None, DropMode::Append) => self.add_files(ctx, usize::MAX, files),
            (None, DropMode::Open) => self.open_paths(files),
        }
    }

    fn toggle_thumbnails(&mut self) {
        self.settings.thumbnails = !self.settings.thumbnails;
        let shown = self.settings.thumbnails;
        if !shown {
            // Невидимий вибір не має впливати на поворот чи вилучення.
            self.tabs.iter_mut().for_each(|t| t.thumbs.clear());
        }
        let _ = Settings::update(|s| s.thumbnails = shown);
    }

    fn thumbnails(
        &mut self,
        ui: &mut Ui,
        files_at: Option<egui::Pos2>,
        wanted: &mut Vec<RenderRequest>,
    ) -> Vec<PageAction> {
        let editable = !self.has_dialog();
        let Some(tab) = self.tabs.get_mut(self.active) else { return Vec::new() };
        let TabState::Open(view) = &tab.state else { return Vec::new() };
        let (thumbs, id, cache) = (&mut tab.thumbs, &tab.id, &mut self.thumb_cache);
        let editable = editable && !tab.saving;
        thumbs.gap = None;
        if !self.settings.thumbnails {
            return Vec::new();
        }
        let frame = egui::Frame::new().fill(look::colors(ui).side).inner_margin(egui::Margin::symmetric(8, 6));
        egui::Panel::left("thumbnails")
            .frame(frame)
            .resizable(true)
            .default_size(244.0)
            .size_range(130.0..=420.0)
            .show(ui, |ui| thumbs.show(ui, id, view.model(), view.current_page(), editable, files_at, cache, wanted))
            .inner
    }

    fn view_mut(&mut self) -> Option<&mut View> {
        match &mut self.tabs.get_mut(self.active)?.state {
            TabState::Open(view) => Some(view),
            _ => None,
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let pressed = |s: KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(&s));
        // Перевіряємо раніше за Ctrl+S і Ctrl+Z: зайвий Shift збігу не заважає.
        if pressed(KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::S)) {
            self.save(ctx, frame, self.active, true);
        } else if pressed(ctrl(Key::S)) {
            self.save(ctx, frame, self.active, false);
        }
        if pressed(ctrl(Key::P)) {
            self.open_print(ctx);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2)) {
            if self.stamps.open { self.stamps.open = false } else { self.open_stamps() }
        }
        if self.signer.doc().is_some() && ctx.egui_wants_keyboard_input() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close_signer();
        }
        if self.stamps.open && ctx.egui_wants_keyboard_input() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.stamps.open = false;
        }
        if pressed(ctrl(Key::F)) {
            self.open_search();
        }
        for (modifiers, back) in [(Modifiers::SHIFT, true), (Modifiers::NONE, false)] {
            if ctx.input_mut(|i| i.consume_key(modifiers, Key::F3)) {
                match self.tabs.get_mut(self.active).filter(|t| t.search.open) {
                    Some(tab) => tab.search.step(back),
                    None => self.open_search(),
                }
            }
        }
        if ctx.egui_wants_keyboard_input()
            && self.tabs.get(self.active).is_some_and(|t| t.search.open)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.close_search();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F4)) {
            self.toggle_thumbnails();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F9)) {
            self.scan_with(ctx, 0);
        }
        if pressed(ctrl(Key::O)) {
            self.open_dialog(frame);
        }
        if pressed(ctrl(Key::W)) {
            if self.tabs.is_empty() || self.settings.window_mode == WindowMode::SeparateWindows {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            } else {
                self.request_close(self.active);
            }
        }
        if !self.tabs.is_empty() {
            let n = self.tabs.len();
            if pressed(KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab)) {
                self.select(neighbour(self.active, n, true));
            } else if pressed(ctrl(Key::Tab)) {
                self.select(neighbour(self.active, n, false));
            }
        }

        let typing = ctx.egui_wants_keyboard_input();
        if !typing {
            if pressed(KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::Z)) || pressed(ctrl(Key::Y)) {
                self.page_action(ctx, frame, PageAction::Redo);
            } else if pressed(ctrl(Key::Z)) {
                self.page_action(ctx, frame, PageAction::Undo);
            }
            let chosen = self.tabs.get(self.active).is_some_and(|t| !t.thumbs.selected.is_empty());
            if chosen && self.settings.thumbnails && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Delete)) {
                self.page_action(ctx, frame, PageAction::Delete);
            }
            if pressed(ctrl(Key::A)) {
                let over_thumbs = ctx.pointer_latest_pos().is_some_and(|p| self.thumbs_area.contains(p));
                if let Some(Tab { state: TabState::Open(view), thumbs, .. }) = self.tabs.get_mut(self.active) {
                    let pages = view.page_count();
                    if over_thumbs { thumbs.select_all(pages) } else { view.selection.select_all(pages) }
                }
            }
            if ctx.input(|i| i.events.contains(&egui::Event::Copy)) {
                self.copy_selection(ctx);
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                let drawing = self.view_mut().is_some_and(View::cancel_lasso);
                if !drawing && self.signer.doc().is_some() {
                    self.close_signer();
                } else if !drawing
                    && !std::mem::take(&mut self.lasso_tool)
                    && !std::mem::take(&mut self.stamps.open)
                    && !self.close_search()
                {
                    self.toast.take_if(|t| t.until < f64::MAX);
                    if let Some(Tab { state: TabState::Open(view), thumbs, .. }) = self.tabs.get_mut(self.active) {
                        view.selection.clear();
                        thumbs.clear();
                    }
                }
            }
        }
        let Some(view) = self.view_mut() else { return };
        if pressed(ctrl(Key::Plus)) || pressed(ctrl(Key::Equals)) {
            view.zoom_by(1.2);
        }
        if pressed(ctrl(Key::Minus)) {
            view.zoom_by(1.0 / 1.2);
        }
        if pressed(ctrl(Key::Num0)) {
            view.zoom = Zoom::Custom(1.0);
        }
        if typing {
            return;
        }
        let key = |k: Key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
        if key(Key::PageDown) {
            view.scroll_screen(1.0);
        }
        if key(Key::PageUp) {
            view.scroll_screen(-1.0);
        }
        if key(Key::Home) {
            view.go_to(0);
        }
        if key(Key::End) {
            view.scroll_to_end();
        }
        for (k, x, y) in [
            (Key::ArrowDown, 0.0, 60.0),
            (Key::ArrowUp, 0.0, -60.0),
            (Key::ArrowRight, 60.0, 0.0),
            (Key::ArrowLeft, -60.0, 0.0),
        ] {
            if key(k) {
                view.scroll_by(x, y);
            }
        }
    }

    /// Рейка ліворуч: усі інструменти, внизу - оформлення й налаштування.
    fn rail(&mut self, ui: &mut Ui, frame: &eframe::Frame, compact: bool) {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
            ui.add_space(6.0);
            let settings = look::rail(ui, icons::SETTINGS, "Налаштування", compact, self.show_settings);
            self.settings_button = settings.rect;
            if settings.clicked() {
                self.toggle_settings(ui.ctx());
            }
            let (icon, hint, theme) = if ui.visuals().dark_mode {
                (icons::SUN, "Світле оформлення", Theme::Light)
            } else {
                (icons::MOON, "Темне оформлення", Theme::Dark)
            };
            let label = if compact { hint } else { "Тема" };
            if look::rail(ui, icon, label, compact, false).on_hover_text(hint).clicked() {
                self.change_theme(ui.ctx(), theme);
            }
            ui.add_space(6.0);
            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    ui.vertical_centered(|ui| self.instruments(ui, frame, compact));
                });
            });
        });
    }

    fn instruments(&mut self, ui: &mut Ui, frame: &eframe::Frame, compact: bool) {
        if let UpdateState::Ready(ready) = self.updater.state() {
            let at = egui::Align2::CENTER_TOP.align_size_within_rect(look::rail_size(compact), ui.available_rect_before_wrap());
            ui.painter().rect_filled(at, 10, look::colors(ui).good.back);
            let notes = if ready.notes.is_empty() { "Документи відкриються на тих самих сторінках." } else { &ready.notes };
            let hint = format!("Готова версія {}. Натисніть, щоб перезапустити.\n{notes}", ready.version);
            if look::rail(ui, icons::RIGHT_TURN, "Оновити", compact, false).on_hover_text(hint).clicked() {
                self.restart_updated();
            }
        }
        let home = self.tabs.get(self.active).is_none();
        if look::rail(ui, icons::HOME, "Початок", compact, home).clicked() {
            self.select(HOME);
        }
        if look::rail(ui, icons::OPEN, "Відкрити", compact, false).on_hover_text("Ctrl+O").clicked() {
            self.open_dialog(frame);
        }
        self.scan_buttons(ui, compact);
        let tab = self.tabs.get(self.active).filter(|t| t.view().is_some());
        let (open, saving) = (tab.is_some(), tab.is_some_and(|t| t.saving));
        ui.add_enabled_ui(open, |ui| {
            let button = look::rail(ui, icons::PAGES, "Сторінки", compact, open && self.settings.thumbnails);
            if button.on_hover_text("Панель мініатюр (F4)").clicked() {
                self.toggle_thumbnails();
            }
        });
        ui.add_enabled_ui(open && !saving, |ui| {
            let button = look::rail(ui, icons::STAMP, "Штампи", compact, open && self.stamps.open);
            if button.on_hover_text("Вхідний номер і штампи (F2)").clicked() {
                if self.stamps.open { self.stamps.open = false } else { self.open_stamps() }
            }
            let signing = self.signer.doc().is_some();
            if look::rail(ui, icons::SIGN, "Підписати", compact, signing).on_hover_text("Підписати документ власним КЕП").clicked() {
                if signing { self.close_signer() } else { self.open_signer() }
            }
        });
        ui.add_enabled_ui(open, |ui| {
            let hint = "Розпізнати й скопіювати обведений фрагмент.\n\
                        Без кнопки: права кнопка миші або Shift + ліва.\n\
                        З Alt - через Gemini, для рукописного тексту.";
            if look::rail(ui, icons::TEXT, "Ласо", compact, open && self.lasso_tool).on_hover_text(hint).clicked() {
                self.lasso_tool = !self.lasso_tool;
            }
        });
        ui.add_enabled_ui(open && !saving, |ui| {
            let hint = "Зберегти копію зі зменшеним розміром, наприклад для пошти";
            if look::rail(ui, icons::SHRINK, "Стиснути", compact, false).on_hover_text(hint).clicked() {
                self.open_shrink();
            }
            if look::rail(ui, icons::PRINT, "Друк", compact, false).on_hover_text("Ctrl+P").clicked() {
                self.open_print(ui.ctx());
            }
        });
    }

    fn toggle_settings(&mut self, ctx: &egui::Context) {
        self.show_settings = !self.show_settings;
        if self.show_settings {
            self.registered = file_types::is_registered();
            self.modules.refresh();
            self.stored_text = self.docs.texts.size();
            let repaint = ctx.clone();
            self.printers.refresh(move || repaint.request_repaint());
            let saved = Settings::load();
            (self.settings.a6_printer, self.settings.a6_tray) = (saved.a6_printer, saved.a6_tray);
        }
    }

    /// Рядок над документом: збереження ліворуч, номер сторінки й масштаб праворуч.
    /// Повертає дію зі сторінками, якщо панель мініатюр з її кнопками сховано.
    fn document_bar(&mut self, ui: &mut Ui, frame: &eframe::Frame) -> Option<PageAction> {
        let editable = !self.has_dialog();
        let tab = self.tabs.get(self.active)?;
        let (saving, changed, view) = (tab.saving, tab.is_dirty() || tab.converted, tab.view()?);
        let (history, tools) = (page_editor::history(view.model()), !self.settings.thumbnails);
        let wide = ui.available_width() > if tools { 950.0 } else { 710.0 };
        // Обидві частини не вміщаються: номер сторінки й масштаб переходять на другий рядок.
        let one_row = ui.available_width() > if tools { 670.0 } else { 450.0 };
        let (mut action, mut save_to) = (None, None);
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.horizontal(|ui| {
            let text = |t| wide.then_some(t);
            let save = ui.add_enabled_ui(changed && !saving, |ui| look::tool(ui, icons::SAVE, text("Зберегти"), "Зберегти (Ctrl+S)"));
            let hint = "Зберегти як (Ctrl+Shift+S)";
            let save_as = ui.add_enabled_ui(!saving, |ui| look::tool(ui, icons::SAVE_AS, text("Зберегти як"), hint));
            if save.inner.clicked() || save_as.inner.clicked() {
                save_to = Some(save_as.inner.clicked());
            }
            if tools {
                ui.separator();
                action = page_editor::tools(ui, history, editable && !saving);
            }
            if one_row {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let size = egui::vec2(self.nav_width, look::TOOL);
                    let shown = ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                        self.navigation(ui);
                        ui.min_rect().width()
                    });
                    // Ширина залежить від номерів і масштабу, тому відома лише з попереднього кадру.
                    if (shown.inner - self.nav_width).abs() > 0.5 {
                        self.nav_width = shown.inner;
                        ui.ctx().request_repaint();
                    }
                });
            }
        });
        if !one_row {
            ui.horizontal(|ui| self.navigation(ui));
        }
        if let Some(choose) = save_to {
            self.save(ui.ctx(), frame, self.active, choose);
        }
        action
    }

    /// Номер сторінки й масштаб.
    fn navigation(&mut self, ui: &mut Ui) {
        let searching = self.tabs.get(self.active).is_some_and(|t| t.search.open);
        let find = look::tool(ui, icons::SEARCH, None, "Пошук у документі (Ctrl+F)");
        if searching {
            ui.painter().rect_stroke(find.rect.shrink(1.0), 8, egui::Stroke::new(1.5, look::colors(ui).accent_text), egui::StrokeKind::Inside);
        }
        if find.clicked() && !self.close_search() {
            self.open_search();
        }
        ui.separator();
        let mut page_input = self.page_input.take();
        let Some(view) = self.view_mut() else { return };
        let (current, count) = (view.current_page(), view.page_count());
        ui.spacing_mut().item_spacing.x = 4.0;
        let back = ui.add_enabled_ui(current > 0, |ui| look::tool(ui, icons::LEFT, None, "Попередня сторінка"));
        if back.inner.clicked() {
            view.go_to(current - 1);
        }
        let mut text = page_input.clone().unwrap_or_else(|| (current + 1).to_string());
        let edit = ui.add(egui::TextEdit::singleline(&mut text).desired_width(38.0).align(egui::Align2::CENTER_CENTER));
        if edit.lost_focus() {
            if let Ok(n) = text.trim().parse::<usize>()
                && page_input.is_some()
            {
                view.go_to(n.saturating_sub(1));
            }
            page_input = None;
        } else {
            page_input = edit.has_focus().then_some(text);
        }
        ui.label(format!("з {count}"));
        let next = ui.add_enabled_ui(current + 1 < count, |ui| look::tool(ui, icons::RIGHT, None, "Наступна сторінка"));
        if next.inner.clicked() {
            view.go_to(current + 1);
        }
        ui.separator();
        if look::tool(ui, icons::MINUS, None, "Зменшити (Ctrl+-)").clicked() {
            view.zoom_by(1.0 / 1.2);
        }
        let percent = egui::Button::new(format!("{:.0}%", view.zoom_factor() * 100.0)).min_size(egui::vec2(58.0, 28.0));
        let zoom = ui.add(percent).on_hover_text("Вибрати масштаб");
        egui::Popup::menu(&zoom).show(|ui| {
            for (zoom, text) in [(Zoom::FitWidth, "По ширині вікна"), (Zoom::FitPage, "Уся сторінка"), (Zoom::Custom(1.0), "100% (Ctrl+0)")] {
                if ui.selectable_label(view.zoom == zoom, text).clicked() {
                    view.zoom = zoom;
                    ui.close();
                }
            }
        });
        if look::tool(ui, icons::PLUS, None, "Збільшити (Ctrl++)").clicked() {
            view.zoom_by(1.2);
        }
        self.page_input = page_input;
    }

    fn tab_bar(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        let (mut select, mut close, mut open) = (None, None, false);
        let c = look::colors(ui);
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (i, tab) in self.tabs.iter().enumerate() {
                    let (active, title) = (i == self.active, tab.title());
                    let shown = if tab.is_dirty() { format!("* {title}") } else { title };
                    let color = if active { c.text } else { c.weak };
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    let mut job = egui::text::LayoutJob::simple_singleline(shown.clone(), font, color);
                    job.wrap = egui::text::TextWrapping::truncate_at_width(230.0);
                    let galley = ui.painter().layout_job(job);
                    let (rect, label) = ui.allocate_exact_size(egui::vec2(galley.size().x + 50.0, 36.0), egui::Sense::click());
                    label.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, active, &shown));
                    let corners = egui::CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 };
                    if active {
                        ui.painter().rect_filled(rect, corners, c.surface);
                    } else if label.hovered() {
                        ui.painter().rect_filled(rect, corners, c.hover);
                    }
                    ui.painter().galley(egui::pos2(rect.min.x + 14.0, rect.center().y - galley.size().y / 2.0), galley, color);
                    let corner = egui::Rect::from_center_size(egui::pos2(rect.max.x - 18.0, rect.center().y), egui::vec2(22.0, 22.0));
                    let cross = ui.scope_builder(egui::UiBuilder::new().max_rect(corner).id_salt(("close", i)), |ui| {
                        look::close(ui, color, "Закрити (Ctrl+W)")
                    });
                    if cross.inner.clicked() || label.middle_clicked() {
                        close = Some(i);
                    } else if label.on_hover_text(tab.path.to_string_lossy()).clicked() {
                        select = Some(i);
                    }
                }
                ui.add_space(4.0);
                open = look::tool(ui, icons::PLUS, None, "Відкрити ще документ (Ctrl+O)").clicked();
            });
        });
        if let Some(i) = select {
            self.select(i);
        }
        if let Some(i) = close {
            self.request_close(i);
        }
        if open {
            self.open_dialog(frame);
        }
    }

    fn status_bar(&self, ui: &mut Ui) {
        let weak = look::colors(ui).weak;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            if let Some(tab) = self.tabs.get(self.active)
                && let TabState::Open(view) = &tab.state
            {
                let size = format_name(view.page_size(view.current_page()));
                for text in [size, size_text(tab.file_size)] {
                    ui.label(RichText::new(text).color(weak).size(12.5));
                }
                if tab.is_dirty() {
                    ui.label(RichText::new("Змінено, не збережено").color(weak).size(12.5));
                }
            }
            if let Some(notice) = &self.notice {
                ui.colored_label(ui.visuals().warn_fg_color, notice);
            }
        });
    }

    /// Початковий екран.
    fn show_start(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        let names = scanner::titles(&self.settings.scan.profiles);
        let scanner = names.first().filter(|_| self.settings.scan.profiles.iter().take(1).any(|p| !p.device.is_empty()));
        let Some(answer) = self.start.show(ui, &mut self.recent, self.settings.remember_recent, scanner.map(|s| s.as_str())) else { return };
        match answer {
            start::Answer::Open => self.open_dialog(frame),
            start::Answer::Scan if self.settings.scan.profiles.is_empty() => self.open_scanners(ui.ctx(), 0),
            start::Answer::Scan => self.scan_with(ui.ctx(), 0),
            start::Answer::Check => {
                let dialog = rfd::FileDialog::new().set_parent(frame).set_title("Перевірити підпис");
                let files = dialog.add_filter("Файли з КЕП", &["p7s", "asice", "asics"]).add_filter("Усі файли", &["*"]).pick_files();
                self.open_paths(files.unwrap_or_default());
            }
            start::Answer::Print => {
                let Some(path) = documents_dialog(frame, "Що надрукувати").pick_file() else { return };
                let id = self.docs.open(&path);
                self.print_when_open = Some(id.clone());
                // Документ міг бути вже відкритим: тоді повідомлення про відкриття не буде.
                if let Some(i) = self.tabs.iter().position(|t| t.id == id && t.view().is_some()) {
                    self.select(i);
                    self.print_if_asked(ui.ctx(), &id);
                }
            }
            start::Answer::Recent(path) if path.is_file() => self.open_paths([path]),
            start::Answer::Recent(path) => {
                self.recent.remove(&path);
                self.show_message(ui.ctx(), "Цього файлу вже немає на місці, тому його прибрано зі списку.", 5.0);
            }
        }
    }

    fn print_if_asked(&mut self, ctx: &egui::Context, id: &DocId) {
        if self.print_when_open.take_if(|p| p == id).is_some() && self.tabs.get(self.active).is_some_and(|t| t.id == *id) {
            self.open_print(ctx);
        }
    }

    fn change_theme(&mut self, ctx: &egui::Context, theme: Theme) {
        if theme != self.settings.theme {
            self.settings.theme = theme;
            ctx.set_theme(theme);
            if let Err(e) = Settings::update(|s| s.theme = theme) {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut mode = self.settings.window_mode;
        let mut drop_mode = self.settings.drop_mode;
        let (mut save_key, mut delete_key) = (false, false);
        let (mut intercept, mut a6_printer) = (self.settings.auto_intercept_a6, self.settings.a6_printer.clone());
        let (mut auto_save, mut update) = (self.settings.kep.auto_save_mode, false);
        let (mut auto_update, mut check, mut restart) = (self.settings.auto_update, false, false);
        let mut remember = self.settings.remember_recent;
        let (mut remember_text, mut forget_text) = (self.settings.remember_text, false);
        let (mut register, mut unregister, mut defaults) = (false, false, false);
        let release = self.updater.state();
        let height = (ctx.content_rect().height() - 110.0).min(620.0);
        let width = (ctx.content_rect().width() - 60.0).min(480.0);
        let (mut theme, mut orders) = (self.settings.theme, [None, None, None]);
        // Список принтерів відкривається поза вікном: клацання в ньому не закриває налаштування.
        let popup = egui::Popup::is_any_open(ctx);
        let window = egui::Window::new("Налаштування").open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).show(ui, |ui| {
            ui.set_width(width);
            ui.label(look::bold("Як відкривати документи", 14.0));
            ui.radio_value(&mut mode, WindowMode::Tabs, "Вкладки в одному вікні");
            ui.radio_value(&mut mode, WindowMode::SeparateWindows, "Окреме вікно для кожного документа");
            ui.label(RichText::new("Діє для документів, відкритих після зміни.").weak());
            ui.separator();
            ui.label(look::bold("Оформлення", 14.0));
            ui.horizontal(|ui| {
                ui.radio_value(&mut theme, Theme::System, "Як у Windows");
                ui.radio_value(&mut theme, Theme::Light, "Світле");
                ui.radio_value(&mut theme, Theme::Dark, "Темне");
            });
            ui.checkbox(&mut remember, "Показувати останні документи на початковому екрані");
            ui.separator();
            ui.label(look::bold("Додаткові модулі", 14.0));
            orders = Module::ALL.map(|m| self.modules.show(ui, m));
            ui.separator();
            ui.label(look::bold("Пошук у сканах", 14.0));
            ui.checkbox(&mut remember_text, "Пам'ятати розпізнаний текст, щоб наступного разу шукати миттєво");
            let hint = "Текст лежить лише на цьому комп'ютері й зашифрований для вашого облікового запису Windows. \
                        Чим ви не користувалися пів року, те видаляється саме.";
            ui.label(RichText::new(hint).weak());
            if self.stored_text > 0 {
                forget_text = ui.button(format!("Видалити збережений текст ({})", size_text(self.stored_text))).clicked();
            }
            ui.separator();
            ui.label(look::bold("Файли, перетягнуті на відкритий документ", 14.0));
            ui.radio_value(&mut drop_mode, DropMode::Ask, "Питати щоразу");
            ui.radio_value(&mut drop_mode, DropMode::Append, "Додавати в кінець документа");
            ui.radio_value(&mut drop_mode, DropMode::Open, "Відкривати як нові документи");
            ui.separator();
            ui.label(look::bold("Конверти А6", 14.0));
            ui.checkbox(&mut intercept, "Одразу пропонувати друк, якщо відкрито документ А6");
            ui.horizontal(|ui| {
                ui.label("Принтер:");
                print_ui::printer_box(ui, "a6-printer", &self.printers, &mut a6_printer, 260.0);
            });
            ui.separator();
            ui.label(look::bold("Електронний підпис (КЕП)", 14.0));
            ui.label("Документ із підписаного файлу:");
            ui.radio_value(&mut auto_save, KepAutoSave::MemoryOnly, "Не записувати на диск, доки не збережу");
            ui.radio_value(&mut auto_save, KepAutoSave::AutoSaveAlongside, "Одразу зберігати поруч PDF із протоколом");
            ui.horizontal(|ui| {
                let button = egui::Button::new("Оновити сертифікати надавачів");
                let hint = "Завантажити свіжі списки з iit.com.ua. Потрібно, якщо підпис нового надавача не перевіряється.";
                update = ui.add_enabled(!self.updating_authorities, button).on_hover_text(hint).clicked();
                if self.updating_authorities {
                    ui.spinner();
                }
            });
            ui.separator();
            ui.label(look::bold("ШІ-OCR рукописного тексту (Gemini)", 14.0));
            ui.label(if self.has_gemini_key { "Ключ API збережено." } else { "Ключ API не додано." });
            ui.horizontal(|ui| {
                let hint = "Ключ API";
                ui.add(egui::TextEdit::singleline(&mut self.gemini_input).password(true).hint_text(hint).desired_width(200.0));
                let input = !self.gemini_input.trim().is_empty();
                save_key = ui.add_enabled(input, egui::Button::new("Зберегти")).clicked();
                delete_key = ui.add_enabled(self.has_gemini_key, egui::Button::new("Видалити")).clicked();
            });
            ui.label(RichText::new("У Google надсилаються лише фрагменти, які ви розпізнаєте через ШІ.").weak());
            ui.separator();
            ui.label(look::bold("Захист від шкідливих файлів", 14.0));
            ui.label("Скрипти (JavaScript) і запуск програм із PDF, макроси Word: завжди вимкнено.");
            match self.docs.isolation() {
                Isolation::Starting => {}
                Isolation::On => {
                    let hint = "PDF читає окремий процес без прав: він не бачить ваших файлів, не має доступу до мережі й не може запускати програм.";
                    ui.label("Ізоляція: увімкнено.").on_hover_text(hint);
                }
                Isolation::Off(reason) => {
                    let text = "Ізоляція: недоступна на цьому комп'ютері. Не відкривайте файлів, яким не довіряєте.";
                    ui.colored_label(ui.visuals().error_fg_color, text).on_hover_text(reason);
                }
            }
            ui.separator();
            ui.label(look::bold("Файли .pdf, .p7s і .asice у Windows", 14.0));
            if self.registered {
                ui.label("Програма є у списку «Відкрити за допомогою».");
                ui.horizontal(|ui| {
                    let hint = "Відкрити параметри Windows, де програму можна вибрати типовою";
                    defaults = ui.button("Зробити типовою...").on_hover_text(hint).clicked();
                    unregister = ui.button("Прибрати зі списку").clicked();
                });
            } else {
                register = ui.button("Додати до «Відкрити за допомогою»").clicked();
            }
            ui.separator();
            ui.label(look::bold("Оновлення програми", 14.0));
            ui.label(format!("{} {}", branding::APP_NAME, branding::VERSION)).on_hover_text(branding::TAGLINE);
            ui.checkbox(&mut auto_update, "Завантажувати нові версії у фоні й встановлювати під час закриття");
            ui.horizontal(|ui| {
                let busy = matches!(release, UpdateState::Checking | UpdateState::Downloading { .. });
                if let UpdateState::Ready(ready) = &release {
                    restart = ui.button(format!("Перезапустити з версією {}", ready.version)).clicked();
                } else {
                    check = ui.add_enabled(!busy, egui::Button::new("Перевірити зараз")).clicked();
                }
                match &release {
                    UpdateState::Checking => drop(ui.spinner()),
                    UpdateState::Downloading { version, percent } => {
                        ui.label(format!("Завантаження версії {version}: {percent}%"));
                    }
                    UpdateState::Latest => drop(ui.label("Новіших версій немає.")),
                    UpdateState::Idle | UpdateState::Ready(_) | UpdateState::Failed(_) => {}
                }
            });
            if let UpdateState::Failed(e) = &release {
                ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ Не вдалося: {e}."));
            }
            ui.separator();
            let hint = "Через цей канал інші програми просять відкрити документ і дізнаються, коли його закрито.";
            let channel = format!("Зв'язок з іншими програмами: {} ({})", self.docs.ipc_status(), self.settings.pipe_name);
            ui.label(RichText::new(channel).weak()).on_hover_text(hint);
        }));
        // Клацання повз вікно закриває його. Кнопка «Налаштування» сама перемикає стан.
        let pressed = ctx.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten());
        let outside = window.zip(pressed).is_some_and(|(w, p)| {
            !w.response.rect.contains(p) && !self.settings_button.contains(p)
        });
        let escape = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        self.show_settings = open && (popup || !outside && !escape);
        if (intercept, &a6_printer) != (self.settings.auto_intercept_a6, &self.settings.a6_printer) {
            if a6_printer != self.settings.a6_printer {
                self.settings.a6_tray = None;
            }
            (self.settings.auto_intercept_a6, self.settings.a6_printer) = (intercept, a6_printer);
            let new = self.settings.clone();
            let saved = Settings::update(|s| {
                (s.auto_intercept_a6, s.a6_printer, s.a6_tray) = (new.auto_intercept_a6, new.a6_printer, new.a6_tray);
            });
            if let Err(e) = saved {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
        orders.into_iter().flatten().for_each(|o| self.docs.install_module(o));
        self.change_theme(ctx, theme);
        if auto_save != self.settings.kep.auto_save_mode {
            self.change_kep_settings(|s| s.auto_save_mode = auto_save);
        }
        if remember != self.settings.remember_recent {
            self.settings.remember_recent = remember;
            if !remember {
                self.recent.clear();
            }
            if let Err(e) = Settings::update(|s| s.remember_recent = remember) {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
        if remember_text != self.settings.remember_text {
            self.settings.remember_text = remember_text;
            self.docs.texts.switch(remember_text);
            forget_text |= !remember_text;
            if let Err(e) = Settings::update(|s| s.remember_text = remember_text) {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
        if forget_text {
            if let Err(e) = self.docs.texts.clear() {
                self.notice = Some(format!("Не вдалося видалити збережений текст: {e}"));
            }
            self.stored_text = self.docs.texts.size();
        }
        if auto_update != self.settings.auto_update {
            self.settings.auto_update = auto_update;
            if let Err(e) = Settings::update(|s| s.auto_update = auto_update) {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
        if register || unregister {
            let result = if register { file_types::register() } else { file_types::unregister() };
            if let Err(e) = result {
                self.notice = Some(format!("Не вдалося змінити реєстр Windows: {e}"));
            }
            self.registered = file_types::is_registered();
        }
        if defaults {
            file_types::open_windows_settings();
        }
        if check {
            self.updater.check_now();
        }
        if restart {
            self.show_settings = false;
            self.restart_updated();
        }
        if update {
            self.updating_authorities = true;
            self.docs.update_authorities();
        }
        if drop_mode != self.settings.drop_mode {
            self.settings.drop_mode = drop_mode;
            if let Err(e) = Settings::update(|s| s.drop_mode = drop_mode) {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
        if save_key || delete_key {
            let key = if save_key { std::mem::take(&mut self.gemini_input) } else { String::new() };
            if let Err(e) = config::save_gemini_key(&key) {
                self.notice = Some(format!("Не вдалося зберегти ключ: {e}"));
            }
            self.has_gemini_key = config::gemini_key().is_some();
        }
        if mode != self.settings.window_mode {
            self.settings.window_mode = mode;
            if let Err(e) = Settings::update(|s| s.window_mode = mode) {
                self.notice = Some(format!("Не вдалося зберегти налаштування: {e}"));
            }
        }
    }

    /// Повертає підпис, до якого треба вибрати оригінал.
    fn content(&mut self, ui: &mut Ui, wanted: &mut Vec<RenderRequest>) -> Option<(DocId, PathBuf)> {
        let mut pick_original = None;
        let tab = self.tabs.get_mut(self.active)?;
        let (mut close, mut pick) = (false, false);
        match &mut tab.state {
            TabState::Loading(text) => {
                ui.centered_and_justified(|ui| ui.label(*text));
            }
            TabState::OriginalNeeded { ask } => {
                // Вікно вибору відкриваємо самі, але лише раз: далі - кнопкою.
                pick = std::mem::take(ask);
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.35);
                    ui.heading("Потрібен файл-оригінал");
                    ui.label("Це окремий підпис: самого документа в ньому немає, і поруч його не знайдено.");
                    ui.add_space(8.0);
                    pick |= ui.button("Вибрати файл-оригінал...").clicked();
                    close = ui.button("Закрити").clicked();
                });
            }
            TabState::Failed(text) => {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.35);
                    ui.heading("Не вдалося відкрити документ");
                    ui.label(&*text);
                    ui.add_space(8.0);
                    close = ui.button("Закрити").clicked();
                });
            }
            TabState::Password { input, wrong, focus } => {
                let mut submit = false;
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.3);
                    ui.heading("Документ захищено паролем");
                    if *wrong {
                        ui.colored_label(ui.visuals().error_fg_color, "Невірний пароль. Спробуйте ще раз.");
                    }
                    let edit = ui.add(egui::TextEdit::singleline(input).password(true).hint_text("Пароль"));
                    if std::mem::take(focus) {
                        edit.request_focus();
                    }
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.add_space(8.0);
                    submit = ui.button("Відкрити").clicked() || enter;
                    close = ui.button("Скасувати").clicked();
                });
                if submit {
                    self.docs.retry_with_password(&tab.id, std::mem::take(input));
                    tab.state = TabState::Loading("Відкриття...");
                }
            }
            TabState::Open(view) => {
                tab.painted |= view.show(ui, &tab.id, &mut self.cache, wanted, self.lasso_tool);
            }
        }
        if pick {
            pick_original = Some((tab.id.clone(), tab.path.clone()));
        }
        if close {
            self.request_close(self.active);
        }
        pick_original
    }

    /// Перша сторінка документів, яких користувач ще не бачить.
    fn background_requests(&self, include_active: bool) -> Vec<RenderRequest> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| !t.ready_sent && (include_active || *i != self.active))
            .filter_map(|(_, t)| match &t.state {
                TabState::Open(view) => Some(viewer::background_request(&t.id, view)),
                _ => None,
            })
            .collect()
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let title = self
            .tabs
            .get(self.active)
            .map_or_else(|| branding::APP_NAME.into(), |t| {
                let mark = if t.is_dirty() { "* " } else { "" };
                format!("{mark}{} - {}", t.title(), branding::APP_NAME)
            });
        if title != self.window_title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }
}

impl eframe::App for App {
    /// Між панелями можливий проміжок до одного пікселя: хай він має колір лінії, а не чорний.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        look::of(visuals.dark_mode).line.to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Кадр із намальованою сторінкою вже показано: logic() викликається перед наступним.
        let painted: Vec<DocId> =
            self.tabs.iter().filter(|t| t.painted && !t.ready_sent).map(|t| t.id.clone()).collect();
        for id in painted {
            self.mark_ready(&id, true);
        }
        self.process_messages(ctx);
        self.guard_window(ctx);
        // Для згорнутого вікна ui() не викликається.
        if self.docs.is_minimized() {
            let wanted = self.background_requests(true);
            if !wanted.is_empty() {
                self.docs.set_wanted(wanted);
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.cache.begin_frame();
        self.thumb_cache.begin_frame();
        // Поки на екрані питання чи налаштування, клавіші належать їм.
        if !self.has_dialog() && !self.show_settings {
            self.shortcuts(&ctx, frame);
        }
        // Enter у полі з номером сторінки не накладає штампів.
        let stamp_keys = !self.has_dialog() && !self.show_settings && self.page_input.is_none();
        self.layout_stamps(&ctx);
        self.layout_badge(&ctx);
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_owned()).collect());
        // Під час перетягування з Провідника Windows не надсилає рухів миші, тож питаємо самі.
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let files_at = (hovering || !dropped.is_empty())
            .then(|| self.docs.cursor_position())
            .flatten()
            .map(|[x, y]| egui::pos2(x, y) / ctx.pixels_per_point());
        if hovering {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        ctx.input(|i| {
            let v = i.viewport();
            self.geometry.maximized = v.maximized.unwrap_or(false);
            if let Some(r) = v.inner_rect.filter(|_| !self.geometry.maximized && v.minimized != Some(true)) {
                (self.geometry.width, self.geometry.height) = (r.width(), r.height());
            }
        });

        let dark = ui.visuals().dark_mode;
        let c = look::of(dark);
        if self.title_dark != Some(dark) {
            self.title_dark = Some(dark);
            self.docs.color_title(c.chrome, c.text);
        }
        let plain = |fill: Color32, x: i8, y: i8| egui::Frame::new().fill(fill).inner_margin(egui::Margin::symmetric(x, y));
        // У малому вікні лишаються самі значки.
        let compact = ui.available_width() < 800.0 || ui.available_height() < 730.0;
        let width = look::rail_size(compact).x + 14.0;
        egui::Panel::left("rail")
            .frame(plain(c.chrome, 4, 6))
            .resizable(false)
            .show_separator_line(false)
            .exact_size(width)
            .show(ui, |ui| self.rail(ui, frame, compact));
        // Єдиний документ окремого вікна вкладки не потребує, але з початкового екрана треба якось повернутися.
        let home = self.tabs.get(self.active).is_none();
        if self.tabs.len() > 1 || (home || self.settings.window_mode == WindowMode::Tabs) && !self.tabs.is_empty() {
            egui::Panel::top("tabs")
                .frame(egui::Frame::new().fill(c.chrome).inner_margin(egui::Margin { left: 2, right: 8, top: 4, bottom: 0 }))
                .show_separator_line(false)
                .show(ui, |ui| self.tab_bar(ui, frame));
        }
        let mut from_bar = None;
        if self.view_mut().is_some() {
            from_bar = egui::Panel::top("document").frame(plain(c.surface, 10, 6)).show(ui, |ui| self.document_bar(ui, frame)).inner;
        }
        // На початковому екрані показувати нічого.
        if self.tabs.get(self.active).is_some() || self.notice.is_some() {
            egui::Panel::bottom("status").frame(plain(c.surface, 14, 3)).show(ui, |ui| self.status_bar(ui));
        }
        let (mut wanted, mut thumbs) = (Vec::new(), Vec::new());
        let before = ui.available_rect_before_wrap();
        let mut actions = self.thumbnails(ui, files_at, &mut thumbs);
        actions.extend(from_bar);
        let after = ui.available_rect_before_wrap();
        self.thumbs_area = egui::Rect::from_min_max(before.min, egui::pos2(after.min.x, before.max.y));
        self.stamp_panel(ui, frame, stamp_keys);
        self.sign_panel(ui, frame, stamp_keys);
        self.search_panel(ui);
        self.scan_banner(ui);
        self.threat_banner(ui, frame);
        self.kep_banner(ui);
        let home = self.tabs.get(self.active).is_none();
        let original = egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(if home { c.surface } else { c.canvas }))
            .show(ui, |ui| {
                self.docs.set_viewport(ui.available_size().into(), ctx.pixels_per_point());
                if home {
                    self.show_start(ui, frame);
                }
                self.content(ui, &mut wanted)
            })
            .inner;
        if let Some((id, path)) = original {
            self.pick_original(frame, &id, &path);
        }
        // Спершу сторінка, яку читають, потім мініатюри.
        wanted.append(&mut thumbs);
        for action in actions {
            self.page_action(&ctx, frame, action);
        }
        self.drop_files(&ctx, dropped);
        if self.show_settings {
            self.settings_window(&ctx);
        }
        self.show_shrink(&ctx, frame);
        self.show_print(&ctx);
        let answers = self.scanners.show(&ctx, &self.settings.scan, &mut self.modules, self.scanning.is_some());
        self.scan_answers(&ctx, answers);
        if let Some(answer) = self.stamps.show_manager(&ctx, &self.settings.stamps) {
            self.stamp_answer(&ctx, frame, answer);
        }
        self.show_prompt(&ctx, frame);

        self.view_actions(&ctx);
        self.show_toast(&ctx);

        wanted.extend(self.background_requests(false));
        self.docs.set_wanted(wanted);
        self.cache.end_frame();
        self.thumb_cache.end_frame();
        self.update_title(&ctx);
        if self.tabs.iter().any(|t| t.painted && !t.ready_sent) {
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.docs.shutdown();
        let geometry = self.geometry;
        let settings = Settings::update(|s| s.window = geometry);
        let session = self.restart.then(|| self.session());
        if session.is_some() || settings.is_ok_and(|s| s.auto_update) {
            self.updater.finish(session);
        }
    }
}

const PROGRAM: &str = "Це не документ, а програма або скрипт. Тут його не запущено.\n\
    Якщо файл надійшов поштою, не відкривайте його подвійним клацанням: так поширюють віруси.";

fn unsupported_text(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Cms | FileKind::Asic => "Файл пошкоджено або це не електронний підпис.",
        _ => "Непідтримуваний тип файлу.",
    }
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// Де запропонувати зберегти новий скан.
fn scan_path() -> PathBuf {
    let [year, month, day, hour, minute, second] = now();
    let name = format!("Скан {year}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}.pdf");
    config::documents_dir().join(name)
}

fn pick_files(frame: &eframe::Frame, title: &str) -> Vec<PathBuf> {
    documents_dialog(frame, title).pick_files().unwrap_or_default()
}

fn documents_dialog(frame: &eframe::Frame, title: &str) -> rfd::FileDialog {
    rfd::FileDialog::new()
        .set_parent(frame)
        .set_title(title)
        .add_filter(
            "Документи",
            &["pdf", "docx", "doc", "rtf", "jpg", "jpeg", "png", "bmp", "webp", "tif", "tiff", "p7s", "asice", "asics"],
        )
        .add_filter("Усі файли", &["*"])
}

fn pick_target(frame: &eframe::Frame, title: &str, near: &Path, name: &str) -> Option<PathBuf> {
    let dialog = rfd::FileDialog::new().set_parent(frame).set_title(title).add_filter("PDF", &["pdf"]).set_file_name(name);
    near.parent().map_or(dialog.clone(), |dir| dialog.set_directory(dir)).save_file()
}

fn format_name(size: [f32; 2]) -> String {
    let [w, h] = size.map(|v| v * 25.4 / 72.0);
    let (short, long) = (w.min(h), w.max(h));
    for (name, a, b) in [("A3", 297.0, 420.0), ("A4", 210.0, 297.0), ("A5", 148.0, 210.0), ("A6", 105.0, 148.0)] {
        if (short - a).abs() < 3.0 && (long - b).abs() < 3.0 {
            return name.into();
        }
    }
    let suffix = if is_a6(size) { " (≈A6)" } else { "" };
    format!("{w:.0} × {h:.0} мм{suffix}")
}

/// Початок тексту одним рядком для плашки.
fn preview(text: &str) -> String {
    const LIMIT: usize = 80;
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= LIMIT { line } else { line.chars().take(LIMIT).chain("...".chars()).collect() }
}

pub fn size_text(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 { format!("{kb:.0} КБ") } else { format!("{:.1} МБ", kb / 1024.0) }
}

/// Сусідня вкладка по колу; з початкового екрана - перша або остання.
fn neighbour(active: usize, count: usize, back: bool) -> usize {
    match (active, back) {
        (HOME, true) => count - 1,
        (HOME, false) => 0,
        (i, true) => (i + count - 1) % count,
        (i, false) => (i + 1) % count,
    }
}

/// Активна вкладка після закриття `closed`, коли лишилося `count`.
fn after_close(active: usize, closed: usize, count: usize) -> usize {
    if active != HOME && (closed < active || active >= count) { active.saturating_sub(1) } else { active }
}

fn side_frame(ui: &Ui) -> egui::Frame {
    egui::Frame::new().fill(look::colors(ui).surface).inner_margin(egui::Margin { left: 16, right: 14, top: 14, bottom: 10 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_page_takes_part_in_tab_switching() {
        assert_eq!([(HOME, false), (HOME, true), (2, false), (0, true)].map(|(i, back)| neighbour(i, 3, back)), [0, 2, 0, 2]);
        // Закриття іншої вкладки не забирає з початкового екрана.
        assert_eq!(after_close(HOME, 0, 0), HOME);
        assert_eq!(after_close(HOME, 1, 2), HOME);
        // Активна вкладка лишається тією самою, а після закриття останньої стає сусідня.
        assert_eq!([(2, 0, 2), (0, 1, 1), (1, 1, 1), (1, 1, 2), (0, 0, 0)].map(|(a, i, n)| after_close(a, i, n)), [1, 0, 0, 1, 0]);
    }
}
