//! Шаблони штампів і їх вшивання в PDF анотаціями `/Stamp` із рядком `/EntryText` у `/AP/N`.

use super::{
    Grid, Rect, Slot,
    font::{Line, add_stream},
    moved, union,
};
use crate::pdf_engine::page_model::Shifts;
use lopdf::{Dictionary, Document, IncrementalDocument, LoadOptions, Object, ObjectId, dictionary};
use std::collections::HashMap;

fn no_stamp() -> &'static str {
    tr!("На першій сторінці файлу немає штампа.", "There is no stamp on the first page of the file.")
}

/// Матриця PDF: x' = a*x + c*y + e, y' = b*x + d*y + f.
type Matrix = [f32; 6];

/// Штамп, витягнутий із файлу користувача.
pub struct Template {
    /// Файл шаблону: звідси копіюються потоки й шрифти.
    doc: Document,
    stamp: Dictionary,
    popup: Option<(Dictionary, Rect)>,
    form: ObjectId,
    /// Місце на базовій сторінці А4.
    rect: Rect,
    /// Переводить вигляд штампа у `rect`.
    fit: Matrix,
    /// Файл - сам штамп, а не аркуш: місце вибрала програма.
    pub bare: bool,
}

/// Аркуш, менший за це, - сам штамп у натуральну величину (штампи користувача - 170 x 85 і 170 x 99 пт).
const BARE: [f32; 2] = [360.0, 250.0];

fn real(v: f32) -> Object {
    Object::Real(v.into())
}

fn numbers<const N: usize>(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<[f32; N]> {
    let array = dict.get_deref(key, doc).ok()?.as_array().ok()?;
    let values: Vec<f32> = array.iter().filter_map(|v| doc.dereference(v).ok()?.1.as_float().ok()).collect();
    values.try_into().ok()
}

fn rect(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<Rect> {
    let r = numbers::<4>(doc, dict, key)?;
    let r = [r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])];
    (r[2] - r[0] > 0.01 && r[3] - r[1] > 0.01).then_some(r)
}

/// Властивість сторінки, яку можна успадкувати від вузлів дерева.
fn inherited<'a>(doc: &'a Document, page: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    let mut node = page;
    for _ in 0..64 {
        if let Ok(value) = node.get_deref(key, doc)
            && !value.is_null()
        {
            return Some(value);
        }
        node = node.get_deref(b"Parent", doc).ok()?.as_dict().ok()?;
    }
    None
}

/// Видима частина сторінки: `CropBox` у межах `MediaBox`.
fn page_box(doc: &Document, page: &Dictionary) -> Rect {
    let read = |key: &[u8]| {
        let mut holder = Dictionary::new();
        holder.set("Box", inherited(doc, page, key)?.clone());
        rect(doc, &holder, b"Box")
    };
    let media = read(b"MediaBox").unwrap_or([0.0, 0.0, 612.0, 792.0]);
    let Some(crop) = read(b"CropBox") else { return media };
    let r = [crop[0].max(media[0]), crop[1].max(media[1]), crop[2].min(media[2]), crop[3].min(media[3])];
    if r[2] > r[0] && r[3] > r[1] { r } else { media }
}

fn first_page(doc: &Document) -> Option<(ObjectId, &Dictionary)> {
    nth_page(doc, 0)
}

fn nth_page(doc: &Document, index: usize) -> Option<(ObjectId, &Dictionary)> {
    let id = doc.page_iter().nth(index)?;
    Some((id, doc.get_dictionary(id).ok()?))
}

fn annotations<'a>(doc: &'a Document, page: &'a Dictionary) -> Vec<(Option<ObjectId>, &'a Dictionary)> {
    let list = page.get_deref(b"Annots", doc).and_then(Object::as_array);
    let list = list.map(Vec::as_slice).unwrap_or_default();
    list.iter()
        .filter_map(|a| doc.dereference(a).ok())
        .filter_map(|(id, a)| Some((id, a.as_dict().ok()?)))
        .collect()
}

fn is_subtype(dict: &Dictionary, name: &[u8]) -> bool {
    dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|n| n == name)
}

