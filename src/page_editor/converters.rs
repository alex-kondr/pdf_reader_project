//! Перетворення файлів на PDF у фоновому потоці: зображення - власноруч, Word - через сам Word.

use super::{images, word::Word, word_guard};
use crate::{
    branding,
    kep_crypto::auto_pair,
    pdf_engine::{
        Input,
        sniffer::{self, FileKind},
    },
    pdf_writer,
};
use std::{
    fs::{self, File},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc::{Sender, channel},
    },
    thread,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

type Done = Box<dyn FnOnce(Vec<Result<Input, String>>) + Send>;

struct Job {
    files: Vec<PathBuf>,
    done: Done,
}

pub struct Service {
    jobs: Sender<Job>,
}

impl Service {
    pub fn start() -> Self {
        let (jobs, queue) = channel::<Job>();
        thread::Builder::new()
            .name("converter".into())
            .spawn(move || {
                // SAFETY: COM цього потоку живе до завершення програми.
                let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                for Job { files, done } in queue {
                    // Один прихований Word на весь набір; `Drop` закриває його й після паніки.
                    let mut word = None;
                    let convert = |f: &PathBuf| {
                        prepare(f, &mut word).map_err(|e| {
                            format!("{}: {e}", f.file_name().unwrap_or_default().to_string_lossy())
                        })
                    };
                    let results = files.iter().map(convert).collect();
                    done(results);
                }
            })
            .expect("не вдалося створити потік конвертації");
        Self { jobs }
    }

    /// Готує файли для рушія PDF у тому самому порядку. `done` викликається в потоці конвертації.
    pub fn convert(&self, files: Vec<PathBuf>, done: impl FnOnce(Vec<Result<Input, String>>) + Send + 'static) {
        let _ = self.jobs.send(Job { files, done: Box::new(done) });
    }
}

fn prepare(path: &Path, word: &mut Option<Word>) -> Result<Input, String> {
    let kind = File::open(path)
        .and_then(|mut f| sniffer::sniff(&mut f))
        .map_err(|e| trf!("не вдалося прочитати файл ({e}).", "could not read the file ({e})."))?;
    match kind {
        FileKind::Pdf => return Ok(Input { path: path.into(), temporary: false }),
        FileKind::Image | FileKind::Docx | FileKind::LegacyWord => {}
        FileKind::Unknown if auto_pair::has_extension(path, &["txt", "xml", "csv"]) => {}
        // Підписи розбирає `kep_crypto` ще до конвертації.
        FileKind::Cms | FileKind::Asic | FileKind::Unknown => return Err(tr!("непідтримуваний тип файлу.", "unsupported file type.").into()),
    }
    let output = temp_pdf().map_err(|e| trf!("не вдалося створити тимчасовий файл ({e}).", "could not create a temporary file ({e})."))?;
    let result = match kind {
        FileKind::Image => images::to_pdf(path, &output),
        FileKind::Unknown => text_to_pdf(path, &output),
        _ => guarded_word_to_pdf(path, kind, &output, word),
    };
    match result {
        Ok(()) => Ok(Input { path: output, temporary: true }),
        Err(e) => {
            let _ = fs::remove_file(&output);
            Err(e)
        }
    }
}

/// Новий шлях для тимчасового PDF.
pub fn temp_pdf() -> std::io::Result<PathBuf> {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(branding::APP_DATA_DIR);
    fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}-{}.pdf", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed))))
}

fn text_to_pdf(path: &Path, output: &Path) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| trf!("не вдалося прочитати файл ({e}).", "could not read the file ({e})."))?;
    let text = pdf_writer::decode_text(&bytes).ok_or(tr!("непідтримуваний тип файлу.", "unsupported file type."))?;
    fs::write(output, pdf_writer::text_to_pdf(&text)?).map_err(|e| trf!("не вдалося створити тимчасовий файл ({e}).", "could not create a temporary file ({e})."))
}

