//! Спарювання підпису з файлом-оригіналом у тій самій папці.

use kep_helper::Format;
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

/// Розширення оригіналів за пріоритетом.
const ORIGINALS: [&str; 14] =
    ["pdf", "_pdf", "docx", "doc", "rtf", "jpg", "jpeg", "png", "tif", "tiff", "bmp", "webp", "txt", "xml"];

pub fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|e| list.iter().any(|l| e.eq_ignore_ascii_case(l)))
}

/// `Заява.pdf.p7s` -> `Заява.pdf`, `Заява.asice` -> `Заява`. Інші імена не змінює.
pub fn without_signature(path: &Path) -> PathBuf {
    let mut path = path.to_owned();
    while has_extension(&path, &["p7s", "asice", "asics", "sce", "scs"]) {
        path.set_extension("");
    }
    path
}

/// Файли, які можуть бути оригіналом зовнішнього підпису `sign`, найімовірніші спершу.
pub fn originals(sign: &Path) -> Vec<PathBuf> {
    let base = without_signature(sign);
    let mut found = Vec::new();
    if base != sign && base.is_file() {
        found.push(base.clone());
    }
    // `Заява.p7s` поруч із `Заява.pdf`; для `Заява.pdf.p7s` - ще й `Заява.docx`.
    let known = has_extension(&base, &ORIGINALS);
    let stem = if known { base.with_extension("") } else { base.clone() };
    for extension in ORIGINALS {
        // `with_extension` відкинув би частину назви після крапки: «Лист №1.2».
        let mut name = stem.clone().into_os_string();
        name.push(format!(".{extension}"));
        let candidate = PathBuf::from(name);
        if candidate.is_file() && !found.contains(&candidate) {
            found.push(candidate);
        }
    }
    if found.is_empty() {
        // Єдиний документ у папці. Чи він справді той, покаже перевірка.
        let files = sign.parent().and_then(|dir| fs::read_dir(dir).ok()).into_iter().flatten().flatten();
        let mut files = files.map(|e| e.path()).filter(|p| has_extension(p, &ORIGINALS) && p.is_file());
        if let (Some(only), None) = (files.next(), files.next()) {
            found.push(only);
        }
    }
    found
}

/// Підпис, що лежить поруч зі звичайним документом.
pub fn signature_beside(path: &Path) -> Option<PathBuf> {
    let mut full = path.as_os_str().to_owned();
    full.push(".p7s");
    [PathBuf::from(full), path.with_extension("p7s")].into_iter().find(|p| p != path && p.is_file())
}

/// Назва PDF із протоколом: `Заява.pdf`, а якщо таке ім'я зайняте - `Заява_з_протоколом.pdf`.
pub fn report_names(opened: &Path) -> [PathBuf; 2] {
    let base = without_signature(opened);
    let stem = if has_extension(&base, &ORIGINALS) { base.with_extension("") } else { base };
    let named = |suffix: &str| {
        let mut name = stem.file_name().unwrap_or_default().to_owned();
        name.push(suffix);
        stem.with_file_name(name)
    };
    [named(".pdf"), named(tr!("_з_протоколом.pdf", "_with_report.pdf"))]
}

/// Куди записати власний підпис.
#[derive(Clone, Debug, PartialEq)]
pub struct Targets {
    pub sign: PathBuf,
    /// Для окремого підпису - PDF, якого ще немає на диску.
    pub document: Option<PathBuf>,
    /// Назва документа в контейнері.
    pub name: String,
}

/// Вільні імена поруч із `opened`: наявні файли, зокрема чужі підписи, не перезаписуються.
/// `on_disk` - підписується саме файл `opened`, без змін.
pub fn sign_targets(opened: &Path, format: Format, on_disk: bool) -> Targets {
    let [plain, _] = report_names(opened);
    let stem = plain.with_extension("");
    let with = |base: &Path, suffix: &str| {
        let mut name = base.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    if format == Format::Detached && on_disk {
        let sign = with(opened, ".p7s");
        if !sign.exists() {
            return Targets { sign, document: None, name: String::new() };
        }
    }
    let suffixes = ["".to_owned(), tr!("_підписано", "_signed").to_owned()].into_iter().chain((2..).map(|i| trf!("_підписано ({i})", "_signed ({i})")));
    let targets = suffixes.map(|suffix| {
        let base = with(&stem, &suffix);
        let pdf = with(&base, ".pdf");
        let name = pdf.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match format {
            Format::Enveloped => Targets { sign: with(&pdf, ".p7s"), document: None, name },
            Format::Detached => Targets { sign: with(&pdf, ".p7s"), document: Some(pdf), name },
            Format::Asic => Targets { sign: with(&base, ".asice"), document: None, name },
        }
    });
    let free = |t: &Targets| !t.sign.exists() && t.document.as_ref().is_none_or(|d| !d.exists());
    targets.into_iter().find(free).expect("перелік імен нескінченний")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_are_found_by_name() {
        let dir = std::env::temp_dir().join(format!("pdfws-pair-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let path = dir.join(name);
            fs::write(&path, name).unwrap();
            path
        };
        let lone = file("інша назва.p7s");
        let pdf = file("Лист №1.2.pdf");
        assert_eq!(originals(&lone), std::slice::from_ref(&pdf));
        assert_eq!(signature_beside(&pdf), None);

        let short = file("Лист №1.2.p7s");
        assert_eq!(signature_beside(&pdf), Some(short.clone()));
        let full = file("Лист №1.2.pdf.p7s");
        assert_eq!(signature_beside(&pdf), Some(full.clone()));
        let word = file("Лист №1.2.docx");
        for sign in [&short, &full] {
            assert_eq!(originals(sign), [pdf.clone(), word.clone()], "{sign:?}");
        }
        // Документів двоє: вгадувати не беремося.
        assert!(originals(&lone).is_empty());

        let names = |p: &str| report_names(&dir.join(p)).map(|p| p.file_name().unwrap().to_string_lossy().into_owned());
        for opened in ["Лист №1.2.pdf.p7s", "Лист №1.2.pdf", "Лист №1.2.docx.p7s"] {
            assert_eq!(names(opened), ["Лист №1.2.pdf", "Лист №1.2_з_протоколом.pdf"], "{opened}");
        }
        // Власний підпис не затирає ні документа, ні чужого підпису.
        let targets = |format, on_disk| {
            let t = sign_targets(&pdf, format, on_disk);
            let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
            (name(&t.sign), t.document.as_ref().map(name), t.name)
        };
        let signed = "Лист №1.2_підписано.pdf".to_owned();
        assert_eq!(targets(Format::Enveloped, true), (format!("{signed}.p7s"), None, signed.clone()));
        assert_eq!(targets(Format::Detached, true), (format!("{signed}.p7s"), Some(signed.clone()), signed.clone()));
        assert_eq!(targets(Format::Asic, false), ("Лист №1.2.asice".into(), None, "Лист №1.2.pdf".into()));
        fs::remove_file(&full).unwrap();
        assert_eq!(targets(Format::Detached, true), ("Лист №1.2.pdf.p7s".into(), None, String::new()));
        // Зі змінами або відміткою PDF теж новий.
        assert_eq!(targets(Format::Detached, false).1, Some(signed.clone()));
        file("Лист №1.2_підписано.pdf");
        assert_eq!(targets(Format::Detached, false).1.unwrap(), "Лист №1.2_підписано (2).pdf");

        assert_eq!(names("Лист №1.2.asice"), ["Лист №1.2.pdf", "Лист №1.2_з_протоколом.pdf"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