/// Потік звичайного вигляду анотації `/AP/N`.
fn appearance(doc: &Document, annotation: &Dictionary) -> Option<ObjectId> {
    let normal = annotation.get_deref(b"AP", doc).ok()?.as_dict().ok()?.get(b"N").ok()?;
    let (id, object) = doc.dereference(normal).ok()?;
    if object.as_stream().is_ok() {
        return id;
    }
    // Кілька станів: беремо вибраний.
    let state = annotation.get(b"AS").ok()?.as_name().ok()?;
    let (id, object) = doc.dereference(object.as_dict().ok()?.get(state).ok()?).ok()?;
    object.as_stream().ok().and(id)
}

fn apply(m: Matrix, [x, y]: [f32; 2]) -> [f32; 2] {
    [m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]]
}

/// Матриця, що переводить вигляд (`BBox` після `Matrix`) у прямокутник, як цього вимагає стандарт.
fn fit(doc: &Document, form: &Dictionary, to: Rect) -> Option<Matrix> {
    let b = rect(doc, form, b"BBox")?;
    let m = numbers(doc, form, b"Matrix").unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let corners = [[b[0], b[1]], [b[2], b[1]], [b[0], b[3]], [b[2], b[3]]].map(|p| apply(m, p));
    let from = corners.iter().map(|p| [p[0], p[1], p[0], p[1]]).reduce(union)?;
    let [w, h] = [from[2] - from[0], from[3] - from[1]];
    if w < 0.01 || h < 0.01 {
        return None;
    }
    let [x, y] = [(to[2] - to[0]) / w, (to[3] - to[1]) / h];
    Some([x, 0.0, 0.0, y, to[0] - from[0] * x, to[1] - from[1] * y])
}

/// Записи, які належать сторінці шаблону або задаються заново.
const OWN_KEYS: [&[u8]; 12] = [
    b"P", b"Parent", b"Popup", b"AP", b"AS", b"Rect", b"NM", b"IRT", b"StructParent", b"OC", b"Open", b"QuadPoints",
];

