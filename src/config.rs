//! settings.json та розташування користувацьких даних.

use crate::{branding, lang::Language, scanner::ScanSettings, stamps::Slot, viewer::Zoom};
use kep_helper::Format;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};
use windows::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_Documents, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowMode {
    /// Один процес, документи у вкладках.
    Tabs,
    /// Кожен документ у власному процесі та вікні.
    SeparateWindows,
}

/// Що робити з файлами, кинутими на відкритий документ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DropMode {
    Ask,
    /// Додати в кінець поточного PDF.
    Append,
    /// Відкрити як новий документ.
    Open,
}

/// Кольори вікон програми.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    /// Як у Windows.
    #[default]
    System,
    Light,
    Dark,
}

impl From<Theme> for eframe::egui::ThemePreference {
    fn from(theme: Theme) -> Self {
        match theme {
            Theme::System => Self::System,
            Theme::Light => Self::Light,
            Theme::Dark => Self::Dark,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
    /// Лівий верхній кут і розмір разом із рамкою, у пікселях: повертається точно те, що залишив користувач.
    #[serde(default)]
    pub place: Option<[i32; 4]>,
}

/// З яким масштабом відкривати документ. Побажань самого файлу програма не читає.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenZoom {
    /// Останній, який вибрав користувач.
    #[default]
    Last,
    Auto,
    FitWidth,
    FitPage,
    Actual,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub language: Language,
    pub theme: Theme,
    pub window_mode: WindowMode,
    pub pipe_name: String,
    pub texture_cache_mb: usize,
    /// Модель для ШІ-OCR. Псевдонім `latest` переживає вимкнення старих версій.
    pub gemini_model: String,
    pub window: WindowGeometry,
    pub open_zoom: OpenZoom,
    pub last_zoom: Zoom,
    pub drop_mode: DropMode,
    /// Чи показувати панель мініатюр.
    pub thumbnails: bool,
    /// Ліміт пошти для стиснення.
    pub mail_limit_mb: f32,
    /// Останній вибраний принтер; порожньо - стандартний у Windows.
    pub printer: String,
    pub fit_a4: bool,
    pub duplex: bool,
    pub duplex_short_edge: bool,
    /// Окремий принтер для конвертів А6; порожньо - ще не вибрано.
    pub a6_printer: String,
    pub a6_tray: Option<i16>,
    /// Питати про друк замість відкриття, якщо документ формату А6.
    pub auto_intercept_a6: bool,
    pub stamps: StampSettings,
    pub kep: KepSettings,
    pub scan: ScanSettings,
    /// Завантажувати нові версії у фоні.
    pub auto_update: bool,
    /// Показувати останні документи на початковому екрані.
    pub remember_recent: bool,
    /// Зберігати розпізнаний текст сканів для наступного пошуку.
    pub remember_text: bool,
}

/// Куди дівається документ, дістаний із підписаного файлу.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KepAutoSave {
    /// Лише в пам'яті, доки його не збережуть чи не проштампують.
    #[default]
    MemoryOnly,
    /// Одразу зберегти поруч PDF зі сторінкою протоколу.
    AutoSaveAlongside,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyKind {
    #[default]
    File,
    /// Токен або смарт-карта.
    Device,
}

/// Профіль підписання. Пароля ключа тут немає й бути не може.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KepSettings {
    pub auto_save_mode: KepAutoSave,
    pub key: KeyKind,
    pub key_path: String,
    /// Назва ключа в контейнері JKS.
    pub key_alias: String,
    pub media_kind: String,
    pub media_device: String,
    /// Назва надавача; порожньо - визначити за ключем.
    pub authority: String,
    pub format: Format,
    /// Додавати на сторінку видиму відмітку.
    pub badge: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StampSettings {
    /// Останній вибір; порожньо - не ставити.
    pub top: Option<Slot>,
    pub bottom: Option<Slot>,
    /// Як називалися файли шаблонів у користувача.
    pub names: BTreeMap<Slot, String>,
    /// Зсув рядка з номером у міліметрах: праворуч і вниз.
    pub incoming_shift: [f32; 2],
    pub incoming_email_shift: [f32; 2],
}

impl StampSettings {
    pub fn shift(&self, slot: Slot) -> [f32; 2] {
        if slot == Slot::IncomingEmail { self.incoming_email_shift } else { self.incoming_shift }
    }

