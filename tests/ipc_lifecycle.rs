//! Запускає справжній .exe і перевіряє інваріанти IPC з боку зовнішнього автоматизатора.
//! Кожен тест має власну директорію даних і власне ім'я каналу.

#[allow(dead_code)]
#[path = "../src/win_pipe.rs"]
mod win_pipe;

use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc,
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};
use win_pipe::{LineReader, Pipe};

const TIMEOUT: Duration = Duration::from_secs(20);
const VIRTUAL_PRINTER: &str = "Microsoft Print to PDF";

struct Env {
    dir: PathBuf,
    pipe: String,
    children: Vec<Child>,
}

impl Env {
    fn new(name: &str, mode: &str) -> Self {
        let pipe = format!("pdfws-test-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&pipe);
        fs::create_dir_all(&dir).unwrap();
        // Друкувати дозволено лише на віртуальному принтері, і то у файл.
        let settings = json!({"window_mode": mode, "pipe_name": pipe, "a6_printer": VIRTUAL_PRINTER,
            "auto_intercept_a6": name.starts_with("a6"), "window": {"width": 700.0, "height": 600.0, "maximized": false}});
        fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        Self { dir, pipe, children: Vec::new() }
    }

    fn pdf(&self, name: &str, pages: usize, size: [u32; 2]) -> PathBuf {
        let path = self.dir.join(name);
        fs::write(&path, make_pdf(pages, size)).unwrap();
        path
    }

    fn launch(&mut self, args: &[&Path]) -> u32 {
        self.launch_with(Command::new(env!("CARGO_BIN_EXE_pdf_workstation")).args(args))
    }

    fn launch_with(&mut self, command: &mut Command) -> u32 {
        let child = command
            .env("PDF_WORKSTATION_USER_DIR", &self.dir)
            .env("PDF_WORKSTATION_PRINT_FILE", self.dir.join("print.pdf"))
            // Справжнього модуля сканування тести не чіпають.
            .env("PDF_WORKSTATION_NAPS2", self.dir.join("module.cmd"))
            .spawn()
            .unwrap();
        self.children.push(child);
        self.children.last().unwrap().id()
    }

    fn child(&mut self, pid: u32) -> &mut Child {
        self.children.iter_mut().find(|c| c.id() == pid).unwrap()
    }

    fn wait_exit(&mut self, pid: u32) {
        let start = Instant::now();
        while self.child(pid).try_wait().unwrap().is_none() {
            assert!(start.elapsed() < TIMEOUT, "процес {pid} не завершився");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn client(&self) -> Client {
        let start = Instant::now();
        loop {
            if let Ok(pipe) = win_pipe::connect(&self.pipe, Duration::from_secs(1)) {
                return Client::new(pipe);
            }
            assert!(start.elapsed() < TIMEOUT, "канал не з'явився");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Client {
    pipe: Arc<Pipe>,
    lines: Receiver<Value>,
    seen: Vec<Value>,
}

impl Client {
    fn new(pipe: Pipe) -> Self {
        let pipe = Arc::new(pipe);
        let (tx, lines) = channel();
        let reader = pipe.clone();
        thread::spawn(move || {
            let mut reader = LineReader::new(&reader);
            while let Ok(text) = reader.next_line() {
                if tx.send(serde_json::from_str(&text).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { pipe, lines, seen: Vec::new() }
    }

    /// Перше ще не використане повідомлення, що підходить під умову.
    fn wait(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(i) = self.seen.iter().position(&matches) {
                return self.seen.remove(i);
            }
            match self.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(v) => self.seen.push(v),
                Err(e) => panic!("не дочекалися {what}: {e}; отримано {:#?}", self.seen),
            }
        }
    }

    fn event(&mut self, name: &str, path: &Path) -> Value {
        let path = path.to_string_lossy().into_owned();
        self.wait(name, |v| v["event"] == name && v["path"] == path.as_str())
    }

    fn send(&mut self, command: Value) -> Value {
        self.pipe.write_all(format!("{command}\n").as_bytes(), TIMEOUT).unwrap();
        let cmd = command["cmd"].clone();
        self.wait("відповідь", |v| v["reply"] == cmd)
    }
}

/// Без жодного спільного доступу: вдасться, лише якщо файл ніхто не тримає.
fn is_unlocked(path: &Path) -> bool {
    OpenOptions::new().read(true).write(true).share_mode(0).open(path).is_ok()
}

fn make_pdf(pages: usize, size: [u32; 2]) -> Vec<u8> {
    make_pdf_with("", pages, size)
}

/// `catalog` - додаткові записи кореневого словника.
fn make_pdf_with(catalog: &str, pages: usize, [w, h]: [u32; 2]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let mut object = |out: &mut Vec<u8>, body: String| {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", offsets.len()).bytes());
    };
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 4 + i * 2)).collect();
    object(&mut out, format!("<</Type/Catalog/Pages 2 0 R{catalog}>>"));
    object(&mut out, format!("<</Type/Pages/Count {pages}/Kids[{kids}]>>"));
    object(&mut out, "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".into());
    for i in 0..pages {
        let text = format!("BT /F1 24 Tf 40 {} Td (Page {}) Tj ET", h - 60, i + 1);
        object(&mut out, format!(
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w} {h}]/Resources<</Font<</F1 3 0 R>>>>/Contents {} 0 R>>",
            5 + i * 2
        ));
        object(&mut out, format!("<</Length {}>>\nstream\n{text}\nendstream", text.len()));
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).bytes());
    for o in &offsets {
        out.extend(format!("{o:010} 00000 n \n").bytes());
    }
    out.extend(format!("trailer<</Size {}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF", offsets.len() + 1).bytes());
    out
}

#[test]
fn tabs_mode_lifecycle() {
    let mut env = Env::new("tabs", "Tabs");
    let first = env.pdf("Заява про відпустку.pdf", 300, [595, 842]);
    let second = env.pdf("конверт.pdf", 1, [298, 420]);

    let main = env.launch(&[&first]);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &first);
    assert_eq!((&ready["pages"], &ready["is_a6"], &ready["visible"]), (&json!(300), &json!(false), &json!(true)));
    assert_eq!(ready["pid"], main);
    assert_ne!(ready["hwnd"], 0);
    assert!(!is_unlocked(&first), "відкритий документ має бути захищений від запису");

    // Другий запуск передає файл першому екземпляру й завершується.
    let helper = env.launch(&[&second]);
    let ready2 = client.event("DOCUMENT_READY", &second);
    assert_eq!((&ready2["pid"], &ready2["is_a6"]), (&json!(main), &json!(true)));
    env.wait_exit(helper);

    let ping = client.send(json!({"cmd": "PING", "id": 7}));
    assert_eq!((&ping["ok"], &ping["id"]), (&json!(true), &json!(7)));
    assert_eq!(ping["documents"].as_array().unwrap().len(), 2);

    // Повторне відкриття не створює дубліката.
    let again = client.send(json!({"cmd": "OPEN_FILE", "path": first}));
    assert_eq!(again["doc_id"], ready["doc_id"]);

    // CLOSED лише після звільнення файлу; інша вкладка лишається.
    assert_eq!(client.send(json!({"cmd": "CLOSE_DOCUMENT", "doc_id": ready["doc_id"]}))["ok"], true);
    let closed = client.event("DOCUMENT_CLOSED", &first);
    assert!(is_unlocked(&first));
    assert_eq!((&closed["doc_id"], &closed["file_unlocked"]), (&ready["doc_id"], &json!(true)));
    let docs = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
    assert_eq!(docs["documents"].as_array().unwrap().len(), 1);
    assert_eq!(docs["documents"][0]["doc_id"], ready2["doc_id"]);

    // Закриття вікна закриває решту документів і доставляє подію до виходу процесу.
    close_window(&ready2["hwnd"]);
    client.event("DOCUMENT_CLOSED", &second);
    assert!(is_unlocked(&second));
    env.wait_exit(main);
}

#[test]
fn simultaneous_launch_gives_one_window() {
    let mut env = Env::new("race", "Tabs");
    let files: Vec<_> = (0..5).map(|i| env.pdf(&format!("f{i}.pdf"), 2, [595, 842])).collect();
    let pids: Vec<_> = files.iter().map(|f| env.launch(&[f])).collect();
    let mut client = env.client();
    let start = Instant::now();
    let docs = loop {
        let r = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
        let docs = r["documents"].as_array().unwrap().clone();
        if docs.len() == files.len() {
            break docs;
        }
        assert!(start.elapsed() < TIMEOUT, "відкрито лише {docs:?}");
        thread::sleep(Duration::from_millis(20));
    };
    let owner = docs[0]["pid"].as_u64().unwrap() as u32;
    assert!(docs.iter().all(|d| d["pid"] == owner));
    for pid in pids.into_iter().filter(|p| *p != owner) {
        env.wait_exit(pid);
    }
}

#[test]
fn separate_windows_share_one_channel() {
    let mut env = Env::new("windows", "SeparateWindows");
    let files: Vec<_> = (0..3).map(|i| env.pdf(&format!("w{i}.pdf"), 2, [595, 842])).collect();

    let broker = env.launch(&[&files[0]]);
    let mut client = env.client();
    client.event("DOCUMENT_READY", &files[0]);
    let peers = [env.launch(&[&files[1]]), env.launch(&[&files[2]])];
    let ready1 = client.event("DOCUMENT_READY", &files[1]);
    client.event("DOCUMENT_READY", &files[2]);
    assert_eq!(ready1["pid"], peers[0]);
    let docs = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
    assert_eq!(docs["documents"].as_array().unwrap().len(), 3);

    // Команда доходить до чужого процесу, а його вікно закривається.
    assert_eq!(client.send(json!({"cmd": "CLOSE_DOCUMENT", "doc_id": ready1["doc_id"]}))["ok"], true);
    client.event("DOCUMENT_CLOSED", &files[1]);
    assert!(is_unlocked(&files[1]));
    env.wait_exit(peers[0]);

    // Аварія брокера: роль переходить до вікна, що лишилося. Старе з'єднання навмисно не закриваємо.
    env.child(broker).kill().unwrap();
    env.wait_exit(broker);
    let mut client2 = env.client();
    let docs = client2.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
    assert_eq!(docs["documents"].as_array().unwrap().len(), 1);
    assert_eq!(docs["documents"][0]["pid"], peers[1]);

    // Аварія звичайного вікна: брокер повідомляє замість нього.
    let extra = env.launch(&[&files[1]]);
    client2.event("DOCUMENT_READY", &files[1]);
    env.child(extra).kill().unwrap();
    let closed = client2.event("DOCUMENT_CLOSED", &files[1]);
    assert_eq!(closed["reason"], "process_exited");
    assert!(is_unlocked(&files[1]));
}

#[test]
fn errors_are_reported() {
    let mut env = Env::new("errors", "Tabs");
    let signed = env.dir.join("лист.pdf");
    let mut cms = vec![0x30, 0x83, 1, 2, 3, 0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
    cms.extend(make_pdf(1, [595, 842]));
    fs::write(&signed, cms).unwrap();
    let broken = env.dir.join("битий.pdf");
    fs::write(&broken, "%PDF-1.4 сміття").unwrap();

    env.launch(&[]);
    let mut client = env.client();
    let send = |c: &mut Client, v: Value| c.send(v)["error"].as_str().map(str::to_owned);
    assert_eq!(send(&mut client, json!({"cmd": "OPEN_FILE", "path": "C:\\немає.pdf"})).unwrap(), "file_not_found");
    assert_eq!(send(&mut client, json!({"cmd": "OPEN_FILE", "path": "a.pdf"})).unwrap(), "path_not_absolute");
    assert_eq!(send(&mut client, json!({"cmd": "CLOSE_DOCUMENT", "doc_id": "x"})).unwrap(), "unknown_doc_id");
    assert_eq!(send(&mut client, json!({"cmd": "НЕМА"})).unwrap(), "unknown_cmd");
    let table = env.dir.join("звіт.pdf");
    fs::write(&table, "a;b;c").unwrap();
    for (file, reason) in [(&signed, "cannot_open"), (&broken, "cannot_open"), (&table, "unsupported_type")] {
        client.send(json!({"cmd": "OPEN_FILE", "path": file}));
        assert_eq!(client.event("DOCUMENT_OPEN_FAILED", file)["reason"], reason);
        assert!(is_unlocked(file));
    }
}

/// Вікно процесу. Бібліотека вікон тримає ще й службове, без розміру.
fn window_of(pid: u32) -> Option<isize> {
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, RECT},
            UI::WindowsAndMessaging::{EnumWindows, GetClientRect, GetWindowThreadProcessId, IsWindowVisible},
        },
        core::BOOL,
    };
    unsafe extern "system" fn check(hwnd: HWND, param: LPARAM) -> BOOL {
        // SAFETY: param - вказівник на локальну змінну нижче, живу протягом перебору.
        unsafe {
            let found = &mut *(param.0 as *mut (u32, Option<isize>));
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            if pid == found.0 && IsWindowVisible(hwnd).as_bool() && rect.right > 100 {
                found.1 = Some(hwnd.0 as isize);
            }
        }
        true.into()
    }
    let mut found = (pid, None);
    let _ = unsafe { EnumWindows(Some(check), LPARAM(&raw mut found as isize)) };
    found.1
}

