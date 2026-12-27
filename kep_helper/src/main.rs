#![windows_subsystem = "windows"]
//! Процес-посередник: приймає команди через stdin і виконує їх бібліотекою `EUSignCP.dll`.

mod eusign;

use eusign::{Api, CertInfo, CertOwnerInfo, Handle, KeyMedia, Person, SignInfo, TimeInfo, c_text, decode, read_text};
use kep_helper::{
    Authority, Blobs, Failure, Format, Key, Request, Response, SETTINGS_KEY, Signer, Status, TimeSource, Trouble, receive, send,
};
use std::{
    ffi::{CString, c_char},
    io::{BufReader, BufWriter, stdin, stdout},
    path::Path,
    ptr::{null, null_mut},
};
use zeroize::{Zeroize, Zeroizing};

type Reply = Result<(Response, Vec<Vec<u8>>), Failure>;

// Коди з EUSignCP; тексти до них бібліотека дає сама.
const BAD_PRIVATE_KEY: u32 = 0x18;
const CERT_NOT_FOUND: u32 = 0x33;
const REVOKED_BY_OCSP: u32 = 0x53;
/// Пошкоджені дані, помилка криптоперетворень, невірний підпис; пошкоджений, прострочений,
/// відкликаний за СВС і відкликаний за OCSP сертифікат. Решта помилок лише не дає перевірити.
const FATAL: [u32; 7] = [0x21, 0x22, 0x23, 0x32, 0x34, 0x35, REVOKED_BY_OCSP];

fn main() {
    let (mut input, mut output) = (BufReader::new(stdin().lock()), BufWriter::new(stdout().lock()));
    let mut session = None;
    // Застосунок закрив канал або завершився - завершуємося й ми.
    while let Ok((request, blobs)) = receive::<Request>(&mut input) {
        let reply = match (request, &mut session) {
            (Request::Start { library, store, authorities }, _) => {
                Session::start(&library, &store, authorities).map(|s| {
                    session = Some(s);
                    (Response::Done, Vec::new())
                })
            }
            (request, Some(session)) => session.answer(request, blobs),
            (_, None) => Err(other("Бібліотеку підпису не запущено.")),
        };
        let (response, blobs) = reply.unwrap_or_else(|e| (Response::Failed(e), Vec::new()));
        let blobs: Vec<&[u8]> = blobs.iter().map(|b| &b[..]).collect();
        let sent = send(&mut output, &response, &blobs);
        if sent.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::FileTooLarge) {
            let _ = send(&mut output, &Response::Failed(other("Файл завеликий для перевірки підпису.")), &[]);
        } else if sent.is_err() {
            return;
        }
    }
}

fn other(text: impl Into<String>) -> Failure {
    Failure { trouble: Trouble::Other, text: text.into() }
}

struct Session {
    api: Api,
    context: Handle,
    authorities: Vec<Authority>,
    key: Option<OpenKey>,
}

struct OpenKey {
    handle: Handle,
    algorithm: u32,
    /// Де брати позначку часу, якщо цього не сказано в сертифікаті.
    tsp: (String, String),
}

/// Адреси в `CAs.json` бувають без порту.
fn port(text: &str) -> &str {
    if text.is_empty() { "80" } else { text }
}

