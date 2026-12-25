//! Єдине місце для назви, версії та всіх ідентифікаторів застосунку.

pub const APP_NAME: &str = "PDF Workstation";
pub const APP_DATA_DIR: &str = "PdfWorkstation";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Ім'я каналу без префікса `\\.\pipe\`. Можна змінити в settings.json.
pub const DEFAULT_PIPE_NAME: &str = "PdfWorkstationIPC";
/// Змінна середовища, що перевизначає директорію даних (для тестів).
pub const USER_DIR_ENV: &str = "PDF_WORKSTATION_USER_DIR";
/// Файл, у який друкує віртуальний принтер (для тестів).
pub const PRINT_FILE_ENV: &str = "PDF_WORKSTATION_PRINT_FILE";
