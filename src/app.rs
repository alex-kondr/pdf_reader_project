//! Головне вікно: вкладки, панель інструментів, рядок стану, діалоги.

use crate::{
    branding,
    config::{self, Settings, WindowGeometry, WindowMode},
    documents::{Documents, UiMessage, is_a6, spawn_window},
    pdf_engine::{DocId, OpenError, RenderRequest, Source, sniffer::FileKind},
    viewer::{self, Action, TextureCache, View, Zoom},
};
use eframe::egui::{self, Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText, Ui, ViewportCommand};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc::Receiver},
};

enum TabState {
    Loading,
    Password { input: String, wrong: bool, focus: bool },
    Failed(String),
    Open(Box<View>),
}

struct Tab {
    id: DocId,
    path: PathBuf,
    file_size: u64,
    state: TabState,
    /// Перша сторінка намальована в попередньому кадрі, тобто вже на екрані.
    painted: bool,
    ready_sent: bool,
}

impl Tab {
    fn title(&self) -> String {
        self.path.file_name().unwrap_or(self.path.as_os_str()).to_string_lossy().into_owned()
    }
}

enum ToastState {
    /// Копіювання або розпізнавання ще триває.
    Working { ai: bool },
    Copied { text: String },
    Message(String),
}

/// Плашка біля курсора про результат копіювання.
struct Toast {
    token: u64,
    position: egui::Pos2,
    state: ToastState,
    /// Момент, після якого плашка зникає; `Working` чекає на результат.
    until: f64,
    /// Джерело, яке можна перерозпізнати через ШІ.
    retry: Option<(DocId, Source)>,
    skipped: usize,
}

pub struct App {
    docs: Arc<Documents>,
    messages: Receiver<UiMessage>,
    settings: Settings,
    cache: TextureCache,
    tabs: Vec<Tab>,
    active: usize,
    window_title: String,
    page_input: Option<String>,
    show_settings: bool,
    notice: Option<String>,
    geometry: WindowGeometry,
    lasso_tool: bool,
    toast: Option<Toast>,
    last_token: u64,
    /// Введений у налаштуваннях ключ, ще не збережений.
    gemini_input: String,
    has_gemini_key: bool,
}

const fn ctrl(key: Key) -> KeyboardShortcut {
    KeyboardShortcut::new(Modifiers::CTRL, key)
}

