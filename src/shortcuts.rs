//! Значок на ярликах програми після оновлення.
//!
//! Windows пам'ятає значок за шляхом до файлу й номером у ньому. Оновлення підміняє програму за тим самим
//! шляхом, і ярлик далі показує стару картинку; сповіщення оболонці й перезапис ярлика цього не змінюють.
//! Тому номер значка рахує `build.rs` із самої картинки, а програма вписує його у свої ярлики.

use crate::{config::real_path, file_types};
use std::{
    fs,
    path::{Path, PathBuf},
    thread,
};
use windows::{
    Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, STGM_READ,
        },
        UI::Shell::{
            FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_QuickLaunch, IShellLinkW, KF_FLAG_DEFAULT, SHCNE_UPDATEITEM, SHCNF_PATHW,
            SHChangeNotify, SHGetKnownFolderPath, ShellLink,
        },
    },
    core::{HSTRING, Interface, Result},
};

/// Номер ресурсу зі значком у `pdf_workstation.exe`.
const ICON_ID: &str = env!("ICON_ID");

/// Номер значка так, як його записують у ярликах і реєстрі: від'ємний - це номер ресурсу, а не порядковий.
pub fn icon_index() -> i32 {
    -ICON_ID.parse::<i32>().expect("номер значка пише build.rs")
}

/// Робочий стіл, меню «Пуск» і закріплене на панелі завдань.
fn folders() -> Vec<PathBuf> {
    let known = |id| {
        // SAFETY: рядок виділяє Windows, звільняємо його після копіювання.
        unsafe {
            let path = SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, None).ok()?;
            let text = path.to_string().ok();
            CoTaskMemFree(Some(path.0.cast()));
            text.map(PathBuf::from)
        }
    };
    let pinned = known(FOLDERID_QuickLaunch).map(|p| p.join("User Pinned").join("TaskBar"));
    [known(FOLDERID_Desktop), known(FOLDERID_Programs), pinned].into_iter().flatten().collect()
}

fn text(buffer: &[u16]) -> String {
    String::from_utf16_lossy(buffer.split(|c| *c == 0).next().unwrap_or_default())
}

/// Вписує в ярлик номер теперішнього значка. Чужі ярлики й ті, для яких користувач вибрав власний значок, не чіпає.
fn refresh(link: &Path, exe: &str, index: i32) -> Result<bool> {
    let path = HSTRING::from(link);
    // До чужих файлів не звертаємося: ярлик може вести на вимкнений мережевий диск.
    let name = |p: &str| Path::new(p).file_name().map(|n| n.to_string_lossy().to_lowercase());
    let same = |other: &str| name(other) == name(exe) && real_path(Path::new(other)) == real_path(Path::new(exe));
    // SAFETY: COM потоку ініціалізовано, буфери й рядки живуть до кінця викликів.
    unsafe {
        let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let file: IPersistFile = shell.cast()?;
        file.Load(&path, STGM_READ)?;
        let (mut target, mut icon, mut now) = ([0u16; 1024], [0u16; 1024], 0);
        shell.GetPath(&mut target, std::ptr::null_mut(), 0)?;
        if !same(&text(&target)) {
            return Ok(false);
        }
        shell.GetIconLocation(&mut icon, &mut now)?;
        let icon = text(&icon);
        if !icon.is_empty() && (!same(&icon) || now == index) {
            return Ok(false);
        }
        shell.SetIconLocation(&HSTRING::from(exe), index)?;
        file.Save(&path, true)?;
        SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW, Some(path.as_ptr().cast()), None);
    }
    Ok(true)
}

fn refresh_in(folders: &[PathBuf], exe: &str, index: i32) -> usize {
    let links = folders.iter().filter_map(|f| fs::read_dir(f).ok()).flatten().flatten().map(|e| e.path());
    links
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")))
        .filter(|p| refresh(p, exe, index).unwrap_or(false))
        .count()
}

/// Оновлює значок на ярликах і документах саме цієї копії програми.
pub fn refresh_icons() -> std::result::Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // SAFETY: повторна ініціалізація в тому самому потоці безпечна.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    refresh_in(&folders(), &exe.to_string_lossy(), icon_index());
    file_types::refresh_icon(&exe)
}

/// Те саме під час запуску, не затримуючи вікна. Збій означає лише старий значок.
pub fn refresh_icons_in_background() {
    thread::spawn(|| {
        let _ = refresh_icons();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::ExtractIconExW;

    fn link(path: &Path, target: &Path, icon: Option<(&Path, i32)>) {
        unsafe {
            let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            shell.SetPath(&HSTRING::from(target)).unwrap();
            shell.SetArguments(windows::core::w!("--own")).unwrap();
            if let Some((file, index)) = icon {
                shell.SetIconLocation(&HSTRING::from(file), index).unwrap();
            }
            shell.cast::<IPersistFile>().unwrap().Save(&HSTRING::from(path), true).unwrap();
        }
    }

    /// Файл значка, його номер і аргументи.
    fn read(path: &Path) -> (String, i32, String) {
        let (mut icon, mut arguments, mut index) = ([0u16; 1024], [0u16; 1024], 0);
        unsafe {
            let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            shell.cast::<IPersistFile>().unwrap().Load(&HSTRING::from(path), STGM_READ).unwrap();
            shell.GetIconLocation(&mut icon, &mut index).unwrap();
            shell.GetArguments(&mut arguments).unwrap();
        }
        (text(&icon), index, text(&arguments))
    }

    #[test]
    fn only_own_shortcuts_get_the_new_icon() {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let dir = std::env::temp_dir().join(format!("pdfws ярлики {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let [exe, other, picture] = ["pdf_workstation.exe", "інша.exe", "власний.ico"].map(|n| dir.join(n));
        for file in [&exe, &other, &picture] {
            fs::write(file, "").unwrap();
        }
        let [plain, old, own, foreign] = ["звичайний.lnk", "старий.LNK", "власний.lnk", "чужий.lnk"].map(|n| dir.join(n));
        link(&plain, &exe, None);
        link(&old, &exe, Some((&exe, -7)));
        link(&own, &exe, Some((&picture, 0)));
        link(&foreign, &other, None);
        fs::write(dir.join("зіпсований.lnk"), "не ярлик").unwrap();

        let name = exe.to_string_lossy().to_uppercase();
        let folders = [dir.clone(), dir.join("немає")];
        assert_eq!(refresh_in(&folders, &name, -42), 2);
        for path in [&plain, &old] {
            let (icon, index, arguments) = read(path);
            assert_eq!((real_path(Path::new(&icon)), index, arguments.as_str()), (real_path(&exe), -42, "--own"));
        }
        assert_eq!(real_path(Path::new(&read(&own).0)), real_path(&picture));
        assert_eq!(read(&foreign).0, "");
        assert_eq!(refresh_in(&folders, &name, -42), 0, "удруге писати нічого");
        assert_eq!(refresh_in(&folders, &name, -43), 2, "наступна зміна значка");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn program_has_the_icon_under_its_number() {
        let exe = HSTRING::from(std::env::current_exe().unwrap().as_path());
        let mut icon = Default::default();
        let count = unsafe { ExtractIconExW(&exe, icon_index(), Some(&mut icon), None, 1) };
        assert!(count >= 1 && !icon.is_invalid(), "{count}");
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyIcon(icon) };
    }
}
