//! Додаткові модулі, яких немає в дистрибутиві: сканування (NAPS2) і бібліотека КЕП (ІІТ).
//! Завантажує їх сама програма на прохання користувача або інсталятор, який передає сюди готовий файл.

use crate::{config, context, download, file_types, kep_crypto::client, scanner::naps2, shortcuts};
use eframe::egui::{self, RichText, Ui};
use std::{
    env,
    ffi::{OsString, c_void},
    fs::{self, File},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, HWND},
        Security::{
            Cryptography::{CERT_NAME_ATTR_TYPE, CertGetNameStringW},
            WinTrust::{
                WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
                WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain,
                WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
            },
        },
        System::Threading::{INFINITE, WaitForSingleObject},
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{HSTRING, PCWSTR, s},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Module {
    Scan,
    Kep,
    /// Пошук за змістом.
    Context,
}

impl Module {
    pub const ALL: [Self; 3] = [Self::Scan, Self::Kep, Self::Context];
}

/// Файл за цією адресою час від часу оновлюють, тому замість контрольної суми перевіряється цифровий підпис.
const KEP_URL: &str = "https://iit.com.ua/download/productfiles/EUInstall.exe";
/// Код ЄДРПОУ АТ «ІІТ» у сертифікаті, яким підписано інсталятор.
const KEP_PUBLISHER: &str = "22723472";

/// Команди інсталятора нашої програми.
const INSTALL_SCAN: &str = "--install-scan-module";
const INSTALL_KEP: &str = "--install-kep";
/// Далі - папка з файлами модуля.
const INSTALL_CONTEXT: &str = "--install-context-module";
const REGISTER: &str = "--register";
const REFRESH_ICONS: &str = "--refresh-icons";
const UNREGISTER: &str = "--unregister";

impl Module {
    fn title(self) -> &'static str {
        match self {
            Self::Scan => tr!("Модуль сканування (NAPS2)", "Scanning module (NAPS2)"),
            Self::Kep => tr!("Підпис КЕП («ІІТ Користувач ЦСК-1»)", "Electronic signature (“ІІТ Користувач ЦСК-1”)"),
            Self::Context => tr!("Пошук за змістом (модель MiniLM)", "Search by meaning (MiniLM model)"),
        }
    }

    fn about(self) -> &'static str {
        match self {
            Self::Scan => tr!("TWAIN, двостороннє сканування й мережеві сканери. Без модуля працюють сканери з драйвером WIA.", "TWAIN, two-sided scanning and network scanners. Without the module, scanners with a WIA driver work."),
            Self::Kep => tr!("Безкоштовна програма АТ «ІІТ» з бібліотекою для перевірки й накладання підпису.", "A free program by JSC “IIT” with a library for verifying and creating signatures."),
            Self::Context => tr!("Знаходить потрібне місце, навіть якщо в документі інші слова. Працює без інтернету.", "Finds the right place even if the document uses other words. Works without the internet."),
        }
    }

    fn button(self) -> String {
        match self {
            Self::Scan => trf!("Завантажити модуль ({} МБ)", "Download the module ({} MB)", naps2::SIZE_MB),
            Self::Kep => tr!("Завантажити й встановити (13 МБ)", "Download and install (13 MB)").into(),
            Self::Context => trf!("Завантажити модуль ({} МБ)", "Download the module ({} MB)", context::SIZE_MB),
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Scan => tr!("Завантажується з офіційної сторінки NAPS2 на GitHub, контрольна сума перевіряється.", "Downloaded from the official NAPS2 page on GitHub, the checksum is verified."),
            Self::Kep => {
                tr!("Завантажується з iit.com.ua, цифровий підпис АТ «ІІТ» перевіряється.\n\
                 Далі відкриється вікно встановлення від ІІТ: Windows попросить дозвіл адміністратора.", "Downloaded from iit.com.ua, the digital signature of JSC “IIT” is verified.\nThen the IIT installer opens: Windows will ask for administrator permission.")
            }
            Self::Context => tr!("Завантажується з huggingface.co і pypi.org, контрольні суми перевіряються. Документи нікуди не надсилаються.", "Downloaded from huggingface.co and pypi.org, the checksums are verified. Your documents are not sent anywhere."),
        }
    }

    fn is_installed(self) -> bool {
        match self {
            Self::Scan => naps2::find().is_some(),
            Self::Kep => client::is_available(),
            Self::Context => context::is_installed(),
        }
    }

    pub fn install(self, cancel: &AtomicBool, progress: impl FnMut(u64, u64)) -> Result<(), String> {
        match self {
            Self::Scan => naps2::install(cancel, progress),
            Self::Context => context::install(cancel, progress),
            Self::Kep => {
                let fail = |e: String| trf!("Не вдалося завантажити програму ІІТ: {e}.", "Could not download the IIT program: {e}.");
                let dir = env::temp_dir().join(format!("pdfws-kep-{}", std::process::id()));
                fs::create_dir_all(&dir).map_err(|e| fail(e.to_string()))?;
                let file = dir.join("EUInstall.exe");
                let result = download::file(KEP_URL, &file, None, cancel, progress).map_err(fail).and_then(|()| run_kep_installer(&file));
                let _ = fs::remove_dir_all(dir);
                result
            }
        }
    }
}

