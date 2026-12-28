//! Бік застосунку: запускає ізольований процес рушія, відкриває для нього файли й отримує результати.
//!
//! Якщо рушій аварійно завершиться, винне завдання дістає відмову, а решта документів і завдань
//! переходять до нового процесу так, що користувач цього не помічає.

use super::{
    DocId, EngineEvent, Extracted, Input, Mode, OpenError, RenderRequest, RenderedImage, ScanPage, Source, A4,
    files::{self, Answer, Ask, Grant, How, Reply},
    page_model::{Page, Pages},
    print::{Drawing, Print},
    sandbox,
    save::same_path,
    shrink,
    stamping::{Badge, StampReply, StampRequest},
    wire::{self, Doing, Extra, Handed, Order, Report},
};
use crate::{config, lang::{self, Language}, stamps::{self, Stamping}};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::BufReader,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HANDLE, System::Threading::GetCurrentProcess};

/// Викликається в потоці рушія.
type Finished = Box<dyn FnOnce(Result<(), String>) + Send>;

fn crashed() -> &'static str {
    tr!("Файл пошкоджено: рушій PDF аварійно зупинився під час роботи з ним.", "The file is damaged: the PDF engine crashed while working with it.")
}
fn not_started() -> &'static str {
    tr!("Не вдалося запустити рушій PDF. Перезапустіть програму.", "Could not start the PDF engine. Restart the program.")
}

/// Стільки рушій може думати над документом, який уже закривають.
const PATIENCE: Duration = Duration::from_secs(10);
const START_TIME: Duration = Duration::from_secs(20);

enum Command {
    Open { id: DocId, input: Input, password: Option<String> },
    /// Повторне відкриття після збою; застосунок про нього не знає.
    Restore { id: DocId },
    Attach { id: DocId, token: u64, files: Vec<Result<Input, String>> },
    Save { id: DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping> },
    Export { id: DocId, pages: Pages, target: PathBuf, badge: Option<Badge>, done: Finished },
    Clean { from: PathBuf, target: PathBuf, done: Finished },
    Stamp(StampRequest),
    Close { id: DocId },
    LookUp { id: DocId, page: Page, token: u64, picture: Option<ScanPage>, thorough: bool },
    Extract { id: DocId, pages: Pages, source: Source, token: u64, mode: Mode },
    Shrink { id: DocId, token: u64, request: shrink::Request },
    Draw { drawing: Drawing, reply: Sender<Option<Print>> },
}

impl Command {
    fn doc(&self) -> Option<&DocId> {
        match self {
            Self::Open { id, .. }
            | Self::Restore { id }
            | Self::Attach { id, .. }
            | Self::Save { id, .. }
            | Self::Export { id, .. }
            | Self::Close { id }
            | Self::LookUp { id, .. }
            | Self::Extract { id, .. }
            | Self::Shrink { id, .. }
            | Self::Stamp(StampRequest::Page { doc: id, .. } | StampRequest::Standing { doc: id, .. }) => Some(id),
            Self::Draw { drawing, .. } => Some(&drawing.doc),
            Self::Clean { .. } | Self::Stamp(_) => None,
        }
    }

    /// Чи можна обірвати завдання, коли документ уже закривають: воно лише читає.
    fn is_idle_work(&self) -> bool {
        !matches!(self, Self::Save { .. } | Self::Export { .. } | Self::Clean { .. } | Self::Shrink { .. } | Self::Draw { .. } | Self::Close { .. })
    }

    fn grant(&self) -> Grant {
        let replacing = |target: &PathBuf| {
            let temporary = files::temporary(target);
            Grant { scratch: vec![files::stamped(&temporary), temporary], target: Some(target.clone()), ..Default::default() }
        };
        match self {
            Self::Save { target, .. } => replacing(target),
            Self::Export { target, .. } => Grant { scratch: vec![target.clone(), files::stamped(target)], ..Default::default() },
            Self::Shrink { request, .. } => match request.goal {
                shrink::Goal::Forecast => Grant::default(),
                shrink::Goal::Parts(_) => Grant { parts: Some(request.target.clone()), ..Default::default() },
                shrink::Goal::Limit(_) | shrink::Goal::Level(_) => replacing(&request.target),
            },
            Self::Stamp(StampRequest::Install { slot, file }) => {
                // Рушій сам папок не створює.
                let _ = fs::create_dir_all(stamps::dir());
                Grant { read: Some(file.clone()), ..replacing(&slot.path()) }
            }
            _ => Grant::default(),
        }
    }
}

struct Pending {
    command: Command,
    grant: Grant,
    /// Для `Attach`: номер, назва й помилка відкриття кожного файлу.
    files: Vec<(u32, String, Option<String>)>,
    /// Скасування вже передано рушію.
    cancelled: bool,
    since: Instant,
}

/// Відкритий документ: усе, щоб відкрити його знову в новому процесі.
struct Kept {
    path: Option<PathBuf>,
    password: Option<String>,
    main: Result<File, String>,
    /// Додані файли; `true` - рушій їх уже прийняв.
    extra: BTreeMap<u32, (File, bool)>,
    next: u32,
    /// Активний вміст іще не перевірено.
    check: bool,
}

/// Зв'язок із поточним процесом рушія.
struct Link {
    /// Кадри пише окремий потік, тож завислий рушій нікого не затримає.
    out: Sender<Vec<u8>>,
    /// `None` - рушій працює в самому застосунку, бо ізолювати його не вдалося.
    process: Option<sandbox::Process>,
}

impl Link {
    fn target(&self) -> HANDLE {
        // SAFETY: псевдодескриптор власного процесу дійсний завжди.
        self.process.as_ref().map_or_else(|| unsafe { GetCurrentProcess() }, |p| p.handle())
    }

