//! Named Pipe IPC: JSON Lines, події документів і команди. Протокол: docs/IPC.md.
//!
//! Канал обслуговує один процес-брокер. Інші екземпляри застосунку (режим окремих вікон)
//! підключаються до нього як "peer" і передають свої події, тож зовнішній клієнт бачить
//! усі вікна через одне з'єднання. Коли брокер завершується, його місце займає інший екземпляр.

use crate::{
    branding,
    win_pipe::{self, BrokerLock, LineReader, Pipe},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::CloseHandle,
    System::{
        Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
        Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    },
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Клієнт, що не читає канал і накопичив стільки рядків, відключається.
const CLIENT_BACKLOG: usize = 4096;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocInfo {
    pub doc_id: String,
    pub path: String,
    pub pages: usize,
    pub is_dirty: bool,
    pub pid: u32,
}

/// Те, що IPC потребує від застосунку. Викликається з потоків IPC.
pub trait Handler: Send + Sync + 'static {
    fn documents(&self) -> Vec<DocInfo>;
    /// Поля відповіді або код помилки.
    fn open_file(&self, path: &str) -> Result<Value, &'static str>;
    /// `false`, якщо такого документа в цьому процесі немає.
    fn close_document(&self, doc_id: &str) -> bool;
    /// Код помилки, якщо застосунок уже закривається.
    fn activate(&self) -> Result<(), &'static str>;
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

struct Connection {
    tx: SyncSender<Arc<str>>,
    pipe: Arc<Pipe>,
    /// Рядки в черзі або в процесі запису.
    pending: Arc<AtomicUsize>,
    /// `Some`, якщо це інший екземпляр застосунку.
    peer_docs: Option<Vec<DocInfo>>,
}

impl Connection {
    fn send(&self, line: &Arc<str>) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.tx.try_send(line.clone()) {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            if matches!(e, TrySendError::Full(_)) {
                self.pipe.shutdown();
            }
        }
    }
}

enum Role {
    Connecting,
    Broker,
    Peer(Arc<Pipe>),
}

struct State {
    role: Role,
    outbox: VecDeque<Value>,
    sending: bool,
}

pub struct Node {
    name: String,
    handler: Arc<dyn Handler>,
    state: Mutex<State>,
    changed: Condvar,
    connections: Mutex<HashMap<u64, Connection>>,
    next_id: AtomicU64,
}

fn line(value: &Value) -> Arc<str> {
    format!("{value}\n").into()
}

impl Node {
    /// `lock` передається, якщо процес уже виграв вибори брокера до створення вікна.
    pub fn start(name: String, handler: Arc<dyn Handler>, lock: Option<BrokerLock>) -> Arc<Self> {
        let node = Arc::new(Self {
            name,
            handler,
            state: Mutex::new(State { role: Role::Connecting, outbox: VecDeque::new(), sending: false }),
            changed: Condvar::new(),
            connections: Mutex::default(),
            next_id: AtomicU64::new(1),
        });
        let supervisor = node.clone();
        thread::spawn(move || supervisor.supervise(lock));
        let pump = node.clone();
        thread::spawn(move || pump.pump());
        node
    }

    pub fn emit(&self, event: Value) {
        self.state.lock().unwrap().outbox.push_back(event);
        self.changed.notify_all();
    }

