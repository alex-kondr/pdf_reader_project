//! Сканування: перелік пристроїв, профілі й готовий PDF зі сканованих аркушів.

pub mod blank_filter;
pub mod naps2;
pub mod panel;
mod process;
pub mod wia;

use crate::page_editor::{converters, images};
use naps2::Line;
use process::{Encoding, End, run};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Driver {
    #[default]
    Twain,
    Wia,
    /// Мережевий сканер без драйвера (AirScan).
    Escl,
}

impl Driver {
    pub fn label(self) -> &'static str {
        match self {
            Self::Twain => "TWAIN",
            Self::Wia => "WIA",
            Self::Escl => tr!("мережа", "network"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    #[default]
    Glass,
    Feeder,
    Duplex,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shades {
    #[default]
    Color,
    Gray,
    BlackWhite,
}

/// Куди додати відскановані сторінки.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Place {
    #[default]
    End,
    AfterCurrent,
    NewDocument,
}

/// Кнопка швидкого сканування.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Власна назва; порожньо - за назвою сканера.
    pub label: String,
    pub driver: Driver,
    /// Порожньо - ще не вибрано.
    pub device: String,
    pub source: Source,
    pub dpi: u32,
    pub shades: Shades,
    pub skip_blank: bool,
    pub place: Place,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            label: String::new(),
            driver: Driver::default(),
            device: String::new(),
            source: Source::Glass,
            dpi: 300,
            shades: Shades::Color,
            skip_blank: false,
            place: Place::End,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanSettings {
    pub profiles: Vec<Profile>,
    /// Сторінка порожня, якщо темного на ній менше, ніж стільки відсотків.
    pub blank_limit: f32,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self { profiles: vec![Profile::default()], blank_limit: 0.35 }
    }
}

impl Profile {
    /// Назва пристрою без адреси в мережі; задовга скорочується.
    fn device_title(&self) -> String {
        const LIMIT: usize = 28;
        let mut name = self.device.trim();
        if let Some((start, address)) = name.strip_suffix(')').and_then(|n| n.rsplit_once(" ("))
            && self.driver == Driver::Escl
            && address.contains(['.', ':'])
        {
            name = start;
        }
        if name.is_empty() {
            tr!("Сканер", "Scanner").into()
        } else if name.chars().count() > LIMIT {
            let short: String = name.chars().take(LIMIT - 1).collect();
            format!("{}…", short.trim_end())
        } else {
            name.into()
        }
    }
}

/// Написи на кнопках. Однакові автоматичні назви доповнюються джерелом, а якщо й воно те саме - номером.
pub fn titles(profiles: &[Profile]) -> Vec<String> {
    let own = |p: &Profile| Some(p.label.trim().to_owned()).filter(|l| !l.is_empty());
    let mut titles: Vec<String> = profiles.iter().map(|p| own(p).unwrap_or_else(|| p.device_title())).collect();
    let repeated = |titles: &[String], i: usize| titles.iter().filter(|t| **t == titles[i]).count() > 1;
    let plain = titles.clone();
    for (i, p) in profiles.iter().enumerate().filter(|(_, p)| own(p).is_none()) {
        if repeated(&plain, i) {
            titles[i] += match p.source {
                Source::Glass => tr!(" (скло)", " (glass)"),
                Source::Feeder => tr!(" (податчик)", " (feeder)"),
                Source::Duplex => tr!(" (двостороннє)", " (two-sided)"),
            };
        }
    }
    let sourced = titles.clone();
    for i in (0..profiles.len()).filter(|i| own(&profiles[*i]).is_none()) {
        let before = sourced[..i].iter().filter(|t| **t == sourced[i]).count();
        if before > 0 {
            titles[i] += &format!(" {}", before + 1);
        }
    }
    titles
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub driver: Driver,
    pub name: String,
}

/// Опитує драйвери. Мережу питаємо окремо: Windows може показати запит брандмауера.
pub fn devices(driver: Driver, cancel: &AtomicBool) -> Result<Vec<Device>, String> {
    // Мережевий пошук сам не закінчується, а драйвери TWAIN бувають повільними.
    let limit = Duration::from_secs(if driver == Driver::Escl { 8 } else { 40 });
    let (mut command, encoding) = match (naps2::find(), driver) {
        (Some(exe), _) => (naps2::list_command(&exe, driver), Encoding::Oem),
        (None, Driver::Wia) => (wia::list_command().map_err(|e| e.to_string())?, Encoding::Utf8),
        (None, _) => return Ok(Vec::new()),
    };
    let mut names = BTreeSet::new();
    let end = run(&mut command, encoding, cancel, || Some(limit), |line| {
        names.insert(line);
    })?;
    if end == End::TimedOut && driver != Driver::Escl {
        return Err(trf!("Драйвер {} не відповідає.", "The {} driver is not responding.", driver.label()));
    }
    Ok(names.into_iter().map(|name| Device { driver, name }).collect())
}

/// Відскановані аркуші.
#[derive(Debug)]
pub struct Scan {
    /// Тимчасовий PDF з усіма сторінками, зокрема порожніми.
    pub pdf: PathBuf,
    pub blank: BTreeSet<usize>,
    /// Сканування обірвалося, але ці сторінки вже є.
    pub error: Option<String>,
}

/// Папка для зображень, яка зникає сама.
struct Folder(PathBuf);

impl Folder {
    fn new() -> std::io::Result<Self> {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let name = format!("scan-{}-{}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(crate::branding::APP_DATA_DIR).join(name);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Сканує за профілем. `progress` отримує кількість готових сторінок. `Ok(None)` - скасовано.
pub fn scan(profile: &Profile, blank_limit: f32, cancel: &AtomicBool, progress: impl FnMut(usize)) -> Result<Option<Scan>, String> {
    scan_with(naps2::find(), profile, blank_limit, cancel, progress)
}

fn scan_with(
    module: Option<PathBuf>,
    profile: &Profile,
    blank_limit: f32,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize),
) -> Result<Option<Scan>, String> {
    let folder = Folder::new().map_err(|e| trf!("Не вдалося створити тимчасову папку: {e}", "Could not create a temporary folder: {e}"))?;
    let (mut command, encoding) = match (module, profile.driver) {
        (Some(exe), _) => (naps2::scan_command(&exe, profile, &folder.0), Encoding::Oem),
        (None, Driver::Wia) => (wia::scan_command(profile, &folder.0).map_err(|e| e.to_string())?, Encoding::Utf8),
        (None, _) => return Err(tr!("Для цього сканера потрібен модуль сканування. Завантажте його у вікні налаштування сканерів.", "This scanner needs the scanning module. Download it in the scanner settings window.").into()),
    };
    // Доки пристрій не знайдено, чекаємо недовго; далі - скільки треба для всієї пачки.
    let started = AtomicBool::new(false);
    let limit = || (!started.load(Ordering::Relaxed)).then_some(Duration::from_secs(60));
    let mut errors = Vec::new();
    let end = run(&mut command, encoding, cancel, limit, |line| match naps2::parse(&line) {
        Line::Started => started.store(true, Ordering::Relaxed),
        Line::Page(n) => progress(n),
        Line::Other => {}
        Line::Error(e) => errors.push(e),
    })?;
    match end {
        End::Cancelled => return Ok(None),
        End::TimedOut => return Err(tr!("Сканер не відповідає. Перевірте, чи його ввімкнено й під'єднано.", "The scanner is not responding. Check that it is turned on and connected.").into()),
        End::Exited => {}
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&folder.0).map_err(|e| e.to_string())?.flatten().map(|e| e.path()).collect();
    files.sort();
    let error = (!errors.is_empty()).then(|| errors.join(" "));
    if files.is_empty() {
        return Err(error.unwrap_or_else(|| tr!("Сканер не передав жодної сторінки.", "The scanner did not send any pages.").into()));
    }
    // SAFETY: COM цього потоку; повторна ініціалізація нешкідлива.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let pdf = converters::temp_pdf().map_err(|e| trf!("Не вдалося створити тимчасовий файл: {e}", "Could not create a temporary file: {e}"))?;
    let mut blank = BTreeSet::new();
    let result = images::scans_to_pdf(&files, &pdf, profile.dpi as f32, |i, gray, width, dpi| {
        if profile.skip_blank && blank_filter::is_blank(gray, width, dpi, blank_limit) {
            blank.insert(i);
        }
    });
    if let Err(e) = result {
        let _ = fs::remove_file(&pdf);
        return Err(trf!("Не вдалося зібрати PDF зі сканів: {e}", "Could not make a PDF from the scans: {e}"));
    }
    Ok(Some(Scan { pdf, blank, error }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{Engine, EngineEvent, Input, PDFIUM_TESTS};
    use std::sync::mpsc::channel;

    const W: u16 = 827;
    const H: u16 = 1169;

    /// Аркуш А4 на 100 DPI: з текстом або порожній.
    fn sheet(text: bool) -> Vec<u8> {
        let mut pixels = vec![238; usize::from(W) * usize::from(H)];
        for i in 0..if text { 900 } else { 0 } {
            let (x, y) = (100 + i % 60 * 10, 150 + i / 60 * 30);
            for dy in 0..9 {
                pixels[(y + dy) * usize::from(W) + x..][..3].fill(30);
            }
        }
        let mut jpeg = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 90);
        encoder.set_density(jpeg_encoder::Density::Inch { x: 100, y: 100 });
        encoder.encode(&pixels, W, H, jpeg_encoder::ColorType::Luma).unwrap();
        jpeg
    }

    /// Замість NAPS2: копіює готові аркуші й пише такий самий хід роботи.
    fn module(dir: &std::path::Path, script: &str) -> PathBuf {
        let path = dir.join("module.cmd");
        let find = "@echo off\r\nset \"me=%~dp0\"\r\n:next\r\nif \"%~1\"==\"--output\" goto go\r\nshift\r\ngoto next\r\n:go\r\nset \"out=%~dp2\"\r\n";
        fs::write(&path, format!("{find}{}\r\n", script.replace('\n', "\r\n"))).unwrap();
        path
    }

    #[test]
    fn buttons_are_named_after_scanners() {
        let button = |device: &str, source| Profile { device: device.into(), source, ..Profile::default() };
        let glass = |device: &str| button(device, Source::Glass);
        assert_eq!(titles(&ScanSettings::default().profiles), ["Сканер"]);
        assert_eq!(titles(&[glass("Canon MF1440"), glass("EPSON L3100 Series")]), ["Canon MF1440", "EPSON L3100 Series"]);
        let same = [glass("Canon"), button("Canon", Source::Duplex), button("Canon", Source::Duplex)];
        assert_eq!(titles(&same), ["Canon (скло)", "Canon (двостороннє)", "Canon (двостороннє) 2"]);
        // Власну назву не змінюємо.
        let own = Profile { label: " Накази ".into(), ..glass("Canon") };
        assert_eq!(titles(&[own, glass("Canon")]), ["Накази", "Canon"]);
        let network = Profile { driver: Driver::Escl, ..glass("Brother DCP (192.168.0.7)") };
        assert_eq!(titles(&[network, glass("HP (USB)")]), ["Brother DCP", "HP (USB)"]);
        let long = titles(&[glass("Дуже довга назва багатофункціонального пристрою")]);
        assert!(long[0].chars().count() <= 28 && long[0].ends_with('…'), "{long:?}");
    }

    #[test]
    fn scanned_sheets_become_a_pdf() {
        let dir = std::env::temp_dir().join(format!("pdfws-scan-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (i, text) in [true, false, true, false].into_iter().enumerate() {
            fs::write(dir.join(format!("0000{}.jpg", i + 1)), sheet(text)).unwrap();
        }
        let profile = Profile { device: "x".into(), skip_blank: true, ..Profile::default() };
        let go = AtomicBool::new(false);
        let body = "echo Beginning scan...\necho Starting scan 1 of 1...\necho Scanned page 4.\ncopy \"%me%*.jpg\" \"%out%\" >nul\necho Paper jam";
        let mut pages = 0;
        let scan = scan_with(Some(module(&dir, body)), &profile, 0.35, &go, |n| pages = n).unwrap().unwrap();
        // Сторінки, відскановані до збою, не губляться.
        assert_eq!((pages, scan.error.as_deref()), (4, Some("Paper jam")));
        assert_eq!(scan.blank, BTreeSet::from([1, 3]));

        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, events) = channel();
        let engine = Engine::start(concat!(env!("CARGO_MANIFEST_DIR"), "/libs/pdfium.dll").into(), move |e| drop(tx.send(e)));
        engine.open("d".into(), Input { path: scan.pdf.clone(), temporary: true }, None);
        let EngineEvent::Opened { info, .. } = events.recv().unwrap() else { panic!("скан не відкрився") };
        assert!(info.sizes.len() == 4 && info.sizes.iter().all(|s| (s[0] - 595.0).abs() < 1.5 && (s[1] - 842.0).abs() < 1.5), "{:?}", info.sizes);
        engine.close("d".into());
        while !matches!(events.recv().unwrap(), EngineEvent::Closed { .. }) {}

        let empty = scan_with(Some(module(&dir, "echo Paper is out")), &profile, 0.35, &go, |_| {});
        assert_eq!(empty.unwrap_err(), "Paper is out");
        let waiting = "echo Starting scan 1 of 1...\necho Scanned page 1.\nping -n 20 127.0.0.1 >nul";
        let cancelled = scan_with(Some(module(&dir, waiting)), &profile, 0.35, &go, |_| go.store(true, Ordering::Relaxed));
        assert!(cancelled.unwrap().is_none());
        // Без модуля TWAIN недоступний, і про це сказано прямо.
        assert!(scan_with(None, &profile, 0.35, &AtomicBool::new(false), |_| {}).unwrap_err().contains("модуль сканування"));
        fs::remove_dir_all(dir).unwrap();
    }
}