    fn hand(&self, file: &File) -> Result<Handed, String> {
        Handed::new(file, self.target()).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Isolation {
    Starting,
    On,
    /// Чому рушій працює без ізоляції.
    Off(String),
}

struct State {
    link: Option<Link>,
    ready: bool,
    started: Instant,
    stopping: bool,
    next: u64,
    pending: BTreeMap<u64, Pending>,
    docs: HashMap<DocId, Kept>,
    doing: Option<(Doing, Instant)>,
    /// Останні бажані зображення, яких ще немає.
    wanted: Vec<RenderRequest>,
    isolation: Isolation,
}

impl State {
    fn send(&self, seq: u64, order: Order) -> Result<(), String> {
        let Some(link) = &self.link else { return Ok(()) };
        let frame = wire::frame(&(seq, order)).map_err(|e| e.to_string())?;
        // Якщо рушій саме завершився, завдання отримає наступний.
        let _ = link.out.send(frame);
        Ok(())
    }

    /// Приймає завдання: відкриває для нього файли й передає рушію.
    fn accept(&mut self, command: Command) {
        let mut files = Vec::new();
        match &command {
            Command::Open { id, input, password } => {
                let main = open_input(input, true);
                let path = (!input.temporary).then(|| input.path.clone());
                let kept = Kept { path, password: password.clone(), main, extra: BTreeMap::new(), next: 1, check: true };
                self.docs.insert(id.clone(), kept);
            }
            Command::Attach { id, files: inputs, .. } => {
                let Some(kept) = self.docs.get_mut(id) else { return };
                for input in inputs {
                    let number = kept.next;
                    kept.next += 1;
                    let (name, error) = match input {
                        Ok(input) => {
                            let name = input.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            let opened = open_input(input, false).map(|file| kept.extra.insert(number, (file, false)));
                            (name, opened.err())
                        }
                        Err(e) => (String::new(), Some(e.clone())),
                    };
                    files.push((number, name, error));
                }
            }
            _ => {}
        }
        let grant = command.grant();
        self.next += 1;
        self.pending.insert(self.next, Pending { command, grant, files, cancelled: false, since: Instant::now() });
        self.pass(self.next);
    }

    /// Передає завдання рушію, зокрема повторно - новому після збою.
    fn pass(&mut self, seq: u64) {
        let Some(link) = &self.link else { return };
        let Some(p) = self.pending.get(&seq) else { return };
        let hand = |file: &Result<File, String>| file.as_ref().map_err(Clone::clone).and_then(|f| link.hand(f));
        let order = match &p.command {
            Command::Open { id, .. } | Command::Restore { id } => {
                let Some(kept) = self.docs.get(id) else { return };
                let extra = kept.extra.iter().filter(|(_, (_, accepted))| *accepted);
                Order::Open {
                    id: id.clone(),
                    path: kept.path.clone(),
                    password: kept.password.clone(),
                    main: hand(&kept.main),
                    extra: extra.map(|(n, (file, _))| (*n, String::new(), link.hand(file))).collect(),
                    check: kept.check,
                }
            }
            Command::Attach { id, token, .. } => {
                let Some(kept) = self.docs.get(id) else { return };
                let files = p.files.iter().map(|(n, name, error)| -> Extra {
                    let file = match (kept.extra.get(n), error) {
                        (Some((file, _)), None) => link.hand(file),
                        (_, error) => Err(error.clone().unwrap_or_default()),
                    };
                    (*n, name.clone(), file)
                });
                Order::Attach { id: id.clone(), token: *token, files: files.collect() }
            }
            Command::Save { id, pages, target, copy, stamping } => {
                Order::Save { id: id.clone(), pages: pages.clone(), target: target.clone(), copy: *copy, stamping: stamping.clone() }
            }
            Command::Export { id, pages, target, badge, .. } => {
                Order::Export { id: id.clone(), pages: pages.clone(), target: target.clone(), badge: badge.clone() }
            }
            Command::Clean { from, target, .. } => {
                let temporary = files::temporary(target);
                let open = |path: &PathBuf, how| match files::perform(&Ask::Open(path.clone(), how)) {
                    Ok(Reply::File(file)) => link.hand(&file),
                    Ok(_) => Err(String::new()),
                    Err(e) => Err(e.to_string()),
                };
                let files = open(from, How::Attached).and_then(|from| Ok((from, open(&temporary, How::New)?)));
                match files {
                    Ok((from, to)) => {
                        self.pending.get_mut(&seq).unwrap().grant.created.push(temporary);
                        Order::Clean { from, to }
                    }
                    Err(e) => Order::Refuse(e),
                }
            }
            Command::Stamp(request) => Order::Stamp(request.clone()),
            Command::Close { id } => Order::Close { id: id.clone() },
            Command::LookUp { id, page, token, picture, thorough } => {
                Order::LookUp { id: id.clone(), page: *page, token: *token, picture: *picture, thorough: *thorough }
            }
            Command::Extract { id, pages, source, token, mode } => {
                Order::Extract { id: id.clone(), pages: pages.clone(), source: source.clone(), token: *token, mode: *mode }
            }
            Command::Shrink { id, token, request } => Order::Shrink { id: id.clone(), token: *token, request: request.clone() },
            Command::Draw { drawing, .. } => Order::Draw(drawing.clone()),
        };
        if let Err(e) = self.send(seq, order) {
            let _ = self.send(seq, Order::Refuse(e));
        }
    }

    /// Виконує прохання рушія про файл, якщо цього потребує його поточне завдання.
    fn answer(&mut self, ask: &Ask) -> Answer {
        let target = self.link.as_ref().map(Link::target).unwrap_or_default();
        let seq = match &self.doing {
            Some((Doing::Order(seq), _)) => *seq,
            _ => 0,
        };
        let mut p = self.pending.get_mut(&seq);
        if !p.as_ref().map_or_else(|| Grant::default().allows(ask), |p| p.grant.allows(ask)) {
            return Answer::Failed(None, tr!("доступ заборонено", "access denied").into());
        }
        // Дескриптор застосунку не дав би замінити файл самого документа.
        let kept = p.as_ref().and_then(|p| match &p.command {
            Command::Save { id, copy: false, target, .. } => self.docs.get_mut(id).map(|kept| (kept, target.clone())),
            _ => None,
        });
        let mut own = kept;
        if let (Some((kept, target)), Ask::Rename(_, to)) = (&mut own, ask)
            && to == target
            && kept.path.as_deref().is_some_and(|p| same_path(p, target))
        {
            kept.main = Err(crashed().into());
        }
        let result = files::perform(ask);
        if result.is_ok()
            && let Some(p) = &mut p
        {
            p.grant.done(ask);
        }
        // Документ відкрито знову: далі він живе в цьому файлі.
        if let (Some((kept, target)), Ask::Open(path, How::Shared), Ok(Reply::File(file))) = (&mut own, ask, &result)
            && path == target
        {
            kept.main = file.try_clone().map_err(|e| e.to_string());
        }
        Reply::hand(result, target)
    }

    /// Оновлює облік за подією. `None` - застосунку вона не потрібна.
    fn receive(&mut self, mut event: EngineEvent) -> Option<EngineEvent> {
        let seq = match &self.doing {
            Some((Doing::Order(seq), _)) => *seq,
            _ => 0,
        };
        let pending = self.pending.get(&seq).map(|p| &p.command);
        match &mut event {
            EngineEvent::Opened { .. } if matches!(pending, Some(Command::Restore { .. })) => return None,
            EngineEvent::OpenFailed { id, error } => {
                self.docs.remove(id);
                if matches!(pending, Some(Command::Restore { .. })) {
                    *error = OpenError::Failed(crashed().into());
                }
            }
            EngineEvent::Closed { id } => drop(self.docs.remove(id)),
            EngineEvent::Attached { id, sources, .. } => {
                if let (Some(kept), Some(p)) = (self.docs.get_mut(id), self.pending.get(&seq)) {
                    for (number, ..) in &p.files {
                        if !sources.iter().any(|(n, _)| n == number) {
                            kept.extra.remove(number);
                        } else if let Some(extra) = kept.extra.get_mut(number) {
                            extra.1 = true;
                        }
                    }
                }
            }
            EngineEvent::Saved { id, path, info, .. } => {
                // Шлях, названий рушієм, нічого не вартий: файл міг бути лише в цьому місці.
                let Some(Command::Save { target, .. }) = pending else { return None };
                path.clone_from(target);
                if let (Some(_), Some(kept)) = (info, self.docs.get_mut(id)) {
                    kept.path = Some(target.clone());
                    kept.extra.clear();
                    kept.check = true;
                }
            }
            EngineEvent::Shrunk { outcome: shrink::Outcome::Saved { files, .. }, .. } => {
                let grant = self.pending.get(&seq).map(|p| &p.grant)?;
                if !files.iter().all(|(f, _)| grant.allows(&Ask::Stat(f.clone()))) {
                    return None;
                }
            }
            EngineEvent::Rendered(image) => {
                self.wanted.retain(|w| *w != image.request);
                self.doing = None;
            }
            _ => {}
        }
        Some(event)
    }

    /// Процес рушія завершився: повертає завдання, які через це не виконано.
    fn crash(&mut self) -> (Vec<Pending>, Option<RenderRequest>) {
        self.link = None;
        let (mut lost, mut render) = (Vec::new(), None);
        match self.doing.take() {
            Some((Doing::Order(seq), _)) => lost.extend(self.pending.remove(&seq)),
            Some((Doing::Render(request), _)) => {
                if let Some(at) = self.wanted.iter().position(|w| *w == request) {
                    self.wanted.remove(at);
                    render = Some(request);
                }
            }
            Some((Doing::Check(id), _)) => drop(self.docs.get_mut(&id).map(|kept| kept.check = false)),
            None => {}
        }
        // Невідоме очищення й відновлення не повторюємо: винним могло бути саме воно, а документ закривати нема чим.
        let gone = self.pending.extract_if(.., |_, p| matches!(p.command, Command::Clean { .. } | Command::Close { .. }));
        lost.extend(gone.map(|(_, p)| p));
        for p in &mut lost {
            p.grant.clear();
            match &p.command {
                Command::Open { id, .. } | Command::Restore { id } | Command::Close { id } => drop(self.docs.remove(id)),
                Command::Attach { id, .. } => {
                    if let Some(kept) = self.docs.get_mut(id) {
                        p.files.iter().for_each(|(n, ..)| drop(kept.extra.remove(n)));
                    }
                }
                Command::Save { id, .. } => {
                    // Збій між заміною файлу та його відкриттям.
                    if let Some(kept) = self.docs.get_mut(id)
                        && kept.main.is_err()
                        && let Some(path) = &kept.path
                    {
                        kept.main = open_input(&Input { path: path.clone(), temporary: false }, true);
                    }
                }
                _ => {}
            }
        }
        // Незавершене з минулого разу почнеться спочатку, тож і старе відновлення зайве.
        self.pending.retain(|_, p| !matches!(p.command, Command::Restore { .. }));
        (lost, render)
    }

    /// Новий процес рушія: повертає йому документи й незакінчені завдання.
    fn attach(&mut self, link: Link, start: Order) {
        self.link = Some(link);
        (self.ready, self.started) = (false, Instant::now());
        let _ = self.send(0, start);
        let waiting: Vec<u64> = self.pending.keys().copied().collect();
        let opening = |id: &DocId| self.pending.values().any(|p| matches!(&p.command, Command::Open { id: i, .. } if i == id));
        let restore: Vec<DocId> = self.docs.keys().filter(|id| !opening(id)).cloned().collect();
        restore.into_iter().for_each(|id| self.accept(Command::Restore { id }));
        waiting.into_iter().for_each(|seq| self.pass(seq));
    }
}

/// Відкриває файл документа. `own` - сам документ, а не додаток до нього.
fn open_input(input: &Input, own: bool) -> Result<File, String> {
    let how = if own && !input.temporary { How::Shared } else { How::Attached };
    let file = files::perform(&Ask::Open(input.path.clone(), how));
    if input.temporary {
        // Дескриптор лишається дійсним, а файл зникне навіть після аварійного завершення.
        let _ = fs::remove_file(&input.path);
    }
    match file {
        Ok(Reply::File(file)) => Ok(file),
        Ok(_) => Err(String::new()),
        Err(e) => Err(trf!("Не вдалося прочитати файл: {e}", "Could not read the file: {e}")),
    }
}

/// Відповідь на завдання, яке рушій не пережив.
fn fail(command: Command, text: &str, on_event: &impl Fn(EngineEvent)) {
    let error = || text.to_owned();
    on_event(match command {
        Command::Open { id, .. } | Command::Restore { id } => EngineEvent::OpenFailed { id, error: OpenError::Failed(error()) },
        Command::Attach { id, token, .. } => EngineEvent::Attached { id, token, sources: Vec::new(), errors: vec![error()] },
        Command::Save { id, .. } => EngineEvent::SaveFailed { id, error: error() },
        Command::Export { done, .. } | Command::Clean { done, .. } => return done(Err(error())),
        Command::Stamp(request) => EngineEvent::Stamp(match request {
            StampRequest::Look(look) => StampReply::Look { look, picture: Err(error()) },
            StampRequest::Install { slot, file } => {
                let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                StampReply::Installed { slot, name, result: Err(error()) }
            }
            StampRequest::Page { doc, page } => StampReply::Page { doc, page, ink: None, stamped: false },
            StampRequest::Standing { doc, page } => StampReply::Standing { doc, page, turn: 0, stamps: Vec::new() },
            StampRequest::Badge { .. } => StampReply::Badge(Err(error())),
        }),
        Command::Close { id } => EngineEvent::Closed { id },
        Command::LookUp { id, page, token, picture: None, .. } => {
            EngineEvent::Searchable { id, page, token, text: Arc::default(), scan: None, links: Vec::new() }
        }
        Command::LookUp { id, page, token, picture: Some(scan), .. } => {
            EngineEvent::Pictured { id, page, token, scan, image: None, size: A4 }
        }
        Command::Extract { token, mode, .. } => EngineEvent::Extracted(Extracted { token, mode, parts: Vec::new(), skipped: 1 }),
        Command::Shrink { token, .. } => EngineEvent::Shrunk { token, outcome: shrink::Outcome::Failed(error()) },
        Command::Draw { reply, .. } => return drop(reply.send(None)),
    });
}

enum Call {
    Command(Command),
    Wanted { seen: u64, wanted: Vec<RenderRequest> },
    Speak(Language),
    Stop,
}

pub struct Engine {
    calls: Sender<Call>,
    state: Arc<Mutex<State>>,
    /// Скільки зображень застосунок уже отримав.
    seen: Arc<AtomicU64>,
    threads: [JoinHandle<()>; 2],
}

impl Engine {
    /// `on_event` викликається в потоці рушія.
    pub fn start(dll: PathBuf, on_event: impl Fn(EngineEvent) + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State {
            link: None,
            ready: false,
            started: Instant::now(),
            stopping: false,
            next: 0,
            pending: BTreeMap::new(),
            docs: HashMap::new(),
            doing: None,
            wanted: Vec::new(),
            isolation: Isolation::Starting,
        }));
        let seen = Arc::new(AtomicU64::new(0));
        let (calls, orders) = channel();
        let spawn = |name: &str, work: Box<dyn FnOnce() + Send>| {
            thread::Builder::new().name(name.into()).spawn(work).expect("не вдалося створити потік рушія PDF")
        };
        let (a, b, counter) = (state.clone(), state.clone(), seen.clone());
        let threads = [
            spawn("pdf-orders", Box::new(move || forward(&a, &orders))),
            spawn("pdf-engine", Box::new(move || supervise(&b, &dll, &counter, on_event))),
        ];
        Self { calls, state, seen, threads }
    }

