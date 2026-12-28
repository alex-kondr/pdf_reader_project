//! Область перегляду: безперервна стрічка сторінок, зум, прокручування, кеш текстур.

use crate::{
    links::{self, Link},
    look,
    pdf_engine::{
        DocId, PageSize, RenderRequest, RenderedImage,
        page_model::{Page, PageModel, Pages},
        text_layer::PtRect,
    },
    selection::{Lasso, Place, Selection, Unit},
};
use eframe::egui::{
    self, Color32, ColorImage, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, pos2,
    vec2,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

/// Точок інтерфейсу на пункт PDF за масштабу 100%.
const POINTS_PER_PT: f64 = 96.0 / 72.0;
pub const MIN_ZOOM: f64 = 0.1;
pub const MAX_ZOOM: f64 = 16.0;
const GAP: f64 = 12.0;
const BAR: f32 = 12.0;
/// Найдовша сторона текстури цілої сторінки. Для більшого зуму різку картинку
/// дає окрема текстура лише видимої ділянки.
const MAX_WHOLE_PAGE: f64 = 3000.0;
const DETAIL_GRID: f64 = 256.0;
const PREFETCH: usize = 2;
/// Стільки секунд курсор має побути над сторінкою, щоб її варто було розпізнати наперед.
const REST: f64 = 0.3;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Zoom {
    /// По ширині, але не більше 140%.
    Auto,
    FitWidth,
    FitPage,
    Custom(f64),
}

/// Що саме було на екрані: масштаб і місце на поточній сторінці.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spot {
    zoom: Zoom,
    /// У пунктах: від середини стрічки та від верху сторінки до верху області перегляду.
    at: [f64; 2],
}

/// Геометрія стрічки сторінок. Координати в точках інтерфейсу, f64: на великому
/// зумі тисячі сторінок f32 уже втрачає цілі пікселі.
struct Layout {
    /// Справжні розміри.
    sizes: Arc<[PageSize]>,
    /// У скільки разів збільшити кожну сторінку, щоб усі були завширшки однакові.
    factors: Vec<f64>,
    /// Сума висот усіх попередніх сторінок у пунктах, уже зрівняних.
    offsets: Vec<f64>,
    max_width: f64,
}

impl Layout {
    fn new(sizes: Arc<[PageSize]>) -> Self {
        let factors = even_out(&sizes);
        let mut sum = 0.0;
        let mut offsets = Vec::with_capacity(sizes.len() + 1);
        for (s, f) in sizes.iter().zip(&factors) {
            offsets.push(sum);
            sum += f64::from(s[1]) * f;
        }
        offsets.push(sum);
        let max_width = sizes.iter().zip(&factors).map(|(s, f)| f64::from(s[0]) * f).fold(1.0, f64::max);
        Self { sizes, factors, offsets, max_width }
    }

    /// Розмір, у якому сторінку показано.
    fn size(&self, page: usize, scale: f64) -> [f64; 2] {
        self.sizes[page].map(|v| f64::from(v) * self.factors[page] * scale)
    }

    fn top(&self, page: usize, scale: f64) -> f64 {
        self.offsets[page] * scale + GAP * (page + 1) as f64
    }

    fn height(&self, page: usize, scale: f64) -> f64 {
        self.size(page, scale)[1]
    }

    fn total(&self, scale: f64) -> Vec2F64 {
        let n = self.sizes.len();
        Vec2F64 { x: self.max_width * scale + 2.0 * GAP, y: self.offsets[n] * scale + GAP * (n + 1) as f64 }
    }

    /// Сторінка, що містить `y` (або найближча вище).
    fn page_at(&self, y: f64, scale: f64) -> usize {
        let (mut lo, mut hi) = (0, self.sizes.len());
        while hi - lo > 1 {
            let mid = usize::midpoint(lo, hi);
            if self.top(mid, scale) <= y { lo = mid } else { hi = mid }
        }
        lo
    }
}

/// Множники, з якими сторінки різного розміру виглядають однаковими: зразок - найчастіший аркуш документа.
/// Книжкові сторінки мають ширину зразка, альбомні - його довшу сторону, як той самий аркуш на боці.
fn even_out(sizes: &[PageSize]) -> Vec<f64> {
    let sides = |s: &PageSize| [s[0].min(s[1]), s[0].max(s[1])];
    // Розміри, що різняться частками пункта, - той самий аркуш.
    let kind = |s: &PageSize| sides(s).map(|v| v.round() as i32);
    let mut kinds: HashMap<[i32; 2], usize> = HashMap::new();
    sizes.iter().for_each(|s| *kinds.entry(kind(s)).or_default() += 1);
    // Порівну - ближчий до А4.
    let far = |k: &[i32; 2]| (k[0] - 595).abs() + (k[1] - 842).abs();
    let common = kinds.iter().max_by_key(|(k, n)| (**n, -far(k), **k)).map(|(k, _)| *k);
    let factor = |s: &PageSize| match common {
        Some(c) if c != kind(s) => f64::from(c[usize::from(s[0] > s[1])]) / f64::from(s[0]),
        _ => 1.0,
    };
    sizes.iter().map(factor).collect()
}

#[derive(Clone, Copy, Default)]
struct Vec2F64 {
    x: f64,
    y: f64,
}

/// Що документ просить зробити після кадру.
#[derive(Debug, PartialEq)]
pub enum Action {
    LoadText(usize),
    LassoStarted,
    Lasso { page: usize, rect: PtRect },
    /// Користувач намагався виділити текст на сторінці, де його немає.
    NoText,
    Copy,
    CopyTable,
    SelectAll,
    /// Штамп перетягнуто; `at` - лівий верхній кут у пунктах першої сторінки.
    StampMoved { id: usize, at: [f32; 2] },
    /// Штамп відпустили.
    StampDropped { id: usize },
    /// Клацнули по посиланню; адресу вже перевірено.
    OpenLink(String),
}

/// Штамп поверх першої сторінки, який можна перетягнути.
#[derive(Clone, Copy, Debug)]
pub struct Overlay {
    pub id: usize,
    /// На якій сторінці стоїть.
    pub page: usize,
    pub texture: egui::TextureId,
    /// У пунктах сторінки, вісь Y згори вниз.
    pub rect: PtRect,
    /// Штамп закриває вміст сторінки.
    pub warn: bool,
    /// Штамп уже є на сторінці, ось тут. Його малює сама сторінка, доки його не зрушили.
    pub standing: Option<PtRect>,
}

#[derive(Clone, Copy)]
enum Drag {
    Select { from: Place, unit: Unit },
    Lasso(Lasso),
    /// `grab` - за яке місце тримають штамп.
    Stamp { id: usize, grab: [f32; 2] },
}

pub struct View {
    model: PageModel,
    /// Сторінки, для яких побудовано `layout`.
    shown: Pages,
    layout: Layout,
    pub zoom: Zoom,
    /// Точок інтерфейсу на пункт звичайної сторінки документа; 0 до першого показу.
    scale: f64,
    /// Сторінка, з якої почнеться перший показ.
    start: usize,
    start_at: Option<[f64; 2]>,
    scroll: Vec2F64,
    viewport: Vec2F64,
    pub selection: Selection,
    drag: Option<Drag>,
    pub actions: Vec<Action>,
    /// Знайдене пошуком: сторінка, місце, чи це поточний результат. Задається щокадру.
    pub marks: Vec<(usize, PtRect, bool)>,
    /// Макет штампів; задається щокадру.
    pub overlays: Vec<Overlay>,
    /// Посилання сторінок, текст яких уже прочитано.
    links: HashMap<Page, Vec<Link>>,
    /// Над якою сторінкою курсор, відколи і де тоді стояла стрічка.
    rest: Option<(usize, f64, f64)>,
}