impl Session {
    fn start(library: &Path, store: &Path, authorities: Vec<Authority>) -> Result<Self, Failure> {
        // Базові бібліотеки EUSignCP шукає в поточному каталозі.
        if let Some(dir) = library.parent() {
            let _ = std::env::set_current_dir(dir);
        }
        let api = Api::load(library).map_err(|e| other(format!("Не вдалося завантажити {}: {e}", library.display())))?;
        let certificates = store.join("certificates");
        std::fs::create_dir_all(&certificates).map_err(|e| other(format!("Не вдалося створити каталог сертифікатів: {e}")))?;
        let path = |p: &Path| {
            p.to_str().and_then(c_text).ok_or_else(|| other(format!("Непідтримувані символи в шляху {}", p.display())))
        };
        let certificates = path(&certificates)?;
        let settings = c_text(SETTINGS_KEY).unwrap_or_default();
        let empty = c"".as_ptr();
        // SAFETY: рядки живуть до кінця функції, бібліотека їх копіює.
        unsafe {
            // Без вікон бібліотеки: усі повідомлення показує застосунок.
            (api.set_ui_mode)(0);
            let forbid = 1u32;
            (api.set_parameter)(c"ForbidChdir".as_ptr(), &forbid, 4);
            // Власний розділ, щоб не змінювати налаштувань програм ІІТ. Файл параметрів (`EUSetSettingsFilePath`)
            // не годиться: з ним версія 1.3.1.224 відмовляє в `EUInitialize` («Операція не підтримується»).
            const CURRENT_USER: u32 = 2;
            check(&api, (api.set_settings_key)(CURRENT_USER, settings.as_ptr()))?;
            check(&api, (api.initialize)())?;
            // Ініціалізація повертає вікна бібліотеки, тож вимикаємо їх ще раз.
            (api.set_ui_mode)(0);
            // `EUInitialize` скидає цей параметр, тому лише тут.
            let nothing = 0u32;
            check(&api, (api.set_parameter)(c"SaveSettings".as_ptr(), &nothing, 4))?;
            let timeout = 7000u32;
            (api.set_parameter)(c"ConnectionsTimeout".as_ptr(), &timeout, 4);
            check(&api, (api.set_mode)(0))?;
            // Стан сертифікатів не запам'ятовуємо (останній параметр): інакше перевірка без сервера
            // статусів зараховується й наступній, і підпис хибно визнається вірним.
            check(&api, (api.set_store)(certificates.as_ptr(), 0, 0, 0, 0, 0, 1, 0))?;
            check(&api, (api.set_proxy)(0, 1, empty, c"3128".as_ptr(), empty, empty, 0))?;
            // Без параметрів TSP бібліотека не відкриває сховища сертифікатів.
            check(&api, (api.set_tsp)(0, empty, c"80".as_ptr()))?;
            check(&api, (api.set_ldap)(0, empty, c"389".as_ptr(), 1, empty, empty))?;
            check(&api, (api.set_cmp)(0, empty, c"80".as_ptr(), empty))?;
            // Без цього не працює й окремий запит статусу.
            check(&api, set_ocsp(&api, true))?;
            check(&api, (api.set_ocsp_access_mode)(1))?;
            for a in authorities.iter().filter(|a| !a.ocsp_access_point_address.is_empty()) {
                let (address, port) = (c_text(&a.ocsp_access_point_address), c_text(port(&a.ocsp_access_point_port)));
                for name in &a.issuer_cns {
                    if let (Some(name), Some(address), Some(port)) = (c_text(name), &address, &port) {
                        (api.set_ocsp_access)(name.as_ptr(), address.as_ptr(), port.as_ptr());
                    }
                }
            }
            let mut context = null_mut();
            check(&api, (api.ctx_create)(&mut context))?;
            Ok(Self { api, context, authorities, key: None })
        }
    }

    fn answer(&mut self, request: Request, blobs: Blobs) -> Reply {
        let done = |r| Ok((r, Vec::new()));
        match request {
            Request::Start { .. } => done(Response::Done),
            Request::Verify { asic, online } => {
                let mut blobs = blobs.into_iter();
                let container = blobs.next().unwrap_or_default();
                if asic {
                    self.verify_asic(&container, online)
                } else {
                    let container = from_base64(&container).map_or(container, Zeroizing::new);
                    self.verify_cms(&container, blobs.next().as_deref().map(|b| &b[..]), online)
                }
            }
            Request::Media => done(Response::Media(self.media())),
            Request::Aliases => done(Response::Aliases(self.aliases(blobs.first().map_or(&[], |b| &b[..])))),
            Request::OpenKey { key, password, authority } => {
                self.close_key();
                let owner = self.open_key(&key, &password, authority, &blobs)?;
                done(Response::Owner(Box::new(owner)))
            }
            Request::Sign { format, name, timestamp } => {
                // Статус сертифіката перевірено, коли відкривали ключ.
                let signed = self.without_ocsp(|| self.sign(blobs.first().map_or(&[], |b| &b[..]), format, &name, timestamp))?;
                Ok((Response::Signed, vec![signed]))
            }
            Request::CloseKey => {
                self.close_key();
                done(Response::Done)
            }
        }
    }

