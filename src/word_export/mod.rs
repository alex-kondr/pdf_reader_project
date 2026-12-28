//! Збереження документа у Word: текст сторінок, розпізнаний зі сканів, абзацами й таблицями.
//!
//! Картинки, печатки й підписи до нового файлу не потрапляють: це саме текст, який можна правити.

mod docx;
mod layout;

use crate::{
    ocr_lasso::{
        pages::workers,
        sheet::{Sheet, SheetReader, median},
    },
    pdf_engine::{EngineEvent, ScanPage, page_model::Page},
    printing::Failure,
    text_store::Reading,
};
use std::{
    fs,
    io::BufWriter,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

/// Звідки беруться сторінки і куди йде розпізнане.
pub struct Source<Ask, Known, Learn> {
    /// Текст сторінки, а з `ScanPage` - її зображення.
    pub ask: Ask,
    pub known: Known,
    pub learn: Learn,
}

/// Скільки сторінок прочитати не вдалося.
pub type Unread = usize;

/// Пише `pages` у файл `target`. `dir` - папка з бібліотеками розпізнавання.
pub fn run<Ask, Known, Learn>(
    pages: &[Page],
    target: &Path,
    dir: &Path,
    source: &Source<Ask, Known, Learn>,
    cancel: &AtomicBool,
    progress: impl Fn(usize, usize) + Sync,
) -> Result<Unread, Failure>
where
    Ask: Fn(Page, Option<ScanPage>) -> Result<EngineEvent, Failure> + Sync,
    Known: Fn(&ScanPage) -> Option<Reading> + Sync,
    Learn: Fn(&ScanPage, &Reading) + Sync,
{
    // Дізнатися, що файл зайнято, краще до розпізнавання, а не після нього.
    if target.exists() {
        fs::OpenOptions::new().write(true).open(target).map_err(|e| busy(target, &e))?;
    }
    let total = pages.len();
    progress(0, total);
    let share = workers().min(total).max(1);
    let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let sheets: Mutex<Vec<Option<Result<Sheet, String>>>> = Mutex::new((0..total).map(|_| None).collect());
    let stopped: Mutex<Option<Failure>> = Mutex::new(None);
    let work = || {
        // SAFETY: псевдодескриптор власного потоку.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        let mut reader = SheetReader::new(dir.into(), share);
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= total || stopped.lock().unwrap().is_some() {
                return;
            }
            let result = if cancel.load(Ordering::Relaxed) { Err(Failure::Cancelled) } else { read(pages[i], &mut reader, source) };
            match result {
                Ok(sheet) => sheets.lock().unwrap()[i] = Some(sheet),
                Err(failure) => {
                    stopped.lock().unwrap().get_or_insert(failure);
                    return;
                }
            }
            progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
        }
    };
    std::thread::scope(|scope| (0..share).for_each(|_| drop(scope.spawn(work))));
    if let Some(failure) = stopped.into_inner().unwrap() {
        return Err(failure);
    }

    let (mut leaves, mut unread, mut error): (Vec<layout::Leaf>, _, _) = (Vec::new(), 0, None);
    let sheets = sheets.into_inner().unwrap();
    let sizes = sheets.iter().flatten().flatten().map(|s| layout::body_size(&s.lines)).filter(|s| *s > 0.0);
    let usual = median(sizes.collect());
    for (i, sheet) in sheets.into_iter().enumerate() {
        let sheet = match sheet {
            Some(Ok(sheet)) => sheet,
            Some(Err(e)) => {
                (unread, error) = (unread + 1, error.or(Some(e)));
                continue;
            }
            None => continue,
        };
        let mut leaf = layout::arrange(sheet, usual, (total > 1).then_some(i + 1));
        if let Some(previous) = leaves.last_mut() {
            leaf.joined = layout::continue_leaf(previous, &mut leaf);
        }
        if !leaf.blocks.is_empty() {
            leaves.push(leaf);
        }
    }
    if leaves.is_empty() {
        let none = || tr!("У документі не знайдено тексту.", "No text was found in the document.").into();
        return Err(Failure::Failed(error.unwrap_or_else(none)));
    }
    write(target, &leaves).map_err(|e| busy(target, &e))?;
    Ok(unread)
}

/// `Ok(Err)` - сторінку прочитати не вдалося, але решту можна.
fn read<Ask, Known, Learn>(page: Page, reader: &mut SheetReader, source: &Source<Ask, Known, Learn>) -> Result<Result<Sheet, String>, Failure>
where
    Ask: Fn(Page, Option<ScanPage>) -> Result<EngineEvent, Failure>,
    Known: Fn(&ScanPage) -> Option<Reading>,
    Learn: Fn(&ScanPage, &Reading),
{
    let EngineEvent::Searchable { text: own, scan, .. } = (source.ask)(page, None)? else { return Ok(Ok(Sheet::default())) };
    if own.is_empty() && scan.is_none() {
        return Ok(Ok(Sheet::default()));
    }
    // Лінії таблиць видно лише на зображенні, тому воно потрібне й сторінкам із власним текстом.
    let picture = scan.unwrap_or(ScanPage { key: [0; 32], turn: 0 });
    let EngineEvent::Pictured { image: Some(image), size, .. } = (source.ask)(page, Some(picture))? else {
        return Ok(Err(tr!("Сторінку не вдалося намалювати.", "The page could not be drawn.").into()));
    };
    let reading = match scan {
        None => None,
        Some(scan) => match (source.known)(&scan) {
            Some(reading) => Some(reading),
            None => match reader.recognize(&image, size) {
                Ok(reading) => {
                    (source.learn)(&scan, &reading);
                    Some(reading)
                }
                // Без розпізнавання лишається власний текст, якщо він є.
                Err(e) if own.letters().0 == 0 => return Ok(Err(e)),
                Err(_) => None,
            },
        },
    };
    Ok(reader.read(&image, size, &own, reading.as_ref()))
}

