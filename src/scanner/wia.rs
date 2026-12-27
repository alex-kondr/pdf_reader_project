//! Запасний шлях без NAPS2: сканування через WIA самої Windows. Працює в окремому процесі
//! (`pdf_workstation.exe --wia ...`), бо драйвер може зависнути й не відповідати на скасування.

use super::{Profile, Shades, Source};
use crate::com::{ComError, Object, object, text};
use std::{
    env,
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};
use windows::{
    Win32::System::Com::{CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoInitializeEx},
    core::HRESULT,
};

/// Перший аргумент процесу-помічника.
pub const FLAG: &str = "--wia";

const SCANNER: i32 = 1;

/// Номери властивостей WIA.
mod id {
    pub const FEED: &str = "3088";
    pub const PAGES: &str = "3096";
    pub const INTENT: &str = "6146";
    pub const DPI: [&str; 2] = ["6147", "6148"];
    pub const START: [&str; 2] = ["6149", "6150"];
    pub const EXTENT: [&str; 2] = ["6151", "6152"];
}

const PAPER_EMPTY: HRESULT = HRESULT(0x8021_0003_u32 as i32);

pub fn list_command() -> std::io::Result<Command> {
    let mut c = Command::new(env::current_exe()?);
    c.args([FLAG, "list"]);
    Ok(c)
}

pub fn scan_command(profile: &Profile, dir: &Path) -> std::io::Result<Command> {
    let mut c = Command::new(env::current_exe()?);
    c.args([FLAG, "scan"]).arg(dir).arg(serde_json::to_string(profile)?);
    Ok(c)
}

/// Тіло процесу-помічника. Рядки такі самі, як у NAPS2.
pub fn work(args: &[OsString]) {
    // SAFETY: COM цього потоку живе до завершення процесу.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let arg = |i: usize| args.get(i).map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let result = match arg(0).as_str() {
        "list" => names().map(|names| names.iter().for_each(|n| say(n))),
        "scan" => match serde_json::from_str(&arg(2)) {
            Ok(profile) => return scan(&profile, &PathBuf::from(arg(1))).unwrap_or_else(|e| say(&explain(&e))),
            Err(e) => return say(&e.to_string()),
        },
        _ => return,
    };
    // Служба WIA вимкнена або сканерів немає: перелік просто порожній.
    let _ = result;
}

/// На відміну від `println!`, не панікує, якщо головний процес уже закрив канал.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

fn scanners() -> Result<Vec<(String, Object)>, ComError> {
    let manager = Object::create("WIA.DeviceManager", CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER)?;
    let infos = manager.get("DeviceInfos")?;
    let count = i32::try_from(&infos.value("Count")?)?;
    let mut out = Vec::new();
    for i in 1..=count {
        let info = infos.item(i)?;
        if i32::try_from(&info.value("Type")?)? == SCANNER {
            let name = info.get("Properties")?.item(text("Name"))?.value("Value")?;
            out.push((String::from_utf16_lossy(&windows::core::BSTR::try_from(&name)?), info));
        }
    }
    Ok(out)
}

fn names() -> Result<Vec<String>, ComError> {
    Ok(scanners()?.into_iter().map(|(name, _)| name).collect())
}

fn scan(profile: &Profile, dir: &Path) -> Result<(), ComError> {
    let Some((_, info)) = scanners()?.into_iter().find(|(name, _)| *name == profile.device) else {
        say(tr!("Сканер не знайдено. Перевірте, чи його ввімкнено.", "The scanner was not found. Check that it is turned on."));
        return Ok(());
    };
    let device = object(&info.call("Connect", vec![])?)?;
    let set = |target: &Object, property: &str, value: i32| target.get("Properties")?.item(text(property))?.set("Value", value);
    let fed = profile.source != Source::Glass;
    let feed = match profile.source {
        Source::Glass => 2,
        Source::Feeder => 1,
        Source::Duplex => 1 | 4,
    };
    // Сканер без автоподатчика не має цієї властивості - тоді помилка важлива лише для податчика.
    set(&device, id::FEED, feed).or_else(|e| if fed { Err(e) } else { Ok(()) })?;
    let _ = set(&device, id::PAGES, 1);
    let item = device.get("Items")?.item(1)?;
    let intent = match profile.shades {
        Shades::Color => 1,
        Shades::Gray => 2,
        Shades::BlackWhite => 4,
    };
    set(&item, id::INTENT, intent)?;
    for i in 0..2 {
        set(&item, id::DPI[i], profile.dpi as i32)?;
    }
    for (i, mm) in [210.0, 297.0].into_iter().enumerate() {
        // Трохи менше скло теж годиться: тоді лишаються межі самого пристрою.
        let _ = set(&item, id::START[i], 0);
        let _ = set(&item, id::EXTENT[i], (mm * f64::from(profile.dpi) / 25.4) as i32);
    }
    say("Starting scan 1 of 1...");
    for page in 1.. {
        let image = match item.call("Transfer", vec![]) {
            Ok(image) => object(&image)?,
            Err(e) if e.code == PAPER_EMPTY && page > 1 => break,
            Err(e) => return Err(e),
        };
        image.call("SaveFile", vec![text(&dir.join(format!("{page:05}.bmp")).to_string_lossy())])?;
        say(&format!("Scanned page {page}."));
        if !fed {
            break;
        }
    }
    Ok(())
}

fn explain(e: &ComError) -> String {
    match e.code.0 as u32 {
        0x8021_0002 => tr!("Папір застряг у сканері.", "Paper is jammed in the scanner.").into(),
        0x8021_0003 => tr!("В автоподатчику немає паперу.", "There is no paper in the feeder.").into(),
        0x8021_0004 => tr!("Папір подано неправильно.", "The paper is fed incorrectly.").into(),
        0x8021_0005 | 0x8021_0015 => tr!("Сканер вимкнено або не під'єднано.", "The scanner is turned off or not connected.").into(),
        0x8021_0006 => tr!("Сканер зайнятий.", "The scanner is busy.").into(),
        0x8021_0007 => tr!("Сканер ще прогрівається. Спробуйте за хвилину.", "The scanner is still warming up. Try again in a minute.").into(),
        0x8021_0008 => tr!("Сканер потребує уваги: перевірте його дисплей.", "The scanner needs attention: check its display.").into(),
        0x8021_0016 => tr!("Відкрито кришку сканера.", "The scanner cover is open.").into(),
        _ => trf!("Сканер повідомив про помилку: {e}", "The scanner reported an error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Служба WIA є в кожній Windows; сканерів може не бути.
    #[test]
    fn scanners_are_listed() {
        // SAFETY: COM потоку тесту.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        names().unwrap();
        let profile = Profile { device: "немає такого".into(), ..Profile::default() };
        scan(&profile, Path::new(".")).unwrap();
    }
}