/// Word бачить лише файл, з якого прибрано зовнішні адреси.
fn guarded_word_to_pdf(path: &Path, kind: FileKind, output: &Path, word: &mut Option<Word>) -> Result<(), String> {
    let copy = output.with_extension("docx");
    let changed = word_guard::prepare(path, kind, &copy)?;
    let result = word_to_pdf(if changed { &copy } else { path }, output, word);
    let _ = fs::remove_file(copy);
    result
}

fn word_to_pdf(path: &Path, output: &Path, word: &mut Option<Word>) -> Result<(), String> {
    if word.is_none() {
        match Word::start() {
            Ok(started) => *word = Some(started),
            // Word не встановлено.
            Err(_) if libre_office().is_some() => return libre_office_to_pdf(path, output),
            Err(e) => return Err(trf!("для файлів Word потрібен Microsoft Word або LibreOffice ({e}).", "Word files need Microsoft Word or LibreOffice ({e}).")),
        }
    }
    let result = word.as_ref().map_or(Ok(()), |w| w.export_pdf(path, output));
    if result.is_err() {
        // Після збою наступному файлу потрібен новий Word.
        *word = None;
    }
    result
}

fn libre_office() -> Option<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join(r"LibreOffice\program\soffice.exe"))
        .find(|p| p.is_file())
}

/// Окремий профіль LibreOffice: макроси вимкнено, посилання самі не оновлюються.
const LIBRE_OFFICE_SAFE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Writer/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>0</value></prop></item>
</oor:items>"#;

