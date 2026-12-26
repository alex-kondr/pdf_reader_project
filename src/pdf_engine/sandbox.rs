//! Запуск процесу рушія в ізоляції Windows (AppContainer), як це роблять браузери й Adobe Reader.
//!
//! Навіть якщо шкідливий документ захопить рушій через помилку в PDFium, цей процес не бачить файлів
//! користувача, не має мережі, не може запускати програми, читати буфер обміну й створювати новий код.

use std::{
    ffi::{OsStr, c_void},
    fs::File,
    os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
    path::Path,
    ptr,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation, WAIT_OBJECT_0},
        Security::{
            ACL,
            Authorization::{
                EXPLICIT_ACCESS_W, GRANT_ACCESS, GetExplicitEntriesFromAclW, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW,
                SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
            },
            DACL_SECURITY_INFORMATION, EqualSid, FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName},
            NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES,
        },
        System::{
            JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT, JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
            },
            Pipes::CreatePipe,
            Threading::{
                CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, STARTUPINFOEXW,
                UpdateProcThreadAttribute, WaitForSingleObject,
            },
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

/// Перший аргумент процесу рушія.
pub const FLAG: &str = "--pdf-worker";
/// Дескриптори двох каналів процесу рушія.
pub const PIPES: &str = "PDF_WORKSTATION_PIPES";
const PROFILE: PCWSTR = w!("PdfWorkstation.Engine");
const PIPE_BUFFER: u32 = 1 << 20;

/// Властивості нового процесу з `winbase.h`.
mod attribute {
    pub const HANDLES: usize = 0x2_0002;
    pub const MITIGATION: usize = 0x2_0007;
    pub const CAPABILITIES: usize = 0x2_0009;
    pub const JOBS: usize = 0x2_000D;
    pub const CHILDREN: usize = 0x2_000E;
}

/// Чого процес не може: створювати код, вантажити DLL з мережі та від програм із низьким рівнем довіри,
/// користуватися чужими дескрипторами, розширеннями Windows і шрифтами поза папкою `Fonts`.
const MITIGATIONS: u64 = {
    const STRICT_HANDLES: u64 = 1 << 24;
    const NO_EXTENSIONS: u64 = 1 << 32;
    const NO_DYNAMIC_CODE: u64 = 1 << 36;
    const NO_FOREIGN_FONTS: u64 = 1 << 48;
    const NO_REMOTE_IMAGES: u64 = 1 << 52;
    const NO_LOW_IMAGES: u64 = 1 << 56;
    STRICT_HANDLES | NO_EXTENSIONS | NO_DYNAMIC_CODE | NO_FOREIGN_FONTS | NO_REMOTE_IMAGES | NO_LOW_IMAGES
};

type Result<T> = windows::core::Result<T>;

struct Sid(PSID);

impl Sid {
    fn get() -> Result<Self> {
        // SAFETY: рядок статичний, SID звільняє `drop`.
        unsafe { DeriveAppContainerSidFromAppContainerName(PROFILE) }.map(Self)
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: SID виділила система, і він лише наш.
        unsafe { FreeSid(self.0) };
    }
}

fn create_profile() -> Result<()> {
    // SAFETY: рядки статичні, отриманий SID звільняється.
    unsafe { CreateAppContainerProfile(PROFILE, w!("PDF Майстерня"), w!("Ізольований рушій PDF"), None).map(|sid| drop(Sid(sid))) }
}

/// Прибирає слід ізоляції в системі; наступний запуск програми створить його знову.
pub fn forget() {
    // SAFETY: рядок статичний.
    let _ = unsafe { DeleteAppContainerProfile(PROFILE) };
}

/// Дозволяє ізольованому процесу читати файл програми. У `Program Files` це можна й так.
fn allow_reading(path: &Path, sid: &Sid) -> Result<()> {
    const READ_AND_EXECUTE: u32 = 0x0012_00A9;
    let name = HSTRING::from(path);
    let mut old: *mut ACL = ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: усе, що виділила система, звільняється через `LocalFree` у кінці.
    unsafe {
        GetNamedSecurityInfoW(&name, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut old), None, &mut descriptor).ok()?;
        let _descriptor = Local(descriptor.0);
        let (mut count, mut entries) = (0, ptr::null_mut::<EXPLICIT_ACCESS_W>());
        GetExplicitEntriesFromAclW(old, &mut count, &mut entries).ok()?;
        let _entries = Local(entries.cast());
        let entries: &[EXPLICIT_ACCESS_W] = if count == 0 { &[] } else { std::slice::from_raw_parts(entries, count as usize) };
        let ours = |e: &EXPLICIT_ACCESS_W| {
            e.Trustee.TrusteeForm == TRUSTEE_IS_SID
                && EqualSid(PSID(e.Trustee.ptstrName.0.cast()), sid.0).is_ok()
                && e.grfAccessPermissions & READ_AND_EXECUTE == READ_AND_EXECUTE
        };
        if entries.iter().any(ours) {
            return Ok(());
        }
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: READ_AND_EXECUTE,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: PWSTR(sid.0.0.cast()),
                ..Default::default()
            },
        };
        let mut new = ptr::null_mut();
        SetEntriesInAclW(Some(&[entry]), Some(old), &mut new).ok()?;
        let _new = Local(new.cast());
        SetNamedSecurityInfoW(&name, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(new), None).ok()
    }
}

