//! КЕП: перевірка підписів зі сторінкою протоколу та накладання власного підпису.
//!
//! Уся криптографія - в `EUSignCP.dll` в окремому процесі (`client.rs`), а її виклики
//! йдуть по черзі у власному потоці.

pub mod auto_pair;
pub mod client;
mod container;
pub mod panel;
mod report_page;
pub mod visual_badge;

use crate::{
    config::{KepSettings, KeyKind},
    lang,
    page_editor::converters,
    pdf_engine::{
        Input,
        sniffer::{self, FileKind},
    },
    pdf_writer::Fonts,
};
use client::Client;
use kep_helper::{Blobs, Failure, Format, Key, Moment, Request, Response, Signer, Status, Trouble};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{Sender, channel},
    thread,
};
use windows::{
    Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW},
    core::HSTRING,
};
use zeroize::Zeroizing;

/// Стільки разів контейнер може бути вкладений у контейнер.
const MAX_DEPTH: usize = 4;

/// Документ, який охоплюють підписи.
struct FileInfo {
    name: String,
    size: usize,
    /// Його сторінки показано.
    shown: bool,
}

/// Усе, що йде в протокол.
struct Checked {
    name: String,
    size: usize,
    time: Moment,
    files: Vec<FileInfo>,
    signers: Vec<Signer>,
}

/// Підсумок перевірки для плашки вгорі вікна.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    /// Найгірший зі станів підписів.
    pub status: Status,
    pub text: String,
}

/// Результат перевірки, готовий до показу.
pub struct Opened {
    /// PDF зі змістом у порядку файлів контейнера. Порожньо, якщо жоден не вдалося показати.
    pub pages: Vec<Input>,
    pub report: Input,
    pub summary: Summary,
}

pub enum Refusal {
    /// Підпис окремий, а оригіналу поруч немає.
    OriginalNeeded,
    Failed(String),
}

impl From<Failure> for Refusal {
    fn from(e: Failure) -> Self {
        Self::Failed(e.text)
    }
}

pub fn now() -> Moment {
    // SAFETY: функція лише повертає місцевий час.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    [t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond]
}

type Job = Box<dyn FnOnce(&mut Client) + Send>;

pub struct Service {
    jobs: Sender<Job>,
}

impl Service {
    pub fn start() -> Self {
        let (jobs, queue) = channel::<Job>();
        thread::Builder::new()
            .name("kep".into())
            .spawn(move || {
                let mut client = Client::new(client::default_store());
                queue.into_iter().for_each(|job| job(&mut client));
            })
            .expect("не вдалося створити потік КЕП");
        Self { jobs }
    }