    /// Забирає байти, виділені бібліотекою.
    unsafe fn take(&self, data: *mut u8, len: u32) -> Vec<u8> {
        if data.is_null() {
            return Vec::new();
        }
        // SAFETY: бібліотека виділила `len` байтів і віддала їх нам.
        unsafe {
            let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
            (self.api.free)(data);
            bytes
        }
    }

    /// Виконує дію без звернень до серверів статусів сертифікатів.
    fn without_ocsp<T>(&self, action: impl FnOnce() -> T) -> T {
        // SAFETY: лише перемикає параметр бібліотеки.
        unsafe {
            set_ocsp(&self.api, false);
            let result = action();
            set_ocsp(&self.api, true);
            result
        }
    }

    fn verify_cms(&self, sign: &[u8], original: Option<&[u8]>, online: bool) -> Reply {
        let (data, len, api) = (sign.as_ptr(), sign.len() as u32, &self.api);
        let (mut count, mut inside) = (0, 0);
        // SAFETY: буфери живуть протягом викликів, структури відповідають настанові.
        unsafe {
            let read = |code| check(api, code).map_err(|e| Failure { trouble: Trouble::Format, ..e });
            read((api.signs_count)(null(), data, len, &mut count))?;
            read((api.has_data)(null(), data, len, &mut inside))?;
            if inside == 0 && original.is_none() {
                return Ok((Response::OriginalNeeded, Vec::new()));
            }
            let mut signers = Vec::new();
            for i in 0..count {
                let run = || {
                    let (mut out, mut out_len) = (null_mut(), 0);
                    let mut info: SignInfo = std::mem::zeroed();
                    let code = match original.filter(|_| inside == 0) {
                        Some(file) => (api.verify_external)(
                            file.as_ptr(), file.len() as u32, i, null(), data, len, null(), 1, 0, &mut info,
                        ),
                        None => (api.verify_internal)(
                            i, null(), data, len, null(), 1, 0, &mut out, &mut out_len, &mut info,
                        ),
                    };
                    if !out.is_null() {
                        (api.free)(out);
                    }
                    if code == 0 {
                        (api.free_sign_info)(&mut info);
                    }
                    code
                };
                let (mut cert, mut time) = (null_mut(), null_mut());
                let (mut der, mut der_len) = (null_mut(), 0);
                (api.signer_info)(i, null(), data, len, &mut cert, &mut der, &mut der_len);
                let der = self.take(der, der_len);
                (api.sign_time)(i, null(), data, len, &mut time);
                signers.push(self.signer(self.judge(online, &der, run), cert, time));
            }
            let (mut out, mut out_len) = (null_mut(), 0);
            let mut files = Vec::new();
            if inside != 0 {
                read((api.signed_data)(null(), data, len, &mut out, &mut out_len))?;
                files.push(self.take(out, out_len));
            }
            Ok((Response::Verified { signers, names: vec![String::new(); files.len()] }, files))
        }
    }

