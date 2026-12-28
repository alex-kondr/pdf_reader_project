//! Реєстрація програми в списку «Відкрити за допомогою» для поточного користувача.
//! Типову програму для PDF Windows дозволяє змінити лише самому користувачу у своїх параметрах.

use crate::{branding, shortcuts};
use std::path::Path;
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR},
        System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
        },
        UI::{
            Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellExecuteW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{HSTRING, PCWSTR, h},
};

/// Ідентифікатор у реєстрі, розширення.
const TYPES: [(&str, &[&str]); 2] = [("PdfWorkstation.Pdf", &[".pdf"]), ("PdfWorkstation.Signed", &[".p7s", ".asice"])];
const ROOT: &str = "Software";

fn check(result: WIN32_ERROR) -> Result<(), String> {
    result.ok().map_err(|e| e.message())
}

fn set(key: &str, name: &str, value: &str) -> Result<(), String> {
    let text = HSTRING::from(value);
    let size = (text.len() as u32 + 1) * 2;
    // SAFETY: рядок закінчується нулем, розмір - у байтах разом із ним.
    check(unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), REG_SZ.0, Some(text.as_ptr().cast()), size)
    })
}

fn get(key: &str, name: &str) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: розмір буфера - у байтах.
    let result = unsafe {
        let data = Some(buffer.as_mut_ptr().cast());
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_SZ, None, data, Some(&mut size))
    };
    result.is_ok().then(|| String::from_utf16_lossy(&buffer[..(size as usize / 2).saturating_sub(1)]))
}

fn delete(result: WIN32_ERROR) -> Result<(), String> {
    if result == ERROR_FILE_NOT_FOUND { Ok(()) } else { check(result) }
}

fn command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

/// Номер значка входить в адресу, щоб після його заміни Windows не показувала стару картинку (див. `shortcuts`).
fn icon(exe: &Path) -> String {
    format!("\"{}\",{}", exe.display(), shortcuts::icon_index())
}

fn register_in(root: &str, exe: &Path) -> Result<(), String> {
    let app = format!("{root}\\{}", branding::APP_DATA_DIR);
    set(&format!("{app}\\Capabilities"), "ApplicationName", branding::app_name())?;
    set(&format!("{app}\\Capabilities"), "ApplicationDescription", branding::tagline())?;
    let titles = [tr!("Документ PDF", "PDF document"), tr!("Документ із КЕП", "Signed document")];
    for ((id, extensions), title) in TYPES.into_iter().zip(titles) {
        let class = format!("{root}\\Classes\\{id}");
        set(&class, "", title)?;
        set(&format!("{class}\\DefaultIcon"), "", &icon(exe))?;
        set(&format!("{class}\\shell\\open\\command"), "", &command(exe))?;
        for extension in extensions {
            set(&format!("{root}\\Classes\\{extension}\\OpenWithProgids"), id, "")?;
            set(&format!("{app}\\Capabilities\\FileAssociations"), extension, id)?;
        }
    }
    let capabilities = format!("{app}\\Capabilities");
    set(&format!("{root}\\RegisteredApplications"), branding::APP_DATA_DIR, &capabilities)
}

/// Прибирає лише власні записи.
fn unregister_in(root: &str) -> Result<(), String> {
    let tree = |key: String| delete(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) });
    let value = |key: String, name: &str| {
        delete(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name)) })
    };
    value(format!("{root}\\RegisteredApplications"), branding::APP_DATA_DIR)?;
    tree(format!("{root}\\{}", branding::APP_DATA_DIR))?;
    for (id, extensions) in TYPES {
        for extension in extensions {
            value(format!("{root}\\Classes\\{extension}\\OpenWithProgids"), id)?;
        }
        tree(format!("{root}\\Classes\\{id}"))?;
    }
    Ok(())
}

fn is_registered_in(root: &str, exe: &Path) -> bool {
    TYPES.iter().all(|(id, ..)| {
        get(&format!("{root}\\Classes\\{id}\\shell\\open\\command"), "").is_some_and(|c| c.eq_ignore_ascii_case(&command(exe)))
    })
}