    /// Виконує завдання в потоці КЕП.
    pub fn run(&self, job: impl FnOnce(&mut Client) + Send + 'static) {
        let _ = self.jobs.send(Box::new(job));
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn read(path: &Path) -> Result<Vec<u8>, Refusal> {
    fs::read(path).map_err(|e| Refusal::Failed(trf!("Не вдалося прочитати {}: {e}", "Could not read {}: {e}", file_name(path))))
}

struct Content {
    name: String,
    bytes: Zeroizing<Vec<u8>>,
}

enum Verified {
    Files { signers: Vec<Signer>, names: Vec<String>, files: Blobs },
    OriginalNeeded,
}

fn verify(client: &mut Client, sign: &[u8], original: Option<&[u8]>, online: bool) -> Result<Verified, Refusal> {
    let asic = sniffer::sniff_bytes(sign) == FileKind::Asic;
    let blobs: Vec<&[u8]> = std::iter::once(sign).chain(original).collect();
    match client.ask(&Request::Verify { asic, online }, &blobs)? {
        (Response::OriginalNeeded, _) => Ok(Verified::OriginalNeeded),
        (Response::Verified { mut signers, names }, files) if !signers.is_empty() => {
            let (kind, shapes) = container::describe(sign);
            // Якщо не всі підписи вдалося розібрати, невідомо, котрий із них чий.
            let shapes = Some(shapes).filter(|s| s.len() == signers.len()).unwrap_or_default();
            let mut shapes = shapes.into_iter();
            for signer in &mut signers {
                signer.container = kind.into();
                if let Some(shape) = shapes.next() {
                    (signer.algorithm, signer.format) = (shape.algorithm.into(), shape.format());
                }
            }
            Ok(Verified::Files { signers, names, files })
        }
        _ => Err(Refusal::Failed(tr!("У файлі немає жодного підпису.", "There are no signatures in the file.").into())),
    }
}

fn is_signature(bytes: &[u8]) -> bool {
    matches!(sniffer::sniff_bytes(bytes), FileKind::Cms | FileKind::Asic)
}

/// Дістає документи з контейнера, зокрема з контейнерів у контейнері. Збирає всі підписи.
fn unwrap(client: &mut Client, container: Content, online: bool, depth: usize, signers: &mut Vec<Signer>) -> Result<Vec<Content>, Refusal> {
    let Verified::Files { signers: new, names, files } = verify(client, &container.bytes, None, online)? else {
        return Err(Refusal::OriginalNeeded);
    };
    signers.extend(new);
    let mut out = Vec::new();
    for (name, bytes) in names.into_iter().zip(files) {
        // У CMS назви немає: беремо її з назви самого підпису.
        let name = if name.is_empty() { file_name(&auto_pair::without_signature(Path::new(&container.name))) } else { name };
        let inner = Content { name, bytes };
        if depth < MAX_DEPTH && is_signature(&inner.bytes) {
            let copy = Content { name: inner.name.clone(), bytes: inner.bytes.clone() };
            match unwrap(client, inner, online, depth + 1, signers) {
                Ok(files) => out.extend(files),
                // Зовнішній підпис серед файлів контейнера показуємо як звичайний файл.
                Err(_) => out.push(copy),
            }
        } else {
            out.push(inner);
        }
    }
    Ok(out)
}

fn is_bad(signers: &[Signer]) -> bool {
    signers.iter().any(|s| s.status == Status::Invalid)
}

/// Шукає оригінал до зовнішнього підпису. `chosen` - файл, який указав користувач.
fn with_original(
    client: &mut Client,
    path: &Path,
    sign: &[u8],
    chosen: Option<PathBuf>,
    online: bool,
) -> Result<(PathBuf, Content, Vec<Signer>), Refusal> {
    let sure = chosen.is_some();
    let base = auto_pair::without_signature(path);
    let mut first = None;
    for original in chosen.map_or_else(|| auto_pair::originals(path), |c| vec![c]) {
        let bytes = Zeroizing::new(read(&original)?);
        let Verified::Files { signers, .. } = verify(client, sign, Some(&bytes), online)? else { continue };
        let good = !is_bad(&signers);
        let found = (original, bytes, signers);
        if good {
            first = Some(found);
            break;
        }
        // Якщо не підходить жоден файл, показуємо найімовірніший із червоною позначкою.
        // Файл з іншою назвою - лише здогад, його не звинувачуємо.
        let named = found.0.file_stem() == base.file_stem() || found.0 == base || found.0.with_extension("") == base;
        if first.is_none() && (sure || named) {
            first = Some(found);
        }
    }
    let (original, bytes, signers) = first.ok_or(Refusal::OriginalNeeded)?;
    let name = file_name(&original);
    Ok((original, Content { name, bytes }, signers))
}

/// Відкриває файл з підписом: перевіряє, дістає документ і складає протокол.
pub fn open(
    client: &mut Client,
    converter: &converters::Service,
    path: &Path,
    original: Option<PathBuf>,
    online: bool,
) -> Result<Opened, Refusal> {
    let container = Content { name: file_name(path), bytes: Zeroizing::new(read(path)?) };
    let sign = container.bytes.clone();
    let mut signers = Vec::new();
    let (contents, beside) = match unwrap(client, container, online, 1, &mut signers) {
        Ok(files) => (files, None),
        Err(Refusal::OriginalNeeded) => {
            let (place, content, found) = with_original(client, path, &sign, original, online)?;
            signers = found;
            (vec![content], Some(place))
        }
        Err(e) => return Err(e),
    };
    let (mut pages, mut files) = (Vec::new(), Vec::new());
    for content in contents {
        let shown = show(converter, &content, beside.as_deref());
        files.push(FileInfo { name: content.name, size: content.bytes.len(), shown: shown.is_some() });
        pages.extend(shown);
    }
    let (report, summary) = report(Checked { name: file_name(path), size: sign.len(), time: now(), files, signers }).map_err(Refusal::Failed)?;
    Ok(Opened { pages, report, summary })
}

/// Перевіряє підпис `sign`, що лежить поруч із документом `path`.
/// `None` - цей підпис стосується іншої версії документа, а не цього файлу.
pub fn check_beside(client: &mut Client, path: &Path, sign: &Path, online: bool) -> Result<Option<(Input, Summary)>, Refusal> {
    let (bytes, document) = (read(sign)?, Zeroizing::new(read(path)?));
    if !is_signature(&bytes) {
        return Ok(None);
    }
    let mut signers = Vec::new();
    let container = Content { name: file_name(sign), bytes: Zeroizing::new(bytes.clone()) };
    match unwrap(client, container, online, 1, &mut signers) {
        Ok(files) if files.iter().any(|f| *f.bytes == *document) => {}
        Ok(_) => return Ok(None),
        Err(Refusal::OriginalNeeded) => match verify(client, &bytes, Some(&document), online)? {
            Verified::Files { signers: found, .. } => signers = found,
            Verified::OriginalNeeded => return Ok(None),
        },
        Err(e) => return Err(e),
    }
    let files = vec![FileInfo { name: file_name(path), size: document.len(), shown: true }];
    report(Checked { name: file_name(sign), size: bytes.len(), time: now(), files, signers }).map(Some).map_err(Refusal::Failed)
}

/// PDF зі змістом файлу; `None` - такий тип програма не показує.
fn show(converter: &converters::Service, content: &Content, beside: Option<&Path>) -> Option<Input> {
    let is_pdf = sniffer::sniff_bytes(&content.bytes) == FileKind::Pdf;
    if let (true, Some(path)) = (is_pdf, beside) {
        return Some(Input { path: path.into(), temporary: false });
    }
    let output = converters::temp_pdf().ok()?;
    if is_pdf {
        return fs::write(&output, &content.bytes).ok().map(|()| Input { path: output, temporary: true });
    }
    // Word і повідомлення про помилки мають бачити справжню назву, тому кладемо файл у власну папку.
    let dir = output.with_extension("kep");
    let safe: String = content.name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let source = dir.join(if safe.trim_matches(['.', ' ']).is_empty() { "file".into() } else { safe });
    let (tx, rx) = channel();
    let written = fs::create_dir_all(&dir).and_then(|()| fs::write(&source, &content.bytes));
    if written.is_ok() {
        converter.convert(vec![source], move |r| drop(tx.send(r)));
    }
    let result = rx.recv().ok().and_then(|mut r| r.pop()?.ok());
    let _ = fs::remove_dir_all(dir);
    result
}

fn report(checked: Checked) -> Result<(Input, Summary), String> {
    let pdf = report_page::render(&Fonts::sans()?, &checked)?;
    let failed = |e: std::io::Error| trf!("Не вдалося створити сторінку протоколу: {e}", "Could not create the report page: {e}");
    let path = converters::temp_pdf().map_err(failed)?;
    fs::write(&path, pdf).map_err(failed)?;
    Ok((Input { path, temporary: true }, summary(&checked.signers)))
}

fn summary(signers: &[Signer]) -> Summary {
    let rank = |s: &Signer| match s.status {
        Status::Valid => 0,
        Status::Unconfirmed => 1,
        Status::Invalid => 2,
    };
    // Перший серед найгірших: саме про нього треба сказати.
    let mut worst = &signers[0];
    for s in signers {
        if rank(s) > rank(worst) {
            worst = s;
        }
    }
    let name = if worst.name.is_empty() { tr!("невідомий підписувач", "unknown signer") } else { &worst.name };
    let more = if signers.len() > 1 { trf!(" та ще {}", " and {} more", signers.len() - 1) } else { String::new() };
    let text = match worst.status {
        Status::Valid => {
            let title = if signers.iter().all(|s| s.qualified) { tr!("КЕП перевірено", "Qualified signature verified") } else { tr!("Підпис перевірено", "Signature verified") };
            let date = worst.time.map(|t| format!(", {}", report_page::date_text(&t))).unwrap_or_default();
            format!("{title}: {name}{more} ({}{date})", worst.issuer)
        }
        Status::Unconfirmed => trf!("Підпис не підтверджено: {name}{more}. {}", "Signature not confirmed: {name}{more}. {}", lang::helper(&worst.note)),
        Status::Invalid => trf!("ПІДПИС НЕВІРНИЙ: {name}. {}", "INVALID SIGNATURE: {name}. {}", lang::helper(&worst.note)),
    };
    Summary { status: worst.status, text }
}

/// Назви ключів у контейнері JKS. Для інших файлів порожньо.
pub fn aliases(client: &mut Client, key: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(key).map(Zeroizing::new) else { return Vec::new() };
    match client.ask(&Request::Aliases, &[&bytes]) {
        Ok((Response::Aliases(names), _)) => names,
        _ => Vec::new(),
    }
}

/// Бібліотека вважає носіями ключів і диски з каталогами. Ключ із них відкривають як файл.
fn is_disk(kind: &str) -> bool {
    kind.contains("диск") || kind.starts_with("файлова система")
}

/// Прибирає власні параметри бібліотеки підпису з реєстру.
pub fn forget() {
    // SAFETY: розділ належить лише цій програмі; якщо його немає, нічого не відбувається.
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(kep_helper::SETTINGS_KEY)) };
}

