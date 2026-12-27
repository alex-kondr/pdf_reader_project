//! Модуль сканування NAPS2 (<https://www.naps2.com>, GPL-2.0): окрема програма з драйверами TWAIN, WIA та eSCL.
//! У дистрибутив не входить: 67 МБ завантажуються з офіційного сайту, коли користувач цього попросить.

use super::{Driver, Profile, Shades, Source};
use crate::{config, download};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

const VERSION: &str = "8.6.1";
const URL: &str = "https://github.com/cyanfish/naps2/releases/download/v8.6.1/naps2-8.6.1-win-x64.zip";
/// Сума з офіційного релізу. Змінюється разом із версією.
const SHA256: &str = "62edd2b2a833dc097a0c8395de37757702ed19be2ade95921749a804a68927ae";
const EXE: &str = "NAPS2.Console.exe";
pub const SIZE_MB: u32 = 67;

/// Замінює модуль у тестах.
const TEST_EXE_ENV: &str = "PDF_WORKSTATION_NAPS2";

fn folder(user: &Path) -> PathBuf {
    user.join("scan_worker").join(format!("naps2-{VERSION}"))
}

/// Наша копія, портативна поруч із програмою або встановлена користувачем.
pub fn find() -> Option<PathBuf> {
    if let Some(path) = env::var_os(TEST_EXE_ENV) {
        return Some(path.into()).filter(|p: &PathBuf| p.is_file());
    }
    let beside = config::exe_dir().map(|d| d.join("scan_worker/App"));
    let installed = env::var_os("ProgramFiles").map(|d| Path::new(&d).join("NAPS2"));
    [Some(folder(&config::user_dir()).join("App")), beside, installed]
        .into_iter()
        .flatten()
        // Версії до 7 не мають ані папки `lib`, ані потрібних параметрів.
        .filter(|d| d.join("lib").is_dir())
        .map(|d| d.join(EXE))
        .find(|p| p.is_file())
}

pub fn install(cancel: &AtomicBool, progress: impl FnMut(u64, u64)) -> Result<(), String> {
    install_from(URL, SHA256, &folder(&config::user_dir()), cancel, progress)
}

/// Встановлює модуль з уже завантаженого архіву.
pub fn install_archive(archive: &Path) -> Result<(), String> {
    if !download::matches(archive, SHA256).map_err(fail)? {
        return Err(fail(tr!("контрольна сума архіву не збігається", "the archive checksum does not match").into()));
    }
    unpack(archive, &folder(&config::user_dir())).map_err(fail)
}

fn fail(e: String) -> String {
    trf!("Не вдалося встановити модуль сканування: {e}.", "Could not install the scanning module: {e}.")
}

fn install_from(url: &str, sha256: &str, target: &Path, cancel: &AtomicBool, progress: impl FnMut(u64, u64)) -> Result<(), String> {
    let parent = target.parent().ok_or(tr!("неправильна папка", "invalid folder"))?;
    fs::create_dir_all(parent).map_err(|e| fail(e.to_string()))?;
    let archive = parent.join(format!("{}.zip.tmp", std::process::id()));
    let done = download::file(url, &archive, Some(sha256), cancel, progress).and_then(|()| unpack(&archive, target));
    let _ = fs::remove_file(archive);
    done.map_err(fail)
}

fn unpack(archive: &Path, target: &Path) -> Result<(), String> {
    let staging = target.with_file_name(format!("{}.tmp", std::process::id()));
    let done = download::unzip(archive, &staging, |name| name.starts_with("App")).and_then(|()| {
        // Недокачана чи пошкоджена копія ніколи не опиняється на робочому місці.
        let _ = fs::remove_dir_all(target);
        fs::rename(&staging, target).map_err(|e| e.to_string())
    });
    let _ = fs::remove_dir_all(staging);
    done
}

fn driver(driver: Driver) -> &'static str {
    match driver {
        Driver::Wia => "wia",
        Driver::Twain => "twain",
        Driver::Escl => "escl",
    }
}

pub fn list_command(exe: &Path, which: Driver) -> Command {
    let mut c = Command::new(exe);
    c.args(["--listdevices", "--driver", driver(which)]);
    c
}

