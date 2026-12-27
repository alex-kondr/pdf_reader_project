//! Фонове оновлення з GitHub Releases: перевірка, завантаження, підміна файлів, повернення вкладок.
//!
//! `<user_dir>/updates/`: `staging` - завантажується, `ready` - перевірено й розпаковано,
//! `applied` - уже встановлено, старі файли поруч із програмою ще треба прибрати.

use crate::{branding, config, download, ipc_server, viewer::Spot};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::AtomicBool,
        mpsc::{RecvTimeoutError, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// Аргумент запуску нової версії: повернути документи з `restore_session.json`.
/// Після `=` - номер процесу попередньої версії (до 0.1.3 його не було).
pub const RESTORED_FLAG: &str = "--restored-after-update";
/// Адреса локального сервера з релізом (для тестів).
const URL_ENV: &str = "PDF_WORKSTATION_UPDATE_URL";
const LOCAL: &str = "http://127.0.0.1:";

const FIRST_CHECK: Duration = Duration::from_secs(5);
const PERIOD: Duration = Duration::from_secs(6 * 3600);
/// Коли завантаженням зайнятий інший процес програми.
const BUSY: Duration = Duration::from_secs(60);

const PROGRAM: &str = "pdf_workstation.exe";
const MARKER: &str = "ready.json";
const SESSION: &str = "restore_session.json";
const OLD: &str = ".update-old";
const NEW: &str = ".update-new";

/// Завантажена й перевірена версія.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ready {
    pub version: String,
    pub notes: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    Checking,
    Downloading { version: String, percent: u64 },
    Ready(Ready),
    /// Новіших версій немає.
    Latest,
    Failed(String),
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    /// Шлях і номер сторінки, з нуля.
    pub documents: Vec<(PathBuf, usize)>,
    pub active: usize,
    /// Чому оновлення не встановилося. Пишуть лише версії до 0.1.3.
    pub error: Option<String>,
    /// Масштаб і місце на сторінці для кожного з `documents`.
    pub spots: Vec<Option<Spot>>,
    /// Лівий верхній кут і розмір вікна в пікселях; `None` - розгорнуте на весь екран.
    pub window: Option<[i32; 4]>,
    /// Було відкрито «Налаштування».
    pub settings: bool,
}

impl Session {
    /// Збережений сеанс повертається лише один раз.
    pub fn take() -> Self {
        let path = config::user_dir().join(SESSION);
        let session = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let _ = fs::remove_file(path);
        session
    }

    fn save(&self) -> io::Result<()> {
        fs::write(config::user_dir().join(SESSION), serde_json::to_string(self)?)
    }
}

/// Журнал оновлень: вікна в цей час немає, і побачити збій інакше ніде.
fn log(text: &str) {
    let dir = config::user_dir().join("logs");
    let path = dir.join("update.log");
    let _ = fs::create_dir_all(&dir);
    let fresh = fs::metadata(&path).is_ok_and(|m| m.len() > 64 << 10);
    if let Ok(mut file) = OpenOptions::new().create(true).write(true).append(!fresh).truncate(fresh).open(path) {
        let _ = writeln!(file, "{} [{}] {}: {text}", ipc_server::now_ms(), std::process::id(), branding::VERSION);
    }
}

/// Для нового процесу після оновлення: чекає, доки попередній зникне й віддасть свої документи та канал.
/// Питати його, чи вікно вже є, не можна: він відповість «так» і завершиться.
pub fn wait_for_previous<T>(flag: &str, take_over: impl Fn() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    if let Some(pid) = flag.split_once('=').and_then(|(_, pid)| pid.parse().ok()) {
        ipc_server::wait_exit(pid);
    }
    let lock = loop {
        match take_over() {
            None if start.elapsed() < Duration::from_secs(10) => thread::sleep(Duration::from_millis(10)),
            result => break result,
        }
    };
    log(&format!("запущено після оновлення, чекали {} мс, канал {}", start.elapsed().as_millis(), if lock.is_some() { "наш" } else { "зайнято" }));
    lock
}

/// Спільне блокування, поки процес програми живий: файли підміняє лише останній з них.
pub struct Presence(Option<File>);