impl View {
    pub fn new(sizes: Arc<[PageSize]>) -> Self {
        let model = PageModel::new(sizes.clone());
        Self {
            shown: model.pages().clone(),
            model,
            layout: Layout::new(sizes),
            zoom: Zoom::Auto,
            scale: 0.0,
            start: 0,
            start_at: None,
            scroll: Vec2F64::default(),
            viewport: Vec2F64::default(),
            selection: Selection::default(),
            drag: None,
            actions: Vec::new(),
            marks: Vec::new(),
            overlays: Vec::new(),
            links: HashMap::new(),
            rest: None,
        }
    }

    pub fn model(&self) -> &PageModel {
        &self.model
    }

    /// Змінює сторінки; те, що користувач читає, лишається на місці.
    pub fn edit<R>(&mut self, change: impl FnOnce(&mut PageModel) -> R) -> R {
        let result = change(&mut self.model);
        self.relayout();
        result
    }

    /// Документ тепер живе у щойно збереженому файлі з тими самими сторінками.
    pub fn saved(&mut self, sizes: Arc<[PageSize]>) {
        self.model = PageModel::new(sizes);
        if self.model.pages().len() == self.shown.len() {
            // Порядок той самий, змінилися лише джерела.
            self.shown = self.model.pages().clone();
        }
        self.links.clear();
        self.relayout();
    }

    /// Адреси, які відкривати не можна, відкидаються.
    pub fn set_links(&mut self, page: Page, links: Vec<Link>) {
        let safe = links.into_iter().filter_map(|l| Some(Link { address: links::safe(&l.address)?, ..l }));
        self.links.insert(page, safe.collect());
    }

    fn link_at(&self, Place { page, at: [x, y] }: Place) -> Option<&str> {
        let hit = |r: PtRect| (r[0]..=r[2]).contains(&x) && (r[1]..=r[3]).contains(&y);
        self.links.get(&self.shown[page])?.iter().rev().find(|l| hit(l.rect)).map(|l| &*l.address)
    }

    fn relayout(&mut self) {
        let old = std::mem::replace(&mut self.shown, self.model.pages().clone());
        if old == self.shown {
            return;
        }
        let page = self.current_page();
        let inside = (self.scroll.y - self.layout.top(page, self.scale)) / self.layout.factors[page];
        // Якщо поточну сторінку видалено, лишаємося біля найближчої попередньої.
        let place = |p: &Page| self.shown.iter().position(|s| s.is_same_sheet(p));
        let kept = old[..=page].iter().rev().find_map(place).unwrap_or(0);
        self.layout = Layout::new(self.model.sizes());
        self.scroll.y = self.layout.top(kept, self.scale) + inside * self.layout.factors[kept];
        (self.selection, self.drag) = (Selection::default(), None);
    }

    pub fn page(&self, index: usize) -> Page {
        self.shown[index]
    }

    pub fn page_count(&self) -> usize {
        self.layout.sizes.len()
    }

    pub fn page_size(&self, page: usize) -> PageSize {
        self.layout.sizes[page]
    }

    /// Сторінки, які зараз на екрані.
    pub fn visible(&self) -> std::ops::Range<usize> {
        if self.scale <= 0.0 {
            return 0..0;
        }
        let page = |y| self.layout.page_at(y, self.scale);
        page(self.scroll.y)..page(self.scroll.y + self.viewport.y) + 1
    }

    /// Точок інтерфейсу на справжній пункт сторінки; 0 до першого показу.
    pub fn scale(&self, page: usize) -> f64 {
        self.scale * self.layout.factors[page]
    }

    pub fn zoom_factor(&self) -> f64 {
        self.scale / POINTS_PER_PT
    }

    pub fn current_page(&self) -> usize {
        if self.scale <= 0.0 {
            return self.start.min(self.page_count() - 1);
        }
        self.layout.page_at(self.scroll.y + self.viewport.y * 0.4, self.scale)
    }

    pub fn go_to(&mut self, page: usize) {
        let page = page.min(self.page_count() - 1);
        // Без масштабу місця сторінки ще не знаємо.
        (self.start, self.start_at) = (page, None);
        self.scroll.y = self.layout.top(page, self.scale) - GAP;
    }

    /// `None` до першого показу.
    pub fn spot(&self) -> Option<Spot> {
        let middle = self.layout.total(self.scale).x.max(self.viewport.x) / 2.0;
        let x = (self.scroll.x + self.viewport.x / 2.0 - middle) / self.scale;
        let y = (self.scroll.y - self.layout.top(self.current_page(), self.scale)) / self.scale;
        (self.scale > 0.0).then_some(Spot { zoom: self.zoom, at: [x, y] })
    }

    /// Перший показ почнеться з того самого місця сторінки.
    pub fn start_from(&mut self, page: usize, spot: Option<Spot>) {
        self.go_to(page);
        if let Some(spot) = spot {
            (self.zoom, self.start_at) = (spot.zoom, Some(spot.at));
        }
    }

    /// Сторінки, які видно на екрані.
    pub fn shown_pages(&self) -> std::ops::Range<usize> {
        if self.scale <= 0.0 {
            return 0..0;
        }
        self.layout.page_at(self.scroll.y, self.scale)..self.layout.page_at(self.scroll.y + self.viewport.y, self.scale) + 1
    }

    /// Прокручує до місця на сторінці, якщо його не видно.
    pub fn reveal(&mut self, page: usize, rect: PtRect) {
        /// Стільки точок лишається між місцем і краєм області.
        const MARGIN: f64 = 40.0;
        if self.scale <= 0.0 {
            return self.go_to(page);
        }
        let r = rect.map(|v| f64::from(v) * self.scale(page));
        let top = self.layout.top(page, self.scale);
        let seen = top + r[1] >= self.scroll.y + MARGIN && top + r[3] <= self.scroll.y + self.viewport.y - MARGIN;
        if !seen {
            self.scroll.y = top + r[1] - self.viewport.y / 3.0;
        }
        let left = self.page_left(page);
        if left + r[0] < 0.0 || left + r[2] > self.viewport.x {
            self.scroll.x += left + (r[0] + r[2] - self.viewport.x) / 2.0;
        }
        self.clamp_scroll();
    }

    pub fn scroll_by(&mut self, x: f64, y: f64) {
        self.scroll.x += x;
        self.scroll.y += y;
    }

    pub fn scroll_screen(&mut self, screens: f64) {
        self.scroll.y += screens * (self.viewport.y - 40.0).max(20.0);
    }

    pub fn scroll_to_end(&mut self) {
        self.scroll.y = f64::MAX;
    }

    pub fn zoom_by(&mut self, factor: f64) {
        self.zoom = Zoom::Custom((self.zoom_factor() * factor).clamp(MIN_ZOOM, MAX_ZOOM));
    }

    fn target_scale(&self) -> f64 {
        let width = (self.viewport.x - 2.0 * GAP).max(50.0) / self.layout.max_width;
        let zoom = match self.zoom {
            Zoom::FitWidth => width / POINTS_PER_PT,
            Zoom::Auto => (width / POINTS_PER_PT).min(1.4),
            Zoom::FitPage => {
                let [w, h] = self.layout.size(self.current_page(), 1.0);
                let fit = ((self.viewport.x - 2.0 * GAP) / w).min((self.viewport.y - 2.0 * GAP) / h);
                fit / POINTS_PER_PT
            }
            Zoom::Custom(z) => z,
        };
        zoom.clamp(MIN_ZOOM, MAX_ZOOM) * POINTS_PER_PT
    }

