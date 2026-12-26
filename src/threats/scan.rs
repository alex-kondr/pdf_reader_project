//! Пошук активного вмісту в PDF потоком, без розбору структури: працює і для пошкоджених файлів.
//!
//! Це лише попередження: хитро зіпсований файл може його уникнути, але виконати щось однаково нічим.

use super::Findings;
use flate2::read::ZlibDecoder;
use memchr::memmem;
use std::io::Read;

/// Більших потоків об'єктів у справжніх документах не буває; захист від «бомб».
const MAX_OBJECTS: u64 = 32 << 20;
const END: &[u8] = b"endstream";
/// Скільки тексту перед потоком може займати його словник.
const DICTIONARY: usize = 64 << 10;

#[derive(Default)]
pub struct Scanner {
    pub found: Findings,
    rest: Vec<u8>,
    /// Усередині потоку; `Some` - потік об'єктів, його зміст збираємо.
    stream: Option<Option<Vec<u8>>>,
}

impl Scanner {
    pub fn feed(&mut self, data: &[u8]) {
        let mut buffer = std::mem::take(&mut self.rest);
        buffer.extend_from_slice(data);
        let mut at = 0;
        loop {
            let left = &buffer[at..];
            if let Some(content) = &mut self.stream {
                let end = memmem::find(left, END);
                let body = &left[..end.unwrap_or(left.len().saturating_sub(END.len() - 1))];
                if let Some(content) = content
                    && content.len() as u64 <= MAX_OBJECTS
                {
                    content.extend_from_slice(body);
                }
                at += body.len();
                if end.is_none() {
                    break;
                }
                at += END.len();
                if let Some(Some(objects)) = self.stream.take() {
                    self.unpack(&objects);
                }
            } else if let Some(start) = stream_start(left) {
                let text = &left[..start];
                self.names(text);
                let dictionary = memmem::rfind(text, b" obj").map_or(text, |i| &text[i..]);
                let objects = names(dictionary).any(|n| n == b"ObjStm");
                self.stream = Some(objects.then(Vec::new));
                at += start + b"stream".len();
            } else {
                self.names(left);
                // Словник міг розірватися між порціями; повторний перегляд нічого не псує.
                let object = memmem::rfind(left, b" obj").unwrap_or(0);
                at += object.max(left.len().saturating_sub(DICTIONARY));
                break;
            }
        }
        self.rest = buffer.split_off(at);
    }

    fn unpack(&mut self, content: &[u8]) {
        let start = content.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(0);
        let mut text = Vec::new();
        // Обірваний потік: переглядаємо те, що встигло розпакуватися.
        let _ = ZlibDecoder::new(&content[start..]).take(MAX_OBJECTS).read_to_end(&mut text);
        self.names(if text.is_empty() { content } else { &text });
    }

    fn names(&mut self, text: &[u8]) {
        for name in names(text) {
            match &name[..] {
                b"JS" | b"JavaScript" => self.found.script = true,
                b"Launch" => self.found.launch = true,
                b"SubmitForm" | b"ImportData" => self.found.send = true,
                b"EmbeddedFile" | b"FileAttachment" => self.found.attachment = true,
                _ => {}
            }
        }
    }
}

fn stream_start(text: &[u8]) -> Option<usize> {
    memmem::find_iter(text, b"stream").find(|&i| {
        let after = text.get(i + 6).is_some_and(|b| matches!(b, b'\r' | b'\n'));
        after && !text[..i].ends_with(b"end")
    })
}

/// Імена PDF (`/Name`) з розкритими `#xx`: так ховають ключові слова.
fn names(text: &[u8]) -> impl Iterator<Item = Vec<u8>> {
    memchr::memchr_iter(b'/', text).map(|slash| {
        let raw = &text[slash + 1..];
        let mut name = Vec::new();
        let mut i = 0;
        // Довші імена нас не цікавлять.
        while let Some(&b) = raw.get(i).filter(|_| name.len() < 24) {
            if b.is_ascii_whitespace() || b"\0()<>[]{}/%".contains(&b) {
                break;
            }
            let digit = |at: usize| raw.get(at).and_then(|b| (*b as char).to_digit(16));
            if let (b'#', Some(high), Some(low)) = (b, digit(i + 1), digit(i + 2)) {
                name.push((high * 16 + low) as u8);
                i += 3;
            } else {
                name.push(b);
                i += 1;
            }
        }
        name
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn scan(pdf: &[u8], step: usize) -> Findings {
        let mut scanner = Scanner::default();
        pdf.chunks(step).for_each(|c| scanner.feed(c));
        scanner.found
    }

    #[test]
    fn active_content_is_found_in_any_chunks() {
        let mut packed = ZlibEncoder::new(Vec::new(), Compression::default());
        packed.write_all(b"5 0 <</S/JavaScript/JS(app.alert(1))>>").unwrap();
        let packed = packed.finish().unwrap();
        let hidden = [b"%PDF-1.7\n4 0 obj<</Type/ObjStm/Filter/FlateDecode>>stream\r\n", &packed[..], b"\nendstream endobj"].concat();
        let launch = b"%PDF-1.4\n1 0 obj<</OpenAction<</S/L#61unch/F(cmd.exe)>>>>endobj".to_vec();
        // У стиснених зображеннях трапляються будь-які байти.
        let image = b"%PDF-1.4\n1 0 obj<</Subtype/Image>>stream\n../JS /Launch ..\nendstream endobj 2 0 obj<</Type/Page>>".to_vec();
        for step in [1, 7, 64, 100_000] {
            assert_eq!(scan(&hidden, step), Findings { script: true, ..Default::default() }, "{step}");
            assert_eq!(scan(&launch, step), Findings { launch: true, ..Default::default() }, "{step}");
            assert!(scan(&image, step).is_empty(), "{step}");
        }
    }

    #[test]
    fn ordinary_document_is_quiet() {
        let pdf = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/text_and_scan.pdf")).unwrap();
        assert!(scan(&pdf, 4096).is_empty());
    }
}