    /// Закриває всі документи й завершує процес рушія.
    pub fn stop(self) {
        let _ = self.calls.send(Call::Stop);
        self.threads.into_iter().for_each(|t| drop(t.join()));
    }

    pub fn isolation(&self) -> Isolation {
        self.state.lock().unwrap().isolation.clone()
    }

    fn push(&self, command: Command) {
        let _ = self.calls.send(Call::Command(command));
    }

    pub fn open(&self, id: DocId, input: Input, password: Option<String>) {
        self.push(Command::Open { id, input, password });
    }

    /// Додає файли як джерела сторінок; відповідь - `EngineEvent::Attached` із тим самим `token`.
    pub fn attach(&self, id: DocId, token: u64, files: Vec<Result<Input, String>>) {
        self.push(Command::Attach { id, token, files });
    }

    /// Записує `pages` у `target`. `copy` - окремий файл, документ лишається при своєму.
    pub fn save(&self, id: DocId, pages: Pages, target: PathBuf, copy: bool, stamping: Option<Stamping>) {
        self.push(Command::Save { id, pages, target, copy, stamping });
    }

    /// Записує сторінки в новий файл; документ лишається при своєму і вважається не збереженим.
    pub fn export(
        &self,
        id: DocId,
        pages: Pages,
        target: PathBuf,
        badge: Option<Badge>,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        self.push(Command::Export { id, pages, target, badge, done: Box::new(done) });
    }

