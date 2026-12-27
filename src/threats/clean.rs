//! Копія PDF без активного вмісту: сторінки, посилання й поля форм лишаються.

use super::Scanner;
use lopdf::{Dictionary, Document, Object};


/// Дії, які щось запускають, надсилають або відкривають інший файл.
const ACTIONS: [&[u8]; 9] =
    [b"JavaScript", b"Launch", b"SubmitForm", b"ImportData", b"GoToR", b"GoToE", b"Rendition", b"RichMediaExecute", b"Movie"];
/// Ключі, що ведуть до скриптів і вкладень. `OpenAction` заразом забирає лише початковий вигляд.
const KEYS: [&[u8]; 5] = [b"OpenAction", b"JavaScript", b"EmbeddedFiles", b"XFA", b"RichMediaContent"];
/// Такі короткі імена бувають і в шрифтів, а словник шрифтів складається із самих посилань.
const SHORT_KEYS: [&[u8]; 4] = [b"AA", b"JS", b"EF", b"AF"];
const ANNOTATIONS: [&[u8]; 6] = [b"FileAttachment", b"RichMedia", b"Movie", b"Sound", b"Screen", b"3D"];

pub fn clean(pdf: &[u8]) -> Result<Vec<u8>, String> {
    let mut doc = Document::load_mem(pdf).map_err(|e| trf!("Не вдалося створити безпечну копію: {e}.", "Could not create a safe copy: {e}."))?;
    if doc.is_encrypted() || doc.was_encrypted() {
        return Err(trf!("Не вдалося створити безпечну копію: документ зашифровано.", "Could not create a safe copy: the document is encrypted."));
    }
    doc.objects.values_mut().for_each(|o| strip(o, 0));
    strip_dictionary(&mut doc.trailer, 0);
    doc.prune_objects();
    let mut out = Vec::new();
    doc.save_to(&mut out).map_err(|e| trf!("Не вдалося створити безпечну копію: {e}.", "Could not create a safe copy: {e}."))?;
    let mut scanner = Scanner::default();
    scanner.feed(&out);
    if scanner.found.is_empty() { Ok(out) } else { Err(trf!("Не вдалося створити безпечну копію: активний вміст не вдалося прибрати повністю.", "Could not create a safe copy: the active content could not be removed completely.")) }
}

fn strip(object: &mut Object, depth: usize) {
    const DEPTH: usize = 64;
    if depth > DEPTH {
        *object = Object::Null;
        return;
    }
    match object {
        Object::Array(items) => items.iter_mut().for_each(|o| strip(o, depth + 1)),
        Object::Dictionary(d) => strip_dictionary(d, depth),
        Object::Stream(s) => {
            if is(&s.dict, b"Type", &[b"EmbeddedFile"]) {
                *object = Object::Null;
            } else {
                strip_dictionary(&mut s.dict, depth);
            }
        }
        _ => {}
    }
}

fn is(d: &Dictionary, key: &[u8], names: &[&[u8]]) -> bool {
    d.get(key).and_then(Object::as_name).is_ok_and(|n| names.contains(&n))
}

fn strip_dictionary(d: &mut Dictionary, depth: usize) {
    // Порожня дія нічого не робить; наступні з ланцюжка `Next` зникають разом із нею.
    if is(d, b"S", &ACTIONS) || is(d, b"Subtype", &ANNOTATIONS) {
        *d = Dictionary::new();
        return;
    }
    for key in KEYS {
        d.remove(key);
    }
    if d.iter().any(|(_, o)| !matches!(o, Object::Reference(_) | Object::Dictionary(_))) {
        for key in SHORT_KEYS {
            d.remove(key);
        }
    }
    d.iter_mut().for_each(|(_, o)| strip(o, depth + 1));
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Stream, dictionary};

    /// Нешкідливий документ з усім, чого не має бути: скрипт, запуск, вкладений `.vbs`, надсилання форми.
    pub fn suspicious() -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        let file = doc.add_object(Stream::new(dictionary! { "Type" => "EmbeddedFile" }, b"' harmless".to_vec()));
        let spec = doc.add_object(dictionary! {
            "Type" => "Filespec", "F" => Object::string_literal("invoice.vbs"), "UF" => Object::string_literal("invoice.vbs"),
            "EF" => dictionary! { "F" => file },
        });
        let script = doc.add_object(dictionary! { "S" => "JavaScript", "JS" => Object::string_literal("var a = 1;") });
        let link = |action: Dictionary| dictionary! {
            "Type" => "Annot", "Subtype" => "Link", "Rect" => vec![10.into(), 10.into(), 90.into(), 30.into()], "A" => action,
        };
        let annots: Vec<Object> = vec![
            link(dictionary! { "S" => "Launch", "F" => Object::string_literal("cmd.exe") }).into(),
            link(dictionary! { "S" => "SubmitForm", "F" => Object::string_literal("http://127.0.0.1/") }).into(),
            link(dictionary! { "S" => "URI", "URI" => Object::string_literal("https://example.com/") }).into(),
        ];
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()], "Annots" => annots,
        });
        doc.objects.insert(pages, dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }.into());
        let names = dictionary! {
            "JavaScript" => dictionary! { "Names" => vec![Object::string_literal("a"), script.into()] },
            "EmbeddedFiles" => dictionary! { "Names" => vec![Object::string_literal("invoice.vbs"), spec.into()] },
        };
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages, "OpenAction" => script, "Names" => names });
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn copy_keeps_pages_and_links_only() {
        let pdf = suspicious();
        let mut scanner = Scanner::default();
        scanner.feed(&pdf);
        let found = scanner.found;
        assert!(found.script && found.launch && found.send && found.attachment, "{found:?}");

        let copy = clean(&pdf).unwrap();
        for trace in [&b"invoice"[..], b"harmless", b"cmd.exe", b"var a"] {
            assert!(memchr::memmem::find(&copy, trace).is_none(), "{}", String::from_utf8_lossy(trace));
        }
        assert!(memchr::memmem::find(&copy, b"https://example.com/").is_some());
        assert_eq!(Document::load_mem(&copy).unwrap().get_pages().len(), 1);
        // Повторне очищення нічого не ламає.
        assert_eq!(Document::load_mem(&clean(&copy).unwrap()).unwrap().get_pages().len(), 1);
    }
}

#[cfg(test)]
pub use tests::suspicious;
