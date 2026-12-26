//! Перевірка вмісту антивірусом, який працює на цьому комп'ютері (AMSI). Сама програма нікуди файл не надсилає.

use crate::branding;
use windows::{
    Win32::System::Antimalware::{AmsiInitialize, AmsiScanBuffer, AmsiUninitialize},
    core::HSTRING,
};

/// Більші файли не читаємо в пам'ять: це майже завжди скани.
pub const MAX_SIZE: u64 = 64 << 20;

/// `None` - антивіруса немає, його вимкнено або файл завеликий.
/// `Some(false)` користувачу не показуємо: свіжі віруси антивірус часто пропускає, і це хибно заспокоїло б.
pub fn is_malware(bytes: &[u8], name: &str) -> Option<bool> {
    // Найменший код, який означає «шкідливий» (AMSI_RESULT_DETECTED).
    const DETECTED: i32 = 32768;
    let size = u32::try_from(bytes.len()).ok().filter(|s| *s > 0)?;
    // SAFETY: контекст звільняється тут же, буфер живе довше за виклик.
    let result = unsafe {
        let context = AmsiInitialize(&HSTRING::from(branding::APP_NAME)).ok()?;
        let result = AmsiScanBuffer(context, bytes.as_ptr().cast(), size, &HSTRING::from(name), None);
        AmsiUninitialize(context);
        result
    };
    result.ok().map(|r| r.0 >= DETECTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Стандартний безпечний зразок EICAR. Складається в пам'яті, щоб антивірус не видалив сам цей файл.
    #[test]
    fn installed_antivirus_answers() {
        let sample = ["X5O!P%@AP[4\\PZX54(P^)7CC)7}$", "EICAR-STANDARD-", "ANTIVIRUS-TEST-FILE", "!$H+H*"].concat();
        match is_malware(sample.as_bytes(), "test.txt") {
            None => eprintln!("Антивіруса немає, перевірку пропущено"),
            // На серверах GitHub захист Windows буває вимкнено.
            Some(false) if std::env::var_os("CI").is_some() => eprintln!("Антивірус вимкнено, перевірку пропущено"),
            found => assert_eq!(found, Some(true)),
        }
        assert_ne!(is_malware(b"plain text", "a.txt"), Some(true));
    }
}