impl Template {
    /// `pdf` - одна сторінка, записана PDFium. `drawn` дає межі намальованого, якщо штамп - звичайний вміст сторінки.
    pub fn read(pdf: &[u8], slot: Slot, drawn: impl FnOnce() -> Option<Rect>) -> Result<Self, String> {
        let mut doc = Document::load_mem(pdf).map_err(|e| trf!("Не вдалося прочитати шаблон: {e}", "Could not read the template: {e}"))?;
        let (page_id, page) = first_page(&doc).ok_or(no_stamp())?;
        let page_box = page_box(&doc, page);
        // Шаблон могли зробити не на А4.
        let grid = Grid::of([page_box[2] - page_box[0], page_box[3] - page_box[1]]);
        let to_a4 = |r: Rect| {
            let r = moved(r, [-page_box[0], -page_box[1]]);
            [r[0] / grid.scale[0], r[1] / grid.scale[1], r[2] / grid.scale[0], r[3] / grid.scale[1]]
        };

        let all = annotations(&doc, page);
        let mut stamps: Vec<(Option<ObjectId>, &Dictionary, Rect, ObjectId)> = all
            .iter()
            .filter(|(_, a)| is_subtype(a, b"Stamp"))
            .filter_map(|(id, a)| Some((*id, *a, to_a4(rect(&doc, a, b"Rect")?), appearance(&doc, a)?)))
            .collect();
        // Старі файли містили верхній і нижній штампи разом.
        stamps.sort_by(|a, b| a.2[1].total_cmp(&b.2[1]));
        let found = if slot.is_top() { stamps.last() } else { stamps.first() };
        if let Some((id, annotation, place, form)) = found.cloned() {
            let is_mine = |(own, a): &&(Option<ObjectId>, &Dictionary)| {
                let parent = a.get(b"Parent").and_then(Object::as_reference).ok();
                let linked = annotation.get(b"Popup").and_then(Object::as_reference).ok();
                is_subtype(a, b"Popup") && (parent.is_some() && parent == id || linked.is_some() && linked == *own)
            };
            let popup = all.iter().find(is_mine).and_then(|(_, a)| Some(((*a).clone(), to_a4(rect(&doc, a, b"Rect")?))));
            let look = &doc.get_object(form).and_then(Object::as_stream).map_err(|e| e.to_string())?.dict;
            let fit = fit(&doc, look, place).ok_or(no_stamp())?;
            let stamp = annotation.clone();
            return Ok(Self { doc, stamp, popup, form, rect: place, fit, bare: false });
        }

        // Штамп намальовано просто на сторінці: робимо з неї вигляд анотації.
        let bounds = drawn().ok_or(no_stamp())?;
        let mut look = dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => bounds.map(real).to_vec() };
        if let Some(resources) = inherited(&doc, page, b"Resources") {
            look.set("Resources", resources.clone());
        }
        if let Ok(group) = page.get(b"Group") {
            look.set("Group", group.clone());
        }
        let content = doc.get_page_content(page_id);
        let [w, h] = [page_box[2] - page_box[0], page_box[3] - page_box[1]];
        let bare = w <= BARE[0] && h <= BARE[1];
        let place = if bare {
            let [x, y] = slot.corner();
            moved(bounds, [x - page_box[0], y - page_box[3]])
        } else {
            to_a4(bounds)
        };
        let fit = fit(&doc, &look, place).ok_or(no_stamp())?;
        let form = add_stream(&mut doc, look, content);
        let stamp = dictionary! { "Type" => "Annot", "Subtype" => "Stamp", "Name" => "Draft" };
        Ok(Self { doc, stamp, popup: None, form, rect: place, fit, bare })
    }

    /// Місце штампа разом із рядком номера на базовій А4.
    pub fn bounds(&self, line: Option<&Line>) -> Rect {
        line.map_or(self.rect, |l| union(self.rect, l.bounds))
    }

    /// Додає анотацію до документа. `target` описує сторінку, `at` - лівий нижній кут на її сітці.
    fn add_to(&self, doc: &mut Document, page: &Target, line: Option<&Line>, font: &[u8], at: [f32; 2]) -> Result<Vec<Object>, String> {
        let bounds = self.bounds(line);
        let shift = [at[0] - bounds[0], at[1] - bounds[1]];
        let mut copier = Copier { from: &self.doc, done: HashMap::new() };
        let look = copier.reference(doc, self.form);
        let mut objects = dictionary! { "Stamp" => look };
        let [a, b, c, d, e, f] = self.fit;
        let mut content = format!("q\n{a:.6} {b:.6} {c:.6} {d:.6} {e:.4} {f:.4} cm\n/Stamp Do\nQ");
        if let Some(line) = line {
            objects.set("EntryText", line.add_to(doc, font)?);
            content += "\nq\n1 0 0 1 0 0 cm\n/EntryText Do\nQ";
        }
        // Повернута сторінка: штамп має стояти рівно, коли її показують.
        let turn: [i64; 6] = match page.turn {
            0 => [1, 0, 0, 1, 0, 0],
            1 => [0, 1, -1, 0, 0, 0],
            2 => [-1, 0, 0, -1, 0, 0],
            _ => [0, -1, 1, 0, 0, 0],
        };
        let normal = add_stream(
            doc,
            dictionary! {
                "Type" => "XObject", "Subtype" => "Form", "BBox" => bounds.map(real).to_vec(),
                "Matrix" => turn.map(Object::Integer).to_vec(),
                "Resources" => dictionary! { "XObject" => objects },
            },
            content.into_bytes(),
        );

        let mut copy = |doc: &mut Document, dict: &Dictionary, rect: Rect| {
            let mut new = Dictionary::new();
            for (key, value) in dict.iter().filter(|(k, _)| !OWN_KEYS.contains(&k.as_slice())) {
                new.set(key.clone(), copier.value(doc, value));
            }
            new.set("Rect", page.to_page(moved(rect, shift)).map(real).to_vec());
            if let Some(id) = page.id {
                new.set("P", id);
            }
            new
        };
        let mut stamp = copy(doc, &self.stamp, bounds);
        // Друкується завжди, не ховається й обертається разом зі сторінкою.
        const PRINT: i64 = 4;
        const LOCKED: i64 = 128 | 512;
        let flags = self.stamp.get(b"F").and_then(Object::as_i64).unwrap_or(0);
        stamp.set("F", flags & LOCKED | PRINT);
        stamp.set("AP", dictionary! { "N" => normal });
        let stamp_id = doc.new_object_id();
        let mut added = vec![Object::Reference(stamp_id)];
        if let Some((popup, rect)) = &self.popup {
            let mut popup = copy(doc, popup, *rect);
            popup.set("Parent", stamp_id);
            let id = doc.add_object(popup);
            stamp.set("Popup", id);
            added.push(id.into());
        }
        doc.objects.insert(stamp_id, stamp.into());
        Ok(added)
    }

    /// PDF із самим штампом, щоб показати його таким, яким він буде в документі.
    pub fn preview(&self, line: Option<&Line>, font: &[u8]) -> Result<Vec<u8>, String> {
        let r = self.bounds(line);
        let page = Target { id: None, page: r, turn: 0, grid: Grid { size: [r[2] - r[0], r[3] - r[1]], scale: [1.0; 2] } };
        let mut doc = Document::with_version("1.7");
        let annots = self.add_to(&mut doc, &page, line, font, [0.0; 2])?;
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "MediaBox" => r.map(real).to_vec(), "Annots" => annots,
        });
        doc.objects.insert(pages, dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }.into());
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }
}