impl Presence {
    pub fn announce() -> Self {
        let dir = config::user_dir();
        let _ = fs::create_dir_all(&dir);
        let file = lock_file(&dir.join("instances.lock")).ok();
        if let Some(file) = &file {
            // Інший процес може саме підміняти файли: це частки секунди.
            for _ in 0..100 {
                if file.try_lock_shared().is_ok() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        Self(file)
    }

    /// Виконує дію, якщо інших процесів програми немає; на цей час нові чекають.
    fn alone<R>(&self, action: impl FnOnce() -> R) -> Option<R> {
        let file = self.0.as_ref()?;
        let _ = file.unlock();
        let result = file.try_lock().is_ok().then(action);
        let _ = file.unlock();
        let _ = file.try_lock_shared();
        result
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)
}

pub struct Updater {
    state: Arc<Mutex<State>>,
    check: Sender<()>,
    presence: Presence,
}

impl Updater {
    pub fn start(presence: Presence, repaint: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::Idle));
        let (check, checks) = channel();
        let shared = state.clone();
        thread::spawn(move || {
            let set = |new| {
                *shared.lock().unwrap() = new;
                repaint();
            };
            let updates = config::user_dir().join("updates");
            let program = config::exe_dir().unwrap_or_default();
            clean(&updates, &program);
            if let Some(ready) = ready(&updates) {
                stage(&updates);
                set(State::Ready(ready));
            }
            let mut wait = FIRST_CHECK;
            loop {
                let asked = match checks.recv_timeout(wait) {
                    Ok(()) => true,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                wait = PERIOD;
                let Some(source) = source(asked).filter(|_| asked || config::Settings::load().auto_update) else { continue };
                if asked {
                    set(State::Checking);
                }
                let progress = |version: &str, percent| set(State::Downloading { version: version.into(), percent });
                let result = fetch(&source, &updates, &program, progress);
                // Завантажена раніше версія лишається готовою, хоч би чим скінчилася ця перевірка.
                let known = ready(&updates);
                if known.is_some() {
                    stage(&updates);
                }
                set(match (known, result) {
                    (Some(ready), _) => State::Ready(ready),
                    (None, Ok(true)) => State::Latest,
                    (None, Ok(false)) => {
                        wait = BUSY;
                        State::Idle
                    }
                    (None, Err(e)) if asked => State::Failed(e),
                    // Немає інтернету: про це не турбуємо.
                    (None, Err(_)) => State::Idle,
                });
            }
        });
        Self { state, check, presence }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn check_now(&self) {
        let _ = self.check.send(());
    }

    pub fn is_only_window(&self) -> bool {
        self.presence.alone(|| ()).is_some()
    }

    /// Встановлює готову версію, якщо вона є. Викликається, коли вікно вже закрито.
    pub fn finish(&self) -> Result<(), String> {
        let updates = config::user_dir().join("updates");
        let Some(ready) = ready(&updates) else { return Ok(()) };
        let start = Instant::now();
        let install = || {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            install(&updates, &exe)
        };
        let result = self.presence.alone(install).unwrap_or_else(|| Err(tr!("відкрито інше вікно програми", "another window of the program is open").into()));
        let outcome = result.as_ref().map_or_else(|e| format!("не встановлено: {e}"), |()| "встановлено".into());
        log(&format!("{} {outcome}, {} мс", ready.version, start.elapsed().as_millis()));
        result
    }

    /// Встановлює й запускає нову версію, поки це вікно ще на екрані: її вікно матиме право стати наперед,
    /// а якщо щось не вдасться, користувач не лишиться без програми. Після успіху вікно треба закрити.
    pub fn restart(&self, session: &Session) -> Result<(), String> {
        self.finish().map_err(|e| trf!("Оновлення не встановлено: {e}.", "The update was not installed: {e}."))?;
        session.save().map_err(|e| trf!("Не вдалося зберегти перелік документів: {e}.", "Could not save the list of documents: {e}."))?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut left = 20;
        loop {
            match Command::new(&exe).arg(format!("{RESTORED_FLAG}={}", std::process::id())).spawn() {
                Ok(child) => {
                    log(&format!("запускаємо нову версію, процес {}", child.id()));
                    // SAFETY: звичайний виклик; відмова означає лише, що вікно може стати позаду інших.
                    let _ = unsafe { AllowSetForegroundWindow(child.id()) };
                    return Ok(());
                }
                // Щойно записаний файл може перевіряти антивірус.
                Err(e) if left > 0 => {
                    log(&format!("нова версія не запускається: {e}"));
                    left -= 1;
                    thread::sleep(Duration::from_millis(250));
                }
                Err(e) => {
                    let _ = Session::take();
                    return Err(trf!("Нову версію встановлено, але Windows не дає її запустити: {e}. Закрийте програму й відкрийте її знову.", "The new version is installed, but Windows does not let it start: {e}. Close the program and open it again."));
                }
            }
        }
    }
}

/// Звідки брати релізи. Версія розробника й тести без власного сервера в мережу самі не ходять.
fn source(asked: bool) -> Option<Source> {
    if let Some(base) = std::env::var(URL_ENV).ok().filter(|u| u.starts_with(LOCAL)) {
        return Some(Source { api: format!("{base}/latest"), files: format!("{base}/") });
    }
    let automatic = !cfg!(debug_assertions) && std::env::var_os(branding::USER_DIR_ENV).is_none();
    (asked || automatic).then(|| Source {
        api: format!("https://api.github.com/repos/{}/releases/latest", branding::REPO),
        files: format!("https://github.com/{}/releases/download/", branding::REPO),
    })
}

struct Source {
    api: String,
    /// Файли релізу беремо лише звідси.
    files: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// `v1.2.3` або `1.2.3`; пробні версії на кшталт `1.2.3-beta` не пропонуємо.
fn parse_version(text: &str) -> Option<[u32; 3]> {
    let mut parts = text.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

fn is_newer(version: &str, than: &str) -> bool {
    parse_version(version).is_some_and(|v| parse_version(than).is_none_or(|t| v > t))
}

fn read_marker(dir: &Path) -> Option<Ready> {
    serde_json::from_str(&fs::read_to_string(dir.join(MARKER)).ok()?).ok()
}

/// Версія, готова до встановлення.
fn ready(updates: &Path) -> Option<Ready> {
    read_marker(&updates.join("ready")).filter(|r| is_newer(&r.version, branding::VERSION))
}

/// Рядок `<sha256>  <назва>` із SHA256SUMS.txt.
fn checksum<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (sum, file) = line.trim_start_matches('\u{feff}').split_once(char::is_whitespace)?;
        let fits = file.trim().trim_start_matches('*') == name;
        (fits && sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sum)
    })
}

/// `Ok(true)` - готово або новіших версій немає, `Ok(false)` - завантажує інший процес.
fn fetch(source: &Source, updates: &Path, program: &Path, progress: impl Fn(&str, u64)) -> Result<bool, String> {
    let Some(text) = download::text(&source.api)? else { return Ok(true) };
    let release: Release = serde_json::from_str(&text).map_err(|_| tr!("незрозуміла відповідь GitHub", "unclear answer from GitHub"))?;
    let version = release.tag_name.trim_start_matches('v');
    let have = ready(updates).map_or_else(|| branding::VERSION.into(), |r| r.version);
    if !is_newer(version, &have) {
        return Ok(true);
    }
    // Перевіряємо заздалегідь, щоб не качати марно.
    let probe = program.join(format!("{}{NEW}", std::process::id()));
    File::create_new(&probe).map_err(|_| tr!("немає права змінювати файли в папці програми", "no permission to change files in the program folder"))?;
    let _ = fs::remove_file(probe);

    let asset = |name: &str| {
        let url = release.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.as_str());
        url.filter(|u| u.starts_with(&source.files)).ok_or_else(|| trf!("у релізі немає файлу {name}", "the release has no file {name}"))
    };
    let name = format!("pdf_workstation-v{version}-windows-x64.zip");
    let (archive_url, sums_url) = (asset(&name)?, asset("SHA256SUMS.txt")?);

