//! Бічна панель мініатюр: вибір, перетягування, поворот і видалення сторінок.

pub mod converters;
pub mod images;
mod word;
mod word_guard;

use crate::{
    look::{self, icons},
    pdf_engine::{
        DocId, RenderRequest,
        page_model::{Page, PageModel},
    },
    viewer::{TextureCache, UNIT_UV},
};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontId, Modifiers, PointerButton, Pos2, Rect, Sense, Stroke, StrokeKind,
    Ui, Vec2, pos2, vec2,
};
use std::{collections::BTreeSet, ops::Range};

const MARGIN: f32 = 14.0;
const LABEL: f32 = 20.0;
const GAP: f32 = 8.0;
/// Вищі сторінки (чеки, креслення) зменшуються, щоб не займати всю панель.
const MAX_ASPECT: f32 = 1.6;
const ACCENT: Color32 = Color32::from_rgb(20, 110, 230);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PageAction {
    GoTo(usize),
    /// Чверті оберту за годинниковою стрілкою.
    Rotate(u8),
    /// Видалити вибрані сторінки.
    Delete,
    /// Перенести вибрані в проміжок перед сторінкою.
    MoveTo(usize),
    Extract,
    AddFiles,
    Undo,
    Redo,
}

/// Стан панелі одного документа.
#[derive(Default)]
pub struct Thumbs {
    pub selected: BTreeSet<usize>,
    /// Початок діапазону для Shift.
    anchor: Option<usize>,
    dragging: bool,
    /// Проміжок під курсором: туди потраплять сторінки або зовнішні файли.
    pub gap: Option<usize>,
    /// Поточна сторінка попереднього кадру: панель гортається лише за її зміною.
    current: Option<usize>,
    reveal: Option<usize>,
}

/// Чи є що скасувати й чи є що повернути.
pub fn history(model: &PageModel) -> (bool, bool) {
    (model.can_undo(), model.can_redo())
}

/// Кнопки дій зі сторінками: над мініатюрами або, коли їх сховано, над документом.
pub fn tools(ui: &mut Ui, (undo, redo): (bool, bool), editable: bool) -> Option<PageAction> {
    let mut action = None;
    let all = [
        (icons::UNDO, tr!("Скасувати (Ctrl+Z)", "Undo (Ctrl+Z)"), undo, PageAction::Undo),
        (icons::REDO, tr!("Повернути (Ctrl+Y)", "Redo (Ctrl+Y)"), redo, PageAction::Redo),
        (icons::LEFT_TURN, tr!("Повернути ліворуч на 90°", "Rotate left 90°"), true, PageAction::Rotate(3)),
        (icons::RIGHT_TURN, tr!("Повернути праворуч на 90°", "Rotate right 90°"), true, PageAction::Rotate(1)),
        (icons::TRASH, tr!("Видалити сторінки (Delete)", "Delete pages (Delete)"), true, PageAction::Delete),
        (icons::EXPORT, tr!("Зберегти вибрані сторінки в окремий PDF", "Save the selected pages to a separate PDF"), true, PageAction::Extract),
        (icons::PLUS, tr!("Додати файли після вибраної сторінки", "Add files after the selected page"), true, PageAction::AddFiles),
    ];
    // Вимкнена кнопка - це окремий блок, а він сам на новий рядок не переходить.
    let columns = ((ui.available_width() / look::TOOL) as usize).max(1);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        for row in all.chunks(columns) {
            ui.horizontal(|ui| {
                for (icon, hint, enabled, this) in row {
                    if ui.add_enabled_ui(*enabled && editable, |ui| look::tool(ui, icon, None, hint)).inner.clicked() {
                        action = Some(*this);
                    }
                }
            });
        }
    });
    action
}

/// Вертикальне розташування мініатюр.
struct Cells {
    tops: Vec<f32>,
    sizes: Vec<egui::Vec2>,
}

impl Cells {
    fn new(model: &PageModel, width: f32) -> Self {
        let (mut tops, mut sizes, mut y) = (Vec::new(), Vec::new(), GAP);
        for page in model.pages().iter() {
            let [w, h] = model.size(*page);
            let scale = (width / w).min(width * MAX_ASPECT / h);
            tops.push(y);
            sizes.push(vec2(w * scale, h * scale));
            y += h * scale + LABEL + GAP;
        }
        tops.push(y);
        Self { tops, sizes }
    }