/// Сторінка, на яку ставлять штампи.
struct Target {
    id: Option<ObjectId>,
    page: Rect,
    /// Чверті оберту за годинниковою стрілкою.
    turn: i64,
    grid: Grid,
}

impl Target {
    /// Прямокутник сітки видимої сторінки в координатах PDF.
    fn to_page(&self, r: Rect) -> Rect {
        let [sx, sy] = self.grid.scale;
        let [w, h] = [self.page[2] - self.page[0], self.page[3] - self.page[1]];
        let point = |x: f32, y: f32| {
            let (x, y) = (x * sx, y * sy);
            let (x, y) = match self.turn {
                0 => (x, y),
                1 => (w - y, x),
                2 => (w - x, h - y),
                _ => (y, h - x),
            };
            [x + self.page[0], y + self.page[1]]
        };
        let (a, b) = (point(r[0], r[1]), point(r[2], r[3]));
        [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]
    }
}

/// Переносить об'єкти між документами разом з усім, на що вони посилаються.
struct Copier<'a> {
    from: &'a Document,
    done: HashMap<ObjectId, ObjectId>,
}

impl Copier<'_> {
    fn reference(&mut self, to: &mut Document, id: ObjectId) -> Object {
        if let Some(new) = self.done.get(&id) {
            return (*new).into();
        }
        let Ok(object) = self.from.get_object(id) else { return Object::Null };
        // Сторінка шаблону штампу не потрібна.
        if object.as_dict().is_ok_and(|d| d.has_type(b"Page") || d.has_type(b"Pages") || d.has_type(b"Catalog")) {
            return Object::Null;
        }
        let new = to.new_object_id();
        self.done.insert(id, new);
        let copy = self.value(to, object);
        to.objects.insert(new, copy);
        new.into()
    }

    fn value(&mut self, to: &mut Document, value: &Object) -> Object {
        match value {
            Object::Reference(id) => self.reference(to, *id),
            Object::Array(items) => Object::Array(items.iter().map(|v| self.value(to, v)).collect()),
            Object::Dictionary(dict) => self.dictionary(to, dict).into(),
            Object::Stream(stream) => {
                let mut copy = stream.clone();
                copy.dict = self.dictionary(to, &stream.dict);
                copy.into()
            }
            other => other.clone(),
        }
    }

    fn dictionary(&mut self, to: &mut Document, dict: &Dictionary) -> Dictionary {
        let mut new = Dictionary::new();
        for (key, value) in dict.iter() {
            new.set(key.clone(), self.value(to, value));
        }
        new
    }
}

/// Штамп і рядок номера для вшивання.
pub struct Item<'a> {
    pub template: &'a Template,
    pub line: Option<Line>,
    pub at: [f32; 2],
}

/// Вміст зображень для вшивання не потрібен, а пам'яті займає найбільше.
fn without_images(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    if let Object::Stream(stream) = object
        && is_subtype(&stream.dict, b"Image")
    {
        stream.content = Vec::new();
    }
    Some((id, object.clone()))
}

