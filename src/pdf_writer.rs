//! Невеликий векторний PDF: текст, лінії та прямокутники. Для протоколу КЕП, плашки й текстових файлів.

use crate::stamps::font::{self, add_stream};
use lopdf::{Dictionary, Document, Object, dictionary};
use std::{collections::BTreeMap, fmt::Write, fs};
use subsetter::GlyphRemapper;
use ttf_parser::{Face, GlyphId};

pub const A4: [f32; 2] = crate::stamps::A4;

pub type Color = [f32; 3];
pub const BLACK: Color = [0.0; 3];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Regular,
    Bold,
}

/// Дані шрифтів: звичайний і жирний Times New Roman.
pub struct Fonts([Vec<u8>; 2]);

impl Fonts {
    pub fn load() -> Result<Self, String> {
        let regular = font::load()?;
        let bold = fs::read(font::system("timesbd.ttf")).ok().filter(|d| Face::parse(d, 0).is_ok());
        Ok(Self([regular.clone(), bold.unwrap_or(regular)]))
    }

    /// Шрифт без зарубок; якщо його немає - звичайний.
    pub fn sans() -> Result<Self, String> {
        let file = |name| fs::read(font::system(name)).ok().filter(|d| Face::parse(d, 0).is_ok());
        file("arial.ttf").map_or_else(Self::load, |d| Ok(Self([d.clone(), d])))
    }
}

struct Typeface<'a> {
    data: &'a [u8],
    face: Face<'a>,
    map: GlyphRemapper,
    chars: BTreeMap<u16, char>,
}

impl Typeface<'_> {
    /// Літеру, якої немає у шрифті, показуємо знаком питання.
    fn glyph(&self, c: char) -> (GlyphId, char) {
        let known = |c: char| self.face.glyph_index(c).map(|g| (g, c));
        known(c).or_else(|| known('?')).unwrap_or((GlyphId(0), '?'))
    }
}

/// Сторінки однакового розміру. Координати - у пунктах від лівого верхнього кута, вісь Y донизу.
pub struct Canvas<'a> {
    fonts: [Typeface<'a>; 2],
    size: [f32; 2],
    pages: Vec<String>,
}

impl<'a> Canvas<'a> {
    pub fn new(fonts: &'a Fonts, size: [f32; 2]) -> Result<Self, String> {
        let open = |data: &'a Vec<u8>| {
            let face = Face::parse(data, 0).map_err(|e| trf!("Пошкоджений шрифт: {e}", "The font is damaged: {e}"))?;
            Ok::<_, String>(Typeface { data, face, map: GlyphRemapper::new(), chars: BTreeMap::new() })
        };
        Ok(Self { fonts: [open(&fonts.0[0])?, open(&fonts.0[1])?], size, pages: vec![String::new()] })
    }

    pub fn new_page(&mut self) {
        self.pages.push(String::new());
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Далі малюємо на вже наявній сторінці.
    fn page(&mut self) -> &mut String {
        self.pages.last_mut().expect("сторінка є завжди")
    }

    pub fn width(&self, text: &str, style: Style, size: f32) -> f32 {
        let font = &self.fonts[style as usize];
        let units: u32 = text.chars().map(|c| u32::from(font.face.glyph_hor_advance(font.glyph(c).0).unwrap_or(0))).sum();
        units as f32 * size / f32::from(font.face.units_per_em())
    }

    /// Рядок, що починається в `at` на базовій лінії.
    pub fn text(&mut self, at: [f32; 2], text: &str, style: Style, size: f32, color: Color) {
        let font = &mut self.fonts[style as usize];
        let mut codes = String::new();
        for c in text.chars() {
            let (glyph, shown) = font.glyph(c);
            let id = font.map.remap(glyph.0);
            font.chars.entry(id).or_insert(shown);
            let _ = write!(codes, "{id:04X}");
        }
        let [r, g, b] = color;
        let (name, x, y) = (style as usize, at[0], self.size[1] - at[1]);
        let _ = writeln!(self.page(), "BT /F{name} {size} Tf {r} {g} {b} rg {x:.3} {y:.3} Td <{codes}> Tj ET");
    }

    /// Прямокутник `[x0, y0, x1, y1]`.
    pub fn fill(&mut self, r: [f32; 4], color: Color) {
        let ([red, g, b], y) = (color, self.size[1] - r[3]);
        let (w, h) = (r[2] - r[0], r[3] - r[1]);
        let _ = writeln!(self.page(), "{red} {g} {b} rg {:.3} {y:.3} {w:.3} {h:.3} re f", r[0]);
    }

    pub fn frame(&mut self, r: [f32; 4], width: f32, color: Color) {
        let ([red, g, b], y) = (color, self.size[1] - r[3]);
        let (w, h) = (r[2] - r[0], r[3] - r[1]);
        let _ = writeln!(self.page(), "{width} w {red} {g} {b} RG {:.3} {y:.3} {w:.3} {h:.3} re S", r[0]);
    }

    /// Ділить текст на рядки не ширші за `width`. Задовгі слова розриває.
    pub fn wrap(&self, text: &str, style: Style, size: f32, width: f32) -> Vec<String> {
        let mut lines = Vec::new();
        for paragraph in text.lines() {
            let mut line = String::new();
            for word in paragraph.split_inclusive(' ') {
                if self.width(&format!("{line}{}", word.trim_end()), style, size) <= width {
                    line += word;
                    continue;
                }
                if !line.trim().is_empty() {
                    lines.push(std::mem::take(&mut line).trim_end().to_owned());
                }
                line.clear();
                if self.width(word.trim_end(), style, size) <= width {
                    line += word;
                    continue;
                }
                for c in word.chars() {
                    if !line.is_empty() && self.width(&line, style, size) + self.width(c.encode_utf8(&mut [0; 4]), style, size) > width {
                        lines.push(std::mem::take(&mut line));
                    }
                    line.push(c);
                }
            }
            lines.push(line.trim_end().to_owned());
        }
        lines
    }

    pub fn finish(self) -> Result<Vec<u8>, String> {
        let mut doc = Document::with_version("1.7");
        let mut fonts = Dictionary::new();
        for (i, font) in self.fonts.into_iter().enumerate().filter(|(_, f)| !f.chars.is_empty()) {
            let data = subsetter::subset(font.data, 0, &font.map).map_err(|e| trf!("Не вдалося вбудувати шрифт: {e:?}", "Could not embed the font: {e:?}"))?;
            let id = font::embed(&mut doc, &font.face, &font.map, data, font.chars.into_iter().collect());
            fonts.set(format!("F{i}"), id);
        }
        let resources = doc.add_object(dictionary! { "Font" => fonts });
        let tree = doc.new_object_id();
        let size: Vec<Object> = [0.0, 0.0, self.size[0], self.size[1]].map(|v: f32| Object::Real(v.into())).to_vec();
        let pages: Vec<Object> = self
            .pages
            .into_iter()
            .map(|content| {
                let content = add_stream(&mut doc, Dictionary::new(), content.into_bytes());
                let page = dictionary! {
                    "Type" => "Page", "Parent" => tree, "MediaBox" => size.clone(), "Resources" => resources, "Contents" => content,
                };
                doc.add_object(page).into()
            })
            .collect();
        let count = pages.len() as i64;
        doc.objects.insert(tree, dictionary! { "Type" => "Pages", "Kids" => pages, "Count" => count }.into());
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }
}