fn press(hwnd: isize, key: u16) {
    use windows::Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{PostMessageW, SMTO_NORMAL, SendMessageTimeoutW, WM_KEYDOWN, WM_KEYUP, WM_NULL},
    };
    let scan = match key {
        ENTER => 0x1C,
        F2 => 0x3C,
        DIGIT_1..=0x39 => (key - DIGIT_1) as isize + 2,
        _ => 0x01,
    };
    for (message, flags) in [(WM_KEYDOWN, 1 | scan << 16), (WM_KEYUP, 1 | scan << 16 | 0xC000_0000u32 as i32 as isize)] {
        let sent = unsafe { PostMessageW(Some(HWND(hwnd as _)), message, WPARAM(key.into()), LPARAM(flags)) };
        // Від натискання вікно могло вже закритися.
        assert!(sent.is_ok() || message == WM_KEYUP, "{sent:?}");
        // Символ від натискання має випередити відпускання, інакше він губиться. Зі справжньою клавіатурою
        // за цим стежить Windows, а тут чекаємо, доки зайняте вікно дійде до натискання.
        thread::sleep(Duration::from_millis(30));
        for _ in 0..5 {
            unsafe { SendMessageTimeoutW(HWND(hwnd as _), WM_NULL, WPARAM(0), LPARAM(0), SMTO_NORMAL, 5000, None) };
        }
    }
}

