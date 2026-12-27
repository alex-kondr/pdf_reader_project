//! Захист від шкідливих документів.
//!
//! Програма не виконує нічого з документа: у `pdfium.dll` немає JavaScript, а дії PDF ніде не викликаються.
//! Тут - попередження про такий вміст, копія без нього і перевірка антивірусом цього комп'ютера.

pub mod antivirus;
mod clean;
mod scan;

pub use clean::clean;
#[cfg(test)]
pub use clean::suspicious;
pub use scan::Scanner;

use std::{fs::File, io::Read, path::Path};

/// Активний вміст документа.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Findings {
    /// JavaScript.
    pub script: bool,
    /// Запуск програми або відкриття файлу.
    pub launch: bool,
    /// Надсилання даних форми чи завантаження їх ззовні.
    pub send: bool,
    pub attachment: bool,
    /// Відомі назви вкладених файлів.
    pub names: Vec<String>,
}

impl Findings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// У звичайних документах такого не буває.
    pub fn is_dangerous(&self) -> bool {
        self.launch || self.names.iter().any(|n| is_program_name(n))
    }

    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        if self.launch {
            parts.push(tr!("команда запуску програми", "a command to start a program").to_owned());
        }
        if self.script {
            parts.push(tr!("скрипт (JavaScript)", "a script (JavaScript)").into());
        }
        if self.send {
            parts.push(tr!("надсилання даних з форми", "sending form data").into());
        }
        match &self.names[..] {
            [] if self.attachment => parts.push(tr!("вкладений файл", "an attached file").into()),
            [] => {}
            [name] => parts.push(trf!("вкладений файл «{}»", "the attached file “{}”", shown(name))),
            [name, rest @ ..] => {
                // Найнебезпечніший називаємо першим.
                let name = self.names.iter().find(|n| is_program_name(n)).unwrap_or(name);
                parts.push(trf!("вкладені файли: «{}» та ще {}", "attached files: “{}” and {} more", shown(name), rest.len()));
            }
        }
        let parts = parts.join(", ");
        if self.is_dangerous() {
            return trf!("НЕБЕЗПЕЧНИЙ ДОКУМЕНТ. Тут не виконується: {parts}. Не відкривайте його в інших програмах.", "DANGEROUS DOCUMENT. Not executed here: {parts}. Do not open it in other programs.");
        }
        trf!("Активний вміст, тут він не виконується: {parts}.", "Active content, not executed here: {parts}.")
    }
}

/// Назва без керівних символів: ними розширення `.exe` маскують під `.pdf`.
fn shown(name: &str) -> String {
    let hidden = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let clean: String = name.chars().filter(|c| !hidden(*c)).collect();
    if clean.chars().count() <= 60 {
        return clean;
    }
    // Кінець важливіший: там справжнє розширення.
    let tail: String = clean.chars().skip(clean.chars().count() - 25).collect();
    format!("{}...{tail}", clean.chars().take(30).collect::<String>())
}

/// Файли, які Windows запускає або монтує подвійним клацанням.
const PROGRAMS: &[&str] = &[
    "exe", "scr", "com", "pif", "bat", "cmd", "vbs", "vbe", "vb", "js", "jse", "wsf", "wsh", "wsc", "hta", "ps1", "psm1", "lnk", "url",
    "msi", "msp", "msix", "appx", "jar", "reg", "dll", "cpl", "chm", "iso", "img", "vhd", "vhdx", "scf", "library-ms", "settingcontent-ms",
    "application", "appref-ms", "docm", "dotm", "xlsm", "xltm", "xlam", "xll", "pptm", "ppam", "one",
];

pub fn is_program_name(name: &str) -> bool {
    let name = shown(name);
    // Windows відкидає крапки й пробіли в кінці назви.
    let name = name.trim_end_matches(['.', ' ']);
    name.rsplit_once('.').is_some_and(|(_, e)| PROGRAMS.iter().any(|p| p.eq_ignore_ascii_case(e)))
}

/// Програма або скрипт, хоч би як файл називався.
pub fn is_program(path: &Path) -> bool {
    let mut head = Vec::new();
    let read = File::open(path).and_then(|f| f.take(8).read_to_end(&mut head)).is_ok();
    let binary = read && (head.starts_with(b"MZ") || head.starts_with(b"L\0\0\0\x01\x14\x02"));
    binary || path.file_name().is_some_and(|n| is_program_name(&n.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_recognised_behind_tricks() {
        for name in ["рахунок.pdf.vbs", "a.EXE", "b.scr. ", "Рахунок\u{202e}fdp.exe", "x.hta"] {
            assert!(is_program_name(name), "{name}");
        }
        for name in ["договір.pdf", "invoice.xml", "exe", "фото.jpg", "таблиця.xlsx"] {
            assert!(!is_program_name(name), "{name}");
        }
        let long = format!("{}.vbs", "дуже довга назва ".repeat(20));
        assert!(is_program_name(&long) && shown(&long).ends_with(".vbs"));
    }

    #[test]
    fn text_names_the_worst() {
        let names = vec!["а.xml".to_owned(), "б.vbs".into()];
        let found = Findings { script: true, attachment: true, names, ..Default::default() };
        assert!(found.is_dangerous());
        assert_eq!(
            found.text(),
            "НЕБЕЗПЕЧНИЙ ДОКУМЕНТ. Тут не виконується: скрипт (JavaScript), вкладені файли: «б.vbs» та ще 1. \
             Не відкривайте його в інших програмах."
        );
        assert!(!Findings { script: true, ..Default::default() }.is_dangerous());
    }

    /// Заміна pdfium.dll на збірку з JavaScript зняла б головний захист.
    #[test]
    fn pdfium_has_no_script_engine() {
        let dll = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/libs/pdfium.dll")).unwrap();
        for trace in ["v8::", "app.alert", "CJS_", "FXJS", "V8.Execute"] {
            assert!(memchr::memmem::find(&dll, trace.as_bytes()).is_none(), "{trace}");
        }
    }
}
