//! Вигляд програми: кольори світлого й темного оформлення, шрифти, значки та власні кнопки.

pub mod icons;

use crate::{config::Theme, lang::Language};
use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Painter, Pos2, Rect, Response, RichText, Sense,
    Shadow, Stroke, StrokeKind, TextStyle, Ui, WidgetInfo, Role, pos2, vec2,
};
use icons::Icon;
use std::{path::PathBuf, sync::Arc};

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// Тло й текст кольорової картки.
#[derive(Clone, Copy)]
pub struct Tint {
    pub back: Color32,
    pub text: Color32,
}

const fn tint(back: u32, text: u32) -> Tint {
    Tint { back: rgb(back), text: rgb(text) }
}

pub struct Colors {
    /// Рейка інструментів, вкладки й заголовок вікна.
    pub chrome: Color32,
    /// Панелі, вікна й активна вкладка.
    pub surface: Color32,
    /// Стрічка мініатюр.
    pub side: Color32,
    /// Тло довкола сторінки.
    pub canvas: Color32,
    pub line: Color32,
    pub field: Color32,
    pub text: Color32,
    pub weak: Color32,
    /// Головна кнопка.
    pub accent: Color32,
    /// Той самий колір для тексту й значків.
    pub accent_text: Color32,
    pub accent_soft: Color32,
    pub hover: Color32,
    pub shade: u8,
    pub good: Tint,
    pub warn: Tint,
    pub bad: Tint,
    pub info: Tint,
    /// Картки початкового екрана.
    pub cards: [Tint; 4],
}

static LIGHT: Colors = Colors {
    chrome: rgb(0xE9EEF6),
    surface: rgb(0xFFFFFF),
    side: rgb(0xF7F9FC),
    canvas: rgb(0xEEF2F8),
    line: rgb(0xDBE2ED),
    field: rgb(0xF3F6FB),
    text: rgb(0x1C2840),
    weak: rgb(0x5C6980),
    accent: rgb(0x1A5FD0),
    accent_text: rgb(0x1A5FD0),
    accent_soft: rgb(0xE6EFFD),
    hover: rgb(0xDDE5F1),
    shade: 26,
    good: tint(0xDDF3E5, 0x17603A),
    warn: tint(0xFDEBD0, 0x7A4300),
    bad: tint(0xFBE0E0, 0x9B1C1C),
    info: tint(0xDFEBFC, 0x17488F),
    cards: [tint(0x123A6B, 0xFFFFFF), tint(0xD9EBE4, 0x12453A), tint(0xFDE6CF, 0x6B3A0B), tint(0xE3E1F6, 0x34307A)],
};

static DARK: Colors = Colors {
    chrome: rgb(0x161B25),
    surface: rgb(0x1E2431),
    side: rgb(0x1A202B),
    canvas: rgb(0x10141B),
    line: rgb(0x323B4C),
    field: rgb(0x151A24),
    text: rgb(0xE6EBF4),
    weak: rgb(0x9CA8BC),
    accent: rgb(0x2B6BDD),
    accent_text: rgb(0x86B4FF),
    accent_soft: rgb(0x23365C),
    hover: rgb(0x2A3242),
    shade: 110,
    good: tint(0x173A28, 0x9BE3B8),
    warn: tint(0x46300F, 0xFFCF8A),
    bad: tint(0x4A2024, 0xFFB3B3),
    info: tint(0x1D3355, 0xB5D1FF),
    cards: [tint(0x1D4E8F, 0xFFFFFF), tint(0x1D3E35, 0xB4E5D4), tint(0x4A3218, 0xFFD3A3), tint(0x302D5E, 0xCFCBFF)],
};

pub fn colors(ui: &Ui) -> &'static Colors {
    of(ui.visuals().dark_mode)
}

pub fn of(dark: bool) -> &'static Colors {
    if dark { &DARK } else { &LIGHT }
}

/// Напівжирний шрифт заголовків і головних кнопок.
const BOLD: &str = "bold";