    pub fn shift_mut(&mut self, slot: Slot) -> &mut [f32; 2] {
        if slot == Slot::IncomingEmail { &mut self.incoming_email_shift } else { &mut self.incoming_shift }
    }
}

impl Default for StampSettings {
    fn default() -> Self {
        Self {
            top: Some(Slot::NoKep),
            bottom: Some(Slot::Incoming),
            names: BTreeMap::new(),
            incoming_shift: [0.0; 2],
            incoming_email_shift: [0.0; 2],
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            // Файл без цього поля лишився від версій, які знали тільки українську.
            language: Language::Ukrainian,
            theme: Theme::System,
            window_mode: WindowMode::Tabs,
            pipe_name: branding::DEFAULT_PIPE_NAME.into(),
            texture_cache_mb: 256,
            gemini_model: "gemini-flash-latest".into(),
            window: WindowGeometry { width: 1200.0, height: 860.0, maximized: false, place: None },
            open_zoom: OpenZoom::Last,
            last_zoom: Zoom::Auto,
            drop_mode: DropMode::Ask,
            thumbnails: true,
            mail_limit_mb: 2.85,
            printer: String::new(),
            fit_a4: true,
            duplex: false,
            duplex_short_edge: false,
            a6_printer: String::new(),
            a6_tray: None,
            auto_intercept_a6: true,
            stamps: StampSettings::default(),
            kep: KepSettings::default(),
            scan: ScanSettings::default(),
            auto_update: true,
            remember_recent: true,
            remember_text: true,
        }
    }
}

/// Перевизначення для тестів -> портативна `user_data/` -> `%APPDATA%`.
pub fn user_dir() -> PathBuf {
    if let Some(dir) = env::var_os(branding::USER_DIR_ENV) {
        return dir.into();
    }
    if let Some(dir) = exe_dir()
        && dir.join("portable.mode").exists()
    {
        return dir.join("user_data");
    }
    env::var_os("APPDATA").map_or_else(env::temp_dir, PathBuf::from).join(branding::APP_DATA_DIR)
}

/// Папка «Документи», зокрема перенесена в OneDrive.
pub fn documents_dir() -> PathBuf {
    // SAFETY: рядок від Windows звільняється після копіювання.
    unsafe {
        SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None)
            .map(|path| {
                let dir = path.to_hstring().to_string_lossy();
                CoTaskMemFree(Some(path.0.cast()));
                dir.into()
            })
            .unwrap_or_else(|_| env::temp_dir())
    }
}

const GEMINI_KEY: &str = "GEMINI_API_KEY";

/// Ключ Gemini з `.env` у директорії користувача.
pub fn gemini_key() -> Option<String> {
    read_env(&fs::read_to_string(user_dir().join(".env")).ok()?, GEMINI_KEY)
}

pub fn save_gemini_key(key: &str) -> io::Result<()> {
    let dir = user_dir();
    fs::create_dir_all(&dir)?;
    let path = dir.join(".env");
    let old = match fs::read_to_string(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        other => other.unwrap_or_default(),
    };
    fs::write(path, write_env(&old, GEMINI_KEY, key.trim()))
}

fn env_value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    Some(line.trim().strip_prefix(name)?.trim_start().strip_prefix('=')?.trim())
}

fn read_env(text: &str, name: &str) -> Option<String> {
    let value = text.trim_start_matches('\u{feff}').lines().find_map(|l| env_value(l, name))?;
    let value = value.trim_matches(['"', '\'']);
    (!value.is_empty()).then(|| value.to_owned())
}

/// Замінює лише один ключ, решту рядків лишає як є.
fn write_env(text: &str, name: &str, value: &str) -> String {
    let mut out: String =
        text.lines().filter(|l| env_value(l, name).is_none()).flat_map(|l| [l, "\n"]).collect();
    if !value.is_empty() {
        out += &format!("{name}={value}\n");
    }
    out
}