fn file_url(path: &Path) -> String {
    let mut url = "file:///".to_owned();
    for b in path.to_string_lossy().replace('\\', "/").bytes() {
        if b.is_ascii_alphanumeric() || b"/:-._~".contains(&b) {
            url.push(b.into());
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

fn libre_office_to_pdf(path: &Path, output: &Path) -> Result<(), String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let program = libre_office().ok_or(tr!("LibreOffice не знайдено.", "LibreOffice was not found."))?;
    // Власна папка: LibreOffice сам називає результат за іменем джерела.
    let dir = output.with_extension("dir");
    let profile = dir.join("profile");
    let user = profile.join("user");
    fs::create_dir_all(&user)
        .and_then(|()| fs::write(user.join("registrymodifications.xcu"), LIBRE_OFFICE_SAFE))
        .map_err(|e| trf!("не вдалося створити тимчасовий файл ({e}).", "could not create a temporary file ({e})."))?;
    let run = Command::new(program)
        .arg(format!("-env:UserInstallation={}", file_url(&profile)))
        .args(["--headless", "--norestore", "--convert-to", "pdf", "--outdir"])
        .arg(&dir)
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let made = dir.join(path.with_extension("pdf").file_name().unwrap_or_default());
    let result = match run {
        Ok(_) if made.is_file() => fs::rename(&made, output).map_err(|e| e.to_string()),
        Ok(status) => Err(trf!("LibreOffice не зміг перетворити файл ({status}).", "LibreOffice could not convert the file ({status}).")),
        Err(e) => Err(trf!("не вдалося запустити LibreOffice ({e}).", "could not start LibreOffice ({e}).")),
    };
    let _ = fs::remove_dir_all(dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{Engine, EngineEvent, PDFIUM_TESTS, RenderRequest, page_model::Page};
    use std::sync::mpsc::Receiver;

    const LIBS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/libs/pdfium.dll");

    fn convert(files: &[&Path]) -> Vec<Result<Input, String>> {
        let (tx, rx) = channel();
        let service = Service::start();
        service.convert(files.iter().map(|p| p.to_path_buf()).collect(), move |r| tx.send(r).unwrap());
        let results = rx.recv().unwrap();
        // Наступне завдання починається, лише коли Word попереднього закрито: інакше він пережив би тест.
        let (tx, rx) = channel();
        service.convert(Vec::new(), move |_| tx.send(()).unwrap());
        rx.recv().unwrap();
        results
    }

    fn next(events: &Receiver<EngineEvent>) -> EngineEvent {
        events.recv_timeout(std::time::Duration::from_secs(30)).unwrap()
    }

    /// Чи темний піксель у цій точці сторінки, пункти від лівого верхнього кута.
    fn dark(engine: &Engine, events: &Receiver<EngineEvent>, page: Page, size: [f32; 2], at: [f32; 2]) -> bool {
        let full = size.map(|v| v.round() as u32);
        let crop = [at[0] as u32, at[1] as u32, 1, 1];
        engine.set_wanted(vec![RenderRequest { doc: "d".into(), page, full, crop, thumb: false }]);
        let EngineEvent::Rendered(image) = next(events) else { panic!("очікувався рендер") };
        image.rgba[0] < 100
    }

    #[test]
    fn images_become_a4_pages() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("pdfws-images-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // Знято боком: темний лівий верхній кут має опинитися праворуч угорі.
        let photo = dir.join("фото.jpg");
        let pixels: Vec<u8> =
            (0..800 * 600).flat_map(|i| if i % 800 < 200 && i / 800 < 200 { [0; 3] } else { [230; 3] }).collect();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90).encode(&pixels, 800, 600, jpeg_encoder::ColorType::Rgb).unwrap();
        let exif = b"\xFF\xE1\x00\x22Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        fs::write(&photo, [&jpeg[..2], exif, &jpeg[2..]].concat()).unwrap();
        let broken = dir.join("broken.png");
        fs::write(&broken, b"\x89PNG\r\n").unwrap();
        let tiff = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pages.tif");

        let results = convert(&[&photo, &broken, &tiff]);
        assert!(results[1].as_ref().is_err_and(|e| e.starts_with("broken.png: ")), "{:?}", results[1]);
        let outputs: Vec<PathBuf> = results.iter().flatten().map(|i| i.path.clone()).collect();
        // JPEG вкладено без перекодування.
        let pdf = fs::read(&outputs[0]).unwrap();
        assert!(pdf.windows(200).any(|w| w == &jpeg[jpeg.len() - 200..]));

        let (tx, events) = channel();
        let engine = Engine::start(LIBS.into(), move |e| drop(tx.send(e)));
        engine.open("d".into(), results[0].clone().unwrap(), None);
        let EngineEvent::Opened { info, .. } = next(&events) else { panic!("PDF із зображення не відкрився") };
        assert!(info.sizes.len() == 1 && info.sizes[0][0] < info.sizes[0][1], "{:?}", info.sizes);
        engine.attach("d".into(), 7, results);
        let EngineEvent::Attached { sources, errors, .. } = next(&events) else { panic!() };
        // Перший тимчасовий файл уже спожито відкриттям, тому друга спроба дає помилку.
        assert_eq!((sources.len(), errors.len()), (1, 2));
        let tiff_sizes = &sources[0].1;
        assert!(tiff_sizes[0][0] < tiff_sizes[0][1] && tiff_sizes[1][0] > tiff_sizes[1][1], "{tiff_sizes:?}");
        assert!(outputs.iter().all(|p| !p.exists()), "тимчасові файли мають зникнути");

        let [w, h] = info.sizes[0];
        let look = |page, size, at| dark(&engine, &events, page, size, at);
        // 600 x 800 пікселів показано як 595 x 793 пункти посередині аркуша.
        assert!(look(Page::main(0), [w, h], [w - 40.0, 60.0]) && !look(Page::main(0), [w, h], [40.0, 60.0]));
        // Чорний прямокутник (20..120, 20..60) першого кадру TIFF у масштабі 1.
        let first = Page { source: sources[0].0, index: 0, turn: 0 };
        let corner = [(tiff_sizes[0][0] - 400.0) / 2.0, (tiff_sizes[0][1] - 560.0) / 2.0];
        assert!(look(first, tiff_sizes[0], [corner[0] + 70.0, corner[1] + 40.0]));
        assert!(!look(first, tiff_sizes[0], [corner[0] + 200.0, corner[1] + 40.0]));
        engine.close("d".into());
        while !matches!(next(&events), EngineEvent::Closed { .. }) {}
        fs::remove_dir_all(dir).unwrap();
    }

    /// Справжній Word. На комп'ютері без нього перевіряти нічого.
    #[test]
    fn word_document_keeps_text() {
        let dir = std::env::temp_dir().join(format!("pdfws-word-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rtf = dir.join("Лист №1.rtf");
        fs::write(&rtf, r"{\rtf1\ansi\ansicpg1251{\fonttbl{\f0 Times New Roman;}}\f0\fs28 Page one\page Page two}").unwrap();
        let bad = dir.join("notes.bin");
        fs::write(&bad, "просто текст").unwrap();
        let mut results = convert(&[&bad, &rtf]);
        let good = results.pop().unwrap();
        if good.as_ref().is_err_and(|e| e.contains("потрібен Microsoft Word")) {
            eprintln!("Word не встановлено, перевірку пропущено");
            return;
        }
        assert!(results[0].is_err());
        let output = good.unwrap().path;

        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, events) = channel();
        let engine = Engine::start(LIBS.into(), move |e| drop(tx.send(e)));
        engine.open("d".into(), Input { path: output, temporary: true }, None);
        let EngineEvent::Opened { info, .. } = next(&events) else { panic!("PDF із Word не відкрився") };
        assert_eq!(info.sizes.len(), 2);
        engine.load_text("d".into(), Page::main(1));
        let EngineEvent::Text { text, .. } = next(&events) else { panic!() };
        assert_eq!(text.text(0..usize::MAX).trim(), "Page two");
        engine.close("d".into());
        while !matches!(next(&events), EngineEvent::Closed { .. }) {}
        fs::remove_dir_all(dir).unwrap();
    }

    /// Документ Word, який просить завантажити шаблон і картинку, не дістається до сервера.
    #[test]
    fn word_does_not_reach_the_network() {
        use std::{io::Write, net::TcpListener};
        const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let address = format!("http://{}", server.local_addr().unwrap());
        let dir = std::env::temp_dir().join(format!("pdfws-guard-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("лист.docx");
        let mut zip = zip::ZipWriter::new(File::create(&file).unwrap());
        let mut part = |name: &str, text: String| {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        };
        let main = "application/vnd.openxmlformats-officedocument.wordprocessingml";
        part("[Content_Types].xml", format!(
            r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="{main}.document.main+xml"/><Override PartName="/word/settings.xml" ContentType="{main}.settings+xml"/></Types>"#
        ));
        let links = |items: &str| format!(r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{items}</Relationships>"#);
        part("_rels/.rels", links(&format!(r#"<Relationship Id="rId1" Type="{REL}/officeDocument" Target="word/document.xml"/>"#)));
        part("word/_rels/document.xml.rels", links(&format!(
            r#"<Relationship Id="rId2" Type="{REL}/settings" Target="settings.xml"/><Relationship Id="rId9" Type="{REL}/image" Target="{address}/p.png" TargetMode="External"/>"#
        )));
        part("word/_rels/settings.xml.rels", links(&format!(r#"<Relationship Id="rId1" Type="{REL}/attachedTemplate" Target="{address}/t.dotm" TargetMode="External"/>"#)));
        let space = format!(r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="{REL}""#);
        part("word/settings.xml", format!(r#"<?xml version="1.0"?><w:settings {space}><w:attachedTemplate r:id="rId1"/></w:settings>"#));
        part("word/document.xml", format!(
            r#"<?xml version="1.0"?><w:document {space} xmlns:v="urn:schemas-microsoft-com:vml"><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p><w:p><w:r><w:pict><v:shape style="width:50pt;height:50pt"><v:imagedata r:id="rId9"/></v:shape></w:pict></w:r></w:p></w:body></w:document>"#
        ));
        zip.finish().unwrap();
        let rtf = dir.join("лист.rtf");
        fs::write(&rtf, format!(r"{{\rtf1{{\*\template {address}/t.dotm}}Hello}}")).unwrap();

        let results = convert(&[&file, &rtf]);
        assert!(results[1].as_ref().is_err_and(|e| e.contains("зовнішньої адреси")), "{:?}", results[1]);
        assert!(server.accept().is_err(), "Word звернувся до сервера");
        match &results[0] {
            Ok(input) => fs::remove_file(&input.path).unwrap(),
            Err(e) => assert!(e.contains("потрібен Microsoft Word"), "{e}"),
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