    /// Змінює масштаб так, щоб точка документа під `anchor` лишилася на місці.
    fn apply_scale(&mut self, new: f64, anchor: Vec2F64) {
        let old = self.scale;
        self.scale = new;
        if old <= 0.0 {
            if let Some([x, y]) = self.start_at.take() {
                let middle = self.layout.total(new).x.max(self.viewport.x) / 2.0;
                self.scroll.x = x * new + middle - self.viewport.x / 2.0;
                self.scroll.y = self.layout.top(self.start.min(self.page_count() - 1), new) + y * new;
            } else if self.start > 0 {
                self.go_to(self.start);
            }
        }
        if old <= 0.0 || old == new {
            return;
        }
        let y = self.scroll.y + anchor.y;
        let page = self.layout.page_at(y, old);
        let inside = (y - self.layout.top(page, old)) / self.layout.height(page, old);
        self.scroll.y = self.layout.top(page, new) + inside * self.layout.height(page, new) - anchor.y;
        // По горизонталі стрічка відцентрована, тому рахуємо від її середини.
        let center = |scale: f64| self.layout.total(scale).x.max(self.viewport.x) / 2.0;
        let from_center = (self.scroll.x + anchor.x - center(old)) / old;
        self.scroll.x = from_center * new + center(new) - anchor.x;
    }

    fn clamp_scroll(&mut self) {
        let total = self.layout.total(self.scale);
        self.scroll.x = self.scroll.x.clamp(0.0, (total.x - self.viewport.x).max(0.0));
        self.scroll.y = self.scroll.y.clamp(0.0, (total.y - self.viewport.y).max(0.0));
    }

    /// Лівий край сторінки відносно області перегляду.
    fn page_left(&self, page: usize) -> f64 {
        let center = self.viewport.x.max(self.layout.total(self.scale).x) / 2.0 - self.scroll.x;
        center - self.layout.size(page, self.scale)[0] / 2.0
    }

    /// Точка екрана в координатах найближчої сторінки (або заданої).
    fn locate(&self, area: Rect, p: Pos2, page: Option<usize>) -> Place {
        let y = f64::from(p.y - area.min.y) + self.scroll.y;
        let page = page.unwrap_or_else(|| self.layout.page_at(y, self.scale));
        let x = f64::from(p.x - area.min.x) - self.page_left(page);
        let scale = self.scale(page);
        Place { page, at: [(x / scale) as f32, ((y - self.layout.top(page, self.scale)) / scale) as f32] }
    }

    pub fn cancel_lasso(&mut self) -> bool {
        let active = matches!(self.drag, Some(Drag::Lasso(_)));
        if active {
            self.drag = None;
        }
        active
    }

    fn overlay_at(&self, place: Place) -> Option<&Overlay> {
        let [x, y] = place.at;
        let hit = |r: PtRect| (r[0]..=r[2]).contains(&x) && (r[1]..=r[3]).contains(&y);
        self.overlays.iter().rev().find(|o| place.page == o.page && hit(o.rect))
    }

    /// Виділення тексту (ліва кнопка) і рамка (Shift + ліва).
    fn select_with_mouse(&mut self, ui: &Ui, area: Rect, response: &egui::Response, panning: bool) {
        let (pointer, origin, modifiers) =
            ui.input(|i| (i.pointer.interact_pos(), i.pointer.press_origin(), i.modifiers));
        if response.drag_started()
            && let Some(origin) = origin
        {
            let from = self.locate(area, origin, None);
            let left = response.drag_started_by(egui::PointerButton::Primary) && !panning;
            if left && modifiers.shift {
                self.drag = Some(Drag::Lasso(Lasso { from, to: from.at }));
                self.selection.clear();
                self.actions.push(Action::LassoStarted);
            } else if let Some(o) = self.overlay_at(from).filter(|_| left) {
                let grab = [from.at[0] - o.rect[0], from.at[1] - o.rect[1]];
                self.drag = Some(Drag::Stamp { id: o.id, grab });
            } else if left {
                self.selection.clear();
                self.drag = Some(Drag::Select { from, unit: Unit::Char });
            }
        }
        if let (Some(p), true) = (pointer, response.dragged() || response.drag_stopped()) {
            match self.drag {
                Some(Drag::Select { from, unit }) => {
                    // За краєм області документ прокручується сам.
                    let beyond = (p.y - area.max.y).max(0.0) + (p.y - area.min.y).min(0.0);
                    if beyond != 0.0 && response.dragged() {
                        self.scroll_by(0.0, f64::from(beyond * 0.3));
                        ui.ctx().request_repaint();
                    }
                    let to = self.locate(area, p, None);
                    self.selection.select(from, to, unit);
                }
                Some(Drag::Lasso(lasso)) => {
                    let to = self.locate(area, p, Some(lasso.from.page)).at;
                    self.drag = Some(Drag::Lasso(Lasso { to, ..lasso }));
                }
                Some(Drag::Stamp { id, grab }) => {
                    let page = self.overlays.iter().find(|o| o.id == id).map_or(0, |o| o.page);
                    let [x, y] = self.locate(area, p, Some(page)).at;
                    self.actions.push(Action::StampMoved { id, at: [x - grab[0], y - grab[1]] });
                    ui.ctx().request_repaint();
                }
                None => {}
            }
        }
        if response.drag_stopped() {
            match self.drag.take() {
                Some(Drag::Lasso(lasso)) => {
                    let page = lasso.from.page;
                    if let Some(rect) = lasso.rect(self.page_size(page)) {
                        self.actions.push(Action::Lasso { page, rect });
                    }
                }
                Some(Drag::Select { from, .. }) if self.selection.text(from.page).is_some_and(|t| t.is_empty()) => {
                    self.actions.push(Action::NoText);
                }
                Some(Drag::Stamp { id, .. }) => self.actions.push(Action::StampDropped { id }),
                _ => {}
            }
        } else if self.drag.is_none()
            && response.clicked()
            && let Some(p) = pointer
        {
            let at = self.locate(area, p, None);
            if self.overlay_at(at).is_some_and(|o| o.standing.is_none()) {
                // Клацання по штампу текст під ним не чіпає.
            } else if response.triple_clicked() {
                self.selection.select(at, at, Unit::Line);
            } else if response.double_clicked() {
                self.selection.select(at, at, Unit::Word);
            } else {
                self.selection.clear();
                // Друге клацання поспіль виділяє слово і посилання вдруге не відкриває.
                if let Some(address) = self.link_at(at).filter(|_| !panning) {
                    self.actions.push(Action::OpenLink(address.into()));
                }
            }
        }
        for page in self.selection.pending_pages() {
            self.request_text(page);
        }
    }

    /// Меню правої кнопки.
    fn menu(&mut self, response: &egui::Response) {
        let range = self.selection.range();
        response.context_menu(|ui| {
            ui.set_min_width(210.0);
            let mut item = |ui: &mut Ui, enabled, text: &str, keys: &str, hint: &str, action| {
                let button = ui.add_enabled(enabled, egui::Button::new(text).shortcut_text(keys));
                let button = if hint.is_empty() { button } else { button.on_hover_text(hint).on_disabled_hover_text(hint) };
                if button.clicked() {
                    self.actions.push(action);
                    ui.close();
                }
            };
            item(ui, range.is_some(), tr!("Копіювати", "Copy"), "Ctrl+C", "", Action::Copy);
            let hint = tr!("Виділіть таблицю на одній сторінці. Вона вставиться у Word таблицею.", "Select a table on one page. It will be pasted into Word as a table.");
            let single = range.is_some_and(|(a, b)| a.0 == b.0);
            item(ui, single, tr!("Копіювати як таблицю", "Copy as a table"), "", hint, Action::CopyTable);
            ui.separator();
            item(ui, true, tr!("Виділити все", "Select all"), "Ctrl+A", "", Action::SelectAll);
        });
    }

