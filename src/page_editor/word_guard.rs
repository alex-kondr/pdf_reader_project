//! Документ Word перед конвертацією: без адрес, за якими Word сам щось завантажив би.
//!
//! Макроси вимкнено, але зовнішній шаблон, картинку чи об'єкт Word запитує ще під час відкриття.
//! Так працюють завантажувачі вірусів, а адреса `\\сервер\...` ще й видає йому хеш пароля Windows.

use crate::pdf_engine::sniffer::FileKind;
use memchr::memmem;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

fn blocked() -> &'static str {
    tr!("файл Word звертається до зовнішньої адреси або сам запускає вміст, тому його не відкрито. \
    Так поводяться віруси. Якщо довіряєте відправнику, попросіть надіслати документ у PDF.", "the Word file contacts an external address or runs content by itself, so it was not opened. Viruses behave this way. If you trust the sender, ask for the document as a PDF.")
}
fn broken_file() -> &'static str {
    tr!("пошкоджений файл Word.", "the Word file is damaged.")
}
/// Адреса, за якою нічого немає.
const NOWHERE: &str = "file:///C:/blocked";

/// `Ok(true)` - замість `path` треба відкривати `copy`; `Ok(false)` - файл безпечний як є.
pub fn prepare(path: &Path, kind: FileKind, copy: &Path) -> Result<bool, String> {
    let result = if kind == FileKind::Docx {
        without_external(path, copy)
    } else {
        let bytes = fs::read(path).map_err(|e| trf!("не вдалося прочитати файл ({e}).", "could not read the file ({e})."))?;
        let risky = if bytes.starts_with(b"{\\rtf") { risky_rtf(&bytes) } else { risky_doc(&bytes) };
        if risky { Err(blocked().into()) } else { Ok(false) }
    };
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(copy);
    }
    result
}

fn without_external(path: &Path, copy: &Path) -> Result<bool, String> {
    const MAX_PART: u64 = 64 << 20;
    let broken = |_| broken_file().to_owned();
    let failed = |e: std::io::Error| trf!("не вдалося створити тимчасовий файл ({e}).", "could not create a temporary file ({e}).");
    let mut archive = ZipArchive::new(File::open(path).map_err(|e| e.to_string())?).map_err(broken)?;
    let mut out = ZipWriter::new(File::create_new(copy).map_err(failed)?);
    let mut changed = false;
    for i in 0..archive.len() {
        let mut part = archive.by_index(i).map_err(broken)?;
        let own_name = part.name().map_err(broken)?.into_owned();
        let name = own_name.to_ascii_lowercase();
        let (links, text) = (name.ends_with(".rels"), name.starts_with("word/") && name.ends_with(".xml"));
        if !links && !text {
            out.raw_copy_file(part).map_err(broken)?;
            continue;
        }
        let mut xml = Vec::new();
        part.by_ref().take(MAX_PART + 1).read_to_end(&mut xml).map_err(|_| broken_file())?;
        if xml.len() as u64 > MAX_PART {
            return Err(broken_file().into());
        }
        if text {
            if risky_fields(&xml) {
                return Err(blocked().into());
            }
            drop(part);
            out.raw_copy_file(archive.by_index_raw(i).map_err(broken)?).map_err(broken)?;
            continue;
        }
        let fixed = fix_links(&xml)?;
        changed |= fixed.is_some();
        drop(part);
        out.start_file(own_name, SimpleFileOptions::default()).map_err(broken)?;
        out.write_all(fixed.as_deref().unwrap_or(&xml)).map_err(failed)?;
    }
    out.finish().map_err(broken)?;
    Ok(changed)
}

