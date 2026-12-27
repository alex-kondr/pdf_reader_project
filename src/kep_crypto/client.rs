//! Зв'язок із процесом `kep_helper.exe`, який тримає 32-бітну бібліотеку `EUSignCP.dll`.

use crate::{config, lang};
use kep_helper::{Authority, Blobs, Failure, Request, Response, Trouble, receive, send};
use std::{
    fs,
    io::{self, BufReader, BufWriter},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::Duration,
};

/// Офіційні списки АТ «ІІТ»: надавачі та їхні сертифікати.
const AUTHORITIES: &[u8] = include_bytes!("../../libs/kep/CAs.json");
const CERTIFICATES: &[u8] = include_bytes!("../../libs/kep/CACertificates.p7b");
const SOURCE: &str = "https://iit.com.ua/download/productfiles";
/// Довше бібліотека не працює навіть без зв'язку; далі вважаємо, що вона зависла.
const PATIENCE: Duration = Duration::from_secs(180);

pub fn no_library() -> &'static str {
    tr!("Для роботи з КЕП потрібна безкоштовна програма «ІІТ Користувач ЦСК-1». \
    Її можна завантажити в «Налаштування» → «Додаткові модулі».", "Electronic signatures need the free program “ІІТ Користувач ЦСК-1”. You can download it in “Settings” → “Additional modules”.")
}

/// Сертифікати й параметри бібліотеки.
pub fn default_store() -> PathBuf {
    config::user_dir().join("kep")
}

const AUTHORITIES_FILE: &str = "CAs.json";

/// Надавачі довірчих послуг: оновлений список або вбудований.
pub fn authorities(store: &Path) -> Vec<Authority> {
    let read = |bytes: &[u8]| serde_json::from_slice::<Vec<Authority>>(bytes).ok().filter(|a| !a.is_empty());
    let updated = fs::read(store.join(AUTHORITIES_FILE)).ok().and_then(|b| read(&b));
    updated.or_else(|| read(AUTHORITIES)).unwrap_or_default()
}

fn library() -> Option<PathBuf> {
    let installed = std::env::var_os("ProgramFiles(x86)")
        .map(|dir| Path::new(&dir).join(r"Institute of Informational Technologies\Certificate Authority-1.3\End User"));
    let dirs = [config::exe_dir().map(|d| d.join("eusign")), installed.clone(), installed.map(|d| d.join("Web"))];
    dirs.into_iter().flatten().map(|d| d.join("EUSignCP.dll")).find(|p| p.is_file())
}

/// Чи встановлено бібліотеку підпису.
pub fn is_available() -> bool {
    library().is_some()
}

#[cfg(not(test))]
fn helper() -> PathBuf {
    config::exe_dir().unwrap_or_default().join("kep_helper.exe")
}

#[cfg(test)]
fn helper() -> PathBuf {
    env!("KEP_HELPER").into()
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, path)
}

/// Сертифікати надавачів, без яких не перевірити жодного підпису.
fn seed(store: &Path) -> io::Result<()> {
    let certificates = store.join("certificates");
    fs::create_dir_all(&certificates)?;
    let list = certificates.join("CACertificates.p7b");
    if list.exists() { Ok(()) } else { write_new(&list, CERTIFICATES) }
}

fn other(text: impl Into<String>) -> Failure {
    Failure { trouble: Trouble::Other, text: text.into() }
}

struct Running {
    child: Child,
    input: BufWriter<ChildStdin>,
    replies: Receiver<(Response, Blobs)>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Нічого не втрачається: файли пише лише застосунок.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Client {
    pub store: PathBuf,
    running: Option<Running>,
}

impl Client {
    pub fn new(store: PathBuf) -> Self {
        Self { store, running: None }
    }

