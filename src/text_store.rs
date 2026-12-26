//! Розпізнаний текст сканів між запусками: файл на кожну сторінку, зашифрований для облікового запису Windows.
//!
//! Ключ - вміст самої сторінки, а не файл: текст знаходиться й після збереження, перестановки сторінок
//! або перенесення сторінки в інший PDF. Змінену сторінку буде розпізнано знову.

use crate::pdf_engine::{
    PageSize, ScanPage,
    text_layer::{PageText, PtRect},
};
use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use std::{
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{Duration, SystemTime},
};
use windows::Win32::{
    Foundation::{HLOCAL, LocalFree},
    Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData},
};

/// Рядки сторінки зі слів та їхніх місць.
pub type Lines = Vec<Vec<(String, PtRect)>>;

/// Розпізнана сторінка.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Слова на сторінці, яку вже повернуто рівно; `size` - її розмір.
    pub lines: Lines,
    pub size: PageSize,
    /// Чверті оберту за годинниковою стрілкою, після яких показана сторінка стане рівно.
    pub turn: u8,
    /// Текст прочитано добре, тож і поворот відомо точно.
    pub sure: bool,
}

impl Reading {
    /// Текст на місцях, де його видно зараз.
    pub fn text(&self) -> PageText {
        PageText::from_words(&self.lines).turned(self.size, (4 - self.turn) % 4)
    }
}

const DAY: Duration = Duration::from_secs(24 * 3600);
/// Чим не користувалися пів року, те видаляється.
const AGE: Duration = Duration::from_secs(182 * 24 * 3600);
const LIMIT: u64 = 200 << 20;
/// Стільки тексту на одній сторінці не буває: це пошкоджений файл.
const MAX_TEXT: u64 = 16 << 20;
/// Місця слів зберігаються з точністю до 1/20 пункту.
const STEP: f32 = 20.0;

pub struct Store {
    dir: PathBuf,
    on: AtomicBool,
    tidied: AtomicBool,
}

impl Store {
    pub fn new(dir: PathBuf, on: bool) -> Self {
        Self { dir, on: on.into(), tidied: AtomicBool::new(false) }
    }

    /// Вимкнене сховище нічого не читає й не пише.
    pub fn switch(&self, on: bool) {
        self.on.store(on, Ordering::SeqCst);
    }

    fn file(&self, key: &[u8; 32]) -> PathBuf {
        let name = key.iter().fold(String::new(), |mut name, b| {
            let _ = write!(name, "{b:02x}");
            name
        });
        self.dir.join(name + ".text")
    }

    pub fn load(&self, scan: &ScanPage) -> Option<Reading> {
        if !self.on.load(Ordering::SeqCst) {
            return None;
        }
        let path = self.file(&scan.key);
        let reading = unpack(&protect(&fs::read(&path).ok()?, false)?, scan.turn)?;
        // Час зміни файлу - це час останнього використання.
        let fresh = |f: &File| f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e < DAY));
        if let Ok(file) = File::options().write(true).open(&path)
            && !fresh(&file)
        {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(reading)
    }

    /// Невдача не заважає пошуку: сторінку просто розпізнають ще раз.
    pub fn save(&self, scan: &ScanPage, reading: &Reading) {
        if !self.on.load(Ordering::SeqCst) {
            return;
        }
        if !self.tidied.swap(true, Ordering::SeqCst) {
            tidy(&self.dir, AGE, LIMIT);
        }
        let _ = self.write(scan, reading);
    }

    fn write(&self, scan: &ScanPage, reading: &Reading) -> io::Result<()> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let data = protect(&pack(reading, scan.turn)?, true).ok_or(io::ErrorKind::Other)?;
        fs::create_dir_all(&self.dir)?;
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = self.dir.join(format!("{}-{next}.tmp", std::process::id()));
        let result = fs::write(&temporary, data).and_then(|()| fs::rename(&temporary, self.file(&scan.key)));
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }

    /// Скільки місця займає збережений текст.
    pub fn size(&self) -> u64 {
        files(&self.dir).iter().map(|f| f.size).sum()
    }

    pub fn clear(&self) -> io::Result<()> {
        files(&self.dir).into_iter().try_for_each(|f| match fs::remove_file(f.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        })
    }
}