/// Замінює зовнішні адреси у файлі зв'язків. Звичайні гіперпосилання лишаються: Word сам їх не відкриває.
fn fix_links(xml: &[u8]) -> Result<Option<Vec<u8>>, String> {
    // Незвичне кодування чи власні сутності могли б сховати адресу від нас, але не від Word.
    let text = std::str::from_utf8(xml).map_err(|_| blocked())?;
    if text.contains('\0') || text.contains("<!DOCTYPE") || text.contains("<!ENTITY") {
        return Err(blocked().into());
    }
    let mut out = String::with_capacity(text.len());
    let (mut rest, mut changed) = (text, false);
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag = &rest[start..start + tag_len(&rest[start..])];
        rest = &rest[start + tag.len()..];
        let value = |name| attribute(tag, name).map(|r| &tag[r]);
        let kind = value("Type").unwrap_or_default().to_ascii_lowercase();
        // Вкладений документ іншого формату Word розбирає як окремий файл, з власними посиланнями.
        if kind.ends_with("/afchunk") {
            return Err(blocked().into());
        }
        let outside = value("TargetMode").is_some_and(|m| !m.eq_ignore_ascii_case("internal"));
        match attribute(tag, "Target") {
            Some(target) if outside && !kind.ends_with("/hyperlink") => {
                out.push_str(&tag[..target.start]);
                out.push_str(NOWHERE);
                out.push_str(&tag[target.end..]);
                changed = true;
            }
            _ => out.push_str(tag),
        }
    }
    out.push_str(rest);
    Ok(changed.then(|| out.into_bytes()))
}

/// Довжина тегу; `>` у лапках його не закриває.
fn tag_len(text: &str) -> usize {
    let mut quote = None;
    for (i, b) in text.bytes().enumerate() {
        match (quote, b) {
            (None, b'>') => return i + 1,
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            _ => {}
        }
    }
    text.len()
}

/// Межі значення атрибута.
fn attribute(tag: &str, name: &str) -> Option<std::ops::Range<usize>> {
    let mut at = tag.find(|c: char| c.is_ascii_whitespace())?;
    loop {
        let equals = at + tag[at..].find('=')?;
        let key = tag[at..equals].trim();
        let open = equals + 1 + tag[equals + 1..].find(['"', '\''])?;
        let quote = tag.as_bytes()[open] as char;
        let end = open + 1 + tag[open + 1..].find(quote)?;
        if key == name {
            return Some(open + 1..end);
        }
        at = end + 1;
    }
}

/// Поля, які самі завантажують файл або запускають програму.
const FIELDS: [&str; 5] = ["includepicture", "includetext", "ddeauto", "dde ", "import "];

/// Поле могли розрізати на шматки, тому дивимося на весь текст полів частини разом.
fn risky_fields(xml: &[u8]) -> bool {
    let text = String::from_utf8_lossy(xml);
    let (mut code, mut rest) = (String::new(), &text[..]);
    while let Some(start) = rest.find('<') {
        let tag = &rest[start..start + tag_len(&rest[start..])];
        rest = &rest[start + tag.len()..];
        let name = tag[1..].split([' ', '>', '/', '\t', '\r', '\n']).next().unwrap_or_default();
        if name.ends_with("fldSimple") {
            code.push_str(tag);
        } else if name.ends_with("instrText") {
            code.push_str(&rest[..rest.find('<').unwrap_or(rest.len())]);
        } else if name.ends_with("fldChar") {
            code.push('\n');
        }
    }
    let code = code.to_lowercase();
    // Поле з картинкою за адресою в інтернеті або мережі; з диска самого комп'ютера - нешкідливе.
    code.lines().any(|line| FIELDS.iter().any(|f| line.contains(f)) && (line.contains("dde") || is_remote(line)))
}

fn is_remote(text: &str) -> bool {
    text.contains("//") || text.contains("\\\\") || text.contains("&#")
}

fn risky_rtf(bytes: &[u8]) -> bool {
    let text = bytes.to_ascii_lowercase();
    let has = |word: &str| memmem::find(&text, word.as_bytes()).is_some();
    let template = memmem::find_iter(&text, b"\\template").any(|i| {
        let name = &text[i + 9..text.len().min(i + 2048)];
        let name = &name[..name.iter().position(|b| *b == b'}').unwrap_or(name.len())];
        // `\'xx` і `\u` у шляху шаблона - це або кирилиця, або спроба сховати адресу; шаблон однаково не потрібен.
        [&b"//"[..], b"\\\\\\\\", b"\\'", b"\\u"].iter().any(|s| memmem::find(name, s).is_some())
    });
    template || FIELDS[..3].iter().any(|f| has(f)) || has("\\objupdate") || has("\\objautlink")
}