/// Запускає інсталятор ІІТ і чекає на нього.
fn run_kep_installer(file: &Path) -> Result<(), String> {
    // Поки файл відкрито без дозволу на запис, його не підмінять між перевіркою і запуском.
    const SHARE_READ: u32 = 1;
    let guard = File::options().read(true).share_mode(SHARE_READ).open(file).map_err(|e| trf!("Не вдалося відкрити інсталятор: {e}.", "Could not open the installer: {e}."))?;
    if publisher(file).as_deref() != Some(KEP_PUBLISHER) {
        return Err(tr!("Інсталятор не має чинного цифрового підпису АТ «ІІТ», тому його не запущено.", "The installer has no valid digital signature of JSC “IIT”, so it was not started.").into());
    }
    run_and_wait(file)?;
    drop(guard);
    if client::is_available() { Ok(()) } else { Err(tr!("Встановлення програми ІІТ не завершено.", "The installation of the IIT program was not finished.").into()) }
}

/// Код організації, чинним сертифікатом якої підписано файл. `None` - підпису немає або він недійсний.
fn publisher(file: &Path) -> Option<String> {
    let path = HSTRING::from(file);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let state = &raw mut data;
    // SAFETY: структури живуть до завершення перевірки, а дані про підпис читаються, доки їхній стан не закрито.
    unsafe {
        let trusted = WinVerifyTrust(HWND::default(), &mut action, state.cast::<c_void>()) == 0;
        let mut code = None;
        if trusted {
            let provider = WTHelperProvDataFromStateData((*state).hWVTStateData);
            let signer = if provider.is_null() { std::ptr::null_mut() } else { WTHelperGetProvSignerFromChain(provider, 0, false, 0) };
            let certificate = if signer.is_null() { std::ptr::null_mut() } else { WTHelperGetProvCertFromChain(signer, 0) };
            if let Some(certificate) = certificate.as_ref() {
                const SERIAL_NUMBER: windows::core::PCSTR = s!("2.5.4.5");
                let mut text = [0u16; 128];
                let length = CertGetNameStringW(
                    certificate.pCert,
                    CERT_NAME_ATTR_TYPE as _,
                    0,
                    Some(SERIAL_NUMBER.as_ptr().cast()),
                    Some(&mut text),
                );
                code = Some(String::from_utf16_lossy(&text[..(length as usize).saturating_sub(1)]));
            }
        }
        (*state).dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(HWND::default(), &mut action, state.cast::<c_void>());
        code
    }
}

fn run_and_wait(file: &Path) -> Result<(), String> {
    let path = HSTRING::from(file);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpFile: PCWSTR(path.as_ptr()),
        nShow: SW_SHOWNORMAL.0 as _,
        ..Default::default()
    };
    // SAFETY: шлях живе довше за виклик, дескриптор процесу закриваємо самі.
    unsafe {
        ShellExecuteExW(&mut info).map_err(|e| {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                tr!("Встановлення програми ІІТ скасовано.", "The installation of the IIT program was cancelled.").to_owned()
            } else {
                trf!("Не вдалося запустити інсталятор ІІТ: {}.", "Could not start the IIT installer: {}.", e.message())
            }
        })?;
        if !info.hProcess.is_invalid() {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = CloseHandle(info.hProcess);
        }
    }
    Ok(())
}

/// Виконує команду інсталятора без вікна. `None` - це звичайний запуск.
pub fn command(args: &[OsString]) -> Option<i32> {
    let (name, file) = (args.first()?.to_str()?, args.get(1).map(Path::new));
    let result = match (name, file) {
        (INSTALL_SCAN, Some(file)) => naps2::install_archive(file),
        (INSTALL_KEP, Some(file)) => run_kep_installer(file),
        (INSTALL_CONTEXT, Some(dir)) => context::install_files(dir),
        (REGISTER, _) => file_types::register(),
        (REFRESH_ICONS, _) => shortcuts::refresh_icons(),
        // Реєстрацію іншої копії програми не чіпаємо.
        (UNREGISTER, _) => {
            crate::pdf_engine::sandbox::forget();
            crate::kep_crypto::forget();
            if file_types::is_registered() { file_types::unregister() } else { Ok(()) }
        }
        _ => return None,
    };
    let log = config::user_dir().join("logs");
    if let Err(e) = &result
        && fs::create_dir_all(&log).is_ok()
    {
        let _ = fs::write(log.join("setup.log"), e);
    }
    Some(result.is_err().into())
}