/// Читає документ, щоб дописати щось у його кінець.
fn load(pdf: &[u8], password: Option<&str>) -> Result<Document, String> {
    let options = LoadOptions {
        password: password.map(str::to_owned),
        filter: Some(without_images),
        ..Default::default()
    };
    let doc = Document::load_mem_with_options(pdf, options).map_err(|e| trf!("Не вдалося додати штамп до документа: {e}", "Could not add the stamp to the document: {e}"))?;
    if doc.xref_start == 0 || doc.is_encrypted() {
        return Err(trf!("Не вдалося додати штамп до документа: пошкоджена структура файлу.", "Could not add the stamp to the document: the file structure is damaged."));
    }
    Ok(doc)
}

/// Штамп, який уже є на сторінці.
pub struct Standing {
    /// Номер серед штампів сторінки, від одиниці.
    pub number: u8,
    /// Місце на видимій сторінці, вісь Y згори вниз.
    pub rect: Rect,
    /// Самий штамп на прозорому аркуші його розміру.
    pub pdf: Vec<u8>,
}

/// Штампи, які можна перетягнути, і повний поворот сторінки. `pdf` - одна сторінка, `turn` - її додатковий поворот.
pub fn standing(pdf: &[u8], turn: u8) -> Option<(u8, Vec<Standing>)> {
    /// Приховано, лише для читання або закріплено.
    const FIXED: i64 = 1 | 2 | 32 | 64 | 128;
    /// Більша за таку частку сторінки анотація - це сам її вміст, наприклад вставлений скан.
    const LARGEST: f32 = 0.35;
    let doc = Document::load_mem(pdf).ok()?;
    let (id, page) = first_page(&doc)?;
    let area = page_box(&doc, page);
    let own = inherited(&doc, page, b"Rotate").and_then(|r| r.as_i64().ok()).unwrap_or(0) / 90;
    let turn = (own + i64::from(turn)).rem_euclid(4);
    let [w, h] = [area[2] - area[0], area[3] - area[1]];
    let mut found = Vec::new();
    let mut base: Option<Document> = None;
    for (number, (_, stamp)) in (1..=u8::MAX).zip(annotations(&doc, page).into_iter().filter(|(_, a)| is_subtype(a, b"Stamp"))) {
        let flags = stamp.get_deref(b"F", &doc).and_then(Object::as_i64).unwrap_or(0);
        let Some(place) = rect(&doc, stamp, b"Rect").filter(|_| flags & FIXED == 0 && appearance(&doc, stamp).is_some()) else { continue };
        let r = moved(place, [-area[0], -area[1]]);
        let size = [r[2] - r[0], r[3] - r[1]];
        if size[0] * size[1] > w * h * LARGEST || r[2] <= 0.0 || r[3] <= 0.0 || r[0] >= w || r[1] >= h {
            continue;
        }
        let view = match turn {
            0 => [r[0], h - r[3], r[2], h - r[1]],
            1 => [r[1], r[0], r[3], r[2]],
            2 => [w - r[2], r[1], w - r[0], r[3]],
            _ => [h - r[3], w - r[2], h - r[1], w - r[0]],
        };
        // Вміст самої сторінки для малюнка штампа зайвий, а це часто мегабайти скану.
        let mut alone = base
            .get_or_insert_with(|| {
                let mut base = doc.clone();
                if let Ok(page) = base.get_dictionary_mut(id) {
                    page.remove(b"Contents");
                    page.set("Resources", Dictionary::new());
                }
                base
            })
            .clone();
        let mut stamp = stamp.clone();
        for key in [b"Popup".as_slice(), b"P", b"Parent"] {
            stamp.remove(key);
        }
        let sheet = alone.get_dictionary_mut(id).ok()?;
        sheet.set("Annots", vec![stamp.into()]);
        sheet.set("MediaBox", place.map(real).to_vec());
        sheet.remove(b"CropBox");
        sheet.set("Rotate", turn * 90);
        alone.prune_objects();
        let mut pdf = Vec::new();
        alone.save_to(&mut pdf).ok()?;
        found.push(Standing { number, rect: view, pdf });
    }
    Some((turn as u8, found))
}

