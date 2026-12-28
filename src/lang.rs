//! Мова інтерфейсу. Обидва тексти стоять у коді поруч: `tr!` для готового рядка, `trf!` для рядка з підстановками.
//!
//! Те, що потрапляє в документ (протокол перевірки, відмітка про КЕП, рядок вхідного штампа), завжди українською.

use crate::config;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    Win32::Globalization::{GetUserDefaultGeoName, GetUserDefaultLocaleName, GetUserPreferredUILanguages, MUI_LANGUAGE_NAME},
    core::PWSTR,
};

static ENGLISH: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[default]
    #[serde(rename = "uk")]
    Ukrainian,
    #[serde(rename = "en")]
    English,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::Ukrainian, Self::English];

    /// Назва самою цією мовою: її впізнає і той, хто не розуміє решти вікна.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ukrainian => "Українська",
            Self::English => "English",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Ukrainian => "UA",
            Self::English => "EN",
        }
    }

    /// Для першого запуску: мова, вибрана в інсталяторі, інакше - за налаштуваннями Windows.
    pub fn detect() -> Self {
        let chosen = config::exe_dir().and_then(|dir| std::fs::read_to_string(dir.join("language.ini")).ok());
        chosen.and_then(|text| installed(&text)).unwrap_or_else(|| guess(&system()))
    }
}

/// Запис інсталятора: `language=en`.
fn installed(text: &str) -> Option<Language> {
    match text.lines().find_map(|l| l.trim().strip_prefix("language="))? {
        "uk" => Some(Language::Ukrainian),
        "en" => Some(Language::English),
        _ => None,
    }
}

/// Windows в Україні часто стоїть англійською чи російською, тому вистачає однієї української ознаки.
fn guess(signs: &[String]) -> Language {
    let ukrainian = |s: &String| s == "UA" || s == "uk" || s.starts_with("uk-");
    if signs.iter().any(ukrainian) { Language::Ukrainian } else { Language::English }
}

/// Країна, регіональний формат і мови інтерфейсу Windows.
fn system() -> Vec<String> {
    let (mut country, mut format, mut languages) = ([0; 16], [0; 85], [0; 512]);
    let (mut count, mut length) = (0, languages.len() as u32);
    // SAFETY: Windows пише не більше за довжину буферів.
    unsafe {
        GetUserDefaultGeoName(&mut country);
        GetUserDefaultLocaleName(&mut format);
        let _ = GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, Some(PWSTR(languages.as_mut_ptr())), &mut length);
    }
    let words = |buffer: &[u16]| String::from_utf16_lossy(buffer).split('\0').filter(|s| !s.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    [words(&country), words(&format), words(&languages)].concat()
}

pub fn set(language: Language) {
    ENGLISH.store(language == Language::English, Ordering::Relaxed);
}

pub fn current() -> Language {
    if english() { Language::English } else { Language::Ukrainian }
}

pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// Готовий рядок потрібною мовою.
#[macro_export]
macro_rules! tr {
    ($uk:expr, $en:expr) => {
        if $crate::lang::english() { $en } else { $uk }
    };
}

/// Як `format!`, але з двома зразками.
#[macro_export]
macro_rules! trf {
    ($uk:literal, $en:literal $($args:tt)*) => {
        if $crate::lang::english() { format!($en $($args)*) } else { format!($uk $($args)*) }
    };
}

/// Повідомлення `kep_helper` англійською. Він пише лише українською, бо його текст іде й у протокол.
pub fn helper(text: &str) -> String {
    const KNOWN: [(&str, &str); 17] = [
        ("Помилка бібліотеки підпису ", "Signature library error "),
        ("Бібліотеку підпису не запущено.", "The signature library is not running."),
        ("Файл завеликий для перевірки підпису.", "The file is too large to verify the signature."),
        ("Не вдалося завантажити ", "Could not load "),
        ("Не вдалося створити каталог сертифікатів: ", "Could not create the certificate folder: "),
        ("Непідтримувані символи в шляху ", "Unsupported characters in the path "),
        ("Підпис цілий, але статус сертифіката не перевірено.", "The signature is intact, but the certificate status was not checked."),
        ("У контейнері немає вибраного ключа.", "The container does not have the chosen key."),
        ("У паролі є непідтримувані символи.", "The password has unsupported characters."),
        ("Файл ключа не прочитано.", "The key file was not read."),
        ("Носій ключа не підключено.", "The key device is not connected."),
        ("Пароль завеликий для цього носія.", "The password is too long for this device."),
        ("Статус сертифіката не перевірено.", "The certificate status was not checked."),
        ("Сертифікат цього ключа не знайдено.", "The certificate of this key was not found."),
        ("Серед сертифікатів ключа немає призначеного для підпису.", "None of the key certificates is meant for signing."),
        ("Ключ не відкрито.", "The key is not open."),
        ("У назві файлу є непідтримувані символи.", "The file name has unsupported characters."),
    ];
    let known = KNOWN.iter().filter(|_| english()).find_map(|(uk, en)| Some(format!("{en}{}", text.strip_prefix(uk)?)));
    known.unwrap_or_else(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_is_guessed_from_windows() {
        let guess = |signs: &[&str]| guess(&signs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(guess(&["UA", "ru-RU", "ru-RU"]), Language::Ukrainian);
        assert_eq!(guess(&["PL", "en-US", "en-US", "uk-UA"]), Language::Ukrainian);
        assert_eq!(guess(&["GB", "en-GB", "en-US"]), Language::English);
        assert!(!system().is_empty());
        assert_eq!(installed("[app]\r\nlanguage=en\r\n"), Some(Language::English));
        assert_eq!(installed("[app]\r\n"), None);
    }
}