    /// Записує в `target` копію файлу `from` без активного вмісту.
    pub fn clean(&self, from: PathBuf, target: PathBuf, done: impl FnOnce(Result<(), String>) + Send + 'static) {
        self.push(Command::Clean { from, target, done: Box::new(done) });
    }

    /// Підготовка штампів; відповідь - `EngineEvent::Stamp`.
    pub fn stamp(&self, request: StampRequest) {
        self.push(Command::Stamp(request));
    }

    pub fn close(&self, id: DocId) {
        self.push(Command::Close { id });
    }

    /// Текст сторінки: відповідь - `EngineEvent::Searchable`, а з `picture` - `EngineEvent::Pictured`.
    /// `thorough` - вважати сканом і сторінку з текстом, на якій є помітна картинка.
    pub fn look_up(&self, id: DocId, page: Page, token: u64, picture: Option<ScanPage>, thorough: bool) {
        self.push(Command::LookUp { id, page, token, picture, thorough });
    }

    /// Відповідь - `EngineEvent::Extracted` із тим самим `token`.
    pub fn extract(&self, id: DocId, pages: Pages, source: Source, token: u64, mode: Mode) {
        self.push(Command::Extract { id, pages, source, token, mode });
    }

    /// Стискає сторінки в новий файл; хід - `EngineEvent::Shrinking`, кінець - `EngineEvent::Shrunk`.
    pub fn shrink(&self, id: DocId, token: u64, request: shrink::Request) {
        self.push(Command::Shrink { id, token, request });
    }