    /// Місце виділення, якщо все воно на одній сторінці.
    pub fn selected_area(&self) -> Option<(usize, PtRect)> {
        /// Рамка таблиці стоїть трохи далі від її тексту.
        const MARGIN: f32 = 8.0;
        let ((page, from), (last, to)) = self.selection.range()?;
        let rects = self.selection.text(page).filter(|_| page == last)?.rects(from..to);
        let all = rects.into_iter().reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
        let [w, h] = self.page_size(page);
        Some((page, [(all[0] - MARGIN).max(0.0), (all[1] - MARGIN).max(0.0), (all[2] + MARGIN).min(w), (all[3] + MARGIN).min(h)]))
    }

    /// Сторінки, які варто розпізнати, якщо це скани; `true` - виділення вже чекає на їхній текст.
    pub fn waiting(&self, now: f64) -> Vec<(usize, bool)> {
        let mut pages: Vec<_> = self.selection.pending_pages().into_iter().map(|p| (p, true)).collect();
        let rested = self.rest.filter(|(_, since, _)| now - since >= REST).map(|r| r.0);
        let selected = self.shown_pages().filter(|p| self.selection.on_page(*p).is_some());
        pages.extend(rested.into_iter().chain(selected).map(|p| (p, false)));
        pages
    }

    /// Чи користувач саме зараз веде мишею виділення.
    pub fn is_selecting(&self) -> bool {
        matches!(self.drag, Some(Drag::Select { .. }))
    }

    fn request_text(&mut self, page: usize) {
        if self.selection.need_text(page) {
            self.actions.push(Action::LoadText(page));
        }
    }

    /// Малює документ. Додає у `wanted` потрібні рендери (спершу видиме).
    /// Повертає `true`, якщо намальовано справжнє зображення першої з видимих сторінок.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        doc: &DocId,
        cache: &mut TextureCache,
        wanted: &mut Vec<RenderRequest>,
    ) -> bool {
        let outer = ui.available_rect_before_wrap();
        let area = Rect::from_min_max(outer.min, outer.max - vec2(BAR, BAR));
        let response = ui.interact(area, ui.scope_id().with("pages"), Sense::click_and_drag());
        let before = (self.scale, self.viewport.x);
        let fresh = self.scale <= 0.0 && self.start_at.is_none();
        self.viewport = Vec2F64 { x: f64::from(area.width()), y: f64::from(area.height()) };

        let hover = ui.input(|i| i.pointer.hover_pos()).filter(|p| response.contains_pointer() && area.contains(*p));
        let mut anchor = Vec2F64::default();
        if let Some(p) = hover {
            let (zoom, scroll) = ui.input(|i| (f64::from(i.zoom_delta()), i.smooth_scroll_delta()));
            if zoom != 1.0 {
                self.zoom_by(zoom);
                anchor = Vec2F64 { x: f64::from(p.x - area.min.x), y: f64::from(p.y - area.min.y) };
            } else {
                self.scroll_by(-f64::from(scroll.x), -f64::from(scroll.y));
            }
        }
        // Ліва кнопка без пробілу виділяє текст.
        let space = ui.input(|i| i.key_down(egui::Key::Space)) && !ui.ctx().egui_wants_keyboard_input();
        if response.dragged_by(egui::PointerButton::Middle) || (space && response.dragged()) {
            let d = response.drag_delta();
            self.scroll_by(-f64::from(d.x), -f64::from(d.y));
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if space && hover.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }

        let target = self.target_scale();
        self.apply_scale(target, anchor);
        // Стрічка буває ширша за вікно через одну альбомну сторінку, а решта сторінок стоїть посередині.
        if fresh || self.zoom == Zoom::FitPage && before != (self.scale, self.viewport.x) {
            self.scroll.x = (self.layout.total(self.scale).x - self.viewport.x) / 2.0;
        }
        self.clamp_scroll();
        self.select_with_mouse(ui, area, &response, space);
        self.menu(&response);
        self.clamp_scroll();
        self.scrollbars(ui, outer, area);
        let hovered = hover.map(|p| self.locate(area, p, None));
        let now = ui.input(|i| i.time);
        self.rest = hovered.map(|h| match self.rest {
            Some(rest) if (rest.0, rest.2) == (h.page, self.scroll.y) => rest,
            _ => {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(REST + 0.02));
                (h.page, now, self.scroll.y)
            }
        });
        if !space && hover.is_some() && !response.dragged_by(egui::PointerButton::Middle) {
            if matches!(self.drag, Some(Drag::Stamp { .. })) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if matches!(self.drag, Some(Drag::Lasso(_))) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            } else if self.drag.is_none() && hovered.is_some_and(|h| self.overlay_at(h).is_some()) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
            } else if let (None, Some(address)) = (self.drag, hovered.and_then(|h| self.link_at(h))) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                // Напис на сторінці може обіцяти одне, а вести посилання - деінде.
                response.clone().on_hover_text_at_pointer(address);
            } else if matches!(self.drag, Some(Drag::Select { .. }))
                || hovered.is_some_and(|h| self.selection.text(h.page).is_some_and(|t| t.is_over(h.at)))
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
            }
        }

        let painter = ui.painter_at(area);
        let ppp = f64::from(ui.ctx().pixels_per_point());
        let first = self.layout.page_at(self.scroll.y, self.scale);
        let mut last = first;
        let mut details = Vec::new();
        let mut painted_first = false;
        let touched = hovered.and_then(|h| Some(self.overlay_at(h)?.id));

        for page in first..self.page_count() {
            let top = self.layout.top(page, self.scale) - self.scroll.y;
            if top > self.viewport.y {
                break;
            }
            last = page;
            let [w, h] = self.layout.size(page, self.scale);
            // Прив'язка до фізичних пікселів, щоб текст не розмивався.
            let snap = |v: f64| (v * ppp).round() / ppp;
            let min = pos2(
                snap(f64::from(area.min.x) + self.page_left(page)) as f32,
                snap(f64::from(area.min.y) + top) as f32,
            );
            let full = [(w * ppp).round().max(1.0), (h * ppp).round().max(1.0)];
            let rect = Rect::from_min_size(min, vec2((full[0] / ppp) as f32, (full[1] / ppp) as f32));

            look::sheet_shadow(&painter, rect, ui.visuals().dark_mode);
            painter.rect_filled(rect, 0.0, Color32::WHITE);
            let whole = whole_page_request(doc, self.shown[page], full);
            let textures = cache.touch(doc, self.shown[page]);
            if let Some(t) = &textures.whole {
                painter.image(t.handle.id(), rect, UNIT_UV, Color32::WHITE);
                painted_first |= page == first;
                // Текст запитуємо лише після картинки, щоб не затримувати показ.
                if hovered.is_some_and(|h| h.page == page) || self.selection.on_page(page).is_some() {
                    self.request_text(page);
                }
            }
            let sharp = textures.whole.as_ref().is_some_and(|t| t.request == whole);

            let full_px = full.map(|v| v as u32);
            if whole.full != full_px {
                let visible = rect.intersect(area);
                let to_px = |p: Pos2| [f64::from(p.x - rect.min.x) * ppp, f64::from(p.y - rect.min.y) * ppp];
                let (a, b) = (to_px(visible.min), to_px(visible.max));
                let fits = textures.detail.as_ref().filter(|t| t.request.full == full_px);
                if let Some(t) = fits {
                    let c = t.request.crop.map(|v| (f64::from(v) / ppp) as f32);
                    let at = Rect::from_min_size(rect.min + vec2(c[0], c[1]), vec2(c[2], c[3]));
                    painter.image(t.handle.id(), at, UNIT_UV, Color32::WHITE);
                }
                let covered = fits.is_some_and(|t| {
                    let c = t.request.crop.map(f64::from);
                    c[0] <= a[0] + 0.5 && c[1] <= a[1] + 0.5 && c[0] + c[2] >= b[0] - 0.5 && c[1] + c[3] >= b[1] - 0.5
                });
                if !covered && visible.is_positive() {
                    details.push(detail_request(doc, self.shown[page], full_px, a, b));
                }
            }
            if !sharp {
                wanted.push(whole);
            }
            let to_screen = |r: PtRect| {
                let v = r.map(|v| (f64::from(v) * self.scale(page)) as f32);
                Rect::from_min_max(rect.min + vec2(v[0], v[1]), rect.min + vec2(v[2], v[3]))
            };
            if let (Some(range), Some(text)) = (self.selection.on_page(page), self.selection.text(page)) {
                for r in text.rects(range) {
                    painter.rect_filled(to_screen(r), 0.0, Color32::from_rgba_unmultiplied(30, 110, 255, 80));
                }
            }
            for (_, r, current) in self.marks.iter().filter(|m| page == m.0) {
                let at = to_screen(*r).expand(1.5);
                let color = if *current { [255, 120, 0] } else { [255, 205, 0] };
                painter.rect_filled(at, 2.0, Color32::from_rgba_unmultiplied(color[0], color[1], color[2], 95));
                if *current {
                    painter.rect_stroke(at, 2.0, Stroke::new(1.5, Color32::from_rgb(210, 80, 0)), StrokeKind::Outside);
                }
            }
            for o in self.overlays.iter().filter(|o| page == o.page) {
                let at = to_screen(o.rect);
                let color = if o.warn { Color32::from_rgb(220, 90, 0) } else { Color32::from_rgb(20, 110, 230) };
                if let Some(from) = o.standing {
                    let held = matches!(self.drag, Some(Drag::Stamp { id, .. }) if id == o.id);
                    if from != o.rect {
                        // Старе місце блідне, а не зникає: під штампом міг бути текст.
                        painter.rect_filled(to_screen(from), 0.0, Color32::from_white_alpha(200));
                        painter.image(o.texture, at, UNIT_UV, Color32::WHITE);
                    }
                    if held || self.drag.is_none() && touched == Some(o.id) {
                        painter.rect_stroke(at, 0.0, Stroke::new(1.0, color), StrokeKind::Outside);
                    }
                    continue;
                }
                painter.image(o.texture, at, UNIT_UV, Color32::from_white_alpha(220));
                painter.rect_stroke(at, 0.0, Stroke::new(1.0, color), StrokeKind::Outside);
            }
            if let Some(Drag::Lasso(lasso)) = &self.drag
                && lasso.from.page == page
                && let Some(r) = lasso.rect(self.layout.sizes[page])
            {
                let color = Color32::from_rgb(20, 110, 230);
                painter.rect_filled(to_screen(r), 0.0, color.gamma_multiply(0.12));
                painter.rect_stroke(to_screen(r), 0.0, Stroke::new(1.5, color), StrokeKind::Inside);
            }
            painter.rect_stroke(rect, 0.0, Stroke::new(1.0, Color32::from_black_alpha(30)), StrokeKind::Outside);
        }

        wanted.append(&mut details);
        for distance in 1..=PREFETCH {
            for page in [last.checked_add(distance), first.checked_sub(distance)].into_iter().flatten() {
                if page < self.page_count() {
                    let [w, h] = self.layout.size(page, self.scale * ppp).map(|v| v.round().max(1.0));
                    let request = whole_page_request(doc, self.shown[page], [w, h]);
                    if cache.touch(doc, self.shown[page]).whole.as_ref().is_none_or(|t| t.request != request) {
                        wanted.push(request);
                    }
                }
            }
        }
        painted_first
    }

    fn scrollbars(&mut self, ui: &mut Ui, outer: Rect, area: Rect) {
        let total = self.layout.total(self.scale);
        let vertical = Rect::from_min_max(pos2(area.max.x, outer.min.y), pos2(outer.max.x, area.max.y));
        let horizontal = Rect::from_min_max(pos2(outer.min.x, area.max.y), pos2(area.max.x, outer.max.y));
        scrollbar(ui, vertical, true, &mut self.scroll.y, total.y, self.viewport.y);
        scrollbar(ui, horizontal, false, &mut self.scroll.x, total.x, self.viewport.x);
    }
}