    fn verify_asic(&self, container: &[u8], online: bool) -> Reply {
        let (data, len, api) = (container.as_ptr(), container.len() as u32, &self.api);
        let mut count = 0;
        // SAFETY: як у `verify_cms`.
        unsafe {
            check(api, (api.asic_count)(data, len, &mut count)).map_err(|e| Failure { trouble: Trouble::Format, ..e })?;
            let (mut signers, mut raw_names) = (Vec::new(), Vec::<Vec<u8>>::new());
            for i in 0..count {
                let run = || {
                    let mut info: SignInfo = std::mem::zeroed();
                    let code = (api.asic_verify)(i, data, len, &mut info);
                    if code == 0 {
                        (api.free_sign_info)(&mut info);
                    }
                    code
                };
                let (mut cert, mut time, mut covered) = (null_mut(), null_mut(), 1);
                let (mut der, mut der_len) = (null_mut(), 0);
                (api.asic_signer)(i, data, len, &mut cert, &mut der, &mut der_len);
                let der = self.take(der, der_len);
                (api.asic_time)(i, data, len, &mut time);
                (api.asic_covered)(i, data, len, &mut covered);
                let mut signer = self.signer(self.judge(online, &der, run), cert, time);
                signer.partial = covered == 0;
                signers.push(signer);
                let mut list = null_mut();
                if (api.asic_references)(i, data, len, &mut list) == 0 && !list.is_null() {
                    for name in list_items(list) {
                        if !raw_names.contains(&name) {
                            raw_names.push(name);
                        }
                    }
                    (api.free)(list.cast());
                }
            }
            let (mut names, mut files) = (Vec::new(), Vec::new());
            for name in raw_names {
                let Ok(reference) = CString::new(name) else { continue };
                let (mut out, mut out_len) = (null_mut(), 0);
                if (api.asic_reference)(data, len, reference.as_ptr(), &mut out, &mut out_len) == 0 {
                    files.push(self.take(out, out_len));
                    // Імена в ZIP бувають в UTF-8, а бібліотека працює в CP1251.
                    let name = reference.as_bytes();
                    names.push(String::from_utf8(name.to_vec()).unwrap_or_else(|_| decode(name)));
                }
            }
            Ok((Response::Verified { signers, names }, files))
        }
    }

    /// `run` - перевірка цілості підпису й ланцюжка сертифікатів без мережі.
    ///
    /// Статус сертифіката питаємо окремо: якщо в сертифікаті немає адреси OCSP, бібліотека
    /// мовчки вважає його чинним, а недоступний сервер і відкликаний сертифікат не розрізняє.
    fn judge(&self, online: bool, certificate: &[u8], run: impl FnOnce() -> u32) -> (Status, String) {
        let code = self.without_ocsp(run);
        if code != 0 {
            let status = if FATAL.contains(&code) { Status::Invalid } else { Status::Unconfirmed };
            return (status, self.api.describe(code));
        }
        if !online {
            return (Status::Unconfirmed, "Підпис цілий, але статус сертифіката не перевірено.".into());
        }
        match self.certificate_status(certificate) {
            0 => (Status::Valid, String::new()),
            REVOKED_BY_OCSP => (Status::Invalid, self.api.describe(REVOKED_BY_OCSP)),
            code => {
                let reason = self.api.describe(code);
                (Status::Unconfirmed, format!("Підпис цілий, але статус сертифіката не перевірено. {reason}"))
            }
        }
    }

    /// Нуль - сервер надавача щойно підтвердив, що сертифікат чинний.
    fn certificate_status(&self, certificate: &[u8]) -> u32 {
        // SAFETY: буфер живе протягом виклику.
        unsafe { (self.api.check_by_ocsp)(certificate.as_ptr(), certificate.len() as u32) }
    }

    unsafe fn signer(&self, (status, note): (Status, String), cert: *mut CertInfo, time: *mut TimeInfo) -> Signer {
        let mut signer = Signer { status, note, ..Default::default() };
        // SAFETY: вказівники або нульові, або щойно заповнені бібліотекою.
        unsafe {
            if let Some(cert) = cert.as_ref() {
                fill(&mut signer, cert);
                (self.api.free_cert_info)(std::ptr::from_ref(cert).cast_mut());
            }
            if let Some(t) = time.as_ref() {
                (signer.time, signer.time_source) = if t.has_sign_stamp != 0 {
                    (Some(t.sign_stamp.moment()), TimeSource::Tsp)
                } else if t.has_time != 0 {
                    let source = if t.is_stamp != 0 { TimeSource::Tsp } else { TimeSource::Local };
                    (Some(t.time.moment()), source)
                } else {
                    (None, TimeSource::None)
                };
                (self.api.free_time_info)(time);
            }
        }
        signer
    }

