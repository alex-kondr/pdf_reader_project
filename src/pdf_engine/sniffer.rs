//! Визначення реального типу файлу за вмістом, без довіри до розширення.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileKind {
    Pdf,
    /// CMS/PKCS#7 (`.p7s`), DER або Base64.
    Cms,
    /// ASiC-E / ASiC-S.
    Asic,
    Docx,
    /// `.doc` (OLE2) або `.rtf`.
    LegacyWord,
    Image,
    Unknown,
}

const HEAD: usize = 4096;
/// Каталог ZIP лежить у кінці файлу.
const TAIL: u64 = 128 * 1024;
/// OID signedData 1.2.840.113549.1.7.2
const SIGNED_DATA_OID: &[u8] = &[0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];

pub fn sniff(file: &mut File) -> io::Result<FileKind> {
    let mut head = Vec::with_capacity(HEAD);
    file.seek(SeekFrom::Start(0))?;
    file.take(HEAD as u64).read_to_end(&mut head)?;

    let mut tail = Vec::new();
    if head.starts_with(b"PK\x03\x04") {
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
        file.take(TAIL).read_to_end(&mut tail)?;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(classify(&head, &tail))
}

/// Те саме для файлу, вже прочитаного в пам'ять.
pub fn sniff_bytes(bytes: &[u8]) -> FileKind {
    classify(&bytes[..bytes.len().min(HEAD)], &bytes[bytes.len().saturating_sub(TAIL as usize)..])
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Сигнатури з нульового зсуву перевіряються РАНІШЕ за `%PDF-`: підписаний контейнер
/// зазвичай містить `%PDF-` вкладеного оригіналу в перших 1024 байтах.
fn classify(head: &[u8], tail: &[u8]) -> FileKind {
    if is_cms(head) {
        return FileKind::Cms;
    }
    if head.starts_with(b"PK\x03\x04") {
        let has = |n: &[u8]| contains(head, n) || contains(tail, n);
        return if has(b"application/vnd.etsi.asic")
            || (has(b"META-INF/") && (has(b"signatures") || has(b".p7s")))
        {
            FileKind::Asic
        } else if has(b"word/document.xml") {
            FileKind::Docx
        } else {
            FileKind::Unknown
        };
    }
    if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) || head.starts_with(b"{\\rtf") {
        return FileKind::LegacyWord;
    }
    let image = head.starts_with(&[0xFF, 0xD8, 0xFF])
        || head.starts_with(b"\x89PNG")
        || head.starts_with(b"II*\0")
        || head.starts_with(b"MM\0*")
        || head.starts_with(b"BM")
        || (head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP"));
    if image {
        return FileKind::Image;
    }
    if contains(&head[..head.len().min(1024)], b"%PDF-") {
        return FileKind::Pdf;
    }
    FileKind::Unknown
}

fn is_cms(head: &[u8]) -> bool {
    // Довжина DER: 80 - невизначена, 81..84 - 1..4 байти (файли понад 64 КБ мають 83/84).
    if let [0x30, len @ 0x80..=0x84, rest @ ..] = head {
        let skip = usize::from(len - 0x80);
        return rest.get(skip..).is_some_and(|r| r.starts_with(SIGNED_DATA_OID));
    }
    let text = head.trim_ascii_start();
    if text.starts_with(b"-----BEGIN PKCS7") || text.starts_with(b"-----BEGIN CMS") {
        return true;
    }
    // Base64 від `30 8x` - це "MI"; далі лише символи алфавіту.
    text.starts_with(b"MI")
        && text.len() > 64
        && text.iter().all(|b| b.is_ascii_alphanumeric() || b"+/=\r\n".contains(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_offset_pdf() {
        assert_eq!(classify(b"%PDF-1.7\n", b""), FileKind::Pdf);
        assert_eq!(classify(&[&[b'\n'; 500][..], b"%PDF-1.4"].concat(), b""), FileKind::Pdf);
        assert_eq!(classify(&[&[b' '; 2000][..], b"%PDF-1.4"].concat(), b""), FileKind::Unknown);
    }

    #[test]
    fn signed_container_with_embedded_pdf_is_cms() {
        for len in [&[0x80][..], &[0x82, 1, 2], &[0x83, 1, 2, 3], &[0x84, 0, 1, 2, 3]] {
            let head = [&[0x30][..], len, SIGNED_DATA_OID, b"....%PDF-1.7"].concat();
            assert_eq!(classify(&head, b""), FileKind::Cms, "{len:x?}");
        }
        assert_eq!(classify("MIIG".repeat(40).as_bytes(), b""), FileKind::Cms);
    }

    #[test]
    fn zip_containers() {
        assert_eq!(classify(b"PK\x03\x04..mimetypeapplication/vnd.etsi.asic-e+zip%PDF-", b""), FileKind::Asic);
        assert_eq!(classify(b"PK\x03\x04", b"META-INF/signatures001.p7s"), FileKind::Asic);
        assert_eq!(classify(b"PK\x03\x04", b"word/document.xml"), FileKind::Docx);
        assert_eq!(classify(b"PK\x03\x04", b"readme.txt"), FileKind::Unknown);
    }

    #[test]
    fn other_types() {
        assert_eq!(classify(b"{\\rtf1", b""), FileKind::LegacyWord);
        assert_eq!(classify(b"\x89PNG\r\n", b""), FileKind::Image);
        assert_eq!(classify(b"RIFF\0\0\0\0WEBPVP8 ", b""), FileKind::Image);
        assert_eq!(classify(b"RIFF\0\0\0\0WAVE", b""), FileKind::Unknown);
        assert_eq!(classify(b"", b""), FileKind::Unknown);
    }
}