pub fn scan_command(exe: &Path, profile: &Profile, dir: &Path) -> Command {
    let (color, extension) = match profile.shades {
        Shades::Color => ("color", "jpg"),
        Shades::Gray => ("gray", "jpg"),
        // JPEG розмив би чорно-білі літери.
        Shades::BlackWhite => ("bw", "png"),
    };
    let source = match profile.source {
        Source::Glass => "glass",
        Source::Feeder => "feeder",
        Source::Duplex => "duplex",
    };
    // Мережеві сканери показано разом з адресою, а вона може змінитися.
    let device = match profile.device.rsplit_once(" (") {
        Some((name, _)) if profile.driver == Driver::Escl => name,
        _ => &profile.device,
    };
    let mut c = Command::new(exe);
    c.args(["--noprofile", "--verbose", "--pagesize", "a4", "--jpegquality", "85"])
        .args(["--driver", driver(profile.driver), "--device", device])
        .args(["--source", source, "--bitdepth", color, "--dpi", &profile.dpi.to_string(), "--output"])
        .arg(dir.join(format!("$(nnnnn).{extension}")));
    c
}

/// Що означає рядок виводу під час сканування.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// Пристрій знайдено, сканування почалося.
    Started,
    Page(usize),
    Other,
    Error(String),
}

/// Хід роботи NAPS2 завжди пише англійською, а помилки пристроїв - мовою Windows.
pub fn parse(line: &str) -> Line {
    const PROGRESS: [&str; 6] = ["Beginning scan", "Exporting", "Finished saving", "Successfully saved", "No scanned pages", "Stopping scan"];
    if line.starts_with("Starting scan") {
        return Line::Started;
    }
    if let Some(page) = line.strip_prefix("Scanned page ").and_then(|n| n.trim_end_matches('.').parse().ok()) {
        return Line::Page(page);
    }
    if PROGRESS.iter().any(|p| line.starts_with(p)) || line.ends_with("page(s) scanned.") {
        return Line::Other;
    }
    Line::Error(line.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn output_lines_are_understood() {
        assert_eq!(parse("Starting scan 1 of 1..."), Line::Started);
        assert_eq!(parse("Scanned page 12."), Line::Page(12));
        for line in ["Beginning scan...", "12 page(s) scanned.", "Exporting image 3 of 12...", "No scanned pages to export."] {
            assert_eq!(parse(line), Line::Other, "{line}");
        }
        assert_eq!(parse("Не вдалося знайти вибраний сканер."), Line::Error("Не вдалося знайти вибраний сканер.".into()));
    }

    #[test]
    fn network_address_is_not_part_of_the_name() {
        let mut profile = Profile { driver: Driver::Escl, device: "Canon (USB) MF1440 (192.168.0.7)".into(), ..Profile::default() };
        let device = |p: &Profile| {
            let c = scan_command(Path::new("x"), p, Path::new("d"));
            let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            args[args.iter().position(|a| a == "--device").unwrap() + 1].clone()
        };
        assert_eq!(device(&profile), "Canon (USB) MF1440");
        profile.driver = Driver::Twain;
        assert_eq!(device(&profile), profile.device);
    }

    /// Віддає один файл по HTTP стільки разів, скільки сказано.
    pub fn serve(body: Vec<u8>, times: usize) -> String {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file.zip", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in server.incoming().take(times) {
                let mut stream = stream.unwrap();
                let mut request = [0; 2048];
                let _ = std::io::Read::read(&mut stream, &mut request);
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&body);
            }
        });
        url
    }

    #[test]
    fn module_is_installed_only_when_intact() {
        use sha2::{Digest, Sha256};
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for name in ["App\\NAPS2.Console.exe", "App\\lib\\a.dll", "Data\\x.xml"] {
            zip.start_file(name, options).unwrap();
            zip.write_all(name.as_bytes()).unwrap();
        }
        let body = zip.finish().unwrap().into_inner();
        let sum: String = Sha256::digest(&body).iter().map(|b| format!("{b:02X}")).collect();
        let root = env::temp_dir().join(format!("pdfws-naps2-{}", std::process::id()));
        let target = folder(&root);
        let url = serve(body, 3);
        let go = AtomicBool::new(false);

        let error = install_from(&url, &"0".repeat(64), &target, &go, |_, _| {}).unwrap_err();
        assert!(error.contains("контрольна сума") && !target.exists(), "{error}");
        assert!(install_from(&url, &sum, &target, &AtomicBool::new(true), |_, _| {}).unwrap_err().contains("скасовано"));
        let mut last = (0, 0);
        install_from(&url, &sum, &target, &go, |done, total| last = (done, total)).unwrap();
        assert!(last.0 > 0 && last.0 == last.1);
        assert!(target.join("App").join(EXE).is_file() && target.join("App/lib/a.dll").is_file() && !target.join("Data").exists());
        // Тимчасового сміття не лишилося.
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