pub const UNIT_UV: Rect = Rect { min: Pos2::ZERO, max: pos2(1.0, 1.0) };

fn whole_page_request(doc: &DocId, page: Page, full: [f64; 2]) -> RenderRequest {
    let shrink = (MAX_WHOLE_PAGE / full[0].max(full[1])).min(1.0);
    let size = full.map(|v| (v * shrink).round().max(1.0) as u32);
    RenderRequest { doc: doc.clone(), page, full: size, crop: [0, 0, size[0], size[1]], thumb: false }
}

/// Видима ділянка `a..b` із запасом, вирівняна по сітці, щоб не рендерити на кожен піксель прокручування.
fn detail_request(doc: &DocId, page: Page, full: [u32; 2], a: [f64; 2], b: [f64; 2]) -> RenderRequest {
    let axis = |i: usize| {
        let lo = (((a[i] - DETAIL_GRID / 2.0) / DETAIL_GRID).floor() * DETAIL_GRID).max(0.0) as u32;
        let hi = (((b[i] + DETAIL_GRID / 2.0) / DETAIL_GRID).ceil() * DETAIL_GRID) as u32;
        (lo, hi.min(full[i]).max(lo + 1) - lo)
    };
    let ((x, w), (y, h)) = (axis(0), axis(1));
    RenderRequest { doc: doc.clone(), page, full, crop: [x, y, w, h], thumb: false }
}

fn scrollbar(ui: &mut Ui, track: Rect, vertical: bool, scroll: &mut f64, total: f64, view: f64) {
    let max = total - view;
    if max <= 0.5 {
        return;
    }
    let axis = usize::from(vertical);
    let length = f64::from(track.size()[axis]);
    let handle_len = (length * view / total).max(28.0).min(length);
    let travel = (length - handle_len).max(1.0);

    let response = ui.interact(track, ui.scope_id().with(("scrollbar", vertical)), Sense::click_and_drag());
    let start = |scroll: f64| scroll / max * travel;
    if let Some(p) = response.interact_pointer_pos() {
        let at = f64::from(p[axis] - track.min[axis]);
        if response.drag_started() || response.clicked() {
            // Клік повз повзунок переносить його під курсор.
            let origin = ui.input(|i| i.pointer.press_origin()).map_or(at, |o| f64::from(o[axis] - track.min[axis]));
            if !(start(*scroll)..=start(*scroll) + handle_len).contains(&origin) {
                *scroll = ((at - handle_len / 2.0) / travel * max).clamp(0.0, max);
            }
        }
        *scroll = (*scroll + f64::from(response.drag_delta()[axis]) / travel * max).clamp(0.0, max);
    }

    let mut handle = track.shrink(2.0);
    handle.min[axis] = track.min[axis] + start(*scroll) as f32;
    handle.max[axis] = handle.min[axis] + handle_len as f32;
    let visuals = ui.style().interact(&response);
    ui.painter().rect_filled(handle, 4.0, visuals.fg_stroke.color.gamma_multiply(0.45));
}