    fn media(&self) -> Vec<(String, Vec<String>)> {
        let name = |read: &dyn Fn(*mut u8) -> u32| {
            // За настановою назва займає не більш як 257 байтів.
            let mut buffer = [0u8; 1024];
            (read(buffer.as_mut_ptr()) == 0).then(|| {
                let end = buffer.iter().position(|b| *b == 0).unwrap_or(0);
                decode(&buffer[..end])
            })
        };
        // SAFETY: буфер більший за найдовшу назву.
        (0..64)
            .map_while(|kind| Some((kind, name(&|b| unsafe { (self.api.media_kinds)(kind, b) })?)))
            .map(|(kind, title)| {
                let devices = (0..64).map_while(|d| name(&|b| unsafe { (self.api.media_devices)(kind, d, b) })).collect();
                (title, devices)
            })
            .collect()
    }

    fn aliases(&self, container: &[u8]) -> Vec<String> {
        self.raw_aliases(container).iter().map(|a| decode(a.as_bytes())).collect()
    }

    fn raw_aliases(&self, container: &[u8]) -> Vec<CString> {
        (0..64)
            .map_while(|i| {
                let mut alias: *mut c_char = null_mut();
                // SAFETY: рядок виділяє бібліотека, ми його копіюємо й звільняємо.
                unsafe {
                    let code = (self.api.jks_alias)(container.as_ptr(), container.len() as u32, i, &mut alias);
                    if code != 0 || alias.is_null() {
                        return None;
                    }
                    let name = std::ffi::CStr::from_ptr(alias).to_owned();
                    (self.api.free)(alias.cast());
                    Some(name)
                }
            })
            .collect()
    }