    /// Малює сторінку на принтері й чекає, доки це буде зроблено.
    pub fn draw(&self, drawing: Drawing) -> bool {
        let ask = |drawing: &Drawing| {
            let (reply, print) = channel();
            self.push(Command::Draw { drawing: drawing.clone(), reply });
            print.recv().ok().flatten()
        };
        let print = ask(&drawing).filter(Print::is_safe).or_else(|| ask(&Drawing { picture: true, ..drawing.clone() }));
        print.is_some_and(|p| p.play(&drawing))
    }

    /// Мова повідомлень про помилки.
    pub fn speak(&self, language: Language) {
        let _ = self.calls.send(Call::Speak(language));
    }

    /// Замінює чергу рендеру; перший елемент має найвищий пріоритет.
    pub fn set_wanted(&self, wanted: Vec<RenderRequest>) {
        let _ = self.calls.send(Call::Wanted { seen: self.seen.load(Ordering::Acquire), wanted });
    }

    /// Обриває процес рушія, як це зробила б помилка в ньому.
    #[cfg(test)]
    pub fn crash(&self) {
        // Відповідь на завдання приходить трохи раніше за позначку, що його зроблено.
        while !self.state.lock().unwrap().pending.is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
        let state = self.state.lock().unwrap();
        let process = state.link.as_ref().unwrap().process.as_ref().unwrap();
        process.kill();
        assert_eq!(process.exit_code(Duration::from_secs(5)), Some(1));
    }
}

/// Потік завдань: відкриває файли й передає роботу рушію.
fn forward(state: &Mutex<State>, calls: &Receiver<Call>) {
    loop {
        let watching = {
            let state = state.lock().unwrap();
            state.link.is_some() && !state.ready || state.pending.values().any(|p| matches!(p.command, Command::Close { .. }))
        };
        let call = if watching { calls.recv_timeout(Duration::from_secs(1)) } else { calls.recv().map_err(Into::into) };
        let mut state = state.lock().unwrap();
        match call {
            Ok(Call::Command(command)) => state.accept(command),
            Ok(Call::Wanted { seen, wanted }) => {
                if wanted != state.wanted || !wanted.is_empty() {
                    state.wanted.clone_from(&wanted);
                    let _ = state.send(0, Order::Wanted { seen, wanted });
                }
            }
            Ok(Call::Speak(language)) => {
                let _ = state.send(0, Order::Speak(language));
            }
            Err(RecvTimeoutError::Timeout) => state.watch(),
            Ok(Call::Stop) | Err(RecvTimeoutError::Disconnected) => {
                state.stopping = true;
                let _ = state.send(0, Order::Stop);
                return;
            }
        }
    }
}

impl State {
    /// Зупиняє рушій, якщо він не запустився або завис на документі, який уже закривають.
    fn watch(&mut self) {
        let Some(process) = self.link.as_ref().and_then(|l| l.process.as_ref()) else { return };
        if !self.ready {
            if self.started.elapsed() > START_TIME {
                process.kill();
            }
            return;
        }
        let Some((doing, since)) = &self.doing else { return };
        let doc = match doing {
            Doing::Order(seq) => self.pending.get(seq).filter(|p| p.command.is_idle_work()).and_then(|p| p.command.doc()),
            Doing::Render(request) => Some(&request.doc),
            Doing::Check(id) => Some(id),
        };
        let closing = |p: &&Pending| matches!(&p.command, Command::Close { id } if Some(id) == doc);
        if since.elapsed() > PATIENCE && self.pending.values().find(closing).is_some_and(|p| p.since.elapsed() > PATIENCE) {
            process.kill();
        }
    }
}

/// Канал від рушія й окремий потік запису до нього.
fn connect(process: Option<sandbox::Process>, mut output: impl std::io::Write + Send + 'static) -> Link {
    let (out, frames) = channel::<Vec<u8>>();
    thread::spawn(move || {
        for frame in frames {
            if output.write_all(&frame).is_err() {
                break;
            }
        }
    });
    Link { out, process }
}

/// Запускає ізольований процес рушія.
fn launch(dll: &std::path::Path) -> Result<(Link, Box<dyn std::io::Read>), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // Ці файли лежать поруч із програмою, а папки користувача ізольований процес не бачить.
    let beside = ["vcruntime140.dll", "vcruntime140_1.dll"].map(|name| exe.with_file_name(name));
    let libraries = [dll, &beside[0], &beside[1]];
    let arguments = if cfg!(test) { "--exact pdf_engine::tests::worker --nocapture" } else { sandbox::FLAG };
    let (process, input, output) = sandbox::start(&exe, arguments, &libraries)?;
    Ok((connect(Some(process), output), Box::new(input)))
}