    pub fn status(&self) -> &'static str {
        match self.state.lock().unwrap().role {
            Role::Connecting => tr!("очікування", "waiting"),
            Role::Broker | Role::Peer(_) => tr!("активний", "active"),
        }
    }

    /// Чекає, доки з'явиться кому слухати: інший екземпляр застосунку або зовнішня програма.
    pub fn wait_for_client(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline
            && !matches!(self.state.lock().unwrap().role, Role::Peer(_))
            && self.connections.lock().unwrap().is_empty()
        {
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Чекає, доки всі події записано в канали.
    pub fn flush(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let idle = {
                let s = self.state.lock().unwrap();
                s.outbox.is_empty() && !s.sending
            };
            if idle && self.connections.lock().unwrap().values().all(|c| c.pending.load(Ordering::SeqCst) == 0) {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn set_role(&self, role: Role) {
        self.state.lock().unwrap().role = role;
        self.changed.notify_all();
    }

    fn supervise(self: Arc<Self>, mut lock: Option<BrokerLock>) {
        loop {
            if let Some(held) = lock.take().or_else(|| win_pipe::try_broker_lock(&self.name)) {
                self.clone().serve();
                drop(held);
            } else if let Ok(pipe) = win_pipe::connect(&self.name, Duration::from_secs(1)) {
                self.run_peer(Arc::new(pipe));
            }
            self.set_role(Role::Connecting);
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Відправляє чергу подій згідно з поточною роллю. Невдалу подію повторює після зміни ролі.
    fn pump(&self) {
        loop {
            let (event, peer) = {
                let mut s = self.state.lock().unwrap();
                s.sending = false;
                while s.outbox.is_empty() || matches!(s.role, Role::Connecting) {
                    s = self.changed.wait(s).unwrap();
                }
                s.sending = true;
                let peer = if let Role::Peer(p) = &s.role { Some(p.clone()) } else { None };
                (s.outbox.pop_front().unwrap(), peer)
            };
            match peer {
                None => self.broadcast(&event),
                Some(pipe) => {
                    let message = json!({"peer": "EVENT", "event": event, "docs": self.handler.documents()});
                    if pipe.write_all(line(&message).as_bytes(), WRITE_TIMEOUT).is_err() {
                        let mut s = self.state.lock().unwrap();
                        s.outbox.push_front(event);
                        if matches!(&s.role, Role::Peer(p) if Arc::ptr_eq(p, &pipe)) {
                            s.role = Role::Connecting;
                        }
                        pipe.shutdown();
                    }
                }
            }
        }
    }

    // ---- Роль peer ----

    fn run_peer(&self, pipe: Arc<Pipe>) {
        let hello = json!({"peer": "HELLO", "docs": self.handler.documents()});
        if pipe.write_all(line(&hello).as_bytes(), WRITE_TIMEOUT).is_err() {
            return;
        }
        self.set_role(Role::Peer(pipe.clone()));
        let mut reader = LineReader::new(&pipe);
        while let Ok(text) = reader.next_line() {
            let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
            if message["peer"] == "CLOSE"
                && let Some(id) = message["doc_id"].as_str()
            {
                self.handler.close_document(id);
            }
        }
    }

    // ---- Роль брокера ----

    fn serve(self: Arc<Self>) {
        let Ok(mut listener) = win_pipe::create_server(&self.name) else { return };
        self.set_role(Role::Broker);
        loop {
            let accepted = listener.accept();
            // Наступний екземпляр створюємо одразу, щоб канал не зникав для нових клієнтів.
            let next = loop {
                match win_pipe::create_server(&self.name) {
                    Ok(p) => break p,
                    Err(_) => thread::sleep(Duration::from_millis(100)),
                }
            };
            let pipe = std::mem::replace(&mut listener, next);
            if accepted.is_ok() {
                self.clone().add_connection(Arc::new(pipe));
            }
        }
    }

    fn add_connection(self: Arc<Self>, pipe: Arc<Pipe>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = sync_channel::<Arc<str>>(CLIENT_BACKLOG);
        let pending = Arc::new(AtomicUsize::new(0));
        self.connections.lock().unwrap().insert(
            id,
            Connection { tx, pipe: pipe.clone(), pending: pending.clone(), peer_docs: None },
        );

        let writer_pipe = pipe.clone();
        thread::spawn(move || {
            let mut alive = true;
            for text in rx {
                alive = alive && writer_pipe.write_all(text.as_bytes(), WRITE_TIMEOUT).is_ok();
                if !alive {
                    writer_pipe.shutdown();
                }
                pending.fetch_sub(1, Ordering::SeqCst);
            }
        });

        thread::spawn(move || {
            let mut reader = LineReader::new(&pipe);
            while let Ok(text) = reader.next_line() {
                if text.is_empty() {
                    continue;
                }
                let reply = match serde_json::from_str::<Value>(&text) {
                    Ok(message) if message.get("peer").is_some() => {
                        self.on_peer_message(id, message);
                        continue;
                    }
                    Ok(message) => self.on_command(&message),
                    Err(_) => json!({"reply": null, "ok": false, "error": "invalid_json"}),
                };
                if let Some(c) = self.connections.lock().unwrap().get(&id) {
                    c.send(&line(&reply));
                }
            }
            let gone = self.connections.lock().unwrap().remove(&id);
            if let Some(docs) = gone.and_then(|c| c.peer_docs) {
                self.on_peer_gone(pipe.client_pid(), docs);
            }
        });
    }

    fn broadcast(&self, event: &Value) {
        let text = line(event);
        for c in self.connections.lock().unwrap().values().filter(|c| c.peer_docs.is_none()) {
            c.send(&text);
        }
    }

    fn on_peer_message(&self, id: u64, mut message: Value) {
        if let Some(c) = self.connections.lock().unwrap().get_mut(&id) {
            c.peer_docs = Some(serde_json::from_value(message["docs"].take()).unwrap_or_default());
        }
        let event = message["event"].take();
        if event.is_object() {
            self.broadcast(&event);
        }
    }

    /// Екземпляр зник, не закривши документи (аварія): повідомляємо замість нього.
    fn on_peer_gone(&self, pid: u32, docs: Vec<DocInfo>) {
        if docs.is_empty() {
            return;
        }
        // Дескриптори файлів гарантовано звільнені лише після завершення процесу і його рушія PDF.
        if !wait_exit(pid) || !children(pid).into_iter().all(wait_exit) {
            return;
        }
        for doc in docs {
            self.broadcast(&json!({
                "event": "DOCUMENT_CLOSED", "ts": now_ms(), "pid": pid, "doc_id": doc.doc_id,
                "path": doc.path, "final_path": doc.path, "file_unlocked": true, "reason": "process_exited",
            }));
        }
    }

    fn all_documents(&self) -> Vec<DocInfo> {
        let mut docs = self.handler.documents();
        docs.extend(self.connections.lock().unwrap().values().filter_map(|c| c.peer_docs.clone()).flatten());
        docs
    }

    fn close_anywhere(&self, doc_id: &str) -> bool {
        if self.handler.close_document(doc_id) {
            return true;
        }
        let connections = self.connections.lock().unwrap();
        let owner = connections
            .values()
            .find(|c| c.peer_docs.as_ref().is_some_and(|d| d.iter().any(|d| d.doc_id == doc_id)));
        if let Some(c) = owner {
            c.send(&line(&json!({"peer": "CLOSE", "doc_id": doc_id})));
        }
        owner.is_some()
    }

    fn on_command(&self, message: &Value) -> Value {
        let cmd = message["cmd"].as_str().unwrap_or_default();
        let result = match cmd {
            "PING" => {
                let ids: Vec<_> = self.all_documents().into_iter().map(|d| d.doc_id).collect();
                Ok(json!({"app": branding::IPC_APP, "version": branding::VERSION, "documents": ids}))
            }
            "GET_OPEN_DOCUMENTS" => Ok(json!({"documents": self.all_documents()})),
            "OPEN_FILE" => match message["path"].as_str() {
                Some(path) => self.handler.open_file(path),
                None => Err("missing_path"),
            },
            "CLOSE_DOCUMENT" => match message["doc_id"].as_str() {
                Some(id) if self.close_anywhere(id) => Ok(json!({"doc_id": id})),
                Some(_) => Err("unknown_doc_id"),
                None => Err("missing_doc_id"),
            },
            "ACTIVATE" => self.handler.activate().map(|()| json!({})),
            _ => Err("unknown_cmd"),
        };
        let (mut reply, ok) = match result {
            Ok(fields) => (fields, true),
            Err(error) => (json!({"error": error}), false),
        };
        reply["reply"] = cmd.into();
        reply["ok"] = ok.into();
        if let Some(id) = message.get("id") {
            reply["id"] = id.clone();
        }
        reply
    }
}

/// Одна команда з очікуванням відповіді (для передачі файлів уже запущеному екземпляру).
/// Події, що надходять тим самим каналом, пропускаються.
pub fn request(pipe: &Pipe, command: &Value) -> Option<Value> {
    pipe.write_all(line(command).as_bytes(), WRITE_TIMEOUT).ok()?;
    let mut reader = LineReader::new(pipe);
    loop {
        let reply: Value = serde_json::from_str(&reader.next_line().ok()?).ok()?;
        if reply.get("reply").is_some() {
            return Some(reply);
        }
    }
}
/// Чекає на завершення процесу; зниклого раніше чекати нема чого.
pub fn wait_exit(pid: u32) -> bool {
    // SAFETY: дескриптор закривається тут же.
    unsafe {
        OpenProcess(PROCESS_SYNCHRONIZE, false, pid).map_or(true, |process| {
            let done = WaitForSingleObject(process, 10_000).0 == 0;
            let _ = CloseHandle(process);
            done
        })
    }
}

/// Процеси цієї ж програми, запущені процесом `parent`. Після його аварії вони завершуються на мить пізніше.
fn children(parent: u32) -> Vec<u32> {
    let own = std::env::current_exe().unwrap_or_default();
    let own = own.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut found = Vec::new();
    // SAFETY: розмір структури вказано, знімок закривається тут же.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return found };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let end = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            if entry.th32ParentProcessID == parent && String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase() == own {
                found.push(entry.th32ProcessID);
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

