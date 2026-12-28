//! Прев'ю друку: аркуші, які справді вийдуть із принтера, і пошук порожніх сторінок.
//!
//! Пропущена сторінка зі змістом - втрата, а зайвий порожній аркуш - ні. Тому порожньою сторінка вважається,
//! лише якщо в ній немає власного тексту і на зображенні теж нічого не видно.

use super::{Area, FIELD, MARGIN, Paper, Sheet, format_range, grid, place, sides};
use crate::{
    look,
    pdf_engine::{DocId, PageSize, RenderRequest, RenderedImage, page_model::Page, text_layer::PageText},
    scanner::blank_filter,
    viewer::{TextureCache, UNIT_UV},
};
use eframe::egui::{self, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use std::collections::HashMap;

/// Стільки сторінок перевіряється водночас.
const AHEAD: usize = 8;
/// Роздільність, на яку розраховано пошук порожніх сторінок, і найдовша сторона зображення.
const DPI: f32 = 150.0;
const LONGEST: f32 = 1800.0;
const CACHE_MB: usize = 48;
const A4: PageSize = [595.0, 842.0];
const A6: PageSize = [297.6, 419.5];

#[derive(Clone, Copy, PartialEq)]
enum Check {
    /// Рушій читає текст.
    Asked,
    /// Тексту немає: треба подивитися на саму сторінку.
    Look,
    Blank,
    Filled,
}

pub struct Preview {
    doc: DocId,
    /// Порядок сторінок, які треба перевірити або показати.
    pages: Vec<Sheet>,
    checks: HashMap<Page, Check>,
    checking: bool,
    /// Малюнки для показу, яких у цьому кадрі бракує.
    missing: Vec<RenderRequest>,
    /// Малюнки, замовлені в цьому кадрі: решта належить самому документу.
    asked: Vec<RenderRequest>,
    /// Ширина малюнка сторінки в пікселях екрана.
    width: f32,
    cache: TextureCache,
}

/// Як лягають сторінки на папір.
#[derive(Clone, Copy)]
pub struct Layout {
    pub duplex: bool,
    /// Сторінку вписано в аркуш А4.
    pub fit: bool,
    /// Папір - конверт А6.
    pub a6: bool,
    pub copies: u16,
    /// Сторінок на боці аркуша.
    pub per_side: usize,
}

fn look_request(doc: &DocId, sheet: &Sheet) -> (RenderRequest, f32) {
    let dpi = DPI.min(LONGEST * 72.0 / sheet.size[0].max(sheet.size[1]).max(1.0));
    let full = sheet.size.map(|v| (v * dpi / 72.0).round().max(1.0) as u32);
    (RenderRequest { doc: doc.clone(), page: sheet.page, full, crop: [0, 0, full[0], full[1]], thumb: false }, dpi)
}

impl Preview {
    pub fn new(doc: DocId) -> Self {
        Self { doc, pages: Vec::new(), checks: HashMap::new(), checking: false, missing: Vec::new(), asked: Vec::new(), width: 0.0, cache: TextureCache::new(CACHE_MB) }
    }

    /// `check` - шукати серед `pages` порожні.
    pub fn set_pages(&mut self, pages: Vec<Sheet>, check: bool) {
        (self.pages, self.checking) = (pages, check);
    }

    pub fn is_blank(&self, page: Page) -> bool {
        self.checking && self.checks.get(&page) == Some(&Check::Blank)
    }

    /// Скільки сторінок уже перевірено; `None` - перевірку закінчено.
    pub fn progress(&self) -> Option<usize> {
        let known = |s: &&Sheet| matches!(self.checks.get(&s.page), Some(Check::Blank | Check::Filled));
        let done = self.pages.iter().filter(known).count();
        (self.checking && done < self.pages.len()).then_some(done)
    }

    /// Сторінки, текст яких треба прочитати.
    pub fn questions(&mut self) -> Vec<Page> {
        if !self.checking {
            return Vec::new();
        }
        let mut free = AHEAD.saturating_sub(self.checks.values().filter(|c| **c == Check::Asked).count());
        let mut out = Vec::new();
        for sheet in &self.pages {
            if free == 0 {
                break;
            }
            // Та сама сторінка буває в документі двічі.
            self.checks.entry(sheet.page).or_insert_with(|| {
                free -= 1;
                out.push(sheet.page);
                Check::Asked
            });
        }
        out
    }

    pub fn text_read(&mut self, page: Page, text: &PageText) {
        let (visible, hidden) = text.letters();
        self.checks.insert(page, if visible + hidden > 0 { Check::Filled } else { Check::Look });
    }

    fn looks(&self) -> impl Iterator<Item = &Sheet> {
        self.pages.iter().filter(|s| self.checking && self.checks.get(&s.page) == Some(&Check::Look))
    }

    /// Зображення, яких бракує для показу й перевірки.
    pub fn wanted(&mut self) -> Vec<RenderRequest> {
        let mut out = std::mem::take(&mut self.missing);
        out.extend(self.looks().take(AHEAD).map(|s| look_request(&self.doc, s).0));
        self.asked.clone_from(&out);
        out
    }

    fn show_request(&self, sheet: &Sheet) -> RenderRequest {
        let scale = self.width / sheet.size[0].max(sheet.size[1]).max(1.0);
        let full = sheet.size.map(|v| (v * scale).round().max(1.0) as u32);
        RenderRequest { doc: self.doc.clone(), page: sheet.page, full, crop: [0, 0, full[0], full[1]], thumb: false }
    }

    pub fn expects(&self, request: &RenderRequest) -> bool {
        self.asked.contains(request)
    }

    pub fn receive(&mut self, ctx: &egui::Context, image: RenderedImage, limit: f32) {
        self.asked.retain(|r| *r != image.request);
        let sheet = self.pages.iter().find(|s| s.page == image.request.page);
        if let Some((request, dpi)) = sheet.map(|s| look_request(&self.doc, s))
            && request == image.request
            && self.checks.get(&request.page) == Some(&Check::Look)
        {
            let gray: Vec<u8> = image.rgba.chunks_exact(4).map(|p| ((u32::from(p[0]) * 77 + u32::from(p[1]) * 151 + u32::from(p[2]) * 28) >> 8) as u8).collect();
            // Сторінку, якої не вдалося намалювати, порожньою не називаємо.
            let blank = !gray.is_empty() && blank_filter::is_blank(&gray, request.full[0] as usize, dpi, limit);
            self.checks.insert(request.page, if blank { Check::Blank } else { Check::Filled });
        } else {
            self.cache.insert(ctx, image);
        }
    }

    /// Аркуші, що вийдуть із принтера.
    pub fn show(&mut self, ui: &mut Ui, layout: Layout, height: f32) {
        const GAP: f32 = 12.0;
        self.cache.begin_frame();
        self.missing.clear();
        let c = look::colors(ui);
        let sheets: Vec<Sheet> = self.pages.iter().filter(|s| !self.is_blank(s.page)).copied().collect();
        let many = layout.per_side > 1;
        let mut arranged = if many { sides(&sheets, layout.per_side, FIELD, layout.fit) } else { Vec::new() }.into_iter();
        let sides: Vec<(&[Sheet], Option<grid::Side>)> = sheets.chunks(layout.per_side.max(1)).map(|pages| (pages, arranged.next())).collect();
        let papers = if layout.duplex { sides.len().div_ceil(2) } else { sides.len() };
        ui.label(RichText::new(tr!("Буде надруковано", "Will be printed")).strong());
        let copies = if layout.copies > 1 { format!(" × {}", layout.copies) } else { String::new() };
        ui.label(RichText::new(trf!("Сторінок: {}, аркушів: {papers}{copies}", "Pages: {}, sheets: {papers}{copies}", sheets.len())).color(c.weak));
        ui.add_space(4.0);
        let frame = egui::Frame::new().fill(c.canvas).corner_radius(10).inner_margin(10);
        frame.show(ui, |ui| {
            let (width, height) = (ui.available_width(), (height - 66.0).max(120.0));
            egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink(false).show(ui, |ui| {
                // Смуга гортання лежить поверх вмісту.
                // Дрібні сторінки видно краще, якщо аркуш займає всю ширину.
                let columns = if many && !layout.duplex { 1 } else { 2 };
                let cell = (width - 12.0 - GAP * (columns - 1) as f32) / columns as f32;
                let part = 1.0 / ((1 << layout.per_side.max(1).ilog2()) as f32).sqrt();
                self.width = (cell * 1.42 * part * ui.ctx().pixels_per_point()).round();
                for (row, pair) in sides.chunks(columns).enumerate() {
                    let lying = |side: &Option<grid::Side>| side.as_ref().is_some_and(grid::Side::is_landscape);
                    let tall = cell * if pair.iter().all(|s| lying(&s.1)) { 0.71 } else { 1.42 };
                    let head = if layout.duplex { 20.0 } else { 0.0 };
                    let (rect, _) = ui.allocate_exact_size(vec2(width - 12.0, head + tall + 26.0), Sense::hover());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    if layout.duplex {
                        let text = trf!("Аркуш {}", "Sheet {}", row + 1);
                        ui.painter().text(rect.min, Align2::LEFT_TOP, text, FontId::proportional(13.0), c.text);
                    }
                    for side in 0..columns {
                        let left = rect.min.x + side as f32 * (cell + GAP);
                        let place = Rect::from_min_size(pos2(left, rect.min.y + head), vec2(cell, tall));
                        match pair.get(side) {
                            Some((pages, Some(side))) => self.side(ui, pages, side, place),
                            Some((pages, None)) => self.page(ui, &pages[0], place, layout),
                            None if layout.duplex => {
                                let paper = Rect::from_center_size(place.center(), vec2(cell, tall));
                                ui.painter().rect(paper, 2, c.field, Stroke::new(1.0, c.line), StrokeKind::Inside);
                                let text = tr!("зворот порожній", "back is empty");
                                ui.painter().text(place.center(), Align2::CENTER_CENTER, text, FontId::proportional(12.0), c.weak);
                            }
                            None => {}
                        }
                    }
                }
            });
        });
        self.cache.end_frame();
    }

    fn page(&mut self, ui: &Ui, sheet: &Sheet, place: Rect, layout: Layout) {
        let c = look::colors(ui);
        let [w, h] = sheet.size.map(|v| v.max(1.0));
        let lying = |[a, b]: PageSize| if w > h { [b, a] } else { [a, b] };
        let paper = match (layout.a6, layout.fit) {
            (true, _) => lying(A6),
            (_, true) => lying(A4),
            _ => [w, h],
        };
        let scale = (place.width() / paper[0]).min(place.height() / paper[1]);
        let sheet_rect = Rect::from_center_size(place.center(), vec2(paper[0], paper[1]) * scale);
        let inside = scale * if layout.fit { (paper[0] / w).min(paper[1] / h) } else { 1.0 };
        let image = if layout.a6 { on_envelope(sheet.size, paper, sheet_rect, scale) } else { Rect::from_center_size(place.center(), vec2(w, h) * inside) };
        ui.painter().rect_filled(sheet_rect, 1, Color32::WHITE);
        self.picture(ui, sheet, image, 0);
        ui.painter().rect_stroke(sheet_rect, 1, Stroke::new(1.0, c.line), StrokeKind::Outside);
        // Номер сторінки в документі, а не на папері: так видно, котрі пропущено.
        let number = sheet.number + 1;
        caption(ui, place, trf!("стор. {number}", "page {number}"));
    }

    /// Кілька сторінок на боці аркуша А4.
    fn side(&mut self, ui: &Ui, pages: &[Sheet], side: &grid::Side, place: Rect) {
        let paper = if side.is_landscape() { [A4[1], A4[0]] } else { A4 };
        let scale = (place.width() / paper[0]).min(place.height() / paper[1]);
        let sheet_rect = Rect::from_center_size(place.center(), vec2(paper[0], paper[1]) * scale);
        ui.painter().rect_filled(sheet_rect, 1, Color32::WHITE);
        for (sheet, cell) in pages.iter().zip(&side.cells) {
            let [x, y, w, h] = cell.rect;
            let at = sheet_rect.min + vec2(MARGIN + x, MARGIN + y) * scale;
            self.picture(ui, sheet, Rect::from_min_size(at, vec2(w, h) * scale), cell.turn);
        }
        ui.painter().rect_stroke(sheet_rect, 1, Stroke::new(1.0, look::colors(ui).line), StrokeKind::Outside);
        let list = format_range(pages.iter().map(|s| s.number));
        caption(ui, place, trf!("стор. {list}", "pages {list}"));
    }

    /// Сторінка на папері; `turn` - 0 або 3 чверті.
    fn picture(&mut self, ui: &Ui, sheet: &Sheet, at: Rect, turn: u8) {
        let request = self.show_request(sheet);
        let texture = self.cache.whole(&self.doc, sheet.page);
        match texture {
            Some((texture, _)) if turn == 0 => drop(ui.painter().image(texture, at, UNIT_UV, Color32::WHITE)),
            Some((texture, _)) => {
                // Верх сторінки - біля лівого краю.
                let mut mesh = egui::Mesh::with_texture(texture);
                let corners = [at.left_top(), at.right_top(), at.right_bottom(), at.left_bottom()];
                let source = [pos2(1.0, 0.0), pos2(1.0, 1.0), pos2(0.0, 1.0), pos2(0.0, 0.0)];
                mesh.vertices = corners.into_iter().zip(source).map(|(pos, uv)| egui::epaint::Vertex { pos, uv, color: Color32::WHITE }).collect();
                mesh.indices = vec![0, 1, 2, 0, 2, 3];
                ui.painter().add(mesh);
            }
            None => {}
        }
        if texture.is_none_or(|t| t.1 != request.full) {
            self.missing.push(request);
        }
    }
}

/// Місце сторінки на конверті `paper` - те саме, що й на принтері.
fn on_envelope(size: PageSize, paper: PageSize, on: Rect, scale: f32) -> Rect {
    /// Точок принтера в пункті: `place` заокруглює до цілих.
    const DOTS: f32 = 10.0;
    let area = Area { dpi: [72.0 * DOTS; 2], printable: paper.map(|v| (v - 2.0 * MARGIN) * DOTS), physical: paper.map(|v| v * DOTS), offset: [MARGIN * DOTS; 2] };
    let [x, y, w, h] = place(size, &area, Paper::A6).0.map(|v| v as f32 / DOTS * scale);
    Rect::from_min_size(on.min + vec2(MARGIN, MARGIN) * scale + vec2(x, y), vec2(w, h))
}

/// Підпис під аркушем, не ширший за нього.
fn caption(ui: &Ui, place: Rect, text: String) {
    let mut job = egui::text::LayoutJob::simple_singleline(text, FontId::proportional(12.5), look::colors(ui).weak);
    job.wrap = egui::text::TextWrapping::truncate_at_width(place.width());
    let text = ui.painter().layout_job(job);
    ui.painter().galley(pos2(place.center().x - text.size().x / 2.0, place.max.y + 4.0), text, Color32::PLACEHOLDER);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(number: usize) -> Sheet {
        Sheet { page: Page::main(number), size: A4, number }
    }

    fn picture(preview: &Preview, number: usize, ink: bool) -> RenderedImage {
        let request = look_request(&preview.doc, &sheet(number)).0;
        let [w, h] = request.full.map(|v| v as usize);
        let mut rgba = vec![255; w * h * 4];
        if ink {
            rgba[w * h * 2..w * h * 2 + w * 4 * 40].fill(0);
        }
        RenderedImage { request, rgba }
    }

    #[test]
    fn empty_backs_are_found_before_printing() {
        let ctx = egui::Context::default();
        let mut p = Preview::new("d".into());
        p.set_pages((0..4).map(sheet).collect(), true);
        assert_eq!((p.questions().len(), p.questions().len(), p.progress()), (4, 0, Some(0)));
        let words = PageText::from_words(&[vec![("Наказ".into(), [1.0, 1.0, 9.0, 9.0])]]);
        p.text_read(Page::main(0), &words);
        (1..4).for_each(|i| p.text_read(Page::main(i), &PageText::default()));
        // Без тексту - ще не порожня: третя сторінка - скан.
        assert_eq!((p.progress(), p.wanted().len()), (Some(1), 3));
        for (i, ink) in [(1, false), (2, true), (3, false)] {
            let image = picture(&p, i, ink);
            assert!(p.expects(&image.request));
            p.receive(&ctx, image, 0.35);
        }
        assert_eq!(p.progress(), None);
        assert_eq!((0..4).filter(|i| p.is_blank(Page::main(*i))).collect::<Vec<_>>(), [1, 3]);
        assert!(p.wanted().is_empty());
        // Галочку знято: друкується все.
        p.set_pages((0..4).map(sheet).collect(), false);
        assert!((0..4).all(|i| !p.is_blank(Page::main(i))));
    }

    #[test]
    fn page_that_was_not_drawn_is_printed() {
        let mut p = Preview::new("d".into());
        p.set_pages(vec![sheet(0)], true);
        p.questions();
        p.text_read(Page::main(0), &PageText::default());
        let request = look_request(&p.doc, &sheet(0)).0;
        p.receive(&egui::Context::default(), RenderedImage { request, rgba: Vec::new() }, 0.35);
        assert!(p.progress().is_none() && !p.is_blank(Page::main(0)));
    }
}