    /// Ключ із контейнера JKS; його сертифікати йдуть до сховища.
    fn jks_key(&self, container: &[u8], alias: &str) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let alias = self.raw_aliases(container).into_iter().find(|a| decode(a.as_bytes()) == alias);
        let alias = alias.ok_or_else(|| other("У контейнері немає вибраного ключа."))?;
        let (mut key, mut len, mut count, mut certs, mut lens) = (null_mut(), 0, 0, null_mut(), null_mut());
        // SAFETY: усі вихідні масиви виділяє бібліотека, після копіювання їх звільнено.
        unsafe {
            let code = (self.api.jks_key)(
                container.as_ptr(), container.len() as u32, alias.as_ptr(),
                &mut key, &mut len, &mut count, &mut certs, &mut lens,
            );
            check(&self.api, code)?;
            for i in 0..count as usize {
                (self.api.save_certificate)(*certs.add(i), *lens.add(i));
            }
            if !certs.is_null() {
                (self.api.free_certificates_array)(count, certs, lens);
            }
            Ok(Zeroizing::new(self.take(key, len)))
        }
    }

    fn open_key(&mut self, key: &Key, password: &str, authority: Option<usize>, blobs: &Blobs) -> Result<Signer, Failure> {
        let wrong = |text: &str| Failure { trouble: Trouble::Password, text: text.into() };
        let password = c_text(password).ok_or_else(|| wrong("У паролі є непідтримувані символи."))?;
        let password = Zeroizing::new(password.into_bytes_with_nul());
        let source = match key {
            Key::File { alias } => {
                let (file, certificates) = blobs.split_first().ok_or_else(|| other("Файл ключа не прочитано."))?;
                for c in certificates {
                    // SAFETY: буфер живе протягом виклику. Чужий або зайвий файл просто не збережеться.
                    unsafe {
                        if (self.api.save_certificate)(c.as_ptr(), c.len() as u32) != 0 {
                            (self.api.save_certificates)(c.as_ptr(), c.len() as u32);
                        }
                    }
                }
                Source::File(match alias {
                    Some(alias) => self.jks_key(file, alias)?,
                    None => file.clone(),
                })
            }
            Key::Media { kind, device } => {
                let all = self.media();
                let kind = all.iter().position(|(k, _)| k == kind);
                let device = kind.and_then(|k| all[k].1.iter().position(|d| d == device));
                let (Some(kind), Some(device)) = (kind, device) else {
                    return Err(other("Носій ключа не підключено."));
                };
                let mut media = KeyMedia { kind: kind as u32, device: device as u32, password: [0; 65] };
                if password.len() > media.password.len() {
                    return Err(wrong("Пароль завеликий для цього носія."));
                }
                media.password[..password.len()].copy_from_slice(&password);
                Source::Media(media)
            }
        };
        // Статус сертифіката перевіримо окремо: інакше без зв'язку ключ узагалі не читається.
        let read = || self.without_ocsp(|| self.read_key(&source, &password));
        let handle = match read() {
            Err(CERT_NOT_FOUND) => {
                self.fetch_certificates(&source, &password, authority)?;
                read()
            }
            other => other,
        }
        .map_err(|code| self.key_failure(code))?;
        let checked = self.own_certificate(handle).and_then(|(algorithm, tsp, mut owner, certificate)| {
            match self.certificate_status(&certificate) {
                0 => {}
                REVOKED_BY_OCSP => return Err(self.key_failure(REVOKED_BY_OCSP)),
                code => {
                    owner.status = Status::Unconfirmed;
                    owner.note = format!("Статус сертифіката не перевірено. {}", self.api.describe(code));
                }
            }
            Ok((algorithm, tsp, owner))
        });
        match checked {
            Ok((algorithm, tsp, owner)) => {
                self.key = Some(OpenKey { handle, algorithm, tsp });
                Ok(owner)
            }
            Err(e) => {
                // SAFETY: контекст ключа щойно отримано й більше ніде не використовується.
                unsafe { (self.api.ctx_free_key)(handle) };
                Err(e)
            }
        }
    }

    fn key_failure(&self, code: u32) -> Failure {
        let trouble = match code {
            BAD_PRIVATE_KEY => Trouble::Password,
            CERT_NOT_FOUND | REVOKED_BY_OCSP => Trouble::Certificate,
            _ => Trouble::Other,
        };
        Failure { trouble, text: self.api.describe(code) }
    }

    fn read_key(&self, source: &Source, password: &[u8]) -> Result<Handle, u32> {
        let mut handle = null_mut();
        // SAFETY: пароль закінчується нулем, структури відповідають настанові.
        let code = unsafe {
            let mut owner: CertOwnerInfo = std::mem::zeroed();
            let code = match source {
                Source::Media(media) => (self.api.ctx_read_media)(self.context, media, &mut handle, &mut owner),
                Source::File(file) => (self.api.ctx_read_binary)(
                    self.context, file.as_ptr(), file.len() as u32, password.as_ptr().cast(), &mut handle, &mut owner,
                ),
            };
            if code == 0 {
                (self.api.ctx_free_owner)(self.context, &mut owner);
            }
            code
        };
        if code == 0 { Ok(handle) } else { Err(code) }
    }

    /// Просить сертифікат ключа в надавачів (CMP).
    fn fetch_certificates(&self, source: &Source, password: &[u8], authority: Option<usize>) -> Result<(), Failure> {
        let missing = |text: String| Failure { trouble: Trouble::Certificate, text };
        let mut servers: Vec<&str> = self
            .authorities
            .iter()
            .enumerate()
            .filter(|(i, a)| authority.is_none_or(|n| n == *i) && !a.cmp_address.is_empty())
            .map(|(_, a)| a.cmp_address.as_str())
            .collect();
        servers.dedup();
        let (mut info, mut info_len, mut certs, mut certs_len) = (null_mut(), 0, null_mut(), 0);
        // SAFETY: списки серверів закінчуються подвійним нулем, вихідні буфери звільняє `take`.
        unsafe {
            let code = match source {
                Source::Media(media) => (self.api.key_info_media)(media, &mut info, &mut info_len),
                Source::File(file) => (self.api.key_info_binary)(
                    file.as_ptr(), file.len() as u32, password.as_ptr().cast(), &mut info, &mut info_len,
                ),
            };
            if code != 0 {
                return Err(self.key_failure(code));
            }
            let info = self.take(info, info_len);
            let list: Vec<u8> = servers.iter().flat_map(|s| s.bytes().chain([0])).chain([0]).collect();
            let code = (self.api.certificates_by_key)(
                info.as_ptr(), info.len() as u32, list.as_ptr().cast(), "80\0\0".as_ptr().cast(), &mut certs, &mut certs_len,
            );
            if code != 0 {
                return Err(missing(format!("Сертифікат цього ключа не знайдено. {}", self.api.describe(code))));
            }
            let certs = self.take(certs, certs_len);
            match (self.api.save_certificates)(certs.as_ptr(), certs.len() as u32) {
                0 => Ok(()),
                code => Err(missing(self.api.describe(code))),
            }
        }
    }

    /// Сертифікат, яким ключ підписує: алгоритм, адреса TSP і власник.
    fn own_certificate(&self, key: Handle) -> Result<(u32, (String, String), Signer, Vec<u8>), Failure> {
        for i in 0..16 {
            let (mut info, mut der, mut der_len) = (null_mut(), null_mut(), 0);
            // SAFETY: вихідні дані виділяє бібліотека, після копіювання їх звільнено.
            unsafe {
                if (self.api.ctx_certificate)(key, i, &mut info, &mut der, &mut der_len) != 0 {
                    break;
                }
                let certificate = self.take(der, der_len);
                let Some(cert) = info.as_ref() else { break };
                let algorithm = match cert.key_type {
                    2 => eusign::SIGN_RSA,
                    4 => eusign::SIGN_ECDSA,
                    _ => eusign::SIGN_DSTU_GOST,
                };
                let signs = cert.key_usage & eusign::KEY_USAGE_SIGNATURE != 0;
                let mut owner = Signer { status: Status::Valid, ..Default::default() };
                fill(&mut owner, cert);
                (self.api.ctx_free_cert_info)(self.context, info);
                if signs {
                    let from = self.authorities.iter().find(|a| a.issuer_cns.contains(&owner.issuer));
                    let tsp = from.map(|a| (a.tsp_address.clone(), port(&a.tsp_address_port).to_owned())).unwrap_or_default();
                    return Ok((algorithm, tsp, owner, certificate));
                }
            }
        }
        Err(Failure { trouble: Trouble::Certificate, text: "Серед сертифікатів ключа немає призначеного для підпису.".into() })
    }

    fn sign(&self, data: &[u8], format: Format, name: &str, timestamp: bool) -> Result<Vec<u8>, Failure> {
        let api = &self.api;
        let key = self.key.as_ref().ok_or_else(|| other("Ключ не відкрито."))?;
        let level = if timestamp { eusign::CADES_T } else { eusign::CADES_BES };
        let (address, tsp_port) = (c_text(&key.tsp.0).unwrap_or_default(), c_text(port(&key.tsp.1)).unwrap_or_default());
        let (mut out, mut out_len) = (null_mut(), 0);
        // SAFETY: буфери живуть протягом викликів, `take` забирає результат.
        unsafe {
            check(api, (api.set_tsp)(timestamp.into(), address.as_ptr(), tsp_port.as_ptr()))?;
            check(api, (api.set_parameter)(c"SignType".as_ptr(), &level, 4))?;
            let stamp = u32::from(timestamp);
            check(api, (api.set_parameter)(c"SignIncludeContentTimeStamp".as_ptr(), &stamp, 4))?;
            let code = match format {
                Format::Asic => {
                    let mut names = eusign::encode(name).ok_or_else(|| other("У назві файлу є непідтримувані символи."))?;
                    names.extend([0, 0]);
                    let (files, lens) = ([data.as_ptr()], [data.len() as u32]);
                    (api.ctx_asic_sign)(
                        key.handle, key.algorithm, eusign::ASIC_E, eusign::ASIC_CADES, level,
                        names.as_ptr().cast(), files.as_ptr(), lens.as_ptr(), &mut out, &mut out_len,
                    )
                }
                Format::Enveloped | Format::Detached => (api.ctx_sign)(
                    key.handle, key.algorithm, data.as_ptr(), data.len() as u32,
                    (format == Format::Detached).into(), 1, &mut out, &mut out_len,
                ),
            };
            if code != 0 {
                // 0x41-0x44 - помилки сервера позначок часу.
                let trouble = if timestamp && (0x41..=0x44).contains(&code) { Trouble::Timestamp } else { Trouble::Other };
                return Err(Failure { trouble, text: api.describe(code) });
            }
            Ok(self.take(out, out_len))
        }
    }

    fn close_key(&mut self) {
        if let Some(key) = self.key.take() {
            // SAFETY: контекст ключа більше не використовується.
            unsafe { (self.api.ctx_free_key)(key.handle) };
        }
    }
}