/// Рушій у самому застосунку: лише коли ізолювати його не вдалося.
fn launch_inside() -> Result<(Link, Box<dyn std::io::Read>), String> {
    let pipes = || -> std::io::Result<_> { Ok((std::io::pipe()?, std::io::pipe()?)) };
    let ((their_input, output), (input, their_output)) = pipes().map_err(|e| e.to_string())?;
    thread::spawn(move || super::serve(their_input, their_output));
    Ok((connect(None, output), Box::new(input)))
}

/// Потік рушія: запускає процес, отримує від нього результати й замінює новим після збою.
fn supervise(state: &Mutex<State>, dll: &std::path::Path, seen: &AtomicU64, on_event: impl Fn(EngineEvent)) {
    let mut inside = false;
    loop {
        if state.lock().unwrap().stopping {
            return;
        }
        let launched = if inside { launch_inside() } else { launch(dll) };
        let error = match launched {
            Ok((link, input)) => {
                let start = Order::Start {
                    dll: dll.into(),
                    stamps: stamps::dir(),
                    owner: std::process::id(),
                    rendered: seen.load(Ordering::Acquire),
                    language: lang::current(),
                };
                {
                    let mut state = state.lock().unwrap();
                    state.attach(link, start);
                    let wanted = state.wanted.clone();
                    let _ = state.send(0, Order::Wanted { seen: seen.load(Ordering::Acquire), wanted });
                    if state.stopping {
                        let _ = state.send(0, Order::Stop);
                    }
                }
                listen(state, input, seen, inside, &on_event)
            }
            Err(e) => e,
        };

        let mut locked = state.lock().unwrap();
        let code = locked.link.as_ref().and_then(|l| l.process.as_ref()).and_then(|p| {
            // Канал обірвано або прислано нісенітницю: цей процес більше не потрібен.
            let code = p.exit_code(Duration::from_millis(200));
            p.kill();
            code
        });
        if locked.stopping {
            return;
        }
        let was_ready = locked.link.is_some() && locked.ready;
        if !was_ready && locked.isolation == Isolation::Starting {
            // Ізоляція тут не працює. Жодного документа рушій іще не читав, тож це не через них.
            log_crash(&locked, code, &format!("без ізоляції: {error}"));
            locked.isolation = Isolation::Off(match code {
                Some(code) => trf!("{error} (код {code:#x})", "{error} (code {code:#x})"),
                None => error,
            });
            (locked.link, locked.doing) = (None, None);
            inside = true;
            continue;
        }
        log_crash(&locked, code, &error);
        let (lost, render) = locked.crash();
        drop(locked);
        lost.into_iter().for_each(|p| fail(p.command, crashed(), &on_event));
        if let Some(request) = render {
            on_event(EngineEvent::Rendered(RenderedImage { request, rgba: Vec::new() }));
        }
        if !was_ready {
            // Новий процес не запускається: відповідаємо на все, що чекає, і пробуємо ще.
            let mut locked = state.lock().unwrap();
            let lost = std::mem::take(&mut locked.pending);
            let closed = std::mem::take(&mut locked.docs);
            drop(locked);
            lost.into_values().filter(|p| !matches!(p.command, Command::Open { .. } | Command::Restore { .. })).for_each(|p| fail(p.command, not_started(), &on_event));
            for id in closed.into_keys() {
                on_event(EngineEvent::OpenFailed { id, error: OpenError::Failed(not_started().into()) });
            }
            thread::sleep(Duration::from_secs(2));
        }
    }
}

/// Читає повідомлення рушія, доки канал відкритий. Повертає причину кінця.
fn listen(state: &Mutex<State>, input: Box<dyn std::io::Read>, seen: &AtomicU64, inside: bool, on_event: &impl Fn(EngineEvent)) -> String {
    const NONSENSE: &str = "рушій порушив правила обміну";
    // Малі повідомлення читаються разом, а великі зображення йдуть повз буфер.
    let mut input = BufReader::new(input);
    loop {
        let report = match wire::read::<Report>(&mut input) {
            Ok(report) => report,
            Err(e) => return e.to_string(),
        };
        let mut locked = state.lock().unwrap();
        match report {
            // Без `pdfium.dll` рушій не допоможе й поза ізоляцією, але пояснить причину сам.
            Report::Ready(Err(e)) if !inside && locked.isolation == Isolation::Starting => return e,
            Report::Ready(_) => {
                locked.ready = true;
                if !inside {
                    locked.isolation = Isolation::On;
                }
            }
            Report::Doing(doing) => locked.doing = Some((doing, Instant::now())),
            // Зроблене вже ні в чому не винне, якщо рушій упаде потім.
            Report::Done(seq) => {
                locked.pending.remove(&seq);
                locked.doing = None;
            }
            Report::Checked(id) => {
                locked.docs.get_mut(&id).into_iter().for_each(|kept| kept.check = false);
                locked.doing = None;
            }
            Report::Ask(ask) => {
                let answer = locked.answer(&ask);
                let _ = locked.send(0, Order::Answer(answer));
            }
            Report::Event(event) => {
                if !wire::is_valid(&event) {
                    return NONSENSE.into();
                }
                let rendered = matches!(event, EngineEvent::Rendered(_));
                if let EngineEvent::Shrinking { .. } = &event {
                    locked.pass_cancel();
                }
                let event = locked.receive(event);
                drop(locked);
                event.into_iter().for_each(on_event);
                if rendered {
                    seen.fetch_add(1, Ordering::AcqRel);
                }
            }
            Report::Exported(seq, result) => {
                let Some(Pending { command: Command::Export { done, .. }, .. }) = locked.pending.remove(&seq) else { return NONSENSE.into() };
                drop(locked);
                done(result);
            }
            Report::Cleaned(seq, result) => {
                let Some(mut p) = locked.pending.remove(&seq) else { return NONSENSE.into() };
                drop(locked);
                let Command::Clean { target, done, .. } = p.command else { return NONSENSE.into() };
                let result = result.and_then(|()| {
                    fs::rename(files::temporary(&target), &target).map_err(|e| trf!("Не вдалося записати файл: {e}", "Could not write the file: {e}"))
                });
                if result.is_err() {
                    p.grant.clear();
                }
                done(result);
            }
            Report::Refused(seq, text) => {
                let Some(p) = locked.pending.remove(&seq) else { return NONSENSE.into() };
                drop(locked);
                fail(p.command, &text, on_event);
            }
            Report::Drawn(seq, print) => {
                let Some(Pending { command: Command::Draw { reply, .. }, .. }) = locked.pending.remove(&seq) else { return NONSENSE.into() };
                let _ = reply.send(print);
            }
        }
    }
}