    fn visible(&self, range: egui::Rangef) -> Range<usize> {
        let count = self.sizes.len();
        let first = self.tops[1..].partition_point(|bottom| *bottom < range.min).min(count);
        first..self.tops[..count].partition_point(|top| *top < range.max).max(first)
    }

    /// Проміжок між сторінками, найближчий до `y`.
    fn gap_at(&self, y: f32) -> usize {
        (0..self.sizes.len()).take_while(|i| y > self.tops[*i] + self.sizes[*i].y / 2.0).count()
    }
}

impl Thumbs {
    /// Вибрані сторінки, а якщо таких немає - поточна.
    pub fn targets(&self, current: usize) -> BTreeSet<usize> {
        if self.selected.is_empty() { [current].into() } else { self.selected.clone() }
    }

    pub fn select(&mut self, range: Range<usize>) {
        self.anchor = Some(range.start);
        self.reveal = Some(range.start);
        self.selected = range.collect();
    }

    pub fn clear(&mut self) {
        (self.anchor, self.dragging) = (None, false);
        self.selected.clear();
    }

    pub fn select_all(&mut self, count: usize) {
        self.selected = (0..count).collect();
    }

    fn click(&mut self, page: usize, modifiers: Modifiers) {
        match self.anchor {
            Some(anchor) if modifiers.shift => {
                self.selected = (anchor.min(page)..=anchor.max(page)).collect();
                return;
            }
            _ if modifiers.command => {
                if !self.selected.remove(&page) {
                    self.selected.insert(page);
                }
            }
            _ => self.selected = [page].into(),
        }
        self.anchor = Some(page);
    }

