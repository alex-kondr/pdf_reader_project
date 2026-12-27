//! Єдине місце для назви, версії та всіх ідентифікаторів застосунку.

/// Назва для документів, які створює програма. У вікнах - `app_name`.
pub const APP_NAME: &str = "PDF Майстерня";

pub fn app_name() -> &'static str {
    tr!(APP_NAME, "PDF Workstation")
}

/// Незмінне ім'я для зовнішніх програм (поле `app` у відповіді `PING`).
pub const IPC_APP: &str = "PDF Workstation";
/// Підпис під назвою.
pub fn tagline() -> &'static str {
    tr!("Робоче місце для документів: перегляд, сканування, штампи, КЕП, друк", "A workplace for documents: viewing, scanning, stamps, e-signatures, printing")
}

pub const APP_DATA_DIR: &str = "PdfWorkstation";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Іконка вікна; значок самого файлу - `assets/icon.ico` у `build.rs`.
pub const ICON: &[u8] = include_bytes!("../assets/icon.png");
/// Публічний репозиторій із релізами: звідси береться оновлення.
pub const REPO: &str = "alex-kondr/pdf_reader_project";
/// Ім'я каналу без префікса `\\.\pipe\`. Можна змінити в settings.json.
pub const DEFAULT_PIPE_NAME: &str = "PdfWorkstationIPC";
/// Змінна середовища, що перевизначає директорію даних (для тестів).
pub const USER_DIR_ENV: &str = "PDF_WORKSTATION_USER_DIR";
/// Файл, у який друкує віртуальний принтер (для тестів).
pub const PRINT_FILE_ENV: &str = "PDF_WORKSTATION_PRINT_FILE";

#[cfg(test)]
mod tests {
    /// Chrome дістає значок завантаженого exe у пісочниці, де PNG не розпаковується: замість нього видно загальний.
    #[test]
    fn small_icons_are_not_png() {
        let icon = include_bytes!("../assets/icon.ico");
        let word = |at: usize| u32::from_le_bytes(icon[at..at + 4].try_into().unwrap()) as usize;
        for entry in (0..usize::from(icon[4])).map(|index| 6 + 16 * index) {
            let png = icon[word(entry + 12)..].starts_with(b"\x89PNG");
            assert_eq!(png, icon[entry] == 0, "розмір {}", icon[entry]);
        }
    }
}