    fs::create_dir_all(updates).map_err(|e| e.to_string())?;
    let lock = lock_file(&updates.join("download.lock")).map_err(|e| e.to_string())?;
    if lock.try_lock().is_err() {
        return Ok(false);
    }
    let sums = download::text(sums_url)?.ok_or(tr!("у релізі немає контрольних сум", "the release has no checksums"))?;
    let sum = checksum(&sums, &name).ok_or(tr!("у релізі немає контрольної суми архіву", "the release has no checksum of the archive"))?;

    let staging = updates.join("staging");
    let _ = fs::remove_dir_all(&staging);
    let files = staging.join("files");
    let result = (|| {
        fs::create_dir_all(&files).map_err(|e| e.to_string())?;
        let archive = staging.join(&name);
        let mut shown = u64::MAX;
        download::file(archive_url, &archive, Some(sum), &AtomicBool::new(false), |done, total| {
            let percent = (done * 100).checked_div(total).unwrap_or(0);
            if percent != shown {
                shown = percent;
                progress(version, percent);
            }
        })?;
        download::unzip(&archive, &files, |_| true)?;
        if !files.join(PROGRAM).is_file() {
            return Err(tr!("в архіві немає програми", "the archive does not contain the program").into());
        }
        let ready = Ready { version: version.into(), notes: release.body.clone().unwrap_or_default().trim().into() };
        fs::write(files.join(MARKER), serde_json::to_string(&ready).unwrap()).map_err(|e| e.to_string())?;
        let target = updates.join("ready");
        if target.exists() {
            fs::remove_dir_all(&target).map_err(|e| e.to_string())?;
        }
        fs::rename(&files, &target).map_err(|e| e.to_string())
    })();
    let _ = fs::remove_dir_all(&staging);
    result.map(|()| true)
}