struct Running {
    module: Module,
    done: u64,
    total: u64,
    cancel: Arc<AtomicBool>,
}

/// Стан модулів для вікон сканера й налаштувань.
#[derive(Default)]
pub struct Modules {
    installed: Vec<Module>,
    running: Vec<Running>,
    error: Option<(Module, String)>,
}

/// Прохання завантажити модуль.
pub type Order = (Module, Arc<AtomicBool>);

impl Modules {
    pub fn refresh(&mut self) {
        self.installed = Module::ALL.into_iter().filter(|m| m.is_installed()).collect();
    }

    pub fn has(&self, module: Module) -> bool {
        self.installed.contains(&module)
    }

    pub fn progress(&mut self, module: Module, done: u64, total: u64) {
        if let Some(r) = self.running.iter_mut().find(|r| r.module == module) {
            (r.done, r.total) = (done, total);
        }
    }

    pub fn finished(&mut self, module: Module, result: Result<(), String>) {
        self.running.retain(|r| r.module != module);
        self.error = result.err().map(|e| (module, e));
        self.refresh();
    }

    /// Рядок модуля: стан, кнопка або хід завантаження.
    pub fn show(&mut self, ui: &mut Ui, module: Module) -> Option<Order> {
        let mut order = None;
        if self.has(module) {
            ui.label(format!("✔ {}", module.title())).on_hover_text(module.about());
            return None;
        }
        ui.label(module.title());
        ui.label(RichText::new(module.about()).weak());
        ui.horizontal(|ui| match self.running.iter().find(|r| r.module == module) {
            // Далі працює чужий інсталятор: його скасовують у його ж вікні.
            Some(r) if module == Module::Kep && r.total > 0 && r.done >= r.total => {
                ui.spinner();
                ui.label(tr!("Завершіть встановлення у вікні ІІТ...", "Finish the installation in the IIT window..."));
            }
            Some(r) => {
                let share = if r.total > 0 { r.done as f32 / r.total as f32 } else { 0.0 };
                // Поруч має вміститися кнопка, зокрема й у вузькій панелі пошуку.
                let width = (ui.available_width() - 100.0).clamp(80.0, 260.0);
                ui.add(egui::ProgressBar::new(share).desired_width(width).show_percentage());
                if ui.button(tr!("Скасувати", "Cancel")).clicked() {
                    r.cancel.store(true, Ordering::Relaxed);
                }
            }
            None => {
                if ui.button(module.button()).on_hover_text(module.hint()).clicked() {
                    order = Some((module, Arc::new(AtomicBool::new(false))));
                }
            }
        });
        if let Some((module, cancel)) = &order {
            self.error = None;
            self.running.push(Running { module: *module, done: 0, total: 0, cancel: cancel.clone() });
        }
        if let Some((_, e)) = self.error.as_ref().filter(|(m, _)| *m == module) {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_installers_are_refused() {
        // Без підпису.
        let own = env::current_exe().unwrap();
        assert_eq!(publisher(&own), None);
        let error = run_kep_installer(&own).unwrap_err();
        assert!(error.contains("не запущено"), "{error}");
        // Невідомі та неповні команди - звичайний запуск.
        assert_eq!(command(&[]), None);
        assert_eq!(command(&["C:\\Лист.pdf".into()]), None);
        assert_eq!(command(&[INSTALL_KEP.into()]), None);
    }

    /// Перевірка на справжньому файлі: `PDFWS_IIT=EUInstall.exe`. Нічого не запускає.
    #[test]
    #[ignore = "потрібен інсталятор із сайту ІІТ"]
    fn real_installer_is_recognised() {
        let file = env::var_os("PDFWS_IIT").unwrap();
        assert_eq!(publisher(Path::new(&file)).as_deref(), Some(KEP_PUBLISHER));
        let mut bytes = fs::read(&file).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        let copy = env::temp_dir().join(format!("pdfws-iit-{}.exe", std::process::id()));
        fs::write(&copy, bytes).unwrap();
        let changed = publisher(&copy);
        fs::remove_file(copy).unwrap();
        assert_eq!(changed, None);
    }
}
