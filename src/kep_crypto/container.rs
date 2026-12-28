//! Як саме влаштовано підпис: тип контейнера, формат і алгоритм для протоколу. Лише читання, без криптографії.

use crate::pdf_engine::sniffer::{self, FileKind};
use kep_helper::from_base64;
use std::io::{Cursor, Read};
use zip::ZipArchive;

/// Більшого файлу підпису в контейнері не буває.
const LIMIT: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Level {
    #[default]
    Basic,
    Stamped,
    /// Є посилання на дані для перевірки.
    References,
    /// Дані для перевірки лежать у самому підписі.
    Complete,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub level: Level,
    pub algorithm: &'static str,
    xml: bool,
}

impl Shape {
    pub fn format(&self) -> String {
        let family = if self.xml { "XAdES" } else { "CAdES" };
        match self.level {
            Level::Basic => format!("Базовий ({family}-BES)"),
            Level::Stamped => format!("З позначкою часу ({family}-T)"),
            Level::References => format!("З посиланнями на дані для перевірки ({family}-C)"),
            Level::Complete => format!("З повними даними для перевірки ({family}-X Long)"),
        }
    }
}

/// Тип контейнера й устрій кожного підпису. Порожній список - розібрати не вдалося.
pub fn describe(sign: &[u8]) -> (&'static str, Vec<Shape>) {
    if sniffer::sniff_bytes(sign) == FileKind::Asic {
        return archive(sign).unwrap_or(("Архів файлів з підписом та даними (ASiC)", Vec::new()));
    }
    let decoded = from_base64(sign);
    let (inside, shapes) = cms(decoded.as_deref().unwrap_or(sign)).unwrap_or_default();
    let kind = match (inside, shapes.is_empty()) {
        (_, true) => "",
        (true, _) => "Підпис та дані в одному файлі (CAdES enveloped)",
        (false, _) => "Підпис та дані в окремих файлах (CAdES detached)",
    };
    (kind, shapes)
}

fn archive(sign: &[u8]) -> Option<(&'static str, Vec<Shape>)> {
    let mut zip = ZipArchive::new(Cursor::new(sign)).ok()?;
    let mut shapes = Vec::new();
    let mut simple = false;
    for i in 0..zip.len() {
        let Ok(file) = zip.by_index(i) else { continue };
        let name = file.name().map(|n| n.to_lowercase()).unwrap_or_default();
        let signature = name.starts_with("meta-inf/") && name.contains("signature");
        if name != "mimetype" && !signature {
            continue;
        }
        let mut bytes = Vec::new();
        file.take(LIMIT).read_to_end(&mut bytes).ok()?;
        if name == "mimetype" {
            simple = bytes.trim_ascii().ends_with(b"asic-s+zip");
        } else if name.ends_with(".p7s") {
            shapes.extend(cms(&bytes)?.1);
        } else if name.ends_with(".xml") {
            shapes.extend(xml(&String::from_utf8_lossy(&bytes)));
        }
    }
    let kind = if simple { "Архів файлу з підписом та даними (ASiC-S)" } else { "Архів файлів з підписом та даними (ASiC-E)" };
    Some((kind, shapes))
}

fn xml(text: &str) -> Vec<Shape> {
    // Кожен підпис має рівно один `SignatureMethod`; усе до наступного належить йому.
    let shape = |part: &str| {
        let method = part.split('>').next().unwrap_or_default().to_lowercase();
        let algorithm = if method.contains("4145") || method.contains("dstu") {
            DSTU
        } else if method.contains("ecdsa") {
            "ECDSA"
        } else if method.contains("rsa") {
            "RSA"
        } else {
            ""
        };
        let level = if part.contains("CertificateValues") {
            Level::Complete
        } else if part.contains("CompleteCertificateRefs") {
            Level::References
        } else if part.contains("SignatureTimeStamp") {
            Level::Stamped
        } else {
            Level::Basic
        };
        Shape { level, algorithm, xml: true }
    };
    text.split("SignatureMethod ").skip(1).map(shape).collect()
}

const DSTU: &str = "ДСТУ 4145";
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const OID: u8 = 0x06;

/// Один елемент DER: тег, вміст і те, що йде далі.
fn item(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = data.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = match first {
        0..=0x7F => (usize::from(first), rest),
        0x81..=0x84 => {
            let (len, rest) = rest.split_at_checked(usize::from(first & 0x7F))?;
            (len.iter().fold(0, |sum, b| sum << 8 | usize::from(*b)), rest)
        }
        _ => return None,
    };
    let (body, rest) = rest.split_at_checked(len)?;
    Some((tag, body, rest))
}

fn items(mut data: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let (tag, body, rest) = item(data)?;
        out.push((tag, body));
        data = rest;
    }
    Some(out)
}