enum Source {
    File(Zeroizing<Vec<u8>>),
    Media(KeyMedia),
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Self::Media(media) = self {
            media.password.zeroize();
        }
    }
}

/// SAFETY: параметри - сталі рядки.
unsafe fn set_ocsp(api: &Api, on: bool) -> u32 {
    unsafe { (api.set_ocsp)(on.into(), 1, c"".as_ptr(), c"80".as_ptr()) }
}

fn check(api: &Api, code: u32) -> Result<(), Failure> {
    if code == 0 { Ok(()) } else { Err(other(api.describe(code))) }
}

/// Рядки з роздільником `\0`, у кінці - порожній.
unsafe fn list_items(mut at: *const c_char) -> Vec<Vec<u8>> {
    let mut items = Vec::new();
    loop {
        // SAFETY: список закінчується порожнім рядком.
        let item = unsafe { std::ffi::CStr::from_ptr(at) }.to_bytes().to_vec();
        if item.is_empty() {
            return items;
        }
        at = unsafe { at.add(item.len() + 1) };
        items.push(item);
    }
}

unsafe fn fill(signer: &mut Signer, cert: &CertInfo) {
    // SAFETY: рядки належать `cert`, яку заповнила бібліотека.
    unsafe {
        let Person { issuer_cn, serial, cn, org, org_unit, title, full_name, edrpou, drfo, .. } = &cert.person;
        signer.name = read_text(*full_name);
        if signer.name.is_empty() {
            signer.name = read_text(*cn);
        }
        signer.organization = read_text(*org);
        signer.unit = read_text(*org_unit);
        signer.title = read_text(*title);
        signer.drfo = read_text(*drfo);
        signer.edrpou = read_text(*edrpou);
        signer.issuer = read_text(*issuer_cn);
        signer.serial = read_text(*serial);
    }
    (signer.valid_from, signer.valid_to) = (cert.begin.moment(), cert.end.moment());
    signer.qualified = cert.power != 0;
    signer.protected_key = cert.version > 6 && cert.qscd != 0;
}

/// Підпис у Base64, зокрема з рядками `-----BEGIN ...-----`. `None` - це вже DER.
fn from_base64(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.first() == Some(&0x30) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let (mut out, mut buffer, mut bits) = (Vec::with_capacity(bytes.len() / 4 * 3), 0u32, 0);
    for c in text.lines().filter(|l| !l.starts_with("-----")).flat_map(str::bytes) {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buffer = buffer << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_signatures_are_decoded() {
        assert_eq!(from_base64(&[0x30, 0x82, 1]), None);
        assert_eq!(from_base64(b"MIIBAg==").unwrap(), [0x30, 0x82, 1, 2]);
        assert_eq!(from_base64(b"-----BEGIN CMS-----\r\nMIIB\r\nAg==\r\n-----END CMS-----\r\n").unwrap(), [0x30, 0x82, 1, 2]);
        assert_eq!(from_base64(&[0xFF, 0]), None);
    }

    #[test]
    fn zero_separated_lists() {
        let list = b"one\0two\0\0rest";
        assert_eq!(unsafe { list_items(list.as_ptr().cast()) }, [b"one".to_vec(), b"two".to_vec()]);
        assert!(unsafe { list_items(c"".as_ptr()) }.is_empty());
    }
}