struct Stored {
    path: PathBuf,
    size: u64,
    used: SystemTime,
}

/// Лише власні файли сховища.
fn files(dir: &Path) -> Vec<Stored> {
    let own = |p: &Path| p.extension().is_some_and(|e| e == "text" || e == "tmp");
    let entries = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| own(&e.path()));
    entries
        .filter_map(|e| {
            let data = e.metadata().ok().filter(fs::Metadata::is_file)?;
            Some(Stored { path: e.path(), size: data.len(), used: data.modified().ok()? })
        })
        .collect()
}

/// Видаляє давно не потрібне, а якщо місця все одно забагато - найстаріше.
fn tidy(dir: &Path, age: Duration, limit: u64) {
    let mut files = files(dir);
    files.sort_by_key(|f| std::cmp::Reverse(f.used));
    let mut total = 0;
    for f in files {
        total += f.size;
        let unused = f.used.elapsed().unwrap_or_default();
        // Тимчасовий файл лишається лише після збою.
        let lost = f.path.extension().is_some_and(|e| e == "tmp") && unused > DAY;
        if unused > age || total > limit || lost {
            let _ = fs::remove_file(f.path);
        }
    }
}

/// Перший рядок: поворот до рівної сторінки від неповернутої, поворот під час читання, певність, розмір.
fn pack(reading: &Reading, shown: u8) -> io::Result<Vec<u8>> {
    let [w, h] = reading.size;
    let mut text = format!("{} {shown} {} {w} {h}\n", (shown + reading.turn) % 4, u8::from(reading.sure));
    for line in &reading.lines {
        for (word, r) in line {
            let [x0, y0, x1, y1] = r.map(|v| (v * STEP).round() as i32);
            let _ = writeln!(text, "{x0} {y0} {} {} {word}", x1 - x0, y1 - y0);
        }
        text.push('\n');
    }
    let mut out = DeflateEncoder::new(Vec::new(), Compression::default());
    out.write_all(text.as_bytes())?;
    out.finish()
}

/// `shown` - поворот, з яким сторінку показано тепер.
fn unpack(data: &[u8], shown: u8) -> Option<Reading> {
    let mut text = String::new();
    DeflateDecoder::new(data).take(MAX_TEXT).read_to_string(&mut text).ok()?;
    let mut rows = text.lines();
    let mut head = rows.next()?.split(' ');
    let mut number = || head.next()?.parse::<f32>().ok();
    let [turn, read, sure, w, h] = [number()?, number()?, number()?, number()?, number()?];
    let (turn, read, sure) = (turn as u8 % 4, read as u8, sure != 0.0);
    // Невпевнено прочитану сторінку користувач повернув інакше: старий текст не годиться.
    if !sure && shown != read && shown != turn {
        return None;
    }
    let (mut lines, mut line) = (Lines::new(), Vec::new());
    for row in rows {
        if row.is_empty() {
            lines.push(std::mem::take(&mut line));
            continue;
        }
        let mut parts = row.splitn(5, ' ');
        let mut number = || parts.next()?.parse::<i32>().ok();
        let [x, y, w, h] = [number()?, number()?, number()?, number()?];
        let rect = [x, y, x.checked_add(w)?, y.checked_add(h)?].map(|v| v as f32 / STEP);
        line.push((parts.next()?.to_owned(), rect));
    }
    line.is_empty().then_some(Reading { lines, size: [w, h], turn: (4 + turn - shown % 4) % 4, sure })
}