/// Чи є дані в самому файлі та устрій кожного підпису (`SignerInfo`).
fn cms(data: &[u8]) -> Option<(bool, Vec<Shape>)> {
    let (_, content, _) = item(data).filter(|i| i.0 == SEQUENCE)?;
    let (_, signed) = *items(content)?.get(1)?;
    let signed = items(item(signed)?.1)?;
    // Перша послідовність - вміст: його тип і, якщо є, самі дані.
    let inside = items(signed.iter().find(|i| i.0 == SEQUENCE)?.1)?.len() > 1;
    // Перша множина - алгоритми, остання - підписи.
    let signers = signed.iter().skip(2).rfind(|i| i.0 == SET)?.1;
    let shapes: Option<Vec<Shape>> = items(signers)?.into_iter().map(|(_, signer)| shape(signer)).collect();
    Some((inside, shapes?))
}

fn shape(signer: &[u8]) -> Option<Shape> {
    let parts = items(signer)?;
    // Підпис стоїть одразу за своїм алгоритмом.
    let value = parts.iter().rposition(|p| p.0 == 0x04)?;
    let (_, id, _) = item(parts.get(value.checked_sub(1)?)?.1).filter(|i| i.0 == OID)?;
    let algorithm = match id {
        [0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x03, ..] => DSTU,
        [0x2A, 0x86, 0x48, 0xCE, 0x3D, ..] => "ECDSA",
        [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, ..] => "RSA",
        _ => "",
    };
    let mut level = Level::Basic;
    for (_, attribute) in parts.iter().skip(value).filter(|p| p.0 == 0xA1).filter_map(|p| items(p.1)).flatten() {
        // id-aa: 1.2.840.113549.1.9.16.2.*
        let Some((OID, [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x10, 0x02, kind], _)) = item(attribute) else { continue };
        let found = match kind {
            14 => Level::Stamped,
            21 | 22 => Level::References,
            23 | 24 => Level::Complete,
            _ => continue,
        };
        if found as u8 > level as u8 {
            level = found;
        }
    }
    Some(Shape { level, algorithm, xml: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        let mut out = vec![tag, 0x82];
        out.extend((body.len() as u16).to_be_bytes());
        out.extend(body);
        out
    }

    fn signer(algorithm: &[u8], unsigned: &[u8]) -> Vec<u8> {
        let attributes: Vec<Vec<u8>> = unsigned
            .iter()
            .map(|kind| der(SEQUENCE, &[&der(OID, &[&[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x10, 0x02, *kind]]), &der(SET, &[])]))
            .collect();
        let attributes = der(0xA1, &attributes.iter().map(|a| &a[..]).collect::<Vec<_>>());
        let algorithm = der(SEQUENCE, &[&der(OID, &[algorithm])]);
        der(SEQUENCE, &[&[2, 1, 1], &der(SEQUENCE, &[]), &der(SEQUENCE, &[]), &der(0xA0, &[]), &algorithm, &der(4, &[b"sign"]), &attributes])
    }

    #[test]
    fn every_signature_has_its_own_shape() {
        let dstu = [0x2A, 0x86, 0x24, 0x02, 0x01, 0x01, 0x01, 0x01, 0x03, 0x01, 0x01];
        let rsa = [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B];
        let signers = der(SET, &[&signer(&dstu, &[]), &signer(&rsa, &[14]), &signer(&dstu, &[14, 21, 23])]);
        let content = der(SEQUENCE, &[&der(OID, &[&[42]])]);
        let signed = der(SEQUENCE, &[&[2, 1, 1], &der(SET, &[]), &content, &der(0xA0, &[b"cert"]), &signers]);
        let file = der(SEQUENCE, &[&der(OID, &[&[42]]), &der(0xA0, &[&signed])]);
        let (inside, shapes) = cms(&file).unwrap();
        assert!(!inside);
        let shown: Vec<_> = shapes.iter().map(|s| (s.algorithm, s.format())).collect();
        assert_eq!(shown, [
            ("ДСТУ 4145", "Базовий (CAdES-BES)".to_owned()),
            ("RSA", "З позначкою часу (CAdES-T)".to_owned()),
            ("ДСТУ 4145", "З повними даними для перевірки (CAdES-X Long)".to_owned()),
        ]);
        // Обрізаний файл не ламає програму.
        assert!((0..file.len()).all(|n| cms(&file[..n]).is_none()));
    }

    #[test]
    fn real_files_are_recognized() {
        let read = |name: &str| std::fs::read(format!("{}/tests/fixtures/kep/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let (kind, shapes) = describe(&read("enveloped.p7s"));
        assert_eq!((kind, shapes[0].algorithm), ("Підпис та дані в одному файлі (CAdES enveloped)", "ECDSA"));
        assert_eq!(describe(&read("detached.p7s")).0, "Підпис та дані в окремих файлах (CAdES detached)");
        assert_eq!(describe(b"\x30\x03abc"), ("", Vec::new()));
    }

    #[test]
    fn xml_signatures() {
        let text = r#"<ds:SignatureMethod Algorithm="http://uacrypto.org/2010/11/xmldsig-more#dstu4145"/><x:SignatureTimeStamp>"#;
        assert_eq!(xml(text), [Shape { level: Level::Stamped, algorithm: "ДСТУ 4145", xml: true }]);
        assert_eq!(xml(text)[0].format(), "З позначкою часу (XAdES-T)");
    }
}