const ENTER: u16 = 0x0D;
const F2: u16 = 0x71;
const DIGIT_1: u16 = 0x31;
const ESCAPE: u16 = 0x1B;

impl Env {
    /// Маленьке вікно з питанням про друк, готове приймати клавіші.
    fn popup(&mut self, pid: u32) -> isize {
        let start = Instant::now();
        loop {
            if let Some(hwnd) = window_of(pid) {
                thread::sleep(Duration::from_millis(800));
                return hwnd;
            }
            assert!(self.child(pid).try_wait().unwrap().is_none(), "процес завершився без вікна");
            assert!(start.elapsed() < TIMEOUT, "вікно не з'явилося");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a6_popup_opens_the_viewer_on_escape() {
    let mut env = Env::new("a6-no", "Tabs");
    let envelope = env.pdf("конверт.pdf", 1, [420, 298]);
    let pid = env.launch(&[&envelope]);
    let popup = env.popup(pid);
    assert!(win_pipe::connect(&env.pipe, Duration::from_millis(50)).is_err(), "до відповіді подій немає");
    press(popup, ESCAPE);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &envelope);
    assert_eq!((&ready["pid"], &ready["is_a6"]), (&json!(pid), &json!(true)));
    assert_ne!(ready["hwnd"], json!(popup));

    // Інший розмір відкривається без питань у тому ж вікні.
    let letter = env.pdf("лист.pdf", 1, [595, 842]);
    let helper = env.launch(&[&letter]);
    assert_eq!(client.event("DOCUMENT_READY", &letter)["pid"], pid);
    env.wait_exit(helper);
    assert!(!env.dir.join("print.pdf").exists());
}

#[test]
fn a6_popup_prints_and_leaves_on_enter() {
    let mut env = Env::new("a6-yes", "Tabs");
    let envelope = env.pdf("конверт.pdf", 1, [298, 420]);
    let pid = env.launch(&[&envelope]);
    let popup = env.popup(pid);
    press(popup, ENTER);
    let start = Instant::now();
    let mut client = loop {
        if let Ok(pipe) = win_pipe::connect(&env.pipe, Duration::from_millis(50)) {
            break Client::new(pipe);
        }
        if start.elapsed() > Duration::from_secs(5) && env.child(pid).try_wait().unwrap().is_none() {
            eprintln!("«{VIRTUAL_PRINTER}» недоступний, перевірку друку пропущено");
            return;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let printed = client.event("DOCUMENT_PRINTED", &envelope);
    assert_eq!((&printed["paper"], &printed["printer"]), (&json!("A6"), &json!(VIRTUAL_PRINTER)));
    let closed = client.event("DOCUMENT_CLOSED", &envelope);
    assert_eq!((&closed["doc_id"], &closed["file_unlocked"]), (&printed["doc_id"], &json!(true)));
    assert!(is_unlocked(&envelope));
    env.wait_exit(pid);
    assert!(fs::metadata(env.dir.join("print.pdf")).unwrap().len() > 0);
}

#[test]
fn stamping_keeps_the_file_name_and_reports() {
    let mut env = Env::new("stamp", "Tabs");
    fs::create_dir_all(env.dir.join("stamps")).unwrap();
    fs::write(env.dir.join("stamps/incoming_reg.pdf"), make_pdf(1, [595, 842])).unwrap();
    let settings = env.dir.join("settings.json");
    let mut values: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    values["stamps"] = json!({"top": null, "bottom": "Incoming"});
    fs::write(&settings, values.to_string()).unwrap();

    let letter = env.pdf("Лист.pdf", 2, [595, 842]);
    let before = fs::read(&letter).unwrap();
    env.launch(&[&letter]);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &letter);
    let hwnd = ready["hwnd"].as_i64().unwrap() as isize;
    // F2, номер і Enter - одразу, не чекаючи на макет.
    for key in [F2, DIGIT_1, DIGIT_1 + 3, DIGIT_1 + 4, ENTER] {
        press(hwnd, key);
        thread::sleep(Duration::from_millis(60));
    }
    let stamped = client.event("DOCUMENT_STAMPED", &letter);
    assert_eq!((&stamped["doc_id"], &stamped["entry_number"]), (&ready["doc_id"], &json!("145")));
    assert_eq!(stamped["output_path"], json!(letter));
    let after = fs::read(&letter).unwrap();
    assert!(after.starts_with(&before) && after.len() > before.len());
    let list = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
    assert_eq!((&list["documents"][0]["pages"], &list["documents"][0]["is_dirty"]), (&json!(2), &json!(false)));
    let names: Vec<_> = fs::read_dir(&env.dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(!names.iter().any(|n| n.to_string_lossy().ends_with(".tmp")), "{names:?}");
    close_window(&ready["hwnd"]);
    client.event("DOCUMENT_CLOSED", &letter);
}

/// Чи встановлено бібліотеку підпису АТ «ІІТ».
fn has_kep_library() -> bool {
    let program = PathBuf::from(std::env::var_os("ProgramFiles(x86)").unwrap_or_default());
    let dir = program.join(r"Institute of Informational Technologies\Certificate Authority-1.3\End User");
    let found = ["EUSignCP.dll", r"Web\EUSignCP.dll"].iter().any(|n| dir.join(n).is_file());
    if !found {
        eprintln!("EUSignCP.dll не встановлено, перевірку пропущено");
    }
    found
}

impl Env {
    /// Копія файлу з `tests/fixtures/kep`. Підписи в них зроблено вигаданим ключем.
    fn kep(&self, fixture: &str, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kep").join(fixture), &path).unwrap();
        path
    }

    fn kep_settings(&self, values: Value) {
        fs::create_dir_all(self.dir.join("kep/certificates")).unwrap();
        self.kep("ca.der", "kep/certificates/ca.cer");
        let settings = self.dir.join("settings.json");
        let mut all: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        all["kep"] = values;
        fs::write(&settings, all.to_string()).unwrap();
    }
}

const F9: u16 = 0x78;

/// Замінник модуля сканування: три аркуші, середній порожній.
fn prepare_scanner(env: &Env, place: &str) {
    for (i, text) in [true, false, true].into_iter().enumerate() {
        let (w, h) = (413usize, 585usize);
        let mut pixels = vec![240; w * h];
        for row in (60..if text { 400 } else { 0 }).step_by(20) {
            for x in (60..350).step_by(6) {
                (row..row + 8).for_each(|y| pixels[y * w + x..][..2].fill(20));
            }
        }
        let file = fs::File::create(env.dir.join(format!("0000{}.jpg", i + 1))).unwrap();
        let mut encoder = jpeg_encoder::Encoder::new(file, 90);
        encoder.set_density(jpeg_encoder::Density::Inch { x: 50, y: 50 });
        encoder.encode(&pixels, w as u16, h as u16, jpeg_encoder::ColorType::Luma).unwrap();
    }
    let script = "@echo off\r\nset \"me=%~dp0\"\r\n:next\r\nif \"%~1\"==\"--output\" goto go\r\nshift\r\ngoto next\r\n:go\r\n\
        echo Starting scan 1 of 1...\r\ncopy \"%me%0000*.jpg\" \"%~dp2\" >nul\r\necho Scanned page 3.\r\n";
    fs::write(env.dir.join("module.cmd"), script).unwrap();
    let settings = env.dir.join("settings.json");
    let mut all: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    all["scan"] = json!({"profiles": [{"label": "Тест", "device": "Сканер", "skip_blank": true, "place": place}]});
    fs::write(&settings, all.to_string()).unwrap();
}

#[test]
fn scanned_pages_are_added_to_the_document() {
    let mut env = Env::new("scan", "Tabs");
    prepare_scanner(&env, "End");
    let letter = env.pdf("Лист.pdf", 2, [595, 842]);
    let before = fs::read(&letter).unwrap();
    env.launch(&[&letter]);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &letter);
    press(ready["hwnd"].as_i64().unwrap() as isize, F9);
    let start = Instant::now();
    loop {
        let list = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
        let document = &list["documents"][0];
        if document["is_dirty"] == true {
            // Порожній аркуш пропущено.
            assert_eq!(document["pages"], 4);
            break;
        }
        assert!(start.elapsed() < TIMEOUT, "{list}");
        thread::sleep(Duration::from_millis(30));
    }
    // До збереження файл не змінюється.
    assert_eq!(fs::read(&letter).unwrap(), before);
}

#[test]
fn scan_can_become_a_new_document() {
    let mut env = Env::new("scan-new", "Tabs");
    prepare_scanner(&env, "NewDocument");
    let letter = env.pdf("Лист.pdf", 2, [595, 842]);
    env.launch(&[&letter]);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &letter);
    press(ready["hwnd"].as_i64().unwrap() as isize, F9);
    let start = Instant::now();
    let list = loop {
        let list = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
        if list["documents"].as_array().unwrap().len() == 2 && list["documents"][1]["pages"] == 2 {
            break list;
        }
        assert!(start.elapsed() < TIMEOUT, "{list}");
        thread::sleep(Duration::from_millis(30));
    };
    let (old, new) = (&list["documents"][0], &list["documents"][1]);
    assert_eq!((&old["pages"], &old["is_dirty"], &new["is_dirty"]), (&json!(2), &json!(false), &json!(true)));
    // Файлу ще немає: де його створити, вирішить користувач.
    let path = PathBuf::from(new["path"].as_str().unwrap());
    assert!(path.file_name().unwrap().to_string_lossy().starts_with("Скан ") && !path.exists());
    assert_eq!(client.event("DOCUMENT_READY", &path)["pages"], 2);
}

#[test]
fn signed_files_open_with_a_report_page() {
    if !has_kep_library() {
        return;
    }
    let mut env = Env::new("kep", "Tabs");
    env.kep_settings(json!({}));
    let container = env.kep("enveloped.p7s", "Заява.pdf.p7s");
    env.launch(&[&container]);
    let mut client = env.client();
    let report = |ready: &Value| [&ready["pages"], &ready["has_report_page"], &ready["kep_verified"]].map(Clone::clone);
    // Вигаданий надавач не має сервера статусів, тому підпис цілий, але не підтверджений.
    let expected = [json!(2), json!(true), json!(false)];
    let ready = client.event("DOCUMENT_READY", &container);
    assert_eq!(report(&ready), expected);

    // Звичайний PDF, поруч із яким лежить окремий підпис, і сам цей підпис.
    let letter = env.kep("document.pdf", "Лист.pdf");
    let sign = env.kep("detached.p7s", "Лист.pdf.p7s");
    for path in [&letter, &sign] {
        client.send(json!({"cmd": "OPEN_FILE", "path": path}));
        assert_eq!(report(&client.event("DOCUMENT_READY", path)), expected, "{path:?}");
    }
    // Без підпису все як раніше.
    let plain = env.kep("document.pdf", "Без підпису.pdf");
    client.send(json!({"cmd": "OPEN_FILE", "path": plain}));
    assert_eq!(report(&client.event("DOCUMENT_READY", &plain)), [json!(1), json!(false), json!(false)]);

    let list = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
    assert!(list["documents"].as_array().unwrap().iter().all(|d| d["is_dirty"] == false), "{list}");
    // Протокол - не правка: вікно закривається без запитань, а на диску нічого не з'явилося.
    close_window(&ready["hwnd"]);
    let all = [&container, &letter, &sign, &plain];
    all.iter().for_each(|path| drop(client.event("DOCUMENT_CLOSED", path)));
    // «Лист.pdf» показували дві вкладки: власна і вкладка його підпису.
    assert!(all.iter().all(|path| is_unlocked(path)));
    let pdfs = fs::read_dir(&env.dir).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|e| e == "pdf")).count();
    assert_eq!(pdfs, 2);
}

