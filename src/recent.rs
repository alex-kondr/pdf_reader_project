//! Останні документи для початкового екрана: `recent.json` у директорії користувача.

use crate::{
    config,
    kep_crypto::now,
    pdf_engine::same_path,
};
use kep_helper::Moment;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

const LIMIT: usize = 30;
const FILE: &str = "recent.json";
/// Записи з фонових потоків ідуть по черзі.
static WRITING: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recent {
    pub path: PathBuf,
    pub opened: Moment,
    pub pages: usize,
    /// Підсумок перевірки підпису одним словом: `true` - дійсний.
    #[serde(default)]
    pub signed: Option<bool>,
}

impl Recent {
    pub fn new(path: &Path, pages: usize) -> Self {
        Self { path: path.into(), opened: now(), pages, signed: None }
    }

    pub fn name(&self) -> String {
        self.path.file_name().unwrap_or(self.path.as_os_str()).to_string_lossy().into_owned()
    }
}

pub fn load() -> Vec<Recent> {
    load_from(&config::user_dir())
}

fn load_from(dir: &Path) -> Vec<Recent> {
    fs::read(dir.join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Змінює список на диску: інше вікно могло дописати своє. Не затримує показ документа.
fn update(change: impl FnOnce(&mut Vec<Recent>) + Send + 'static) {
    std::thread::spawn(move || {
        let _ = update_in(&config::user_dir(), change);
    });
}

fn update_in(dir: &Path, change: impl FnOnce(&mut Vec<Recent>)) -> io::Result<()> {
    let _order = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let old = load_from(dir);
    let mut list = old.clone();
    change(&mut list);
    if list == old {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!("recent.{}.tmp", std::process::id()));
    fs::write(&temporary, serde_json::to_vec_pretty(&list)?)?;
    fs::rename(temporary, dir.join(FILE))
}

fn put(list: &mut Vec<Recent>, new: Recent) {
    list.retain(|r| !same_path(&r.path, &new.path));
    list.insert(0, new);
    list.truncate(LIMIT);
}

/// Список у пам'яті вікна; кожна зміна потрапляє й на диск.
#[derive(Default)]
pub struct List(pub Vec<Recent>);

impl List {
    pub fn add(&mut self, new: Recent) {
        put(&mut self.0, new.clone());
        update(|list| put(list, new));
    }

    pub fn remove(&mut self, path: &Path) {
        self.0.retain(|r| !same_path(&r.path, path));
        let path = path.to_owned();
        update(move |list| list.retain(|r| !same_path(&r.path, &path)));
    }

    pub fn clear(&mut self) {
        self.0.clear();
        update(Vec::clear);
    }
}

/// Номер дня за григоріанським календарем.
fn day([year, month, day, ..]: Moment) -> i64 {
    let (y, m) = if month > 2 { (i64::from(year), i64::from(month) - 3) } else { (i64::from(year) - 1, i64::from(month) + 9) };
    365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + i64::from(day)
}

pub fn when(opened: Moment, now: Moment) -> String {
    let [year, month, date, hour, minute, _] = opened;
    match day(now) - day(opened) {
        0 => trf!("Сьогодні, {hour:02}:{minute:02}", "Today, {hour:02}:{minute:02}"),
        1 => trf!("Вчора, {hour:02}:{minute:02}", "Yesterday, {hour:02}:{minute:02}"),
        _ => format!("{date:02}.{month:02}.{year}, {hour:02}:{minute:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_is_first_and_saved_list_is_short() {
        let dir = std::env::temp_dir().join(format!("pdfws-recent-{}", std::process::id()));
        for i in 0..40 {
            update_in(&dir, |l| put(l, Recent::new(Path::new(&format!(r"C:\Лист {i}.pdf")), i))).unwrap();
        }
        update_in(&dir, |l| put(l, Recent::new(Path::new(r"c:\лист 20.PDF"), 7))).unwrap();
        let list = load_from(&dir);
        assert_eq!((list.len(), list[0].pages, list[1].pages), (LIMIT, 7, 39));
        assert!(!list.iter().any(|r| r.pages == 20), "той самий файл двічі не показується");
        update_in(&dir, Vec::clear).unwrap();
        assert!(load_from(&dir).is_empty());
        fs::write(dir.join(FILE), "зіпсовано").unwrap();
        assert!(load_from(&dir).is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn time_is_short() {
        let now = [2027, 1, 1, 9, 0, 0];
        assert_eq!(when([2027, 1, 1, 8, 5, 0], now), "Сьогодні, 08:05");
        assert_eq!(when([2026, 12, 31, 23, 59, 0], now), "Вчора, 23:59");
        assert_eq!(when([2026, 12, 30, 1, 0, 0], now), "30.12.2026, 01:00");
        assert_eq!(when([2028, 2, 29, 1, 0, 0], [2028, 3, 1, 1, 0, 0]), "Вчора, 01:00");
    }
}