    /// `files_at` - курсор із файлами, які користувач тягне з Провідника.
    #[expect(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        doc: &DocId,
        model: &PageModel,
        current: usize,
        editable: bool,
        files_at: Option<Pos2>,
        cache: &mut TextureCache,
        wanted: &mut Vec<RenderRequest>,
    ) -> Vec<PageAction> {
        let mut actions = Vec::new();
        actions.extend(tools(ui, history(model), editable));
        ui.add_space(4.0);
        if self.current.replace(current) != Some(current) {
            self.reveal.get_or_insert(current);
        }

        let view = ui.available_rect_before_wrap();
        let width = (view.width() - 2.0 * MARGIN - ui.spacing().scroll.bar_width).max(40.0);
        let cells = Cells::new(model, width);
        let count = cells.sizes.len();
        let pointer = files_at.or_else(|| ui.input(|i| i.pointer.interact_pos()));
        let released = ui.input(|i| !i.pointer.primary_down());
        if !editable {
            self.dragging = false;
        }

        egui::ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, viewport| {
            ui.set_height(cells.tops[count]);
            let origin = ui.min_rect().min;
            let left = origin.x + MARGIN;
            for i in cells.visible(viewport.y_range()) {
                let page = model.pages()[i];
                let size = cells.sizes[i];
                let min = pos2(left + (width - size.x) / 2.0, origin.y + cells.tops[i]);
                let sheet = Rect::from_min_size(min, size);
                self.cell(ui, doc, (i, page), sheet, current, editable, cache, wanted, &mut actions);
            }
            if let Some(page) = self.reveal.take().filter(|p| *p < count) {
                let top = origin.y + cells.tops[page] - GAP;
                let cell = Rect::from_min_max(pos2(left, top), pos2(left + 1.0, origin.y + cells.tops[page + 1]));
                ui.scroll_to_rect(cell, None);
            }

            let over = pointer.filter(|p| view.contains(*p));
            let active = editable && (self.dragging || files_at.is_some());
            self.gap = over.filter(|_| active).map(|p| cells.gap_at(p.y - origin.y));
            if active && let Some(p) = over {
                // Біля краю панель гортається сама.
                const EDGE: f32 = 40.0;
                let push = (p.y - (view.max.y - EDGE)).max(0.0) + (p.y - (view.min.y + EDGE)).min(0.0);
                if push != 0.0 {
                    ui.scroll_with_delta(vec2(0.0, -push * 0.4));
                    ui.ctx().request_repaint();
                }
            }
            if let Some(gap) = self.gap {
                let y = origin.y + cells.tops[gap] - GAP / 2.0;
                let line = Rect::from_min_max(pos2(left - 8.0, y - 2.0), pos2(left + width + 8.0, y + 2.0));
                ui.painter().rect_filled(line, 2.0, ACCENT);
            }
        });

        if self.dragging {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            if let Some(p) = pointer {
                let text = trf!("Сторінок: {}", "Pages: {}", self.selected.len());
                let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("dragged-pages")));
                let galley = painter.layout_no_wrap(text, FontId::proportional(13.0), Color32::WHITE);
                let label = Rect::from_min_size(p + vec2(14.0, 10.0), galley.size() + vec2(12.0, 6.0));
                painter.rect_filled(label, 4.0, ACCENT);
                painter.galley(label.min + vec2(6.0, 3.0), galley, Color32::WHITE);
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.dragging = false;
            } else if released {
                self.dragging = false;
                actions.extend(self.gap.take().map(PageAction::MoveTo));
            }
        }
        actions
    }

    #[expect(clippy::too_many_arguments)]
    fn cell(
        &mut self,
        ui: &mut Ui,
        doc: &DocId,
        (i, page): (usize, Page),
        sheet: Rect,
        current: usize,
        editable: bool,
        cache: &mut TextureCache,
        wanted: &mut Vec<RenderRequest>,
        actions: &mut Vec<PageAction>,
    ) {
        let whole = Rect::from_min_max(
            pos2(ui.min_rect().min.x + 2.0, sheet.min.y - GAP / 2.0),
            pos2(ui.max_rect().max.x - 2.0, sheet.max.y + LABEL),
        );
        // Ідентифікатор за аркушем, а не місцем, щоб перестановка не плутала віджети.
        let id = ui.scope_id().with((&**doc, page.source, page.index));
        let response = ui.interact(whole, id, Sense::click_and_drag());
        let modifiers = ui.input(|i| i.modifiers);
        if response.clicked() {
            self.click(i, modifiers);
            actions.push(PageAction::GoTo(i));
        }
        let grabbed = response.drag_started_by(PointerButton::Primary) && editable;
        if (grabbed || response.secondary_clicked()) && !self.selected.contains(&i) {
            self.click(i, Modifiers::NONE);
        }
        self.dragging |= grabbed;

        let selected = self.selected.contains(&i);
        let painter = ui.painter();
        if selected {
            painter.rect_filled(whole, 8.0, ACCENT.gamma_multiply(if self.dragging { 0.12 } else { 0.22 }));
        } else if response.hovered() {
            painter.rect_filled(whole, 8.0, ACCENT.gamma_multiply(0.08));
        }
        painter.rect_filled(sheet, 0.0, Color32::WHITE);
        let ppp = ui.ctx().pixels_per_point();
        let full = [sheet.width(), sheet.height()].map(|v| (v * ppp).round().max(1.0) as u32);
        let request = RenderRequest { doc: doc.clone(), page, full, crop: [0, 0, full[0], full[1]], thumb: true };
        let texture = cache.whole(doc, page);
        if let Some((texture, _)) = texture {
            painter.image(texture, sheet, UNIT_UV, Color32::WHITE);
        }
        if texture.is_none_or(|(_, size)| size != full) {
            wanted.push(request);
        }
        let border = if i == current { Stroke::new(2.0, ACCENT) } else { Stroke::new(1.0, look::colors(ui).line) };
        painter.rect_stroke(sheet, 0.0, border, StrokeKind::Outside);
        let number = pos2(sheet.center().x, sheet.max.y + LABEL / 2.0);
        painter.text(number, Align2::CENTER_CENTER, i + 1, FontId::proportional(13.0), look::colors(ui).weak);

        if !editable {
            return;
        }
        // Кошик на самій мініатюрі.
        let bin = Rect::from_min_size(pos2(whole.max.x - 30.0, whole.min.y + 4.0), vec2(24.0, 24.0));
        let hovered = ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| whole.contains(p));
        if hovered && !self.dragging {
            let many = selected && self.selected.len() > 1;
            let hint = if many { trf!("Видалити вибрані сторінки: {}", "Delete the selected pages: {}", self.selected.len()) } else { tr!("Видалити сторінку", "Delete the page").into() };
            let button = ui.interact(bin, id.with("bin"), Sense::click()).on_hover_text(hint);
            let color = if button.hovered() { Color32::from_rgb(200, 40, 40) } else { Color32::from_gray(90) };
            ui.painter().rect_filled(bin, 4.0, color);
            look::icon(ui.painter(), bin.center(), 16.0, icons::TRASH, Color32::WHITE);
            if button.clicked() {
                if !selected {
                    self.click(i, Modifiers::NONE);
                }
                actions.push(PageAction::Delete);
            }
        }
        response.context_menu(|ui| {
            for (text, action) in [
                (tr!("Повернути праворуч на 90°", "Rotate right 90°"), PageAction::Rotate(1)),
                (tr!("Повернути ліворуч на 90°", "Rotate left 90°"), PageAction::Rotate(3)),
                (tr!("Повернути на 180°", "Rotate 180°"), PageAction::Rotate(2)),
                (tr!("Зберегти в окремий PDF...", "Save to a separate PDF..."), PageAction::Extract),
                (tr!("Додати файли після сторінки...", "Add files after the page..."), PageAction::AddFiles),
                (tr!("Видалити", "Delete"), PageAction::Delete),
            ] {
                if ui.button(text).clicked() {
                    actions.push(action);
                    ui.close();
                }
            }
        });
    }
}