#[test]
fn signed_file_is_saved_alongside_if_asked() {
    if !has_kep_library() {
        return;
    }
    let mut env = Env::new("kep-save", "Tabs");
    env.kep_settings(json!({"auto_save_mode": "AutoSaveAlongside"}));
    let letter = env.kep("document.pdf", "Лист.pdf");
    let before = fs::read(&letter).unwrap();
    env.kep("detached.p7s", "Лист.pdf.p7s");
    let first = env.launch(&[&letter]);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &letter);
    assert_eq!(ready["pages"], 2);
    let saved = env.dir.join("Лист_з_протоколом.pdf");
    let start = Instant::now();
    while !saved.is_file() {
        assert!(start.elapsed() < TIMEOUT, "файл із протоколом не з'явився");
        thread::sleep(Duration::from_millis(20));
    }
    close_window(&ready["hwnd"]);
    let closed = client.event("DOCUMENT_CLOSED", &letter);
    assert_eq!(closed["final_path"], json!(saved));
    assert_eq!(fs::read(&letter).unwrap(), before);

    // Другого разу готовий файл не перезаписується.
    env.wait_exit(first);
    let text = fs::read(&saved).unwrap();
    env.launch(&[&letter]);
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &letter);
    thread::sleep(Duration::from_millis(300));
    close_window(&ready["hwnd"]);
    assert_eq!(client.event("DOCUMENT_CLOSED", &letter)["final_path"], json!(letter));
    assert_eq!(fs::read(&saved).unwrap(), text);
}