fn risky_doc(bytes: &[u8]) -> bool {
    let wide = |text: &str| text.bytes().flat_map(|b| [b, 0]).collect::<Vec<u8>>();
    let field = FIELDS[..3].iter().any(|f| {
        let upper = f.to_ascii_uppercase();
        memmem::find(bytes, upper.as_bytes()).is_some() || memmem::find(bytes, &wide(&upper)).is_some()
    });
    // Назва шаблона - рядок UTF-16 з довжиною попереду; у тексті документа такого збігу не буває.
    let template = ["http://", "https://", "ftp://", "file://", "\\\\"].iter().any(|start| {
        memmem::find_iter(bytes, &wide(start)).any(|at| {
            let Some(length) = at.checked_sub(2).map(|i| usize::from(u16::from_le_bytes([bytes[i], bytes[i + 1]]))) else { return false };
            let text = bytes.get(at..at + length * 2).unwrap_or_default();
            (start.len() + 1..2084).contains(&length)
                && !text.is_empty()
                && text.chunks(2).all(|c| u16::from_le_bytes([c[0], c[1]]) > 0x20)
        })
    });
    field || template
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

    #[test]
    fn external_links_lead_nowhere() {
        let xml = format!(
            "<?xml version=\"1.0\"?><Relationships><Relationship Id='a' TargetMode='External' Target='http://x/a>b.dotm' Type='{TYPE}/attachedTemplate'/>\
             <Relationship Id=\"b\" Type=\"{TYPE}/hyperlink\" Target=\"https://site/\" TargetMode=\"External\"/>\
             <Relationship Id=\"c\" Type=\"{TYPE}/styles\" Target=\"styles.xml\"/></Relationships>"
        );
        let fixed = String::from_utf8(fix_links(xml.as_bytes()).unwrap().unwrap()).unwrap();
        assert_eq!(fixed, xml.replace("http://x/a>b.dotm", NOWHERE));
        assert!(fix_links(fixed.replace("TargetMode='External'", "").as_bytes()).unwrap().is_none());
        assert!(fix_links(b"\xff\xfe<\0R\0").is_err());
        assert!(fix_links(format!("<Relationship Type='{TYPE}/aFChunk' Target='a.html'/>").as_bytes()).is_err());
    }

    #[test]
    fn risky_content_is_refused() {
        let field = |parts: &[&str]| parts.iter().map(|p| format!("<w:instrText xml:space=\"preserve\">{p}</w:instrText>")).collect::<String>();
        assert!(risky_fields(field(&[" INCLUDE", "PICTURE ", "\"http://x/a.png\""]).as_bytes()));
        assert!(risky_fields(field(&["DDEAUTO c:\\\\windows\\\\system32\\\\cmd.exe"]).as_bytes()));
        assert!(!risky_fields(field(&[" PAGE "]).as_bytes()) && !risky_fields(b"<w:t>INCLUDEPICTURE http://x</w:t>"));
        assert!(!risky_fields(field(&[" HYPERLINK \"https://site/\""]).as_bytes()));

        assert!(risky_rtf(br"{\rtf1{\*\template http://x/a.dotm}Hi}"));
        assert!(risky_rtf(br"{\rtf1{\*\template \'68ttp:x}Hi}") && risky_rtf(br"{\rtf1{\object\objupdate}}"));
        assert!(!risky_rtf(br"{\rtf1{\*\template C:\\Templates\\Normal.dotm}{\field{\*\fldinst HYPERLINK http://x}}Hi}"));

        let wide = |t: &str| t.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let string = |t: &str| [&(t.len() as u16).to_le_bytes()[..], &wide(t)].concat();
        assert!(risky_doc(&[&[0xD0, 0xCF][..], &string("http://x/evil.dotm"), &string("Title")].concat()));
        assert!(risky_doc(&string(r"\\server\share\a.dot")));
        assert!(!risky_doc(&[string("Normal.dotm"), wide("див. http://site.ua/ та інше")].concat()));
    }
}
