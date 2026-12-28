//! Панель «Підписати КЕП»: вибір ключа й формату, пароль, розміщення видимої відмітки.

use super::{client, now, visual_badge};
use crate::{
    config::{KepSettings, KeyKind},
    look,
    pdf_engine::{
        DocId,
        page_model::Page,
        stamping::{Badge, BadgeLook, Picture, StampRequest},
    },
    pdf_writer::Fonts,
    stamps::{Grid, Rect, ink_finder::Ink, ink_finder::TOLERANCE, moved},
    viewer::Overlay,
};
use eframe::egui::{self, ColorImage, Key, RichText, TextureHandle, TextureOptions, Ui};
use kep_helper::{Failure, Format, Signer, Status, Trouble};
use std::{path::Path, sync::Arc};
use zeroize::Zeroizing;

/// Відмітка, яку розміщують на сторінці.
struct Draft {
    look: BadgeLook,
    page: usize,
    /// Місце на сітці сторінки; `None` - ще не поставлено.
    rect: Option<Rect>,
    /// Користувач поставив відмітку сам.
    manual: bool,
    /// Сторінка, яку просили перевірити, і що там знайдено.
    asked: Option<Page>,
    ink: Option<Arc<Ink>>,
    texture: Option<TextureHandle>,
    asked_scale: [f32; 2],
}

enum State {
    /// Ключ закрито.
    Idle,
    Opening,
    /// Ключ відкрито: лишилося підписати.
    Ready(Box<Signer>),
    Signing(Box<Signer>),
}

pub struct Panel {
    /// Документ, для якого відкрито панель.
    doc: Option<DocId>,
    focus: bool,
    password: Zeroizing<String>,
    /// Ключі вибраного контейнера JKS.
    aliases: Vec<String>,
    /// Пристрої: тип носія та назва. `None` - ще не знайдено.
    devices: Option<Result<Vec<(String, String)>, String>>,
    looking: bool,
    authorities: Vec<String>,
    state: State,
    error: Option<String>,
    /// Сервер позначок часу не відповів.
    no_timestamp: bool,
    draft: Option<Draft>,
}

pub enum Answer {
    Close,
    PickKey,
    FindDevices,
    OpenKey(Zeroizing<String>),
    Sign { timestamp: bool },
    Settings(KepSettings),
    GoTo(usize),
}

/// Що показано у вікні поруч із панеллю.
#[derive(Clone, Copy)]
pub struct Shown {
    pub current: usize,
    /// Остання сторінка самого документа, без протоколу.
    pub last: usize,
    pub count: usize,
}

impl Panel {
    pub fn new() -> Self {
        Self {
            doc: None,
            focus: false,
            password: Zeroizing::default(),
            aliases: Vec::new(),
            devices: None,
            looking: false,
            authorities: Vec::new(),
            state: State::Idle,
            error: None,
            no_timestamp: false,
            draft: None,
        }
    }