/// Підключені токени й карти: тип носія та назва.
pub fn devices(client: &mut Client) -> Result<Vec<(String, String)>, String> {
    match client.ask(&Request::Media, &[]) {
        Ok((Response::Media(kinds), _)) => {
            Ok(kinds.into_iter().filter(|(kind, _)| !is_disk(kind)).flat_map(|(kind, devices)| devices.into_iter().map(move |d| (kind.clone(), d))).collect())
        }
        Ok(_) => Ok(Vec::new()),
        Err(e) => Err(e.text),
    }
}

/// Сертифікати поруч із файлом ключа: надавачі часто видають їх разом.
fn certificates_beside(key: &Path) -> Vec<Vec<u8>> {
    const MAX_SIZE: u64 = 4 << 20;
    let entries = key.parent().and_then(|dir| fs::read_dir(dir).ok()).into_iter().flatten().flatten();
    entries
        .filter(|e| auto_pair::has_extension(&e.path(), &["cer", "crt", "p7b"]) && e.metadata().is_ok_and(|m| m.len() < MAX_SIZE))
        .take(32)
        .filter_map(|e| fs::read(e.path()).ok())
        .collect()
}

/// Читає ключ і тримає його відкритим для `sign`. Повертає власника.
pub fn open_key(client: &mut Client, profile: &KepSettings, password: Zeroizing<String>) -> Result<Signer, Failure> {
    let failed = |text: String| Failure { trouble: Trouble::Other, text };
    let mut blobs = Vec::new();
    let key = match profile.key {
        KeyKind::File => {
            let path = Path::new(&profile.key_path);
            blobs.push(Zeroizing::new(fs::read(path).map_err(|e| failed(trf!("Не вдалося прочитати файл ключа: {e}", "Could not read the key file: {e}")))?));
            blobs.extend(certificates_beside(path).into_iter().map(Zeroizing::new));
            Key::File { alias: Some(profile.key_alias.clone()).filter(|a| !a.is_empty()) }
        }
        KeyKind::Device => Key::Media { kind: profile.media_kind.clone(), device: profile.media_device.clone() },
    };
    let authority = client::authorities(&client.store).iter().position(|a| a.issuer_cns.contains(&profile.authority));
    let blobs: Vec<&[u8]> = blobs.iter().map(|b| &b[..]).collect();
    match client.ask(&Request::OpenKey { key, password, authority }, &blobs)? {
        (Response::Owner(owner), _) => Ok(*owner),
        _ => Err(failed(tr!("Неочікувана відповідь бібліотеки підпису.", "Unexpected answer from the signature library.").into())),
    }
}