impl App {
    pub fn new(ctx: &egui::Context, docs: Arc<Documents>, messages: Receiver<UiMessage>, settings: Settings) -> Self {
        setup_style(ctx);
        Self {
            docs,
            messages,
            cache: TextureCache::new(settings.texture_cache_mb),
            geometry: settings.window,
            settings,
            tabs: Vec::new(),
            active: 0,
            window_title: String::new(),
            page_input: None,
            show_settings: false,
            notice: None,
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
                UiMessage::Opened { id, pages, file_size } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.file_size = file_size;
                        tab.state = TabState::Open(Box::new(View::new(pages)));
                    }
                }
                UiMessage::OpenFailed { id, error } => {
                    if let Some(tab) = self.tab_mut(&id) {
                        tab.state = match error {
                            OpenError::Password { wrong } => {
                                TabState::Password { input: String::new(), wrong, focus: true }
                            }
                            OpenError::Unsupported(kind) => TabState::Failed(unsupported_text(kind).into()),
                            OpenError::Failed(text) => TabState::Failed(text),
                        };
                    }
                }
                UiMessage::Closed(id) => self.remove_tab(&id),
                UiMessage::Text { id, page, text } => {
                    if let Some(Tab { state: TabState::Open(view), .. }) = self.tab_mut(&id) {
                        view.selection.set_text(page, text);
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
                    let first = image.request.page == 0;
                    if self.tabs.iter().any(|t| t.id == id) {
                        self.cache.insert(ctx, image);
                    }
                    let hidden = self.docs.is_minimized() || self.tabs.get(self.active).is_none_or(|t| t.id != id);
                    if first && hidden {
                        self.mark_ready(&id, false);
                    }
                }
            }
        }
    }

    /// Запускає отримання тексту й показує плашку. Попереднє копіювання скасовується.
    fn start_copy(&mut self, ctx: &egui::Context, id: DocId, source: Source, ai: bool, position: Option<egui::Pos2>) {
        self.last_token += 1;
        let position = position.or_else(|| ctx.pointer_latest_pos()).unwrap_or(ctx.content_rect().center());
        let retry = matches!(source, Source::Area { .. }).then(|| (id.clone(), source.clone()));
        let state = ToastState::Working { ai };
        self.toast = Some(Toast { token: self.last_token, position, state, until: f64::MAX, retry, skipped: 0 });
        self.docs.extract(&id, source, self.last_token, ai);
    }

    fn finish_copy(&mut self, ctx: &egui::Context, token: u64, result: Result<String, String>) {
        let Some(toast) = self.toast.as_mut().filter(|t| t.token == token) else { return };
        let now = ctx.input(|i| i.time);
        (toast.state, toast.until) = match result {
            Ok(text) if text.is_empty() => {
                (ToastState::Message("Тексту не знайдено. Буфер обміну не змінено.".into()), now + 4.0)
            }
            Ok(text) => {
                ctx.copy_text(text.clone());
                (ToastState::Copied { text }, now + if toast.skipped > 0 { 6.0 } else { 2.0 })
            }
            Err(e) => (ToastState::Message(e), now + 6.0),
        };
    }

    fn show_message(&mut self, ctx: &egui::Context, text: &str) {
        self.last_token += 1;
        let (position, now) = (ctx.pointer_latest_pos().unwrap_or(ctx.content_rect().center()), ctx.input(|i| i.time));
        let state = ToastState::Message(text.into());
        self.toast = Some(Toast { token: self.last_token, position, state, until: now + 4.0, retry: None, skipped: 0 });
    }

    fn copy_selection(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let TabState::Open(view) = &tab.state else { return };
        if let Some((from, to)) = view.selection.range() {
            self.start_copy(ctx, tab.id.clone(), Source::Range { from, to }, false, None);
        }
    }

    fn view_actions(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let TabState::Open(view) = &mut tab.state else { return };
        let (id, actions) = (tab.id.clone(), std::mem::take(&mut view.actions));
        for action in actions {
            match action {
                Action::LoadText(page) => self.docs.load_text(&id, page),
                Action::LassoStarted => self.docs.warm_ocr(),
                Action::Lasso { page, rect, ai } => {
                    self.start_copy(ctx, id.clone(), Source::Area { page, rect }, ai, None);
                }
                Action::NoText => self.show_message(
                    ctx,
                    "На цій сторінці немає тексту для виділення.\nОбведіть фрагмент правою кнопкою миші.",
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
        let mut with_ai = false;
        let area = egui::Area::new(egui::Id::unique("copy-toast"))
            .order(egui::Order::Tooltip)
            .fixed_pos(toast.position + egui::vec2(12.0, 16.0))
            .constrain(true);
        let response = area.show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(320.0);
                match &toast.state {
                    ToastState::Working { ai } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(if *ai { "Розпізнавання через Gemini..." } else { "Отримання тексту..." });
                        });
                    }
                    ToastState::Copied { text } => {
                        ui.label(format!("Скопійовано: «{}»", preview(text)));
                        if toast.retry.is_some() {
                            with_ai = ui
                                .small_button("ШІ")
                                .on_hover_text("Розпізнати цей фрагмент через Gemini (буде надіслано в Google)")
                                .clicked();
                        }
                        if toast.skipped > 0 {
                            let text = format!("Не розпізнано сторінок із пошкодженим шрифтом: {}", toast.skipped);
                            ui.colored_label(ui.visuals().warn_fg_color, text);
                        }
                    }
                    ToastState::Message(text) => {
                        ui.label(text);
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
        if with_ai && let Some((id, source)) = toast.retry.take() {
            let position = toast.position;
            self.start_copy(ctx, id, source, true, Some(position));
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
        self.tabs.remove(i);
        self.cache.forget(id);
        if i < self.active || self.active >= self.tabs.len() {
            self.select(self.active.saturating_sub(1));
        }
        self.page_input = None;
        if self.tabs.is_empty() && self.settings.window_mode == WindowMode::SeparateWindows {
            self.docs.request_window_close();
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
        self.tabs.push(Tab { id, path, file_size: 0, state: TabState::Loading, painted: false, ready_sent: false });
        self.select(self.tabs.len() - 1);
    }

    fn open_dialog(&mut self, frame: &eframe::Frame) {
        let picked = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title("Відкрити документ")
            .add_filter("Документи PDF", &["pdf"])
            .add_filter("Усі файли", &["*"])
            .pick_files();
        self.open_paths(picked.unwrap_or_default());
    }

    fn view_mut(&mut self) -> Option<&mut View> {
        match &mut self.tabs.get_mut(self.active)?.state {
            TabState::Open(view) => Some(view),
            _ => None,
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let pressed = |s: KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(&s));
        if pressed(ctrl(Key::O)) {
            self.open_dialog(frame);
        }
        if pressed(ctrl(Key::W)) {
            if self.tabs.is_empty() || self.settings.window_mode == WindowMode::SeparateWindows {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            } else {
                self.close_tab(self.active);
            }
        }
        if !self.tabs.is_empty() {
            let n = self.tabs.len();
            if pressed(KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab)) {
                self.select((self.active + n - 1) % n);
            } else if pressed(ctrl(Key::Tab)) {
                self.select((self.active + 1) % n);
            }
        }

        let typing = ctx.egui_wants_keyboard_input();
        if !typing {
            if pressed(ctrl(Key::A))
                && let Some(view) = self.view_mut()
            {
                let pages = view.page_count();
                view.selection.select_all(pages);
            }
            if ctx.input(|i| i.events.contains(&egui::Event::Copy)) {
                self.copy_selection(ctx);
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                let drawing = self.view_mut().is_some_and(View::cancel_lasso);
                if !drawing && !std::mem::take(&mut self.lasso_tool) {
                    self.toast = None;
                    if let Some(view) = self.view_mut() {
                        view.selection.clear();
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

    fn toolbar(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        ui.horizontal(|ui| {
            if ui.button("Відкрити").on_hover_text("Ctrl+O").clicked() {
                self.open_dialog(frame);
            }
            ui.separator();
            let mut page_input = self.page_input.take();
            if let Some(view) = self.view_mut() {
                let (current, count) = (view.current_page(), view.page_count());
                if ui.add_enabled(current > 0, egui::Button::new("<")).on_hover_text("Попередня сторінка").clicked() {
                    view.go_to(current - 1);
                }
                let mut text = page_input.clone().unwrap_or_else(|| (current + 1).to_string());
                let edit = ui.add(egui::TextEdit::singleline(&mut text).desired_width(44.0));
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
                ui.label(format!("/ {count}"));
                if ui.add_enabled(current + 1 < count, egui::Button::new(">")).on_hover_text("Наступна сторінка").clicked()
                {
                    view.go_to(current + 1);
                }
                ui.separator();
                if ui.button("-").on_hover_text("Зменшити (Ctrl+-)").clicked() {
                    view.zoom_by(1.0 / 1.2);
                }
                ui.add_sized([48.0, 20.0], egui::Label::new(format!("{:.0}%", view.zoom_factor() * 100.0)));
                if ui.button("+").on_hover_text("Збільшити (Ctrl++)").clicked() {
                    view.zoom_by(1.2);
                }
                for (zoom, text) in [(Zoom::FitWidth, "По ширині"), (Zoom::FitPage, "Сторінка"), (Zoom::Custom(1.0), "100%")] {
                    if ui.selectable_label(view.zoom == zoom, text).clicked() {
                        view.zoom = zoom;
                    }
                }
            }
            self.page_input = page_input;
            if self.view_mut().is_some() {
                ui.separator();
                ui.toggle_value(&mut self.lasso_tool, "Ласо").on_hover_text(
                    "Розпізнати й скопіювати обведений фрагмент.\n\
                     Без кнопки: права кнопка миші або Shift + ліва.\n\
                     З Alt - через Gemini, для рукописного тексту.",
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Налаштування").clicked() {
                    self.show_settings = !self.show_settings;
                }
            });
        });
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        let (mut select, mut close) = (None, None);
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, tab) in self.tabs.iter().enumerate() {
                    let mut title = tab.title();
                    if title.chars().count() > 32 {
                        title = title.chars().take(30).chain("...".chars()).collect();
                    }
                    let label = ui
                        .selectable_label(i == self.active, title)
                        .on_hover_text(tab.path.to_string_lossy());
                    if label.clicked() {
                        select = Some(i);
                    }
                    if label.middle_clicked() || ui.small_button("×").on_hover_text("Закрити (Ctrl+W)").clicked() {
                        close = Some(i);
                    }
                    ui.separator();
                }
            });
        });
        if let Some(i) = select {
            self.select(i);
        }
        if let Some(i) = close {
            self.close_tab(i);
        }
    }

    fn status_bar(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(tab) = self.tabs.get(self.active)
                && let TabState::Open(view) = &tab.state
            {
                let page = view.current_page();
                ui.label(format!("Стор. {} / {}", page + 1, view.page_count()));
                ui.separator();
                ui.label(format!("Формат: {}", format_name(view.page_size(page))));
                ui.separator();
                ui.label(format!("Розмір: {}", size_text(tab.file_size)));
                ui.separator();
            }
            ui.label(format!("IPC: {}", self.docs.ipc_status()));
            if let Some(notice) = &self.notice {
                ui.separator();
                ui.colored_label(ui.visuals().warn_fg_color, notice);
            }
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut mode = self.settings.window_mode;
        let (mut save_key, mut delete_key) = (false, false);
        egui::Window::new("Налаштування").open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::RIGHT_TOP, [-16.0, 60.0]).show(ctx, |ui| {
            ui.label(RichText::new("Як відкривати документи").strong());
            ui.radio_value(&mut mode, WindowMode::Tabs, "Вкладки в одному вікні");
            ui.radio_value(&mut mode, WindowMode::SeparateWindows, "Окреме вікно для кожного документа");
            ui.label(RichText::new("Діє для документів, відкритих після зміни.").weak());
            ui.separator();
            ui.label(RichText::new("ШІ-OCR рукописного тексту (Gemini)").strong());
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
            ui.label(format!("Канал IPC: \\\\.\\pipe\\{}", self.settings.pipe_name));
            ui.label(RichText::new(format!("{} {}", branding::APP_NAME, branding::VERSION)).weak());
        });
        self.show_settings = open;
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

    fn content(&mut self, ui: &mut Ui, wanted: &mut Vec<RenderRequest>) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            ui.centered_and_justified(|ui| ui.label("Перетягніть сюди PDF або натисніть Ctrl+O"));
            return;
        };
        let mut close = false;
        match &mut tab.state {
            TabState::Loading => {
                ui.centered_and_justified(|ui| ui.label("Відкриття..."));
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
                    tab.state = TabState::Loading;
                }
            }
            TabState::Open(view) => {
                tab.painted |= view.show(ui, &tab.id, &mut self.cache, wanted, self.lasso_tool);
            }
        }
        if close {
            self.close_tab(self.active);
        }
    }

    /// Перша сторінка документів, яких користувач ще не бачить.
    fn background_requests(&self, include_active: bool) -> Vec<RenderRequest> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| !t.ready_sent && (include_active || *i != self.active))
            .filter_map(|(_, t)| match &t.state {
                TabState::Open(view) => Some(viewer::background_request(&t.id, view.page_size(0))),
                _ => None,
            })
            .collect()
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let title = self
            .tabs
            .get(self.active)
            .map_or_else(|| branding::APP_NAME.into(), |t| format!("{} - {}", t.title(), branding::APP_NAME));
        if title != self.window_title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Кадр із намальованою сторінкою вже показано: logic() викликається перед наступним.
        let painted: Vec<DocId> =
            self.tabs.iter().filter(|t| t.painted && !t.ready_sent).map(|t| t.id.clone()).collect();
        for id in painted {
            self.mark_ready(&id, true);
        }
        self.process_messages(ctx);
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
        self.shortcuts(&ctx, frame);
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_owned()).collect());
        self.open_paths(dropped);
        ctx.input(|i| {
            let v = i.viewport();
            self.geometry.maximized = v.maximized.unwrap_or(false);
            if let Some(r) = v.inner_rect.filter(|_| !self.geometry.maximized && v.minimized != Some(true)) {
                (self.geometry.width, self.geometry.height) = (r.width(), r.height());
            }
        });

        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui, frame));
        if self.settings.window_mode == WindowMode::Tabs || self.tabs.len() > 1 {
            egui::Panel::top("tabs").show(ui, |ui| self.tab_bar(ui));
        }
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        let background = if ui.visuals().dark_mode { Color32::from_gray(38) } else { Color32::from_gray(200) };
        let mut wanted = Vec::new();
        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(background))
            .show(ui, |ui| {
                self.docs.set_viewport(ui.available_size().into(), ctx.pixels_per_point());
                self.content(ui, &mut wanted);
            });
        if self.show_settings {
            self.settings_window(&ctx);
        }

        self.view_actions(&ctx);
        self.show_toast(&ctx);

        wanted.extend(self.background_requests(false));
        self.docs.set_wanted(wanted);
        self.cache.end_frame();
        self.update_title(&ctx);
        if self.tabs.iter().any(|t| t.painted && !t.ready_sent) {
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.docs.shutdown();
        let geometry = self.geometry;
        let _ = Settings::update(|s| s.window = geometry);
    }
}

fn unsupported_text(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Cms | FileKind::Asic => "Це файл з електронним підписом (КЕП). Перевірка КЕП ще не реалізована.",
        FileKind::Docx | FileKind::LegacyWord => "Це документ Microsoft Word. Його конвертація ще не реалізована.",
        FileKind::Image => "Це зображення. Його конвертація в PDF ще не реалізована.",
        FileKind::Pdf | FileKind::Unknown => "Файл не схожий на PDF.",
    }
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

fn size_text(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 { format!("{kb:.0} КБ") } else { format!("{:.1} МБ", kb / 1024.0) }
}

/// Системний шрифт Windows: звичний вигляд і повна кирилиця.
fn setup_style(ctx: &egui::Context) {
    let fonts_dir = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join("Fonts");
    if let Ok(bytes) = std::fs::read(Path::new(&fonts_dir).join("segoeui.ttf")) {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(bytes)));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "segoe".into());
        ctx.set_fonts(fonts);
    }
    // Ctrl+C належить виділенню в документі, а не написам інтерфейсу.
    ctx.all_styles_mut(|s| s.interaction.selectable_labels = false);
    // Ctrl+/- змінює масштаб документа, а не інтерфейсу.
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
}
