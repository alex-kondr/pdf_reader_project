//! Рядок вхідного номера: Times New Roman 10 pt, у PDF потрапляють лише вжиті символи.

use super::Rect;
use crate::config;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, dictionary};
use std::{fs, path::PathBuf};
use subsetter::GlyphRemapper;
use ttf_parser::{Face, GlyphId};

const SIZE: f32 = 10.0;
const MM: f32 = 72.0 / 25.4;
/// Базова лінія рядка від верху А4 і його правий край. Скрипт задавав 273 і 198 мм, але додавав до них
/// поля сторінки й зсув усередині шаблону; тут - куди рядок потрапляв насправді.
const RIGHT: f32 = 207.0;
const TOP: f32 = 286.8;

/// Шрифт із папки Windows.
pub fn system(name: &str) -> PathBuf {
    let windows = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    windows.join("Fonts").join(name)
}

/// Власний шрифт із `fonts/` у директорії користувача або Times New Roman.
pub fn load() -> Result<Vec<u8>, String> {
    let own = fs::read_dir(config::user_dir().join("fonts")).into_iter().flatten().flatten().map(|e| e.path());
    let mut own: Vec<PathBuf> =
        own.filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ttf"))).collect();
    own.sort();
    own.push(system("times.ttf"));
    let good = |data: &Vec<u8>| Face::parse(data, 0).is_ok_and(|f| f.tables().glyf.is_some());
    own.iter()
        .find_map(|p| fs::read(p).ok().filter(good))
        .ok_or_else(|| tr!("Не знайдено шрифту Times New Roman (C:\\Windows\\Fonts\\times.ttf).", "The Times New Roman font was not found (C:\\Windows\\Fonts\\times.ttf).").into())
}

/// Розкладений рядок на базовій сторінці А4.
pub struct Line {
    glyphs: Vec<(char, GlyphId, f32)>,
    /// Початок рядка на базовій лінії.
    start: [f32; 2],
    pub bounds: Rect,
}

impl Line {
    /// `shift` - калібрування в міліметрах: праворуч і вниз.
    pub fn new(font: &[u8], text: &str, shift: [f32; 2]) -> Result<Self, String> {
        let face = Face::parse(font, 0).map_err(|e| trf!("Пошкоджений шрифт: {e}", "The font is damaged: {e}"))?;
        let scale = SIZE / f32::from(face.units_per_em());
        let glyphs = text
            .chars()
            .map(|c| {
                let id = face.glyph_index(c).ok_or_else(|| trf!("У шрифті штампа немає символу «{c}».", "The stamp font has no character “{c}”."))?;
                Ok((c, id, f32::from(face.glyph_hor_advance(id).unwrap_or(0)) * scale))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let width: f32 = glyphs.iter().map(|g| g.2).sum();
        let right = (RIGHT + shift[0]) * MM;
        let base = super::A4[1] - (TOP + shift[1]) * MM;
        let [up, down] = [face.ascender(), face.descender()].map(|v| f32::from(v) * scale);
        Ok(Self { glyphs, start: [right - width, base], bounds: [right - width, base + down, right, base + up] })
    }

    /// Додає в документ Form XObject із рядком, розміром на всю А4.
    pub fn add_to(&self, doc: &mut Document, font: &[u8]) -> Result<ObjectId, String> {
        let face = Face::parse(font, 0).map_err(|e| e.to_string())?;
        let mut map = GlyphRemapper::new();
        let codes: String = self.glyphs.iter().map(|g| format!("{:04X}", map.remap(g.1.0))).collect();
        let data = subsetter::subset(font, 0, &map).map_err(|e| trf!("Не вдалося вбудувати шрифт: {e:?}", "Could not embed the font: {e:?}"))?;

        let chars: Vec<(u16, char)> = self.glyphs.iter().filter_map(|g| Some((map.get(g.1.0)?, g.0))).collect();
        let font = embed(doc, &face, &map, data, chars);
        let content = format!("BT /F1 {SIZE} Tf 0 g {:.4} {:.4} Td <{codes}> Tj ET", self.start[0], self.start[1]);
        let form = dictionary! {
            "Type" => "XObject", "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), super::A4[0].into(), super::A4[1].into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        };
        Ok(add_stream(doc, form, content.into_bytes()))
    }
}

/// Вбудовує підмножину шрифту `data`. `chars` - які літери позначають номери гліфів.
pub fn embed(doc: &mut Document, face: &Face, map: &GlyphRemapper, data: Vec<u8>, chars: Vec<(u16, char)>) -> ObjectId {
    let em = 1000.0 / f32::from(face.units_per_em());
    let scaled = |v: i16| Object::Integer((f32::from(v) * em).round() as i64);
    let b = face.global_bounding_box();
    let name = face
        .names()
        .into_iter()
        .find_map(|n| (n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME).then(|| n.to_string()).flatten())
        .unwrap_or_else(|| "EntryFont".into());
    let clean: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    // Префікс підмножини залежить від літер: два штампи в одному файлі не сплутають шрифти.
    let mut sum = chars.iter().fold(0u32, |s, g| s.wrapping_mul(31).wrapping_add(g.1 as u32));
    let tag: String = (0..6)
        .map(|_| {
            let letter = b'A' + (sum % 26) as u8;
            sum /= 26;
            letter as char
        })
        .collect();
    let name = Object::Name(format!("{tag}+{clean}").into_bytes());

    let length = data.len() as i64;
    let file = add_stream(doc, dictionary! { "Length1" => length }, data);
    let descriptor = doc.add_object(dictionary! {
        "Type" => "FontDescriptor", "FontName" => name.clone(), "Flags" => 4,
        "FontBBox" => vec![scaled(b.x_min), scaled(b.y_min), scaled(b.x_max), scaled(b.y_max)],
        "ItalicAngle" => 0, "Ascent" => scaled(face.ascender()), "Descent" => scaled(face.descender()),
        "CapHeight" => scaled(face.capital_height().unwrap_or(face.ascender())), "StemV" => 80,
        "FontFile2" => file,
    });
    let widths: Vec<Object> = map
        .remapped_gids()
        .map(|g| Object::from(f32::from(face.glyph_hor_advance(GlyphId(g)).unwrap_or(0)) * em))
        .collect();
    let cid = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => name.clone(),
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor, "DW" => 1000, "W" => vec![0.into(), Object::Array(widths)],
        "CIDToGIDMap" => "Identity",
    });
    let to_unicode = add_stream(doc, Dictionary::new(), to_unicode(chars).into_bytes());
    doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => name, "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid.into()], "ToUnicode" => to_unicode,
    })
}

fn to_unicode(mut pairs: Vec<(u16, char)>) -> String {
    pairs.sort();
    pairs.dedup_by_key(|p| p.0);
    let mut text = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    for part in pairs.chunks(100) {
        text += &format!("{} beginbfchar\n", part.len());
        for (gid, c) in part {
            let units: String = c.encode_utf16(&mut [0; 2]).iter().map(|u| format!("{u:04X}")).collect();
            text += &format!("<{gid:04X}> <{units}>\n");
        }
        text += "endbfchar\n";
    }
    text + "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend"
}

pub fn add_stream(doc: &mut Document, dict: Dictionary, data: Vec<u8>) -> ObjectId {
    let mut stream = Stream::new(dict, data);
    let _ = stream.compress();
    doc.add_object(stream)
}