/// Файли версії відносно її папки, без нашої позначки.
fn files_in(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let (mut files, mut folders) = (Vec::new(), vec![PathBuf::new()]);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(dir.join(&folder))? {
            let entry = entry?;
            let path = folder.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                folders.push(path);
            } else if path != Path::new(MARKER) {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    if !b.exists() || fs::metadata(a)?.len() != fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (io::BufReader::new(File::open(a)?), io::BufReader::new(File::open(b)?));
    let (mut x, mut y) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// Місце файлу нової версії. Користувач міг перейменувати програму.
fn place(file: &Path, exe: &Path) -> PathBuf {
    if file == Path::new(PROGRAM) { exe.into() } else { exe.with_file_name("").join(file) }
}

/// Файли готової версії, які відрізняються від установлених, і їхні місця.
fn changed(from: &Path, exe: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut changed = Vec::new();
    for file in files_in(from)? {
        let (source, target) = (from.join(&file), place(&file, exe));
        if !same_content(&source, &target)? {
            changed.push((source, target));
        }
    }
    Ok(changed)
}

/// Копіює нові файли поруч зі старими, щоб під час закриття лишилося тільки перейменувати.
/// Не вдалося - не біда: `install` скопіює сам.
fn stage(updates: &Path) {
    let Ok(exe) = std::env::current_exe() else { return };
    // Кілька вікон програми не мають писати ті самі файли одночасно.
    let Ok(lock) = lock_file(&updates.join("download.lock")) else { return };
    if lock.try_lock().is_ok()
        && let Ok(files) = changed(&updates.join("ready"), &exe)
    {
        let _ = copy_beside(&files);
    }
}

/// Встановлює готову версію. Немає чого встановлювати - теж успіх.
fn install(updates: &Path, exe: &Path) -> Result<(), String> {
    let from = updates.join("ready");
    if ready(updates).is_none() {
        return Ok(());
    }
    let text = |e: io::Error| e.to_string();
    replace(&changed(&from, exe).map_err(text)?).map_err(text)?;
    let applied = updates.join("applied");
    let _ = fs::remove_dir_all(&applied);
    fs::rename(&from, &applied).map_err(text)
}

fn copy_beside(files: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    files.iter().try_for_each(|(source, target)| {
        let new = suffixed(target, NEW);
        if same_content(source, &new)? {
            return Ok(());
        }
        fs::create_dir_all(target.parent().unwrap_or(Path::new("")))?;
        fs::copy(source, &new)?;
        File::options().write(true).open(&new)?.sync_all()
    })
}

/// Замінює всі файли або жодного. Довге копіювання йде до підміни, сама вона - лише перейменування:
/// Windows дозволяє його й для програми, що працює.
fn replace(files: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    let mut swapped = Vec::new();
    let result = copy_beside(files).and_then(|()| {
        files.iter().try_for_each(|(_, target)| {
            let existed = target.exists();
            if existed {
                fs::rename(target, suffixed(target, OLD))?;
            }
            swapped.push((target, existed));
            fs::rename(suffixed(target, NEW), target)
        })
    });
    if result.is_err() {
        for (target, existed) in swapped.into_iter().rev() {
            if existed {
                let _ = fs::rename(suffixed(target, OLD), target);
            } else {
                let _ = fs::remove_file(target);
            }
        }
        for (_, target) in files {
            let _ = fs::remove_file(suffixed(target, NEW));
        }
    }
    result
}

/// Прибирає попередню версію. Старий процес міг ще не завершитися, тому пробуємо кілька разів.
fn clean(updates: &Path, program: &Path) {
    let applied = updates.join("applied");
    let Ok(files) = files_in(&applied) else { return };
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = program.join(exe.file_name().unwrap_or_default());
    for _ in 0..20 {
        let left = files.iter().map(|f| suffixed(&place(f, &exe), OLD)).filter(|old| {
            fs::remove_file(old).is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
        });
        if left.count() == 0 {
            let _ = fs::remove_dir_all(applied);
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdfws-upd-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn only_newer_final_versions_are_offered() {
        for (version, newer) in [
            ("v0.2.0", true), ("0.1.1", true), ("v0.10.0", true), ("0.1.0", false), ("0.0.9", false),
            ("0.2.0-beta", false), ("0.2", false), ("0.2.0.1", false), ("latest", false),
        ] {
            assert_eq!(is_newer(version, "0.1.0"), newer, "{version}");
        }
        assert!(is_newer("0.10.0", "0.9.0"));
    }

    #[test]
    fn checksum_belongs_to_the_named_file() {
        let (a, b) = ("a".repeat(64), "B".repeat(64));
        let sums = format!("{a}  other.zip\r\n{b} *app.zip\r\nxyz  bad.zip\r\n");
        assert_eq!(checksum(&sums, "app.zip"), Some(&*b));
        assert_eq!(checksum(&sums, "bad.zip"), None);
        assert_eq!(checksum(&sums, "app"), None);
    }

    #[test]
    fn install_replaces_changed_files_and_cleans_up() {
        let dir = temp("install");
        let (updates, program) = (dir.join("updates"), dir.join("program"));
        // Користувач перейменував програму.
        write(&program, &[("Моя.exe", "old"), ("a.dll", "same"), ("tessdata/x", "1"), ("нотатки.txt", "мої")]);
        write(&updates.join("ready"), &[
            (PROGRAM, "new"), ("a.dll", "same"), ("tessdata/x", "2"), ("нове/y.dll", "3"),
            (MARKER, r#"{"version":"99.0.0","notes":""}"#),
        ]);
        install(&updates, &program.join("Моя.exe")).unwrap();
        let read = |name: &str| fs::read_to_string(program.join(name)).unwrap();
        assert_eq!([read("Моя.exe"), read("tessdata/x"), read("нове/y.dll"), read("нотатки.txt")], ["new", "2", "3", "мої"]);
        assert_eq!([read("Моя.exe.update-old"), read("tessdata/x.update-old")], ["old", "1"]);
        assert!(!program.join("a.dll.update-old").exists() && !program.join(MARKER).exists() && !program.join(PROGRAM).exists());
        assert!(!updates.join("ready").exists());

        fs::remove_file(program.join("Моя.exe.update-old")).unwrap();
        clean(&updates, &program);
        assert!(!program.join("tessdata/x.update-old").exists() && !updates.join("applied").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_install_brings_everything_back() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp("rollback");
        write(&dir, &[("new/a", "2"), ("new/b", "2"), ("new/c", "2"), ("app/a", "1"), ("app/c", "1")]);
        // Файл, який тримає інша програма, замінити не можна.
        let busy = OpenOptions::new().read(true).share_mode(1).open(dir.join("app/c")).unwrap();
        let files = ["a", "b", "c"].map(|n| (dir.join("new").join(n), dir.join("app").join(n)));
        assert!(replace(&files).is_err());
        drop(busy);
        let left: Vec<_> = files_in(&dir.join("app")).unwrap().into_iter().map(|f| {
            let text = fs::read_to_string(dir.join("app").join(&f)).unwrap();
            (f.to_string_lossy().into_owned(), text)
        }).collect();
        assert_eq!(left, [("a".into(), "1".into()), ("c".to_string(), "1".to_string())]);
        fs::remove_dir_all(dir).unwrap();
    }
}