/// Системні шрифти Windows: звичний вигляд і повна кирилиця.
pub fn setup(ctx: &egui::Context, theme: Theme) {
    ctx.set_theme(theme);
    let folder = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    // Другий шрифт потрібен лише для окремих знаків, яких немає в основному.
    for (place, name, file) in [(0, "segoe", "segoeui.ttf"), (1, "symbols", "seguisym.ttf")] {
        if let Ok(bytes) = std::fs::read(folder.join(file)) {
            fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
            let family = fonts.families.entry(FontFamily::Proportional).or_default();
            family.insert(place.min(family.len()), name.into());
        }
    }
    let mut bold = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Ok(bytes) = std::fs::read(folder.join("seguisb.ttf")) {
        fonts.font_data.insert(BOLD.into(), Arc::new(egui::FontData::from_owned(bytes)));
        bold.insert(0, BOLD.into());
    }
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold);
    ctx.set_fonts(fonts);

    for (theme, dark) in [(egui::Theme::Light, false), (egui::Theme::Dark, true)] {
        ctx.set_visuals_of(theme, visuals(dark));
    }
    ctx.all_styles_mut(|s| {
        // Ctrl+C належить виділенню в документі, а не написам інтерфейсу.
        s.interaction.selectable_labels = false;
        s.text_styles.insert(TextStyle::Heading, FontId::new(19.0, FontFamily::Name(BOLD.into())));
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(11.0, 5.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.window_margin = Margin::same(20);
        s.spacing.menu_margin = Margin::same(6);
    });
    // Ctrl+/- змінює масштаб документа, а не інтерфейсу.
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
}

fn visuals(dark: bool) -> egui::Visuals {
    let c = of(dark);
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    (v.panel_fill, v.window_fill, v.faint_bg_color) = (c.surface, c.surface, c.side);
    (v.extreme_bg_color, v.text_edit_bg_color) = (c.field, Some(c.field));
    v.weak_text_color = Some(c.weak);
    v.hyperlink_color = c.accent_text;
    (v.warn_fg_color, v.error_fg_color) = (c.warn.text, c.bad.text);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.window_stroke = Stroke::new(1.0, c.line);
    v.window_shadow = Shadow { offset: [0, 10], blur: 34, spread: 0, color: Color32::from_black_alpha(c.shade * 2) };
    v.popup_shadow = Shadow { offset: [0, 5], blur: 18, spread: 0, color: Color32::from_black_alpha(c.shade * 2) };
    v.selection.bg_fill = c.accent_soft;
    v.selection.stroke = Stroke::new(1.0, c.accent_text);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, c.line);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, c.text);
    for (w, fill, line) in [
        (&mut v.widgets.inactive, c.field, c.line),
        (&mut v.widgets.hovered, c.hover, c.weak),
        (&mut v.widgets.active, c.accent_soft, c.accent_text),
        (&mut v.widgets.open, c.hover, c.line),
    ] {
        (w.bg_fill, w.weak_bg_fill) = (fill, fill);
        w.bg_stroke = Stroke::new(1.0, line);
        w.fg_stroke = Stroke::new(1.2, c.text);
        w.expansion = 0.0;
    }
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = CornerRadius::same(8);
    }
    v
}

pub fn icon(painter: &Painter, center: Pos2, size: f32, icon: Icon, color: Color32) {
    let stroke = Stroke::new((size / 13.0).clamp(1.3, 3.0), color);
    let at = |[x, y]: [f32; 2]| center + (vec2(x, y) - vec2(12.0, 12.0)) * (size / 24.0);
    for line in icon {
        painter.line(line.iter().copied().map(at).collect(), stroke);
    }
}

/// Напівжирний напис довільного розміру.
pub fn bold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).text_style(TextStyle::Heading).size(size)
}

/// Головна дія вікна чи панелі.
pub fn primary(ui: &Ui, text: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(bold(text, 14.0).color(Color32::WHITE)).fill(colors(ui).accent).stroke(Stroke::NONE)
}

fn name(response: &Response, enabled: bool, text: &str) {
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, text));
}

fn focus(ui: &Ui, response: &Response, radius: u8) {
    if response.has_focus() {
        ui.painter().rect_stroke(response.rect, radius, Stroke::new(2.0, colors(ui).accent_text), StrokeKind::Inside);
    }
}

/// Рамка діалогу: як у меню, але з ширшими полями.
pub fn modal(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::popup(&ctx.global_style()).inner_margin(18)
}

/// Сторона кнопки без напису.
pub const TOOL: f32 = 32.0;