struct Texture {
    handle: TextureHandle,
    request: RenderRequest,
    bytes: usize,
}

#[derive(Default)]
struct PageTextures {
    whole: Option<Texture>,
    detail: Option<Texture>,
    last_used: u64,
}

impl PageTextures {
    fn bytes(&self) -> usize {
        [&self.whole, &self.detail].into_iter().flatten().map(|t| t.bytes).sum()
    }
}

/// LRU-кеш текстур із лімітом пам'яті. Сторінки, потрібні в поточному кадрі, не витісняються.
pub struct TextureCache {
    pages: HashMap<(DocId, Page), PageTextures>,
    frame: u64,
    limit: usize,
}

impl TextureCache {
    pub fn new(limit_mb: usize) -> Self {
        Self { pages: HashMap::new(), frame: 0, limit: limit_mb.max(32) * 1024 * 1024 }
    }

    pub fn begin_frame(&mut self) {
        self.frame += 1;
    }

    fn touch(&mut self, doc: &DocId, page: Page) -> &PageTextures {
        let entry = self.pages.entry((doc.clone(), page)).or_default();
        entry.last_used = self.frame;
        entry
    }

    pub fn insert(&mut self, ctx: &egui::Context, image: RenderedImage) {
        let RenderedImage { request, rgba } = image;
        let size = [request.crop[2] as usize, request.crop[3] as usize];
        let color = if rgba.is_empty() {
            // Пошкоджена сторінка: біла заглушка, щоб не запитувати її без кінця.
            ColorImage::filled([1, 1], Color32::WHITE)
        } else {
            ColorImage::from_rgba_premultiplied(size, &rgba)
        };
        let bytes = rgba.len();
        let whole = request.is_whole_page();
        let handle = ctx.load_texture("page", color, TextureOptions::LINEAR);
        let entry = self.pages.entry((request.doc.clone(), request.page)).or_default();
        let slot = if whole { &mut entry.whole } else { &mut entry.detail };
        *slot = Some(Texture { handle, request, bytes });
    }

    /// Текстура цілої сторінки та її розмір у пікселях.
    pub fn whole(&mut self, doc: &DocId, page: Page) -> Option<(egui::TextureId, [u32; 2])> {
        self.touch(doc, page).whole.as_ref().map(|t| (t.handle.id(), t.request.full))
    }

    /// Після збереження ті самі сторінки мають нові джерела: картинки лишаються, щоб екран не блимав.
    pub fn renumber(&mut self, doc: &DocId, old: &[Page]) {
        let mut found: Vec<(usize, PageTextures)> =
            old.iter().enumerate().filter_map(|(i, p)| Some((i, self.pages.remove(&(doc.clone(), *p))?))).collect();
        self.forget(doc);
        for (i, mut textures) in found.drain(..) {
            let page = Page::main(i);
            [&mut textures.whole, &mut textures.detail].into_iter().flatten().for_each(|t| t.request.page = page);
            self.pages.insert((doc.clone(), page), textures);
        }
    }

    /// Сторінка `new` - це `old` з іншим місцем штампа: доки її не намальовано, показуємо стару картинку.
    pub fn follow(&mut self, doc: &DocId, old: Page, new: Page) {
        let Some(shown) = self.pages.get(&(doc.clone(), old)).and_then(|p| p.whole.as_ref()) else { return };
        let request = RenderRequest { page: new, full: [0, 0], ..shown.request.clone() };
        let copy = Texture { handle: shown.handle.clone(), request, bytes: shown.bytes };
        let entry = self.pages.entry((doc.clone(), new)).or_default();
        entry.whole.get_or_insert(copy);
        entry.last_used = self.frame;
    }

    /// Чи намальовано сторінку такою, якою вона є тепер.
    pub fn is_fresh(&self, doc: &DocId, page: Page) -> bool {
        self.pages.get(&(doc.clone(), page)).and_then(|p| p.whole.as_ref()).is_some_and(|t| t.request.full != [0, 0])
    }

    /// Вміст сторінки змінився: стара картинка лишається на екрані, доки не буде нової.
    pub fn expire(&mut self, doc: &DocId, page: Page) {
        if let Some(textures) = self.pages.get_mut(&(doc.clone(), page)) {
            textures.detail = None;
            textures.whole.iter_mut().for_each(|t| t.request.full = [0, 0]);
        }
    }

    pub fn forget(&mut self, doc: &DocId) {
        self.pages.retain(|(d, _), _| d != doc);
    }

    pub fn end_frame(&mut self) {
        let mut used: usize = self.pages.values().map(PageTextures::bytes).sum();
        let frame = self.frame;
        self.pages.retain(|_, p| p.last_used == frame || p.bytes() > 0);
        while used > self.limit {
            let oldest = self
                .pages
                .iter()
                .filter(|(_, p)| p.last_used != frame)
                .min_by_key(|(_, p)| p.last_used)
                .map(|(k, _)| k.clone());
            let Some(key) = oldest else { break };
            used -= self.pages.remove(&key).map_or(0, |p| p.bytes());
        }
    }
}

/// Те, що `View::show` попросить для першої сторінки в області розміром `outer`.
pub fn first_request(doc: &DocId, sizes: Arc<[PageSize]>, outer: [f32; 2], ppp: f32) -> RenderRequest {
    let mut view = View::new(sizes);
    let [x, y] = outer.map(|v| f64::from(v - BAR));
    view.viewport = Vec2F64 { x, y };
    let scale = view.target_scale() * f64::from(ppp);
    whole_page_request(doc, view.page(0), view.layout.size(0, scale).map(|v| v.round().max(1.0)))
}