/// Шифрує (або розшифровує) дані ключем облікового запису Windows.
fn protect(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len().try_into().ok()?, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: вхід лише читається; вихід виділяє Windows, його копіюємо й звільняємо.
    unsafe {
        let result = if encrypt {
            CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN as _, &mut output)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN as _, &mut output)
        };
        result.is_ok().then(|| {
            let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(output.pbData.cast())));
            bytes
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("pdfws-text-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Store::new(dir, true)
    }

    fn reading(turn: u8, sure: bool) -> Reading {
        let word = |w: &str, x: f32| (w.to_owned(), [x, 100.05, x + 40.5, 112.0]);
        let lines = vec![vec![word("Таємний", 60.0), word("наказ", 110.0)], vec![], vec![word("№ 5", -3.5)]];
        Reading { lines, size: [595.2, 842.0], turn, sure }
    }

    fn scan(key: u8, turn: u8) -> ScanPage {
        ScanPage { key: [key; 32], turn }
    }

    #[test]
    fn text_comes_back_and_is_unreadable_on_disk() {
        let store = store("same");
        assert_eq!((store.load(&scan(7, 0)), store.size()), (None, 0));
        store.save(&scan(7, 0), &reading(0, true));
        assert_eq!(store.load(&scan(7, 0)), Some(reading(0, true)));
        assert_eq!(store.load(&scan(8, 0)), None);

        let path = store.file(&[7; 32]);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(store.size(), bytes.len() as u64);
        let open = pack(&reading(0, true), 0).unwrap();
        assert!(!bytes.windows(8).any(|w| open.windows(8).any(|o| o == w)), "на диску лише зашифроване");
        // Пошкоджений запис - те саме, що й відсутній.
        fs::write(&path, &bytes[..bytes.len() - 9]).unwrap();
        assert_eq!(store.load(&scan(7, 0)), None);

        store.switch(false);
        store.save(&scan(9, 0), &reading(0, true));
        store.switch(true);
        assert_eq!(store.load(&scan(9, 0)), None);
        fs::write(store.dir.join("чуже.txt"), "x").unwrap();
        store.clear().unwrap();
        assert_eq!((store.size(), fs::read_dir(&store.dir).unwrap().count()), (0, 1));
        fs::remove_dir_all(store.dir).unwrap();
    }

    #[test]
    fn turning_a_page_keeps_its_text() {
        let store = store("turn");
        // Сторінку показано на боці: рівно вона стане після трьох чвертей.
        store.save(&scan(1, 1), &reading(3, true));
        for (shown, turn) in [(1, 3), (0, 0), (2, 2), (3, 1)] {
            assert_eq!(store.load(&scan(1, shown)), Some(reading(turn, true)), "{shown}");
        }
        // Здогад, як лежить сторінка, годиться, лише доки його не спростував користувач.
        store.save(&scan(1, 1), &reading(3, false));
        let known = [0, 1, 2, 3].map(|shown| store.load(&scan(1, shown)).is_some());
        assert_eq!(known, [true, true, false, false]);
        fs::remove_dir_all(store.dir).unwrap();

        // Слово вгорі ліворуч рівної сторінки на лежачій видно вгорі праворуч.
        let text = Reading { lines: vec![vec![("і".into(), [10.0, 20.0, 40.0, 30.0])]], size: [600.0, 800.0], turn: 3, sure: true }.text();
        assert_eq!(text.rects(0..1), [[770.0, 10.0, 780.0, 40.0]]);
    }

    #[test]
    fn old_and_extra_text_is_removed() {
        let store = store("old");
        for i in 0..4 {
            store.save(&scan(i, 0), &reading(0, true));
            let file = File::options().write(true).open(store.file(&[i; 32])).unwrap();
            file.set_modified(SystemTime::now() - DAY * (10 * u32::from(i) + 2)).unwrap();
        }
        let one = store.size() / 4;
        // Прочитане вважається щойно використаним.
        assert!(store.load(&scan(3, 0)).is_some());
        tidy(&store.dir, DAY * 15, LIMIT);
        let left = |store: &Store| (0..4).filter(|i| store.file(&[*i; 32]).exists()).collect::<Vec<_>>();
        assert_eq!(left(&store), [0, 1, 3]);
        tidy(&store.dir, AGE, one * 2 + one / 2);
        assert_eq!(left(&store), [0, 3]);
        fs::remove_dir_all(store.dir).unwrap();
    }
}