    fn start(&self) -> Result<Running, Failure> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let library = library().ok_or_else(|| other(no_library()))?;
        seed(&self.store).map_err(|e| other(trf!("Не вдалося підготувати сховище сертифікатів: {e}", "Could not prepare the certificate storage: {e}")))?;
        let program = helper();
        let mut child = Command::new(&program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| other(trf!("Не вдалося запустити {}: {e}", "Could not start {}: {e}", program.display())))?;
        let (input, output) = child.stdin.take().zip(child.stdout.take()).ok_or_else(|| other(tr!("Немає зв'язку з kep_helper.exe.", "No connection with kep_helper.exe.")))?;
        let (tx, replies) = channel();
        // Окремий потік читання, щоб зависла бібліотека не зупинила нас назавжди.
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            while let Ok(reply) = receive(&mut output) {
                if tx.send(reply).is_err() {
                    break;
                }
            }
        });
        let mut running = Running { child, input: BufWriter::new(input), replies };
        let start = Request::Start { library, store: self.store.clone(), authorities: authorities(&self.store) };
        match exchange(&mut running, &start, &[])? {
            (Response::Failed(e), _) => Err(Failure { text: lang::helper(&e.text), ..e }),
            _ => Ok(running),
        }
    }

    /// Готує бібліотеку заздалегідь, щоб перша перевірка не чекала на запуск.
    pub fn warm(&mut self) {
        if self.running.is_none() {
            self.running = self.start().ok();
        }
    }

    pub fn ask(&mut self, request: &Request, blobs: &[&[u8]]) -> Result<(Response, Blobs), Failure> {
        let mut running = match self.running.take() {
            Some(running) => running,
            None => self.start()?,
        };
        // Після збою зв'язку `running` зникає, і наступна команда запустить процес наново.
        let (reply, blobs) = exchange(&mut running, request, blobs)?;
        self.running = Some(running);
        match reply {
            Response::Failed(e) => Err(Failure { text: lang::helper(&e.text), ..e }),
            reply => Ok((reply, blobs)),
        }
    }

    /// Завантажує свіжі списки надавачів. Наступна команда вже працює з ними.
    pub fn update_authorities(&mut self) -> Result<(), String> {
        let get = |name: &str| {
            ureq::get(format!("{SOURCE}/{name}"))
                .call()
                .and_then(|mut r| r.body_mut().with_config().limit(32 << 20).read_to_vec())
                .map_err(|e| trf!("Не вдалося завантажити {name}: {e}", "Could not download {name}: {e}"))
        };
        let (list, certificates) = (get("CAs.json")?, get("CACertificates.p7b")?);
        let known = serde_json::from_slice::<Vec<Authority>>(&list).is_ok_and(|a| !a.is_empty());
        if !known || certificates.first() != Some(&0x30) {
            return Err(tr!("Сервер iit.com.ua повернув непридатні дані.", "The iit.com.ua server returned unusable data.").into());
        }
        self.running = None;
        let store = &self.store;
        fs::create_dir_all(store.join("certificates"))
            .and_then(|()| write_new(&store.join(AUTHORITIES_FILE), &list))
            .and_then(|()| write_new(&store.join("certificates/CACertificates.p7b"), &certificates))
            .map_err(|e| trf!("Не вдалося зберегти сертифікати: {e}", "Could not save the certificates: {e}"))
    }
}

fn exchange(running: &mut Running, request: &Request, blobs: &[&[u8]]) -> Result<(Response, Blobs), Failure> {
    match send(&mut running.input, request, blobs) {
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => return Err(other(tr!("Файл завеликий для бібліотеки підпису.", "The file is too large for the signature library."))),
        // Процес уже завершився: про це скаже й читання.
        _ => {}
    }
    running.replies.recv_timeout(PATIENCE).map_err(|_| other(tr!("Бібліотека підпису перестала відповідати. Спробуйте ще раз.", "The signature library stopped responding. Try again.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_list_of_authorities_is_readable() {
        let list = serde_json::from_slice::<Vec<Authority>>(AUTHORITIES).unwrap();
        assert!(list.len() > 20 && list.iter().any(|a| !a.tsp_address.is_empty()));
        assert_eq!(CERTIFICATES[0], 0x30);
    }
}