/// Невеликий рендер першої сторінки для вкладки, яку ще не показували.
pub fn background_request(doc: &DocId, view: &View) -> RenderRequest {
    whole_page_request(doc, view.page(0), view.layout.size(0, POINTS_PER_PT).map(|v| v.round().max(1.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(n: usize) -> View {
        let mut v = View::new(vec![[600.0, 800.0]; n].into());
        v.viewport = Vec2F64 { x: 1000.0, y: 700.0 };
        v.scale = v.target_scale();
        v
    }

    #[test]
    fn page_lookup_matches_tops() {
        let v = view(500);
        for p in [0, 1, 250, 499] {
            let top = v.layout.top(p, v.scale);
            assert_eq!(v.layout.page_at(top + 0.01, v.scale), p);
        }
        assert_eq!(v.layout.page_at(-5.0, v.scale), 0);
        assert_eq!(v.layout.page_at(f64::MAX, v.scale), 499);
    }

    #[test]
    fn view_returns_to_the_same_spot() {
        let mut old = view(9);
        old.zoom = Zoom::Custom(2.5);
        old.apply_scale(old.target_scale(), Vec2F64::default());
        (old.scroll.x, old.scroll.y) = (300.0, old.layout.top(6, old.scale) + 777.0);
        old.clamp_scroll();
        let text = serde_json::to_string(&old.spot()).unwrap();

        let mut new = View::new(vec![[600.0, 800.0]; 9].into());
        assert_eq!(new.spot(), None);
        new.start_from(old.current_page(), serde_json::from_str(&text).unwrap());
        new.viewport = old.viewport;
        new.apply_scale(new.target_scale(), Vec2F64::default());
        new.clamp_scroll();
        assert!((new.scale - old.scale).abs() < 1e-9 && (new.scroll.x - old.scroll.x).abs() < 0.01 && (new.scroll.y - old.scroll.y).abs() < 0.01);
    }

    #[test]
    fn page_chosen_before_the_first_show_is_kept() {
        let mut v = View::new(vec![[600.0, 800.0]; 9].into());
        v.go_to(6);
        assert_eq!(v.current_page(), 6);
        v.viewport = Vec2F64 { x: 1000.0, y: 700.0 };
        v.apply_scale(v.target_scale(), Vec2F64::default());
        v.clamp_scroll();
        assert_eq!(v.current_page(), 6);
        assert!((v.scroll.y - (v.layout.top(6, v.scale) - GAP)).abs() < 0.01);
    }

    #[test]
    fn zoom_keeps_point_under_cursor() {
        let mut v = view(300);
        v.zoom = Zoom::Custom(1.0);
        v.scale = v.target_scale();
        v.go_to(150);
        v.scroll.y += 123.0;
        let anchor = Vec2F64 { x: 700.0, y: 300.0 };
        let locate = |v: &View| {
            let y = v.scroll.y + anchor.y;
            let p = v.layout.page_at(y, v.scale);
            (p, (y - v.layout.top(p, v.scale)) / v.scale)
        };
        let before = locate(&v);
        v.zoom_by(2.5);
        let s = v.target_scale();
        v.apply_scale(s, anchor);
        let after = locate(&v);
        assert_eq!(before.0, after.0);
        assert!((before.1 - after.1).abs() < 1e-6);
    }

    #[test]
    fn detail_covers_visible_part_and_stays_inside_page() {
        let doc: DocId = "d".into();
        let r = detail_request(&doc, Page::main(0), [5000, 7000], [4000.0, 100.0], [5000.0, 900.0]);
        let [x, y, w, h] = r.crop;
        assert!(x <= 4000 && y <= 100 && x + w == 5000 && y + h >= 900 && y + h <= 7000);
        assert!(whole_page_request(&doc, Page::main(0), [5000.0, 7000.0]).full[1] == 3000);
    }

    /// Кадр справжнього egui без вікна: миша над документом + події.
    fn frame(ctx: &egui::Context, v: &mut View, cache: &mut TextureCache, events: Vec<egui::Event>) -> Vec<RenderRequest> {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
            events: [vec![egui::Event::PointerMoved(pos2(500.0, 350.0))], events].concat(),
            ..Default::default()
        };
        let mut wanted = Vec::new();
        cache.begin_frame();
        let mut output = ctx.run_ui(input, |ui| {
            v.show(ui, &"d".into(), cache, &mut wanted);
        });
        output.textures_delta.clear();
        cache.end_frame();
        wanted
    }

    #[test]
    fn wheel_scrolls_and_ctrl_wheel_requests_sharp_detail() {
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(256);
        let mut v = View::new(vec![[600.0, 800.0]; 100].into());
        let wheel = |y: f32, modifiers| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers,
        };
        frame(&ctx, &mut v, &mut cache, vec![]);
        let first = frame(&ctx, &mut v, &mut cache, vec![]);
        assert!(first[0].page == Page::main(0) && first[0].is_whole_page());

        for _ in 0..40 {
            frame(&ctx, &mut v, &mut cache, vec![wheel(-3.0, egui::Modifiers::NONE)]);
        }
        assert!(v.current_page() >= 2, "прокручено лише до {}", v.current_page());

        let (zoom, page) = (v.zoom_factor(), v.current_page());
        let mut wanted = Vec::new();
        for _ in 0..60 {
            wanted = frame(&ctx, &mut v, &mut cache, vec![wheel(1.0, egui::Modifiers::CTRL)]);
        }
        assert!(v.zoom_factor() > zoom * 2.0, "{zoom} -> {}", v.zoom_factor());
        assert!(v.current_page().abs_diff(page) <= 1);
        let detail = wanted.iter().find(|r| !r.is_whole_page()).expect("на великому зумі потрібна різка ділянка");
        assert!(detail.crop[2] < 2000 && detail.crop[3] < 2000, "{detail:?}");
    }

    #[test]
    fn mouse_selects_text_and_draws_lasso() {
        use crate::pdf_engine::text_layer::{PageText, RawChar};
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(256);
        let mut v = View::new(vec![[600.0, 800.0]; 3].into());
        frame(&ctx, &mut v, &mut cache, vec![]);
        // Рядок з 10 символів по 20 пт від точки (100, 100) сторінки.
        let chars = (0..10).map(|i| RawChar {
            unicode: 'а' as u32 + i,
            map_error: false,
            hidden: false,
            size: 0.0,
            rect: [100.0 + i as f32 * 20.0, 100.0, 120.0 + i as f32 * 20.0, 120.0],
        });
        v.selection.set_text(0, std::sync::Arc::new(PageText::new(chars.collect())), true);

        let scale = v.scale;
        let left = v.page_left(0);
        let screen = |x: f64, y: f64| pos2((left + x * scale) as f32, (GAP + y * scale) as f32);
        let mut drag = |v: &mut View, button, modifiers, a: Pos2, b: Pos2| {
            let press = |pos, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers };
            let mut step = |events: Vec<egui::Event>| {
                let mut wanted = Vec::new();
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
                    events: [vec![egui::Event::ModifiersChanged(modifiers)], events].concat(),
                    ..Default::default()
                };
                cache.begin_frame();
                let _ = ctx.run_ui(input, |ui| {
                    v.show(ui, &"d".into(), &mut cache, &mut wanted);
                });
            };
            step(vec![egui::Event::PointerMoved(a)]);
            step(vec![press(a, true)]);
            step(vec![egui::Event::PointerMoved(a.lerp(b, 0.5))]);
            step(vec![egui::Event::PointerMoved(b)]);
            step(vec![press(b, false)]);
            std::mem::take(&mut v.actions)
        };

        let (a, b) = (screen(141.0, 110.0), screen(239.0, 112.0));
        drag(&mut v, egui::PointerButton::Primary, egui::Modifiers::NONE, a, b);
        assert_eq!(v.selection.range(), Some(((0, 2), (0, 7))));

        let Some((0, area)) = v.selected_area() else { panic!() };
        assert_eq!(area, [132.0, 92.0, 248.0, 128.0]);
        // Права кнопка виділення не змінює: вона для меню.
        assert!(drag(&mut v, egui::PointerButton::Secondary, egui::Modifiers::NONE, a, screen(50.0, 300.0)).is_empty());
        assert_eq!(v.selection.range(), Some(((0, 2), (0, 7))));

        let actions = drag(&mut v, egui::PointerButton::Primary, egui::Modifiers::SHIFT, screen(300.0, 200.0), screen(50.0, 90.0));
        assert_eq!(actions[0], Action::LassoStarted);
        let Action::Lasso { page: 0, rect } = actions[1] else { panic!("{actions:?}") };
        let expected = [50.0, 90.0, 300.0, 200.0];
        assert!(rect.iter().zip(expected).all(|(a, b)| (a - b).abs() < 0.1), "{rect:?}");
        assert_eq!(v.selection.range(), None);

        // Штамп перехоплює ліву кнопку раніше за виділення.
        v.overlays = vec![Overlay { id: 1, page: 0, texture: egui::TextureId::default(), rect: [130.0, 100.0, 250.0, 130.0], warn: false, standing: None }];
        let actions = drag(&mut v, egui::PointerButton::Primary, egui::Modifiers::NONE, a, screen(181.0, 310.0));
        let [.., Action::StampMoved { id: 1, at }, Action::StampDropped { id: 1 }] = &actions[..] else { panic!("{actions:?}") };
        assert!((at[0] - 170.0).abs() < 0.1 && (at[1] - 300.0).abs() < 0.1, "{at:?}");
        assert_eq!(v.selection.range(), None);
    }

    #[test]
    fn whole_page_is_shown_next_to_a_wider_one() {
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(256);
        let mut v = View::new([[600.0, 800.0], [2400.0, 800.0]].into());
        v.zoom = Zoom::FitPage;
        frame(&ctx, &mut v, &mut cache, vec![]);
        let (left, width) = (v.page_left(0), 600.0 * v.scale);
        assert!(left >= 0.0 && left + width <= v.viewport.x && (left * 2.0 + width - v.viewport.x).abs() < 1.0, "{left} {width}");
    }

    #[test]
    fn pages_of_any_size_look_the_same() {
        // Скан на 1700 пунктів, далі А4, його трохи інший двійник, А4 боком і чек.
        let sizes = [[1700.0, 2338.0], [595.44, 842.4], [595.2, 841.92], [595.44, 842.4], [842.0, 595.0], [200.0, 900.0]];
        let mut v = View::new(sizes.into());
        v.viewport = Vec2F64 { x: 1000.0, y: 700.0 };
        v.scale = v.target_scale();
        let widths: Vec<_> = (0..6).map(|p| v.layout.size(p, 1.0)[0].round()).collect();
        assert_eq!(widths, [595.0, 595.0, 595.0, 595.0, 842.0, 595.0]);
        assert_eq!(v.page_size(0), [1700.0, 2338.0]);
        // Точка на екрані лишається тією самою точкою справжньої сторінки.
        let area = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0));
        let at = pos2((v.page_left(0) + 850.0 * v.scale(0)) as f32, (GAP + 500.0 * v.scale(0)) as f32);
        let place = v.locate(area, at, None);
        assert!(place.page == 0 && (place.at[0] - 850.0).abs() < 0.1 && (place.at[1] - 500.0).abs() < 0.1, "{place:?}");
        // Звичайний документ показано як раніше, повернутий аркуш - той самий аркуш.
        assert_eq!(even_out(&[[842.0, 595.0], [595.0, 842.0]]), [1.0, 1.0]);
        assert_eq!(even_out(&[[300.0, 400.0]; 3]), [1.0; 3]);
        // Порівну - зразком стає А4.
        assert_eq!(even_out(&[[1190.0, 1684.0], [595.0, 842.0]]), [0.5, 1.0]);
    }

    #[test]
    fn click_opens_a_link_and_drag_does_not() {
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(256);
        let mut v = View::new([[1200.0, 1600.0], [600.0, 800.0], [600.0, 800.0]].into());
        frame(&ctx, &mut v, &mut cache, vec![]);
        let link = |address: &str, y| Link { rect: [200.0, y, 600.0, y + 40.0], address: address.into() };
        v.set_links(Page::main(0), vec![link("https://site.ua", 100.0), link("file:///C:/a.exe", 200.0)]);
        let screen = |v: &View, y: f64| pos2((v.page_left(0) + 400.0 * v.scale(0)) as f32, (GAP + y * v.scale(0)) as f32);
        let mut time = 0.0;
        let mut press = |v: &mut View, from: Pos2, to: Pos2| {
            v.actions.clear();
            // Окремі клацання, а не подвійне.
            time += 5.0;
            let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            for event in [egui::Event::PointerMoved(from), button(from, true), egui::Event::PointerMoved(to), button(to, false)] {
                time += 0.05;
                let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0)));
                let input = egui::RawInput { screen_rect, time: Some(time), events: vec![event], ..Default::default() };
                cache.begin_frame();
                ctx.run_ui(input, |ui| _ = v.show(ui, &"d".into(), &mut cache, &mut Vec::new())).textures_delta.clear();
            }
            v.actions.iter().filter(|a| matches!(a, Action::OpenLink(_))).count()
        };
        let (on, off, file) = (screen(&v, 120.0), screen(&v, 170.0), screen(&v, 220.0));
        assert_eq!(press(&mut v, on, on), 1);
        assert_eq!(v.actions.last(), Some(&Action::OpenLink("https://site.ua".into())));
        assert_eq!((press(&mut v, off, off), press(&mut v, file, file)), (0, 0));
        assert_eq!(press(&mut v, on, on + vec2(60.0, 0.0)), 0, "це виділення тексту");
    }

    #[test]
    fn right_click_opens_a_menu_with_copy() {
        use crate::pdf_engine::text_layer::PageText;
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(256);
        let mut v = View::new(vec![[600.0, 800.0]; 3].into());
        frame(&ctx, &mut v, &mut cache, vec![]);
        let words = PageText::from_words(&[vec![("Наказ".into(), [100.0, 100.0, 200.0, 120.0])]]);
        v.selection.set_text(0, Arc::new(words), true);
        v.selection.select_all(3);
        let click = |v: &mut View, cache: &mut TextureCache, pos, button| {
            let press = |pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
            for event in [egui::Event::PointerMoved(pos), press(true), press(false)] {
                let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0)));
                let input = egui::RawInput { screen_rect, events: vec![event], ..Default::default() };
                cache.begin_frame();
                ctx.run_ui(input, |ui| _ = v.show(ui, &"d".into(), cache, &mut Vec::new())).textures_delta.clear();
            }
        };
        let at = pos2(500.0, 350.0);
        click(&mut v, &mut cache, at, egui::PointerButton::Secondary);
        frame(&ctx, &mut v, &mut cache, vec![]);
        assert!(egui::Popup::is_any_open(&ctx) && v.selection.range().is_some());
        v.actions.clear();
        click(&mut v, &mut cache, at + vec2(30.0, 16.0), egui::PointerButton::Primary);
        assert_eq!(v.actions, [Action::Copy]);
        assert!(v.selection.range().is_some(), "вибір у меню виділення не знімає");
    }

    #[test]
    fn cache_respects_limit_but_keeps_visible_pages() {
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(32);
        let doc: DocId = "d".into();
        for page in 0..12 {
            cache.begin_frame();
            cache.touch(&doc, Page::main(page));
            let request = whole_page_request(&doc, Page::main(page), [1000.0, 1500.0]);
            cache.insert(&ctx, RenderedImage { request, rgba: vec![255; 1000 * 1500 * 4] });
            cache.end_frame();
        }
        let used: usize = cache.pages.values().map(PageTextures::bytes).sum();
        assert!(used <= 32 * 1024 * 1024 && cache.pages.contains_key(&(doc, Page::main(11))));
    }

    #[test]
    fn editing_keeps_reading_position() {
        let mut v = view(10);
        v.go_to(5);
        v.scroll.y += 100.0;
        let offset = |v: &View| v.scroll.y - v.layout.top(v.current_page(), v.scale);
        let before = offset(&v);
        v.edit(|m| m.delete(&[0, 1].into()));
        assert_eq!((v.current_page(), v.page(3)), (3, Page::main(5)));
        assert!((offset(&v) - before).abs() < 1e-6);
        // Видалено саму поточну сторінку: лишаємося біля попередньої.
        v.edit(|m| m.delete(&[3].into()));
        assert_eq!(v.page(v.current_page()), Page::main(4));
        let sizes = v.model().sizes();
        v.saved(sizes);
        assert!(v.page(2) == Page::main(2) && !v.model().is_dirty());
    }
}