/// Виправляє адресу значка, записану попередньою версією. Повертає, чи було що виправляти.
fn refresh_icon_in(root: &str, exe: &Path) -> Result<bool, String> {
    let keys = TYPES.map(|(id, ..)| format!("{root}\\Classes\\{id}\\DefaultIcon"));
    if !is_registered_in(root, exe) || keys.iter().all(|k| get(k, "") == Some(icon(exe))) {
        return Ok(false);
    }
    keys.iter().try_for_each(|k| set(k, "", &icon(exe)))?;
    Ok(true)
}

/// Значок документів після оновлення програми.
pub fn refresh_icon(exe: &Path) -> Result<(), String> {
    if refresh_icon_in(ROOT, exe)? {
        refresh_shell();
    }
    Ok(())
}

fn refresh_shell() {
    // SAFETY: для SHCNE_ASSOCCHANGED додаткових даних немає.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

/// Чи зареєстровано саме цю копію програми.
pub fn is_registered() -> bool {
    std::env::current_exe().is_ok_and(|exe| is_registered_in(ROOT, &exe))
}

pub fn register() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    register_in(ROOT, &exe)?;
    refresh_shell();
    Ok(())
}

pub fn unregister() -> Result<(), String> {
    unregister_in(ROOT)?;
    refresh_shell();
    Ok(())
}

/// Сторінка програми в параметрах Windows, де її вибирають типовою.
pub fn open_windows_settings() {
    let page = format!("ms-settings:defaultapps?registeredAppUser={}", branding::APP_DATA_DIR);
    // SAFETY: звичайний виклик із рядками, що живуть до його кінця.
    unsafe { ShellExecuteW(None, h!("open"), &HSTRING::from(page), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_complete_and_removable() {
        // Окремий розділ реєстру: справжніх прив'язок тест не чіпає.
        let root = format!("Software\\PdfWorkstationTest{}", std::process::id());
        let exe = Path::new(r"C:\Мої програми\pdf.exe");
        assert!(!is_registered_in(&root, exe));
        set(&format!("{root}\\Classes\\.pdf\\OpenWithProgids"), "Other.Pdf", "").unwrap();
        register_in(&root, exe).unwrap();
        assert!(is_registered_in(&root, exe) && !is_registered_in(&root, Path::new(r"C:\інша.exe")));
        let command = get(&format!("{root}\\Classes\\PdfWorkstation.Signed\\shell\\open\\command"), "");
        assert_eq!(command.as_deref(), Some(r#""C:\Мої програми\pdf.exe" "%1""#));
        let capabilities = get(&format!("{root}\\RegisteredApplications"), branding::APP_DATA_DIR).unwrap();
        assert_eq!(get(&format!("{capabilities}\\FileAssociations"), ".asice").as_deref(), Some("PdfWorkstation.Signed"));

        // Попередні версії писали порядковий номер значка.
        let icon_key = format!("{root}\\Classes\\PdfWorkstation.Pdf\\DefaultIcon");
        set(&icon_key, "", r#""C:\Мої програми\pdf.exe",0"#).unwrap();
        assert_eq!(refresh_icon_in(&root, Path::new(r"C:\інша.exe")), Ok(false));
        assert_eq!(refresh_icon_in(&root, exe), Ok(true));
        assert_eq!(get(&icon_key, ""), Some(icon(exe)));
        assert_eq!(refresh_icon_in(&root, exe), Ok(false));

        unregister_in(&root).unwrap();
        unregister_in(&root).unwrap();
        assert!(!is_registered_in(&root, exe));
        assert!(get(&format!("{root}\\Classes\\.pdf\\OpenWithProgids"), "PdfWorkstation.Pdf").is_none());
        assert!(get(&format!("{root}\\Classes\\.pdf\\OpenWithProgids"), "Other.Pdf").is_some());
        check(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(&root)) }).unwrap();
    }
}