/// Запит підтвердження посередині вікна. Повертає номер натиснутої кнопки; `Esc` - остання,
/// а `Enter` - перша, якщо `enter` і клавішею `Tab` не вибрано іншої.
pub fn ask(ctx: &egui::Context, title: &str, text: &str, buttons: &[&str], enter: bool) -> Option<usize> {
    let mut answer = None;
    let mut chosen = false;
    let modal = egui::Modal::new(egui::Id::unique("question")).frame(look::modal(ctx)).show(ctx, |ui| {
        ui.set_max_width(440.0);
        ui.heading(title);
        ui.add_space(6.0);
        ui.label(text);
        ui.add_space(12.0);
        ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
            for (i, button) in buttons.iter().enumerate() {
                let pressed = if i == 0 { let main = look::primary(ui, *button); ui.add(main) } else { ui.button(*button) };
                chosen |= pressed.has_focus();
                if pressed.clicked() {
                    answer = Some(i);
                }
            }
        });
    });
    // Клацання повз вікно не вважаємо відповіддю.
    drop(modal);
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        answer = Some(buttons.len() - 1);
    }
    if enter && !chosen && answer.is_none() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, egui::Key::Enter)) {
        answer = Some(0);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Event;

    #[test]
    fn enter_saves_unless_another_button_is_chosen() {
        let answer = |enter, keys: &[egui::Key]| {
            let ctx = egui::Context::default();
            let step = |events| {
                let mut answer = None;
                let mut out = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| answer = ask(ui.ctx(), "", "?", &["Зберегти", "Не зберігати", "Скасувати"], enter)); out.textures_delta.clear();
                answer
            };
            assert_eq!((step(vec![]), step(vec![])), (None, None));
            keys.iter().find_map(|key| {
                let press = |pressed| Event::Key { key: *key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };
                step(vec![press(true), press(false)]).or_else(|| step(vec![]))
            })
        };
        use egui::Key::{Enter, Escape, Tab};
        assert_eq!(answer(true, &[Enter]), Some(0));
        assert_eq!(answer(true, &[Escape]), Some(2));
        assert_eq!(answer(true, &[Tab, Tab, Enter]), Some(1));
        // Небезпечне питання випадковий Enter не підтверджує.
        assert_eq!(answer(false, &[Enter]), None);
    }

    struct Panel {
        ctx: egui::Context,
        thumbs: Thumbs,
        model: PageModel,
        cache: TextureCache,
        wanted: Vec<RenderRequest>,
        files_at: Option<Pos2>,
        /// Верх стрічки мініатюр під кнопками.
        top: f32,
    }

    impl Panel {
        fn new(pages: usize) -> Self {
            let ctx = egui::Context::default();
            let model = PageModel::new(vec![[600.0, 800.0]; pages].into());
            let cache = TextureCache::new(32);
            let mut this = Self { ctx, thumbs: Thumbs::default(), model, cache, wanted: vec![], files_at: None, top: 0.0 };
            this.top = this.measure_top();
            this.step(vec![]);
            this.step(vec![]);
            this
        }

        fn step(&mut self, events: Vec<Event>) -> Vec<PageAction> {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(200.0, 1000.0))),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            self.wanted.clear();
            self.cache.begin_frame();
            let mut output = self.ctx.run_ui(input, |ui| {
                let doc: DocId = "d".into();
                let (cache, wanted) = (&mut self.cache, &mut self.wanted);
                actions = self.thumbs.show(ui, &doc, &self.model, 0, true, self.files_at, cache, wanted);
            });
            output.textures_delta.clear();
            actions
        }

        /// Центр мініатюри на екрані (панель не прокручена).
        fn center(&self, page: usize) -> Pos2 {
            let bar = self.ctx.global_style().spacing.scroll.bar_width;
            let cells = Cells::new(&self.model, 200.0 - 2.0 * MARGIN - bar);
            pos2(90.0, self.top + cells.tops[page] + cells.sizes[page].y / 2.0)
        }

        fn measure_top(&self) -> f32 {
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(200.0, 1000.0)));
            let mut top = 0.0;
            // Перший кадр egui ще не знає розмірів шрифту.
            for _ in 0..2 {
                let input = egui::RawInput { screen_rect, ..Default::default() };
                let mut output = self.ctx.run_ui(input, |ui| {
                    tools(ui, history(&self.model), true);
                    ui.add_space(4.0);
                    top = ui.available_rect_before_wrap().min.y;
                });
                output.textures_delta.clear();
            }
            top
        }

        fn button(&mut self, pos: Pos2, pressed: bool, modifiers: Modifiers) -> Vec<PageAction> {
            let event = Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers };
            self.step(vec![Event::ModifiersChanged(modifiers), Event::PointerMoved(pos), event])
        }

        fn click(&mut self, page: usize, modifiers: Modifiers) -> Vec<PageAction> {
            let pos = self.center(page);
            self.step(vec![Event::PointerMoved(pos)]);
            self.button(pos, true, modifiers);
            self.button(pos, false, modifiers)
        }
    }

    #[test]
    fn click_ctrl_and_shift_select_pages() {
        let mut p = Panel::new(400);
        // Рендеряться лише видимі мініатюри.
        assert!((3..8).contains(&p.wanted.len()) && p.wanted.iter().all(|r| r.thumb), "{}", p.wanted.len());
        assert_eq!(p.click(0, Modifiers::NONE), [PageAction::GoTo(0)]);
        assert_eq!(p.thumbs.selected, [0].into());
        p.click(2, Modifiers::COMMAND | Modifiers::CTRL);
        assert_eq!(p.thumbs.selected, [0, 2].into());
        p.click(0, Modifiers::SHIFT);
        assert_eq!(p.thumbs.selected, [0, 1, 2].into());
        p.click(1, Modifiers::COMMAND | Modifiers::CTRL);
        assert_eq!(p.thumbs.selected, [0, 2].into());
    }

    #[test]
    fn dragging_group_shows_gap_and_moves() {
        let mut p = Panel::new(4);
        p.click(0, Modifiers::NONE);
        p.click(1, Modifiers::COMMAND | Modifiers::CTRL);
        let (from, to) = (p.center(1), p.center(3) - vec2(0.0, 30.0));
        p.button(from, true, Modifiers::NONE);
        p.step(vec![Event::PointerMoved(from.lerp(to, 0.5))]);
        p.step(vec![Event::PointerMoved(to)]);
        assert_eq!(p.thumbs.gap, Some(3));
        assert_eq!(p.button(to, false, Modifiers::NONE), [PageAction::MoveTo(3)]);
        assert_eq!(p.model.move_to(&p.thumbs.selected, 3), 1..3);
        assert!(p.measure_top() > 2.0 * look::TOOL, "у вузькій панелі кнопки мають бути у два рядки");
        // Без кнопки миші й файлів лінії немає.
        p.step(vec![Event::PointerMoved(from)]);
        assert_eq!(p.thumbs.gap, None);
        // Файли з Провідника показують той самий проміжок.
        p.files_at = Some(p.center(1) + vec2(0.0, 30.0));
        p.step(vec![]);
        assert_eq!(p.thumbs.gap, Some(2));
    }
}