pub fn close_key(client: &mut Client) {
    let _ = client.ask(&Request::CloseKey, &[]);
}

/// Підписує `document` відкритим ключем і перевіряє результат, перш ніж його записувати.
pub fn sign(client: &mut Client, document: &[u8], format: Format, name: &str, timestamp: bool) -> Result<Zeroizing<Vec<u8>>, Failure> {
    let failed = |text: &str| Failure { trouble: Trouble::Other, text: text.into() };
    let request = Request::Sign { format, name: name.into(), timestamp };
    let signed = client.ask(&request, &[document])?.1.into_iter().next().ok_or_else(|| failed(tr!("Бібліотека не повернула підпису.", "The library did not return a signature.")))?;
    let original = (format == Format::Detached).then_some(document);
    let same = |files: &Blobs| original.is_some() || files.iter().any(|f| f[..] == *document);
    match verify(client, &signed, original, false) {
        Ok(Verified::Files { signers, files, .. }) if !is_bad(&signers) && same(&files) => Ok(signed),
        _ => Err(failed(tr!("Створений підпис не пройшов перевірки, файл не записано.", "The new signature did not pass verification, the file was not written."))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kep_crypto::auto_pair::sign_targets;

    /// Одноразовий ключ вигаданої особи від вигаданого надавача, пароль `test`.
    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/kep/");

    fn fixture(name: &str) -> Vec<u8> {
        fs::read(format!("{FIXTURES}{name}")).unwrap()
    }

    fn signer(name: &str, status: Status) -> Signer {
        Signer {
            status,
            name: name.into(),
            issuer: "КНЕДП «Приклад»".into(),
            serial: "58E2D9E7F900307B0400000058B43300".into(),
            time: Some([2026, 12, 25, 9, 5, 7]),
            qualified: true,
            ..Default::default()
        }
    }

    struct Bench {
        dir: PathBuf,
        client: Client,
        converter: converters::Service,
    }

    impl Bench {
        /// `None` - на цьому комп'ютері немає бібліотеки підпису.
        fn new(name: &str) -> Option<Self> {
            if !client::is_available() {
                eprintln!("EUSignCP.dll не встановлено, перевірку пропущено");
                return None;
            }
            let dir = std::env::temp_dir().join(format!("pdfws-kep-{name}-{}", std::process::id()));
            fs::create_dir_all(dir.join("store/certificates")).unwrap();
            fs::write(dir.join("store/certificates/ca.cer"), fixture("ca.der")).unwrap();
            fs::create_dir_all(dir.join("ключ")).unwrap();
            fs::write(dir.join("ключ/key.pfx"), fixture("key.bin")).unwrap();
            fs::write(dir.join("ключ/user.cer"), fixture("user.der")).unwrap();
            Some(Self { client: Client::new(dir.join("store")), dir, converter: converters::Service::start() })
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.dir.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }

        fn open_key(&mut self, password: &str) -> Result<Signer, Failure> {
            let key_path = self.dir.join("ключ/key.pfx").to_string_lossy().into_owned();
            open_key(&mut self.client, &KepSettings { key_path, ..Default::default() }, Zeroizing::new(password.into()))
        }

        /// Сторінки, протокол і підсумок; без мережі.
        fn open(&mut self, path: &Path) -> Result<(Vec<Vec<u8>>, String, Summary), Refusal> {
            let opened = super::open(&mut self.client, &self.converter, path, None, false)?;
            let take = |input: &Input| {
                let bytes = fs::read(&input.path).unwrap();
                if input.temporary {
                    fs::remove_file(&input.path).unwrap();
                }
                bytes
            };
            let pages = opened.pages.iter().map(take).collect();
            Ok((pages, text_of(&take(&opened.report)), opened.summary))
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Увесь текст PDF.
    fn text_of(pdf: &[u8]) -> String {
        let doc = lopdf::Document::load_mem(pdf).unwrap();
        let pages: Vec<u32> = doc.get_pages().into_keys().collect();
        doc.extract_text(&pages).unwrap()
    }

    #[test]
    fn report_lists_every_signer() {
        let mut signers = vec![signer("Перший Іван", Status::Valid), signer("Другий Петро", Status::Invalid)];
        signers[0].protected_key = true;
        signers[0].time_source = kep_helper::TimeSource::Tsp;
        signers[1].note = "Невірний підпис ".repeat(20);
        signers.extend((3..7).map(|i| signer(&format!("Особа №{i}"), Status::Unconfirmed)));
        let files = vec![FileInfo { name: "Заява.pdf".into(), size: 145_306, shown: true }];
        let checked = Checked { name: "Заява.pdf.p7s".into(), size: 149_094, time: [2026, 12, 25, 21, 0, 9], files, signers };
        let pdf = report_page::render(&Fonts::sans().unwrap(), &checked).unwrap();
        let doc = lopdf::Document::load_mem(&pdf).unwrap();
        assert!((2..=3).contains(&doc.get_pages().len()));
        let text = text_of(&pdf);
        for part in [
            "Дата та час: 21:00:09 25.12.2026", "Назва файлу з підписом: Заява.pdf.p7s", "Розмір файлу з підписом: 145.6 КБ",
            "Розмір файлу без підпису: 141.9 КБ", "Підпис створено та перевірено успішно. Цілісність даних підтверджено",
            "Підпис не підтверджено.", "Підпис невірний. Невірний підпис", "Підписувач: Перший Іван", "Другий Петро", "Підпис 6 з 6", "Особа №6",
            "09:05:07 25.12.2026", "Тип підпису: Кваліфікований", "Тип носія особистого ключа: Захищений",
        ] {
            assert!(text.contains(part), "немає «{part}» у {text}");
        }
        // Перевіряла ця програма: чужої назви в протоколі бути не може.
        assert!(!text.contains("Онлайн сервіс") && !text.contains("Версія від"));
    }

    #[test]
    fn summary_names_the_worst_signer() {
        let one = summary(&[signer("Іван", Status::Valid)]);
        assert_eq!((one.status, one.text.as_str()), (Status::Valid, "КЕП перевірено: Іван (КНЕДП «Приклад», 25.12.2026)"));
        let mut bad = signer("Петро", Status::Invalid);
        bad.note = "Невірний підпис".into();
        let two = summary(&[signer("Іван", Status::Unconfirmed), bad, signer("Ольга", Status::Valid)]);
        assert_eq!((two.status, two.text.as_str()), (Status::Invalid, "ПІДПИС НЕВІРНИЙ: Петро. Невірний підпис"));
    }

    #[test]
    fn own_signature_is_verified_in_every_format() {
        let Some(mut bench) = Bench::new("sign") else { return };
        let document = fixture("document.pdf");
        assert_eq!(bench.open_key("не той").unwrap_err().trouble, Trouble::Password);
        assert_eq!(bench.open_key("test").unwrap().name, "Вигаданий Тарас Іванович");
        let path = bench.file("Наказ № 7.pdf", &document);
        let mut signed = Vec::new();
        for format in [Format::Enveloped, Format::Detached, Format::Asic] {
            let targets = sign_targets(&path, format, true);
            let bytes = sign(&mut bench.client, &document, format, &targets.name, false).unwrap();
            fs::write(&targets.sign, &bytes).unwrap();
            if let Some(copy) = &targets.document {
                fs::write(copy, &document).unwrap();
            }
            let (pages, report, summary) = bench.open(&targets.sign).ok().unwrap();
            assert!(pages.len() == 1 && pages[0] == document, "{format:?}");
            // Вигаданий надавач не має сервера статусів, тож до зеленої позначки не доходить.
            assert_eq!(summary.status, Status::Unconfirmed, "{format:?}: {}", summary.text);
            assert!(report.contains("П.І.Б.: Вигаданий Тарас Іванович") && report.contains("Алгоритм підпису: ECDSA"), "{report}");
            let kind = match format {
                Format::Enveloped => "(CAdES enveloped)",
                Format::Detached => "(CAdES detached)",
                Format::Asic => "(ASiC-E)",
            };
            assert!(report.contains(kind) && report.contains("Базовий (CAdES-BES)"), "{report}");
            if let Some(dir) = std::env::var_os("PDFWS_REPORT") {
                let opened = super::open(&mut bench.client, &bench.converter, &targets.sign, None, false).ok().unwrap();
                fs::copy(&opened.report.path, Path::new(&dir).join(format!("{format:?}.pdf"))).unwrap();
            }
            signed.push(targets.sign);
        }
        close_key(&mut bench.client);
        assert!(sign(&mut bench.client, &document, Format::Asic, "a.pdf", false).is_err());

        // Підпис поруч: для цього самого файлу, для іншої його версії, для зіпсованого.
        let beside = |bench: &mut Bench, path: &Path, sign: &Path| {
            let found = check_beside(&mut bench.client, path, sign, false).ok().unwrap()?;
            fs::remove_file(found.0.path).unwrap();
            Some(found.1.status)
        };
        assert_eq!(beside(&mut bench, &path, &signed[0]), Some(Status::Unconfirmed));
        assert_eq!(beside(&mut bench, &path, &signed[1]), Some(Status::Unconfirmed));
        let changed = bench.file("змінений.pdf", &[&document[..], b"\n"].concat());
        assert_eq!(beside(&mut bench, &changed, &signed[0]), None);
        assert_eq!(beside(&mut bench, &changed, &signed[1]), Some(Status::Invalid));
    }

    #[test]
    fn disks_are_not_tokens() {
        assert!(["гнучкий диск", "з'ємний диск", "оптичний диск", "файлова система (каталоги системи)"].into_iter().all(is_disk));
        assert!(!["е.ключ ІІТ Алмаз-1К", "ID-карта громадянина (БЕН)", "криптомод. ІІТ Гряда-301"].into_iter().any(is_disk));
        let Some(mut bench) = Bench::new("devices") else { return };
        assert!(devices(&mut bench.client).unwrap().iter().all(|(kind, _)| !is_disk(kind)));
    }

    #[test]
    fn nested_and_unusual_containers() {
        let Some(mut bench) = Bench::new("nested") else { return };
        bench.open_key("test").unwrap();
        let put = |bench: &mut Bench, name: &str, bytes: &[u8], format, inner: &str| {
            let signed = sign(&mut bench.client, bytes, format, inner, false).unwrap();
            bench.file(name, &signed)
        };
        // Два підписи: контейнер у контейнері.
        let document = fixture("document.pdf");
        let first = put(&mut bench, "Лист.pdf.p7s", &document, Format::Enveloped, "");
        let inner = fs::read(&first).unwrap();
        let second = put(&mut bench, "Лист.asice", &inner, Format::Asic, "Лист.pdf.p7s");
        let (pages, report, _) = bench.open(&second).ok().unwrap();
        assert!(pages[0] == document && report.contains("Підпис 2") && !report.contains("Підпис 3"), "{report}");
        assert!(report.contains("Лист.pdf"), "{report}");

        // Текст стає сторінкою, а невідомий тип - лише рядком протоколу.
        let text = put(&mut bench, "Довідка.txt.p7s", "Видана для пред'явлення".as_bytes(), Format::Enveloped, "");
        let (pages, ..) = bench.open(&text).ok().unwrap();
        assert!(text_of(&pages[0]).contains("Видана для пред'явлення"));
        let table = put(&mut bench, "Звіт.xlsx.p7s", b"PK\x03\x04 table", Format::Enveloped, "");
        let (pages, report, _) = bench.open(&table).ok().unwrap();
        assert!(pages.is_empty() && report.contains("Звіт.xlsx"), "{report}");

        // Окремий підпис: без оригіналу, з чужим єдиним файлом і зі справжнім.
        let lone = put(&mut bench, "підпис.p7s", &document, Format::Detached, "");
        assert!(matches!(bench.open(&lone), Err(Refusal::OriginalNeeded)));
        let guess = bench.file("щось інше.pdf", &[&document[..], b"\n"].concat());
        assert!(matches!(bench.open(&lone), Err(Refusal::OriginalNeeded)));
        fs::write(&guess, &document).unwrap();
        assert!(bench.open(&lone).ok().unwrap().0[0] == document);
        let broken = bench.file("битий.p7s", &inner[..inner.len() / 2]);
        assert!(matches!(bench.open(&broken), Err(Refusal::Failed(_))));
    }
}