/// Пам'ять, яку система просить звільнити через `LocalFree`.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: вказівник отримано від системи й більше не використовується.
        unsafe { windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(self.0))) };
    }
}

fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: викликається лише для щойно створених дескрипторів.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

fn raw(handle: &impl AsRawHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// Канал, один кінець якого успадкує новий процес.
fn pipe(child_reads: bool) -> Result<(OwnedHandle, OwnedHandle)> {
    let security = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, bInheritHandle: true.into(), ..Default::default() };
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: обидва дескриптори одразу отримують власників.
    unsafe {
        CreatePipe(&mut read, &mut write, Some(&security), PIPE_BUFFER)?;
        let (read, write) = (owned(read), owned(write));
        let (ours, theirs) = if child_reads { (write, read) } else { (read, write) };
        SetHandleInformation(raw(&ours), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))?;
        Ok((ours, theirs))
    }
}

/// Група з одного процесу: зникає разом із застосунком, не має доступу до вікон і буфера обміну інших програм.
fn job() -> Result<OwnedHandle> {
    // SAFETY: структури локальні, їхні розміри передано правильно.
    unsafe {
        let job = owned(CreateJobObjectW(None, None)?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        SetInformationJobObject(raw(&job), JobObjectExtendedLimitInformation, (&raw const limits).cast(), size_of_val(&limits) as u32)?;
        let everything = JOBOBJECT_BASIC_UI_RESTRICTIONS { UIRestrictionsClass: JOB_OBJECT_UILIMIT(0xFF) };
        SetInformationJobObject(raw(&job), JobObjectBasicUIRestrictions, (&raw const everything).cast(), size_of_val(&everything) as u32)?;
        Ok(job)
    }
}

/// Список властивостей нового процесу. Значення мають жити до створення процесу.
struct Attributes(Vec<u64>);

impl Attributes {
    fn new(count: u32) -> Result<Self> {
        let mut size = 0;
        // SAFETY: перший виклик лише повертає розмір, другий пише у буфер цього розміру.
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, count, None, &mut size);
            let mut list = Self(vec![0; size.div_ceil(8)]);
            InitializeProcThreadAttributeList(Some(list.list()), count, None, &mut size)?;
            Ok(list)
        }
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.0.as_mut_ptr().cast())
    }

    fn set<T: ?Sized>(&mut self, attribute: usize, value: &T) -> Result<()> {
        // SAFETY: `value` живе до створення процесу, розмір - його власний.
        unsafe { UpdateProcThreadAttribute(self.list(), 0, attribute, Some(ptr::from_ref(value).cast()), size_of_val(value), None, None) }
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: список ініціалізовано в `new`.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

/// Ізольований процес. Зникає разом із цим об'єктом.
pub struct Process {
    process: OwnedHandle,
    job: OwnedHandle,
}

impl Process {
    pub fn handle(&self) -> HANDLE {
        raw(&self.process)
    }

    pub fn kill(&self) {
        // SAFETY: у групі лише наш процес.
        let _ = unsafe { TerminateJobObject(raw(&self.job), 1) };
    }

    /// Код завершення. Канал обривається трохи раніше, ніж процес справді зникає, тож чекаємо на це до `limit`.
    pub fn exit_code(&self, limit: Duration) -> Option<u32> {
        let mut code = 0;
        // SAFETY: дескриптор процесу наш.
        unsafe {
            (WaitForSingleObject(self.handle(), limit.as_millis() as u32) == WAIT_OBJECT_0).then(|| GetExitCodeProcess(self.handle(), &mut code).ok())??;
        }
        Some(code)
    }
}

/// Запущений рушій і канали: звідки читати й куди писати.
pub type Started = (Process, File, File);

/// Запускає `exe` з аргументами `arguments` в ізоляції. `libraries` - файли програми, які процесу треба завантажити.
pub fn start(exe: &Path, arguments: &str, libraries: &[&Path]) -> std::result::Result<Started, String> {
    launch(exe, arguments, libraries).map_err(|e| format!("{} ({:#010x})", e.message(), e.code().0))
}

fn launch(exe: &Path, arguments: &str, libraries: &[&Path]) -> Result<Started> {
    let sid = Sid::get()?;
    for library in libraries.iter().filter(|l| l.exists()) {
        // Без прав на зміну доступу процес або все одно прочитає файл, або повідомить, що не зміг.
        let _ = allow_reading(library, &sid);
    }
    let ((output, their_input), (input, their_output)) = (pipe(true)?, pipe(false)?);
    let job = job()?;
    let handles = [raw(&their_input), raw(&their_output)];
    let capabilities = SECURITY_CAPABILITIES { AppContainerSid: sid.0, ..Default::default() };
    let (no_children, jobs) = (1u32, [raw(&job)]);
    let mut attributes = Attributes::new(5)?;
    attributes.set(attribute::HANDLES, &handles)?;
    attributes.set(attribute::MITIGATION, &MITIGATIONS)?;
    attributes.set(attribute::CAPABILITIES, &capabilities)?;
    attributes.set(attribute::JOBS, &jobs)?;
    attributes.set(attribute::CHILDREN, &no_children)?;

    // Середовище користувача рушію ні до чого, а в ньому бувають і паролі.
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut environment = Vec::new();
    let pipes = format!("{},{}", handles[0].0 as usize, handles[1].0 as usize);
    // `LOCALAPPDATA` вимагає сама Windows і замінює його папкою ізольованого процесу.
    let local = std::env::var_os("LOCALAPPDATA").unwrap_or_default();
    for (name, value) in [("LOCALAPPDATA", &*local), (PIPES, OsStr::new(&pipes)), ("SystemRoot", &windows), ("windir", &windows)] {
        environment.extend(OsStr::new(name).encode_wide().chain([u16::from(b'=')]).chain(value.encode_wide()).chain([0]));
    }
    environment.push(0);

    let program = HSTRING::from(exe);
    let directory = HSTRING::from(&*Path::new(&windows).join("System32"));
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of_val(&info) as u32;
    info.lpAttributeList = attributes.list();
    let mut created = PROCESS_INFORMATION::default();
    let mut create = || {
        let mut line: Vec<u16> = format!("\"{}\" {arguments}\0", exe.display()).encode_utf16().collect();
        // SAFETY: рядки, середовище й властивості живуть до кінця виклику.
        unsafe {
            CreateProcessW(
                &program,
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                true,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS,
                Some(environment.as_ptr().cast()),
                &directory,
                (&raw const info).cast(),
                &mut created,
            )
        }
    };
    if create().is_err() {
        // Перший запуск на цьому комп'ютері: профілю ще немає.
        let _ = create_profile();
        create()?;
    }
    // SAFETY: дескриптор потоку не потрібен.
    let _ = unsafe { CloseHandle(created.hThread) };
    let process = Process { process: owned(created.hProcess), job };
    Ok((process, input.into(), output.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::{Read, Write}, net::TcpStream, process::Command};
    use windows::Win32::System::DataExchange::{EnumClipboardFormats, GetClipboardData, OpenClipboard};

    /// Те, що спробувало б зробити захоплене зловмисником: виконується лише в ізольованому процесі.
    #[test]
    fn probe() {
        let Ok(pipes) = std::env::var(PIPES) else { return };
        let [input, output] = pipes.split_once(',').map(|(a, b)| [a, b]).unwrap().map(|h| {
            // SAFETY: дескриптор успадковано саме для цього.
            unsafe { File::from_raw_handle(h.parse::<usize>().unwrap() as _) }
        });
        let (mut input, mut output) = (input, output);
        let mut paths = String::new();
        input.read_to_string(&mut paths).unwrap();
        let [secret, folder, address] = paths.split('\n').collect::<Vec<_>>()[..] else { panic!() };
        let done: [(&str, bool); 7] = [
            ("читати файл", std::fs::read(secret).is_ok()),
            ("писати поруч", std::fs::write(Path::new(folder).join("new.txt"), "x").is_ok()),
            ("дописати файл", std::fs::OpenOptions::new().append(true).open(secret).is_ok()),
            ("бачити папку", std::fs::read_dir(folder).is_ok()),
            ("запустити програму", Command::new(r"C:\Windows\System32\cmd.exe").args(["/c", "exit"]).status().is_ok()),
            ("вийти в мережу", TcpStream::connect_timeout(&address.parse().unwrap(), Duration::from_secs(3)).is_ok()),
            // SAFETY: буфер обміну лише читається, а процес зараз завершиться.
            ("читати буфер обміну", unsafe { OpenClipboard(None).is_ok() && GetClipboardData(EnumClipboardFormats(0)).is_ok() }),
        ];
        let names: Vec<&str> = done.iter().filter(|(_, ok)| *ok).map(|(name, _)| *name).collect();
        output.write_all(format!("готово:{}", names.join(", ")).as_bytes()).unwrap();
        // Далі йшов би звіт про тести, якого ніхто не читає.
        std::process::exit(0);
    }

    #[test]
    fn captured_engine_can_do_nothing() {
        let folder = std::env::temp_dir().join(format!("pdfws-sandbox-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let secret = folder.join("secret.txt");
        std::fs::write(&secret, "таємниця").unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

        let exe = std::env::current_exe().unwrap();
        let arguments = "--exact pdf_engine::sandbox::tests::probe --nocapture";
        let (process, mut input, mut output) = start(&exe, arguments, &[]).unwrap();
        write!(output, "{}\n{}\n{}", secret.display(), folder.display(), server.local_addr().unwrap()).unwrap();
        drop(output);
        let mut text = String::new();
        input.read_to_string(&mut text).unwrap();
        assert_eq!(text, "готово:", "ізольований процес зміг зайве");
        assert_eq!(process.exit_code(Duration::from_secs(5)), Some(0));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