/// Пересуває штампи вказаних сторінок разом із їхніми спливними вікнами. Наявні байти файлу не змінюються.
pub fn shift(pdf: Vec<u8>, password: Option<&str>, pages: &[(usize, Shifts)], out: &mut impl std::io::Write) -> Result<(), String> {
    let lost = || tr!("Не вдалося пересунути штамп.", "Could not move the stamp.").to_owned();
    let old = load(&pdf, password)?;
    let mut changed: Vec<(ObjectId, Dictionary)> = Vec::new();
    for (index, shifts) in pages {
        let (id, page) = nth_page(&old, *index).ok_or_else(lost)?;
        let mut list = page.get_deref(b"Annots", &old).and_then(Object::as_array).cloned().map_err(|_| lost())?;
        let (mut number, mut inside) = (0u8, false);
        let mut left: Vec<_> = shifts.iter().filter(|s| s.stamp != 0).collect();
        for item in &mut list {
            let Ok((own, Object::Dictionary(stamp))) = old.dereference(item) else { continue };
            if !is_subtype(stamp, b"Stamp") {
                continue;
            }
            number = number.saturating_add(1);
            let Some(at) = left.iter().position(|s| s.stamp == number) else { continue };
            let by = left.remove(at).by.map(|v| f32::from(v) / 10.0);
            let place = |dict: &Dictionary| {
                let mut new = dict.clone();
                new.set("Rect", moved(rect(&old, dict, b"Rect")?, by).map(real).to_vec());
                Some(new)
            };
            let popup = stamp.get(b"Popup").and_then(Object::as_reference).ok();
            if let Some(new) = popup.and_then(|id| place(old.get_dictionary(id).ok()?)) {
                changed.extend(popup.map(|id| (id, new)));
            }
            let new = place(stamp).ok_or_else(lost)?;
            match own {
                Some(id) => changed.push((id, new)),
                None => (*item, inside) = (new.into(), true),
            }
        }
        if !left.is_empty() {
            return Err(lost());
        }
        if inside {
            let mut page = page.clone();
            page.set("Annots", list);
            changed.push((id, page));
        }
    }
    let mut file = IncrementalDocument::create_from(pdf, old);
    changed.into_iter().for_each(|(id, dict)| file.new_document.set_object(id, dict));
    file.save_to(out).map_err(|e| format!("{} {e}", lost()))
}

/// Дописує штампи на сторінку `index`. Наявні байти файлу не змінюються.
pub fn embed(
    pdf: Vec<u8>,
    password: Option<&str>,
    index: usize,
    items: &[Item],
    font: &[u8],
    out: &mut impl std::io::Write,
) -> Result<(), String> {
    let old = load(&pdf, password)?;
    let (id, page) = nth_page(&old, index).ok_or_else(|| trf!("Не вдалося додати штамп до документа: немає сторінок.", "Could not add the stamp to the document: there are no pages."))?;
    let turn = inherited(&old, page, b"Rotate").and_then(|r| r.as_i64().ok()).unwrap_or(0);
    let turn = (turn / 90).rem_euclid(4);
    let area = page_box(&old, page);
    let mut seen = [area[2] - area[0], area[3] - area[1]];
    if turn % 2 == 1 {
        seen.reverse();
    }
    let target = Target { id: Some(id), page: area, turn, grid: Grid::of(seen) };
    let mut page = page.clone();
    let mut annots =
        page.get_deref(b"Annots", &old).and_then(Object::as_array).cloned().unwrap_or_default();

    let mut file = IncrementalDocument::create_from(pdf, old);
    for item in items {
        annots.append(&mut item.template.add_to(&mut file.new_document, &target, item.line.as_ref(), font, item.at)?);
    }
    page.set("Annots", annots);
    file.new_document.set_object(id, page);
    file.save_to(out).map_err(|e| trf!("Не вдалося додати штамп до документа: {e}", "Could not add the stamp to the document: {e}"))
}

/// Чи має перша сторінка вхідний штамп із номером.
pub fn is_stamped(pdf: &[u8]) -> bool {
    let Ok(doc) = Document::load_mem(pdf) else { return false };
    let Some((_, page)) = first_page(&doc) else { return false };
    annotations(&doc, page).iter().any(|(_, a)| {
        let has_text = || {
            let form = doc.get_object(appearance(&doc, a)?).ok()?.as_stream().ok()?;
            let resources = form.dict.get_deref(b"Resources", &doc).ok()?.as_dict().ok()?;
            Some(resources.get_deref(b"XObject", &doc).ok()?.as_dict().ok()?.has(b"EntryText"))
        };
        has_text().unwrap_or(false)
    })
}