/// Текстовий файл на аркушах А4.
pub fn text_to_pdf(text: &str) -> Result<Vec<u8>, String> {
    const SIZE: f32 = 11.0;
    const STEP: f32 = 14.0;
    const MARGIN: f32 = 56.0;
    /// Більше ніхто не читатиме, а файл міг виявитися журналом на гігабайт.
    const MAX_PAGES: usize = 2000;
    let fonts = Fonts::load()?;
    let mut canvas = Canvas::new(&fonts, A4)?;
    let mut y = MARGIN + SIZE;
    let text = text.replace('\t', "    ");
    for line in canvas.wrap(&text, Style::Regular, SIZE, A4[0] - 2.0 * MARGIN) {
        if y > A4[1] - MARGIN {
            if canvas.page_count() == MAX_PAGES {
                return Err(tr!("текст завеликий.", "the text is too long.").into());
            }
            canvas.new_page();
            y = MARGIN + SIZE;
        }
        if !line.is_empty() {
            canvas.text([MARGIN, y], &line, Style::Regular, SIZE, BLACK);
        }
        y += STEP;
    }
    canvas.finish()
}

/// Текст у UTF-8, UTF-16 або Windows-1251. `None` - файл не текстовий.
pub fn decode_text(bytes: &[u8]) -> Option<String> {
    let wide = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| unit(*c)).collect();
        String::from_utf16(&units).ok()
    };
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => wide(rest, u16::from_le_bytes)?,
        [0xFE, 0xFF, rest @ ..] => wide(rest, u16::from_be_bytes)?,
        _ => match std::str::from_utf8(bytes) {
            Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
            Err(_) => from_cp1251(bytes)?,
        },
    };
    let control = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\u{c}');
    (!text.contains(control)).then(|| text.replace('\u{c}', "\n"))
}

fn from_cp1251(bytes: &[u8]) -> Option<String> {
    use windows::Win32::Globalization::{MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
    // Кожен байт CP1251 - рівно один символ UTF-16.
    let mut units = vec![0u16; bytes.len()];
    // SAFETY: буфери живуть протягом виклику, розміри передає обгортка.
    let len = unsafe { MultiByteToWideChar(1251, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut units)) };
    (len > 0).then(|| String::from_utf16_lossy(&units[..len as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_wrapped_and_paged() {
        let fonts = Fonts::load().unwrap();
        let canvas = Canvas::new(&fonts, A4).unwrap();
        let text = "Перший рядок абзацу, який точно не вміститься. ААААААААААААААААААААААААААААААААААА\n\nкінець";
        let lines = canvas.wrap(text, Style::Bold, 12.0, 120.0);
        assert!(lines.iter().all(|l| canvas.width(l, Style::Bold, 12.0) <= 120.0), "{lines:?}");
        let joined: String = lines.concat().split_whitespace().collect();
        assert_eq!(joined, text.split_whitespace().collect::<String>());
        assert_eq!(&lines[lines.len() - 2..], ["", "кінець"]);

        let pdf = text_to_pdf(&"рядок ґ → 𓀀\n".repeat(60)).unwrap();
        assert_eq!(Document::load_mem(&pdf).unwrap().get_pages().len(), 2);
        assert_eq!(Document::load_mem(&text_to_pdf("").unwrap()).unwrap().get_pages().len(), 1);
    }

    #[test]
    fn text_encodings() {
        assert_eq!(decode_text("\u{feff}Їжак".as_bytes()).unwrap(), "Їжак");
        assert_eq!(decode_text(&[0xDF, 0xE6, 0xE0, 0xEA]).unwrap(), "Яжак");
        assert_eq!(decode_text(&[0xFF, 0xFE, 0x07, 0x04, b'\n', 0]).unwrap(), "Ї\n");
        assert_eq!(decode_text(b"\x00\x01\x02"), None);
    }
}