pub fn exe_dir() -> Option<PathBuf> {
    env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

impl Settings {
    /// Масштаб для щойно відкритого документа.
    pub fn zoom(&self) -> Zoom {
        match self.open_zoom {
            OpenZoom::Last => self.last_zoom,
            OpenZoom::Auto => Zoom::Auto,
            OpenZoom::FitWidth => Zoom::FitWidth,
            OpenZoom::FitPage => Zoom::FitPage,
            OpenZoom::Actual => Zoom::Custom(1.0),
        }
    }

    pub fn load() -> Self {
        Self::load_from(&user_dir())
    }

    fn load_from(dir: &Path) -> Self {
        let path = dir.join("settings.json");
        let Ok(text) = fs::read_to_string(&path) else { return Self { language: Language::detect(), ..Self::default() } };
        serde_json::from_str(&text).unwrap_or_else(|_| {
            // Пошкоджений файл не затираємо мовчки: лишаємо копію.
            let _ = fs::copy(&path, dir.join("settings.json.bad"));
            Self::default()
        })
    }

    /// Перечитує файл перед зміною: у режимі окремих вікон його пишуть кілька процесів.
    pub fn update(change: impl FnOnce(&mut Self)) -> io::Result<Self> {
        Self::update_in(&user_dir(), change)
    }

    fn update_in(dir: &Path, change: impl FnOnce(&mut Self)) -> io::Result<Self> {
        let old = Self::load_from(dir);
        let mut new = old.clone();
        change(&mut new);
        if new != old || !dir.join("settings.json").exists() {
            fs::create_dir_all(dir)?;
            let tmp = dir.join(format!("settings.{}.tmp", std::process::id()));
            fs::write(&tmp, serde_json::to_string_pretty(&new)?)?;
            fs::rename(&tmp, dir.join("settings.json"))?;
        }
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_opens_with_the_chosen_zoom() {
        let mut s = Settings { last_zoom: Zoom::Custom(1.1), ..Settings::default() };
        assert_eq!(s.zoom(), Zoom::Custom(1.1));
        s.open_zoom = OpenZoom::FitPage;
        assert_eq!(s.zoom(), Zoom::FitPage);
        // Файл налаштувань попередніх версій.
        let old: Settings = serde_json::from_str(r#"{"window":{"width":900.0,"height":700.0,"maximized":true}}"#).unwrap();
        assert_eq!((old.zoom(), old.window.place, old.window.maximized), (Zoom::Auto, None, true));
    }

    fn temp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("pdfws-cfg-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn update_roundtrip_and_partial_file() {
        let dir = temp("roundtrip");
        fs::write(dir.join("settings.json"), r#"{"pipe_name":"X"}"#).unwrap();
        Settings::update_in(&dir, |s| s.window_mode = WindowMode::SeparateWindows).unwrap();
        let s = Settings::load_from(&dir);
        assert_eq!((s.window_mode, s.pipe_name.as_str(), s.texture_cache_mb), (WindowMode::SeparateWindows, "X", 256));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn env_file_keeps_other_keys() {
        let text = write_env("A=1\nGEMINI_API_KEY = \"old\"\nB=2\n", GEMINI_KEY, "new");
        assert_eq!(text, "A=1\nB=2\nGEMINI_API_KEY=new\n");
        assert_eq!(read_env(&text, GEMINI_KEY).as_deref(), Some("new"));
        assert_eq!(read_env("GEMINI_API_KEY = \"x y\"", GEMINI_KEY).as_deref(), Some("x y"));
        assert_eq!(read_env(&write_env(&text, GEMINI_KEY, ""), GEMINI_KEY), None);
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let dir = temp("corrupt");
        fs::write(dir.join("settings.json"), "{oops").unwrap();
        assert_eq!(Settings::load_from(&dir), Settings::default());
        assert_eq!(fs::read_to_string(dir.join("settings.json.bad")).unwrap(), "{oops");
        fs::remove_dir_all(dir).unwrap();
    }
}