/// Реліз на локальному сервері замість GitHub. Повертає адресу.
fn serve_release(version: &str, archive: Vec<u8>, sum: &str) -> String {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let name = format!("pdf_workstation-v{version}-windows-x64.zip");
    let asset = |name: &str| json!({"name": name, "browser_download_url": format!("{base}/{name}")});
    let release = json!({"tag_name": format!("v{version}"), "body": "Нове", "assets": [asset(&name), asset("SHA256SUMS.txt")]});
    let sums = format!("{sum}  {name}\n");
    thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut request = [0; 4096];
            let n = stream.read(&mut request).unwrap_or(0);
            let path = String::from_utf8_lossy(&request[..n]).split(' ').nth(1).unwrap_or_default().to_owned();
            let body = match path.as_str() {
                "/latest" => release.to_string().into_bytes(),
                "/SHA256SUMS.txt" => sums.clone().into_bytes(),
                _ => archive.clone(),
            };
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(&body);
        }
    });
    base
}

/// Копія програми, яку можна оновлювати, і архів «нової версії» з контрольною сумою.
fn prepare_update(env: &Env) -> (PathBuf, Vec<u8>, String) {
    use sha2::{Digest, Sha256};
    use std::io::{Cursor, Write};
    let built = Path::new(env!("CARGO_BIN_EXE_pdf_workstation"));
    let program = env.dir.join("program");
    fs::create_dir(&program).unwrap();
    for name in ["pdf_workstation.exe", "pdfium.dll"] {
        fs::copy(built.with_file_name(name), program.join(name)).unwrap();
    }
    fs::write(program.join("notes.txt"), "old").unwrap();
    let mut exe = fs::read(built).unwrap();
    exe.extend(b"new version");
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in [("pdf_workstation.exe", &exe[..]), ("notes.txt", b"new"), ("licenses/a.txt", b"text")] {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    let archive = zip.finish().unwrap().into_inner();
    let sum = Sha256::digest(&archive).iter().map(|b| format!("{b:02x}")).collect();
    (program, archive, sum)
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < TIMEOUT, "не дочекалися: {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn update_is_installed_when_the_window_closes() {
    let mut env = Env::new("update", "Tabs");
    let files = [env.pdf("перший.pdf", 3, [595, 842]), env.pdf("другий.pdf", 3, [595, 842])];
    let (program, archive, sum) = prepare_update(&env);
    let url = serve_release("99.0.0", archive, &sum);
    let exe = program.join("pdf_workstation.exe");
    let old = fs::metadata(&exe).unwrap().len();

    let pid = env.launch_with(Command::new(&exe).arg(&files[0]).env("PDF_WORKSTATION_UPDATE_URL", url));
    let mut client = env.client();
    let ready = client.event("DOCUMENT_READY", &files[0]);
    let staged = env.dir.join("updates/ready/ready.json");
    wait_until("завантаження", || staged.exists());
    // До закриття вікна програму не чіпаємо.
    assert_eq!(fs::metadata(&exe).unwrap().len(), old);
    close_window(&ready["hwnd"]);
    client.event("DOCUMENT_CLOSED", &files[0]);
    env.wait_exit(pid);
    assert_eq!(fs::metadata(&exe).unwrap().len(), old + 11);
    assert_eq!(fs::read_to_string(program.join("notes.txt")).unwrap(), "new");
    assert_eq!(fs::read_to_string(program.join("licenses/a.txt")).unwrap(), "text");
    assert!(!staged.exists());
    // Програму просто закрили: сама вона не запускається.
    thread::sleep(Duration::from_millis(1500));
    assert!(!env.dir.join("restore_session.json").exists());
    assert!(win_pipe::connect(&env.pipe, Duration::from_millis(100)).is_err());
    assert!(fs::File::options().write(true).open(&exe).is_ok(), "програму запущено");

    // Нова версія повертає документи, пропускає ті, яких немає, і прибирає старі файли.
    let gone = env.dir.join("незбережений скан.pdf");
    let session = json!({"documents": [[files[0], 2], [gone, 0], [files[1], 1]], "active": 0});
    fs::write(env.dir.join("restore_session.json"), session.to_string()).unwrap();
    let pid = env.launch_with(Command::new(&exe).arg("--restored-after-update"));
    let mut client = env.client();
    assert_eq!(client.event("DOCUMENT_READY", &files[0])["pid"], pid);
    let docs = client.send(json!({"cmd": "GET_OPEN_DOCUMENTS"}));
    assert_eq!(docs["documents"].as_array().unwrap().len(), 2);
    wait_until("прибирання", || !program.join("pdf_workstation.exe.update-old").exists() && !env.dir.join("updates/applied").exists());
    assert!(!program.join("notes.txt.update-old").exists() && !env.dir.join("restore_session.json").exists());
}

#[test]
fn damaged_update_is_ignored() {
    let mut env = Env::new("badupdate", "Tabs");
    let (program, archive, _) = prepare_update(&env);
    let url = serve_release("99.0.0", archive, &"0".repeat(64));
    let exe = program.join("pdf_workstation.exe");
    let old = fs::metadata(&exe).unwrap().len();
    let pid = env.launch_with(Command::new(&exe).env("PDF_WORKSTATION_UPDATE_URL", url));
    let updates = env.dir.join("updates");
    wait_until("завантаження", || updates.join("staging").exists());
    wait_until("відмови", || !updates.join("staging").exists());
    assert!(!updates.join("ready").exists());
    close_window(&json!(window_of(pid).unwrap()));
    env.wait_exit(pid);
    assert_eq!(fs::metadata(&exe).unwrap().len(), old);
}

/// Документ може просити повний екран, своє вікно й масштаб. Вікно лишається таким, яким його зробив користувач.
#[test]
fn document_does_not_change_the_window() {
    use windows::Win32::{
        Foundation::{HWND, RECT},
        UI::WindowsAndMessaging::{GetWindowRect, IsZoomed, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos},
    };
    const WISHES: [&str; 3] = [
        "/PageMode/FullScreen/PageLayout/TwoColumnLeft/ViewerPreferences<</FitWindow true/CenterWindow true/HideToolbar true/HideMenubar true/HideWindowUI true/NonFullScreenPageMode/UseOutlines>>",
        "/OpenAction[4 0 R/XYZ 0 700 8]/PageLayout/SinglePage",
        "/OpenAction<</S/JavaScript/JS(app.fs.isFullScreen=true;this.zoom=800;this.zoomType=zoomtype.fitP;)>>",
    ];
    let place = |hwnd: &Value| {
        let (hwnd, mut r) = (HWND(hwnd.as_i64().unwrap() as _), RECT::default());
        unsafe { GetWindowRect(hwnd, &mut r) }.unwrap();
        assert!(!unsafe { IsZoomed(hwnd) }.as_bool());
        [r.left, r.top, r.right - r.left, r.bottom - r.top]
    };
    let mut env = Env::new("geometry", "Tabs");
    let plain = env.pdf("звичайний.pdf", 2, [595, 842]);
    let files = [([595, 842], 0), ([595, 842], 1), ([595, 842], 2), ([2384, 3370], 0), ([200, 150], 0)].map(|(size, wish)| {
        let path = env.dir.join(format!("{}-{wish}.pdf", size[0]));
        fs::write(&path, make_pdf_with(WISHES[wish], 2, size)).unwrap();
        path
    });
    let pid = env.launch(&[&plain]);
    let mut client = env.client();
    let hwnd = client.event("DOCUMENT_READY", &plain)["hwnd"].clone();
    let mine = [123, 77, 911, 703];
    unsafe { SetWindowPos(HWND(hwnd.as_i64().unwrap() as _), None, mine[0], mine[1], mine[2], mine[3], SWP_NOZORDER | SWP_NOACTIVATE) }.unwrap();
    for path in &files {
        client.send(json!({"cmd": "OPEN_FILE", "path": path}));
        client.event("DOCUMENT_READY", path);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(place(&hwnd), mine, "{}", path.display());
    }
    // Записано одразу після зміни, а не лише під час виходу.
    let saved = || serde_json::from_slice::<Value>(&fs::read(env.dir.join("settings.json")).unwrap()).is_ok_and(|s| s["window"]["place"] == json!(mine));
    wait_until("запису місця вікна", saved);
    close_window(&hwnd);
    env.wait_exit(pid);
    env.launch(&[&files[0]]);
    let hwnd = env.client().event("DOCUMENT_READY", &files[0])["hwnd"].clone();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(place(&hwnd), mine);
}

fn close_window(hwnd: &Value) {
    use windows::Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE},
    };
    let hwnd = HWND(hwnd.as_i64().unwrap() as _);
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.unwrap();
}
