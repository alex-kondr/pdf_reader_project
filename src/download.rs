//! Завантаження файлів із перевіркою SHA-256 і розпакування архівів.

use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// Довше на перший байт не чекаємо: немає інтернету.
const PATIENCE: Duration = Duration::from_secs(5);

fn agent(answer: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(PATIENCE))
        .timeout_recv_response(Some(answer))
        // Завислий зв'язок не має тримати потік вічно.
        .timeout_recv_body(Some(Duration::from_secs(1800)))
        .build()
        .into()
}

/// `None` - такої адреси немає (404).
pub fn text(url: &str) -> Result<Option<String>, String> {
    let mut response = match agent(PATIENCE).get(url).call() {
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        other => other.map_err(|e| e.to_string())?,
    };
    response.body_mut().with_config().limit(4 << 20).read_to_string().map(Some).map_err(|e| e.to_string())
}

/// Завантажує файл і звіряє контрольну суму, якщо вона відома. Файл із хибною сумою не лишається на диску.
pub fn file(url: &str, target: &Path, sha256: Option<&str>, cancel: &AtomicBool, mut progress: impl FnMut(u64, u64)) -> Result<(), String> {
    let result = (|| {
        let mut response = agent(Duration::from_secs(20)).get(url).call().map_err(|e| e.to_string())?;
        let total = response.headers().get("content-length").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(0);
        let mut body = response.body_mut().with_config().limit(1 << 30).reader();
        let mut out = File::create(target).map_err(|e| e.to_string())?;
        let (mut hash, mut done, mut buffer) = (Sha256::new(), 0, vec![0; 1 << 16]);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr!("завантаження скасовано", "the download was cancelled").into());
            }
            let n = body.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
            out.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
            done += n as u64;
            progress(done, total);
        }
        out.sync_all().map_err(|e| e.to_string())?;
        if sha256.is_none_or(|s| hex(&hash.finalize()).eq_ignore_ascii_case(s)) {
            Ok(())
        } else {
            Err(tr!("контрольна сума не збігається: файл пошкоджено або підмінено", "the checksum does not match: the file is damaged or was replaced").into())
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(target);
    }
    result
}

/// Чи має готовий файл таку контрольну суму.
pub fn matches(file: &Path, sha256: &str) -> Result<bool, String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(file).map_err(|e| e.to_string())?, &mut HashWriter(&mut hash)).map_err(|e| e.to_string())?;
    Ok(hex(&hash.finalize()).eq_ignore_ascii_case(sha256))
}

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Розпаковує файли архіву, для яких `keep` повертає `true`. Шляхи назовні `target` неможливі.
pub fn unzip(archive: &Path, target: &Path, keep: impl Fn(&Path) -> bool) -> Result<(), String> {
    let file = File::open(archive).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.enclosed_name().ok_or(tr!("неприпустимий шлях в архіві", "invalid path in the archive"))?;
        if entry.is_dir() || !keep(&name) {
            continue;
        }
        let path = target.join(name);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let mut out = File::create(&path).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
    }
    Ok(())
}