/// Розмір кнопки рейки: з підписом або лише значок, коли вікно мале.
pub fn rail_size(compact: bool) -> egui::Vec2 {
    if compact { vec2(40.0, 38.0) } else { vec2(92.0, 60.0) }
}

/// Інструмент на рейці ліворуч.
pub fn rail(ui: &mut Ui, picture: Icon, text: &str, compact: bool, selected: bool) -> Response {
    let c = colors(ui);
    let (rect, response) = ui.allocate_exact_size(rail_size(compact), Sense::click());
    name(&response, ui.is_enabled(), text);
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter().add(shadow(c, 6).as_shape(rect, 10));
            ui.painter().rect_filled(rect, 10, c.surface);
        } else if response.hovered() {
            ui.painter().rect_filled(rect, 10, c.hover);
        }
        let color = if selected { c.accent_text } else { c.text.gamma_multiply(0.85) };
        let middle = if compact { rect.center() } else { rect.center() - vec2(0.0, 10.0) };
        icon(ui.painter(), middle, 22.0, picture, color);
        if !compact {
            let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(12.5), color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 2.0);
            let galley = ui.painter().layout_job(job);
            ui.painter().galley(pos2(rect.center().x - galley.size().x / 2.0, rect.max.y - 23.0), galley, color);
        }
        focus(ui, &response, 10);
    }
    if compact { response.on_hover_text(text) } else { response }
}

/// Головна кнопка внизу панелі: на всю ширину, напис посередині.
pub fn wide(ui: &mut Ui, enabled: bool, height: f32, button: egui::Button<'_>) -> Response {
    let size = vec2(ui.available_width(), height);
    ui.add_enabled_ui(enabled, |ui| ui.add_sized(size, button)).inner
}

/// Кнопка без рамки: значок і, якщо є місце, напис.
pub fn tool(ui: &mut Ui, picture: Icon, text: Option<&str>, hint: &str) -> Response {
    let c = colors(ui);
    let galley = text.map(|t| ui.painter().layout_no_wrap(t.to_owned(), TextStyle::Button.resolve(ui.style()), c.text));
    let width = galley.as_ref().map_or(TOOL, |g| g.size().x + 46.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, TOOL), Sense::click());
    name(&response, ui.is_enabled(), text.unwrap_or(hint));
    if ui.is_rect_visible(rect) {
        if response.is_pointer_button_down_on() || response.hovered() {
            ui.painter().rect_filled(rect, 8, c.hover);
        }
        icon(ui.painter(), pos2(rect.min.x + if galley.is_some() { 20.0 } else { 16.0 }, rect.center().y), 18.0, picture, c.text);
        if let Some(g) = galley {
            ui.painter().galley(pos2(rect.min.x + 35.0, rect.center().y - g.size().y / 2.0), g, c.text);
        }
        focus(ui, &response, 8);
    }
    response.on_hover_text(hint)
}

/// Випадний список мов; показує поточну. Повертає вибрану.
pub fn language(ui: &mut Ui, current: Language) -> Option<Language> {
    let c = colors(ui);
    // Обидві назви: перемикач має впізнати й той, хто не розуміє решти вікна.
    let hint = "Мова / Language";
    let galley = ui.painter().layout_no_wrap(current.code().to_owned(), TextStyle::Button.resolve(ui.style()), c.text);
    let (rect, response) = ui.allocate_exact_size(vec2(galley.size().x + 64.0, TOOL), Sense::click());
    name(&response, ui.is_enabled(), hint);
    let open = egui::Popup::menu(&response).is_open();
    if response.hovered() || open {
        ui.painter().rect_filled(rect, 8, c.hover);
    }
    icon(ui.painter(), pos2(rect.min.x + 18.0, rect.center().y), 18.0, icons::GLOBE, c.text);
    ui.painter().galley(pos2(rect.min.x + 33.0, rect.center().y - galley.size().y / 2.0), galley, c.text);
    icon(ui.painter(), pos2(rect.max.x - 14.0, rect.center().y), 14.0, icons::DOWN, c.weak);
    focus(ui, &response, 8);
    let mut chosen = None;
    egui::Popup::menu(&response).align(egui::RectAlign::BOTTOM_END).show(|ui| {
        ui.set_min_width(150.0);
        for language in Language::ALL {
            if ui.selectable_label(language == current, language.name()).clicked() {
                chosen = Some(language).filter(|l| *l != current);
                ui.close();
            }
        }
    });
    if !open {
        response.on_hover_text(hint);
    }
    chosen
}