impl State {
    /// Прапорець скасування живе в застосунку; рушій дізнається про нього звідси.
    fn pass_cancel(&mut self) {
        let mut tokens = Vec::new();
        for p in self.pending.values_mut().filter(|p| !p.cancelled) {
            if let Command::Shrink { token, request, .. } = &p.command
                && request.cancel.load(Ordering::Relaxed)
            {
                p.cancelled = true;
                tokens.push(*token);
            }
        }
        for token in tokens {
            let _ = self.send(0, Order::Cancel { token });
        }
    }
}

/// Для розбору збоїв: без назв файлів.
fn log_crash(state: &State, code: Option<u32>, error: &str) {
    let doing = match &state.doing {
        Some((Doing::Order(seq), _)) => match state.pending.get(seq).map(|p| &p.command) {
            Some(Command::Open { .. }) => "відкриття",
            Some(Command::Restore { .. }) => "відновлення",
            Some(Command::Save { .. } | Command::Export { .. }) => "запис",
            Some(Command::Shrink { .. }) => "стиснення",
            Some(Command::Draw { .. }) => "друк",
            Some(_) => "читання",
            None => "між завданнями",
        },
        Some((Doing::Render(_), _)) => "малювання",
        Some((Doing::Check(_), _)) => "перевірка вмісту",
        None => "без завдань",
    };
    let dir = config::user_dir().join("logs");
    let _ = fs::create_dir_all(&dir);
    let code = code.map_or_else(|| "?".into(), |c| format!("{c:#x}"));
    let text = format!("{} код {code}, {doing}: {error}\n", crate::branding::VERSION);
    let _ = fs::write(dir.join("engine.log"), text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_engine::{PDFIUM_TESTS, page_model::main_pages};
    use std::path::Path;

    fn next(events: &Receiver<EngineEvent>) -> EngineEvent {
        events.recv_timeout(Duration::from_secs(30)).unwrap()
    }

    /// Збій посеред роботи: документ із доданим файлом живе далі, а завдання доводяться до кінця.
    #[test]
    fn crash_is_survived() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = std::env::temp_dir().join(format!("pdfws-crash-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (main, extra) = (dir.join("a.pdf"), dir.join("b.pdf"));
        fs::copy(root.join("tests/fixtures/locked_form.pdf"), &main).unwrap();
        fs::copy(root.join("tests/fixtures/text_and_scan.pdf"), &extra).unwrap();

        let (tx, events) = channel();
        let engine = Engine::start(root.join("libs/pdfium.dll"), move |e| drop(tx.send(e)));
        let id: DocId = "d".into();
        engine.open(id.clone(), Input { path: main.clone(), temporary: false }, Some("пароль1".into()));
        assert!(matches!(next(&events), EngineEvent::Opened { .. }));
        assert_eq!(engine.isolation(), Isolation::On);
        // Тимчасовий файл зникає одразу, тож повторно відкрити його можна лише з пам'яті застосунку.
        engine.attach(id.clone(), 1, vec![Err("не той".into()), Ok(Input { path: extra.clone(), temporary: true })]);
        let EngineEvent::Attached { sources, errors, .. } = next(&events) else { panic!() };
        assert_eq!((sources.len(), &errors[..], extra.exists()), (1, &["не той".to_owned()][..], false));

        for _ in 0..2 {
            engine.crash();
            let page = Page::new(sources[0].0, 0);
            let request = RenderRequest { doc: id.clone(), page, full: [60, 80], crop: [0, 0, 60, 80], thumb: true };
            engine.set_wanted(vec![request.clone()]);
            let EngineEvent::Rendered(image) = next(&events) else { panic!("про збій застосунок не мав дізнатися") };
            assert!(image.request == request && image.rgba.len() == 60 * 80 * 4);
        }

        // Збереження поверх себе: дескриптори застосунку не заважають, а після нового збою береться новий файл.
        let pages: Pages = [Page::new(sources[0].0, 0), Page::main(1)].into();
        engine.save(id.clone(), pages, main.clone(), false, None);
        let EngineEvent::Saved { info: Some(info), path, .. } = next(&events) else { panic!("не збережено") };
        assert_eq!((info.sizes.len(), path), (2, main.clone()));
        engine.crash();
        let copy = dir.join("c.pdf");
        engine.save(id.clone(), main_pages(2), copy.clone(), true, None);
        assert!(matches!(next(&events), EngineEvent::Saved { info: None, .. }));

        engine.close(id);
        assert!(matches!(next(&events), EngineEvent::Closed { .. }));
        // Файл звільнено, сміття немає.
        fs::remove_file(&main).unwrap();
        fs::remove_file(&copy).unwrap();
        fs::remove_dir(&dir).unwrap();
        engine.stop();
    }

    /// Документ, на якому рушій завис, усе одно можна закрити.
    #[test]
    fn stuck_engine_lets_the_document_close() {
        let _guard = PDFIUM_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (tx, events) = channel();
        let engine = Engine::start(root.join("libs/pdfium.dll"), move |e| drop(tx.send(e)));
        for id in ["stuck", "other"] {
            engine.open(id.into(), Input { path: root.join("tests/fixtures/text_and_scan.pdf"), temporary: false }, None);
            assert!(matches!(next(&events), EngineEvent::Opened { .. }));
        }
        thread::sleep(Duration::from_millis(300));
        let request = |id: &str| RenderRequest { doc: id.into(), page: Page::main(0), full: [9, 9], crop: [0, 0, 9, 9], thumb: true };
        {
            let mut state = engine.state.lock().unwrap();
            let long_ago = Instant::now() - PATIENCE * 2;
            let close = |id: &str| Pending { command: Command::Close { id: id.into() }, grant: Grant::default(), files: Vec::new(), cancelled: false, since: long_ago };
            state.doing = Some((Doing::Render(request("stuck")), long_ago));
            // Закривають інший документ: рушій просто зайнятий.
            state.pending.insert(100, close("other"));
            state.watch();
            assert!(state.link.as_ref().unwrap().process.as_ref().unwrap().exit_code(Duration::ZERO).is_none());
            state.pending.remove(&100);
            state.pending.insert(100, close("stuck"));
            state.watch();
        }
        assert!(matches!(next(&events), EngineEvent::Closed { id } if &*id == "stuck"));
        engine.set_wanted(vec![request("other")]);
        assert!(matches!(next(&events), EngineEvent::Rendered(image) if image.rgba.len() == 9 * 9 * 4));
        engine.stop();
    }

    /// Замір: скільки коштує передати велику сторінку з іншого процесу.
    #[test]
    #[ignore = "замір швидкості"]
    fn speed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let path = root.join("tests/fixtures/text_and_scan.pdf");
        let request = |i: u32| RenderRequest { doc: "d".into(), page: Page::main(0), full: [2480 + i, 3508], crop: [0, 0, 2480, 3508], thumb: false };
        let (tx, events) = channel();
        let engine = Engine::start(root.join("libs/pdfium.dll"), move |e| drop(tx.send(e)));
        engine.open("d".into(), Input { path, temporary: false }, None);
        next(&events);
        for _ in 0..2 {
            let started = Instant::now();
            for i in 0..20 {
                engine.set_wanted(vec![request(i)]);
                let EngineEvent::Rendered(image) = next(&events) else { panic!() };
                assert_eq!(image.rgba.len(), 2480 * 3508 * 4);
            }
            println!("{:?}: {:?} на сторінку 35 МБ", engine.isolation(), started.elapsed() / 20);
        }
        engine.stop();
    }

    #[test]
    fn guilty_task_fails_and_the_rest_continues() {
        let document = || Kept { path: None, password: None, main: Err(String::new()), extra: BTreeMap::new(), next: 1, check: true };
        let mut state = State {
            link: None,
            ready: true,
            started: Instant::now(),
            stopping: false,
            next: 0,
            pending: BTreeMap::new(),
            docs: ["a", "b"].into_iter().map(|id| (id.into(), document())).collect(),
            doing: None,
            wanted: Vec::new(),
            isolation: Isolation::On,
        };
        for index in 0..3 {
            state.accept(Command::LookUp { id: "a".into(), page: Page::main(index), token: 0, picture: None, thorough: false });
        }
        state.accept(Command::Close { id: "b".into() });
        state.doing = Some((Doing::Order(2), Instant::now()));
        let (lost, render) = state.crash();
        // Закриття документа виконувати вже нема над чим.
        assert!(matches!(&lost[..], [Pending { command: Command::LookUp { page, .. }, .. }, Pending { command: Command::Close { .. }, .. }] if page.index == 1));
        assert!(render.is_none() && state.pending.keys().eq(&[1, 3]) && state.docs.len() == 1);

        // Сторінку, на якій рушій упав, удруге не малюємо.
        let request = |index| RenderRequest { doc: "a".into(), page: Page::main(index), full: [1, 1], crop: [0, 0, 1, 1], thumb: false };
        state.wanted = vec![request(0), request(1)];
        state.doing = Some((Doing::Render(request(0)), Instant::now()));
        assert!(state.crash().1 == Some(request(0)) && state.wanted == [request(1)]);
        state.doing = Some((Doing::Check("a".into()), Instant::now()));
        state.crash();
        assert!(!state.docs["a"].check);
    }

    /// Рушій просить лише те, на що має право поточне завдання.
    #[test]
    fn foreign_files_are_refused() {
        let secret = std::env::temp_dir().join(format!("pdfws-secret-{}", std::process::id()));
        fs::write(&secret, "x").unwrap();
        let mut state = State {
            link: None,
            ready: true,
            started: Instant::now(),
            stopping: false,
            next: 0,
            pending: BTreeMap::new(),
            docs: HashMap::new(),
            doing: None,
            wanted: Vec::new(),
            isolation: Isolation::On,
        };
        state.accept(Command::Export { id: "a".into(), pages: main_pages(1), target: secret.with_extension("out"), badge: None, done: Box::new(|_| {}) });
        state.doing = Some((Doing::Order(1), Instant::now()));
        for ask in [
            Ask::Open(secret.clone(), How::Shared),
            Ask::Remove(secret.clone()),
            Ask::Stat(secret.clone()),
            Ask::Rename(secret.with_extension("out"), secret.clone()),
            Ask::Open(secret.with_extension("exe"), How::New),
        ] {
            assert!(matches!(state.answer(&ask), Answer::Failed(None, _)), "{ask:?}");
        }
        // Завдання скінчилося - скінчилося й право писати.
        state.doing = None;
        assert!(matches!(state.answer(&Ask::Open(secret.with_extension("out"), How::New)), Answer::Failed(None, _)));
        fs::remove_file(secret).unwrap();
    }
}