/// Спершу поруч, а потім на місце: обірваний запис не зіпсує попереднього файлу.
fn write(target: &Path, leaves: &[layout::Leaf]) -> std::io::Result<()> {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary: PathBuf = target.with_file_name(name);
    let written = fs::File::create(&temporary)
        .and_then(|file| docx::write(BufWriter::new(file), leaves))
        .and_then(|()| fs::rename(&temporary, target));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn busy(target: &Path, error: &std::io::Error) -> Failure {
    /// Файл відкрила інша програма.
    const SHARING_VIOLATION: i32 = 32;
    let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
    Failure::Failed(if error.raw_os_error() == Some(SHARING_VIOLATION) || error.kind() == std::io::ErrorKind::PermissionDenied {
        trf!("Не вдалося записати «{name}». Закрийте цей файл у Word або оберіть іншу назву.", "Could not write “{name}”. Close this file in Word or choose another name.")
    } else {
        trf!("Не вдалося записати «{name}»: {error}", "Could not write “{name}”: {error}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{Engine, Input, PDFIUM_TESTS, page_model::main_pages};
    use std::{io::Read, sync::mpsc::channel};

    fn document_xml(path: &Path) -> String {
        let mut zip = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let mut text = String::new();
        zip.by_name("word/document.xml").unwrap().read_to_string(&mut text).unwrap();
        text
    }

    /// Звичайний текст, сторінка з битим шрифтом і скан - усе стає текстом Word.
    #[test]
    fn scans_and_text_become_a_word_file() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let libs = Path::new(env!("CARGO_MANIFEST_DIR")).join("libs");
        let (events, received) = channel();
        let engine = Engine::start(libs.join("pdfium.dll"), move |e| drop(events.send(e)));
        // Для перевірки на іншому файлі його шлях можна передати змінною середовища.
        let file = std::env::var_os("PDF_WORKSTATION_WORD_FROM").map_or(libs.join("../tests/fixtures/text_and_scan.pdf"), PathBuf::from);
        engine.open("d".into(), Input { path: file.clone(), temporary: false }, None);
        let EngineEvent::Opened { info, .. } = received.recv().unwrap() else { panic!("не відкрився") };
        let received = Mutex::new(received);
        // Тут запити йдуть по одному, у програмі їх розрізняє номер.
        let ask = |page, picture| {
            let received = received.lock().unwrap();
            engine.look_up("d".into(), page, 5, picture, true);
            Ok(received.iter().find(|e| matches!(e, EngineEvent::Searchable { token: 5, .. } | EngineEvent::Pictured { token: 5, .. })).unwrap())
        };
        let dir = std::env::temp_dir().join(format!("pdfws-export-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("лист.docx");
        let learned = AtomicUsize::new(0);
        let source = Source { ask, known: |_: &ScanPage| None, learn: |_: &ScanPage, _: &Reading| { learned.fetch_add(1, Ordering::Relaxed); } };
        let seen = Mutex::new(Vec::new());
        let start = std::time::Instant::now();
        let pages = main_pages(info.sizes.len());
        let unread = run(&pages, &target, &libs, &source, &AtomicBool::new(false), |done, _| seen.lock().unwrap().push(done)).unwrap();
        println!("{} стор., {} мс", pages.len(), start.elapsed().as_millis());
        assert_eq!(unread, 0);
        if std::env::var_os("PDF_WORKSTATION_WORD_FROM").is_none() {
            assert_eq!((learned.load(Ordering::Relaxed), seen.lock().unwrap().len()), (2, 4));
            let text = document_xml(&target);
            for expected in ["Заява про щорічну відпустку", "№ 157/26-Вх", "NOT COPY THIS"] {
                assert!(text.contains(expected), "немає «{expected}» у:\n{text}");
            }
            // Файл, який тримає Word, не псується, а про причину сказано.
            use std::os::windows::fs::OpenOptionsExt;
            let held = fs::OpenOptions::new().read(true).share_mode(1).open(&target).unwrap();
            let again = run(&pages, &target, &libs, &source, &AtomicBool::new(false), |_, _| {});
            assert!(matches!(&again, Err(Failure::Failed(e)) if e.contains("Word")), "{again:?}");
            drop(held);
            assert_eq!(run(&pages, &target, &libs, &source, &AtomicBool::new(true), |_, _| {}), Err(Failure::Cancelled));
            assert_eq!(document_xml(&target), text);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "тимчасових файлів не лишилося");
        }
        if let Some(copy) = std::env::var_os("PDF_WORKSTATION_WORD_TO") {
            fs::copy(&target, copy).unwrap();
        }
        engine.close("d".into());
        engine.stop();
        fs::remove_dir_all(dir).unwrap();
    }
}