/// Непримітна кнопка на всю ширину рейки.
pub fn handle(ui: &mut Ui, picture: Icon, hint: &str) -> Response {
    let c = colors(ui);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::click());
    name(&response, ui.is_enabled(), hint);
    if response.hovered() {
        ui.painter().rect_filled(rect, 6, c.hover);
    }
    icon(ui.painter(), rect.center(), 14.0, picture, if response.hovered() { c.text } else { c.weak.gamma_multiply(0.7) });
    focus(ui, &response, 6);
    response.on_hover_text(hint)
}

/// Перемикач із двох значків; `second` - вибрано другий.
pub fn switch(ui: &mut Ui, second: &mut bool, [first, other]: [(Icon, &str); 2]) {
    const SIDE: f32 = 32.0;
    let c = colors(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(SIDE * 2.0 + 4.0, SIDE + 4.0), Sense::hover());
    ui.painter().rect(rect, 9, c.field, Stroke::new(1.0, c.line), egui::StrokeKind::Inside);
    for (i, (picture, hint)) in [first, other].into_iter().enumerate() {
        let at = Rect::from_min_size(rect.min + vec2(2.0 + SIDE * i as f32, 2.0), vec2(SIDE, SIDE));
        let mut response = ui.interact(at, ui.scope_id().with(("switch", hint)), Sense::click());
        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, *second == (i == 1), hint));
        if response.clicked() {
            *second = i == 1;
            response.mark_changed();
        }
        let selected = *second == (i == 1);
        if selected || response.hovered() {
            ui.painter().rect_filled(at, 7, if selected { c.accent_soft } else { c.hover });
        }
        icon(ui.painter(), at.center(), 18.0, picture, if selected { c.accent_text } else { c.weak });
        focus(ui, &response, 7);
        response.on_hover_text(hint);
    }
}

/// Маленький хрестик.
pub fn close(ui: &mut Ui, color: Color32, hint: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
    name(&response, ui.is_enabled(), hint);
    if response.hovered() {
        ui.painter().rect_filled(rect, 6, color.gamma_multiply(0.15));
    }
    icon(ui.painter(), rect.center(), 14.0, icons::CLOSE, color);
    focus(ui, &response, 6);
    response.on_hover_text(hint)
}

/// Заголовок бічної панелі з хрестиком. Повертає `true`, якщо панель закривають.
pub fn panel_title(ui: &mut Ui, text: &str, hint: &str) -> bool {
    ui.horizontal(|ui| {
        ui.heading(text);
        let weak = colors(ui).weak;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| close(ui, weak, hint).clicked()).inner
    })
    .inner
}

/// Картка вибору на всю ширину панелі.
pub fn choice<T: PartialEq>(ui: &mut Ui, value: &mut T, this: T, text: &str) -> Response {
    let c = colors(ui);
    let selected = *value == this;
    let (rect, mut response) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::RadioButton, ui.is_enabled(), selected, text));
    let (back, line) = match selected {
        true => (c.accent_soft, Stroke::new(1.6, c.accent_text)),
        false if response.hovered() => (c.field, Stroke::new(1.0, c.weak)),
        false => (c.surface, Stroke::new(1.0, c.line)),
    };
    ui.painter().rect(rect, 10, back, line, StrokeKind::Inside);
    let color = if selected { c.accent_text } else { c.text };
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), TextStyle::Body.resolve(ui.style()), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 44.0);
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(pos2(rect.min.x + 13.0, rect.center().y - galley.size().y / 2.0), galley, color);
    if selected {
        icon(ui.painter(), pos2(rect.max.x - 19.0, rect.center().y), 17.0, icons::CHECK, color);
    }
    focus(ui, &response, 10);
    if response.clicked() {
        *value = this;
        response.mark_changed();
    }
    response
}

