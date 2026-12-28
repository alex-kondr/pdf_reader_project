//! Файли для рушія. Процес рушія сам нічого відкрити не може: він просить застосунок,
//! а той дозволяє лише те, чого потребує поточне завдання.

use super::wire::{self, Handed, Report};
use crate::stamps;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::Receiver,
    },
    time::SystemTime,
};
use windows::Win32::Foundation::HANDLE;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum How {
    /// Поки файл відкрито, інші програми можуть його читати, але не змінювати.
    Shared,
    /// Не заважає видалити чи перейменувати файл.
    Attached,
    /// Новий файл для запису.
    New,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Ask {
    Open(PathBuf, How),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
    Stat(PathBuf),
    /// Шрифт рядка на штампі.
    Font,
}

#[derive(Serialize, Deserialize)]
pub enum Answer {
    File(Handed),
    Done,
    Stat(u64, SystemTime),
    Font(#[serde(with = "serde_bytes")] Vec<u8>),
    /// Код помилки Windows, якщо він є.
    Failed(Option<i32>, String),
}

pub enum Reply {
    File(File),
    Done,
    Stat(u64, SystemTime),
    Font(Vec<u8>),
}

impl Reply {
    /// Готує відповідь для процесу `target`.
    pub fn hand(result: io::Result<Self>, target: HANDLE) -> Answer {
        let answer = result.and_then(|reply| {
            Ok(match reply {
                Self::File(file) => Answer::File(Handed::new(&file, target)?),
                Self::Done => Answer::Done,
                Self::Stat(len, time) => Answer::Stat(len, time),
                Self::Font(data) => Answer::Font(data),
            })
        });
        answer.unwrap_or_else(|e| Answer::Failed(e.raw_os_error(), e.to_string()))
    }
}

/// Якщо файл уже хтось відкрив на запис, послаблюємо вимогу, щоб усе одно показати його.
fn open(path: &Path, how: How) -> io::Result<File> {
    const FILE_SHARE_READ: u32 = 1;
    const READ_AND_DELETE: u32 = 1 | 4;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match how {
        How::Shared => match OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path) {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => File::open(path),
            other => other,
        },
        How::Attached => OpenOptions::new().read(true).share_mode(READ_AND_DELETE).open(path),
        How::New => File::create_new(path),
    }
}

/// Виконує прохання; права перевіряє той, хто викликає.
pub fn perform(ask: &Ask) -> io::Result<Reply> {
    Ok(match ask {
        Ask::Open(path, how) => Reply::File(open(path, *how)?),
        Ask::Rename(from, to) => fs::rename(from, to).map(|()| Reply::Done)?,
        Ask::Remove(path) => fs::remove_file(path).map(|()| Reply::Done)?,
        Ask::Stat(path) => {
            let data = fs::metadata(path)?;
            Reply::Stat(data.len(), data.modified()?)
        }
        Ask::Font => Reply::Font(stamps::font::load().map_err(io::Error::other)?),
    })
}

/// Зв'язок процесу рушія із застосунком.
pub struct Broker {
    pub out: Arc<Mutex<Box<dyn Write + Send>>>,
    pub answers: Receiver<Answer>,
}

thread_local! {
    /// Порожньо - файли відкриваються напряму.
    static BROKER: RefCell<Option<Broker>> = const { RefCell::new(None) };
}

/// Далі цей потік просить файли в застосунку.
pub fn connect(broker: Broker) {
    BROKER.set(Some(broker));
}

fn ask(ask: Ask) -> io::Result<Reply> {
    BROKER.with_borrow(|broker| {
        let Some(broker) = broker else { return perform(&ask) };
        wire::write(&mut *broker.out.lock().unwrap(), &Report::Ask(ask))?;
        match broker.answers.recv().map_err(io::Error::other)? {
            Answer::File(file) => Ok(Reply::File(file.take())),
            Answer::Done => Ok(Reply::Done),
            Answer::Stat(len, time) => Ok(Reply::Stat(len, time)),
            Answer::Font(data) => Ok(Reply::Font(data)),
            Answer::Failed(Some(code), _) => Err(io::Error::from_raw_os_error(code)),
            Answer::Failed(None, text) => Err(io::Error::other(text)),
        }
    })
}

fn file(path: &Path, how: How) -> io::Result<File> {
    match ask(Ask::Open(path.into(), how))? {
        Reply::File(file) => Ok(file),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub fn open_shared(path: &Path) -> io::Result<File> {
    file(path, How::Shared)
}

pub fn open_attached(path: &Path) -> io::Result<File> {
    file(path, How::Attached)
}

pub fn create(path: &Path) -> io::Result<File> {
    file(path, How::New)
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    ask(Ask::Rename(from.into(), to.into())).map(drop)
}

pub fn remove(path: &Path) -> io::Result<()> {
    ask(Ask::Remove(path.into())).map(drop)
}

/// Розмір і час зміни.
pub fn stat(path: &Path) -> io::Result<(u64, SystemTime)> {
    match ask(Ask::Stat(path.into()))? {
        Reply::Stat(len, time) => Ok((len, time)),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub fn font() -> Result<Vec<u8>, String> {
    match ask(Ask::Font).map_err(|e| e.to_string())? {
        Reply::Font(data) => Ok(data),
        _ => Err(tr!("Немає шрифту для штампа.", "There is no font for the stamp.").into()),
    }
}

/// Номер процесу застосунку: за ним назви тимчасових файлів однакові по обидва боки.
pub static OWNER: OnceLock<u32> = OnceLock::new();

/// Тимчасовий файл поруч із `target`: перейменування на тому самому диску миттєве.
pub fn temporary(target: &Path) -> PathBuf {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    target.with_file_name(format!("~{name}.{}.tmp", OWNER.get().copied().unwrap_or_else(std::process::id)))
}

/// Проміжний файл, у який вшиваються штампи.
pub fn stamped(path: &Path) -> PathBuf {
    path.with_extension("stamp.tmp")
}

/// Назва частини великого документа.
pub fn part(target: &Path, stem: &str, n: usize) -> PathBuf {
    target.with_file_name(trf!("{stem}_Частина_{n}.pdf", "{stem}_Part_{n}.pdf"))
}

/// Чи може стиснення `target` частинами писати у файл `path`: `part`, її тимчасова копія або та сама копія,
/// у якій пересувають штампи.
fn is_part(target: &Path, path: &Path) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let names = target.file_stem().zip(path.file_name());
    let Some((stem, name)) = names.map(|(a, b)| (a.to_string_lossy(), b.to_string_lossy())) else { return false };
    let owner = OWNER.get().copied().unwrap_or_else(std::process::id);
    let ends = [format!(".{owner}.tmp"), format!(".{owner}.stamp.tmp")];
    let name = name.strip_prefix('~').and_then(|n| ends.iter().find_map(|e| n.strip_suffix(e))).unwrap_or(&name);
    let number = name.strip_prefix(&*stem).and_then(|n| n.strip_suffix(".pdf")).and_then(|n| n.split_once("_Частина_").or_else(|| n.split_once("_Part_")));
    let copy = |s: &str| s.is_empty() || s.strip_prefix(" (").and_then(|s| s.strip_suffix(')')).is_some_and(digits);
    path.parent() == target.parent() && number.is_some_and(|(s, n)| copy(s) && digits(n))
}

/// Що рушій може робити з файлами, доки виконує завдання. Читати шаблони штампів і шрифт можна завжди.
#[derive(Default)]
pub struct Grant {
    /// Файл, на який документ замінять: його можна лише читати й заміняти готовим.
    pub target: Option<PathBuf>,
    /// Робочі файли: створюються, читаються й видаляються.
    pub scratch: Vec<PathBuf>,
    /// Стиснення частинами: скільки файлів буде, наперед не відомо.
    pub parts: Option<PathBuf>,
    /// Лише для читання.
    pub read: Option<PathBuf>,
    /// Створене й ще не прибране: лишиться сміттям, якщо рушій аварійно завершиться.
    pub created: Vec<PathBuf>,
}

impl Grant {
    fn is_scratch(&self, path: &Path) -> bool {
        self.scratch.iter().any(|p| p == path) || self.parts.as_deref().is_some_and(|t| is_part(t, path))
    }

    fn is_target(&self, path: &Path) -> bool {
        self.target.as_deref() == Some(path)
    }

    pub fn allows(&self, ask: &Ask) -> bool {
        let template = |p: &Path| stamps::Slot::ALL.iter().any(|s| s.path() == p);
        let readable = |p: &Path| self.is_target(p) || self.is_scratch(p) || self.read.as_deref() == Some(p) || template(p);
        match ask {
            Ask::Open(path, How::New) | Ask::Remove(path) => self.is_scratch(path),
            Ask::Open(path, _) | Ask::Stat(path) => readable(path),
            Ask::Rename(from, to) => self.is_scratch(from) && (self.is_target(to) || self.is_scratch(to)),
            Ask::Font => true,
        }
    }

    /// Запам'ятовує створені файли після вдалого виконання.
    pub fn done(&mut self, ask: &Ask) {
        match ask {
            Ask::Open(path, How::New) => self.created.push(path.clone()),
            Ask::Remove(path) => self.created.retain(|p| p != path),
            Ask::Rename(from, to) => {
                self.created.retain(|p| p != from);
                if !self.is_target(to) {
                    self.created.push(to.clone());
                }
            }
            _ => {}
        }
    }

    /// Прибирає недописане після збою рушія.
    pub fn clear(&mut self) {
        self.created.drain(..).for_each(|p| drop(fs::remove_file(p)));
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_covers_only_the_task() {
        let target = PathBuf::from(r"C:\Листи\Скан.pdf");
        let temp = temporary(&target);
        let grant = Grant { target: Some(target.clone()), scratch: vec![temp.clone(), stamped(&temp)], ..Default::default() };
        let new = |p: &Path| Ask::Open(p.into(), How::New);
        assert!(grant.allows(&new(&temp)) && grant.allows(&Ask::Rename(stamped(&temp), temp.clone())));
        assert!(grant.allows(&Ask::Rename(temp.clone(), target.clone())) && grant.allows(&Ask::Open(target.clone(), How::Shared)));
        // Сам документ можна лише замінити готовим файлом.
        assert!(!grant.allows(&new(&target)) && !grant.allows(&Ask::Remove(target.clone())));
        for other in [r"C:\Листи\Інше.pdf", r"C:\Листи\..\Скан.pdf", r"C:\Windows\win.ini", r"C:\Листи\Скан.pdf:x"] {
            let other = PathBuf::from(other);
            assert!(!grant.allows(&Ask::Open(other.clone(), How::Shared)), "{other:?}");
            assert!(!grant.allows(&Ask::Rename(temp.clone(), other.clone())) && !grant.allows(&Ask::Stat(other)));
        }

        let grant = Grant { parts: Some(target.clone()), ..Default::default() };
        for stem in ["Скан", "Скан (2)"] {
            let good = part(&target, stem, 12);
            assert!(grant.allows(&new(&good)) && grant.allows(&new(&temporary(&good))), "{good:?}");
        }
        for name in ["Скан.pdf", "Скан_Частина_.pdf", "Скан_Частина_1.exe", "Скан_Частина_1.pdf.exe", "Інше_Частина_1.pdf", "Скан (x)_Частина_1.pdf"] {
            assert!(!grant.allows(&new(&target.with_file_name(name))), "{name}");
        }
        assert!(!grant.allows(&new(Path::new(r"C:\Скан_Частина_1.pdf"))));
        // Без завдання - лише шаблони штампів, і лише читати.
        let none = Grant::default();
        let slot = stamps::Slot::Kep.path();
        assert!(none.allows(&Ask::Open(slot.clone(), How::Attached)) && !none.allows(&new(&slot)) && !none.allows(&Ask::Remove(slot)));
    }
}