    pub fn doc(&self) -> Option<&DocId> {
        self.doc.as_ref()
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.state, State::Opening | State::Signing(_))
    }

    pub fn show_up(&mut self, doc: DocId) {
        *self = Self { doc: Some(doc), focus: true, ..Self::new() };
        // У надавача буває кілька назв; перша - поточна.
        self.authorities = client::authorities(&client::default_store()).into_iter().filter_map(|a| a.issuer_cns.into_iter().next()).collect();
        self.authorities.sort();
        if !client::is_available() {
            self.error = Some(client::no_library().into());
        }
    }

    /// Забуває пароль і відмітку. Ключ закриває застосунок.
    pub fn close(&mut self) {
        *self = Self::new();
    }

    pub fn set_aliases(&mut self, aliases: Vec<String>) {
        self.aliases = aliases;
    }

    pub fn set_devices(&mut self, devices: Result<Vec<(String, String)>, String>) {
        self.devices = Some(devices);
        self.looking = false;
    }

    /// Ключ відкрито або ні. `true` - можна одразу підписувати.
    pub fn key_opened(&mut self, result: Result<Signer, Failure>, badge: bool, last: usize) -> bool {
        match result {
            Ok(owner) => {
                self.state = State::Ready(Box::new(owner));
                self.focus = false;
                if badge {
                    self.add_badge(last);
                }
                !badge
            }
            Err(e) => {
                self.state = State::Idle;
                self.focus = true;
                self.error = Some(match e.trouble {
                    Trouble::Password => tr!("Невірний пароль, або вибраний файл не є ключем.", "Wrong password, or the chosen file is not a key.").into(),
                    _ => e.text,
                });
                false
            }
        }
    }

    pub fn signing(&mut self) {
        self.error = None;
        self.no_timestamp = false;
        self.state = match std::mem::replace(&mut self.state, State::Idle) {
            State::Ready(owner) => State::Signing(owner),
            other => other,
        };
    }

    /// Підписати не вдалося; ключ лишається відкритим.
    pub fn failed(&mut self, e: Failure) {
        self.no_timestamp = e.trouble == Trouble::Timestamp;
        self.error = Some(if self.no_timestamp { trf!("Сервер позначок часу не відповів. {}", "The timestamp server did not respond. {}", e.text) } else { e.text });
        self.ready_again();
    }

    /// Користувач відмовився вибирати, куди записати підпис.
    pub fn ready_again(&mut self) {
        self.state = match std::mem::replace(&mut self.state, State::Idle) {
            State::Signing(owner) => State::Ready(owner),
            other => other,
        };
    }

    fn owner(&self) -> Option<&Signer> {
        match &self.state {
            State::Ready(owner) | State::Signing(owner) => Some(owner),
            _ => None,
        }
    }

    fn render_badge(&self) -> Option<Result<BadgeLook, String>> {
        let owner = self.owner()?;
        let look = Fonts::load().and_then(|f| visual_badge::render(&f, owner, &now()));
        Some(look.map(|(pdf, rect)| BadgeLook { pdf: pdf.into(), rect }))
    }

    fn add_badge(&mut self, page: usize) {
        match self.render_badge() {
            Some(Ok(look)) => {
                self.draft = Some(Draft {
                    look,
                    page,
                    rect: None,
                    manual: false,
                    asked: None,
                    ink: None,
                    texture: None,
                    asked_scale: [0.0; 2],
                });
            }
            Some(Err(e)) => self.error = Some(e),
            None => {}
        }
    }

    /// Відмітка для вшивання: з поточним часом, на вибраному місці.
    /// `Err` - місце ще не визначено.
    pub fn badge(&self) -> Result<Option<Badge>, ()> {
        let Some(draft) = &self.draft else { return Ok(None) };
        let rect = draft.rect.ok_or(())?;
        let look = self.render_badge().and_then(Result::ok).unwrap_or_else(|| draft.look.clone());
        Ok(Some(Badge { look, page: draft.page, at: [rect[0], rect[1]] }))
    }

    /// Сторінка, на якій зараз стоїть відмітка.
    pub fn badge_page(&self) -> Option<usize> {
        self.draft.as_ref().map(|d| d.page)
    }

    /// Просить потрібні картинки й повертає макет відмітки. `page` і `size` - сторінка з `badge_page`.
    pub fn layout(&mut self, page: Page, size: [f32; 2], zoom: f32, mut send: impl FnMut(StampRequest)) -> Option<Overlay> {
        let doc = self.doc.clone()?;
        let draft = self.draft.as_mut()?;
        let grid = Grid::of(size);
        if draft.asked != Some(page) {
            (draft.asked, draft.ink, draft.rect, draft.manual) = (Some(page), None, None, false);
            send(StampRequest::Page { doc, page });
        }
        let scale = grid.scale.map(|s| s * zoom);
        if draft.asked_scale != scale {
            draft.asked_scale = scale;
            send(StampRequest::Badge { look: draft.look.clone(), scale });
        }
        let rect = draft.rect?;
        let warn = draft.ink.as_ref().is_some_and(|i| i.score(rect, 0.0) > TOLERANCE);
        Some(Overlay { id: 0, page: draft.page, texture: draft.texture.as_ref()?.id(), rect: grid.to_view(rect), warn, standing: None })
    }

    /// Рушій перевірив сторінку: ставимо відмітку на вільне місце.
    pub fn receive_page(&mut self, page: Page, size: [f32; 2], ink: Option<Arc<Ink>>) {
        let Some(draft) = self.draft.as_mut().filter(|d| d.asked == Some(page) && d.ink.is_none()) else { return };
        let ink = ink.unwrap_or_else(|| Arc::new(Ink::new([1, 1], &[255])));
        let grid = Grid::of(size);
        if !draft.manual {
            draft.rect = Some(grid.clamp(ink.place(grid.home(draft.look.rect), 0.0, false)));
        }
        draft.ink = Some(ink);
    }

    pub fn receive_badge(&mut self, ctx: &egui::Context, picture: Result<Picture, String>) {
        let Some(draft) = &mut self.draft else { return };
        match picture {
            Ok(p) => {
                let image = ColorImage::from_rgba_unmultiplied(p.size.map(|v| v as usize), &p.rgba);
                draft.texture = Some(ctx.load_texture("kep-badge", image, TextureOptions::LINEAR));
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// `at` - новий лівий верхній кут у пунктах сторінки.
    pub fn drag(&mut self, size: [f32; 2], at: [f32; 2]) {
        let grid = Grid::of(size);
        if let Some((draft, rect)) = self.draft.as_mut().and_then(|d| d.rect.map(|r| (d, r))) {
            let to = [at[0] / grid.scale[0], grid.size[1] - at[1] / grid.scale[1] - (rect[3] - rect[1])];
            draft.rect = Some(grid.clamp(moved(rect, [to[0] - rect[0], to[1] - rect[1]])));
            draft.manual = true;
        }
    }

    /// Вміст бічної панелі. `keys` - чи належить `Enter` панелі.
    pub fn show(&mut self, ui: &mut Ui, settings: &KepSettings, shown: Shown, keys: bool) -> Vec<Answer> {
        let mut answers = Vec::new();
        let mut new = settings.clone();
        if look::panel_title(ui, tr!("Підписати КЕП", "Sign electronically"), tr!("Закрити (Esc)", "Close (Esc)")) {
            answers.push(Answer::Close);
        }
        ui.add_space(6.0);
        let opened = self.owner().is_some();
        ui.add_enabled_ui(!opened && !self.is_busy(), |ui| self.key_fields(ui, &mut new, &mut answers));
        ui.separator();
        ui.add_enabled_ui(!self.is_busy(), |ui| self.output_fields(ui, &mut new, shown, &mut answers));
        ui.separator();

        if let Some(owner) = self.owner() {
            ui.label(RichText::new(&owner.name).strong());
            ui.label(RichText::new(&owner.issuer).weak());
            if owner.status != Status::Valid {
                ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {}", owner.note));
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_space(6.0);
        let button = |ui: &Ui, text: &str| look::primary(ui, text);
        let enter = keys
            && ui.input(|i| i.modifiers.is_none() && i.key_pressed(Key::Enter))
            && ui.memory(|m| m.focused().is_none());
        match &self.state {
            State::Opening | State::Signing(_) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if matches!(self.state, State::Opening) { tr!("Читання ключа...", "Reading the key...") } else { tr!("Підписання...", "Signing...") });
                });
            }
            State::Idle => {
                let chosen = match new.key {
                    KeyKind::File => !new.key_path.is_empty(),
                    KeyKind::Device => !new.media_device.is_empty(),
                };
                let ready = keys && chosen && !self.password.is_empty();
                let main = button(ui, tr!("Підписати", "Sign"));
                let clicked = look::wide(ui, ready, 38.0, main).on_hover_text("Enter").clicked();
                if ready && (clicked || enter) {
                    self.error = None;
                    self.state = State::Opening;
                    answers.push(Answer::OpenKey(std::mem::take(&mut self.password)));
                }
            }
            State::Ready(_) => {
                let placed = self.badge().is_ok();
                if self.draft.is_some() {
                    let covers = self.draft.as_ref().is_some_and(|d| {
                        d.ink.as_ref().zip(d.rect).is_some_and(|(i, r)| i.score(r, 0.0) > TOLERANCE)
                    });
                    if covers {
                        ui.colored_label(ui.visuals().warn_fg_color, tr!("⚠ Відмітка закриває вміст сторінки.", "⚠ The mark covers the page content."));
                    }
                    ui.label(tr!("Перетягніть відмітку мишею, якщо потрібно, і підпишіть.", "Drag the mark with the mouse if needed, then sign."));
                }
                let text = if self.no_timestamp { tr!("Спробувати ще раз", "Try again") } else { tr!("Підписати", "Sign") };
                let main = button(ui, text);
                if look::wide(ui, keys && placed, 38.0, main).on_hover_text("Enter").clicked() || enter && placed {
                    answers.push(Answer::Sign { timestamp: true });
                }
                if self.no_timestamp {
                    ui.label(RichText::new(tr!("Без позначки часу підпис складніше перевірити після завершення строку сертифіката.", "Without a timestamp the signature is harder to verify after the certificate expires.")).weak());
                    let plain = egui::Button::new(tr!("Підписати без позначки часу", "Sign without a timestamp"));
                    if look::wide(ui, placed, 32.0, plain).clicked() {
                        answers.push(Answer::Sign { timestamp: false });
                    }
                }
            }
        }
        if new != *settings {
            answers.push(Answer::Settings(new));
        }
        answers
    }

    fn key_fields(&mut self, ui: &mut Ui, new: &mut KepSettings, answers: &mut Vec<Answer>) {
        ui.label(look::bold(tr!("Ключ", "Key"), 14.0));
        ui.horizontal(|ui| {
            ui.radio_value(&mut new.key, KeyKind::File, tr!("Файл", "File"));
            ui.radio_value(&mut new.key, KeyKind::Device, tr!("Токен або карта", "Token or card"));
        });
        match new.key {
            KeyKind::File => {
                ui.horizontal(|ui| {
                    if ui.button(tr!("Вибрати...", "Choose...")).clicked() {
                        answers.push(Answer::PickKey);
                    }
                    let name = Path::new(&new.key_path).file_name().map(|n| n.to_string_lossy().into_owned());
                    ui.add(egui::Label::new(name.unwrap_or_else(|| tr!("файл не вибрано", "no file chosen").into())).truncate())
                        .on_hover_text(&new.key_path);
                });
                // Дані з налаштувань можуть стосуватися вже заміненого контейнера.
                if let Some(first) = self.aliases.first()
                    && !self.aliases.contains(&new.key_alias)
                {
                    new.key_alias = first.clone();
                }
                if self.aliases.len() > 1 {
                    combo(ui, "kep-alias", &mut new.key_alias, &self.aliases, None);
                }
            }
            KeyKind::Device => {
                if self.devices.is_none() && !self.looking {
                    answers.push(Answer::FindDevices);
                    self.looking = true;
                }
                match &self.devices {
                    Some(Err(e)) => {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    Some(Ok(list)) if !list.is_empty() => {
                        if !list.iter().any(|(k, d)| *k == new.media_kind && *d == new.media_device) {
                            (new.media_kind, new.media_device) = list[0].clone();
                        }
                        egui::ComboBox::from_id_salt("kep-device").width(ui.available_width()).selected_text(&new.media_device).show_ui(ui, |ui| {
                            for (kind, device) in list {
                                let chosen = *kind == new.media_kind && *device == new.media_device;
                                if ui.selectable_label(chosen, format!("{device} ({kind})")).clicked() {
                                    (new.media_kind, new.media_device) = (kind.clone(), device.clone());
                                }
                            }
                        });
                    }
                    None => {
                        ui.label(tr!("Пошук токенів і карт...", "Looking for tokens and cards..."));
                    }
                    _ => {
                        ui.label(tr!("Токенів і карт не знайдено.", "No tokens or cards found."));
                    }
                }
                if ui.small_button(tr!("Оновити список", "Refresh the list")).clicked() {
                    self.devices = None;
                }
            }
        }
        ui.horizontal(|ui| {
            ui.label(tr!("Пароль:", "Password:"));
            let field = egui::TextEdit::singleline(&mut *self.password).password(true).desired_width(f32::INFINITY);
            let field = ui.add(field);
            if std::mem::take(&mut self.focus) {
                field.request_focus();
            }
        });
        ui.label(RichText::new(tr!("Пароль не зберігається.", "The password is not stored.")).weak());
        ui.collapsing(tr!("Надавач послуг", "Trust service provider"), |ui| {
            ui.label(RichText::new(tr!("Потрібен, лише якщо сертифікат ключа не знаходиться сам.", "Needed only if the key certificate is not found automatically.")).weak());
            combo(ui, "kep-authority", &mut new.authority, &self.authorities, Some(tr!("Визначити автоматично", "Detect automatically")));
        });
    }

    fn output_fields(&mut self, ui: &mut Ui, new: &mut KepSettings, shown: Shown, answers: &mut Vec<Answer>) {
        ui.label(look::bold(tr!("Результат", "Result"), 14.0));
        for (format, text, hint) in [
            (Format::Enveloped, tr!("Один файл .pdf.p7s", "One .pdf.p7s file"), tr!("Документ усередині підпису", "The document is inside the signature")),
            (Format::Detached, tr!("PDF та окремий .p7s", "PDF and a separate .p7s"), tr!("Обидва файли треба передавати разом", "Both files must be sent together")),
            (Format::Asic, tr!("Контейнер .asice", ".asice container"), tr!("Формат ASiC-E", "ASiC-E format")),
        ] {
            look::choice(ui, &mut new.format, format, text).on_hover_text(hint);
        }
        ui.add_space(4.0);
        ui.checkbox(&mut new.badge, tr!("Видима відмітка про КЕП на сторінці", "Visible signature mark on the page"));
        if self.owner().is_some() {
            match (new.badge, self.draft.is_some()) {
                (true, false) => self.add_badge(shown.last),
                (false, true) => self.draft = None,
                _ => {}
            }
        }
        let Some(draft) = &mut self.draft else { return };
        let before = draft.page;
        ui.horizontal(|ui| {
            ui.label(tr!("Сторінка:", "Page:"));
            let mut number = draft.page + 1;
            if ui.add(egui::DragValue::new(&mut number).range(1..=shown.count)).changed() {
                draft.page = number - 1;
            }
            if ui.small_button(tr!("Поточна", "Current")).clicked() {
                draft.page = shown.current;
            }
            if ui.small_button(tr!("Остання", "Last")).clicked() {
                draft.page = shown.last;
            }
        });
        if draft.page != before {
            answers.push(Answer::GoTo(draft.page));
        }
    }
}

/// Список назв; `none` - підпис для порожнього значення.
fn combo(ui: &mut Ui, id: &str, value: &mut String, list: &[String], none: Option<&str>) {
    let title = if value.is_empty() { none.unwrap_or_default().to_owned() } else { value.clone() };
    egui::ComboBox::from_id_salt(id).width(ui.available_width()).truncate().selected_text(title).show_ui(ui, |ui| {
        if let Some(none) = none {
            ui.selectable_value(value, String::new(), none);
        }
        for item in list {
            ui.selectable_value(value, item.clone(), item);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stamps::A4;
    use eframe::egui::Modifiers;

    const SHOWN: Shown = Shown { current: 0, last: 1, count: 3 };

    fn frame(ctx: &egui::Context, panel: &mut Panel, settings: &KepSettings, events: Vec<egui::Event>) -> Vec<Answer> {
        let mut answers = Vec::new();
        let input = egui::RawInput { events, ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| answers.extend(panel.show(ui, settings, SHOWN, true)));
        output.textures_delta.clear();
        answers
    }

    fn enter() -> egui::Event {
        egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    fn owner() -> Signer {
        Signer { name: "Тест".into(), serial: "01".into(), ..Default::default() }
    }

    #[test]
    fn password_and_enter_sign_at_once() {
        let ctx = egui::Context::default();
        let settings = KepSettings { key_path: r"C:\keys\Key-6.dat".into(), ..Default::default() };
        let mut panel = Panel::new();
        panel.show_up("d".into());
        frame(&ctx, &mut panel, &settings, vec![]);
        assert!(!frame(&ctx, &mut panel, &settings, vec![enter()]).iter().any(|a| matches!(a, Answer::OpenKey(_))));
        panel.focus = true;
        frame(&ctx, &mut panel, &settings, vec![]);
        let answers = frame(&ctx, &mut panel, &settings, vec![egui::Event::Text("пароль".into()), enter()]);
        let [Answer::OpenKey(password)] = &answers[..] else { panic!("{}", answers.len()) };
        assert_eq!(**password, "пароль");
        assert!(panel.password.is_empty() && panel.is_busy(), "пароль не лишається в панелі");
        // Другий Enter, поки ключ читається, нічого не робить.
        assert!(frame(&ctx, &mut panel, &settings, vec![enter()]).is_empty());

        assert!(!panel.key_opened(Err(Failure { trouble: Trouble::Password, text: String::new() }), false, 1));
        assert!(!panel.is_busy() && panel.error.is_some());
        assert!(panel.key_opened(Ok(owner()), false, 1));
        assert!(panel.badge().is_ok_and(|b| b.is_none()));
        // Без сервера позначок часу можна підписати ще раз, ключ лишився відкритим.
        panel.signing();
        panel.failed(Failure { trouble: Trouble::Timestamp, text: "немає зв'язку".into() });
        assert!(matches!(frame(&ctx, &mut panel, &settings, vec![enter()])[..], [Answer::Sign { timestamp: true }]));
    }

    #[test]
    fn badge_waits_for_a_place_and_can_be_moved() {
        let ctx = egui::Context::default();
        let settings = KepSettings { badge: true, ..Default::default() };
        let mut panel = Panel::new();
        panel.show_up("d".into());
        assert!(!panel.key_opened(Ok(owner()), true, SHOWN.last), "спершу треба побачити відмітку");
        assert_eq!(panel.badge_page(), Some(1));
        assert!(panel.badge().is_err());
        assert!(frame(&ctx, &mut panel, &settings, vec![enter()]).is_empty());

        let page = Page::main(1);
        let mut sent = Vec::new();
        panel.layout(page, A4, 1.0, |r| sent.push(r));
        assert!(matches!(sent[..], [StampRequest::Page { .. }, StampRequest::Badge { .. }]));
        // Низ сторінки зайнято текстом: відмітка піднімається над ним.
        let gray: Vec<u8> = (0..842 * 595).map(|i| if i / 595 > 700 && i / 595 % 4 < 2 { 0 } else { 255 }).collect();
        panel.receive_page(page, A4, Some(Arc::new(Ink::new([595, 842], &gray))));
        let placed = panel.badge().unwrap().unwrap();
        assert!(placed.page == 1 && placed.at[1] > 130.0, "{:?}", placed.at);
        panel.receive_badge(&ctx, Ok(Picture { rect: placed.look.rect, empty: 0.0, bare: false, size: [1, 1], rgba: vec![255; 4] }));
        let overlay = panel.layout(page, A4, 1.0, |_| {}).unwrap();
        assert!(overlay.page == 1 && !overlay.warn);
        panel.drag(A4, [40.0, 50.0]);
        let moved = panel.badge().unwrap().unwrap().at;
        assert!((moved[0] - 40.0).abs() < 0.1 && moved[1] > 600.0, "{moved:?}");
        assert!(matches!(frame(&ctx, &mut panel, &settings, vec![enter()])[..], [Answer::Sign { timestamp: true }]));
    }
}