/// Повідомлення над документом. Кнопки додаються справа наліво.
pub fn banner(ui: &mut Ui, id: &'static str, tint: Tint, picture: Icon, text: &str, buttons: impl FnOnce(&mut Ui)) {
    let outside = Frame::new().fill(colors(ui).canvas).inner_margin(Margin { left: 14, right: 14, top: 10, bottom: 0 });
    egui::Panel::top(id).show_separator_line(false).frame(outside).show(ui, |ui| {
        Frame::new().fill(tint.back).corner_radius(10).inner_margin(Margin::symmetric(12, 6)).show(ui, |ui| {
            // Кнопки прозорі: на кольоровій картці звичайні мали б чужий колір.
            let w = &mut ui.visuals_mut().widgets;
            for (state, share) in [(&mut w.inactive, 0.0), (&mut w.hovered, 0.12), (&mut w.active, 0.2)] {
                state.weak_bg_fill = tint.text.gamma_multiply(share);
                state.bg_stroke = Stroke::new(1.0, tint.text.gamma_multiply(0.45));
                state.fg_stroke.color = tint.text;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                buttons(ui);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                    icon(ui.painter(), rect.center(), 20.0, picture, tint.text);
                    ui.add(egui::Label::new(RichText::new(text).color(tint.text)).truncate()).on_hover_text(text);
                });
            });
        });
    });
}

fn shadow(c: &Colors, blur: u8) -> Shadow {
    Shadow { offset: [0, (blur / 4) as i8], blur, spread: 0, color: Color32::from_black_alpha(c.shade) }
}

/// Тінь під сторінкою документа.
pub fn sheet_shadow(painter: &Painter, rect: Rect, dark: bool) {
    painter.add(shadow(of(dark), 20).as_shape(rect, 0));
}

/// Велика кольорова картка початкового екрана.
pub fn card(ui: &mut Ui, size: egui::Vec2, tint: Tint, picture: Icon, title: &str, about: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    name(&response, ui.is_enabled(), title);
    if response.hovered() {
        ui.painter().add(shadow(colors(ui), 22).as_shape(rect, 18));
    }
    ui.painter().rect_filled(rect, 18, tint.back);
    let left = rect.min.x + 20.0;
    icon(ui.painter(), pos2(left + 16.0, rect.min.y + 38.0), 34.0, picture, tint.text);
    let line = |text: &str, font: FontId, color: Color32| {
        let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, color, rect.width() - 34.0);
        (job.wrap.max_rows, job.wrap.break_anywhere) = (2, false);
        ui.painter().layout_job(job)
    };
    let about = line(about, FontId::proportional(13.0), tint.text.gamma_multiply(0.82));
    let title = line(title, FontId::new(17.5, TextStyle::Heading.resolve(ui.style()).family), tint.text);
    let bottom = rect.max.y - 16.0 - about.size().y;
    ui.painter().galley(pos2(left, bottom - 3.0 - title.size().y), title, tint.text);
    ui.painter().galley(pos2(left, bottom), about, tint.text);
    focus(ui, &response, 18);
    response
}

/// Значок у клітинці заданого розміру.
pub fn picture(ui: &mut Ui, size: f32, picture: Icon, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    icon(ui.painter(), rect.center(), size, picture, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light(c: Color32) -> f32 {
        let part = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * part(c.r()) + 0.7152 * part(c.g()) + 0.0722 * part(c.b())
    }

    /// Поріг доступності WCAG AA для звичайного тексту.
    #[test]
    fn text_is_readable_in_both_themes() {
        let contrast = |a, b| {
            let (a, b) = (light(a), light(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for dark in [false, true] {
            let c = of(dark);
            let mut pairs = vec![(Color32::WHITE, c.accent)];
            for back in [c.chrome, c.surface, c.side, c.canvas, c.field] {
                pairs.extend([(c.text, back), (c.weak, back)]);
            }
            pairs.extend([c.surface, c.accent_soft].map(|back| (c.accent_text, back)));
            pairs.extend([c.warn.text, c.bad.text].map(|text| (text, c.surface)));
            pairs.extend([c.good, c.warn, c.bad, c.info].into_iter().chain(c.cards).map(|t| (t.text, t.back)));
            for (text, back) in pairs {
                assert!(contrast(text, back) >= 4.5, "темне: {dark}, {text:?} на {back:?}: {:.2}", contrast(text, back));
            }
        }
    }
}
